//! SCAS document and comparison exports in CSV, JSON and Markdown formats.
//!
//! Legacy semantics ported from `scas_browser.py` (`_document_export_response`,
//! `_comparison_export_response`, `_plain`, `_safe_filename`):
//!
//! - Document exports use raw `test` table rows (never rendered HTML) and keep
//!   the legacy database column names, including `evidence_form`.
//! - CSV uses minimal RFC 4180 quoting with Python `csv.writer` line endings
//!   (`\r\n`). `NULL` database values become empty fields in CSV and `null` in
//!   JSON; empty strings remain `""`.
//! - JSON is formatted like Python `json.dumps(..., indent=2,
//!   ensure_ascii=False)` with deterministic insertion-order keys.
//! - Comparison exports always use [`CompareResult::changed_pairs`] (unchanged
//!   pairs are excluded) and the full [`CompareResult::summary`]; visibility
//!   options (`only_changed` / `ais_only`) never alter export content.
//! - Comparison Markdown table cells use the legacy `md_escape` rule (`|` ->
//!   `\|`, `\n` -> space) for `scas_doc_processor`-style table cells; all other
//!   comparison fields pass through the legacy `_plain` HTML stripper/entity
//!   decoder/whitespace collapser.
//!
//! Attachment MIME types are the exact legacy values (`text/csv`,
//! `application/json`, `text/markdown`); HTTP adapters may append the UTF-8
//! charset when constructing `Content-Type` headers.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use rusqlite::types::ValueRef;
use rusqlite::Row;

use crate::compare::CompareResult;
use crate::db::{ScasDb, ScasError};
use crate::helpers::sanitize_attachment_filename;
use crate::model::{Doc, ScasTest};

/// Legacy document CSV column order (`TEST_COLUMNS`).
pub const TEST_COLUMNS: [&str; 13] = [
    "test_id",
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

/// Legacy comparison CSV header order.
pub const COMPARE_COLUMNS: [&str; 7] = [
    "status",
    "section_nr",
    "section_title",
    "test_name",
    "changed_fields",
    "doc1_id",
    "doc2_id",
];

/// Legacy document Markdown fields and labels, in order.
pub const DOCUMENT_MARKDOWN_FIELDS: [(&str, &str); 10] = [
    ("test_name", "Test name"),
    ("threat_refs", "Threat reference"),
    ("req_name", "Requirement name"),
    ("req_ref", "Requirement reference"),
    ("req_desc", "Requirement description"),
    ("purpose", "Test purpose"),
    ("pre_conditions", "Pre-conditions"),
    ("exec_steps", "Execution steps"),
    ("exp_results", "Expected results"),
    ("evidence_form", "Evidence format"),
];

/// Export format selected by the legacy `?format=` query parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportFormat {
    Csv,
    Json,
    Markdown,
}

impl ExportFormat {
    /// Case-insensitive exact parse matching legacy
    /// `request.args.get("format", "").lower()`; no trimming is applied.
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            "markdown" => Some(Self::Markdown),
            _ => None,
        }
    }

    /// Legacy format name (`csv`, `json`, `markdown`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Markdown => "markdown",
        }
    }

    /// Attachment filename extension.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Markdown => "md",
        }
    }

    /// Legacy attachment MIME type.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv",
            Self::Json => "application/json",
            Self::Markdown => "text/markdown",
        }
    }
}

/// Export response body and attachment metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPayload {
    pub content_type: &'static str,
    pub filename: String,
    pub body: String,
}

impl ExportPayload {
    /// Build a payload from its raw parts.
    pub fn new(content_type: &'static str, filename: impl Into<String>, body: String) -> Self {
        Self {
            content_type,
            filename: filename.into(),
            body,
        }
    }

    /// Legacy `Content-Disposition` header value
    /// (`attachment; filename="<filename>"`).
    pub fn content_disposition(&self) -> String {
        format!("attachment; filename=\"{}\"", self.filename)
    }
}

/// One comparison export row (already plain-text decoded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareExportRow {
    pub status: String,
    pub section_nr: String,
    pub section_title: String,
    pub test_name: String,
    pub changed_fields: String,
    pub doc1_id: String,
    pub doc2_id: String,
}

impl CompareExportRow {
    /// Fields in [`COMPARE_COLUMNS`] order.
    pub fn fields(&self) -> [&str; 7] {
        [
            &self.status,
            &self.section_nr,
            &self.section_title,
            &self.test_name,
            &self.changed_fields,
            &self.doc1_id,
            &self.doc2_id,
        ]
    }
}

