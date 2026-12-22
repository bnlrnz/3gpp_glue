//! SCAS AIS refinement query/detail/span/attachment model (implemented by S2-08).
//!
//! Legacy semantics ported from `scas_browser.py`:
//!
//! - AIS rows are filtered to the latest ingested AIS version (and its
//!   `sha256` when present), falling back gracefully when AIS tables/columns
//!   are absent.
//! - Refinement fields use the legacy display order ([`AIS_FIELD_ORDER`]) and
//!   labels ([`AIS_FIELD_LABELS`]); unknown fields are appended in deterministic
//!   sorted order.
//! - Field HTML marks token subsequences from spans: `strike` renders as
//!   `<del class="ais-del">` and every other kind renders as
//!   `<ins class="ais-ins">`, matching legacy `_ais_field_html`.
//! - Tests attach refinements by normalized `test_name` first; only when no
//!   candidate matches by name does section/occurrence matching apply.
//! - Missing AIS tables or partial schemas (no `ingested_at`, `token_start`,
//!   `field_ratios`, `sha256`) yield empty results rather than errors.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::db::{ScasDb, ScasError};
use crate::edition::EditionDetail;
use crate::helpers::{doc_number_key, normalize_match, section_matches};
pub use crate::model::AisSpan;
use crate::model::{AisField, AisRefinement, ScasTest};

/// Canonical AIS refinement field display order (legacy `AIS_FIELD_ORDER`).
pub const AIS_FIELD_ORDER: [&str; 12] = [
    "test_name",
    "threat_refs",
    "req_name",
    "req_ref",
    "req_desc",
    "purpose",
    "pre_conditions",
    "exec_steps",
    "exp_results",
    "evidence_form",
    "evidence_for",
    "preamble",
];

/// Canonical AIS refinement field labels (legacy `AIS_FIELD_LABELS`).
///
/// Both `evidence_form` (database column name) and `evidence_for` (browser
/// model name) are labelled `Evidence format`.
pub const AIS_FIELD_LABELS: &[(&str, &str)] = &[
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
    ("evidence_for", "Evidence format"),
    ("preamble", "Preamble"),
];

/// Look up a known AIS field label, falling back to the raw field name.
pub fn ais_field_label(field: &str) -> &str {
    match field {
        "test_name" => "Test name",
        "threat_refs" => "Threat reference",
        "req_name" => "Requirement name",
        "req_ref" => "Requirement reference",
        "req_desc" => "Requirement description",
        "purpose" => "Test purpose",
        "pre_conditions" => "Pre-conditions",
        "exec_steps" => "Execution steps",
        "exp_results" => "Expected results",
        "evidence_form" | "evidence_for" => "Evidence format",
        "preamble" => "Preamble",
        other => other,
    }
}

/// Legacy label map (`AIS_FIELD_LABELS`) as an owned map.
pub fn ais_field_labels() -> BTreeMap<&'static str, &'static str> {
    AIS_FIELD_LABELS.iter().copied().collect()
}

/// Span kind mapping used for token segments.
///
/// Rendering only distinguishes `Strike` (`<del class="ais-del">`) from every
/// other kind (`<ins class="ais-ins">`), matching legacy `_ais_field_html`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpanKind {
    Strike,
    Underline,
    Other,
}

impl SpanKind {
    /// Map a raw database `kind` value to a [`SpanKind`].
    ///
    /// `"strike"` is the only value rendered as a deletion; `"underline"` maps
    /// to [`SpanKind::Underline`] and everything else (including missing or
    /// unknown values) maps to [`SpanKind::Other`]. Both non-strike kinds render
    /// as `<ins class="ais-ins">`.
    pub fn from_db_kind(kind: Option<&str>) -> Self {
        match kind {
            Some("strike") => Self::Strike,
            Some("underline") => Self::Underline,
            _ => Self::Other,
        }
    }

    /// True when tokens of this kind render as `<del class="ais-del">`.
    pub fn is_strike(self) -> bool {
        matches!(self, Self::Strike)
    }
}

/// One contiguous run of marked or unmarked tokens in an AIS field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSegment {
    pub text: String,
    pub kind: Option<SpanKind>,
}

