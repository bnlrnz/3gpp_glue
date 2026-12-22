//! AIS N2 PDF extraction, storage and test linking (S3-07).
//!
//! Ports `ais_extractor.py` onto the structured [`DocumentIr`]. Parsing is
//! split into:
//!
//! - annotated character/line reconstruction from positioned tokens and
//!   ruling-line geometry (matching the legacy ruling filters and
//!   strike/underline ratio thresholds);
//! - section 2.3 segmentation, heading/refinement/version extraction and the
//!   legacy field/preamble/flush-merge state machine;
//! - baseline/refined/plain text and marked spans with legacy token/character
//!   offsets and the truncated-refinement rule;
//! - schema creation/migration, refinement storage and baseline-test linking
//!   with the legacy edition and candidate-scoring fallbacks.
//!
//! Linking scores and computes per-field similarity with `normalise_for_compare`
//! and an exact Python `difflib.SequenceMatcher` ratio equivalent (Ratcliff-
//! Obershelp matching blocks with Python's default autojunk behaviour). The
//! sequence matcher is implemented locally at character code-point granularity
//! rather than reusing the line-level matcher in [`crate::compare`].

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::helpers::normalize_match;
use crate::ir::{
    collapse_ws, DocumentIr, IrError, PositionedToken, RulingLine, RulingMark, IR_SCHEMA_VERSION,
};
use crate::model::ScasTest;
use crate::pdf::{parse_pdf, parse_pdf_file};

/// Legacy default page height (A4 in PDF points). `DocumentIr` does not carry
/// page dimensions; the PDF adapter already filters rulings with the real
/// MediaBox height, and this default matches the legacy AIS fixture/report
/// geometry when parsing IR directly.
const LEGACY_PAGE_HEIGHT: f64 = 842.0;

/// Legacy AIS schema (`AIS_SCHEMA` in `ais_extractor.py`).
pub const AIS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS ais_doc(
    ais_version TEXT, ais_date TEXT, source_file TEXT, sha256 TEXT,
    ingested_at TEXT DEFAULT (datetime('now')),
    PRIMARY KEY(ais_version, sha256));
CREATE TABLE IF NOT EXISTS ais_refinement(
    ais_version TEXT, sha256 TEXT, refinement_id TEXT, doc_number TEXT,
    section_nr TEXT, occurrence INTEGER, section_title TEXT,
    valid_as_of TEXT, test_name TEXT, PRIMARY KEY(ais_version, sha256, refinement_id));
CREATE TABLE IF NOT EXISTS ais_refinement_field(
    ais_version TEXT, sha256 TEXT, refinement_id TEXT, field TEXT,
    baseline_text TEXT, refined_text TEXT, plain_text TEXT,
    PRIMARY KEY(ais_version, sha256, refinement_id, field));
CREATE TABLE IF NOT EXISTS ais_refinement_span(
    ais_version TEXT, sha256 TEXT, refinement_id TEXT, field TEXT, kind TEXT,
    text TEXT, baseline_start INTEGER, baseline_end INTEGER, seq_no INTEGER,
    token_start INTEGER,
    PRIMARY KEY(ais_version, sha256, refinement_id, field, seq_no));
CREATE TABLE IF NOT EXISTS ais_refinement_link(
    ais_version TEXT, sha256 TEXT, refinement_id TEXT, doc_id TEXT, test_id TEXT,
    match_method TEXT, match_ratio REAL, field_ratios TEXT,
    PRIMARY KEY(ais_version, sha256, refinement_id));
"#;

/// Errors from AIS IR/PDF parsing, schema management, storage and linking.
#[derive(Debug, Error)]
pub enum AisIngestError {
    #[error(transparent)]
    Ir(#[from] IrError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("section 2.3 'SCAS refinements' not found in AIS document")]
    MissingSection,

    #[error("invalid AIS input: {0}")]
    InvalidInput(String),
}

/// Baseline/refined/plain text for one AIS refinement field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisFieldExtraction {
    /// Underlined spans removed (the original SCAS wording).
    pub baseline: String,
    /// Struck spans removed (the effective BSI wording).
    pub refined: String,
    /// All text with marks ignored (audit trail).
    pub plain: String,
}

/// One marked span of a refinement field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisExtractionSpan {
    pub field: String,
    pub kind: RulingMark,
    pub text: String,
    pub baseline_start: usize,
    pub baseline_end: usize,
    /// One-based per-field sequence number, matching database storage order.
    pub seq_no: usize,
    pub token_start: usize,
    pub token_end: usize,
}

/// One parsed AIS refinement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisRefinementExtraction {
    pub refinement_id: String,
    pub doc_number: String,
    pub section_nr: String,
    pub occurrence: Option<i64>,
    pub section_title: String,
    pub valid_as_of: String,
    pub test_name: String,
    pub fields: BTreeMap<String, AisFieldExtraction>,
    pub spans: Vec<AisExtractionSpan>,
    pub truncated: bool,
}

/// Complete parsed AIS N2 document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedAis {
    pub ais_version: String,
    pub ais_date: String,
    pub refinements: Vec<AisRefinementExtraction>,
}

/// Link summary for one stored refinement.
///
/// `match_ratio` is the unrounded mean over present non-empty fields (legacy
/// `store_refinements` link tuple); the database stores it rounded to three
/// decimals and also stores `field_ratios` as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredAisLink {
    pub refinement_id: String,
    pub doc_id: Option<String>,
    pub test_id: Option<String>,
    pub match_method: String,
    pub match_ratio: f64,
    pub field_ratios: BTreeMap<String, f64>,
}

/// Result of one AIS IR/PDF ingest operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestedAis {
    pub ais_version: String,
    pub ais_date: String,
    pub source_file: String,
    pub sha256: String,
    pub refinements: Vec<AisRefinementExtraction>,
    pub links: Vec<StoredAisLink>,
}

/// A candidate test matched by [`find_test_in_doc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestMatch {
    pub test: ScasTest,
    pub method: String,
    pub score: i64,
}