fn raw_field<'a>(test: &'a ScasTest, column: &str) -> Option<&'a str> {
    match column {
        "test_id" => test.test_id.as_deref(),
        "section_nr" => test.section_nr.as_deref(),
        "section_title" => test.section_title.as_deref(),
        "threat_refs" => test.threat_refs.as_deref(),
        "test_name" => test.test_name.as_deref(),
        "req_name" => test.req_name.as_deref(),
        "req_ref" => test.req_ref.as_deref(),
        "req_desc" => test.req_desc.as_deref(),
        "purpose" => test.purpose.as_deref(),
        "pre_conditions" => test.pre_conditions.as_deref(),
        "exec_steps" => test.exec_steps.as_deref(),
        "exp_results" => test.exp_results.as_deref(),
        "evidence_form" => test.evidence_form.as_deref(),
        _ => None,
    }
}

/// Python `csv.writer` minimal quoting for one record, ending in CRLF.
fn csv_record(fields: &[String]) -> String {
    let mut record = String::new();
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            record.push(',');
        }
        let needs_quote =
            field.contains([',', '"', '\r', '\n']) || (fields.len() == 1 && field.is_empty());
        if needs_quote {
            record.push('"');
            for character in field.chars() {
                if character == '"' {
                    record.push('"');
                }
                record.push(character);
            }
            record.push('"');
        } else {
            record.push_str(field);
        }
    }
    record.push_str("\r\n");
    record
}

/// Minimal deterministic JSON value used for `indent=2, ensure_ascii=False`
/// output matching Python's `json.dumps`.
enum JsonValue {
    Null,
    Str(String),
    Number(usize),
    Array(Vec<JsonValue>),
    Object(Vec<(&'static str, JsonValue)>),
}

impl JsonValue {
    fn optional_string(value: Option<&str>) -> Self {
        match value {
            Some(value) => Self::Str(value.to_owned()),
            None => Self::Null,
        }
    }

    fn string(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

fn write_json_string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn push_indent(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push(' ');
    }
}

fn write_json_value(out: &mut String, value: &JsonValue, indent: usize) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Str(text) => write_json_string(out, text),
        JsonValue::Number(number) => out.push_str(&number.to_string()),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                push_indent(out, indent + 2);
                write_json_value(out, item, indent + 2);
                if index + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(out, indent);
            out.push(']');
        }
        JsonValue::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (index, (key, item)) in entries.iter().enumerate() {
                push_indent(out, indent + 2);
                write_json_string(out, key);
                out.push_str(": ");
                write_json_value(out, item, indent + 2);
                if index + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(out, indent);
            out.push('}');
        }
    }
}

fn pretty_json(value: &JsonValue) -> String {
    let mut out = String::new();
    write_json_value(&mut out, value, 0);
    out
}

static HTML_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]+>").expect("valid HTML tag regex"));
static CHARREF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(#[0-9]+;?|#[xX][0-9a-fA-F]+;?|[^\t\n\f <&#;]{1,32};?)")
        .expect("valid HTML character-reference regex")
});

fn decode_named_entity(candidate: &str) -> String {
    if let Some(value) = named_entity(candidate) {
        return value.to_owned();
    }
    let characters: Vec<(usize, char)> = candidate.char_indices().collect();
    for prefix_chars in (2..characters.len()).rev() {
        let end = characters[prefix_chars].0;
        if let Some(value) = named_entity(&candidate[..end]) {
            let mut out = String::from(value);
            out.push_str(&candidate[end..]);
            return out;
        }
    }
    let mut out = String::with_capacity(candidate.len() + 1);
    out.push('&');
    out.push_str(candidate);
    out
}

