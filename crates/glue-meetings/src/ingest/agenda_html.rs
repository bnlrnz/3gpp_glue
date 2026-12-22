//! Policy-driven parser for the legacy Mirko agenda/allocation HTML table
//! (`AgendaWithTdocAllocation_*.htm`).
//!
//! This module ports the normalization, tolerant table parsing and row
//! interpretation rules of legacy `mirko.ingest.agenda_html`, while replacing
//! the hard-coded SA3 TDoc regex, column names, vocabularies and aliases with
//! the session's four-part policy ([`SessionPolicy`]).
//!
//! # Legacy quirks preserved
//!
//! * TDoc cells may use U+2011 (non-breaking hyphen), numeric entities such as
//!   `&#x2011;`, NBSP/non-breaking space padding, or `S3`/`S2` separators.
//! * `Agenda`/`Topic` are populated on the first row of a section and empty on
//!   continuation rows; continuation rows inherit the last seen values.
//! * `Treated` starts with `Yes`/`No`; free-text notes either follow in the
//!   cell or live in `<span class="tooltiptext">...</span>`.
//! * Some `<TD>` cells are mis-closed with `</TH>` and header `<TH>` cells may
//!   appear without an enclosing `<TR>`.
//! * Row interpretation relies only on normalized cell text, anchors and notes,
//!   so the same [`interpret_rows`] implementation is shared with the Excel
//!   allocation parser (S6-14).
//!
//! Lineage edge derivation (revision/merge/LS edges and duplicate/target/
//! baseline issues) is intentionally **not** performed here; S6-12 owns
//! `ingest::agenda_lineage`. This module only emits the `inferred_open` issue
//! produced while interpreting a row whose decision cell is empty.
//!
//! # Policy behavior
//!
//! * Column headers are resolved with [`AgendaDialect::resolve_column_key`]
//!   (policy header aliases). If the header row length differs from the parsed
//!   cell count or does not contain `agenda`, `topic` and `tdoc`, the legacy
//!   fixed-column fallback (`dialect.fixed_columns`) is used.
//! * TDoc values are canonicalized with [`TdocLexicalPolicy`] in
//!   [`TextContext::Agenda`], so a session accepts only its configured family
//!   and digit widths. Full forms are accepted in any year; bare numeric forms
//!   are never accepted in agenda text.
//! * Decision/type/for-action normalization delegates to the dialect's
//!   vocabularies/aliases. The SA3 default preserves legacy aliases; the
//!   generic (SA2/SA1/unknown) dialect passes normalized values through (with
//!   decisions lowercased by [`AgendaDialect::normalize_decision`]).
//!
//! # Encoding fallback
//!
//! [`parse_agenda_html_bytes`] follows this exact chain:
//!
//! 1. An explicit `encoding_override` is decoded with the named encoding
//!    (`utf-8`, `utf-8-sig`, `windows-1252`/`cp1252`/`ansi`,
//!    `latin1`/`iso-8859-1`, `us-ascii`; labels are case-insensitive and
//!    `_` is accepted in place of `-`). Unknown labels return
//!    [`AgendaHtmlError::UnsupportedEncoding`].
//! 2. Otherwise, valid UTF-8 is decoded directly (a leading UTF-8 BOM is
//!    stripped, matching legacy `utf-8-sig`).
//! 3. Otherwise the first 4096 bytes are scanned for an HTML `<meta>`
//!    `charset` declaration; a recognized non-UTF-8 declaration is used.
//! 4. Otherwise bytes are decoded as Windows-1252 using the full 0x80..0x9F
//!    cp1252 table, with Latin-1 mapping for every other byte (undefined
//!    cp1252 bytes map to their U+00xx control code rather than failing).
//!
//! HTML markup is tokenized by a small dependency-free tolerant scanner:
//! comments/declarations/processing instructions and `script`/`style`
//! elements are skipped, tag/attribute names are ASCII-case-insensitive,
//! quoted/unquoted attributes are accepted, and named/numeric character
//! references are decoded in text and attribute values. EOF or an incomplete
//! trailing tag never panics; open cells/rows are closed by `finish`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::policy::{SessionPolicy, TextContext};

// ---------------------------------------------------------------------------
// Public result and cell types
// ---------------------------------------------------------------------------

/// One anchor encountered inside an agenda table cell.
///
/// Only `href` and `name` matter to legacy TDoc/zip-path extraction; all other
/// attributes are ignored. Values are entity-decoded HTML attribute values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaAnchor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One parsed agenda cell: normalized text, optional tooltip note and anchors.
///
/// The HTML parser fills all three fields; the Excel parser (S6-14) only needs
/// `text`. [`interpret_rows`] normalizes `text` defensively, so cells built by
/// other callers need not pre-normalize NBSP/dashes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaCell {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub note: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anchors: Vec<AgendaAnchor>,
}

impl AgendaCell {
    /// Convenience constructor for a plain text cell (no note/anchors).
    pub fn from_text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// Attach a free-text note/tooltip to this cell.
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }
}

/// Alternate name for a header-mapped agenda cell, shared with Excel ingest.
pub type MappedCell = AgendaCell;

