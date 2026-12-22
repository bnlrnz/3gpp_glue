//! SCAS document parser over the structured document IR (S3-01).
//!
//! This module ports the field/section/test-case state machine of the legacy
//! `text_extr.SCAS_Parser` onto the canonical [`crate::ir::DocumentIr`]. The
//! parser consumes blocks in reading order:
//!
//! - `Heading` blocks become legacy Markdown heading lines
//!   (`#` repeated by `level`, a space, then the heading text);
//! - `Paragraph` blocks contribute their text lines in order (embedded line
//!   breaks in the IR text split into separate legacy lines);
//! - `Table` blocks are traversed row by row, cell by cell, and each cell
//!   contributes its text lines like a paragraph;
//! - `PageBreak` blocks contribute no line (the legacy parser ignored page
//!   breaks).
//!
//! Every resulting line goes through the same legacy checks and
//! transformations as `_parse_lines`: section-level and double-whitespace
//! warnings are checked on the raw line, then
//! [`remove_markdown_syntax`] and [`md_unescape`] are applied, then the line
//! is matched against the parser entries in their original order.
//!
//! Field values retain the legacy leading-space quirks (only
//! `Requirement Name` consumes the space after the colon in its pattern; the
//! other fields capture everything after the colon), and the final pending
//! multiline field at end of input is not emitted because the legacy parser
//! only flushes a multiline field when a subsequent matching line arrives.
//!
//! [`parse_ir`] and [`parse_ir_with_doc_file`] are the primary APIs;
//! [`parse_lines`] and [`parse_text`] allow direct legacy-style line replay.

use std::fmt;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::ir::{DocumentIr, IrBlock};

/// One SCAS test case inside a section.
///
/// Mirrors the legacy `Testcase` object (`header`, `test_name`, `purpose`,
/// `pre_conditions`, `exec_steps`, `exp_results`, `evidence_form`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScasTestcase {
    /// Text captured before the test name (`Test Name: ` or `Test Name / ID: `).
    pub header: String,
    pub test_name: String,
    pub purpose: String,
    pub pre_conditions: String,
    pub exec_steps: String,
    pub exp_results: String,
    pub evidence_form: String,
}

/// One SCAS requirement/test section.
///
/// Mirrors the legacy `Section` object; `testcases` corresponds to the
/// legacy `Section.testcase` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScasSection {
    pub section_nr: String,
    pub section_title: String,
    pub req_name: String,
    pub req_ref: String,
    pub req_desc: String,
    pub threat_refs: String,
    pub testcases: Vec<ScasTestcase>,
}

/// Parsed SCAS document tree.
///
/// Mirrors the legacy `Document` object; `sections` corresponds to the
/// legacy `Document.section` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScasDocument {
    pub doc_file: String,
    pub sections: Vec<ScasSection>,
}

/// Recoverable legacy parser warning (the legacy code logged these and
/// continued parsing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScasParseWarning {
    /// A heading section number contained characters other than `.` and digits.
    SectionNumberInvalidCharacters {
        doc_file: String,
        section_level: String,
        section_number: String,
        section_title: String,
    },
    /// The heading hash count did not match the dotted section-number depth.
    SectionLevelMismatch {
        doc_file: String,
        section_level: String,
        section_number: String,
        section_title: String,
    },
    /// A raw line contained two or more consecutive ASCII spaces.
    DoubleWhitespace { doc_file: String, text: String },
    /// A second `test_name` or `pre_conditions` value started a new test case.
    DuplicateTestcaseAttribute {
        doc_file: String,
        attribute: String,
        existing_value: String,
        new_value: String,
    },
}

impl fmt::Display for ScasParseWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SectionNumberInvalidCharacters {
                doc_file,
                section_level,
                section_number,
                section_title,
            } => write!(
                f,
                "{doc_file}: Section number does include invalid characters: {section_level} {section_number} {section_title}"
            ),
            Self::SectionLevelMismatch {
                doc_file,
                section_level,
                section_number,
                section_title,
            } => write!(
                f,
                "{doc_file}: Section level and section number do not match: {section_level} {section_number} {section_title}"
            ),
            Self::DoubleWhitespace { doc_file, text } => {
                write!(f, "{doc_file}: White space error in: {text}")
            }
            Self::DuplicateTestcaseAttribute {
                doc_file,
                attribute,
                existing_value,
                new_value,
            } => write!(
                f,
                "{doc_file}: Attribute '{attribute}' already set to '{existing_value}'. Creating new Testcase for '{attribute}' = '{new_value}'"
            ),
        }
    }
}