/// One rendered AIS refinement field.
///
/// `spans` keeps the raw span rows in database order (`seq_no`, `token_start`).
/// `tokens` is the structured token stream (contiguous runs with the same
/// span kind) and `html` is the legacy escaped HTML rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisDetailField {
    pub field: String,
    pub label: String,
    pub baseline_text: String,
    pub refined_text: String,
    pub plain_text: String,
    pub spans: Vec<AisSpan>,
    pub tokens: Vec<TokenSegment>,
    pub html: String,
}

impl AisDetailField {
    /// Alias for [`AisDetailField::tokens`] for template/consumer clarity.
    pub fn segments(&self) -> &[TokenSegment] {
        &self.tokens
    }
}

/// One AIS refinement with its full field/spans detail and linked edition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisRefinementDetail {
    pub refinement_id: String,
    pub doc_number: String,
    pub section_nr: String,
    pub occurrence: Option<i64>,
    pub section_title: String,
    pub valid_as_of: String,
    pub test_name: String,
    pub link_doc_id: Option<String>,
    pub fields: Vec<AisDetailField>,
}

/// Refinement attached to a test, matching the legacy test-page AIS box model.
pub type AttachedAisRefinement = AisRefinementDetail;

/// AIS summary for a document (doc-page refinement table plus latest version).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisDocSummary {
    pub ais_version: Option<String>,
    pub sha256: Option<String>,
    pub refinements: Vec<AisRefinementDetail>,
}

impl AisDocSummary {
    /// True when this document has no refinements in the latest AIS version.
    pub fn is_empty(&self) -> bool {
        self.refinements.is_empty()
    }

    /// Refinement ids in display order.
    pub fn refinement_ids(&self) -> Vec<&str> {
        self.refinements
            .iter()
            .map(|refinement| refinement.refinement_id.as_str())
            .collect()
    }
}

/// An edition with AIS refinements attached by `test_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditionWithAis {
    pub edition: EditionDetail,
    pub refinements_by_test_id: BTreeMap<String, Vec<AttachedAisRefinement>>,
}