/// One interpreted agenda/allocation row.
///
/// Field names match legacy `AgendaRow`; `r#type` is the legacy `type` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaRow {
    /// Canonical TDoc number under the session policy, e.g. `S3-269000`.
    pub tdoc: String,
    /// Section/agenda item inherited across continuation rows.
    pub agenda_item: Option<String>,
    /// Section/topic inherited across continuation rows.
    pub topic: Option<String>,
    pub title: String,
    pub source: String,
    /// Normalized document type (legacy field name `type`).
    pub r#type: Option<String>,
    pub for_action: Option<String>,
    pub avail: Option<bool>,
    pub treated: Option<bool>,
    pub treated_note: Option<String>,
    /// Decision/status; empty cells are projected as `"open"` with an
    /// `inferred_open` issue.
    pub decision: Option<String>,
    pub withdrawn: Option<bool>,
    /// Canonical replacement TDoc from the "revised to"/replaced-by column.
    pub replaced_by: Option<String>,
    /// Canonical baseline TDoc from the "is revision of"/replaces column.
    pub replaces: Option<String>,
    /// Normalized href of the TDoc cell anchor (backslashes -> `/`) if the
    /// TDoc link was found through an anchor.
    pub zip_path: Option<String>,
    /// Normalized text of every mapped cell except `treated`, plus
    /// `treated_note` when a note was present.
    pub raw: BTreeMap<String, String>,
}

/// Parser/lineage issue with the legacy `LineageIssue` shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageIssue {
    pub kind: String,
    pub tdoc: Option<String>,
    pub detail: String,
}

impl LineageIssue {
    pub fn new(kind: impl Into<String>, tdoc: Option<String>, detail: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            tdoc,
            detail: detail.into(),
        }
    }
}

/// Alternate name for [`LineageIssue`].
pub type AgendaIssue = LineageIssue;

/// Result of parsing one agenda HTML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedAgendaHtml {
    /// Timestamp extracted from the first 4000 characters of the document
    /// (`YYYY-MM-DD HHhMM` / `YYYY-MM-DD_HH:MM` -> `YYYY-MM-DDTHH:MM:00`).
    pub source_timestamp: Option<String>,
    /// Interpreted rows in document order (duplicates preserved).
    pub rows: Vec<AgendaRow>,
    /// Issues emitted by row interpretation (`inferred_open`). Lineage issues
    /// are added by S6-12.
    pub issues: Vec<LineageIssue>,
    /// Normalized header cell texts in document order.
    pub header: Vec<String>,
    /// Number of body rows parsed from the table before heading rows without a
    /// valid TDoc are skipped.
    pub raw_row_count: usize,
}

/// Alternate name for [`ParsedAgendaHtml`].
pub type AgendaHtmlParseResult = ParsedAgendaHtml;

/// Shared parse-result alias used by the common agenda/Excel result shape.
pub type AgendaParseResult = ParsedAgendaHtml;

/// Typed errors from agenda HTML ingestion. The parser itself is tolerant and
/// only IO or an explicit unsupported encoding can fail.
#[derive(Debug, Error)]
pub enum AgendaHtmlError {
    #[error("failed to read agenda HTML {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("unsupported agenda HTML encoding {0:?}")]
    UnsupportedEncoding(String),
}

// ---------------------------------------------------------------------------
// Normalization helpers
// ---------------------------------------------------------------------------

/// Collapse a table cell to a single-line normalized string.
///
/// Mirrors legacy `normalize_text`: NBSP becomes a space, the legacy dash
/// family (U+2010..U+2015, U+2212) becomes `-`, line endings become spaces,
/// whitespace runs collapse to one space and the result is trimmed.
pub fn normalize_text(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let mut mapped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\u{00a0}' | '\r' | '\n' => mapped.push(' '),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => mapped.push('-'),
            _ => mapped.push(ch),
        }
    }
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalize free-text notes while preserving line structure.
///
/// Mirrors legacy `normalize_note`: NBSP/dashes normalize, CRLF/CR become LF,
/// runs of spaces/tabs inside a line collapse to one space, lines are trimmed,
/// leading blank lines and runs of blank lines collapse to at most one blank
/// line, and the outer result is trimmed.
pub fn normalize_note(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let value = value.replace("\r\n", "\n").replace('\r', "\n");
    let mut replaced = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\u{00a0}' => replaced.push(' '),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => replaced.push('-'),
            _ => replaced.push(ch),
        }
    }
    let mut kept: Vec<String> = Vec::new();
    for raw_line in replaced.split('\n') {
        let mut collapsed = String::with_capacity(raw_line.len());
        let mut in_space = false;
        for ch in raw_line.chars() {
            if ch == ' ' || ch == '\t' {
                if !in_space {
                    collapsed.push(' ');
                    in_space = true;
                }
            } else {
                collapsed.push(ch);
                in_space = false;
            }
        }
        let line = collapsed.trim().to_owned();
        if line.is_empty() && kept.last().map(String::is_empty).unwrap_or(true) {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n").trim().to_owned()
}

/// Normalize a TDoc token under `policy` in `TextContext::Agenda`.
///
/// Returns the first canonical full match (`S3-269000`, `S2-2600001`, ...) or
/// `None` for empty/malformed/wrong-width/cross-group tokens.
pub fn canonical_tdoc(value: &str, policy: &SessionPolicy) -> Option<String> {
    let normalized = normalize_text(value);
    if normalized.is_empty() {
        return None;
    }
    policy
        .tdoc
        .matches_for_context(&normalized, TextContext::Agenda)
        .into_iter()
        .next()
        .map(|found| found.canonical)
}

/// Parse a legacy yes/no-ish flag (`yes`/`y`/`true`, `no`/`n`/`false`).
pub fn parse_yes_no(value: &str) -> Option<bool> {
    match normalize_text(value).to_lowercase().as_str() {
        "yes" | "y" | "true" => Some(true),
        "no" | "n" | "false" => Some(false),
        _ => None,
    }
}

/// Normalize a decision value using `policy.agenda`'s vocabularies/aliases.
pub fn normalize_decision(value: &str, policy: &SessionPolicy) -> Option<String> {
    policy.agenda.normalize_decision(value)
}

/// Normalize a document type using `policy.agenda`'s vocabularies/aliases.
pub fn normalize_type(value: &str, policy: &SessionPolicy) -> Option<String> {
    policy.agenda.normalize_type(value)
}

/// Normalize a "for action" value using `policy.agenda`'s vocabularies/aliases.
pub fn normalize_for(value: &str, policy: &SessionPolicy) -> Option<String> {
    policy.agenda.normalize_for(value)
}

fn timestamp_regex() -> &'static Regex {
    static TIMESTAMP_RE: OnceLock<Regex> = OnceLock::new();
    TIMESTAMP_RE.get_or_init(|| {
        // Legacy `_TIMESTAMP_RE`: (\d{4})-(\d{2})-(\d{2})[ _](\d{2})[h:](\d{2})
        Regex::new(r"(\d{4})-(\d{2})-(\d{2})[ _](\d{2})[h:](\d{2})")
            .expect("static timestamp regex is valid")
    })
}

