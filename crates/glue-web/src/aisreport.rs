//! Hub AIS report page, downloads and Run action.
//!
//! All report data, Markdown and CSV come from the SCAS internal API over the
//! configured `[hub.peers] scas` Unix socket. The Hub never reads SCAS files
//! directly. Markdown is rendered with pulldown-cmark (tables + fenced code),
//! a leading H1 is stripped, deterministic heading ids and a level<=3 table of
//! contents are produced, and chapter-2 SCAS compare links are inserted when
//! `[hub] scas_public_url` is configured.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use askama::Template;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use glue_core::task::SubmitOutcome;
use pulldown_cmark::{html, Event, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth;
use crate::internal_http::{self, DEFAULT_INTERNAL_TIMEOUT, MAX_INTERNAL_RESPONSE_BYTES};
use crate::state::AppState;
use crate::templates::{render_response, PageShell};

/// Hub operation kind recorded for an AIS report Run action.
pub const HUB_AIS_REPORT_KIND: &str = "scas.ais_report";
/// Hub operation resource serializing AIS report runs.
pub const HUB_AIS_REPORT_RESOURCE: &str = "ais_report";

const SCAS_LATEST_JSON_PATH: &str = "/internal/v1/scas/reports/latest.json";
const SCAS_LATEST_MD_PATH: &str = "/internal/v1/scas/reports/latest.md";
const SCAS_REFINEMENTS_CSV_PATH: &str = "/internal/v1/scas/reports/refinements.csv";
const SCAS_AIS_UPDATE_PATH: &str = "/internal/v1/scas/operations/ais-report-update";

const MARKDOWN_DOWNLOAD_FILENAME: &str = "ais-n2-report.md";
const CSV_DOWNLOAD_FILENAME: &str = "ais-n2-refinements.csv";

const SORT_KEYS: [&str; 6] = [
    "refinement_id",
    "doc_number",
    "test_name",
    "valid_as_of",
    "baseline_changed",
    "verdict",
];

// ---------------------------------------------------------------------------
// Markdown rendering
// ---------------------------------------------------------------------------

/// One table-of-contents entry extracted from rendered report Markdown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AisTocEntry {
    pub id: String,
    pub name: String,
    pub level: usize,
}

fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

fn transliterate_char(character: char) -> Option<&'static str> {
    // Common Latin accents from NFKD decomposition (ASCII base letters).
    Some(match character {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => "A",
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => "C",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'Ð' | 'Ď' | 'Đ' => "D",
        'ð' | 'ď' | 'đ' => "d",
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => "E",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => "G",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'Ĥ' | 'Ħ' => "H",
        'ĥ' | 'ħ' => "h",
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => "I",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'Ĵ' => "J",
        'ĵ' => "j",
        'Ķ' => "K",
        'ķ' => "k",
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => "L",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'Ñ' | 'Ń' | 'Ņ' | 'Ň' => "N",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => "O",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'Ŕ' | 'Ŗ' | 'Ř' => "R",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'Ś' | 'Ŝ' | 'Ş' | 'Š' => "S",
        'ś' | 'ŝ' | 'ş' | 'š' => "s",
        'Ţ' | 'Ť' | 'Ŧ' => "T",
        'ţ' | 'ť' | 'ŧ' => "t",
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => "U",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'Ŵ' => "W",
        'ŵ' => "w",
        'Ý' | 'Ŷ' | 'Ÿ' => "Y",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'Ź' | 'Ż' | 'Ž' => "Z",
        'ź' | 'ż' | 'ž' => "z",
        'ß' => "ss",
        _ => return None,
    })
}

/// Slugifies heading text like Python-Markdown's `toc` extension.
pub fn slugify_heading(text: &str) -> String {
    let mut ascii = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_ascii_alphanumeric()
            || character == '_'
            || character.is_ascii_whitespace()
            || character == '-'
        {
            ascii.push(character);
        } else if let Some(replacement) = transliterate_char(character) {
            ascii.push_str(replacement);
        }
    }
    let stripped = ascii.trim().to_lowercase();
    let mut out = String::with_capacity(stripped.len());
    let mut in_separator = false;
    for character in stripped.chars() {
        if character == '-' || character.is_whitespace() {
            if !in_separator {
                out.push('-');
                in_separator = true;
            }
        } else {
            out.push(character);
            in_separator = false;
        }
    }
    out
}

fn unique_heading_id(text: &str, used: &mut HashSet<String>) -> String {
    let mut id = slugify_heading(text);
    loop {
        if !id.is_empty() && !used.contains(&id) {
            used.insert(id.clone());
            return id;
        }
        let (base, next) = match id.rsplit_once('_') {
            Some((base, digits))
                if !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()) =>
            {
                let count = digits.parse::<u64>().unwrap_or(0).saturating_add(1);
                (base.to_owned(), count)
            }
            _ => (id.clone(), 1),
        };
        id = format!("{base}_{next}");
    }
}