/// Result of parsing a SCAS document: the legacy-compatible tree plus
/// collected warnings. Parsing itself never fails or panics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScasParseResult {
    pub document: ScasDocument,
    pub warnings: Vec<ScasParseWarning>,
}

/// Parse a structured document IR into the legacy-compatible SCAS tree.
///
/// `doc_file` is left empty; use [`parse_ir_with_doc_file`] when a source
/// filename should be recorded and included in warnings.
pub fn parse_ir(ir: &DocumentIr) -> ScasParseResult {
    parse_ir_with_doc_file(ir, "")
}

/// Parse a structured document IR and record `doc_file` on the document and
/// warnings.
pub fn parse_ir_with_doc_file(ir: &DocumentIr, doc_file: impl Into<String>) -> ScasParseResult {
    let lines = ir_lines(ir);
    parse_lines(lines.iter().map(String::as_str), doc_file)
}

/// Convert the canonical IR blocks into the legacy line stream in reading
/// order.
fn ir_lines(ir: &DocumentIr) -> Vec<String> {
    let mut lines = Vec::new();
    for block in &ir.blocks {
        match block {
            IrBlock::Heading { level, text, .. } => {
                let hashes = "#".repeat(usize::from(*level));
                push_python_lines(&format!("{hashes} {text}"), &mut lines);
            }
            IrBlock::Paragraph { text, .. } => push_python_lines(text, &mut lines),
            IrBlock::Table { rows, .. } => {
                for row in rows {
                    for cell in &row.cells {
                        push_python_lines(&cell.text, &mut lines);
                    }
                }
            }
            IrBlock::PageBreak { .. } => {}
        }
    }
    lines
}

fn push_python_lines(text: &str, out: &mut Vec<String>) {
    out.extend(python_splitlines(text).into_iter().map(str::to_string));
}

/// Parse legacy Markdown/text lines directly and return the parsed tree.
pub fn parse_text(text: &str, doc_file: impl Into<String>) -> ScasParseResult {
    parse_lines(python_splitlines(text), doc_file)
}

/// Parse an iterator of legacy Markdown/text lines.
pub fn parse_lines<I, S>(lines: I, doc_file: impl Into<String>) -> ScasParseResult
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut state = ParserState::new(doc_file.into());
    for line in lines {
        if state.end_of_content {
            break;
        }
        let raw = line.as_ref();
        state.check_section_level(raw);
        state.check_double_whitespace(raw);
        let cleaned = remove_markdown_syntax(raw);
        let cleaned = md_unescape(&cleaned);
        if state.parse_line(&cleaned) {
            continue;
        }
        if state.multiline.is_some() {
            state
                .multiline_text
                .push(python_strip_prefix_chars(&cleaned).to_string());
        }
    }
    ScasParseResult {
        document: state.doc,
        warnings: state.warnings,
    }
}

/// Remove legacy Markdown bold/italic asterisk syntax:
/// `**text**` -> `text`, then `*text*` -> `text`.
pub fn remove_markdown_syntax(text: &str) -> String {
    let bold = md_bold_re().replace_all(text, "$1");
    md_italic_re().replace_all(&bold, "$1").into_owned()
}

/// Reproduce the legacy `md_unescape` transformation sequence.
pub fn md_unescape(s: &str) -> String {
    let mut s = s.replace("<br>", "\n");
    s = s.replace(r"\)", ".");
    for escaped in ["_", "\"", "[", "]", ".", "-", "'", ";", "<", ">", "*", "~"] {
        let pattern = format!("\\{escaped}");
        s = s.replace(&pattern, escaped);
    }
    s = s.replace("Test case:", "");
    s = s.replace("Test Case:", "");
    s = s.replace("TEST CASE:", "");
    s = s.replace("Procedure and execution steps:", "");
    s = s.replace("NOTE", "> NOTE");
    s = s.replace('\u{00ad}', "");
    let numbered = md_numbered_star_re().replace_all(&s, "$1");
    python_splitlines(&numbered)
        .into_iter()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    SectionNr,
    SectionTitle,
    ReqName,
    ReqRef,
    ReqDesc,
    ThreatRefs,
    Header,
    TestName,
    Purpose,
    PreConditions,
    ExecSteps,
    ExpResults,
    EvidenceForm,
}

