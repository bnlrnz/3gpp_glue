//! Markdown rendering, Specs reference links and field metadata.
//!
//! The legacy browser stored SCAS field text as trusted Markdown/HTML and
//! rendered it with Python-Markdown (default extensions) followed by
//! [`text_to_doc_link`]:
//!
//! ```python
//! value = (value or "").replace("<!-- --", "")
//! html = markdown.markdown(value)
//! return text_to_doc_link(html)
//! ```
//!
//! This module preserves the observable legacy contract:
//!
//! - Literal `<!-- --` markers are removed before Markdown conversion.
//! - Raw HTML from the database is passed through unchanged (trusted content;
//!   no sanitisation is added here, matching the legacy viewer).
//! - Spec references (`NN.NNN`, for example `33.116`) are linked to Specs in
//!   text nodes only, using the legacy single-quoted anchor and
//!   `?search_input=NNNNNN` query format.
//! - Markdown is parsed by `pulldown-cmark` with CommonMark defaults and no
//!   optional extensions. Output is deterministic and does not fetch network
//!   resources or execute scripts.
//!
//! Known Python-Markdown default-output differences (documented parity
//! assumptions):
//!
//! - Python-Markdown's stock parser treats triple-backtick fences as paragraph
//!   text/inline code because `fenced_code` is not enabled; CommonMark (and
//!   therefore `pulldown-cmark`) renders them as `<pre><code>` blocks.
//! - Some whitespace/escaping details (for example entity escaping and raw
//!   HTML block boundaries) follow CommonMark rather than Python-Markdown's
//!   block processor. Output has no trailing whitespace, like Python-Markdown's
//!   final `.strip()`.
//!
//! Naming note: the `test` table and raw [`crate::model::ScasTest`] use
//! `evidence_form`; rendered/compare views use the legacy browser name
//! `evidence_for`. [`MARKDOWN_FIELDS`], [`DIFF_FIELDS`] and [`FIELD_LABELS`]
//! follow the browser/compare naming.

use std::sync::LazyLock;

use pulldown_cmark::{html, Options, Parser};
use regex::Regex;

/// Legacy browser list of fields rendered through Markdown.
///
/// The database/model name for `evidence_for` is `evidence_form`.
pub const MARKDOWN_FIELDS: [&str; 9] = [
    "threat_refs",
    "req_name",
    "req_ref",
    "req_desc",
    "purpose",
    "pre_conditions",
    "exec_steps",
    "exp_results",
    "evidence_for",
];

/// Legacy browser compare/diff field order.
pub const DIFF_FIELDS: [&str; 12] = [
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
    "evidence_for",
];

/// Human labels used by compare views and change anchors.
pub const FIELD_LABELS: [(&str, &str); 12] = [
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
    ("evidence_for", "Evidence format"),
];

/// Default Specs base URL used by [`render_markdown`].
///
/// Legacy `_render_markdown` used the configured `Spec_Butler_Path` (its
/// shipped ini default was an absolute host). As a standalone library the
/// same-host Specs root `/` is the deterministic default; serving code should
/// pass the configured Specs URL through [`render_markdown_with_base`] or the
/// `*_with_specs_base` edition loaders. Use an empty base to disable automatic
/// document-reference links.
pub const DEFAULT_SPECS_BASE_URL: &str = "/";

/// Look up the legacy human label for a compare/diff field name.
pub fn field_label(field: &str) -> Option<&'static str> {
    FIELD_LABELS
        .iter()
        .find_map(|(name, label)| (*name == field).then_some(*label))
}

/// Build the legacy template "PDFs" link URL for a document family.
///
/// The legacy template concatenated `spec_butler` and
/// `?search_input=<doc_number>` directly (no URL encoding or slash trimming)
/// and omitted the button when no base was configured. `None` mirrors that
/// conditional rendering; an empty `base` disables the link.
pub fn specs_search_link(base: &str, doc_number: &str) -> Option<String> {
    if base.is_empty() {
        None
    } else {
        Some(format!("{base}?search_input={doc_number}"))
    }
}

/// Build the query suffix used by the Specs PDFs link.
pub fn specs_search_query(doc_number: &str) -> String {
    format!("search_input={doc_number}")
}

/// Render trusted SCAS Markdown/HTML to HTML using the default Specs base URL.
///
/// See [`render_markdown_with_base`] for the configurable-base variant.
pub fn render_markdown(source: &str) -> String {
    render_markdown_with_base(source, DEFAULT_SPECS_BASE_URL)
}