struct AisPatterns {
    field_labels: Vec<(&'static str, Regex)>,
    preamble_labels: Vec<Regex>,
    refinement_id: Regex,
    valid_as_of: Regex,
    section_line: Regex,
    ais_version: Regex,
    ais_version_fallback: Regex,
    ais_date_fallback: Regex,
}

impl AisPatterns {
    fn compile() -> Result<Self, AisIngestError> {
        let build = |pattern: &str| -> Result<Regex, AisIngestError> {
            Regex::new(pattern)
                .map_err(|error| AisIngestError::InvalidInput(format!("bad pattern: {error}")))
        };
        let field_labels = vec![
            (
                "test_name",
                build(r"(?i)^Test Name(?:\s*/\s*ID)?\s*:\s*(.*)$")?,
            ),
            (
                "threat_refs",
                build(r"(?i)^Threat References?\s*:\s*(.*)$")?,
            ),
            ("req_name", build(r"(?i)^Requirement Name\s*:\s*(.*)$")?),
            (
                "req_ref",
                build(r"(?i)^Requirement References?\s*:\s*(.*)$")?,
            ),
            (
                "req_desc",
                build(r"(?i)^Requirement Description\s*:\s*(.*)$")?,
            ),
            ("purpose", build(r"(?i)^Purpose\s*:?\s*(.*)$")?),
            (
                "pre_conditions",
                build(r"(?i)^Pre-Conditions?\s*:?\s*(.*)$")?,
            ),
            ("exec_steps", build(r"(?i)^Execution Steps?\s*:?\s*(.*)$")?),
            ("exp_results", build(r"(?i)^Expected Results\s*:?\s*(.*)$")?),
            (
                "evidence_form",
                build(r"(?i)^Expected (?:format of )?[Ee]vidence\s*:?\s*(.*)$")?,
            ),
        ];
        let preamble_labels = vec![
            build(r"^Test [Cc]ase\s*:?\s*$")?,
            build(r"(?i)^Procedure and execution steps\s*:?\s*$")?,
        ];
        Ok(Self {
            field_labels,
            preamble_labels,
            refinement_id: build(r"Refinement ID\s+(R_\S+)")?,
            valid_as_of: build(r"Valid as of SCAS version\s*:\s*([0-9]+(?:\.[0-9]+)+)")?,
            section_line: build(r"^Section\s+([0-9.]+)\s+(.+)$")?,
            ais_version: build(r"AIS-N2 Version\s+([0-9][0-9.]*)\s+vom\s+([0-9.]+)")?,
            ais_version_fallback: build(r"(?s)AIS-N2.*?Version\s+([0-9][0-9.]*)\b")?,
            ais_date_fallback: build(r"Version\s+[0-9][0-9.]*\s+vom\s+([0-9.]+)")?,
        })
    }
}

#[derive(Debug, Clone)]
struct AnnotatedLine {
    text: String,
    marks: Vec<Option<RulingMark>>,
}

#[derive(Debug, Clone)]
struct BuiltSpan {
    kind: RulingMark,
    text: String,
    token_start: usize,
    token_end: usize,
}

struct BuiltField {
    baseline: String,
    refined: String,
    plain: String,
    spans: Vec<BuiltSpan>,
}

struct PendingSpan {
    field: String,
    kind: RulingMark,
    text: String,
    baseline_start: usize,
    baseline_end: usize,
    seq_no: usize,
    token_start: usize,
    token_end: usize,
}

/// Parse a complete AIS N2 IR (tokens + rulings) into refinements.
pub fn parse_ais_ir(ir: &DocumentIr) -> Result<ParsedAis, AisIngestError> {
    validate_ir(ir)?;
    let patterns = AisPatterns::compile()?;

    let mut tokens = ir.tokens.clone();
    classify_tokens(&mut tokens, &ir.rulings);
    let chars = reconstruct_char_stream(&tokens, &ir.rulings, ir.metadata.page_count);
    let plain_all: String = chars.iter().map(|(ch, _)| *ch).collect();
    let (ais_version, ais_date) = extract_version_date(&plain_all, &patterns);
    let lines = split_annotated_lines(&chars);

    let start = find_heading(&lines, 0, "2.3", "SCAS refinements")?
        .ok_or(AisIngestError::MissingSection)?;
    let end = find_heading(
        &lines,
        start + 1,
        "2.4",
        "Definitionen des Evaluierungsprozesses",
    )?
    .unwrap_or(lines.len());

    let starts: Vec<usize> = (start..end)
        .filter(|&index| patterns.refinement_id.is_match(&lines[index].text))
        .collect();

    let mut refinements = Vec::with_capacity(starts.len());
    for (position, &segment_start) in starts.iter().enumerate() {
        let segment_end = starts
            .get(position + 1)
            .copied()
            .unwrap_or(end)
            .min(lines.len());
        let segment = &lines[segment_start..segment_end];
        let segment_text = segment
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        let refinement_id = patterns
            .refinement_id
            .captures(&segment_text)
            .and_then(|captures| captures.get(1))
            .map(|matched| {
                matched
                    .as_str()
                    .trim_end_matches([':', ',', '.', ' '])
                    .to_owned()
            })
            .ok_or_else(|| {
                AisIngestError::InvalidInput(
                    "refinement segment is missing a refinement id".to_owned(),
                )
            })?;
        let (doc_number, section_nr, occurrence) = parse_refinement_id(&refinement_id);
        let doc_number = doc_number.unwrap_or_default();
        let valid_as_of = patterns
            .valid_as_of
            .captures(&segment_text)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str().to_owned())
            .unwrap_or_default();
        let section_title = segment
            .iter()
            .find_map(|line| {
                patterns
                    .section_line
                    .captures(line.text.trim())
                    .and_then(|captures| captures.get(2))
                    .map(|matched| matched.as_str().trim().to_owned())
            })
            .unwrap_or_default();

        let (fields, spans) = parse_refinement_fields(segment, &patterns);
        let test_name = fields
            .get("test_name")
            .map(|field| field.plain.clone())
            .unwrap_or_default();
        let truncated = refinement_is_truncated(&test_name, &fields);

        refinements.push(AisRefinementExtraction {
            refinement_id,
            doc_number,
            section_nr,
            occurrence,
            section_title,
            valid_as_of,
            test_name,
            fields,
            spans,
            truncated,
        });
    }

    Ok(ParsedAis {
        ais_version,
        ais_date,
        refinements,
    })
}