impl Field {
    fn legacy_name(self) -> &'static str {
        match self {
            Self::SectionNr => "section_nr",
            Self::SectionTitle => "section_title",
            Self::ReqName => "req_name",
            Self::ReqRef => "req_ref",
            Self::ReqDesc => "req_desc",
            Self::ThreatRefs => "threat_refs",
            Self::Header => "header",
            Self::TestName => "test_name",
            Self::Purpose => "purpose",
            Self::PreConditions => "pre_conditions",
            Self::ExecSteps => "exec_steps",
            Self::ExpResults => "exp_results",
            Self::EvidenceForm => "evidence_form",
        }
    }

    fn is_section_field(self) -> bool {
        matches!(
            self,
            Self::SectionNr
                | Self::SectionTitle
                | Self::ReqName
                | Self::ReqRef
                | Self::ReqDesc
                | Self::ThreatRefs
        )
    }
}

struct TestNameMatch {
    header: Option<String>,
    test_name: String,
}

struct ParserState {
    doc: ScasDocument,
    warnings: Vec<ScasParseWarning>,
    end_of_content: bool,
    multiline: Option<Field>,
    multiline_text: Vec<String>,
}

impl ParserState {
    fn new(doc_file: String) -> Self {
        Self {
            doc: ScasDocument {
                doc_file,
                sections: Vec::new(),
            },
            warnings: Vec::new(),
            end_of_content: false,
            multiline: None,
            multiline_text: Vec::new(),
        }
    }

    fn check_section_level(&mut self, text: &str) {
        let Some(caps) = section_level_re().captures(text) else {
            return;
        };
        let Some(level) = caps.name("section_level").map(|m| m.as_str()) else {
            return;
        };
        let Some(number) = caps.name("section_nr").map(|m| m.as_str()) else {
            return;
        };
        let Some(title) = caps.name("section_title").map(|m| m.as_str()) else {
            return;
        };
        let doc_file = self.doc.doc_file.clone();
        if number.chars().any(|ch| ch != '.' && !ch.is_ascii_digit()) {
            self.warnings
                .push(ScasParseWarning::SectionNumberInvalidCharacters {
                    doc_file: doc_file.clone(),
                    section_level: level.to_string(),
                    section_number: number.to_string(),
                    section_title: title.to_string(),
                });
        }
        let level_count = level.chars().count();
        let number_count = number.matches('.').count() + 1;
        if level_count != number_count {
            self.warnings.push(ScasParseWarning::SectionLevelMismatch {
                doc_file,
                section_level: level.to_string(),
                section_number: number.to_string(),
                section_title: title.to_string(),
            });
        }
    }

    fn check_double_whitespace(&mut self, text: &str) {
        if text.contains("  ") {
            self.warnings.push(ScasParseWarning::DoubleWhitespace {
                doc_file: self.doc.doc_file.clone(),
                text: text.replace('\n', ""),
            });
        }
    }

