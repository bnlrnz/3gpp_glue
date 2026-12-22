//! Structured document IR shared by the DOCX and PDF ingestion adapters.
//!
//! The legacy SCAS processor converted DOCX files to Markdown with pandoc and
//! PDFs to Markdown with PyMuPDF before running a regular-expression based
//! field parser. This module defines the typed intermediate representation
//! that replaces the Markdown intermediate:
//!
//! - block-level content: headings with byte ranges, paragraphs with styled
//!   spans and optional `Label: value` extraction, page breaks and tables with
//!   cells (and label/value extraction);
//! - positioned text tokens and thin ruling lines preserved for layout-aware
//!   consumers (AIS strike/underline detection and Verzeichnisse tables);
//! - helper views for reconstructed plain text/Markdown, headings and labeled
//!   fields, plus the legacy AIS ruling classification and Verzeichnisse
//!   spec/version extraction rules.
//!
//! All types are pure data (`Serialize`/`Deserialize`, `Clone`, `Debug`,
//! `PartialEq`) so fixtures can be replayed as exact JSON goldens.

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum length of a field label accepted by [`split_label_value`].
const MAX_LABEL_LEN: usize = 40;

/// Typed errors from document adapters and the `.doc` conversion boundary.
#[derive(Debug, Error)]
pub enum IrError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid or corrupt ZIP archive: {0}")]
    InvalidZip(String),

    #[error("unsafe ZIP member path: {0}")]
    UnsafeZipPath(String),

    #[error("ZIP archive limit exceeded: {0}")]
    ZipLimitExceeded(String),

    #[error("DOCX archive is missing required part {0}")]
    MissingDocxPart(&'static str),

    #[error("invalid DOCX XML: {0}")]
    Xml(String),

    #[error("invalid or unsupported PDF: {0}")]
    InvalidPdf(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),
}

/// Result type for IR adapters.
pub type IrResult<T> = Result<T, IrError>;

/// Semantic version of the serialized IR shape.
pub const IR_SCHEMA_VERSION: u32 = 1;

/// Metadata extracted alongside the document body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DocumentMetadata {
    /// Document title when the source carries one (e.g. DOCX core properties).
    pub title: Option<String>,
    /// Number of heading blocks in the document.
    pub section_count: usize,
    /// Number of pages in the source document.
    pub page_count: u32,
}

/// Byte range of a block in [`DocumentIr::plain_text`] plus its 1-based page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IrRange {
    pub start: usize,
    pub end: usize,
    pub page: u32,
}

/// A styled inline run/span inside a paragraph or table cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IrSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// Source style/font identifier when available.
    pub style: Option<String>,
}

impl IrSpan {
    /// Plain span with no formatting.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

/// One table cell with positional and optional label/value extraction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IrTableCell {
    pub text: String,
    pub label: Option<String>,
    pub value: Option<String>,
    /// Zero-based row index inside the table.
    pub row: usize,
    /// Zero-based column index inside the row.
    pub col: usize,
}

/// One table row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IrTableRow {
    pub cells: Vec<IrTableCell>,
}

/// Block-level IR element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IrBlock {
    Heading {
        level: u8,
        text: String,
        /// Leading clause/section number parsed from the text, when present.
        number: Option<String>,
        range: IrRange,
    },
    Paragraph {
        text: String,
        style: Option<String>,
        label: Option<String>,
        value: Option<String>,
        runs: Vec<IrSpan>,
        range: IrRange,
    },
    PageBreak {
        /// 1-based page that starts after this break.
        page: u32,
    },
    Table {
        rows: Vec<IrTableRow>,
        range: IrRange,
    },
}

impl IrBlock {
    /// Text contributed to [`DocumentIr::plain_text`] (page breaks contribute
    /// no text).
    fn plain_text(&self) -> Option<String> {
        match self {
            Self::Heading { text, .. } | Self::Paragraph { text, .. } => Some(text.clone()),
            Self::PageBreak { .. } => None,
            Self::Table { rows, .. } => Some(table_plain_text(rows)),
        }
    }

