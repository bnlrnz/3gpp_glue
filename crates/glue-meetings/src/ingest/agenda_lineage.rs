//! Agenda lineage and LS (liaison statement) edge derivation (S6-12).
//!
//! This module ports the lineage rules of legacy `mirko.ingest.agenda_html`
//! (`derive_lineage`, `derive_ls_edges`, `_ls_title_tokens`, `_ls_similarity`)
//! while taking the LS similarity threshold and margin from the session
//! policy's [`crate::policy::AgendaDialect`].
//!
//! # Semantics preserved from legacy
//!
//! * **Duplicate TDocs** — every repeated TDoc row after the first emits a
//!   `duplicate_tdoc` issue. Lookups use the first row for that TDoc.
//! * **Reverse replacement index** — rows with `replaced_by` are grouped by
//!   target in first-seen target order. If the target row exists and its
//!   `replaces` names one of the sources, that source is the baseline.
//!   Otherwise a single source with `decision == "revised"` is the baseline;
//!   if there is exactly one source it is the baseline even when not marked
//!   revised; two or more candidates emit `ambiguous_baseline` and all sources
//!   become unverified `based_on` edges at confidence `0.3` with reason
//!   `"ambiguous baseline"`.
//! * **Unique baseline edges** — the baseline source is a verified
//!   `revision_of` edge at confidence `1.0`, other sources are verified
//!   `merged_into` edges at confidence `1.0` (empty reason).
//! * **Baseline diagnostics** — a chosen baseline whose decision is not
//!   `"revised"` emits `baseline_not_revised`; a target row whose `replaces`
//!   is not among its sources emits `baseline_not_linked`.
//! * **Missing targets** — a `replaced_by` target absent from the table emits
//!   `target_missing`, while still deriving edges against that canonical TDoc.
//! * **Standalone `replaces`** — a `replaces` reference without a matching
//!   reverse link (and not a self-reference) emits an unverified `based_on`
//!   edge at confidence `0.5` with reason `"Replaces without reverse link"`.
//! * **Consistency** — rows with decision `"revised"` or `"merged"` and an
//!   empty `replaced_by` emit `missing_replaced_by`.
//! * **LS links** — `LS out` rows link to the unique best `LS in` row by
//!   title similarity (`based_on`, unverified, reason `"LS title match"`,
//!   confidence rounded to two decimal places). Similarity is the legacy
//!   average of token-set Jaccard similarity and Python
//!   `difflib.SequenceMatcher(...).ratio()` over sorted tokens, after stripping
//!   the legacy `[Draft]`/`Reply LS`/`LS in|out` prefix, case-folding,
//!   punctuation splitting and stopword removal. The threshold (`0.45`) and
//!   required margin over the runner-up (`0.1`) come from
//!   `policy.agenda.ls_similarity_threshold` / `ls_similarity_margin`; a tie
//!   inside the margin is skipped, and when a policy lowers the margin to `0`
//!   the first incoming row in document order wins.
//!
//! # Ordering and deterministic helpers
//!
//! [`derive_ls_edges`] returns edges in outgoing-row document order, matching
//! legacy. [`derive_lineage`] merges reverse/standalone/LS edges (deduplicated
//! by `(source, target, kind)`) and sorts them by `(target, source, kind)`;
//! issues are sorted stably by `(kind, tdoc.unwrap_or(""))`. Both sorts match
//! legacy. [`enrich_parsed_agenda`] combines the parser's `inferred_open`
//! issues with lineage issues and applies the same issue sort.
//!
//! Lineage columns (`replaced_by`, `replaces`, `decision`, `withdrawn`) are
//! already mapped into [`AgendaRow`] fields by S6-11/S6-14 using
//! `policy.agenda.lineage`, so this module operates on those typed row fields.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::ingest::agenda_html::{
    normalize_text, parse_agenda_file, parse_agenda_html_bytes, parse_agenda_html_str,
    AgendaHtmlError, AgendaRow, LineageIssue, ParsedAgendaHtml,
};
use crate::policy::SessionPolicy;