/// Strips only a leading ATX `# ...` or setext `Title\n====` H1.
pub fn strip_leading_h1(text: &str) -> &str {
    let mut start = 0;
    for (index, character) in text.char_indices() {
        if character.is_whitespace() {
            start = index + character.len_utf8();
        } else {
            start = index;
            break;
        }
    }
    if start >= text.len() {
        return text;
    }
    let rest = &text[start..];
    if let Some(after_hash) = rest.strip_prefix('#') {
        if after_hash.starts_with(' ') || after_hash.starts_with('\t') {
            return match rest.find('\n') {
                Some(newline) => &text[start + newline + 1..],
                None => "",
            };
        }
    }
    if let Some(newline) = rest.find('\n') {
        let first_line = &rest[..newline];
        if !first_line.is_empty() {
            let after_newline = &rest[newline + 1..];
            let underline_end = after_newline.find('\n').unwrap_or(after_newline.len());
            let underline = after_newline[..underline_end].trim_end_matches([' ', '\t']);
            if !underline.is_empty() && underline.chars().all(|character| character == '=') {
                let consumed = if underline_end < after_newline.len() {
                    underline_end + 1
                } else {
                    underline_end
                };
                return &after_newline[consumed..];
            }
        }
    }
    text
}

fn plain_text_from_events(events: &[Event<'_>]) -> String {
    let mut out = String::new();
    for event in events {
        match event {
            Event::Text(text) | Event::Code(text) => out.push_str(text),
            Event::SoftBreak | Event::HardBreak => out.push(' '),
            _ => {}
        }
    }
    out
}

/// Renders report Markdown to HTML plus compact level<=3 TOC entries.
pub fn render_report_markdown_with_toc(text: &str) -> (String, Vec<AisTocEntry>) {
    let body = strip_leading_h1(text);
    let mut parser = Parser::new_ext(body, Options::ENABLE_TABLES);
    let mut out = String::new();
    let mut buffer: Vec<Event<'_>> = Vec::new();
    let mut toc = Vec::new();
    let mut used_ids = HashSet::new();
    while let Some(event) = parser.next() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if !buffer.is_empty() {
                    html::push_html(&mut out, buffer.drain(..));
                }
                let mut inner: Vec<Event<'_>> = Vec::new();
                for inner_event in parser.by_ref() {
                    if matches!(inner_event, Event::End(TagEnd::Heading(_))) {
                        break;
                    }
                    inner.push(inner_event);
                }
                let mut inner_html = String::new();
                html::push_html(&mut inner_html, inner.iter().cloned());
                let plain = plain_text_from_events(&inner);
                let id = unique_heading_id(&plain, &mut used_ids);
                let level_number = level as usize;
                out.push_str(&format!(
                    "<h{level_number} id=\"{}\">{}</h{level_number}>\n",
                    escape_html(&id),
                    inner_html
                ));
                if level_number <= 3 {
                    toc.push(AisTocEntry {
                        id,
                        name: plain,
                        level: level_number,
                    });
                }
            }
            other => buffer.push(other),
        }
    }
    if !buffer.is_empty() {
        html::push_html(&mut out, buffer.drain(..));
    }
    (out, toc)
}

/// Renders report Markdown to an HTML fragment (without TOC extraction).
pub fn render_report_markdown(text: &str) -> String {
    render_report_markdown_with_toc(text).0
}

fn spec_compare_links(data: &Value, base: Option<&str>) -> Vec<(String, String)> {
    let Some(base) = base else {
        return Vec::new();
    };
    let Some(specs) = data.get("specs").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut links = Vec::new();
    for spec in specs {
        let Some(spec) = spec.as_object() else {
            continue;
        };
        let key = spec.get("key").and_then(Value::as_str).unwrap_or("");
        let db_doc_number = spec
            .get("db_doc_number")
            .and_then(Value::as_str)
            .unwrap_or("");
        let old_doc = spec.get("old_doc").and_then(Value::as_str).unwrap_or("");
        let new_doc = spec.get("new_doc").and_then(Value::as_str).unwrap_or("");
        if !key.is_empty()
            && !db_doc_number.is_empty()
            && !old_doc.is_empty()
            && !new_doc.is_empty()
        {
            links.push((
                key.to_owned(),
                format!("{base}/{db_doc_number}/{old_doc}/{new_doc}"),
            ));
        }
    }
    links
}

fn find_unescaped_pipe(line: &str, from: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 2;
            continue;
        }
        if bytes[index] == b'|' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn is_section_nr(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_digit() {
        return false;
    }
    chars.all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
}