    /// Page associated with this block, if any.
    pub fn page(&self) -> Option<u32> {
        match self {
            Self::Heading { range, .. }
            | Self::Paragraph { range, .. }
            | Self::Table { range, .. } => Some(range.page),
            Self::PageBreak { .. } => None,
        }
    }
}

fn table_plain_text(rows: &[IrTableRow]) -> String {
    rows.iter()
        .map(|row| {
            row.cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A classified AIS ruling mark for a positioned token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RulingMark {
    Strike,
    Underline,
}

/// Positioned text fragment extracted from a PDF content stream.
///
/// Coordinates are PDF user-space units with the origin at the bottom-left of
/// the page; `y` is the bottom of the estimated glyph box and `height` is the
/// font size (so the top is `y + height`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionedToken {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub page: u32,
    pub font: Option<String>,
    pub font_size: Option<f64>,
    pub mark: Option<RulingMark>,
}

/// A thin geometric ruling line (horizontal in the current prototype).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RulingLine {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    pub page: u32,
}

impl RulingLine {
    /// Smaller x coordinate.
    pub fn min_x(&self) -> f64 {
        self.x1.min(self.x2)
    }

    /// Larger x coordinate.
    pub fn max_x(&self) -> f64 {
        self.x1.max(self.x2)
    }

    /// Mean y coordinate of the ruling.
    pub fn y(&self) -> f64 {
        (self.y1 + self.y2) / 2.0
    }
}

/// Reconstructed reading-order line derived from positioned tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionedLine {
    pub page: u32,
    pub y: f64,
    pub text: String,
    pub tokens: Vec<PositionedToken>,
}

/// Complete structured document IR plus layout data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DocumentIr {
    pub schema_version: u32,
    pub metadata: DocumentMetadata,
    pub blocks: Vec<IrBlock>,
    #[serde(default)]
    pub tokens: Vec<PositionedToken>,
    #[serde(default)]
    pub rulings: Vec<RulingLine>,
}

/// A labeled field extracted from paragraph/cell text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedField {
    pub label: String,
    pub value: String,
    pub page: u32,
    pub range: IrRange,
}

/// A span inside an AIS refinement field derived from marked tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisMarkedSpan {
    pub kind: RulingMark,
    pub text: String,
    pub baseline_start: usize,
    pub baseline_end: usize,
    pub token_start: usize,
    pub token_end: usize,
}

/// Baseline/refined/plain text of one AIS field with marked spans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AisFieldText {
    /// All text with strike/underline marks ignored (audit trail).
    pub plain: String,
    /// Underlined spans removed (the original SCAS wording).
    pub baseline: String,
    /// Struck spans removed (the effective BSI wording).
    pub refined: String,
    pub spans: Vec<AisMarkedSpan>,
}

/// One `spec, version` row extracted from a Verzeichnisse PDF.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerzeichnisseRow {
    pub spec: String,
    pub version: String,
}

/// Canonical field labels recognized by the legacy SCAS/AIS/ETSI parser.
pub const KNOWN_FIELD_LABELS: &[&str] = &[
    "Requirement Name",
    "Requirement Reference",
    "Requirement References",
    "Requirement Description",
    "Threat Reference",
    "Threat References",
    "Test Name",
    "Test Name / ID",
    "Purpose",
    "Pre-Condition",
    "Pre-Conditions",
    "Execution Step",
    "Execution Steps",
    "Expected Results",
    "Expected format of evidence",
    "Expected Evidence",
    "Evidence",
    "Test case",
    "Procedure and execution steps",
];

/// Collapse all whitespace runs to single spaces and trim.
pub fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_label(label: &str) -> String {
    collapse_ws(label).to_ascii_lowercase()
}

/// Whether a known label is a preamble/wrapper line rather than a data field.
pub fn is_preamble_label(label: &str) -> bool {
    matches!(
        normalize_label(label).as_str(),
        "test case" | "procedure and execution steps"
    )
}