    fn parse_line(&mut self, line: &str) -> bool {
        // Entry order matches legacy SCAS_Parser.entries.
        if let Some(caps) = section_re().captures(line) {
            self.flush_multiline();
            let number = caps
                .name("section_nr")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            let title = caps
                .name("section_title")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            self.doc.sections.push(ScasSection::default());
            self.append_string(Field::SectionNr, number);
            self.append_string(Field::SectionTitle, title);
            return true;
        }
        if end_of_content_re().is_match(line) {
            self.flush_multiline();
            self.end_of_content = true;
            self.multiline = None;
            self.multiline_text.clear();
            return false;
        }
        if multiline_end_re().is_match(line) {
            self.flush_multiline();
            return true;
        }
        if let Some(val) = capture_field(req_name_re(), line, "req_name") {
            self.flush_multiline();
            self.append_string(Field::ReqName, val);
            return true;
        }
        if let Some(val) = capture_field(req_ref_re(), line, "req_ref") {
            self.begin_multiline(Field::ReqRef, val);
            return true;
        }
        if let Some(val) = capture_field(req_desc_re(), line, "req_desc") {
            self.begin_multiline(Field::ReqDesc, val);
            return true;
        }
        if let Some(val) = capture_field(threat_ref_re(), line, "threat_refs") {
            self.begin_multiline(Field::ThreatRefs, val);
            return true;
        }
        if let Some(matched) = match_test_name(line) {
            self.flush_multiline();
            if let Some(header) = matched.header {
                if !header.is_empty() {
                    self.append_string(Field::Header, header);
                }
            }
            if !matched.test_name.is_empty() {
                self.append_string(Field::TestName, matched.test_name);
            }
            return true;
        }
        if let Some(val) = capture_field(purpose_re(), line, "purpose") {
            self.begin_multiline(Field::Purpose, val);
            return true;
        }
        if let Some(val) = capture_field(pre_conditions_re(), line, "pre_conditions") {
            self.begin_multiline(Field::PreConditions, val);
            return true;
        }
        if let Some(val) = capture_field(exec_steps_re(), line, "exec_steps") {
            self.begin_multiline(Field::ExecSteps, val);
            return true;
        }
        if let Some(val) = capture_field(exp_results_re(), line, "exp_results") {
            self.begin_multiline(Field::ExpResults, val);
            return true;
        }
        if let Some(val) = capture_field(evidence_form_re(), line, "evidence_form") {
            self.begin_multiline(Field::EvidenceForm, val);
            return true;
        }
        false
    }

    fn begin_multiline(&mut self, field: Field, value: String) {
        if self.multiline.is_some() && self.multiline != Some(field) {
            self.flush_multiline();
        }
        self.multiline = Some(field);
        if !value.is_empty() {
            self.multiline_text = vec![value];
        }
    }