fn decode_numeric_charref(digits: &str) -> String {
    let (digits, radix) = if let Some(hex) = digits
        .strip_prefix('x')
        .or_else(|| digits.strip_prefix('X'))
    {
        (hex, 16)
    } else {
        (digits, 10)
    };
    let digits = digits.strip_suffix(';').unwrap_or(digits);
    let number = match u64::from_str_radix(digits, radix) {
        Ok(number) => number,
        Err(_) => return "\u{FFFD}".to_owned(),
    };

    match number {
        0 => return "\u{FFFD}".to_owned(),
        13 => return "\r".to_owned(),
        128 => return "€".to_owned(),
        129 => return "\u{81}".to_owned(),
        130 => return "‚".to_owned(),
        131 => return "ƒ".to_owned(),
        132 => return "„".to_owned(),
        133 => return "…".to_owned(),
        134 => return "†".to_owned(),
        135 => return "‡".to_owned(),
        136 => return "ˆ".to_owned(),
        137 => return "‰".to_owned(),
        138 => return "Š".to_owned(),
        139 => return "‹".to_owned(),
        140 => return "Œ".to_owned(),
        141 => return "\u{8d}".to_owned(),
        142 => return "Ž".to_owned(),
        143 => return "\u{8f}".to_owned(),
        144 => return "\u{90}".to_owned(),
        145 => return "‘".to_owned(),
        146 => return "’".to_owned(),
        147 => return "“".to_owned(),
        148 => return "”".to_owned(),
        149 => return "•".to_owned(),
        150 => return "–".to_owned(),
        151 => return "—".to_owned(),
        152 => return "˜".to_owned(),
        153 => return "™".to_owned(),
        154 => return "š".to_owned(),
        155 => return "›".to_owned(),
        156 => return "œ".to_owned(),
        157 => return "\u{9d}".to_owned(),
        158 => return "ž".to_owned(),
        159 => return "Ÿ".to_owned(),
        _ => {}
    }

    if number > 0x10FFFF || (0xD800..=0xDFFF).contains(&number) {
        return "\u{FFFD}".to_owned();
    }

    if (1..=8).contains(&number)
        || number == 11
        || (14..=31).contains(&number)
        || number == 127
        || (0xFDD0..=0xFDEF).contains(&number)
        || (number & 0xFFFF) == 0xFFFE
        || (number & 0xFFFF) == 0xFFFF
    {
        return String::new();
    }

    char::from_u32(number as u32)
        .map(|character| character.to_string())
        .unwrap_or_else(|| "\u{FFFD}".to_owned())
}