impl EditionWithAis {
    /// Attached refinements for one test id (empty when none).
    pub fn refinements_for_test(&self, test_id: &str) -> &[AttachedAisRefinement] {
        self.refinements_by_test_id
            .get(test_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// True when any test in the edition has at least one refinement.
    pub fn has_ais(&self) -> bool {
        self.refinements_by_test_id
            .values()
            .any(|refinements| has_ais(refinements))
    }
}

/// Mark tokens of `plain_text` with span kinds, returning `(tokens, kinds)`.
///
/// Mirrors legacy `_ais_field_html` marking:
/// - `plain_text` is split on whitespace.
/// - Spans are processed in the supplied order (database order `seq_no`,
///   `token_start`).
/// - For each span, the first matching token subsequence is used, trying
///   `token_start` first when it is in range and then scanning from zero.
/// - Only currently unmarked tokens may be assigned; overlapping spans are
///   skipped (first span wins).
fn mark_ais_tokens<'a>(
    plain_text: &'a str,
    spans: &[AisSpan],
) -> (Vec<&'a str>, Vec<Option<SpanKind>>) {
    let tokens: Vec<&str> = plain_text.split_whitespace().collect();
    if tokens.is_empty() {
        return (tokens, Vec::new());
    }
    let mut kinds: Vec<Option<SpanKind>> = vec![None; tokens.len()];

    for span in spans {
        let needle: Vec<&str> = span
            .text
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .collect();
        if needle.is_empty() || needle.len() > tokens.len() {
            continue;
        }

        let max_start = tokens.len() - needle.len();
        let mut candidates: Vec<usize> = Vec::with_capacity(max_start + 2);
        if let Some(token_start) = span.token_start {
            if let Ok(start) = usize::try_from(token_start) {
                if start <= max_start {
                    candidates.push(start);
                }
            }
        }
        candidates.extend(0..=max_start);

        let kind = SpanKind::from_db_kind(span.kind.as_deref());
        for start in candidates {
            let end = start + needle.len();
            if tokens[start..end]
                .iter()
                .copied()
                .eq(needle.iter().copied())
                && kinds[start..end].iter().all(Option::is_none)
            {
                for slot in &mut kinds[start..end] {
                    *slot = Some(kind);
                }
                break;
            }
        }
    }

    (tokens, kinds)
}

/// Structured token segments for an AIS field.
///
/// Tokens split on whitespace are grouped into contiguous runs sharing the
/// same mark (merged with single spaces), matching the granularity of the
/// rendered HTML `<del>`/`<ins>` runs.
pub fn ais_field_tokens(plain_text: &str, spans: &[AisSpan]) -> Vec<TokenSegment> {
    let (tokens, kinds) = mark_ais_tokens(plain_text, spans);
    let mut segments: Vec<TokenSegment> = Vec::new();
    for (token, kind) in tokens.into_iter().zip(kinds) {
        if let Some(last) = segments.last_mut() {
            if last.kind == kind {
                last.text.push(' ');
                last.text.push_str(token);
                continue;
            }
        }
        segments.push(TokenSegment {
            text: token.to_owned(),
            kind,
        });
    }
    segments
}

/// Python `html.escape(value, quote=True)` equivalent.
fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn render_token_segments_html(segments: &[TokenSegment]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut index = 0;
    while index < segments.len() {
        let rendered_class = segments[index].kind.map(SpanKind::is_strike);
        let mut end = index + 1;
        while end < segments.len() && segments[end].kind.map(SpanKind::is_strike) == rendered_class
        {
            end += 1;
        }
        let joined = segments[index..end]
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let text = escape_html(&joined);
        match rendered_class {
            Some(true) => parts.push(format!(r#"<del class="ais-del">{text}</del>"#)),
            Some(false) => parts.push(format!(r#"<ins class="ais-ins">{text}</ins>"#)),
            None => parts.push(text),
        }
        index = end;
    }
    parts.join(" ")
}

/// Render AIS field HTML matching legacy `_ais_field_html`.
///
/// Returns an empty string when `plain_text` has no tokens. Spans are expected
/// in display order (the database orders by `seq_no`, `token_start`).
pub fn ais_field_html(plain_text: &str, spans: &[AisSpan]) -> String {
    let segments = ais_field_tokens(plain_text, spans);
    render_token_segments_html(&segments)
}

/// Build one detail field from a field row and its spans.
///
/// Returns `None` when both `plain_text` and the span list are empty, matching
/// legacy field filtering. When `plain_text` is empty but spans exist the field
/// is included with empty tokens/HTML (legacy renders from `plain_text` only;
/// baseline/refined text are not used as a fallback).
pub fn build_ais_detail_field(field: &AisField, spans: Vec<AisSpan>) -> Option<AisDetailField> {
    let field_name = field.field.as_deref().unwrap_or("").to_owned();
    let baseline_text = field.baseline_text.clone().unwrap_or_default();
    let refined_text = field.refined_text.clone().unwrap_or_default();
    let plain_text = field.plain_text.clone().unwrap_or_default();
    if plain_text.is_empty() && spans.is_empty() {
        return None;
    }
    let tokens = ais_field_tokens(&plain_text, &spans);
    let html = render_token_segments_html(&tokens);
    Some(AisDetailField {
        label: ais_field_label(&field_name).to_owned(),
        field: field_name,
        baseline_text,
        refined_text,
        plain_text,
        spans,
        tokens,
        html,
    })
}

/// Load all AIS refinements of the latest version grouped by normalized
/// document number, ordered by `refinement_id`.
pub fn ais_by_doc_number(db: &ScasDb) -> Result<BTreeMap<String, Vec<AisRefinement>>, ScasError> {
    let mut refinements = db.ais_refinements(None)?;
    refinements.sort_by(|left, right| left.refinement_id().cmp(right.refinement_id()));
    let mut result: BTreeMap<String, Vec<AisRefinement>> = BTreeMap::new();
    for refinement in refinements {
        result
            .entry(doc_number_key(refinement.doc_number()))
            .or_default()
            .push(refinement);
    }
    Ok(result)
}

/// Map `refinement_id -> doc_id` for the latest AIS version.
///
/// Rows with an empty/absent `refinement_id` are skipped like legacy
/// `_ais_links`. A missing `doc_id` maps to the empty string; consumers turn
/// that into `None` where an optional link is exposed.
pub fn ais_links_by_refinement(db: &ScasDb) -> Result<BTreeMap<String, String>, ScasError> {
    ais_links_by_refinement_for_version(db, None)
}

/// Version-explicit variant of [`ais_links_by_refinement`].
pub fn ais_links_by_refinement_for_version(
    db: &ScasDb,
    version: Option<(&str, Option<&str>)>,
) -> Result<BTreeMap<String, String>, ScasError> {
    let links = db.ais_links_for_version(version)?;
    let mut result = BTreeMap::new();
    for link in links {
        if let Some(refinement_id) = link.refinement_id {
            if !refinement_id.is_empty() {
                result.insert(refinement_id, link.doc_id.unwrap_or_default());
            }
        }
    }
    Ok(result)
}

fn build_fields_for_refinement(
    db: &ScasDb,
    refinement_id: &str,
    version: Option<(&str, Option<&str>)>,
) -> Result<Vec<AisDetailField>, ScasError> {
    let fields = db.ais_fields(refinement_id, version)?;
    let spans = db.ais_spans(refinement_id, version)?;

    let mut spans_by_field: BTreeMap<String, Vec<AisSpan>> = BTreeMap::new();
    for span in spans {
        let field_name = span.field.clone().unwrap_or_default();
        spans_by_field.entry(field_name).or_default().push(span);
    }

    // S2-01 orders field rows by field name, giving deterministic sorted order
    // for unknown fields appended after AIS_FIELD_ORDER.
    let mut field_by_name: BTreeMap<String, AisField> = BTreeMap::new();
    for field in fields {
        let field_name = field.field.clone().unwrap_or_default();
        field_by_name.insert(field_name, field);
    }

    let mut ordered_names: Vec<String> = Vec::new();
    for name in AIS_FIELD_ORDER {
        if field_by_name.contains_key(name) {
            ordered_names.push(name.to_owned());
        }
    }
    for name in field_by_name.keys() {
        if !AIS_FIELD_ORDER.contains(&name.as_str()) {
            ordered_names.push(name.clone());
        }
    }

    let mut detail_fields = Vec::new();
    for name in ordered_names {
        let Some(field) = field_by_name.remove(&name) else {
            continue;
        };
        let field_spans = spans_by_field.remove(&name).unwrap_or_default();
        if let Some(detail) = build_ais_detail_field(&field, field_spans) {
            detail_fields.push(detail);
        }
    }
    Ok(detail_fields)
}

/// Load AIS refinement details with fields, spans and links.
///
/// `version` selects an explicit `(ais_version, Option<sha256>)`; `None` uses
/// the latest AIS version. Missing AIS tables yield an empty vector.
pub fn ais_refinements_with_details(
    db: &ScasDb,
    version: Option<(&str, Option<&str>)>,
) -> Result<Vec<AisRefinementDetail>, ScasError> {
    let mut refinements = db.ais_refinements(version)?;
    refinements.sort_by(|left, right| left.refinement_id().cmp(right.refinement_id()));
    let links = ais_links_by_refinement_for_version(db, version)?;
    let mut details = Vec::with_capacity(refinements.len());
    for refinement in refinements {
        let refinement_id = refinement.refinement_id().to_owned();
        let fields = build_fields_for_refinement(db, &refinement_id, version)?;
        let link_doc_id = links
            .get(&refinement_id)
            .filter(|doc_id| !doc_id.is_empty())
            .cloned();
        details.push(AisRefinementDetail {
            refinement_id,
            doc_number: refinement.doc_number.unwrap_or_default(),
            section_nr: refinement.section_nr.unwrap_or_default(),
            occurrence: refinement.occurrence,
            section_title: refinement.section_title.unwrap_or_default(),
            valid_as_of: refinement.valid_as_of.unwrap_or_default(),
            test_name: refinement.test_name.unwrap_or_default(),
            link_doc_id,
            fields,
        });
    }
    Ok(details)
}

/// Load AIS refinement details for one normalized document number.
pub fn ais_refinements_with_details_for_doc(
    db: &ScasDb,
    doc_number: &str,
) -> Result<Vec<AisRefinementDetail>, ScasError> {
    let key = doc_number_key(doc_number);
    let details = ais_refinements_with_details(db, None)?;
    Ok(details
        .into_iter()
        .filter(|detail| doc_number_key(&detail.doc_number) == key)
        .collect())
}

/// Build the doc-page AIS summary for `doc_number` from the latest version.
pub fn ais_doc_summary(db: &ScasDb, doc_number: &str) -> Result<AisDocSummary, ScasError> {
    let (ais_version, sha256) = match db.latest_ais_version() {
        Some((version, sha256)) => (Some(version), sha256),
        None => (None, None),
    };
    let key = doc_number_key(doc_number);
    let refinements = ais_refinements_with_details(db, None)?
        .into_iter()
        .filter(|detail| doc_number_key(&detail.doc_number) == key)
        .collect();
    Ok(AisDocSummary {
        ais_version,
        sha256,
        refinements,
    })
}

fn matching_refinements_for_test(
    candidates: &[AisRefinementDetail],
    test: &ScasTest,
) -> Vec<AttachedAisRefinement> {
    if candidates.is_empty() {
        return Vec::new();
    }

    let test_name_key = normalize_match(test.test_name());
    let mut matched: Vec<AttachedAisRefinement> = Vec::new();
    if !test_name_key.is_empty() {
        matched = candidates
            .iter()
            .filter(|refinement| {
                !refinement.test_name.is_empty()
                    && normalize_match(&refinement.test_name) == test_name_key
            })
            .cloned()
            .collect();
    }
    if matched.is_empty() {
        matched = candidates
            .iter()
            .filter(|refinement| {
                section_matches(
                    &refinement.section_nr,
                    refinement.occurrence,
                    test.section_nr(),
                )
            })
            .cloned()
            .collect();
    }
    matched.sort_by(|left, right| left.refinement_id.cmp(&right.refinement_id));
    matched
}

/// Attach AIS refinements to tests, returning `test_id -> refinements`.
///
/// Matching mirrors legacy `_attach_ais_refinements`:
/// 1. Candidate refinements for `doc_number` use the normalized dot/whitespace
///    stripped key.
/// 2. If the test has a non-empty normalized name, refinements with a matching
///    non-empty normalized `test_name` win; when any name matches, section
///    candidates are ignored for that test.
/// 3. Otherwise section/occurrence matching applies (`section_matches`).
/// 4. Matches are ordered by `refinement_id`; every test id appears in the map
///    with an empty vector when there is no match.
pub fn attach_refinements_to_tests(
    tests: &[ScasTest],
    doc_number: &str,
    db: &ScasDb,
) -> Result<BTreeMap<String, Vec<AttachedAisRefinement>>, ScasError> {
    let key = doc_number_key(doc_number);
    let candidates: Vec<AisRefinementDetail> = ais_refinements_with_details(db, None)?
        .into_iter()
        .filter(|refinement| doc_number_key(&refinement.doc_number) == key)
        .collect();

    let mut attached_by_test_id = BTreeMap::new();
    for test in tests {
        let test_id = test.test_id().to_owned();
        let attached = matching_refinements_for_test(&candidates, test);
        attached_by_test_id.insert(test_id, attached);
    }
    Ok(attached_by_test_id)
}

/// Attach AIS refinements to an [`EditionDetail`], returning the edition plus
/// a map keyed by `test_id`.
pub fn attach_ais_to_edition(
    edition: &EditionDetail,
    db: &ScasDb,
) -> Result<EditionWithAis, ScasError> {
    let raw_tests: Vec<ScasTest> = edition.tests.iter().map(|test| test.raw.clone()).collect();
    let refinements_by_test_id = attach_refinements_to_tests(&raw_tests, edition.doc_number(), db)?;
    Ok(EditionWithAis {
        edition: edition.clone(),
        refinements_by_test_id,
    })
}

/// True when a test's attached refinement list is non-empty.
pub fn has_ais(refinements: &[AttachedAisRefinement]) -> bool {
    !refinements.is_empty()
}

/// Compare `ais_only` visibility predicate: include a pair when either side has
/// attached refinements (legacy compare `ais_only` filter).
pub fn ais_only(left: &[AttachedAisRefinement], right: &[AttachedAisRefinement]) -> bool {
    has_ais(left) || has_ais(right)
}

/// Alias for [`ais_only`] with a compare-pair-oriented name.
pub fn pair_has_ais(left: &[AttachedAisRefinement], right: &[AttachedAisRefinement]) -> bool {
    ais_only(left, right)
}