/// Edge kind for a verified revision of the baseline source.
pub const KIND_REVISION_OF: &str = "revision_of";
/// Edge kind for a verified additional source merged into the target.
pub const KIND_MERGED_INTO: &str = "merged_into";
/// Edge kind for unverified/standalone/LS `based_on` links.
pub const KIND_BASED_ON: &str = "based_on";

/// One derived lineage or LS edge. Field names and semantics mirror legacy
/// `LineageEdge` (`source`, `target`, `kind`, `confidence`, `verified`,
/// `reason`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineageEdge {
    /// Source TDoc (baseline/merged source, or LS-in document).
    pub source: String,
    /// Target TDoc (merged result, replacement, or LS-out document).
    pub target: String,
    /// `revision_of`, `merged_into` or `based_on`.
    pub kind: String,
    /// Confidence in `0..=1` (`1.0` verified relations, `0.3` ambiguous
    /// baseline, `0.5` standalone replaces, rounded LS title similarity).
    pub confidence: f64,
    /// Whether the relation is authoritative from the replacement columns.
    pub verified: bool,
    /// Free-form reason; empty for verified revision/merge edges.
    #[serde(default)]
    pub reason: String,
}

impl LineageEdge {
    fn new(
        source: impl Into<String>,
        target: impl Into<String>,
        kind: &str,
        confidence: f64,
        verified: bool,
        reason: &str,
    ) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            kind: kind.to_owned(),
            confidence,
            verified,
            reason: reason.to_owned(),
        }
    }
}

/// Parsed agenda rows plus derived lineage/LS edges and combined issues.
///
/// Field names mirror legacy `AgendaParseResult`/S6-11
/// [`ParsedAgendaHtml`], with `edges` added and `issues` containing both
/// parser (`inferred_open`) and lineage issues in legacy sorted order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgendaLineageResult {
    /// Timestamp extracted from the agenda document, if present.
    pub source_timestamp: Option<String>,
    /// Interpreted rows in document order (duplicates preserved).
    pub rows: Vec<AgendaRow>,
    /// Derived edges sorted by `(target, source, kind)`.
    pub edges: Vec<LineageEdge>,
    /// Parser and lineage issues sorted by `(kind, tdoc)`.
    pub issues: Vec<LineageIssue>,
    /// Normalized header cells in document order.
    pub header: Vec<String>,
    /// Number of body rows before heading rows lacking a TDoc were skipped.
    pub raw_row_count: usize,
}

/// Alternate name for [`AgendaLineageResult`].
pub type AgendaLineageParseResult = AgendaLineageResult;

// ---------------------------------------------------------------------------
// LS title similarity
// ---------------------------------------------------------------------------

const LS_STOPWORDS: &[&str] = &[
    "a", "an", "and", "the", "on", "of", "for", "to", "in", "ls", "out", "reply", "draft", "re",
    "cc", "contact", "from", "3gpp", "new",
];

fn ls_title_prefix_regex() -> &'static Regex {
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    PREFIX_RE.get_or_init(|| {
        // Legacy `_LS_TITLE_PREFIX`:
        //   ^(?:\[?draft\]?\s*)?
        //    (?:reply(?:\s+(?:ls|to))?\s*[:\-]?\s*)?
        //    (?:ls(?:\s+(?:in|out|reply))?\s*)?
        Regex::new(
            r"(?i)^(?:\[?draft\]?\s*)?(?:reply(?:\s+(?:ls|to))?\s*[:\-]?\s*)?(?:ls(?:\s+(?:in|out|reply))?\s*)?",
        )
        .expect("static LS title prefix regex is valid")
    })
}