fn named_entity(name: &str) -> Option<&'static str> {
    match name {
        "amp" | "amp;" => Some("&"),
        "lt" | "lt;" => Some("<"),
        "gt" | "gt;" => Some(">"),
        "quot" | "quot;" => Some("\""),
        "apos;" => Some("'"),
        "nbsp" | "nbsp;" => Some("\u{a0}"),
        "iexcl" | "iexcl;" => Some("¡"),
        "cent" | "cent;" => Some("¢"),
        "pound" | "pound;" => Some("£"),
        "curren" | "curren;" => Some("¤"),
        "yen" | "yen;" => Some("¥"),
        "brvbar" | "brvbar;" => Some("¦"),
        "sect" | "sect;" => Some("§"),
        "uml" | "uml;" => Some("¨"),
        "copy" | "copy;" => Some("©"),
        "ordf" | "ordf;" => Some("ª"),
        "laquo" | "laquo;" => Some("«"),
        "not" | "not;" => Some("¬"),
        "shy" | "shy;" => Some("\u{ad}"),
        "reg" | "reg;" => Some("®"),
        "macr" | "macr;" => Some("¯"),
        "deg" | "deg;" => Some("°"),
        "plusmn" | "plusmn;" => Some("±"),
        "sup2" | "sup2;" => Some("²"),
        "sup3" | "sup3;" => Some("³"),
        "acute" | "acute;" => Some("´"),
        "micro" | "micro;" => Some("µ"),
        "para" | "para;" => Some("¶"),
        "middot" | "middot;" => Some("·"),
        "cedil" | "cedil;" => Some("¸"),
        "sup1" | "sup1;" => Some("¹"),
        "ordm" | "ordm;" => Some("º"),
        "raquo" | "raquo;" => Some("»"),
        "frac14" | "frac14;" => Some("¼"),
        "frac12" | "frac12;" => Some("½"),
        "frac34" | "frac34;" => Some("¾"),
        "iquest" | "iquest;" => Some("¿"),
        "Agrave" | "Agrave;" => Some("À"),
        "Aacute" | "Aacute;" => Some("Á"),
        "Acirc" | "Acirc;" => Some("Â"),
        "Atilde" | "Atilde;" => Some("Ã"),
        "Auml" | "Auml;" => Some("Ä"),
        "Aring" | "Aring;" => Some("Å"),
        "AElig" | "AElig;" => Some("Æ"),
        "Ccedil" | "Ccedil;" => Some("Ç"),
        "Egrave" | "Egrave;" => Some("È"),
        "Eacute" | "Eacute;" => Some("É"),
        "Ecirc" | "Ecirc;" => Some("Ê"),
        "Euml" | "Euml;" => Some("Ë"),
        "Igrave" | "Igrave;" => Some("Ì"),
        "Iacute" | "Iacute;" => Some("Í"),
        "Icirc" | "Icirc;" => Some("Î"),
        "Iuml" | "Iuml;" => Some("Ï"),
        "ETH" | "ETH;" => Some("Ð"),
        "Ntilde" | "Ntilde;" => Some("Ñ"),
        "Ograve" | "Ograve;" => Some("Ò"),
        "Oacute" | "Oacute;" => Some("Ó"),
        "Ocirc" | "Ocirc;" => Some("Ô"),
        "Otilde" | "Otilde;" => Some("Õ"),
        "Ouml" | "Ouml;" => Some("Ö"),
        "times" | "times;" => Some("×"),
        "Oslash" | "Oslash;" => Some("Ø"),
        "Ugrave" | "Ugrave;" => Some("Ù"),
        "Uacute" | "Uacute;" => Some("Ú"),
        "Ucirc" | "Ucirc;" => Some("Û"),
        "Uuml" | "Uuml;" => Some("Ü"),
        "Yacute" | "Yacute;" => Some("Ý"),
        "THORN" | "THORN;" => Some("Þ"),
        "szlig" | "szlig;" => Some("ß"),
        "agrave" | "agrave;" => Some("à"),
        "aacute" | "aacute;" => Some("á"),
        "acirc" | "acirc;" => Some("â"),
        "atilde" | "atilde;" => Some("ã"),
        "auml" | "auml;" => Some("ä"),
        "aring" | "aring;" => Some("å"),
        "aelig" | "aelig;" => Some("æ"),
        "ccedil" | "ccedil;" => Some("ç"),
        "egrave" | "egrave;" => Some("è"),
        "eacute" | "eacute;" => Some("é"),
        "ecirc" | "ecirc;" => Some("ê"),
        "euml" | "euml;" => Some("ë"),
        "igrave" | "igrave;" => Some("ì"),
        "iacute" | "iacute;" => Some("í"),
        "icirc" | "icirc;" => Some("î"),
        "iuml" | "iuml;" => Some("ï"),
        "eth" | "eth;" => Some("ð"),
        "ntilde" | "ntilde;" => Some("ñ"),
        "ograve" | "ograve;" => Some("ò"),
        "oacute" | "oacute;" => Some("ó"),
        "ocirc" | "ocirc;" => Some("ô"),
        "otilde" | "otilde;" => Some("õ"),
        "ouml" | "ouml;" => Some("ö"),
        "divide" | "divide;" => Some("÷"),
        "oslash" | "oslash;" => Some("ø"),
        "ugrave" | "ugrave;" => Some("ù"),
        "uacute" | "uacute;" => Some("ú"),
        "ucirc" | "ucirc;" => Some("û"),
        "uuml" | "uuml;" => Some("ü"),
        "yacute" | "yacute;" => Some("ý"),
        "thorn" | "thorn;" => Some("þ"),
        "yuml" | "yuml;" => Some("ÿ"),
        "OElig;" => Some("Œ"),
        "oelig;" => Some("œ"),
        "Scaron;" => Some("Š"),
        "scaron;" => Some("š"),
        "Yuml;" => Some("Ÿ"),
        "fnof;" => Some("ƒ"),
        "circ;" => Some("ˆ"),
        "tilde;" => Some("˜"),
        "Alpha;" => Some("Α"),
        "Beta;" => Some("Β"),
        "Gamma;" => Some("Γ"),
        "Delta;" => Some("Δ"),
        "Epsilon;" => Some("Ε"),
        "Zeta;" => Some("Ζ"),
        "Eta;" => Some("Η"),
        "Theta;" => Some("Θ"),
        "Iota;" => Some("Ι"),
        "Kappa;" => Some("Κ"),
        "Lambda;" => Some("Λ"),
        "Mu;" => Some("Μ"),
        "Nu;" => Some("Ν"),
        "Xi;" => Some("Ξ"),
        "Omicron;" => Some("Ο"),
        "Pi;" => Some("Π"),
        "Rho;" => Some("Ρ"),
        "Sigma;" => Some("Σ"),
        "Tau;" => Some("Τ"),
        "Upsilon;" => Some("Υ"),
        "Phi;" => Some("Φ"),
        "Chi;" => Some("Χ"),
        "Psi;" => Some("Ψ"),
        "Omega;" => Some("Ω"),
        "alpha;" => Some("α"),
        "beta;" => Some("β"),
        "gamma;" => Some("γ"),
        "delta;" => Some("δ"),
        "epsilon;" => Some("ε"),
        "zeta;" => Some("ζ"),
        "eta;" => Some("η"),
        "theta;" => Some("θ"),
        "iota;" => Some("ι"),
        "kappa;" => Some("κ"),
        "lambda;" => Some("λ"),
        "mu;" => Some("μ"),
        "nu;" => Some("ν"),
        "xi;" => Some("ξ"),
        "omicron;" => Some("ο"),
        "pi;" => Some("π"),
        "rho;" => Some("ρ"),
        "sigmaf;" => Some("ς"),
        "sigma;" => Some("σ"),
        "tau;" => Some("τ"),
        "upsilon;" => Some("υ"),
        "phi;" => Some("φ"),
        "chi;" => Some("χ"),
        "psi;" => Some("ψ"),
        "omega;" => Some("ω"),
        "thetasym;" => Some("ϑ"),
        "upsih;" => Some("ϒ"),
        "piv;" => Some("ϖ"),
        "ensp;" => Some("\u{2002}"),
        "emsp;" => Some("\u{2003}"),
        "thinsp;" => Some("\u{2009}"),
        "zwnj;" => Some("\u{200c}"),
        "zwj;" => Some("\u{200d}"),
        "lrm;" => Some("\u{200e}"),
        "rlm;" => Some("\u{200f}"),
        "ndash;" => Some("–"),
        "mdash;" => Some("—"),
        "lsquo;" => Some("‘"),
        "rsquo;" => Some("’"),
        "sbquo;" => Some("‚"),
        "ldquo;" => Some("“"),
        "rdquo;" => Some("”"),
        "bdquo;" => Some("„"),
        "dagger;" => Some("†"),
        "Dagger;" => Some("‡"),
        "bull;" => Some("•"),
        "hellip;" => Some("…"),
        "permil;" => Some("‰"),
        "prime;" => Some("′"),
        "Prime;" => Some("″"),
        "lsaquo;" => Some("‹"),
        "rsaquo;" => Some("›"),
        "oline;" => Some("‾"),
        "frasl;" => Some("⁄"),
        "euro;" => Some("€"),
        "image;" => Some("ℑ"),
        "weierp;" => Some("℘"),
        "real;" => Some("ℜ"),
        "trade;" => Some("™"),
        "alefsym;" => Some("ℵ"),
        "larr;" => Some("←"),
        "uarr;" => Some("↑"),
        "rarr;" => Some("→"),
        "darr;" => Some("↓"),
        "harr;" => Some("↔"),
        "crarr;" => Some("↵"),
        "lArr;" => Some("⇐"),
        "uArr;" => Some("⇑"),
        "rArr;" => Some("⇒"),
        "dArr;" => Some("⇓"),
        "hArr;" => Some("⇔"),
        "forall;" => Some("∀"),
        "part;" => Some("∂"),
        "exist;" => Some("∃"),
        "empty;" => Some("∅"),
        "nabla;" => Some("∇"),
        "isin;" => Some("∈"),
        "notin;" => Some("∉"),
        "ni;" => Some("∋"),
        "prod;" => Some("∏"),
        "sum;" => Some("∑"),
        "minus;" => Some("−"),
        "lowast;" => Some("∗"),
        "radic;" => Some("√"),
        "prop;" => Some("∝"),
        "infin;" => Some("∞"),
        "ang;" => Some("∠"),
        "and;" => Some("∧"),
        "or;" => Some("∨"),
        "cap;" => Some("∩"),
        "cup;" => Some("∪"),
        "int;" => Some("∫"),
        "there4;" => Some("∴"),
        "sim;" => Some("∼"),
        "cong;" => Some("≅"),
        "asymp;" => Some("≈"),
        "ne;" => Some("≠"),
        "equiv;" => Some("≡"),
        "le;" => Some("≤"),
        "ge;" => Some("≥"),
        "sub;" => Some("⊂"),
        "sup;" => Some("⊃"),
        "nsub;" => Some("⊄"),
        "sube;" => Some("⊆"),
        "supe;" => Some("⊇"),
        "oplus;" => Some("⊕"),
        "otimes;" => Some("⊗"),
        "perp;" => Some("⊥"),
        "sdot;" => Some("⋅"),
        "lceil;" => Some("⌈"),
        "rceil;" => Some("⌉"),
        "lfloor;" => Some("⌊"),
        "rfloor;" => Some("⌋"),
        "lang;" => Some("〈"),
        "rang;" => Some("〉"),
        "loz;" => Some("◊"),
        "spades;" => Some("♠"),
        "clubs;" => Some("♣"),
        "hearts;" => Some("♥"),
        "diams;" => Some("♦"),
        _ => None,
    }
}