fn validate_ir(ir: &DocumentIr) -> Result<(), AisIngestError> {
    if ir.schema_version > IR_SCHEMA_VERSION {
        return Err(AisIngestError::InvalidInput(format!(
            "unsupported IR schema version {}",
            ir.schema_version
        )));
    }
    for token in &ir.tokens {
        if !token.x.is_finite()
            || !token.y.is_finite()
            || !token.width.is_finite()
            || !token.height.is_finite()
        {
            return Err(AisIngestError::InvalidInput(
                "positioned token has non-finite geometry".to_owned(),
            ));
        }
    }
    for ruling in &ir.rulings {
        if !ruling.x1.is_finite()
            || !ruling.y1.is_finite()
            || !ruling.x2.is_finite()
            || !ruling.y2.is_finite()
        {
            return Err(AisIngestError::InvalidInput(
                "ruling line has non-finite geometry".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Parse an AIS N2 PDF file through the structured IR adapter.
pub fn parse_ais_pdf(path: impl AsRef<Path>) -> Result<ParsedAis, AisIngestError> {
    parse_ais_pdf_file(path)
}

/// Parse an AIS N2 PDF file through `parse_pdf_file` and [`parse_ais_ir`].
pub fn parse_ais_pdf_file(path: impl AsRef<Path>) -> Result<ParsedAis, AisIngestError> {
    let ir = parse_pdf_file(path.as_ref())?;
    parse_ais_ir(&ir)
}

fn ruling_passes_filters(line: &RulingLine) -> bool {
    let height = (line.y2 - line.y1).abs();
    if height >= 2.0 {
        return false;
    }
    let width = (line.x2 - line.x1).abs();
    if width <= 3.0 || width > 480.0 {
        return false;
    }
    let y = line.y();
    let page_height = LEGACY_PAGE_HEIGHT;
    if y < 0.06 * page_height || y > 0.92 * page_height {
        return false;
    }
    true
}

fn classify_tokens(tokens: &mut [PositionedToken], rulings: &[RulingLine]) {
    // The IR fixture / manually constructed IR may already carry token marks
    // without rulings; preserve those only when there are no rulings at all.
    if rulings.is_empty() {
        return;
    }
    let mut by_page: BTreeMap<u32, Vec<&RulingLine>> = BTreeMap::new();
    for ruling in rulings {
        if ruling_passes_filters(ruling) {
            by_page.entry(ruling.page).or_default().push(ruling);
        }
    }
    for token in tokens {
        if token.height <= 0.0 {
            token.mark = None;
            continue;
        }
        let cx = token.x + token.width / 2.0;
        let top = token.y + token.height;
        let mut mark = None;
        if let Some(page_rulings) = by_page.get(&token.page) {
            for line in page_rulings {
                if cx < line.min_x() - 1.0 || cx > line.max_x() + 1.0 {
                    continue;
                }
                let ratio = (top - line.y()) / token.height;
                if (0.35..0.75).contains(&ratio) {
                    mark = Some(RulingMark::Strike);
                    break;
                }
                if (0.75..=1.2).contains(&ratio) {
                    mark = Some(RulingMark::Underline);
                }
            }
        }
        token.mark = mark;
    }
}

fn reconstruct_char_stream(
    tokens: &[PositionedToken],
    rulings: &[RulingLine],
    page_count: u32,
) -> Vec<(char, Option<RulingMark>)> {
    let mut tokens_by_page: BTreeMap<u32, Vec<&PositionedToken>> = BTreeMap::new();
    for token in tokens {
        tokens_by_page.entry(token.page).or_default().push(token);
    }
    let rulings_by_page: BTreeMap<u32, Vec<&RulingLine>> = {
        let mut map: BTreeMap<u32, Vec<&RulingLine>> = BTreeMap::new();
        for ruling in rulings {
            map.entry(ruling.page).or_default().push(ruling);
        }
        map
    };

    let max_page = page_count
        .max(tokens_by_page.keys().next_back().copied().unwrap_or(0))
        .max(rulings_by_page.keys().next_back().copied().unwrap_or(0));

    let mut chars: Vec<(char, Option<RulingMark>)> = Vec::new();
    for page in 1..=max_page {
        if let Some(mut page_tokens) = tokens_by_page.remove(&page) {
            page_tokens.sort_by(|left, right| {
                let left_top = left.y + left.height;
                let right_top = right.y + right.height;
                right_top
                    .total_cmp(&left_top)
                    .then_with(|| left.x.total_cmp(&right.x))
                    .then_with(|| left.text.cmp(&right.text))
            });

            let mut current_line: Vec<&PositionedToken> = Vec::new();
            let mut current_top = 0.0_f64;
            let mut lines: Vec<Vec<&PositionedToken>> = Vec::new();
            for token in page_tokens {
                let top = token.y + token.height;
                if current_line.is_empty() {
                    current_top = top;
                } else if (top - current_top).abs() > 2.0 {
                    lines.push(std::mem::take(&mut current_line));
                    current_top = top;
                }
                current_line.push(token);
            }
            if !current_line.is_empty() {
                lines.push(current_line);
            }

            for mut line_tokens in lines {
                line_tokens.sort_by(|left, right| {
                    left.x
                        .total_cmp(&right.x)
                        .then_with(|| left.text.cmp(&right.text))
                });
                let mut previous_right: Option<f64> = None;
                for token in line_tokens {
                    if token.text.is_empty() {
                        continue;
                    }
                    if let Some(right) = previous_right {
                        if token.x - right > 2.0 {
                            let last_is_space =
                                chars.last().is_none_or(|(ch, _)| *ch == ' ' || *ch == '\n');
                            if !last_is_space {
                                chars.push((' ', None));
                            }
                        }
                    }
                    for ch in token.text.chars() {
                        chars.push((ch, token.mark));
                    }
                    previous_right = Some(token.x + token.width);
                }
                chars.push(('\n', None));
            }
        }
        // Legacy extract_char_stream appends an extra newline per page.
        chars.push(('\n', None));
    }
    chars
}

fn split_annotated_lines(chars: &[(char, Option<RulingMark>)]) -> Vec<AnnotatedLine> {
    let mut lines = Vec::new();
    let mut text = String::new();
    let mut marks = Vec::new();
    for &(ch, mark) in chars {
        if ch == '\n' {
            lines.push(AnnotatedLine {
                text: std::mem::take(&mut text),
                marks: std::mem::take(&mut marks),
            });
        } else {
            text.push(ch);
            marks.push(mark);
        }
    }
    if !text.is_empty() {
        lines.push(AnnotatedLine { text, marks });
    }
    lines
}

fn extract_version_date(plain_all: &str, patterns: &AisPatterns) -> (String, String) {
    if let Some(captures) = patterns.ais_version.captures(plain_all) {
        let version = captures
            .get(1)
            .map(|matched| matched.as_str().to_owned())
            .unwrap_or_else(|| "unknown".to_owned());
        let date = captures
            .get(2)
            .map(|matched| matched.as_str().to_owned())
            .unwrap_or_default();
        return (version, date);
    }
    let prefix: String = plain_all.chars().take(4000).collect();
    let version = patterns
        .ais_version_fallback
        .captures(&prefix)
        .and_then(|captures| captures.get(1))
        .map(|matched| matched.as_str().to_owned())
        .unwrap_or_else(|| "unknown".to_owned());
    let date = patterns
        .ais_date_fallback
        .captures(&prefix)
        .and_then(|captures| captures.get(1))
        .map(|matched| matched.as_str().to_owned())
        .unwrap_or_default();
    (version, date)
}

fn find_heading(
    lines: &[AnnotatedLine],
    start_at: usize,
    number: &str,
    title_prefix: &str,
) -> Result<Option<usize>, AisIngestError> {
    let number_pattern = Regex::new(&format!(r"\b{}\b", regex::escape(number)))
        .map_err(|error| AisIngestError::InvalidInput(format!("bad heading pattern: {error}")))?;
    let start_pattern = Regex::new(&format!(
        r"^{}\s+{}",
        regex::escape(number),
        regex::escape(title_prefix)
    ))
    .map_err(|error| AisIngestError::InvalidInput(format!("bad heading pattern: {error}")))?;

    for index in start_at..lines.len() {
        let text = lines[index].text.trim();
        if text.contains("....") {
            continue;
        }
        let prev_start = index.saturating_sub(3);
        let previous = (prev_start..=index)
            .map(|line_index| lines[line_index].text.trim())
            .collect::<Vec<_>>()
            .join(" ");
        if number_pattern.is_match(&previous) && text.starts_with(title_prefix) {
            return Ok(Some(index));
        }
        if start_pattern.is_match(text) {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

fn parse_refinement_fields(
    segment: &[AnnotatedLine],
    patterns: &AisPatterns,
) -> (BTreeMap<String, AisFieldExtraction>, Vec<AisExtractionSpan>) {
    let mut fields: BTreeMap<String, AisFieldExtraction> = BTreeMap::new();
    let mut spans_all: Vec<PendingSpan> = Vec::new();
    let mut current: Option<String> = None;
    let mut current_chars: Vec<(char, Option<RulingMark>)> = Vec::new();

    for line in segment {
        let text = &line.text;
        let stripped = text.trim();
        if patterns.refinement_id.is_match(text)
            || patterns.valid_as_of.is_match(text)
            || patterns.section_line.is_match(stripped)
        {
            flush_extracted_field(&current, &current_chars, &mut fields, &mut spans_all);
            current = None;
            current_chars.clear();
            continue;
        }

        let mut matched_field: Option<&'static str> = None;
        for (field_name, regex) in &patterns.field_labels {
            if regex.is_match(stripped) {
                matched_field = Some(field_name);
                break;
            }
        }
        if let Some(field_name) = matched_field {
            flush_extracted_field(&current, &current_chars, &mut fields, &mut spans_all);
            current = Some(field_name.to_owned());
            let cut = text
                .find(':')
                .map_or(0, |byte_index| text[..byte_index].chars().count() + 1);
            current_chars.clear();
            current_chars.extend(text.chars().zip(line.marks.iter().copied()).skip(cut));
            continue;
        }

        if patterns
            .preamble_labels
            .iter()
            .any(|regex| regex.is_match(stripped))
        {
            flush_extracted_field(&current, &current_chars, &mut fields, &mut spans_all);
            current = None;
            current_chars.clear();
            continue;
        }

        if current.is_none() && !stripped.is_empty() {
            current = Some("preamble".to_owned());
        }
        if current.is_some() {
            current_chars.extend(text.chars().zip(line.marks.iter().copied()));
            current_chars.push(('\n', None));
        }
    }
    flush_extracted_field(&current, &current_chars, &mut fields, &mut spans_all);

    let mut counters: BTreeMap<String, usize> = BTreeMap::new();
    for span in &mut spans_all {
        let counter = counters.entry(span.field.clone()).or_insert(0);
        *counter += 1;
        span.seq_no = *counter;
    }
    for span in &mut spans_all {
        let base = fields
            .get(&span.field)
            .map(|field| field.baseline.as_str())
            .unwrap_or("");
        if span.kind == RulingMark::Strike {
            let prefix: String = span.text.chars().take(40).collect();
            let mut position = find_char_position(base, &prefix);
            if position.is_none() {
                position = span
                    .text
                    .split_whitespace()
                    .next()
                    .and_then(|word| find_char_position(base, word));
            }
            let start = position.unwrap_or(0);
            span.baseline_start = start;
            span.baseline_end = start + span.text.chars().count();
        } else {
            let token_starts = token_start_positions(base);
            let position = token_starts
                .get(span.token_start)
                .copied()
                .unwrap_or_else(|| base.chars().count());
            span.baseline_start = position;
            span.baseline_end = position;
        }
    }

    let spans = spans_all
        .into_iter()
        .map(|span| AisExtractionSpan {
            field: span.field,
            kind: span.kind,
            text: span.text,
            baseline_start: span.baseline_start,
            baseline_end: span.baseline_end,
            seq_no: span.seq_no,
            token_start: span.token_start,
            token_end: span.token_end,
        })
        .collect();
    (fields, spans)
}

fn flush_extracted_field(
    current: &Option<String>,
    chars: &[(char, Option<RulingMark>)],
    fields: &mut BTreeMap<String, AisFieldExtraction>,
    spans_all: &mut Vec<PendingSpan>,
) {
    let Some(field_name) = current.as_deref() else {
        return;
    };
    let Some(first_non_space) = chars.iter().position(|(ch, _)| !ch.is_whitespace()) else {
        return;
    };
    let last_non_space = chars
        .iter()
        .rposition(|(ch, _)| !ch.is_whitespace())
        .map(|index| index + 1)
        .unwrap_or(first_non_space);
    if first_non_space >= last_non_space {
        return;
    }
    let trimmed = &chars[first_non_space..last_non_space];
    let field_chars: Vec<char> = trimmed.iter().map(|(ch, _)| *ch).collect();
    let field_marks: Vec<Option<RulingMark>> = trimmed.iter().map(|(_, mark)| *mark).collect();
    let built = build_field(&field_chars, &field_marks);

    let mut local_spans = built.spans;
    if let Some(previous) = fields.get(field_name) {
        let shift = previous.baseline.split_whitespace().count();
        for span in &mut local_spans {
            span.token_start += shift;
            span.token_end += shift;
        }
        let baseline = collapse_ws(&format!("{} {}", previous.baseline, built.baseline));
        let refined = collapse_ws(&format!("{} {}", previous.refined, built.refined));
        let plain = collapse_ws(&format!("{} {}", previous.plain, built.plain));
        fields.insert(
            field_name.to_owned(),
            AisFieldExtraction {
                baseline,
                refined,
                plain,
            },
        );
    } else {
        fields.insert(
            field_name.to_owned(),
            AisFieldExtraction {
                baseline: built.baseline,
                refined: built.refined,
                plain: built.plain,
            },
        );
    }
    for span in local_spans {
        spans_all.push(PendingSpan {
            field: field_name.to_owned(),
            kind: span.kind,
            text: span.text,
            baseline_start: 0,
            baseline_end: 0,
            seq_no: 0,
            token_start: span.token_start,
            token_end: span.token_end,
        });
    }
}

fn build_field(chars: &[char], marks: &[Option<RulingMark>]) -> BuiltField {
    let plain_text: String = chars.iter().copied().collect();
    let baseline_text: String = chars
        .iter()
        .zip(marks.iter())
        .filter(|(_, mark)| **mark != Some(RulingMark::Underline))
        .map(|(ch, _)| *ch)
        .collect();
    let refined_text: String = chars
        .iter()
        .zip(marks.iter())
        .filter(|(_, mark)| **mark != Some(RulingMark::Strike))
        .map(|(ch, _)| *ch)
        .collect();

    let mut raw_runs: Vec<(RulingMark, usize, usize)> = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        let Some(kind) = marks[index] else {
            index += 1;
            continue;
        };
        let start = index;
        index += 1;
        while index < chars.len() && marks[index] == Some(kind) {
            index += 1;
        }
        raw_runs.push((kind, start, index));
    }

    let mut merged: Vec<(RulingMark, usize, usize)> = Vec::new();
    for (kind, start, end) in raw_runs {
        if let Some(last) = merged.last_mut() {
            if last.0 == kind
                && chars[last.2..start]
                    .iter()
                    .all(|character| character.is_whitespace())
            {
                last.2 = end;
                continue;
            }
        }
        merged.push((kind, start, end));
    }

    let mut spans = Vec::new();
    for (kind, start, end) in merged {
        let raw: String = chars[start..end].iter().copied().collect();
        let text = collapse_ws(&raw);
        if text.is_empty() {
            continue;
        }
        let mut lead = 0usize;
        while start + lead < end && chars[start + lead].is_whitespace() {
            lead += 1;
        }
        let prefix: String = chars[..start + lead]
            .iter()
            .zip(marks[..start + lead].iter())
            .filter(|(_, mark)| **mark != Some(RulingMark::Underline))
            .map(|(ch, _)| *ch)
            .collect();
        let token_start = prefix.split_whitespace().count();
        let token_end = if kind == RulingMark::Strike {
            token_start + text.split_whitespace().count()
        } else {
            token_start
        };
        spans.push(BuiltSpan {
            kind,
            text,
            token_start,
            token_end,
        });
    }

    BuiltField {
        baseline: collapse_ws(&baseline_text),
        refined: collapse_ws(&refined_text),
        plain: collapse_ws(&plain_text),
        spans,
    }
}

fn find_char_position(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .find(needle)
        .map(|byte_index| haystack[..byte_index].chars().count())
}

fn token_start_positions(text: &str) -> Vec<usize> {
    let mut positions = Vec::new();
    let mut in_token = false;
    for (index, ch) in text.chars().enumerate() {
        if ch.is_whitespace() {
            in_token = false;
        } else if !in_token {
            positions.push(index);
            in_token = true;
        }
    }
    positions
}

fn refinement_is_truncated(test_name: &str, fields: &BTreeMap<String, AisFieldExtraction>) -> bool {
    let has_test_name = !test_name.is_empty()
        || fields
            .get("test_name")
            .is_some_and(|field| !field.plain.is_empty());
    has_test_name
        && fields.contains_key("exec_steps")
        && (!fields.contains_key("exp_results") || !fields.contains_key("evidence_form"))
}

/// Legacy `is_truncated_refinement`: a refinement with a test name and
/// execution steps but missing Expected Results or Evidence is truncated.
pub fn is_truncated_refinement(refinement: &AisRefinementExtraction) -> bool {
    refinement_is_truncated(&refinement.test_name, &refinement.fields)
}

/// Parse a legacy refinement id `R_<doc>_<section>[_<occ>]`.
///
/// Returns `(doc_number, section_nr, occurrence)`; invalid input returns
/// `(None, refinement_id, None)` like the legacy parser.
pub fn parse_refinement_id(refinement_id: &str) -> (Option<String>, String, Option<i64>) {
    let trimmed = refinement_id.trim_end_matches([':', ',', '.']);
    let Ok(regex) = Regex::new(r"^R_([0-9.]+)_(.+)$") else {
        return (None, refinement_id.to_owned(), None);
    };
    let Some(captures) = regex.captures(trimmed) else {
        return (None, refinement_id.to_owned(), None);
    };
    let doc_number = captures.get(1).map(|matched| matched.as_str().to_owned());
    let mut rest = captures
        .get(2)
        .map(|matched| matched.as_str().to_owned())
        .unwrap_or_default();
    let mut occurrence = None;
    if let Ok(tail_regex) = Regex::new(r"^(.*)_(\d+)$") {
        let tail_match = tail_regex.captures(&rest).and_then(|tail| {
            let prefix = tail.get(1)?.as_str().to_owned();
            if !prefix.contains('.') {
                return None;
            }
            let parsed = tail
                .get(2)
                .and_then(|matched| matched.as_str().parse::<i64>().ok());
            Some((prefix, parsed))
        });
        if let Some((new_rest, parsed)) = tail_match {
            rest = new_rest;
            occurrence = parsed;
        }
    }
    (doc_number, rest, occurrence)
}

/// Normalize text for AIS/baseline comparison (`normalise_for_compare`).
pub fn normalise_for_compare(text: &str) -> String {
    let replaced = text.replace("<br>", " ").replace("**", "");
    let mut unescaped = String::with_capacity(replaced.len());
    let mut chars = replaced.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek() {
                if matches!(
                    next,
                    '_' | '"' | '[' | ']' | '.' | '-' | '\'' | ';' | '<' | '>' | '*' | '~'
                ) {
                    unescaped.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        unescaped.push(ch);
    }
    collapse_ws(&unescaped)
}

/// Exact Python `difflib.SequenceMatcher(None, left, right).ratio()` at
/// character code-point granularity (including default `autojunk`).
pub fn sequence_ratio(left: &str, right: &str) -> f64 {
    let a: Vec<char> = left.chars().collect();
    let b: Vec<char> = right.chars().collect();
    let matcher = CharSequenceMatcher::new(&a, &b);
    let matches: usize = matcher
        .matching_blocks()
        .into_iter()
        .map(|(_, _, size)| size)
        .sum();
    let total = a.len() + b.len();
    if total == 0 {
        1.0
    } else {
        2.0 * matches as f64 / total as f64
    }
}

struct CharSequenceMatcher<'a> {
    a: &'a [char],
    b: &'a [char],
    b2j: HashMap<char, Vec<usize>>,
}

impl<'a> CharSequenceMatcher<'a> {
    fn new(a: &'a [char], b: &'a [char]) -> Self {
        let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
        for (index, element) in b.iter().copied().enumerate() {
            b2j.entry(element).or_default().push(index);
        }
        // Python SequenceMatcher(autojunk=True) purges popular right-hand
        // elements (more than len(b)//100 + 1 occurrences) when len(b) >= 200.
        if b.len() >= 200 {
            let threshold = b.len() / 100 + 1;
            b2j.retain(|_, indices| indices.len() <= threshold);
        }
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
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut new_j2len: HashMap<usize, usize> = HashMap::new();
            if let Some(indices) = self.b2j.get(&self.a[i]) {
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
        while best_i > alo && best_j > blo && self.a[best_i - 1] == self.b[best_j - 1] {
            best_i -= 1;
            best_j -= 1;
            best_size += 1;
        }
        while best_i + best_size < ahi
            && best_j + best_size < bhi
            && self.a[best_i + best_size] == self.b[best_j + best_size]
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
}

/// Legacy `dotted_doc_number`: `33117` -> `33.117`, `33129-1` -> `33.129-1`.
pub fn dotted_doc_number(doc_number: &str) -> String {
    if doc_number.contains('.') {
        return doc_number.to_owned();
    }
    if let Some((head, tail)) = doc_number.split_once('-') {
        if head.chars().count() == 5 {
            let first: String = head.chars().take(2).collect();
            let rest: String = head.chars().skip(2).collect();
            return format!("{first}.{rest}-{tail}");
        }
        return doc_number.to_owned();
    }
    let length = doc_number.chars().count();
    if length == 5 && doc_number.chars().all(|ch| ch.is_ascii_digit()) {
        let first: String = doc_number.chars().take(2).collect();
        let rest: String = doc_number.chars().skip(2).collect();
        format!("{first}.{rest}")
    } else {
        doc_number.to_owned()
    }
}

/// Legacy `db_doc_number`: `33.117` -> `33117`.
pub fn db_doc_number(doc_number: &str) -> String {
    let dots = doc_number.chars().filter(|ch| *ch == '.').count();
    let length = doc_number.chars().count();
    if dots == 1 && length == 6 {
        doc_number.replacen('.', "", 1)
    } else {
        doc_number.to_owned()
    }
}

/// Legacy `version_tuple`: dotted version padded to `(release, mid, mini)`.
pub fn version_tuple(version: &str) -> (i64, i64, i64) {
    parse_version_tuple(version).unwrap_or((0, 0, 0))
}

fn parse_version_tuple(version: &str) -> Result<(i64, i64, i64), AisIngestError> {
    let mut values = [0i64; 3];
    for (index, part) in version.split('.').take(3).enumerate() {
        values[index] = part.trim().parse::<i64>().map_err(|_| {
            AisIngestError::InvalidInput(format!("invalid version component in {version:?}"))
        })?;
    }
    Ok((values[0], values[1], values[2]))
}

/// Legacy `version_to_doc_id`: `("33.117", "20.1.0")` -> `"33117-k10"`.
pub fn version_to_doc_id(doc_number: &str, version: &str) -> Result<String, AisIngestError> {
    let (release, mid, mini) = parse_version_tuple(version)?;
    let release_code = release
        .checked_add(87)
        .and_then(|code| u32::try_from(code).ok())
        .and_then(char::from_u32)
        .ok_or_else(|| AisIngestError::InvalidInput(format!("invalid release {release}")))?;
    Ok(format!(
        "{}-{release_code}{mid}{mini}",
        db_doc_number(doc_number)
    ))
}

/// Legacy `doc_id_to_version`: `"33117-k10"` -> `Some((20, 1, 0))`.
pub fn doc_id_to_version(doc_id: &str) -> Option<(i64, i64, i64)> {
    let version = doc_id.rsplit('-').next()?;
    let mut chars = version.chars();
    let release = chars.next()?;
    let mid = chars.next()?.to_digit(10)?;
    let mini = chars.next()?.to_digit(10)?;
    Some((release as i64 - 87, i64::from(mid), i64::from(mini)))
}

/// Latest edition of a document family present in `doc`, or `None`.
pub fn latest_doc_id(
    conn: &Connection,
    doc_number: &str,
) -> Result<Option<String>, AisIngestError> {
    doc_edition_bound(conn, doc_number, true)
}

/// Earliest edition of a document family present in `doc`, or `None`.
pub fn earliest_doc_id(
    conn: &Connection,
    doc_number: &str,
) -> Result<Option<String>, AisIngestError> {
    doc_edition_bound(conn, doc_number, false)
}

fn doc_edition_bound(
    conn: &Connection,
    doc_number: &str,
    latest: bool,
) -> Result<Option<String>, AisIngestError> {
    let db_number = db_doc_number(doc_number);
    let mut statement = conn.prepare(
        "SELECT doc_id, CAST(release AS TEXT), CAST(mid_v AS TEXT), \
         CAST(min_v AS TEXT) FROM doc WHERE doc_number = ?1",
    )?;
    let rows = statement.query_map([db_number], |row| {
        let doc_id: Option<String> = row.get(0)?;
        let release: Option<String> = row.get(1)?;
        let mid: Option<String> = row.get(2)?;
        let mini: Option<String> = row.get(3)?;
        Ok((doc_id, release, mid, mini))
    })?;
    let parse_bound = |value: Option<String>| -> Result<i64, AisIngestError> {
        value
            .and_then(|text| text.trim().parse::<i64>().ok())
            .ok_or_else(|| AisIngestError::InvalidInput("invalid doc version column".to_owned()))
    };
    let mut best: Option<(String, (i64, i64, i64))> = None;
    for row in rows {
        let (doc_id, release, mid, mini) = row?;
        let Some(doc_id) = doc_id else {
            continue;
        };
        let key = (parse_bound(release)?, parse_bound(mid)?, parse_bound(mini)?);
        let replace = match &best {
            None => true,
            Some((_, best_key)) => {
                if latest {
                    key > *best_key
                } else {
                    key < *best_key
                }
            }
        };
        if replace {
            best = Some((doc_id, key));
        }
    }
    Ok(best.map(|(doc_id, _)| doc_id))
}

/// Whether `doc_id` exists in `doc`.
pub fn doc_exists(conn: &Connection, doc_id: &str) -> Result<bool, AisIngestError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM doc WHERE doc_id = ?1 LIMIT 1",
            [doc_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn row_string(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(number.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    })
}

fn map_scas_test(row: &Row<'_>) -> rusqlite::Result<ScasTest> {
    Ok(ScasTest {
        test_id: row_string(row, 0)?,
        section_nr: row_string(row, 1)?,
        section_title: row_string(row, 2)?,
        threat_refs: row_string(row, 3)?,
        test_name: row_string(row, 4)?,
        req_name: row_string(row, 5)?,
        req_ref: row_string(row, 6)?,
        req_desc: row_string(row, 7)?,
        purpose: row_string(row, 8)?,
        pre_conditions: row_string(row, 9)?,
        exec_steps: row_string(row, 10)?,
        exp_results: row_string(row, 11)?,
        evidence_form: row_string(row, 12)?,
    })
}

/// Tests linked to `doc_id`, ordered by `section_nr`, matching `tests_in_doc`.
pub fn tests_in_doc(conn: &Connection, doc_id: &str) -> Result<Vec<ScasTest>, AisIngestError> {
    let mut statement = conn.prepare(
        "SELECT t.test_id, t.section_nr, t.section_title, t.threat_refs, t.test_name, \
         t.req_name, t.req_ref, t.req_desc, t.purpose, t.pre_conditions, t.exec_steps, \
         t.exp_results, t.evidence_form \
         FROM test t JOIN test_to_doc td ON td.test_id = t.test_id \
         WHERE td.doc_id = ?1 ORDER BY t.section_nr",
    )?;
    let rows = statement.query_map([doc_id], map_scas_test)?;
    let mut tests = Vec::new();
    for row in rows {
        tests.push(row?);
    }
    Ok(tests)
}

fn test_field_value<'a>(test: &'a ScasTest, field: &str) -> &'a str {
    match field {
        "test_id" => test.test_id.as_deref().unwrap_or(""),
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

fn occurrence_of(test: &ScasTest) -> i64 {
    let section = test.section_nr.as_deref().unwrap_or("").trim_end();
    if let Some(without_close) = section.strip_suffix(')') {
        if let Some(open) = without_close.rfind('(') {
            let digits = &without_close[open + 1..];
            if !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()) {
                if let Ok(occurrence) = digits.parse::<i64>() {
                    return occurrence;
                }
            }
        }
    }
    1
}

/// Candidate scoring from legacy `find_test_in_doc`.
///
/// Candidates share the section number exactly or carry a `section(n)`
/// occurrence suffix. Exact normalized test name adds 4, occurrence adds 2;
/// ties keep the earlier query-order candidate.
pub fn find_test_in_doc(
    conn: &Connection,
    doc_id: &str,
    section_nr: &str,
    occurrence: Option<i64>,
    test_name: &str,
) -> Result<Option<TestMatch>, AisIngestError> {
    let tests = tests_in_doc(conn, doc_id)?;
    let prefix = format!("{section_nr}(");
    let target_name = normalize_match(test_name);
    let mut candidates: Vec<(i64, usize, ScasTest, String)> = Vec::new();
    for (index, test) in tests
        .into_iter()
        .filter(|test| {
            let candidate_section = test.section_nr.as_deref().unwrap_or("");
            candidate_section == section_nr || candidate_section.starts_with(&prefix)
        })
        .enumerate()
    {
        let mut score = 0i64;
        let mut methods: Vec<&str> = Vec::new();
        if !test_name.is_empty()
            && normalize_match(test.test_name.as_deref().unwrap_or("")) == target_name
        {
            score += 4;
            methods.push("test_name");
        }
        if let Some(expected_occurrence) = occurrence {
            if occurrence_of(&test) == expected_occurrence {
                score += 2;
                methods.push("occurrence");
            }
        }
        let method = if methods.is_empty() {
            "section_only".to_owned()
        } else {
            methods.join("+")
        };
        candidates.push((score, index, test, method));
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    candidates.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    let Some((score, _, test, method)) = candidates.into_iter().next() else {
        return Ok(None);
    };
    Ok(Some(TestMatch {
        test,
        method,
        score,
    }))
}

fn no_link(
    refinement: &AisRefinementExtraction,
    doc_id: Option<String>,
    test_id: Option<String>,
    method: String,
    field_ratios: BTreeMap<String, f64>,
) -> StoredAisLink {
    StoredAisLink {
        refinement_id: refinement.refinement_id.clone(),
        doc_id,
        test_id,
        match_method: method,
        match_ratio: 0.0,
        field_ratios,
    }
}

/// Link a refinement to its baseline test using the legacy edition fallbacks
/// and normalized field similarity.
pub fn link_refinement(
    conn: &Connection,
    refinement: &AisRefinementExtraction,
) -> Result<StoredAisLink, AisIngestError> {
    let mut method_prefix;
    let mut target_doc: Option<String>;
    if !refinement.valid_as_of.is_empty() {
        let computed = version_to_doc_id(&refinement.doc_number, &refinement.valid_as_of)?;
        method_prefix = format!("valid_as_of={}", refinement.valid_as_of);
        if doc_exists(conn, &computed)? {
            target_doc = Some(computed);
        } else {
            let earliest = earliest_doc_id(conn, &refinement.doc_number)?;
            let Some(earliest) = earliest else {
                return Ok(no_link(
                    refinement,
                    None,
                    None,
                    format!("{method_prefix}; doc_missing:{computed}"),
                    BTreeMap::new(),
                ));
            };
            method_prefix = format!(
                "{method_prefix}; doc_missing:{} {} fallback_earliest={earliest}",
                refinement.doc_number, refinement.valid_as_of
            );
            target_doc = Some(earliest);
        }
    } else {
        method_prefix = "valid_as_of=missing; latest".to_owned();
        let latest = latest_doc_id(conn, &refinement.doc_number)?;
        let Some(latest) = latest else {
            return Ok(no_link(
                refinement,
                None,
                None,
                format!("{method_prefix}; doc_missing"),
                BTreeMap::new(),
            ));
        };
        target_doc = Some(latest);
    }
    let Some(mut target_doc_id) = target_doc.take() else {
        return Ok(no_link(
            refinement,
            None,
            None,
            format!("{method_prefix}; doc_missing"),
            BTreeMap::new(),
        ));
    };

    let mut found = find_test_in_doc(
        conn,
        &target_doc_id,
        &refinement.section_nr,
        refinement.occurrence,
        &refinement.test_name,
    )?;
    let mut test_method = found
        .as_ref()
        .map(|matched| matched.method.clone())
        .unwrap_or_else(|| "not_found".to_owned());
    if found.is_none() {
        if let Some(latest) = latest_doc_id(conn, &refinement.doc_number)? {
            if latest != target_doc_id {
                if let Some(second) = find_test_in_doc(
                    conn,
                    &latest,
                    &refinement.section_nr,
                    refinement.occurrence,
                    &refinement.test_name,
                )? {
                    let second_method = second.method.clone();
                    target_doc_id = latest;
                    found = Some(second);
                    test_method = format!("{second_method}; fallback_latest");
                }
            }
        }
    }

    let Some(found) = found else {
        return Ok(no_link(
            refinement,
            Some(target_doc_id),
            None,
            format!("{method_prefix}; {test_method}"),
            BTreeMap::new(),
        ));
    };

    let mut field_ratios: BTreeMap<String, f64> = BTreeMap::new();
    for (field_name, field) in &refinement.fields {
        let db_value = normalise_for_compare(test_field_value(&found.test, field_name));
        let baseline_value = normalise_for_compare(&field.baseline);
        if !db_value.is_empty() && !baseline_value.is_empty() {
            field_ratios.insert(
                field_name.clone(),
                sequence_ratio(&db_value, &baseline_value),
            );
        }
    }
    let mean_ratio = if field_ratios.is_empty() {
        0.0
    } else {
        field_ratios.values().sum::<f64>() / field_ratios.len() as f64
    };
    Ok(StoredAisLink {
        refinement_id: refinement.refinement_id.clone(),
        doc_id: Some(target_doc_id),
        test_id: Some(found.test.test_id().to_owned()),
        match_method: format!("{method_prefix}; {test_method}"),
        match_ratio: mean_ratio,
        field_ratios,
    })
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<(), AisIngestError> {
    let sql = format!("PRAGMA table_info({table})");
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    let mut present = false;
    for row in rows {
        if row?.eq_ignore_ascii_case(column) {
            present = true;
            break;
        }
    }
    if !present {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {declaration}"),
            [],
        )?;
    }
    Ok(())
}

/// Create the five legacy AIS tables and migrate older span/link tables.
///
/// Does not commit; the caller owns transaction/commit policy.
pub fn ensure_ais_schema(conn: &Connection) -> Result<(), AisIngestError> {
    conn.execute_batch(AIS_SCHEMA)?;
    ensure_column(conn, "ais_refinement_span", "token_start", "INTEGER")?;
    ensure_column(conn, "ais_refinement_link", "field_ratios", "TEXT")?;
    Ok(())
}

fn round_to_3(value: f64) -> f64 {
    format!("{value:.3}").parse::<f64>().unwrap_or(value)
}

/// Serialize per-field ratios like Python `json.dumps(...,
/// ensure_ascii=False, sort_keys=True)` (sorted keys, default spaces, UTF-8).
pub fn field_ratios_json(ratios: &BTreeMap<String, f64>) -> Result<String, AisIngestError> {
    let mut out = String::from("{");
    for (index, (key, value)) in ratios.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&serde_json::to_string(key)?);
        out.push_str(": ");
        out.push_str(&serde_json::to_string(value)?);
    }
    out.push('}');
    Ok(out)
}

fn usize_to_i64(value: usize, name: &str) -> Result<i64, AisIngestError> {
    i64::try_from(value)
        .map_err(|_| AisIngestError::InvalidInput(format!("{name} exceeds i64 range")))
}

/// Store parsed refinements, their fields/spans and their baseline links.
///
/// Does not commit; the caller owns transaction/commit policy.
pub fn store_refinements(
    conn: &Connection,
    ais_version: &str,
    ais_date: &str,
    source_file: &str,
    sha256: &str,
    refinements: &[AisRefinementExtraction],
) -> Result<Vec<StoredAisLink>, AisIngestError> {
    ensure_ais_schema(conn)?;
    conn.execute(
        "INSERT OR IGNORE INTO ais_doc(ais_version, ais_date, source_file, sha256) \
         VALUES(?1,?2,?3,?4)",
        params![ais_version, ais_date, source_file, sha256],
    )?;
    let mut links = Vec::with_capacity(refinements.len());
    for refinement in refinements {
        conn.execute(
            "INSERT OR REPLACE INTO ais_refinement\
             (ais_version, sha256, refinement_id, doc_number, section_nr, occurrence, \
              section_title, valid_as_of, test_name) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                ais_version,
                sha256,
                refinement.refinement_id,
                refinement.doc_number,
                refinement.section_nr,
                refinement.occurrence,
                refinement.section_title,
                refinement.valid_as_of,
                refinement.test_name
            ],
        )?;
        conn.execute(
            "DELETE FROM ais_refinement_field \
             WHERE ais_version = ?1 AND sha256 = ?2 AND refinement_id = ?3",
            params![ais_version, sha256, refinement.refinement_id],
        )?;
        conn.execute(
            "DELETE FROM ais_refinement_span \
             WHERE ais_version = ?1 AND sha256 = ?2 AND refinement_id = ?3",
            params![ais_version, sha256, refinement.refinement_id],
        )?;
        for (field_name, field) in &refinement.fields {
            conn.execute(
                "INSERT OR REPLACE INTO ais_refinement_field\
                 (ais_version, sha256, refinement_id, field, baseline_text, \
                  refined_text, plain_text) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    ais_version,
                    sha256,
                    refinement.refinement_id,
                    field_name,
                    field.baseline,
                    field.refined,
                    field.plain
                ],
            )?;
        }
        let mut counters: BTreeMap<String, i64> = BTreeMap::new();
        for span in &refinement.spans {
            let counter = counters.entry(span.field.clone()).or_insert(0);
            *counter += 1;
            let seq_no = *counter;
            let kind = match span.kind {
                RulingMark::Strike => "strike",
                RulingMark::Underline => "underline",
            };
            conn.execute(
                "INSERT OR REPLACE INTO ais_refinement_span\
                 (ais_version, sha256, refinement_id, field, kind, text, \
                  baseline_start, baseline_end, seq_no, token_start) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    ais_version,
                    sha256,
                    refinement.refinement_id,
                    span.field,
                    kind,
                    span.text,
                    usize_to_i64(span.baseline_start, "baseline_start")?,
                    usize_to_i64(span.baseline_end, "baseline_end")?,
                    seq_no,
                    usize_to_i64(span.token_start, "token_start")?
                ],
            )?;
        }
        let link = link_refinement(conn, refinement)?;
        let field_ratios = field_ratios_json(&link.field_ratios)?;
        conn.execute(
            "INSERT OR REPLACE INTO ais_refinement_link\
             (ais_version, sha256, refinement_id, doc_id, test_id, match_method, \
              match_ratio, field_ratios) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                ais_version,
                sha256,
                refinement.refinement_id,
                link.doc_id.as_deref().unwrap_or(""),
                link.test_id.as_deref().unwrap_or(""),
                link.match_method,
                round_to_3(link.match_ratio),
                field_ratios
            ],
        )?;
        links.push(link);
    }
    Ok(links)
}

/// Lowercase hex SHA-256 digest of bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Parse an IR and store its refinements. Does not commit.
pub fn ingest_ais_ir(
    conn: &Connection,
    ir: &DocumentIr,
    source_file: &str,
    sha256: &str,
    ais_version_override: Option<&str>,
    ais_date_override: Option<&str>,
) -> Result<IngestedAis, AisIngestError> {
    let parsed = parse_ais_ir(ir)?;
    ingest_parsed(
        conn,
        parsed,
        source_file,
        sha256,
        ais_version_override,
        ais_date_override,
    )
}

fn ingest_parsed(
    conn: &Connection,
    parsed: ParsedAis,
    source_file: &str,
    sha256: &str,
    ais_version_override: Option<&str>,
    ais_date_override: Option<&str>,
) -> Result<IngestedAis, AisIngestError> {
    let version = ais_version_override
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or(parsed.ais_version);
    let date = ais_date_override
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or(parsed.ais_date);
    let links = store_refinements(
        conn,
        &version,
        &date,
        source_file,
        sha256,
        &parsed.refinements,
    )?;
    Ok(IngestedAis {
        ais_version: version,
        ais_date: date,
        source_file: source_file.to_owned(),
        sha256: sha256.to_owned(),
        refinements: parsed.refinements,
        links,
    })
}

/// Read a PDF, parse its IR, hash its bytes and store refinements. Does not
/// commit; the caller owns transaction/commit policy.
pub fn ingest_ais_pdf(
    conn: &Connection,
    pdf_path: impl AsRef<Path>,
    ais_version_override: Option<&str>,
    ais_date_override: Option<&str>,
) -> Result<IngestedAis, AisIngestError> {
    let path = pdf_path.as_ref();
    let bytes = fs::read(path).map_err(|source| IrError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let sha256 = sha256_hex(&bytes);
    let ir = parse_pdf(&bytes)?;
    let source_file = path.display().to_string();
    ingest_ais_ir(
        conn,
        &ir,
        &source_file,
        &sha256,
        ais_version_override,
        ais_date_override,
    )
}