/// Split a known legacy `Label: value` line into `(label, value)`.
///
/// Matching is case-insensitive on the known label list and preserves the
/// label casing present in the source. Lines without a colon or with an
/// unknown label return `None`.
pub fn split_label_value(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    let colon = trimmed.find(':')?;
    let raw_label = trimmed[..colon].trim();
    if raw_label.is_empty() || raw_label.len() > MAX_LABEL_LEN {
        return None;
    }
    let normalized = normalize_label(raw_label);
    if !KNOWN_FIELD_LABELS
        .iter()
        .any(|known| normalize_label(known) == normalized)
    {
        return None;
    }
    let value = trimmed[colon + 1..].trim().to_string();
    Some((raw_label.to_string(), value))
}

/// Parse a leading clause/section number from a heading (`"4.2.1 Title"`).
pub fn extract_heading_number(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    if token.is_empty()
        || !token.chars().all(|c| c.is_ascii_digit() || c == '.')
        || !token.chars().any(|c| c.is_ascii_digit())
        || token.starts_with('.')
        || token.ends_with('.')
        || token.contains("..")
    {
        return None;
    }
    Some(token.to_string())
}

/// Build an `IrSpan` list from a single text segment.
pub fn plain_runs(text: &str) -> Vec<IrSpan> {
    vec![IrSpan::plain(text)]
}

impl DocumentIr {
    /// Create empty IR with the current schema version.
    pub fn new() -> Self {
        Self {
            schema_version: IR_SCHEMA_VERSION,
            ..Self::default()
        }
    }