fn html_unescape(value: &str) -> String {
    if !value.contains('&') {
        return value.to_owned();
    }
    CHARREF_RE
        .replace_all(value, |captures: &Captures<'_>| {
            let entity = &captures[1];
            if let Some(digits) = entity.strip_prefix('#') {
                decode_numeric_charref(digits)
            } else {
                decode_named_entity(entity)
            }
        })
        .into_owned()
}

fn is_python_whitespace(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

/// Legacy `_plain(value)`: replace HTML tags with spaces, decode HTML
/// character references, collapse whitespace runs to one space and trim.
pub fn plain(value: &str) -> String {
    let without_tags = HTML_TAG_RE.replace_all(value, " ");
    let unescaped = html_unescape(&without_tags);
    let mut output = String::with_capacity(unescaped.len());
    let mut pending_space = false;
    for character in unescaped.chars() {
        if is_python_whitespace(character) {
            if !output.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                output.push(' ');
                pending_space = false;
            }
            output.push(character);
        }
    }
    output
}

/// Legacy `md_escape` helper for Markdown table cells: escape pipes and turn
/// newlines into spaces.
pub fn markdown_escape(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

/// `_document_export_response` basename before the extension.
pub fn document_export_basename(doc: &Doc) -> String {
    sanitize_attachment_filename(&format!("{}_{}", doc.nf_name(), doc.doc_id()))
}

/// `_comparison_export_response` basename before the extension.
pub fn compare_export_basename(compare: &CompareResult) -> String {
    sanitize_attachment_filename(&format!(
        "compare_{}_{}",
        compare.left_document().doc_id(),
        compare.right_document().doc_id()
    ))
}

fn document_payload(doc: &Doc, format: ExportFormat, body: String) -> ExportPayload {
    let filename = format!("{}.{}", document_export_basename(doc), format.extension());
    ExportPayload::new(format.content_type(), filename, body)
}

fn compare_payload(compare: &CompareResult, format: ExportFormat, body: String) -> ExportPayload {
    let filename = format!(
        "{}.{}",
        compare_export_basename(compare),
        format.extension()
    );
    ExportPayload::new(format.content_type(), filename, body)
}

/// Build a document CSV payload from raw test rows.
pub fn document_csv(doc: &Doc, tests: &[ScasTest]) -> ExportPayload {
    let header: Vec<String> = TEST_COLUMNS
        .iter()
        .map(|column| (*column).to_owned())
        .collect();
    let mut body = csv_record(&header);
    for test in tests {
        let row: Vec<String> = TEST_COLUMNS
            .iter()
            .map(|column| raw_field(test, column).unwrap_or("").to_owned())
            .collect();
        body.push_str(&csv_record(&row));
    }
    document_payload(doc, ExportFormat::Csv, body)
}

/// Build a document JSON payload from raw test rows.
pub fn document_json(doc: &Doc, tests: &[ScasTest]) -> ExportPayload {
    let document = JsonValue::Object(vec![
        ("doc_id", JsonValue::optional_string(doc.doc_id.as_deref())),
        (
            "doc_number",
            JsonValue::optional_string(doc.doc_number.as_deref()),
        ),
        (
            "nf_name",
            JsonValue::optional_string(doc.nf_name.as_deref()),
        ),
        ("version", JsonValue::Str(doc.version_string())),
    ]);
    let test_values: Vec<JsonValue> = tests
        .iter()
        .map(|test| {
            JsonValue::Object(
                TEST_COLUMNS
                    .iter()
                    .map(|column| (*column, JsonValue::optional_string(raw_field(test, column))))
                    .collect(),
            )
        })
        .collect();
    let payload = JsonValue::Object(vec![
        ("document", document),
        ("tests", JsonValue::Array(test_values)),
    ]);
    document_payload(doc, ExportFormat::Json, pretty_json(&payload))
}

/// Build a document Markdown payload from raw test rows.
pub fn document_markdown(doc: &Doc, tests: &[ScasTest]) -> ExportPayload {
    let mut lines = vec![
        format!(
            "# {} {} {}",
            doc.nf_name(),
            doc.doc_number(),
            doc.version_string()
        ),
        String::new(),
    ];
    for test in tests {
        lines.push(format!(
            "## {} {}",
            test.section_nr.as_deref().unwrap_or(""),
            test.section_title.as_deref().unwrap_or("")
        ));
        lines.push(String::new());
        for (column, label) in DOCUMENT_MARKDOWN_FIELDS {
            if let Some(value) = raw_field(test, column) {
                if !value.is_empty() {
                    lines.push(format!("- **{label}:** {value}"));
                }
            }
        }
        lines.push(String::new());
    }
    document_payload(doc, ExportFormat::Markdown, lines.join("\n"))
}

/// Build a document export payload from an already loaded document row and
/// raw test rows.
pub fn document_export(doc: &Doc, raw_tests: &[ScasTest], format: ExportFormat) -> ExportPayload {
    match format {
        ExportFormat::Csv => document_csv(doc, raw_tests),
        ExportFormat::Json => document_json(doc, raw_tests),
        ExportFormat::Markdown => document_markdown(doc, raw_tests),
    }
}

fn load_raw_tests(db: &ScasDb, doc_id: &str) -> Result<Vec<ScasTest>, ScasError> {
    let conn = db.connect_read_only()?;
    let select = TEST_COLUMNS
        .iter()
        .map(|column| format!("t.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {select} FROM test t \
         INNER JOIN test_to_doc td ON td.test_id = t.test_id \
         WHERE td.doc_id = ?1 \
         ORDER BY t.section_nr"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([doc_id], map_test_row)?;
    let mut tests = Vec::new();
    for row in rows {
        tests.push(row?);
    }
    Ok(tests)
}

fn opt_string(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(number.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    })
}

fn map_test_row(row: &Row<'_>) -> rusqlite::Result<ScasTest> {
    Ok(ScasTest {
        test_id: opt_string(row, 0)?,
        section_nr: opt_string(row, 1)?,
        section_title: opt_string(row, 2)?,
        threat_refs: opt_string(row, 3)?,
        test_name: opt_string(row, 4)?,
        req_name: opt_string(row, 5)?,
        req_ref: opt_string(row, 6)?,
        req_desc: opt_string(row, 7)?,
        purpose: opt_string(row, 8)?,
        pre_conditions: opt_string(row, 9)?,
        exec_steps: opt_string(row, 10)?,
        exp_results: opt_string(row, 11)?,
        evidence_form: opt_string(row, 12)?,
    })
}

/// Load raw tests for an edition and build its export payload.
///
/// Returns `Ok(None)` when `doc_id` does not exist.
pub fn export_document(
    db: &ScasDb,
    doc_id: &str,
    format: ExportFormat,
) -> Result<Option<ExportPayload>, ScasError> {
    let Some(doc) = db.document(doc_id)? else {
        return Ok(None);
    };
    let tests = load_raw_tests(db, doc_id)?;
    Ok(Some(document_export(&doc, &tests, format)))
}

/// Explicit Specs-base variant of [`export_document`].
///
/// Document exports keep raw database values and never render Specs links, so
/// the base URL does not affect the payload.
pub fn export_document_with_specs_base(
    db: &ScasDb,
    doc_id: &str,
    format: ExportFormat,
    _specs_base: &str,
) -> Result<Option<ExportPayload>, ScasError> {
    export_document(db, doc_id, format)
}

/// Route-validated document export (`doc_id` must belong to `doc_number`).
///
/// Mirrors legacy `_get_document(con, doc_id, doc_num)`: returns `Ok(None)` on
/// a missing document or mismatching/NULL `doc_number`.
pub fn export_document_for_doc(
    db: &ScasDb,
    doc_number: &str,
    doc_id: &str,
    format: ExportFormat,
) -> Result<Option<ExportPayload>, ScasError> {
    let Some(doc) = db.document(doc_id)? else {
        return Ok(None);
    };
    if doc.doc_number.as_deref() != Some(doc_number) {
        return Ok(None);
    }
    let tests = load_raw_tests(db, doc_id)?;
    Ok(Some(document_export(&doc, &tests, format)))
}

/// Explicit Specs-base variant of [`export_document_for_doc`].
pub fn export_document_for_doc_with_specs_base(
    db: &ScasDb,
    doc_number: &str,
    doc_id: &str,
    format: ExportFormat,
    _specs_base: &str,
) -> Result<Option<ExportPayload>, ScasError> {
    export_document_for_doc(db, doc_number, doc_id, format)
}

/// Build comparison export rows from `compare.changed_pairs`.
pub fn compare_export_rows(compare: &CompareResult) -> Vec<CompareExportRow> {
    compare
        .changed_pairs
        .iter()
        .map(|pair| {
            let test = pair.representative();
            CompareExportRow {
                status: pair.status.as_str().to_owned(),
                section_nr: plain(&test.section_nr),
                section_title: plain(&test.section_title),
                test_name: plain(&test.test_name),
                changed_fields: pair.changed_fields.join(", "),
                doc1_id: if !pair.left.test_id.is_empty() {
                    compare.left_document().doc_id().to_owned()
                } else {
                    String::new()
                },
                doc2_id: if !pair.right.test_id.is_empty() {
                    compare.right_document().doc_id().to_owned()
                } else {
                    String::new()
                },
            }
        })
        .collect()
}

/// Build a comparison CSV payload from `compare.changed_pairs`.
pub fn compare_csv(compare: &CompareResult) -> ExportPayload {
    let header: Vec<String> = COMPARE_COLUMNS
        .iter()
        .map(|column| (*column).to_owned())
        .collect();
    let mut body = csv_record(&header);
    for row in compare_export_rows(compare) {
        let fields: Vec<String> = row
            .fields()
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        body.push_str(&csv_record(&fields));
    }
    compare_payload(compare, ExportFormat::Csv, body)
}

/// Build a comparison JSON payload from `compare.changed_pairs` and the full
/// compare summary.
pub fn compare_json(compare: &CompareResult) -> ExportPayload {
    let left = JsonValue::Object(vec![
        (
            "doc_id",
            JsonValue::string(compare.left_document().doc_id()),
        ),
        (
            "version",
            JsonValue::Str(compare.left_document().version_string()),
        ),
    ]);
    let right = JsonValue::Object(vec![
        (
            "doc_id",
            JsonValue::string(compare.right_document().doc_id()),
        ),
        (
            "version",
            JsonValue::Str(compare.right_document().version_string()),
        ),
    ]);
    let documents = JsonValue::Object(vec![("left", left), ("right", right)]);
    let summary = JsonValue::Object(vec![
        ("changed", JsonValue::Number(compare.summary.changed)),
        ("added", JsonValue::Number(compare.summary.added)),
        ("removed", JsonValue::Number(compare.summary.removed)),
        ("unchanged", JsonValue::Number(compare.summary.unchanged)),
    ]);
    let changes: Vec<JsonValue> = compare_export_rows(compare)
        .into_iter()
        .map(|row| {
            JsonValue::Object(vec![
                ("status", JsonValue::Str(row.status)),
                ("section_nr", JsonValue::Str(row.section_nr)),
                ("section_title", JsonValue::Str(row.section_title)),
                ("test_name", JsonValue::Str(row.test_name)),
                ("changed_fields", JsonValue::Str(row.changed_fields)),
                ("doc1_id", JsonValue::Str(row.doc1_id)),
                ("doc2_id", JsonValue::Str(row.doc2_id)),
            ])
        })
        .collect();
    let payload = JsonValue::Object(vec![
        ("documents", documents),
        ("summary", summary),
        ("changes", JsonValue::Array(changes)),
    ]);
    compare_payload(compare, ExportFormat::Json, pretty_json(&payload))
}

/// Build a comparison Markdown payload from `compare.changed_pairs` and the
/// full compare summary.
pub fn compare_markdown(compare: &CompareResult) -> ExportPayload {
    let mut lines = vec![
        format!(
            "# Comparison: {} {} → {}",
            compare.left_document().nf_name(),
            compare.left_document().version_string(),
            compare.right_document().version_string()
        ),
        String::new(),
        format!(
            "{} changed, {} added, {} removed, {} unchanged",
            compare.summary.changed,
            compare.summary.added,
            compare.summary.removed,
            compare.summary.unchanged
        ),
        String::new(),
        "| Status | Section | Title | Changed fields |".to_owned(),
        "|---|---|---|---|".to_owned(),
    ];
    for row in compare_export_rows(compare) {
        lines.push(format!(
            "| {} | {} | {} | {} |",
            markdown_escape(&row.status),
            markdown_escape(&row.section_nr),
            markdown_escape(&row.section_title),
            markdown_escape(&row.changed_fields)
        ));
    }
    compare_payload(compare, ExportFormat::Markdown, lines.join("\n"))
}

/// Build a comparison export payload from a loaded compare result.
///
/// Always uses `compare.changed_pairs` and the full `compare.summary`, ignoring
/// `only_changed` / `ais_only` visibility options.
pub fn export_compare(compare: &CompareResult, format: ExportFormat) -> ExportPayload {
    match format {
        ExportFormat::Csv => compare_csv(compare),
        ExportFormat::Json => compare_json(compare),
        ExportFormat::Markdown => compare_markdown(compare),
    }
}