fn timestamp_from_str(text: &str) -> Option<String> {
    let captured = timestamp_regex().captures(text)?;
    Some(format!(
        "{}-{}-{}T{}:{}:00",
        &captured[1], &captured[2], &captured[3], &captured[4], &captured[5]
    ))
}

/// Extract `YYYY-MM-DDTHH:MM:00` from an agenda filename.
///
/// Accepts the legacy `YYYY-MM-DD HHhMM`, `YYYY-MM-DD_HHhMM`,
/// `YYYY-MM-DD HH:MM` and separator variants matched by the legacy regex.
pub fn timestamp_from_filename(name: &str) -> Option<String> {
    timestamp_from_str(name)
}

/// Extract `YYYY-MM-DDTHH:MM:00` from the first 4000 characters of text.
pub fn extract_timestamp(text: &str) -> Option<String> {
    let head = text
        .char_indices()
        .nth(4000)
        .map(|(index, _)| &text[..index])
        .unwrap_or(text);
    timestamp_from_str(head)
}

fn normalize_href(value: Option<&str>) -> Option<String> {
    let value = value?;
    let normalized = value.replace('\\', "/");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

// ---------------------------------------------------------------------------
// HTML tokenizer / tolerant table parser
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RawCell {
    tag: &'static str,
    text_parts: String,
    note_parts: String,
    anchors: Vec<AgendaAnchor>,
}

impl RawCell {
    fn new(tag: &'static str) -> Self {
        Self {
            tag,
            text_parts: String::new(),
            note_parts: String::new(),
            anchors: Vec::new(),
        }
    }
}

#[derive(Debug)]
struct ClosedCell {
    tag: &'static str,
    cell: AgendaCell,
}

#[derive(Debug, Default)]
struct TableParser {
    header: Vec<String>,
    rows: Vec<Vec<AgendaCell>>,
    table_depth: usize,
    in_thead: bool,
    row: Option<Vec<ClosedCell>>,
    cell: Option<RawCell>,
    tooltip_depth: usize,
}

impl TableParser {
    fn parse(mut self, input: &str) -> Self {
        let bytes = input.as_bytes();
        let mut index = 0usize;
        while index < bytes.len() {
            if bytes[index] == b'<' {
                if let Some(next) = parse_markup(&mut self, input, index) {
                    index = next;
                    continue;
                }
                self.handle_data("<");
                index += 1;
            } else {
                let start = index;
                while index < bytes.len() && bytes[index] != b'<' {
                    index += 1;
                }
                let decoded = decode_entities(&input[start..index]);
                self.handle_data(&decoded);
            }
        }
        self.finish();
        self
    }

    fn start_row(&mut self) {
        self.close_cell();
        self.close_row();
        self.row = Some(Vec::new());
    }

    fn close_row(&mut self) {
        let Some(row) = self.row.take() else {
            return;
        };
        if row.is_empty() {
            return;
        }
        if self.in_thead || row.iter().all(|item| item.tag == "th") {
            self.header = row
                .into_iter()
                .map(|item| item.cell.text)
                .collect::<Vec<_>>();
        } else {
            self.rows
                .push(row.into_iter().map(|item| item.cell).collect());
        }
    }

    fn close_cell(&mut self) {
        let Some(raw) = self.cell.take() else {
            return;
        };
        self.tooltip_depth = 0;
        let cell = AgendaCell {
            text: normalize_text(&raw.text_parts),
            note: normalize_note(&raw.note_parts),
            anchors: raw.anchors,
        };
        self.row
            .get_or_insert_with(Vec::new)
            .push(ClosedCell { tag: raw.tag, cell });
    }

    fn finish(&mut self) {
        self.close_cell();
        self.close_row();
    }

    fn handle_starttag(&mut self, tag: &str, attrs: BTreeMap<String, String>) {
        if tag == "table" {
            self.table_depth += 1;
            return;
        }
        if self.table_depth == 0 {
            return;
        }

        match tag {
            "thead" => self.in_thead = true,
            "tr" => self.start_row(),
            "td" | "th" => {
                self.close_cell();
                if self.row.is_none() {
                    self.row = Some(Vec::new());
                }
                let cell_tag = if tag == "th" { "th" } else { "td" };
                self.cell = Some(RawCell::new(cell_tag));
            }
            "a" => {
                if let Some(cell) = self.cell.as_mut() {
                    cell.anchors.push(AgendaAnchor {
                        href: attrs.get("href").cloned(),
                        name: attrs.get("name").cloned(),
                    });
                }
            }
            "span" => {
                let is_tooltip = attrs
                    .get("class")
                    .map(|class| class.contains("tooltiptext"))
                    .unwrap_or(false);
                if self.cell.is_some() && is_tooltip {
                    self.tooltip_depth += 1;
                }
            }
            "br" => {
                if let Some(cell) = self.cell.as_mut() {
                    if self.tooltip_depth > 0 {
                        cell.note_parts.push('\n');
                    } else {
                        cell.text_parts.push(' ');
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_endtag(&mut self, tag: &str) {
        if tag == "table" {
            if self.table_depth == 1 {
                self.finish();
            }
            self.table_depth = self.table_depth.saturating_sub(1);
            return;
        }
        if self.table_depth == 0 {
            return;
        }

        match tag {
            "td" | "th" => self.close_cell(),
            "tr" => {
                self.close_cell();
                self.close_row();
            }
            "thead" => {
                self.close_cell();
                self.close_row();
                self.in_thead = false;
            }
            "span" if self.tooltip_depth > 0 => self.tooltip_depth -= 1,
            _ => {}
        }
    }

    fn handle_data(&mut self, data: &str) {
        let Some(cell) = self.cell.as_mut() else {
            return;
        };
        if self.tooltip_depth > 0 {
            cell.note_parts.push_str(data);
        } else {
            cell.text_parts.push_str(data);
        }
    }
}

/// Parse one markup token starting at `index` (where `input[index]` is `<`).
/// Returns the next byte index to scan, or `None` if `<` is literal text.
fn parse_markup(parser: &mut TableParser, input: &str, index: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let len = bytes.len();

    // Comment: <!-- ... --> (or to EOF when unterminated).
    if input[index..].starts_with("<!--") {
        let body = index + 4;
        if let Some(found) = input[body..].find("-->") {
            return Some(body + found + 3);
        }
        return Some(len);
    }

    // Declaration / doctype / CDATA / processing instruction.
    if index + 1 < len && matches!(bytes[index + 1], b'!' | b'?') {
        if input[index..].starts_with("<![CDATA[") {
            let body = index + 9;
            if let Some(found) = input[body..].find("]]>") {
                return Some(body + found + 3);
            }
            return Some(len);
        }
        let end = input[index + 2..]
            .find('>')
            .map(|offset| index + 2 + offset + 1)
            .unwrap_or(len);
        return Some(end);
    }

    // End tag: </name ...>
    if index + 1 < len && bytes[index + 1] == b'/' {
        let name_start = index + 2;
        let Some(rel_gt) = input[name_start..].find('>') else {
            return Some(len);
        };
        let end = name_start + rel_gt;
        let inner = &input[name_start..end];
        let tag: String = inner
            .chars()
            .take_while(|ch| !ch.is_whitespace() && *ch != '/')
            .collect::<String>()
            .to_ascii_lowercase();
        if !tag.is_empty() {
            parser.handle_endtag(&tag);
        }
        return Some(end + 1);
    }

    // Start tag: must begin with an ASCII letter.
    if index + 1 < len && bytes[index + 1].is_ascii_alphabetic() {
        let name_start = index + 1;
        let mut pos = name_start;
        while pos < len {
            let byte = bytes[pos];
            if byte.is_ascii_whitespace() || byte == b'/' || byte == b'>' {
                break;
            }
            pos += 1;
        }
        let tag = input[name_start..pos].to_ascii_lowercase();
        let Some((attrs, self_closing, next)) = parse_attributes(input, pos) else {
            // Unterminated start tag at EOF: ignore the trailing markup.
            return Some(len);
        };
        if tag == "script" || tag == "style" {
            if self_closing {
                return Some(next);
            }
            return Some(skip_raw_element(input, next, &tag));
        }
        parser.handle_starttag(&tag, attrs);
        if self_closing {
            parser.handle_endtag(&tag);
        }
        return Some(next);
    }

    // Literal `<` not starting a tag.
    None
}

fn parse_attributes(input: &str, start: usize) -> Option<(BTreeMap<String, String>, bool, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut attrs = BTreeMap::new();
    let mut pos = start;

    loop {
        while pos < len {
            let ch = input[pos..].chars().next()?;
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos >= len {
            return None;
        }
        match bytes[pos] {
            b'>' => return Some((attrs, false, pos + 1)),
            b'/' => {
                if pos + 1 < len && bytes[pos + 1] == b'>' {
                    return Some((attrs, true, pos + 2));
                }
                pos += 1;
                continue;
            }
            _ => {}
        }

        let name_start = pos;
        while pos < len {
            let byte = bytes[pos];
            if byte.is_ascii_whitespace() || byte == b'=' || byte == b'>' || byte == b'/' {
                break;
            }
            pos += 1;
        }
        if pos == name_start {
            let ch = input[pos..].chars().next()?;
            pos += ch.len_utf8();
            continue;
        }
        let name = input[name_start..pos].to_ascii_lowercase();

        while pos < len {
            let ch = input[pos..].chars().next()?;
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }

        let mut value = String::new();
        if pos < len && bytes[pos] == b'=' {
            pos += 1;
            while pos < len {
                let ch = input[pos..].chars().next()?;
                if ch.is_whitespace() {
                    pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            if pos < len && matches!(bytes[pos], b'"' | b'\'') {
                let quote = bytes[pos];
                pos += 1;
                let value_start = pos;
                while pos < len && bytes[pos] != quote {
                    pos += 1;
                }
                value = decode_entities(&input[value_start..pos]);
                if pos < len {
                    pos += 1;
                }
            } else {
                let value_start = pos;
                while pos < len {
                    let byte = bytes[pos];
                    if byte.is_ascii_whitespace() || byte == b'>' {
                        break;
                    }
                    if byte == b'/' && pos + 1 < len && bytes[pos + 1] == b'>' {
                        break;
                    }
                    pos += 1;
                }
                value = decode_entities(&input[value_start..pos]);
            }
        }
        attrs.insert(name, value);
    }
}

/// Skip the raw text of `<script>`/`<style>` up to and including its closing
/// tag (case-insensitive). Returns `input.len()` if no closing tag exists.
fn skip_raw_element(input: &str, from: usize, tag: &str) -> usize {
    let bytes = input.as_bytes();
    let target = tag.as_bytes();
    let mut pos = from;
    while pos + 2 + target.len() <= bytes.len() {
        if bytes[pos] == b'<'
            && bytes[pos + 1] == b'/'
            && bytes[pos + 2..pos + 2 + target.len()].eq_ignore_ascii_case(target)
        {
            let after_name = pos + 2 + target.len();
            let boundary_ok = after_name >= bytes.len()
                || bytes[after_name].is_ascii_whitespace()
                || bytes[after_name] == b'>'
                || bytes[after_name] == b'/';
            if boundary_ok {
                if let Some(rel) = input[after_name..].find('>') {
                    return after_name + rel + 1;
                }
                return bytes.len();
            }
        }
        pos += 1;
    }
    bytes.len()
}

// ---------------------------------------------------------------------------
// Character references
// ---------------------------------------------------------------------------

fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'&' {
            if let Some((decoded, consumed)) = decode_entity_at(input, index) {
                out.push(decoded);
                index += consumed;
                continue;
            }
            out.push('&');
            index += 1;
            continue;
        }
        let ch = input[index..]
            .chars()
            .next()
            .expect("index is on a char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn decode_entity_at(input: &str, start: usize) -> Option<(char, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if start + 1 >= len || bytes[start] != b'&' {
        return None;
    }

    if bytes[start + 1] == b'#' {
        let mut pos = start + 2;
        let hex = pos < len && matches!(bytes[pos], b'x' | b'X');
        if hex {
            pos += 1;
        }
        let digits_start = pos;
        while pos < len {
            let byte = bytes[pos];
            let is_digit = if hex {
                byte.is_ascii_hexdigit()
            } else {
                byte.is_ascii_digit()
            };
            if is_digit {
                pos += 1;
            } else {
                break;
            }
        }
        if pos == digits_start {
            return None;
        }
        let radix = if hex { 16 } else { 10 };
        let value = u32::from_str_radix(&input[digits_start..pos], radix).unwrap_or(u32::MAX);
        if pos < len && bytes[pos] == b';' {
            pos += 1;
        }
        let decoded = if value == 0 {
            '\u{fffd}'
        } else {
            char::from_u32(value).unwrap_or('\u{fffd}')
        };
        return Some((decoded, pos - start));
    }

    let mut pos = start + 1;
    let name_start = pos;
    while pos < len && bytes[pos].is_ascii_alphanumeric() {
        pos += 1;
    }
    if pos == name_start {
        return None;
    }
    let name = &input[name_start..pos];
    let decoded = named_entity(name)?;
    if pos < len && bytes[pos] == b';' {
        pos += 1;
    }
    Some((decoded, pos - start))
}

fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00a0}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "thinsp" => '\u{2009}',
        "zwnj" => '\u{200c}',
        "zwj" => '\u{200d}',
        "lrm" => '\u{200e}',
        "rlm" => '\u{200f}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "sbquo" => '\u{201a}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        "bdquo" => '\u{201e}',
        "dagger" => '\u{2020}',
        "Dagger" => '\u{2021}',
        "bull" => '\u{2022}',
        "hellip" => '\u{2026}',
        "permil" => '\u{2030}',
        "prime" => '\u{2032}',
        "Prime" => '\u{2033}',
        "lsaquo" => '\u{2039}',
        "rsaquo" => '\u{203a}',
        "oline" => '\u{203e}',
        "frasl" => '\u{2044}',
        "euro" => '\u{20ac}',
        "trade" => '\u{2122}',
        "copy" => '\u{00a9}',
        "reg" => '\u{00ae}',
        "deg" => '\u{00b0}',
        "plusmn" => '\u{00b1}',
        "sup2" => '\u{00b2}',
        "sup3" => '\u{00b3}',
        "micro" => '\u{00b5}',
        "para" => '\u{00b6}',
        "middot" => '\u{00b7}',
        "cedil" => '\u{00b8}',
        "frac14" => '\u{00bc}',
        "frac12" => '\u{00bd}',
        "frac34" => '\u{00be}',
        "times" => '\u{00d7}',
        "divide" => '\u{00f7}',
        "iexcl" => '\u{00a1}',
        "cent" => '\u{00a2}',
        "pound" => '\u{00a3}',
        "curren" => '\u{00a4}',
        "yen" => '\u{00a5}',
        "brvbar" => '\u{00a6}',
        "sect" => '\u{00a7}',
        "uml" => '\u{00a8}',
        "ordf" => '\u{00aa}',
        "laquo" => '\u{00ab}',
        "not" => '\u{00ac}',
        "shy" => '\u{00ad}',
        "macr" => '\u{00af}',
        "acute" => '\u{00b4}',
        "cedilla" => '\u{00b8}',
        "ordm" => '\u{00ba}',
        "raquo" => '\u{00bb}',
        "iquest" => '\u{00bf}',
        "Agrave" => '\u{00c0}',
        "Aacute" => '\u{00c1}',
        "Acirc" => '\u{00c2}',
        "Atilde" => '\u{00c3}',
        "Auml" => '\u{00c4}',
        "Aring" => '\u{00c5}',
        "AElig" => '\u{00c6}',
        "Ccedil" => '\u{00c7}',
        "Egrave" => '\u{00c8}',
        "Eacute" => '\u{00c9}',
        "Ecirc" => '\u{00ca}',
        "Euml" => '\u{00cb}',
        "Igrave" => '\u{00cc}',
        "Iacute" => '\u{00cd}',
        "Icirc" => '\u{00ce}',
        "Iuml" => '\u{00cf}',
        "Ntilde" => '\u{00d1}',
        "Ograve" => '\u{00d2}',
        "Oacute" => '\u{00d3}',
        "Ocirc" => '\u{00d4}',
        "Otilde" => '\u{00d5}',
        "Ouml" => '\u{00d6}',
        "Oslash" => '\u{00d8}',
        "Ugrave" => '\u{00d9}',
        "Uacute" => '\u{00da}',
        "Ucirc" => '\u{00db}',
        "Uuml" => '\u{00dc}',
        "Yacute" => '\u{00dd}',
        "THORN" => '\u{00de}',
        "szlig" => '\u{00df}',
        "agrave" => '\u{00e0}',
        "aacute" => '\u{00e1}',
        "acirc" => '\u{00e2}',
        "atilde" => '\u{00e3}',
        "auml" => '\u{00e4}',
        "aring" => '\u{00e5}',
        "aelig" => '\u{00e6}',
        "ccedil" => '\u{00e7}',
        "egrave" => '\u{00e8}',
        "eacute" => '\u{00e9}',
        "ecirc" => '\u{00ea}',
        "euml" => '\u{00eb}',
        "igrave" => '\u{00ec}',
        "iacute" => '\u{00ed}',
        "icirc" => '\u{00ee}',
        "iuml" => '\u{00ef}',
        "ntilde" => '\u{00f1}',
        "ograve" => '\u{00f2}',
        "oacute" => '\u{00f3}',
        "ocirc" => '\u{00f4}',
        "otilde" => '\u{00f5}',
        "ouml" => '\u{00f6}',
        "oslash" => '\u{00f8}',
        "ugrave" => '\u{00f9}',
        "uacute" => '\u{00fa}',
        "ucirc" => '\u{00fb}',
        "uuml" => '\u{00fc}',
        "yacute" => '\u{00fd}',
        "thorn" => '\u{00fe}',
        "yuml" => '\u{00ff}',
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Cell/header mapping and shared row interpretation
// ---------------------------------------------------------------------------

fn map_cells(
    cells: &[AgendaCell],
    header: &[String],
    policy: &SessionPolicy,
) -> BTreeMap<String, AgendaCell> {
    let mut keys: Vec<Option<String>> = header
        .iter()
        .map(|value| policy.agenda.resolve_column_key(value))
        .collect();
    let required_present = |keys: &[Option<String>]| {
        ["agenda", "topic", "tdoc"]
            .iter()
            .all(|need| keys.iter().any(|key| key.as_deref() == Some(*need)))
    };
    if keys.len() != cells.len() || !required_present(&keys) {
        keys = (0..cells.len())
            .map(|index| policy.agenda.fixed_columns.get(index).cloned())
            .collect();
    }
    let mut mapped = BTreeMap::new();
    for (cell, key) in cells.iter().zip(keys) {
        if let Some(key) = key {
            mapped.insert(key, cell.clone());
        }
    }
    mapped
}

fn extract_tdoc_cell(
    cell: &AgendaCell,
    policy: &SessionPolicy,
) -> (Option<String>, Option<String>) {
    for anchor in &cell.anchors {
        let tdoc = anchor
            .name
            .as_deref()
            .and_then(|value| canonical_tdoc(value, policy))
            .or_else(|| {
                anchor
                    .href
                    .as_deref()
                    .and_then(|value| canonical_tdoc(value, policy))
            });
        if let Some(tdoc) = tdoc {
            let zip_path = normalize_href(anchor.href.as_deref());
            return (Some(tdoc), zip_path);
        }
    }
    (canonical_tdoc(&cell.text, policy), None)
}

fn extract_tdoc_value(cell: &AgendaCell, policy: &SessionPolicy) -> Option<String> {
    for anchor in &cell.anchors {
        let tdoc = anchor
            .href
            .as_deref()
            .and_then(|value| canonical_tdoc(value, policy))
            .or_else(|| {
                anchor
                    .name
                    .as_deref()
                    .and_then(|value| canonical_tdoc(value, policy))
            });
        if tdoc.is_some() {
            return tdoc;
        }
    }
    canonical_tdoc(&cell.text, policy)
}

fn parse_treated(text: &str, note: &str) -> (Option<bool>, Option<String>) {
    let normalized = normalize_text(text);
    let mut note_out = normalize_note(note);
    let folded = normalized.to_lowercase();
    let (treated, remainder) = if folded.starts_with("yes") {
        let rest: String = normalized.chars().skip(3).collect();
        (Some(true), rest.trim().to_owned())
    } else if folded.starts_with("no") {
        let rest: String = normalized.chars().skip(2).collect();
        (Some(false), rest.trim().to_owned())
    } else {
        (None, String::new())
    };
    if !remainder.is_empty() && note_out.is_empty() {
        note_out = normalize_note(&remainder);
    }
    (
        treated,
        if note_out.is_empty() {
            None
        } else {
            Some(note_out)
        },
    )
}

fn cell_text(mapped: &BTreeMap<String, AgendaCell>, key: &str) -> String {
    mapped
        .get(key)
        .map(|cell| normalize_text(&cell.text))
        .unwrap_or_default()
}

/// Turn header-mapped cells into agenda rows.
///
/// This is the shared interpretation step used by both the HTML parser and the
/// Excel allocation parser (S6-14). Each map maps canonical column keys
/// (`agenda`, `topic`, `tdoc`, `title`, `source`, `type`, `for_action`, `avail`,
/// `treated`, `decision`, `wdrn`, `replaced_by`, `replaces`) to cells.
///
/// Legacy behavior is preserved exactly: agenda/topic continuation fill,
/// heading rows without a valid TDoc are skipped, missing decision cells become
/// `"open"` with an `inferred_open` issue, treated notes prefer tooltip text
/// over inline remainder text, and lineage columns come from
/// `policy.agenda.lineage`. No lineage edges or duplicate/missing-target issues
/// are derived here (S6-12).
pub fn interpret_rows(
    mapped_rows: &[BTreeMap<String, AgendaCell>],
    policy: &SessionPolicy,
) -> (Vec<AgendaRow>, Vec<LineageIssue>) {
    let default_cell = AgendaCell::default();
    let lineage = &policy.agenda.lineage;
    let mut rows = Vec::new();
    let mut issues = Vec::new();
    let mut current_agenda: Option<String> = None;
    let mut current_topic: Option<String> = None;

    for mapped in mapped_rows {
        let agenda_text = mapped
            .get("agenda")
            .map(|cell| normalize_text(&cell.text))
            .unwrap_or_default();
        let topic_text = mapped
            .get("topic")
            .map(|cell| normalize_text(&cell.text))
            .unwrap_or_default();
        let agenda = if agenda_text.is_empty() {
            if !topic_text.is_empty() {
                current_topic = Some(topic_text);
            }
            current_agenda.clone()
        } else {
            current_agenda = Some(agenda_text);
            current_topic = if topic_text.is_empty() {
                None
            } else {
                Some(topic_text)
            };
            current_agenda.clone()
        };
        let topic = current_topic.clone();

        let tdoc_cell = mapped.get("tdoc").unwrap_or(&default_cell);
        let (tdoc, zip_path) = extract_tdoc_cell(tdoc_cell, policy);
        let Some(tdoc) = tdoc else {
            // Agenda/section heading row.
            continue;
        };

        let title = mapped
            .get("title")
            .map(|cell| normalize_text(&cell.text))
            .unwrap_or_default();
        let source = mapped
            .get("source")
            .map(|cell| normalize_text(&cell.text))
            .unwrap_or_default();
        let type_value = policy.agenda.normalize_type(&cell_text(mapped, "type"));
        let for_action = policy
            .agenda
            .normalize_for(&cell_text(mapped, "for_action"));
        let avail = parse_yes_no(&cell_text(mapped, "avail"));
        let treated_cell = mapped.get("treated").unwrap_or(&default_cell);
        let (treated, treated_note) = parse_treated(&treated_cell.text, &treated_cell.note);

        let decision_raw = cell_text(mapped, &lineage.decision);
        let decision = match policy.agenda.normalize_decision(&decision_raw) {
            Some(value) => Some(value),
            None => {
                issues.push(LineageIssue::new(
                    "inferred_open",
                    Some(tdoc.clone()),
                    "Decision cell was empty; projected as 'open'",
                ));
                Some("open".to_owned())
            }
        };

        let withdrawn = parse_yes_no(&cell_text(mapped, &lineage.withdrawn));
        let replaced_by = extract_tdoc_value(
            mapped.get(&lineage.replaced_by).unwrap_or(&default_cell),
            policy,
        );
        let replaces = extract_tdoc_value(
            mapped.get(&lineage.replaces).unwrap_or(&default_cell),
            policy,
        );

        let mut raw = BTreeMap::new();
        for (key, cell) in mapped {
            if key != "treated" {
                raw.insert(key.clone(), normalize_text(&cell.text));
            }
        }
        if let Some(note) = &treated_note {
            raw.insert("treated_note".to_owned(), note.clone());
        }

        rows.push(AgendaRow {
            tdoc,
            agenda_item: agenda,
            topic,
            title,
            source,
            r#type: type_value,
            for_action,
            avail,
            treated,
            treated_note,
            decision,
            withdrawn,
            replaced_by,
            replaces,
            zip_path,
            raw,
        });
    }

    (rows, issues)
}

// ---------------------------------------------------------------------------
// Encoding decoding
// ---------------------------------------------------------------------------

fn normalized_encoding_label(label: &str) -> String {
    label.trim().to_ascii_lowercase().replace('_', "-")
}

fn decode_with_label(bytes: &[u8], normalized_label: &str) -> Option<String> {
    match normalized_label {
        "utf-8" | "utf8" => Some(String::from_utf8_lossy(bytes).into_owned()),
        "utf-8-sig" | "utf8-sig" => {
            let text = String::from_utf8_lossy(bytes).into_owned();
            Some(strip_bom(&text).to_owned())
        }
        "windows-1252" | "windows1252" | "cp1252" | "ansi" | "latin1" | "latin-1"
        | "iso-8859-1" | "iso8859-1" | "iso88591" | "cp819" => Some(decode_windows_1252(bytes)),
        "us-ascii" | "ascii" => Some(
            bytes
                .iter()
                .map(|&byte| {
                    if byte.is_ascii() {
                        char::from(byte)
                    } else {
                        '\u{fffd}'
                    }
                })
                .collect(),
        ),
        _ => None,
    }
}

fn decode_windows_1252(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '\u{20ac}', '\u{0081}', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02c6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008d}',
        '\u{017d}', '\u{008f}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}',
        '\u{0153}', '\u{009d}', '\u{017e}', '\u{0178}',
    ];
    let mut decoded = String::with_capacity(bytes.len());
    for &byte in bytes {
        if (0x80..=0x9f).contains(&byte) {
            decoded.push(HIGH[usize::from(byte - 0x80)]);
        } else {
            decoded.push(char::from(byte));
        }
    }
    decoded
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() || needle.len() > haystack.len() - from {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

fn charset_from_meta_tag(tag: &[u8]) -> Option<String> {
    let mut search = 0usize;
    while let Some(pos) = find_subslice(tag, b"charset", search) {
        let mut index = pos + b"charset".len();
        while index < tag.len() && tag[index].is_ascii_whitespace() {
            index += 1;
        }
        if index < tag.len() && tag[index] == b'=' {
            index += 1;
            while index < tag.len() && tag[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < tag.len() && matches!(tag[index], b'"' | b'\'') {
                index += 1;
            }
            let start = index;
            while index < tag.len() {
                let byte = tag[index];
                if byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b';' | b'>' | b'/') {
                    break;
                }
                index += 1;
            }
            if index > start {
                let label = String::from_utf8_lossy(&tag[start..index]).into_owned();
                if !label.is_empty() {
                    return Some(normalized_encoding_label(&label));
                }
            }
        }
        search = pos + b"charset".len();
    }
    None
}

fn detect_meta_charset(bytes: &[u8]) -> Option<String> {
    let limit = bytes.len().min(4096);
    let prelude: Vec<u8> = bytes[..limit]
        .iter()
        .map(|byte| byte.to_ascii_lowercase())
        .collect();
    let mut search = 0usize;
    while let Some(meta_pos) = find_subslice(&prelude, b"<meta", search) {
        let after_name = meta_pos + b"<meta".len();
        let boundary_ok = after_name >= prelude.len()
            || prelude[after_name].is_ascii_whitespace()
            || prelude[after_name] == b'/'
            || prelude[after_name] == b'>';
        if !boundary_ok {
            search = meta_pos + 1;
            continue;
        }
        let end = prelude[meta_pos..]
            .iter()
            .position(|&byte| byte == b'>')
            .map(|offset| meta_pos + offset)
            .unwrap_or(prelude.len());
        if let Some(label) = charset_from_meta_tag(&prelude[meta_pos..end]) {
            return Some(label);
        }
        search = end.saturating_add(1);
    }
    None
}

fn decode_html(bytes: &[u8], encoding_override: Option<&str>) -> Result<String, AgendaHtmlError> {
    if let Some(label) = encoding_override {
        let normalized = normalized_encoding_label(label);
        return decode_with_label(bytes, &normalized)
            .ok_or_else(|| AgendaHtmlError::UnsupportedEncoding(label.to_owned()));
    }

    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(strip_bom(text).to_owned());
    }

    if let Some(label) = detect_meta_charset(bytes) {
        let is_utf8_label = matches!(label.as_str(), "utf-8" | "utf8" | "utf-8-sig" | "utf8-sig");
        if !is_utf8_label {
            if let Some(text) = decode_with_label(bytes, &label) {
                return Ok(strip_bom(&text).to_owned());
            }
        }
    }

    Ok(decode_windows_1252(bytes))
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Parse an already-decoded agenda HTML document under `policy`.
///
/// The parser is tolerant: malformed/truncated markup never fails.
pub fn parse_agenda_html_str(text: &str, policy: &SessionPolicy) -> ParsedAgendaHtml {
    let parser = TableParser::default().parse(text);
    let header = parser
        .header
        .iter()
        .map(|value| normalize_text(value))
        .collect::<Vec<_>>();
    let raw_row_count = parser.rows.len();
    let mapped_rows = parser
        .rows
        .iter()
        .map(|cells| map_cells(cells, &header, policy))
        .collect::<Vec<_>>();
    let (rows, mut issues) = interpret_rows(&mapped_rows, policy);
    issues.sort_by(|left, right| {
        left.kind.cmp(&right.kind).then_with(|| {
            left.tdoc
                .as_deref()
                .unwrap_or("")
                .cmp(right.tdoc.as_deref().unwrap_or(""))
        })
    });

    ParsedAgendaHtml {
        source_timestamp: extract_timestamp(text),
        rows,
        issues,
        header,
        raw_row_count,
    }
}

/// Decode agenda HTML bytes and parse them under `policy`.
///
/// `encoding_override` accepts the labels documented in the module docs; an
/// unknown explicit label is a typed [`AgendaHtmlError::UnsupportedEncoding`].
pub fn parse_agenda_html_bytes(
    bytes: &[u8],
    policy: &SessionPolicy,
    encoding_override: Option<&str>,
) -> Result<ParsedAgendaHtml, AgendaHtmlError> {
    let text = decode_html(bytes, encoding_override)?;
    Ok(parse_agenda_html_str(&text, policy))
}

/// Read and parse an agenda HTML file under `policy`.
pub fn parse_agenda_file(
    path: impl AsRef<Path>,
    policy: &SessionPolicy,
) -> Result<ParsedAgendaHtml, AgendaHtmlError> {
    parse_agenda_file_with_encoding(path, policy, None)
}

/// Read and parse an agenda HTML file with an explicit encoding override.
pub fn parse_agenda_file_with_encoding(
    path: impl AsRef<Path>,
    policy: &SessionPolicy,
    encoding_override: Option<&str>,
) -> Result<ParsedAgendaHtml, AgendaHtmlError> {
    let path = path.as_ref();
    let bytes = fs::read(path).map_err(|source| AgendaHtmlError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_agenda_html_bytes(&bytes, policy, encoding_override)
}