/// Legacy `_ls_title_tokens`: strip LS prefix, case-fold, split on non-ASCII
/// alphanumerics and drop stopwords/single-character tokens.
fn ls_title_tokens(title: &str) -> BTreeSet<String> {
    let normalized = normalize_text(title);
    let stripped = ls_title_prefix_regex().replace(&normalized, "");
    let mut folded = String::with_capacity(stripped.len());
    for ch in stripped.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            folded.push(ch);
        } else {
            folded.push(' ');
        }
    }
    let mut tokens = BTreeSet::new();
    for token in folded.split_whitespace() {
        if token.len() > 1 && !LS_STOPWORDS.contains(&token) {
            tokens.insert(token.to_owned());
        }
    }
    tokens
}

/// Port of Python `difflib.SequenceMatcher(None, a, b).ratio()` for byte
/// sequences (the LS token strings are ASCII). Includes the legacy autojunk
/// behavior for sequences of length >= 200 so results match exactly.
struct LsSequenceMatcher<'a> {
    a: &'a [u8],
    b: &'a [u8],
    b2j: HashMap<u8, Vec<usize>>,
}

impl<'a> LsSequenceMatcher<'a> {
    fn new(a: &'a str, b: &'a str) -> Self {
        let a = a.as_bytes();
        let b = b.as_bytes();
        let mut b2j: HashMap<u8, Vec<usize>> = HashMap::new();
        for (index, &elt) in b.iter().enumerate() {
            b2j.entry(elt).or_default().push(index);
        }
        if b.len() >= 200 {
            let ntest = b.len() / 100 + 1;
            b2j.retain(|_, indices| indices.len() <= ntest);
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
        let mut besti = alo;
        let mut bestj = blo;
        let mut bestsize = 0usize;
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut newj2len: HashMap<usize, usize> = HashMap::new();
            if let Some(positions) = self.b2j.get(&self.a[i]) {
                for &j in positions {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let previous = if j > 0 {
                        j2len.get(&(j - 1)).copied().unwrap_or(0)
                    } else {
                        0
                    };
                    let k = previous + 1;
                    newj2len.insert(j, k);
                    if k > bestsize {
                        besti = i + 1 - k;
                        bestj = j + 1 - k;
                        bestsize = k;
                    }
                }
            }
            j2len = newj2len;
        }
        while besti > alo && bestj > blo && self.a[besti - 1] == self.b[bestj - 1] {
            besti -= 1;
            bestj -= 1;
            bestsize += 1;
        }
        while besti + bestsize < ahi
            && bestj + bestsize < bhi
            && self.a[besti + bestsize] == self.b[bestj + bestsize]
        {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    }

    fn ratio(&self) -> f64 {
        let la = self.a.len();
        let lb = self.b.len();
        if la == 0 || lb == 0 {
            return if la + lb == 0 { 1.0 } else { 0.0 };
        }
        let mut queue = vec![(0usize, la, 0usize, lb)];
        let mut matching_blocks: Vec<(usize, usize, usize)> = Vec::new();
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                matching_blocks.push((i, j, k));
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        matching_blocks.sort_unstable();
        let mut non_adjacent: Vec<(usize, usize, usize)> = Vec::new();
        let (mut i1, mut j1, mut k1) = (0usize, 0usize, 0usize);
        for (i2, j2, k2) in matching_blocks {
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
        let matches: usize = non_adjacent.iter().map(|(_, _, size)| *size).sum();
        let total = la + lb;
        if total == 0 {
            1.0
        } else {
            2.0 * matches as f64 / total as f64
        }
    }
}

/// Legacy `_ls_similarity`: half token-set Jaccard + half sorted-token
/// sequence ratio; `0.0` when either title has no meaningful tokens.
fn ls_similarity(left: &str, right: &str) -> f64 {
    let left_tokens = ls_title_tokens(left);
    let right_tokens = ls_title_tokens(right);
    if left_tokens.is_empty() || right_tokens.is_empty() {
        return 0.0;
    }
    let intersection = left_tokens.intersection(&right_tokens).count();
    let union = left_tokens.union(&right_tokens).count();
    let jaccard = intersection as f64 / union as f64;
    let left_text = left_tokens.into_iter().collect::<Vec<_>>().join(" ");
    let right_text = right_tokens.into_iter().collect::<Vec<_>>().join(" ");
    let sequence = LsSequenceMatcher::new(&left_text, &right_text).ratio();
    0.5 * jaccard + 0.5 * sequence
}

/// Match Python `round(score, 2)` (decimal round-half-even on the exact float
/// value) used by legacy `derive_ls_edges` for confidence values.
fn round_confidence(score: f64) -> f64 {
    if !score.is_finite() {
        return score;
    }
    format!("{score:.2}").parse::<f64>().unwrap_or(score)
}

// ---------------------------------------------------------------------------
// Public derivation API
// ---------------------------------------------------------------------------

/// Link `LS out` rows to the unique best-matching `LS in` row by title.
///
/// The returned edges are in outgoing-row document order. Similarity uses the
/// legacy title normalization/average formula with the threshold and margin
/// from `policy.agenda`; a below-threshold or within-margin (ambiguous) best
/// match emits no edge.
pub fn derive_ls_edges(rows: &[AgendaRow], policy: &SessionPolicy) -> Vec<LineageEdge> {
    let incoming: Vec<&AgendaRow> = rows
        .iter()
        .filter(|row| row.r#type.as_deref() == Some("LS in"))
        .collect();
    let outgoing: Vec<&AgendaRow> = rows
        .iter()
        .filter(|row| row.r#type.as_deref() == Some("LS out"))
        .collect();
    if incoming.is_empty() || outgoing.is_empty() {
        return Vec::new();
    }

    let threshold = policy.agenda.ls_similarity_threshold;
    let margin = policy.agenda.ls_similarity_margin;
    let mut edges = Vec::new();
    for out_row in outgoing {
        let mut scored: Vec<(f64, &AgendaRow)> = incoming
            .iter()
            .map(|in_row| (ls_similarity(&in_row.title, &out_row.title), *in_row))
            .collect();
        // Stable descending sort: ties keep incoming-row document order,
        // matching Python's `sorted(..., key=score, reverse=True)`.
        scored.sort_by(|left, right| right.0.total_cmp(&left.0));
        let Some(&(best_score, best_row)) = scored.first() else {
            continue;
        };
        if best_score < threshold {
            continue;
        }
        if scored.len() > 1 && best_score - scored[1].0 < margin {
            continue;
        }
        edges.push(LineageEdge::new(
            &best_row.tdoc,
            &out_row.tdoc,
            KIND_BASED_ON,
            round_confidence(best_score),
            false,
            "LS title match",
        ));
    }
    edges
}

fn sort_issues(issues: &mut [LineageIssue]) {
    issues.sort_by(|left, right| {
        left.kind.cmp(&right.kind).then_with(|| {
            left.tdoc
                .as_deref()
                .unwrap_or("")
                .cmp(right.tdoc.as_deref().unwrap_or(""))
        })
    });
}

fn is_present(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|text| !text.is_empty())
}

/// Derive revision/merge/LS edges and lineage issues from interpreted rows.
///
/// Mirrors legacy `derive_lineage(rows)` + `derive_ls_edges(rows)` with the LS
/// threshold/margin taken from `policy.agenda`. Edges are deduplicated by
/// `(source, target, kind)` and sorted by `(target, source, kind)`; issues are
/// sorted stably by `(kind, tdoc.unwrap_or(""))`.
pub fn derive_lineage(
    rows: &[AgendaRow],
    policy: &SessionPolicy,
) -> (Vec<LineageEdge>, Vec<LineageIssue>) {
    let mut by_tdoc: HashMap<&str, &AgendaRow> = HashMap::new();
    let mut issues: Vec<LineageIssue> = Vec::new();

    for row in rows {
        if by_tdoc.contains_key(row.tdoc.as_str()) {
            issues.push(LineageIssue::new(
                "duplicate_tdoc",
                Some(row.tdoc.clone()),
                "TDoc appears more than once",
            ));
        } else {
            by_tdoc.insert(row.tdoc.as_str(), row);
        }
    }

    // Preserve legacy dict insertion order of `sources_of`: first-seen target
    // order while collecting sources in row order.
    let mut source_index: HashMap<&str, usize> = HashMap::new();
    let mut sources_of: Vec<(&str, Vec<&AgendaRow>)> = Vec::new();
    for row in rows {
        if let Some(target) = is_present(row.replaced_by.as_ref()) {
            let index = match source_index.get(target) {
                Some(&index) => index,
                None => {
                    sources_of.push((target, Vec::new()));
                    let index = sources_of.len() - 1;
                    source_index.insert(target, index);
                    index
                }
            };
            sources_of[index].1.push(row);
        }
    }

    let mut edges: Vec<LineageEdge> = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut handled: BTreeSet<(String, String)> = BTreeSet::new();

    {
        let mut add = |edge: LineageEdge| {
            let key = (edge.source.clone(), edge.target.clone(), edge.kind.clone());
            if seen.insert(key) {
                edges.push(edge);
            }
        };

        for (target, sources) in &sources_of {
            let source_ids: BTreeSet<&str> = sources.iter().map(|row| row.tdoc.as_str()).collect();
            let target_row = by_tdoc.get(*target).copied();
            if target_row.is_none() {
                issues.push(LineageIssue::new(
                    "target_missing",
                    Some((*target).to_owned()),
                    "Replaced-by points at a TDoc absent from this table",
                ));
            }

            let mut baseline: Option<String> = None;
            if let Some(target_row) = target_row {
                if let Some(replaces) = is_present(target_row.replaces.as_ref()) {
                    if source_ids.contains(replaces) {
                        baseline = Some(replaces.to_owned());
                    }
                }
            }

            if baseline.is_none() {
                let revised: Vec<&str> = sources
                    .iter()
                    .filter(|row| row.decision.as_deref() == Some("revised"))
                    .map(|row| row.tdoc.as_str())
                    .collect();
                if revised.len() == 1 {
                    baseline = Some(revised[0].to_owned());
                } else if sources.len() == 1 {
                    baseline = Some(sources[0].tdoc.clone());
                } else {
                    let sorted_ids = source_ids.iter().copied().collect::<Vec<_>>();
                    issues.push(LineageIssue::new(
                        "ambiguous_baseline",
                        Some((*target).to_owned()),
                        format!("cannot determine baseline among {}", sorted_ids.join(", ")),
                    ));
                }
            }

            if let Some(baseline_id) = &baseline {
                if let Some(baseline_row) = by_tdoc.get(baseline_id.as_str()) {
                    if baseline_row.decision.as_deref() != Some("revised") {
                        issues.push(LineageIssue::new(
                            "baseline_not_revised",
                            Some(baseline_id.clone()),
                            format!(
                                "chosen baseline has Decision={}",
                                baseline_row.decision.as_deref().unwrap_or("None")
                            ),
                        ));
                    }
                }
            }

            if let Some(target_row) = target_row {
                if let Some(replaces) = is_present(target_row.replaces.as_ref()) {
                    if !source_ids.contains(replaces) {
                        issues.push(LineageIssue::new(
                            "baseline_not_linked",
                            Some((*target).to_owned()),
                            format!(
                                "Replaces={replaces} but that row does not point Replaced-by at {target}"
                            ),
                        ));
                    }
                }
            }

            for source_row in sources {
                if source_row.tdoc == *target {
                    continue;
                }
                if baseline.is_none() {
                    add(LineageEdge::new(
                        &source_row.tdoc,
                        *target,
                        KIND_BASED_ON,
                        0.3,
                        false,
                        "ambiguous baseline",
                    ));
                } else {
                    let kind = if baseline.as_deref() == Some(source_row.tdoc.as_str()) {
                        KIND_REVISION_OF
                    } else {
                        KIND_MERGED_INTO
                    };
                    add(LineageEdge::new(
                        &source_row.tdoc,
                        *target,
                        kind,
                        1.0,
                        true,
                        "",
                    ));
                }
                handled.insert((source_row.tdoc.clone(), (*target).to_owned()));
            }
        }

        // Standalone Replaces relationships without a matching reverse link.
        for row in rows {
            let Some(replaces) = is_present(row.replaces.as_ref()) else {
                continue;
            };
            if replaces == row.tdoc {
                continue;
            }
            let pair = (replaces.to_owned(), row.tdoc.clone());
            if handled.contains(&pair) {
                continue;
            }
            if let Some(source_row) = by_tdoc.get(replaces) {
                if source_row.replaced_by.as_deref() == Some(row.tdoc.as_str()) {
                    // A reverse link exists, so the grouping above owns it.
                    continue;
                }
            }
            add(LineageEdge::new(
                replaces,
                &row.tdoc,
                KIND_BASED_ON,
                0.5,
                false,
                "Replaces without reverse link",
            ));
        }

        for edge in derive_ls_edges(rows, policy) {
            add(edge);
        }
    }

    // Consistency checks.
    for row in rows {
        if matches!(row.decision.as_deref(), Some("revised") | Some("merged"))
            && is_present(row.replaced_by.as_ref()).is_none()
        {
            issues.push(LineageIssue::new(
                "missing_replaced_by",
                Some(row.tdoc.clone()),
                format!(
                    "Decision={} but Replaced-by is empty",
                    row.decision.as_deref().unwrap_or("None")
                ),
            ));
        }
    }

    edges.sort_by(|left, right| {
        left.target
            .cmp(&right.target)
            .then_with(|| left.source.cmp(&right.source))
            .then_with(|| left.kind.cmp(&right.kind))
    });
    sort_issues(&mut issues);
    (edges, issues)
}

/// Combine a parsed S6-11 agenda result with derived lineage/LS edges and
/// merge parser issues with lineage issues in legacy sorted order.
pub fn enrich_parsed_agenda(
    parsed: ParsedAgendaHtml,
    policy: &SessionPolicy,
) -> AgendaLineageResult {
    let (edges, lineage_issues) = derive_lineage(&parsed.rows, policy);
    let mut issues = parsed.issues;
    issues.extend(lineage_issues);
    sort_issues(&mut issues);
    AgendaLineageResult {
        source_timestamp: parsed.source_timestamp,
        rows: parsed.rows,
        edges,
        issues,
        header: parsed.header,
        raw_row_count: parsed.raw_row_count,
    }
}

/// Parse decoded agenda HTML text and derive its lineage/LS edges and issues.
pub fn parse_agenda_with_lineage(text: &str, policy: &SessionPolicy) -> AgendaLineageResult {
    let parsed = parse_agenda_html_str(text, policy);
    enrich_parsed_agenda(parsed, policy)
}

/// Decode agenda HTML bytes (using the S6-11 encoding chain) and derive its
/// lineage/LS edges and issues.
pub fn parse_agenda_bytes_with_lineage(
    bytes: &[u8],
    policy: &SessionPolicy,
    encoding_override: Option<&str>,
) -> Result<AgendaLineageResult, AgendaHtmlError> {
    let parsed = parse_agenda_html_bytes(bytes, policy, encoding_override)?;
    Ok(enrich_parsed_agenda(parsed, policy))
}

/// Read and parse an agenda HTML file and derive its lineage/LS edges/issues.
pub fn parse_agenda_file_with_lineage(
    path: impl AsRef<Path>,
    policy: &SessionPolicy,
) -> Result<AgendaLineageResult, AgendaHtmlError> {
    let parsed = parse_agenda_file(path, policy)?;
    Ok(enrich_parsed_agenda(parsed, policy))
}