fn link_table_section(line: &str, url: &str) -> Option<String> {
    if !line.starts_with('|') {
        return None;
    }
    let second = find_unescaped_pipe(line, 1)?;
    let status = line[1..second].trim();
    if status.is_empty() {
        return None;
    }
    let third = find_unescaped_pipe(line, second + 1)?;
    let section_raw = &line[second + 1..third];
    let section = section_raw.trim();
    if !is_section_nr(section) {
        return None;
    }
    let leading_len = section_raw.len() - section_raw.trim_start().len();
    let trailing_len = section_raw.len() - section_raw.trim_end().len();
    let leading = &section_raw[..leading_len];
    let trailing = &section_raw[section_raw.len() - trailing_len..];
    let href = escape_html(&format!("{url}#{section}"));
    let anchor = format!(
        "<a href=\"{href}\" target=\"_blank\" rel=\"noreferrer\">{}</a>",
        escape_html(section)
    );
    let replacement = format!("{leading}{anchor}{trailing}");
    Some(format!(
        "{}{}{}",
        &line[..second + 1],
        replacement,
        &line[third..]
    ))
}

/// Adds SCAS compare links to chapter-2 headings and section table cells.
pub fn add_report_links(text: &str, data: Option<&Value>, base: Option<&str>) -> String {
    let Some(data) = data else {
        return text.to_owned();
    };
    let links = spec_compare_links(data, base);
    if links.is_empty() {
        return text.to_owned();
    }
    let mut lines = Vec::new();
    let mut in_chapter_2 = false;
    let mut current_url: Option<String> = None;
    for raw_line in text.lines() {
        let mut line = raw_line.to_owned();
        if line.starts_with("## ") {
            in_chapter_2 = line.starts_with("## 2.");
            current_url = None;
        }
        if in_chapter_2 {
            if line.starts_with("### ") {
                current_url = None;
                for (key, url) in &links {
                    if line.starts_with(&format!("### {key}:")) {
                        current_url = Some(url.clone());
                        line.push_str(&format!(
                            " · <a href=\"{}\" target=\"_blank\" rel=\"noreferrer\">Compare</a>",
                            escape_html(url)
                        ));
                        break;
                    }
                }
            } else if let Some(url) = &current_url {
                if let Some(rewritten) = link_table_section(&line, url) {
                    line = rewritten;
                }
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Report view model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AisReportMeta {
    pub generated_at: String,
    pub has_generated_at: bool,
    pub generated_at_display: String,
    pub ais_version: String,
    pub verz_display: String,
    pub warnings_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AisRefinementRow {
    pub refinement_id: String,
    pub doc_number: String,
    pub db_doc_number: String,
    pub section_nr: String,
    pub test_name: String,
    pub valid_as_of: String,
    pub old_ver_display: String,
    pub new_ver_display: String,
    pub old_doc: String,
    pub new_doc: String,
    pub old_doc_display: String,
    pub new_doc_display: String,
    pub has_doc_ids: bool,
    pub baseline_changed: bool,
    pub verdict: String,
    pub has_verdict: bool,
    pub verdict_label: String,
    pub verdict_class: String,
    pub truncated: bool,
    pub compare_url: String,
    pub has_compare_url: bool,
    pub test_url: String,
    pub has_test_url: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AisVerdictOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AisSortLinks {
    pub refinement_id: String,
    pub doc_number: String,
    pub test_name: String,
    pub valid_as_of: String,
    pub baseline_changed: String,
    pub verdict: String,
}

#[derive(Template)]
#[template(path = "ais_report.html")]
pub struct AisReportTemplate {
    pub shell: PageShell,
    pub available: bool,
    pub meta: AisReportMeta,
    pub warnings: Vec<String>,
    pub has_warnings: bool,
    pub refinements: Vec<AisRefinementRow>,
    pub has_refinements: bool,
    pub verdict_options: Vec<AisVerdictOption>,
    pub selected_verdict: String,
    pub sort_key: String,
    pub sort_dir: String,
    pub sort_links: AisSortLinks,
    pub has_active_filter: bool,
    pub report_html: String,
    pub has_report_html: bool,
    pub report_toc: Vec<AisTocEntry>,
    pub has_toc: bool,
    pub md_available: bool,
    pub has_markdown_notice: bool,
    pub run_login_href: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct AisReportQuery {
    pub verdict: Option<String>,
    pub sort: Option<String>,
    pub dir: Option<String>,
}

fn value_to_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

fn value_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn opt_field_string(item: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match item.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => Some(value_to_string(Some(value))),
    }
}

fn field_string(item: &serde_json::Map<String, Value>, key: &str) -> String {
    value_to_string(item.get(key))
}

fn format_timestamp_fallback(raw: &str) -> String {
    if raw.is_empty() {
        return "—".to_owned();
    }
    match DateTime::parse_from_rfc3339(raw) {
        Ok(timestamp) => timestamp
            .with_timezone(&Utc)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        Err(_) => raw.to_owned(),
    }
}

fn casefold(value: &str) -> String {
    value.to_lowercase()
}

fn truthy_display(value: Option<&Value>) -> String {
    if value_truthy(value) {
        value_to_string(value)
    } else {
        String::new()
    }
}

struct PreparedReport {
    meta: AisReportMeta,
    warnings: Vec<String>,
    refinements: Vec<AisRefinementRow>,
}

fn prepare_report(data: &Value, base: Option<&str>) -> PreparedReport {
    let inputs = data.get("inputs").and_then(Value::as_object);
    let verz_old = inputs
        .and_then(|inputs| inputs.get("verz_old"))
        .map(|value| truthy_display(Some(value)))
        .unwrap_or_default();
    let verz_display = if verz_old.is_empty() {
        "—".to_owned()
    } else {
        Path::new(&verz_old)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| verz_old.clone())
    };
    let generated_at_value = data.get("generated_at");
    let generated_at = if value_truthy(generated_at_value) {
        value_to_string(generated_at_value)
    } else {
        String::new()
    };
    let has_generated_at = !generated_at.is_empty();
    let generated_at_display = if has_generated_at {
        format_timestamp_fallback(&generated_at)
    } else {
        "—".to_owned()
    };
    let ais_version = inputs
        .and_then(|inputs| inputs.get("ais_version"))
        .map(|value| truthy_display(Some(value)))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "—".to_owned());
    let warnings = data
        .get("warnings")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| value_to_string(Some(item)))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let meta = AisReportMeta {
        generated_at,
        has_generated_at,
        generated_at_display,
        ais_version,
        verz_display,
        warnings_count: warnings.len(),
    };

    let mut refinements = Vec::new();
    if let Some(items) = data.get("refinements").and_then(Value::as_array) {
        for item in items {
            let Some(item) = item.as_object() else {
                continue;
            };
            let refinement_id = field_string(item, "refinement_id");
            let doc_number = field_string(item, "doc_number");
            let db_doc_number = field_string(item, "db_doc_number");
            let section_nr = field_string(item, "section_nr");
            let test_name = field_string(item, "test_name");
            let valid_as_of = field_string(item, "valid_as_of");
            let old_ver_display = match opt_field_string(item, "old_ver") {
                Some(value) => value,
                None => "—".to_owned(),
            };
            let new_ver_display = match opt_field_string(item, "new_ver") {
                Some(value) => value,
                None => "—".to_owned(),
            };
            let old_doc = field_string(item, "old_doc");
            let new_doc = field_string(item, "new_doc");
            let old_doc_display = if old_doc.is_empty() {
                "—".to_owned()
            } else {
                old_doc.clone()
            };
            let new_doc_display = if new_doc.is_empty() {
                "—".to_owned()
            } else {
                new_doc.clone()
            };
            let fragment = if section_nr.is_empty() {
                String::new()
            } else {
                format!("#{section_nr}")
            };
            let mut compare_url = String::new();
            let mut test_url = String::new();
            if let Some(base) = base {
                if !db_doc_number.is_empty() && !new_doc.is_empty() {
                    test_url = format!("{base}/{db_doc_number}/{new_doc}{fragment}");
                    if !old_doc.is_empty() {
                        compare_url =
                            format!("{base}/{db_doc_number}/{old_doc}/{new_doc}{fragment}");
                    }
                }
            }
            let verdict_value = item.get("verdict");
            let verdict = value_to_string(verdict_value);
            let has_verdict = value_truthy(verdict_value) && !verdict.is_empty();
            let verdict_lower = verdict.to_lowercase();
            let (verdict_label, verdict_class) = match verdict_lower.as_str() {
                "still_open" | "keep_as_is" => ("KEEP_AS_IS".to_owned(), "ok"),
                "covered_identical" | "covered_different" => (verdict.clone(), "warn"),
                _ => {
                    let label = match verdict_value {
                        None | Some(Value::Null) => String::new(),
                        Some(value) => value_to_string(Some(value)),
                    };
                    (label, "")
                }
            };
            refinements.push(AisRefinementRow {
                refinement_id,
                doc_number,
                db_doc_number,
                section_nr,
                test_name,
                valid_as_of,
                old_ver_display,
                new_ver_display,
                old_doc: old_doc.clone(),
                new_doc: new_doc.clone(),
                old_doc_display,
                new_doc_display,
                has_doc_ids: !old_doc.is_empty() || !new_doc.is_empty(),
                baseline_changed: value_truthy(item.get("baseline_changed")),
                verdict,
                has_verdict,
                verdict_label,
                verdict_class: verdict_class.to_owned(),
                truncated: value_truthy(item.get("truncated")),
                has_compare_url: !compare_url.is_empty(),
                compare_url,
                has_test_url: !test_url.is_empty(),
                test_url,
            });
        }
    }
    PreparedReport {
        meta,
        warnings,
        refinements,
    }
}

fn percent_encode_query(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn ais_report_url(verdict: &str, sort: &str, direction: &str) -> String {
    let mut query = Vec::new();
    if !verdict.is_empty() {
        query.push(format!("verdict={}", percent_encode_query(verdict)));
    }
    if !sort.is_empty() {
        query.push(format!("sort={}", percent_encode_query(sort)));
        query.push(format!(
            "dir={}",
            percent_encode_query(if direction == "desc" { "desc" } else { "asc" })
        ));
    }
    if query.is_empty() {
        "/ais-report".to_owned()
    } else {
        format!("/ais-report?{}", query.join("&"))
    }
}

fn build_sort_links(selected_verdict: &str, sort_key: &str, sort_dir: &str) -> AisSortLinks {
    let link = |key: &str| {
        let next_dir = if sort_key == key && sort_dir == "asc" {
            "desc"
        } else {
            "asc"
        };
        ais_report_url(selected_verdict, key, next_dir)
    };
    AisSortLinks {
        refinement_id: link("refinement_id"),
        doc_number: link("doc_number"),
        test_name: link("test_name"),
        valid_as_of: link("valid_as_of"),
        baseline_changed: link("baseline_changed"),
        verdict: link("verdict"),
    }
}

fn build_verdict_options(
    refinements: &[AisRefinementRow],
    selected_verdict: &str,
) -> Vec<AisVerdictOption> {
    let mut seen = HashSet::new();
    let mut values = Vec::new();
    for refinement in refinements {
        if !refinement.has_verdict {
            continue;
        }
        let value = if !refinement.verdict_label.is_empty() {
            refinement.verdict_label.clone()
        } else {
            refinement.verdict.clone()
        };
        if !value.is_empty() && seen.insert(value.clone()) {
            values.push(value);
        }
    }
    values.sort_by_key(|value| casefold(value));
    let wanted = casefold(selected_verdict);
    values
        .into_iter()
        .map(|value| AisVerdictOption {
            selected: !selected_verdict.is_empty() && casefold(&value) == wanted,
            label: value.clone(),
            value,
        })
        .collect()
}

fn compare_refinement(
    left: &AisRefinementRow,
    right: &AisRefinementRow,
    sort_key: &str,
) -> std::cmp::Ordering {
    match sort_key {
        "refinement_id" => casefold(&left.refinement_id).cmp(&casefold(&right.refinement_id)),
        "doc_number" => casefold(&left.doc_number).cmp(&casefold(&right.doc_number)),
        "test_name" => casefold(&left.test_name).cmp(&casefold(&right.test_name)),
        "valid_as_of" => casefold(&left.valid_as_of).cmp(&casefold(&right.valid_as_of)),
        "baseline_changed" => left.baseline_changed.cmp(&right.baseline_changed),
        "verdict" => casefold(&left.verdict).cmp(&casefold(&right.verdict)),
        _ => std::cmp::Ordering::Equal,
    }
}

fn filter_and_sort(
    refinements: Vec<AisRefinementRow>,
    selected_verdict: &str,
    sort_key: &str,
    sort_dir: &str,
) -> Vec<AisRefinementRow> {
    let wanted = casefold(selected_verdict);
    let mut filtered: Vec<AisRefinementRow> = if selected_verdict.is_empty() {
        refinements
    } else {
        refinements
            .into_iter()
            .filter(|item| {
                casefold(&item.verdict) == wanted || casefold(&item.verdict_label) == wanted
            })
            .collect()
    };
    if SORT_KEYS.contains(&sort_key) {
        let descending = sort_dir == "desc";
        filtered.sort_by(|left, right| {
            let ordering = compare_refinement(left, right, sort_key);
            if descending {
                ordering.reverse()
            } else {
                ordering
            }
        });
    }
    filtered
}

// ---------------------------------------------------------------------------
// Hub -> SCAS internal API
// ---------------------------------------------------------------------------

struct LoadedReport {
    data: Value,
    markdown: Option<String>,
}

fn internal_get(socket: &Path, path: &str) -> Result<internal_http::InternalHttpResponse, String> {
    internal_http::request_unix(
        socket,
        "GET",
        path,
        None,
        None,
        DEFAULT_INTERNAL_TIMEOUT,
        MAX_INTERNAL_RESPONSE_BYTES,
    )
}

fn load_report_via_scas(socket: &Path) -> Option<LoadedReport> {
    let response = internal_get(socket, SCAS_LATEST_JSON_PATH).ok()?;
    if response.status != 200 {
        return None;
    }
    let text = response.body_text().ok()?;
    let data: Value = serde_json::from_str(text).ok()?;
    if !data.is_object() {
        return None;
    }
    let markdown = internal_get(socket, SCAS_LATEST_MD_PATH)
        .ok()
        .and_then(|response| {
            if response.status == 200 {
                response.body_text().ok().map(str::to_owned)
            } else {
                None
            }
        });
    Some(LoadedReport { data, markdown })
}

fn scas_peer_socket(state: &AppState) -> Option<PathBuf> {
    state
        .hub()
        .and_then(|runtime| runtime.peers().get("scas").cloned())
}

fn scas_public_base(state: &AppState) -> Option<String> {
    state
        .config()
        .hub
        .as_ref()
        .and_then(|hub| hub.scas_public_url.as_deref())
        .map(|url| url.trim().trim_end_matches('/').to_owned())
}

async fn fetch_loaded_report(socket: PathBuf) -> Option<LoadedReport> {
    tokio::task::spawn_blocking(move || load_report_via_scas(&socket))
        .await
        .ok()
        .flatten()
}

fn unavailable_template(shell: PageShell) -> AisReportTemplate {
    AisReportTemplate {
        shell,
        available: false,
        meta: AisReportMeta {
            generated_at_display: "—".to_owned(),
            ais_version: "—".to_owned(),
            verz_display: "—".to_owned(),
            ..AisReportMeta::default()
        },
        warnings: Vec::new(),
        has_warnings: false,
        refinements: Vec::new(),
        has_refinements: false,
        verdict_options: Vec::new(),
        selected_verdict: String::new(),
        sort_key: String::new(),
        sort_dir: "asc".to_owned(),
        sort_links: AisSortLinks::default(),
        has_active_filter: false,
        report_html: String::new(),
        has_report_html: false,
        report_toc: Vec::new(),
        has_toc: false,
        md_available: false,
        has_markdown_notice: false,
        run_login_href: "/login?next=/ais-report".to_owned(),
    }
}

/// `GET /ais-report` on the Hub public router.
pub(crate) async fn ais_report_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AisReportQuery>,
) -> Response {
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "ais_report", "/ais-report");
    let loaded = match scas_peer_socket(&state) {
        Some(socket) => fetch_loaded_report(socket).await,
        None => None,
    };
    let Some(loaded) = loaded else {
        return render_response(&unavailable_template(shell), StatusCode::OK);
    };
    let base = scas_public_base(&state);
    let prepared = prepare_report(&loaded.data, base.as_deref());
    let selected_verdict = query.verdict.unwrap_or_default().trim().to_owned();
    let sort_key_raw = query.sort.unwrap_or_default().trim().to_owned();
    let sort_key = if SORT_KEYS.contains(&sort_key_raw.as_str()) {
        sort_key_raw
    } else {
        String::new()
    };
    let sort_dir = if query.dir.as_deref() == Some("desc") {
        "desc".to_owned()
    } else {
        "asc".to_owned()
    };
    let verdict_options = build_verdict_options(&prepared.refinements, &selected_verdict);
    let refinements = filter_and_sort(
        prepared.refinements,
        &selected_verdict,
        &sort_key,
        &sort_dir,
    );
    let has_refinements = !refinements.is_empty();
    let sort_links = build_sort_links(&selected_verdict, &sort_key, &sort_dir);
    let has_active_filter = !selected_verdict.is_empty() || !sort_key.is_empty();
    let has_warnings = !prepared.warnings.is_empty();
    let (report_html, report_toc, md_available) = match loaded.markdown.as_deref() {
        Some(markdown) => {
            let with_links = add_report_links(markdown, Some(&loaded.data), base.as_deref());
            let (html, toc) = render_report_markdown_with_toc(&with_links);
            (html, toc, true)
        }
        None => (String::new(), Vec::new(), false),
    };
    let has_toc = !report_toc.is_empty();
    let has_report_html = md_available;
    let has_markdown_notice = !md_available;
    let template = AisReportTemplate {
        shell,
        available: true,
        meta: prepared.meta,
        warnings: prepared.warnings,
        has_warnings,
        refinements,
        has_refinements,
        verdict_options,
        selected_verdict,
        sort_key,
        sort_dir,
        sort_links,
        has_active_filter,
        report_html,
        has_report_html,
        report_toc,
        has_toc,
        md_available,
        has_markdown_notice,
        run_login_href: "/login?next=/ais-report".to_owned(),
    };
    render_response(&template, StatusCode::OK)
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

fn attachment_response(body: Vec<u8>, content_type: &'static str, filename: &str) -> Response {
    let disposition = format!("attachment; filename=\"{filename}\"");
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// `GET /ais-report/report.md`: proxies SCAS `latest.md` as an attachment.
pub(crate) async fn ais_report_markdown(State(state): State<AppState>) -> Response {
    let Some(socket) = scas_peer_socket(&state) else {
        return not_found();
    };
    let fetched = tokio::task::spawn_blocking(move || {
        let response = internal_get(&socket, SCAS_LATEST_MD_PATH)?;
        if response.status != 200 {
            return Ok::<Option<Vec<u8>>, String>(None);
        }
        if std::str::from_utf8(&response.body).is_err() {
            return Ok(None);
        }
        Ok(Some(response.body))
    })
    .await;
    match fetched {
        Ok(Ok(Some(body))) => attachment_response(
            body,
            "text/markdown; charset=utf-8",
            MARKDOWN_DOWNLOAD_FILENAME,
        ),
        _ => not_found(),
    }
}

/// `GET /ais-report/refinements.csv`: proxies the SCAS internal CSV export.
pub(crate) async fn ais_report_csv(State(state): State<AppState>) -> Response {
    let Some(socket) = scas_peer_socket(&state) else {
        return not_found();
    };
    let fetched = tokio::task::spawn_blocking(move || {
        let response = internal_get(&socket, SCAS_REFINEMENTS_CSV_PATH)?;
        if response.status != 200 {
            return Ok::<Option<Vec<u8>>, String>(None);
        }
        Ok(Some(response.body))
    })
    .await;
    match fetched {
        Ok(Ok(Some(body))) => {
            attachment_response(body, "text/csv; charset=utf-8", CSV_DOWNLOAD_FILENAME)
        }
        _ => not_found(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct AisRunForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    next: Option<String>,
}

fn safe_run_next(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return "/ais-report".to_owned();
    };
    let safe = auth::safe_next_path(raw);
    if safe == "/ais-report" {
        safe
    } else {
        "/ais-report".to_owned()
    }
}

fn redirect_303(location: &str) -> Response {
    let value = HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/"));
    (StatusCode::SEE_OTHER, [(header::LOCATION, value)]).into_response()
}

fn run_scas_ais_report_update(socket: &Path) -> Result<Option<String>, String> {
    let response = internal_http::request_unix(
        socket,
        "POST",
        SCAS_AIS_UPDATE_PATH,
        Some(b"{}"),
        Some("application/json"),
        DEFAULT_INTERNAL_TIMEOUT,
        MAX_INTERNAL_RESPONSE_BYTES,
    )?;
    if response.status == 202 || response.status == 409 {
        let text = String::from_utf8(response.body)
            .map_err(|_| "SCAS operation response was not valid UTF-8".to_owned())?;
        return Ok(Some(text));
    }
    let body = String::from_utf8_lossy(&response.body);
    let preview: String = body.trim().chars().take(300).collect();
    Err(format!(
        "SCAS internal API returned HTTP {}: {preview}",
        response.status
    ))
}

/// `POST /ais-report/run`: queues a Hub operation that calls the SCAS internal
/// AIS report update endpoint.
pub(crate) async fn ais_report_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let form = if body.is_empty() {
        AisRunForm::default()
    } else {
        match serde_urlencoded::from_bytes::<AisRunForm>(&body) {
            Ok(form) => form,
            Err(_) => {
                return (StatusCode::BAD_REQUEST, "invalid AIS report run form").into_response()
            }
        }
    };
    if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let next = safe_run_next(form.next.as_deref());
    let Some(runtime) = state.hub().cloned() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Hub runtime is not available; cannot run AIS report",
        )
            .into_response();
    };
    let Some(socket) = runtime.peers().get("scas").cloned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "SCAS peer is not configured; cannot run AIS report",
        )
            .into_response();
    };
    if !socket.exists() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "SCAS peer is unavailable; cannot run AIS report",
        )
            .into_response();
    }
    if let Err(error) = std::os::unix::net::UnixStream::connect(&socket) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("SCAS peer is unavailable; cannot run AIS report: {error}"),
        )
            .into_response();
    }
    let params = json!({
        "action": "ais_report",
        "scas_endpoint": SCAS_AIS_UPDATE_PATH,
    })
    .to_string();
    let socket_for_task = socket.clone();
    let outcome = runtime.runner().submit(
        HUB_AIS_REPORT_KIND,
        Some(HUB_AIS_REPORT_RESOURCE),
        Some(&params),
        Some("operator"),
        move || run_scas_ais_report_update(&socket_for_task),
    );
    match outcome {
        Ok(SubmitOutcome::Accepted(_)) | Ok(SubmitOutcome::Busy { .. }) => redirect_303(&next),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not submit AIS report operation: {error}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_matches_python_markdown_toc_behavior() {
        assert_eq!(slugify_heading("Specs"), "specs");
        assert_eq!(
            slugify_heading("TS 33.117: 17.0.0 → 17.1.0"),
            "ts-33117-1700-1710"
        );
        assert_eq!(slugify_heading("A  B--C"), "a-b-c");
        assert_eq!(slugify_heading("žlutý kůň"), "zluty-kun");
        let mut used = HashSet::new();
        assert_eq!(unique_heading_id("Specs", &mut used), "specs");
        assert_eq!(unique_heading_id("Specs", &mut used), "specs_1");
        assert_eq!(unique_heading_id("Specs", &mut used), "specs_2");
    }

    #[test]
    fn strip_leading_h1_handles_atx_and_setext_only() {
        assert_eq!(strip_leading_h1("# Title\n\nbody\n"), "\nbody\n");
        assert_eq!(
            strip_leading_h1("Title\n=====\n\n# Later\n\nbody\n"),
            "\n# Later\n\nbody\n"
        );
        assert_eq!(strip_leading_h1("no heading\n"), "no heading\n");
        assert_eq!(strip_leading_h1("## Keep\n"), "## Keep\n");
        assert_eq!(strip_leading_h1("#NoSpace\n"), "#NoSpace\n");
    }

    #[test]
    fn markdown_renders_tables_toc_and_raw_html() {
        let markdown = "# Title\n\n## Specs\n\n| Spec | Old |\n|---|---|\n| 33.117 | 17.0.0 |\n\n- one\n- two\n\n<div class=\"raw\">raw</div>\n";
        let (html, toc) = render_report_markdown_with_toc(markdown);
        assert!(!html.contains("Title"));
        assert!(html.contains("<h2 id=\"specs\">Specs</h2>"));
        assert!(html.contains("<table>"));
        assert!(html.contains("<td>33.117</td>"));
        assert!(html.contains("<li>one</li>"));
        assert!(html.contains("<div class=\"raw\">raw</div>"));
        assert_eq!(
            toc,
            vec![AisTocEntry {
                id: "specs".to_owned(),
                name: "Specs".to_owned(),
                level: 2,
            }]
        );
    }

    #[test]
    fn add_report_links_rewrites_chapter_2_only() {
        let data = json!({
            "specs": [{
                "key": "TS 33.117",
                "db_doc_number": "33117",
                "old_doc": "33117-k10",
                "new_doc": "33117-k20"
            }]
        });
        let markdown = "# Title\n\n## 2. Changes\n\n### TS 33.117: 1 → 2\n\n| Status | Section | Test |\n|---|---|---|\n| changed | 4.2.3 | TC |\n\n## 3. Other\n\n| changed | 9.9 | TC |\n";
        let linked = add_report_links(markdown, Some(&data), Some("https://scas.example"));
        assert!(linked.contains(
            "### TS 33.117: 1 → 2 · <a href=\"https://scas.example/33117/33117-k10/33117-k20\" target=\"_blank\" rel=\"noreferrer\">Compare</a>"
        ));
        assert!(linked.contains(
            "| changed | <a href=\"https://scas.example/33117/33117-k10/33117-k20#4.2.3\" target=\"_blank\" rel=\"noreferrer\">4.2.3</a> | TC |"
        ));
        assert!(!linked.contains("9.9</a>"));
    }

    #[test]
    fn report_csv_matches_legacy_columns_and_escaping() {
        let data = json!({
            "refinements": [{
                "refinement_id": "AIS-1",
                "test_name": "TC, \"quoted\"\nline",
                "baseline_changed": true,
                "verdict": "still_open",
                "truncated": false,
                "new_doc": null
            }]
        });
        let csv = crate::scas_api::refinements_csv(&data);
        let lines: Vec<&str> = csv.split("\r\n").collect();
        assert_eq!(
            lines[0],
            "refinement_id,doc_number,db_doc_number,section_nr,test_name,valid_as_of,old_ver,new_ver,old_doc,new_doc,baseline_changed,verdict,verdict_label,truncated"
        );
        assert!(lines[1].contains("\"TC, \"\"quoted\"\"\nline\""));
        assert!(lines[1].contains(",true,still_open,KEEP_AS_IS,false"));
    }

    #[test]
    fn safe_run_next_only_accepts_ais_report() {
        assert_eq!(safe_run_next(Some("/ais-report")), "/ais-report");
        assert_eq!(safe_run_next(None), "/ais-report");
        assert_eq!(safe_run_next(Some("https://evil.example/")), "/ais-report");
        assert_eq!(safe_run_next(Some("/activity")), "/ais-report");
        assert_eq!(safe_run_next(Some("//evil.example")), "/ais-report");
    }
}