/// Render trusted SCAS Markdown/HTML to HTML and link spec references.
///
/// Mirrors legacy `_render_markdown`: strip literal `<!-- --` markers, convert
/// Markdown to HTML, strip surrounding whitespace (Python-Markdown's final
/// `.strip()`), then run [`text_to_doc_link`] with `specs_base`.
pub fn render_markdown_with_base(source: &str, specs_base: &str) -> String {
    let cleaned = source.replace("<!-- --", "");
    let parser = Parser::new_ext(&cleaned, Options::empty());
    let mut rendered = String::new();
    html::push_html(&mut rendered, parser);
    let trimmed = rendered.trim();
    text_to_doc_link(trimmed, specs_base)
}

static HTML_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]+>").expect("valid HTML tag regex"));
static ANCHOR_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^<a\b").expect("valid anchor open regex"));
static ANCHOR_CLOSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^</a\s*>").expect("valid anchor close regex"));
static SCAS_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d{2})\.(\d{3})").expect("valid SCAS reference regex"));
static DECIMAL_DIGIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\p{Nd}$").expect("valid decimal digit regex"));

/// Link document references such as `33.116` to Specs.
///
/// Exact port of legacy `text_to_doc_link(text, base_url)`:
///
/// - Only text nodes outside `<a>...</a>` elements are processed.
/// - Tags are found with `<[^>]+>`; tag contents (attributes) are untouched.
/// - Reference regex is `(?<!\d)(\d{2})\.(\d{3})(?!\d)`.
/// - With an empty `base`, the input is returned unchanged (legacy disables
///   linking when `Spec_Butler_Path` is unset).
/// - Each replacement is
///   `<a target='_blank' rel='noopener noreferrer' href='{base}?search_input={major}{minor}'>{major}.{minor}</a>`.
///
/// `base` is concatenated verbatim, including any trailing slash.
pub fn text_to_doc_link(text: &str, base: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    if base.is_empty() {
        return text.to_owned();
    }

    let mut output = String::with_capacity(text.len());
    let mut in_anchor = false;
    let mut last = 0;

    let handle_piece = |piece: &str, in_anchor: &mut bool, output: &mut String| {
        if piece.starts_with('<') {
            if ANCHOR_OPEN_RE.is_match(piece) {
                *in_anchor = true;
            } else if ANCHOR_CLOSE_RE.is_match(piece) {
                *in_anchor = false;
            }
            output.push_str(piece);
        } else if *in_anchor {
            output.push_str(piece);
        } else {
            output.push_str(&link_references(piece, base));
        }
    };

    for tag in HTML_TAG_RE.find_iter(text) {
        let piece = &text[last..tag.start()];
        handle_piece(piece, &mut in_anchor, &mut output);
        handle_piece(tag.as_str(), &mut in_anchor, &mut output);
        last = tag.end();
    }
    let tail = &text[last..];
    handle_piece(tail, &mut in_anchor, &mut output);

    output
}

fn is_decimal_digit(character: char) -> bool {
    if character.is_ascii_digit() {
        return true;
    }
    let mut buffer = [0_u8; 4];
    DECIMAL_DIGIT_RE.is_match(character.encode_utf8(&mut buffer))
}

fn link_references(text: &str, base: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut last = 0;

    for captures in SCAS_REF_RE.captures_iter(text) {
        let whole = match captures.get(0) {
            Some(whole) => whole,
            None => continue,
        };
        let preceded_by_digit = text[..whole.start()]
            .chars()
            .next_back()
            .is_some_and(is_decimal_digit);
        let followed_by_digit = text[whole.end()..]
            .chars()
            .next()
            .is_some_and(is_decimal_digit);
        if preceded_by_digit || followed_by_digit {
            continue;
        }

        let major = captures.get(1).map(|m| m.as_str()).unwrap_or_default();
        let minor = captures.get(2).map(|m| m.as_str()).unwrap_or_default();

        output.push_str(&text[last..whole.start()]);
        output.push_str("<a target='_blank' rel='noopener noreferrer' href='");
        output.push_str(base);
        output.push_str("?search_input=");
        output.push_str(major);
        output.push_str(minor);
        output.push_str("'>");
        output.push_str(major);
        output.push('.');
        output.push_str(minor);
        output.push_str("</a>");
        last = whole.end();
    }

    output.push_str(&text[last..]);
    output
}