    /// Reconstruct plain text (blocks joined by newlines). Striped heading
    /// markers are not included; use [`DocumentIr::markdown`] for the debug
    /// Markdown view.
    pub fn plain_text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(IrBlock::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Reconstruct a Markdown debug/export view (not the canonical IR).
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if !out.is_empty() {
                out.push('\n');
            }
            match block {
                IrBlock::Heading { level, text, .. } => {
                    let hashes = "#".repeat(usize::from((*level).clamp(1, 6)));
                    out.push_str(&hashes);
                    out.push(' ');
                    out.push_str(text);
                }
                IrBlock::Paragraph { text, .. } => out.push_str(text),
                IrBlock::PageBreak { .. } => out.push_str("\n---\n"),
                IrBlock::Table { rows, .. } => {
                    if let Some((first, rest)) = rows.split_first() {
                        let cells: Vec<&str> =
                            first.cells.iter().map(|cell| cell.text.as_str()).collect();
                        out.push_str("| ");
                        out.push_str(&cells.join(" | "));
                        out.push_str(" |");
                        if !cells.is_empty() {
                            out.push('\n');
                            out.push('|');
                            for _ in &cells {
                                out.push_str(" --- |");
                            }
                        }
                        for row in rest {
                            out.push('\n');
                            let cells: Vec<&str> =
                                row.cells.iter().map(|cell| cell.text.as_str()).collect();
                            out.push_str("| ");
                            out.push_str(&cells.join(" | "));
                            out.push_str(" |");
                        }
                    }
                }
            }
        }
        out
    }

    /// All heading blocks in document order.
    pub fn headings(&self) -> Vec<&IrBlock> {
        self.blocks
            .iter()
            .filter(|block| matches!(block, IrBlock::Heading { .. }))
            .collect()
    }

    /// Extract labeled fields from paragraphs and table cells in order.
    pub fn fields(&self) -> Vec<ExtractedField> {
        let mut fields = Vec::new();
        for block in &self.blocks {
            match block {
                IrBlock::Paragraph {
                    label: Some(label),
                    value: Some(value),
                    range,
                    ..
                } => fields.push(ExtractedField {
                    label: label.clone(),
                    value: value.clone(),
                    page: range.page,
                    range: *range,
                }),
                IrBlock::Table { rows, range } => {
                    for row in rows {
                        for cell in &row.cells {
                            if let (Some(label), Some(value)) = (&cell.label, &cell.value) {
                                fields.push(ExtractedField {
                                    label: label.clone(),
                                    value: value.clone(),
                                    page: range.page,
                                    range: *range,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        fields
    }

    /// Reconstruct reading-order lines from positioned tokens.
    pub fn lines(&self) -> Vec<PositionedLine> {
        let mut by_page: BTreeMap<u32, Vec<&PositionedToken>> = BTreeMap::new();
        for token in &self.tokens {
            by_page.entry(token.page).or_default().push(token);
        }
        let mut lines = Vec::new();
        for (page, mut tokens) in by_page {
            tokens.sort_by(|a, b| {
                let a_top = a.y + a.height;
                let b_top = b.y + b.height;
                b_top
                    .total_cmp(&a_top)
                    .then_with(|| a.x.total_cmp(&b.x))
                    .then_with(|| a.text.cmp(&b.text))
            });
            let mut current: Vec<PositionedToken> = Vec::new();
            let mut current_top = 0.0_f64;
            let push_line = |line_tokens: &mut Vec<PositionedToken>,
                             lines: &mut Vec<PositionedLine>| {
                if line_tokens.is_empty() {
                    return;
                }
                line_tokens.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.text.cmp(&b.text)));
                let text = line_text(line_tokens);
                let y = line_tokens.first().map(|token| token.y).unwrap_or_default();
                lines.push(PositionedLine {
                    page,
                    y,
                    text,
                    tokens: std::mem::take(line_tokens),
                });
            };
            for token in tokens {
                let top = token.y + token.height;
                if current.is_empty() {
                    current_top = top;
                } else if (top - current_top).abs() > 2.0 {
                    push_line(&mut current, &mut lines);
                    current_top = top;
                }
                current.push(token.clone());
            }
            push_line(&mut current, &mut lines);
        }
        lines
    }
}

fn line_text(tokens: &[PositionedToken]) -> String {
    let mut out = String::new();
    let mut prev_right: Option<f64> = None;
    let mut prev_height = 0.0_f64;
    for token in tokens {
        if token.text.is_empty() {
            continue;
        }
        if let Some(right) = prev_right {
            let gap = token.x - right;
            let threshold = 0.2 * prev_height.max(token.height).max(1.0);
            let boundary_space = out.chars().last().is_some_and(char::is_whitespace)
                || token.text.chars().next().is_some_and(char::is_whitespace);
            if gap > threshold && !boundary_space {
                out.push(' ');
            }
        }
        out.push_str(&token.text);
        let right = token.x + token.width;
        prev_right = Some(prev_right.map_or(right, |prev| prev.max(right)));
        prev_height = if prev_height == 0.0 {
            token.height
        } else {
            prev_height.max(token.height)
        };
    }
    out
}

fn table_range(rows: &[IrTableRow]) -> String {
    table_plain_text(rows)
}

/// Recompute block byte ranges, section count and schema version after an
/// adapter has assembled the blocks.
pub fn finalize_ir(ir: &mut DocumentIr) {
    ir.schema_version = IR_SCHEMA_VERSION;
    let mut offset = 0usize;
    let mut first = true;
    let mut headings = 0usize;
    for block in &mut ir.blocks {
        match block {
            IrBlock::Heading { range, text, .. } => {
                headings += 1;
                if !first {
                    offset += 1;
                }
                let start = offset;
                offset += text.len();
                range.start = start;
                range.end = offset;
                first = false;
            }
            IrBlock::Paragraph { range, text, .. } => {
                if !first {
                    offset += 1;
                }
                let start = offset;
                offset += text.len();
                range.start = start;
                range.end = offset;
                first = false;
            }
            IrBlock::Table { rows, range } => {
                if !first {
                    offset += 1;
                }
                let text = table_range(rows);
                let start = offset;
                offset += text.len();
                range.start = start;
                range.end = offset;
                first = false;
            }
            IrBlock::PageBreak { .. } => {}
        }
    }
    ir.metadata.section_count = headings;
}

/// Classify positioned tokens as `Strike` / `Underline` from ruling geometry.
///
/// Mirrors legacy `ais_extractor._char_mark` using top-down ratios relative to
/// the token glyph box: a ruling at 35-75% from the top is a strike, at
/// 75-120% (baseline) is an underline. A ruling covers a token when the token
/// horizontal centre lies within the ruling's x range (with 1 pt tolerance).
pub fn classify_token_marks(tokens: &mut [PositionedToken], rulings: &[RulingLine]) {
    for token in tokens {
        if token.height <= 0.0 {
            token.mark = None;
            continue;
        }
        let cx = token.x + token.width / 2.0;
        let top = token.y + token.height;
        let mut mark = None;
        for line in rulings.iter().filter(|line| line.page == token.page) {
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
        token.mark = mark;
    }
}

fn tokens_to_marked_chars(tokens: &[PositionedToken]) -> Vec<(char, Option<RulingMark>)> {
    let mut chars = Vec::new();
    let mut prev_right: Option<f64> = None;
    let mut prev_height = 0.0_f64;
    let mut prev_was_space = true;
    for token in tokens {
        if token.text.is_empty() {
            continue;
        }
        if let Some(right) = prev_right {
            let gap = token.x - right;
            let threshold = 0.2 * prev_height.max(token.height).max(1.0);
            let next_is_space = token.text.chars().next().is_some_and(char::is_whitespace);
            if gap > threshold && !prev_was_space && !next_is_space {
                chars.push((' ', None));
            }
        }
        for ch in token.text.chars() {
            chars.push((ch, token.mark));
            prev_was_space = ch.is_whitespace();
        }
        let right = token.x + token.width;
        prev_right = Some(prev_right.map_or(right, |prev| prev.max(right)));
        prev_height = if prev_height == 0.0 {
            token.height
        } else {
            prev_height.max(token.height)
        };
    }
    chars
}

fn collapse_marked(chars: &[(char, Option<RulingMark>)], skip: Option<RulingMark>) -> String {
    let text: String = chars
        .iter()
        .filter(|(_, mark)| !skip.is_some_and(|kind| *mark == Some(kind)))
        .map(|(ch, _)| *ch)
        .collect();
    collapse_ws(&text)
}

fn token_count_before(chars: &[(char, Option<RulingMark>)], end: usize) -> usize {
    let prefix: String = chars[..end]
        .iter()
        .filter(|(_, mark)| *mark != Some(RulingMark::Underline))
        .map(|(ch, _)| *ch)
        .collect();
    prefix.split_whitespace().count()
}

fn token_start_position(baseline: &str, token_index: usize) -> usize {
    let mut current_index = 0usize;
    let mut previous_whitespace = true;
    for (offset, ch) in baseline.char_indices() {
        if ch.is_whitespace() {
            previous_whitespace = true;
            continue;
        }
        if previous_whitespace {
            if current_index == token_index {
                return offset;
            }
            current_index += 1;
            previous_whitespace = false;
        }
    }
    baseline.len()
}

/// Derive AIS baseline/refined/plain field text and marked spans from one
/// field's positioned tokens.
pub fn ais_field_from_tokens(tokens: &[PositionedToken]) -> AisFieldText {
    let mut chars = tokens_to_marked_chars(tokens);
    while chars.first().is_some_and(|(ch, _)| ch.is_whitespace()) {
        chars.remove(0);
    }
    while chars.last().is_some_and(|(ch, _)| ch.is_whitespace()) {
        chars.pop();
    }
    if chars.is_empty() {
        return AisFieldText::default();
    }

    let plain = collapse_marked(&chars, None);
    let baseline = collapse_marked(&chars, Some(RulingMark::Underline));
    let refined = collapse_marked(&chars, Some(RulingMark::Strike));

    let mut raw_runs: Vec<(RulingMark, usize, usize)> = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        let Some(kind) = chars[index].1 else {
            index += 1;
            continue;
        };
        let start = index;
        while index < chars.len() && chars[index].1 == Some(kind) {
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
                    .all(|(ch, _)| ch.is_whitespace())
            {
                last.2 = end;
                continue;
            }
        }
        merged.push((kind, start, end));
    }

    let mut spans = Vec::new();
    for (kind, start, end) in merged {
        let text: String = chars[start..end].iter().map(|(ch, _)| *ch).collect();
        let text = collapse_ws(&text);
        if text.is_empty() {
            continue;
        }
        let token_start = token_count_before(&chars, start);
        let token_end = if kind == RulingMark::Strike {
            token_start + text.split_whitespace().count()
        } else {
            token_start
        };
        let (baseline_start, baseline_end) = match kind {
            RulingMark::Strike => {
                let pos = baseline.find(&text).unwrap_or_else(|| {
                    text.split_whitespace()
                        .find_map(|word| baseline.find(word))
                        .unwrap_or(0)
                });
                let end = (pos + text.len()).min(baseline.len());
                (pos.min(baseline.len()), end)
            }
            RulingMark::Underline => {
                let pos = token_start_position(&baseline, token_start);
                (pos, pos)
            }
        };
        spans.push(AisMarkedSpan {
            kind,
            text,
            baseline_start,
            baseline_end,
            token_start,
            token_end,
        });
    }

    AisFieldText {
        plain,
        baseline,
        refined,
        spans,
    }
}

/// Extract Verzeichnisse `spec -> version` rows from positioned lines.
///
/// Mirrors `nesas_report.parse_verzeichnisse_pdf`: locate chapter
/// `3.1.2.5.5` (with `Technische Spezifikationen`), restrict to the segment
/// before `3.1.3`, and capture the first plausible version after each
/// `TS/TR <nn.nnn>` or `NFV-SEC <nnn>` spec key. First occurrence per key wins.
pub fn extract_verzeichnisse_versions(ir: &DocumentIr) -> Vec<VerzeichnisseRow> {
    let lines = ir.lines();
    let mut start = None;
    for (index, line) in lines.iter().enumerate() {
        if !line.text.contains("3.1.2.5.5") {
            continue;
        }
        let same_line = line.text.contains("Technische Spezifikationen");
        let next_line = lines
            .get(index + 1)
            .is_some_and(|next| next.text.contains("Technische Spezifikationen"));
        if same_line || next_line {
            start = Some(index);
            break;
        }
    }
    let Some(start) = start else {
        return Vec::new();
    };
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| line.text.contains("3.1.3"))
        .map(|(index, _)| index)
        .unwrap_or(lines.len());
    let segment = &lines[start + 1..end];

    let spec_re = Regex::new(r"\b(TS|TR)\s+(\d{2}\.\d{3})\b|\b(NFV-SEC\s+\d{3})\b")
        .expect("static spec regex");
    let version_re = Regex::new(r"\b(\d+\.\d+\.\d+)\b").expect("static version regex");

    let mut rows: Vec<VerzeichnisseRow> = Vec::new();
    for (line_index, line) in segment.iter().enumerate() {
        for spec_match in spec_re.find_iter(&line.text) {
            if !spec_match.as_str().starts_with("NFV-SEC")
                && !spec_match.as_str().starts_with("TS")
                && !spec_match.as_str().starts_with("TR")
            {
                continue;
            }
            let spec = collapse_ws(spec_match.as_str());
            if rows.iter().any(|existing| existing.spec == spec) {
                continue;
            }
            let after = &line.text[spec_match.end()..];
            let mut version = first_plausible_version(&version_re, after);
            if version.is_none() {
                if let Some(next) = segment.get(line_index + 1) {
                    if !spec_re.is_match(&next.text) {
                        version = first_plausible_version(&version_re, &next.text);
                    }
                }
            }
            if let Some(version) = version {
                rows.push(VerzeichnisseRow { spec, version });
            }
        }
    }
    rows
}

fn first_plausible_version(version_re: &Regex, text: &str) -> Option<String> {
    for candidate in version_re.find_iter(text) {
        let parts: Vec<u32> = candidate
            .as_str()
            .split('.')
            .filter_map(|part| part.parse::<u32>().ok())
            .collect();
        if parts.len() != 3 || parts[2] > 31 || parts[0] > 31 {
            continue;
        }
        return Some(candidate.as_str().to_string());
    }
    None
}