    fn flush_multiline(&mut self) {
        let Some(field) = self.multiline.take() else {
            return;
        };
        let parts = std::mem::take(&mut self.multiline_text);
        let start = parts
            .iter()
            .position(|part| !part.is_empty())
            .unwrap_or(parts.len());
        let end = parts
            .iter()
            .rposition(|part| !part.is_empty())
            .map_or(start, |index| index + 1);
        let joined = parts[start..end]
            .iter()
            .map(|part| {
                if part.is_empty() {
                    "<br><br>".to_string()
                } else {
                    part.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        self.append_string(field, joined);
    }

    fn append_string(&mut self, field: Field, value: String) {
        if self.doc.sections.is_empty() {
            self.doc.sections.push(ScasSection::default());
        }
        if field.is_section_field() {
            let Some(section) = self.doc.sections.last_mut() else {
                return;
            };
            match field {
                Field::SectionNr => section.section_nr = value,
                Field::SectionTitle => section.section_title = value,
                Field::ReqName => section.req_name = value,
                Field::ReqRef => section.req_ref = value,
                Field::ReqDesc => section.req_desc = value,
                Field::ThreatRefs => section.threat_refs = value,
                _ => {}
            }
            return;
        }

        let doc_file = self.doc.doc_file.clone();
        let Some(section) = self.doc.sections.last_mut() else {
            return;
        };
        if section.testcases.is_empty() {
            section.testcases.push(ScasTestcase::default());
        }
        if matches!(field, Field::TestName | Field::PreConditions) {
            let existing = section
                .testcases
                .last()
                .map(|testcase| match field {
                    Field::TestName => testcase.test_name.clone(),
                    Field::PreConditions => testcase.pre_conditions.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            if !existing.is_empty() {
                self.warnings
                    .push(ScasParseWarning::DuplicateTestcaseAttribute {
                        doc_file,
                        attribute: field.legacy_name().to_string(),
                        existing_value: existing,
                        new_value: value.clone(),
                    });
                let new_testcase = section
                    .testcases
                    .last()
                    .map(|last| ScasTestcase {
                        test_name: last.test_name.clone(),
                        purpose: last.purpose.clone(),
                        ..ScasTestcase::default()
                    })
                    .unwrap_or_default();
                section.testcases.push(new_testcase);
            }
        }
        let Some(testcase) = section.testcases.last_mut() else {
            return;
        };
        match field {
            Field::Header => testcase.header = value,
            Field::TestName => testcase.test_name = value,
            Field::Purpose => testcase.purpose = value,
            Field::PreConditions => testcase.pre_conditions = value,
            Field::ExecSteps => testcase.exec_steps = value,
            Field::ExpResults => testcase.exp_results = value,
            Field::EvidenceForm => testcase.evidence_form = value,
            _ => {}
        }
    }
}

fn capture_field(regex: &Regex, line: &str, name: &str) -> Option<String> {
    regex
        .captures(line)
        .and_then(|caps| caps.name(name))
        .map(|matched| matched.as_str().to_string())
}

fn match_test_name(line: &str) -> Option<TestNameMatch> {
    if let Some(caps) = test_name_header_re().captures(line) {
        let test_name = caps.name("test_name")?;
        let header = caps.name("header").map(|m| m.as_str().to_string());
        return Some(TestNameMatch {
            header,
            test_name: test_name.as_str().to_string(),
        });
    }
    let caps = test_name_bare_re().captures(line)?;
    let test_name = caps.name("test_name")?.as_str().to_string();
    Some(TestNameMatch {
        header: None,
        test_name,
    })
}

/// Python `str.strip("> ")` used for multiline continuation lines.
fn python_strip_prefix_chars(text: &str) -> &str {
    text.trim_matches(|ch| ch == '>' || ch == ' ')
}

/// Python `str.splitlines()` line splitting (without terminating newlines).
fn python_splitlines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r' | '\u{000b}' | '\u{000c}' | '\u{001c}'
                ..='\u{001e}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..index]);
        let mut next_start = index + ch.len_utf8();
        if ch == '\r' {
            if let Some(&(next_index, '\n')) = chars.peek() {
                chars.next();
                next_start = next_index + '\n'.len_utf8();
            }
        }
        start = next_start;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn regex_cell(slot: &'static OnceLock<Regex>, pattern: &'static str) -> &'static Regex {
    slot.get_or_init(|| Regex::new(pattern).expect("static SCAS parser regex must compile"))
}

fn section_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(
        &RE,
        r"^.*?#{3,6} (?P<section_nr>[.0-9]+) (?P<section_title>.?[^,\n\r{]+)",
    )
}

fn end_of_content_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^#{5,8} Annex")
}

fn multiline_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"^##")
}

fn req_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Requirement Name:+ (?P<req_name>.+)")
}

fn req_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Requirement References?:+(?P<req_ref>.+)")
}

fn req_desc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Requirement Description:+(?P<req_desc>.*)")
}

fn threat_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Threat References?:+(?P<threat_refs>.*)")
}

fn test_name_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(
        &RE,
        r"(?i)^[> ]*(?P<header>(?:\*+)?Test Name(?:\s\/\sID)?(?:[*:]+)?\s*(?:\n*\s*)?)(?P<test_name>[^\r\n]+)",
    )
}

fn test_name_bare_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*(?P<test_name>TC_\S+)")
}

fn purpose_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Purpose:?(?P<purpose>.*)")
}

fn pre_conditions_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Pre-Conditions?:?(?P<pre_conditions>.*)")
}

fn exec_steps_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Execution(?: Step)?s?:?(?P<exec_steps>.*)")
}

fn exp_results_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"(?i)^[> ]*Expected Results:?(?P<exp_results>.*)")
}

fn evidence_form_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(
        &RE,
        r"(?i)^[> ]*Expected (?:format of )?[Ee]vidence:?(?P<evidence_form>.*)",
    )
}

fn md_bold_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"\*\*([^*]+)\*\*")
}

fn md_italic_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"\*([^*]+)\*")
}

fn md_numbered_star_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(&RE, r"\*(?P<num>\d{1,2})\*")
}

fn section_level_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex_cell(
        &RE,
        r"^.*?(?P<section_level>#{1,6}) (?P<section_nr>[.0-9*]+) (?P<section_title>.?[^,\n\r{]+)",
    )
}
