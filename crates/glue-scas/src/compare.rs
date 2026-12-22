//! SCAS side-by-side compare/diff engine.
//!
//! Legacy semantics ported from `scas_browser.py`:
//!
//! - [`get_diff`] mirrors `get_diff`: lines are split with a literal `\n`;
//!   opcodes come from Python `difflib.SequenceMatcher(None, lines1, lines2)`
//!   (Ratcliff/Obershelp matching blocks, including Python's default
//!   `autojunk` behaviour for right-hand sequences of 200+ lines); each
//!   non-equal opcode increments the global change index and wraps the block
//!   in the legacy `change_<n>` element.
//! - [`pair_tests`] mirrors `_pair_tests`: greedy one-to-one matching ranked by
//!   [`crate::edition::match_rank`] (ties keep the first right-hand test in
//!   order), preserving left-hand test order and appending unmatched right-hand
//!   tests in their input order.
//! - [`compare_editions_with_ais`] and [`compare_docs`] mirror the compare
//!   route: changed pairs diff all [`crate::render::DIFF_FIELDS`] in order,
//!   removed/added pairs wrap the old/new section title and carry the legacy
//!   warning text on their synthetic side, and final pairs are stably sorted by
//!   the right/new side raw `section_nr` (the synthetic removed side keeps the
//!   old `section_nr`).
//! - `changed_pairs` always excludes unchanged pairs and is independent of
//!   `only_changed` / `ais_only`; `visible_pairs` starts from all pairs (or
//!   `changed_pairs` when `only_changed` is set) and `ais_only` filters the
//!   current visible set to pairs where either side has attached AIS
//!   refinements. Summary counts are never filtered.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ais::{attach_refinements_to_tests, pair_has_ais, AttachedAisRefinement};
use crate::db::{ScasDb, ScasError};
use crate::edition::{
    load_edition_for_doc_with_specs_base, match_rank, EditionDetail, RenderedFields, RenderedTest,
};
use crate::model::{Doc, ScasTest};
use crate::render::{field_label, DEFAULT_SPECS_BASE_URL, DIFF_FIELDS};

/// Legacy synthetic-side warning title used for added/removed compare pairs.
pub const MISSING_TEST_WARNING: &str = "Does not exist in this document version<br>BEWARE: This could be caused by a parsing error. Please check original document!";

/// Compare visibility options from the legacy query string.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct CompareOptions {
    /// Hide unchanged pairs from `visible_pairs` (`?only_changed=1`).
    pub only_changed: bool,
    /// Keep only pairs where either side has AIS refinements (`?ais_only=1`).
    pub ais_only: bool,
}

/// Legacy compare pair status (lowercase in exports/JSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PairStatus {
    Changed,
    Added,
    Removed,
    Unchanged,
}

impl PairStatus {
    /// Lowercase legacy status string (`changed`, `added`, `removed`,
    /// `unchanged`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Unchanged => "unchanged",
        }
    }
}

impl fmt::Display for PairStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Compare summary chips. Counts cover all pairs and ignore visibility filters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareSummary {
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
    pub unchanged: usize,
}

impl CompareSummary {
    /// Total number of pairs represented by the summary.
    pub fn total(self) -> usize {
        self.changed + self.added + self.removed + self.unchanged
    }
}

/// One anchored change entry for the no-JS change navigation list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareAnchor {
    pub index: usize,
    pub id: String,
    pub label: String,
}

/// Tag of a line-level diff opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffTag {
    Equal,
    Insert,
    Delete,
    Replace,
}

impl DiffTag {
    /// Legacy/Python opcode name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Equal => "equal",
            Self::Insert => "insert",
            Self::Delete => "delete",
            Self::Replace => "replace",
        }
    }
}

/// One line-level diff opcode, matching `SequenceMatcher.get_opcodes()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffOpcode {
    pub tag: DiffTag,
    pub a_start: usize,
    pub a_end: usize,
    pub b_start: usize,
    pub b_end: usize,
}

/// All twelve legacy compare fields before diff markup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparedTestFields {
    pub section_nr: String,
    pub section_title: String,
    pub threat_refs: String,
    pub test_name: String,
    pub req_name: String,
    pub req_ref: String,
    pub req_desc: String,
    pub purpose: String,
    pub pre_conditions: String,
    pub exec_steps: String,
    pub exp_results: String,
    pub evidence_for: String,
}

impl ComparedTestFields {
    /// Build rendered fields from a raw row and a Specs base URL.
    pub fn from_raw(raw: &ScasTest, specs_base: &str) -> Self {
        let rendered = RenderedFields::from_raw(raw, specs_base);
        Self::from_parts(raw, &rendered)
    }

    fn from_parts(raw: &ScasTest, rendered: &RenderedFields) -> Self {
        Self {
            section_nr: raw.section_nr().to_owned(),
            section_title: raw.section_title.clone().unwrap_or_default(),
            threat_refs: rendered.threat_refs.clone(),
            test_name: raw.test_name().to_owned(),
            req_name: rendered.req_name.clone(),
            req_ref: rendered.req_ref.clone(),
            req_desc: rendered.req_desc.clone(),
            purpose: rendered.purpose.clone(),
            pre_conditions: rendered.pre_conditions.clone(),
            exec_steps: rendered.exec_steps.clone(),
            exp_results: rendered.exp_results.clone(),
            evidence_for: rendered.evidence_for.clone(),
        }
    }

    /// Look up one compare field by its legacy browser name.
    ///
    /// `section_nr` is the raw section number; the diffed display value lives
    /// on [`ComparedTest::section_nr_display`] like legacy
    /// `SCAS_Test.section_nr_display`.
    pub fn get(&self, field: &str) -> Option<&str> {
        match field {
            "section_nr" => Some(&self.section_nr),
            "section_title" => Some(&self.section_title),
            "threat_refs" => Some(&self.threat_refs),
            "test_name" => Some(&self.test_name),
            "req_name" => Some(&self.req_name),
            "req_ref" => Some(&self.req_ref),
            "req_desc" => Some(&self.req_desc),
            "purpose" => Some(&self.purpose),
            "pre_conditions" => Some(&self.pre_conditions),
            "exec_steps" => Some(&self.exec_steps),
            "exp_results" => Some(&self.exp_results),
            "evidence_for" => Some(&self.evidence_for),
            _ => None,
        }
    }
}

/// One side of a compared test pair.
///
/// The direct fields hold the current (possibly diff-wrapped) values used by
/// compare rendering. [`ComparedTest::original`] keeps the values before diff
/// markup and [`ComparedTest::raw`] keeps the original database row; both are
/// useful for exports and for templates that need plain values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparedTest {
    pub test_id: String,
    /// Raw section number (stable HTML id / sort key / anchor identity).
    pub section_nr: String,
    /// Display section number; a `section_nr` diff is written here.
    pub section_nr_display: String,
    pub section_title: String,
    pub threat_refs: String,
    pub test_name: String,
    pub req_name: String,
    pub req_ref: String,
    pub req_desc: String,
    pub purpose: String,
    pub pre_conditions: String,
    pub exec_steps: String,
    pub exp_results: String,
    pub evidence_for: String,
    /// Rendered values before any compare diff wrappers.
    pub original: ComparedTestFields,
    /// Original raw database row (empty defaults for a synthetic side).
    pub raw: ScasTest,
    /// Version-chain document groups for template navigation.
    pub same_version_docs: BTreeMap<usize, Vec<String>>,
    /// AIS refinements attached to this test for its side's edition.
    pub ais_refinements: Vec<AttachedAisRefinement>,
}

impl ComparedTest {
    /// Legacy `SCAS_Test.empty(section_nr, section_title)`.
    ///
    /// All fields are empty except the given raw section number and title;
    /// `section_nr_display` stays empty like the legacy dataclass default.
    pub fn empty(section_nr: impl Into<String>, section_title: impl Into<String>) -> Self {
        let section_nr = section_nr.into();
        let section_title = section_title.into();
        let fields = ComparedTestFields {
            section_nr: section_nr.clone(),
            section_title: section_title.clone(),
            ..ComparedTestFields::default()
        };
        let raw = ScasTest {
            section_nr: Some(section_nr),
            section_title: Some(section_title),
            ..ScasTest::default()
        };
        let mut test = Self::with_fields(String::new(), &raw, fields, BTreeMap::new(), Vec::new());
        // Legacy SCAS_Test.empty leaves section_nr_display at its empty default.
        test.section_nr_display.clear();
        test
    }

    /// Build a compared test from a rendered edition test and its attached AIS
    /// refinements.
    pub fn from_rendered(test: &RenderedTest, ais_refinements: Vec<AttachedAisRefinement>) -> Self {
        let fields = ComparedTestFields::from_parts(&test.raw, &test.rendered);
        Self::with_fields(
            test.test_id.clone(),
            &test.raw,
            fields,
            test.version_chain.same_version_docs(),
            ais_refinements,
        )
    }

    /// Build a compared test directly from a raw row using the default render
    /// rules, without a version chain or AIS attachments.
    pub fn from_raw(raw: &ScasTest, specs_base: &str) -> Self {
        let fields = ComparedTestFields::from_raw(raw, specs_base);
        Self::with_fields(
            raw.test_id().to_owned(),
            raw,
            fields,
            BTreeMap::new(),
            Vec::new(),
        )
    }

    fn with_fields(
        test_id: String,
        raw: &ScasTest,
        fields: ComparedTestFields,
        same_version_docs: BTreeMap<usize, Vec<String>>,
        ais_refinements: Vec<AttachedAisRefinement>,
    ) -> Self {
        Self {
            test_id,
            section_nr: fields.section_nr.clone(),
            section_nr_display: fields.section_nr.clone(),
            section_title: fields.section_title.clone(),
            threat_refs: fields.threat_refs.clone(),
            test_name: fields.test_name.clone(),
            req_name: fields.req_name.clone(),
            req_ref: fields.req_ref.clone(),
            req_desc: fields.req_desc.clone(),
            purpose: fields.purpose.clone(),
            pre_conditions: fields.pre_conditions.clone(),
            exec_steps: fields.exec_steps.clone(),
            exp_results: fields.exp_results.clone(),
            evidence_for: fields.evidence_for.clone(),
            original: fields,
            raw: raw.clone(),
            same_version_docs,
            ais_refinements,
        }
    }

    /// True for the synthetic missing side of an added/removed pair.
    pub fn is_synthetic(&self) -> bool {
        self.test_id.is_empty()
    }

    /// Display section number used by legacy templates
    /// (`section_nr_display or section_nr`).
    pub fn display_section_nr(&self) -> &str {
        if self.section_nr_display.is_empty() {
            &self.section_nr
        } else {
            &self.section_nr_display
        }
    }

    /// Current compare field value by legacy field name.
    pub fn field(&self, field: &str) -> Option<&str> {
        match field {
            "section_nr" => Some(&self.section_nr),
            "section_title" => Some(&self.section_title),
            "threat_refs" => Some(&self.threat_refs),
            "test_name" => Some(&self.test_name),
            "req_name" => Some(&self.req_name),
            "req_ref" => Some(&self.req_ref),
            "req_desc" => Some(&self.req_desc),
            "purpose" => Some(&self.purpose),
            "pre_conditions" => Some(&self.pre_conditions),
            "exec_steps" => Some(&self.exec_steps),
            "exp_results" => Some(&self.exp_results),
            "evidence_for" => Some(&self.evidence_for),
            _ => None,
        }
    }

    /// Original pre-diff field value by legacy field name.
    pub fn original_field(&self, field: &str) -> Option<&str> {
        self.original.get(field)
    }

    /// Current rendered Markdown fields.
    pub fn rendered_fields(&self) -> RenderedFields {
        RenderedFields {
            threat_refs: self.threat_refs.clone(),
            req_name: self.req_name.clone(),
            req_ref: self.req_ref.clone(),
            req_desc: self.req_desc.clone(),
            purpose: self.purpose.clone(),
            pre_conditions: self.pre_conditions.clone(),
            exec_steps: self.exec_steps.clone(),
            exp_results: self.exp_results.clone(),
            evidence_for: self.evidence_for.clone(),
        }
    }

    /// True when this side has at least one attached AIS refinement.
    pub fn has_ais(&self) -> bool {
        !self.ais_refinements.is_empty()
    }

    fn set_diff_field(&mut self, field: &str, value: String) {
        match field {
            "section_title" => self.section_title = value,
            "threat_refs" => self.threat_refs = value,
            "test_name" => self.test_name = value,
            "req_name" => self.req_name = value,
            "req_ref" => self.req_ref = value,
            "req_desc" => self.req_desc = value,
            "purpose" => self.purpose = value,
            "pre_conditions" => self.pre_conditions = value,
            "exec_steps" => self.exec_steps = value,
            "exp_results" => self.exp_results = value,
            "evidence_for" => self.evidence_for = value,
            _ => {}
        }
    }
}

/// One paired compare entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparedPair {
    pub status: PairStatus,
    pub left: ComparedTest,
    pub right: ComparedTest,
    /// Human labels of fields whose pre-diff rendered values differ, in
    /// legacy `DIFF_FIELDS` order.
    pub changed_fields: Vec<String>,
}

impl ComparedPair {
    /// True for pairs whose test ids are equal.
    pub fn is_unchanged(&self) -> bool {
        self.status == PairStatus::Unchanged
    }

    /// Legacy `ais_only` pair predicate: either side has refinements.
    pub fn has_ais(&self) -> bool {
        pair_has_ais(&self.left.ais_refinements, &self.right.ais_refinements)
    }

    /// Representative test used by comparison exports: left when it has a
    /// test id, otherwise right (added pair or synthetic left).
    pub fn representative(&self) -> &ComparedTest {
        if !self.left.test_id.is_empty() {
            &self.left
        } else {
            &self.right
        }
    }
}

/// Complete compare result for a left/right edition pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareResult {
    /// Loaded left edition, including its family and Specs search link.
    pub left_doc: EditionDetail,
    /// Loaded right edition, including its family and Specs search link.
    pub right_doc: EditionDetail,
    /// Visibility options used to derive `visible_pairs`.
    pub options: CompareOptions,
    pub summary: CompareSummary,
    /// All pairs in legacy final order (stable sort by right/new `section_nr`).
    pub pairs: Vec<ComparedPair>,
    /// All non-unchanged pairs in final order; never affected by options.
    pub changed_pairs: Vec<ComparedPair>,
    /// Pairs visible under `only_changed` / `ais_only`.
    pub visible_pairs: Vec<ComparedPair>,
    /// Anchors in legacy creation order (global change index ascending).
    pub anchors: Vec<CompareAnchor>,
    /// Next legacy diff counter (equal to `anchors.len()`).
    pub diff_count: usize,
}

impl CompareResult {
    /// Left edition document row.
    pub fn left_document(&self) -> &Doc {
        &self.left_doc.doc
    }

    /// Right edition document row.
    pub fn right_document(&self) -> &Doc {
        &self.right_doc.doc
    }
}

/// Split a string exactly like Python `re.split("\n", value)`.
fn split_lines(value: &str) -> Vec<&str> {
    value.split('\n').collect()
}

struct SequenceMatcher<'a> {
    a: &'a [&'a str],
    b: &'a [&'a str],
    b2j: HashMap<&'a str, Vec<usize>>,
}

impl<'a> SequenceMatcher<'a> {
    fn new(a: &'a [&'a str], b: &'a [&'a str]) -> Self {
        let mut b2j: HashMap<&'a str, Vec<usize>> = HashMap::new();
        for (index, line) in b.iter().enumerate() {
            b2j.entry(*line).or_default().push(index);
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
        let mut besti = alo;
        let mut bestj = blo;
        let mut bestsize = 0usize;
        let mut j2len: HashMap<usize, usize> = HashMap::new();

        for i in alo..ahi {
            let mut newj2len: HashMap<usize, usize> = HashMap::new();
            if let Some(indices) = self.b2j.get(self.a[i]) {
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
                    newj2len.insert(j, size);
                    if size > bestsize {
                        besti = i + 1 - size;
                        bestj = j + 1 - size;
                        bestsize = size;
                    }
                }
            }
            j2len = newj2len;
        }

        // isjunk is None in legacy get_diff, so the junk extension loops are
        // no-ops; popular elements are not junk and still extend matches.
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

    fn opcodes(&self) -> Vec<DiffOpcode> {
        let mut i = 0usize;
        let mut j = 0usize;
        let mut answer = Vec::new();
        for (ai, bj, size) in self.matching_blocks() {
            let tag = if i < ai && j < bj {
                Some(DiffTag::Replace)
            } else if i < ai {
                Some(DiffTag::Delete)
            } else if j < bj {
                Some(DiffTag::Insert)
            } else {
                None
            };
            if let Some(tag) = tag {
                answer.push(DiffOpcode {
                    tag,
                    a_start: i,
                    a_end: ai,
                    b_start: j,
                    b_end: bj,
                });
            }
            i = ai + size;
            j = bj + size;
            if size > 0 {
                answer.push(DiffOpcode {
                    tag: DiffTag::Equal,
                    a_start: ai,
                    a_end: i,
                    b_start: bj,
                    b_end: j,
                });
            }
        }
        answer
    }
}

/// Compute line-level opcodes equivalent to
/// `difflib.SequenceMatcher(None, left, right).get_opcodes()`.
pub fn sequence_opcodes<S: AsRef<str>>(left: &[S], right: &[S]) -> Vec<DiffOpcode> {
    let a: Vec<&str> = left.iter().map(AsRef::as_ref).collect();
    let b: Vec<&str> = right.iter().map(AsRef::as_ref).collect();
    SequenceMatcher::new(&a, &b).opcodes()
}

/// Line-level opcodes for two strings split by literal `\n`.
pub fn get_opcodes(string1: &str, string2: &str) -> Vec<DiffOpcode> {
    let left = split_lines(string1);
    let right = split_lines(string2);
    SequenceMatcher::new(&left, &right).opcodes()
}

/// Legacy `get_diff(string1, string2, diff_count)`.
///
/// Returns `(html, next_diff_count)`. Every `insert`, `delete` and `replace`
/// opcode consumes one change anchor id (`change_<n>`) and increments the
/// counter once per opcode block.
pub fn get_diff(string1: &str, string2: &str, diff_count: usize) -> (String, usize) {
    let left = split_lines(string1);
    let right = split_lines(string2);
    let matcher = SequenceMatcher::new(&left, &right);
    let mut count = diff_count;
    let mut flattened: Vec<String> = Vec::new();

    for opcode in matcher.opcodes() {
        match opcode.tag {
            DiffTag::Equal => {
                flattened.extend(
                    right[opcode.b_start..opcode.b_end]
                        .iter()
                        .map(|line| (*line).to_owned()),
                );
            }
            DiffTag::Insert => {
                flattened.push(format!("<div id='change_{count}' class='diff-ins'><ins>"));
                flattened.extend(
                    right[opcode.b_start..opcode.b_end]
                        .iter()
                        .map(|line| (*line).to_owned()),
                );
                flattened.push("</ins></div>".to_owned());
                count += 1;
            }
            DiffTag::Delete => {
                flattened.push(format!("<div id='change_{count}' class='diff-del'><del>"));
                flattened.extend(
                    left[opcode.a_start..opcode.a_end]
                        .iter()
                        .map(|line| (*line).to_owned()),
                );
                flattened.push("</del></div>".to_owned());
                count += 1;
            }
            DiffTag::Replace => {
                flattened.push(format!("<div id='change_{count}' class='diff'>"));
                flattened.extend(
                    right[opcode.b_start..opcode.b_end]
                        .iter()
                        .map(|line| (*line).to_owned()),
                );
                flattened.push("</div>".to_owned());
                count += 1;
            }
        }
    }

    (flattened.join("\n"), count)
}

/// Alias for [`get_diff`] returning the HTML and next change index.
pub fn diff_html(string1: &str, string2: &str, diff_count: usize) -> (String, usize) {
    get_diff(string1, string2, diff_count)
}

fn pair_indices_by_rank<T, F>(
    left: &[T],
    right: &[T],
    rank: F,
) -> Vec<(Option<usize>, Option<usize>)>
where
    F: Fn(&T, &T) -> Option<u8>,
{
    let mut unmatched: Vec<usize> = (0..right.len()).collect();
    let mut pairs = Vec::with_capacity(left.len() + right.len());

    for (left_index, left_test) in left.iter().enumerate() {
        let mut best_position: Option<usize> = None;
        let mut best_rank: i16 = -1;
        for (position, &right_index) in unmatched.iter().enumerate() {
            if let Some(rank) = rank(left_test, &right[right_index]) {
                let rank = i16::from(rank);
                if rank > best_rank {
                    best_rank = rank;
                    best_position = Some(position);
                }
            }
        }
        if let Some(position) = best_position {
            let right_index = unmatched.remove(position);
            pairs.push((Some(left_index), Some(right_index)));
        } else {
            pairs.push((Some(left_index), None));
        }
    }

    pairs.extend(
        unmatched
            .into_iter()
            .map(|right_index| (None, Some(right_index))),
    );
    pairs
}

/// Legacy `_pair_tests`: greedy one-to-one pairing by [`match_rank`].
///
/// Left order is preserved; unmatched right tests are appended in their input
/// order. Ties keep the first unmatched right test in order.
pub fn pair_tests(
    tests1: &[ScasTest],
    tests2: &[ScasTest],
) -> Vec<(Option<ScasTest>, Option<ScasTest>)> {
    pair_indices_by_rank(tests1, tests2, match_rank)
        .into_iter()
        .map(|(left, right)| {
            (
                left.map(|index| tests1[index].clone()),
                right.map(|index| tests2[index].clone()),
            )
        })
        .collect()
}

fn add_anchors(anchors: &mut Vec<CompareAnchor>, start: usize, end: usize, label: &str) {
    for index in start..end {
        anchors.push(CompareAnchor {
            index,
            id: format!("change_{index}"),
            label: label.to_owned(),
        });
    }
}

/// Compare two already loaded editions using no AIS attachments.
pub fn compare_editions(
    left: &EditionDetail,
    right: &EditionDetail,
    options: CompareOptions,
) -> CompareResult {
    let empty = BTreeMap::new();
    compare_editions_with_ais(left, right, &empty, &empty, options)
}

/// Compare two already loaded editions with per-test AIS attachment maps.
///
/// The maps are keyed by `test_id` and normally come from
/// [`crate::ais::attach_refinements_to_tests`]. Tests missing from a map have
/// no refinements.
pub fn compare_editions_with_ais(
    left: &EditionDetail,
    right: &EditionDetail,
    left_ais: &BTreeMap<String, Vec<AttachedAisRefinement>>,
    right_ais: &BTreeMap<String, Vec<AttachedAisRefinement>>,
    options: CompareOptions,
) -> CompareResult {
    let left_tests: Vec<ComparedTest> = left
        .tests
        .iter()
        .map(|test| {
            let refinements = left_ais.get(&test.test_id).cloned().unwrap_or_default();
            ComparedTest::from_rendered(test, refinements)
        })
        .collect();
    let right_tests: Vec<ComparedTest> = right
        .tests
        .iter()
        .map(|test| {
            let refinements = right_ais.get(&test.test_id).cloned().unwrap_or_default();
            ComparedTest::from_rendered(test, refinements)
        })
        .collect();

    let paired_indices =
        pair_indices_by_rank(&left_tests, &right_tests, |a, b| match_rank(&a.raw, &b.raw));

    let left_version = left.doc.version_string();
    let right_version = right.doc.version_string();
    let mut diff_count = 0usize;
    let mut anchors: Vec<CompareAnchor> = Vec::new();
    let mut summary = CompareSummary::default();
    let mut raw_pairs: Vec<ComparedPair> = Vec::with_capacity(paired_indices.len());

    for (left_index, right_index) in paired_indices {
        match (left_index, right_index) {
            (Some(li), Some(ri)) => {
                let left_test = left_tests[li].clone();
                let mut right_test = right_tests[ri].clone();

                let changed_fields: Vec<String> = DIFF_FIELDS
                    .iter()
                    .filter_map(|field| {
                        let left_value = left_test.field(field)?;
                        let right_value = right_test.field(field)?;
                        (left_value != right_value)
                            .then(|| field_label(field).unwrap_or(field).to_owned())
                    })
                    .collect();

                let status = if left_test.test_id != right_test.test_id {
                    summary.changed += 1;
                    for field in DIFF_FIELDS {
                        let left_value = left_test.field(field).unwrap_or_default().to_owned();
                        let right_value = right_test.field(field).unwrap_or_default().to_owned();
                        let before = diff_count;
                        let (value, next_count) = get_diff(&left_value, &right_value, diff_count);
                        if field == "section_nr" {
                            right_test.section_nr_display = value;
                        } else {
                            right_test.set_diff_field(field, value);
                        }
                        if next_count > before {
                            let label = format!(
                                "{} {}: {}",
                                left_test.section_nr,
                                left_test.section_title,
                                field_label(field).unwrap_or(field)
                            );
                            add_anchors(&mut anchors, before, next_count, &label);
                        }
                        diff_count = next_count;
                    }
                    PairStatus::Changed
                } else {
                    summary.unchanged += 1;
                    PairStatus::Unchanged
                };

                raw_pairs.push(ComparedPair {
                    status,
                    left: left_test,
                    right: right_test,
                    changed_fields,
                });
            }
            (Some(li), None) => {
                summary.removed += 1;
                let mut left_test = left_tests[li].clone();
                let title = left_test.section_title.clone();
                left_test.section_title =
                    format!("<div id='change_{diff_count}' class='diff-del'>{title}</div>");
                let label = format!("{} {title}: only in {left_version}", left_test.section_nr);
                add_anchors(&mut anchors, diff_count, diff_count + 1, &label);
                diff_count += 1;
                let right_test =
                    ComparedTest::empty(left_test.section_nr.clone(), MISSING_TEST_WARNING);
                raw_pairs.push(ComparedPair {
                    status: PairStatus::Removed,
                    left: left_test,
                    right: right_test,
                    changed_fields: Vec::new(),
                });
            }
            (None, Some(ri)) => {
                summary.added += 1;
                let mut right_test = right_tests[ri].clone();
                let title = right_test.section_title.clone();
                right_test.section_title =
                    format!("<div id='change_{diff_count}' class='diff-ins'>{title}</div>");
                let label = format!("{} {title}: only in {right_version}", right_test.section_nr);
                add_anchors(&mut anchors, diff_count, diff_count + 1, &label);
                diff_count += 1;
                let left_test =
                    ComparedTest::empty(right_test.section_nr.clone(), MISSING_TEST_WARNING);
                raw_pairs.push(ComparedPair {
                    status: PairStatus::Added,
                    left: left_test,
                    right: right_test,
                    changed_fields: Vec::new(),
                });
            }
            (None, None) => {}
        }
    }

    raw_pairs.sort_by(|left_pair, right_pair| {
        left_pair.right.section_nr.cmp(&right_pair.right.section_nr)
    });

    let changed_pairs: Vec<ComparedPair> = raw_pairs
        .iter()
        .filter(|pair| pair.status != PairStatus::Unchanged)
        .cloned()
        .collect();

    let mut visible_pairs = if options.only_changed {
        changed_pairs.clone()
    } else {
        raw_pairs.clone()
    };
    if options.ais_only {
        visible_pairs.retain(ComparedPair::has_ais);
    }

    CompareResult {
        left_doc: left.clone(),
        right_doc: right.clone(),
        options,
        summary,
        pairs: raw_pairs,
        changed_pairs,
        visible_pairs,
        anchors,
        diff_count,
    }
}

/// Compare two editions of one document family from the SCAS database using
/// the default Specs base URL.
///
/// Returns `Ok(None)` when either `doc_id` is missing or does not belong to
/// `doc_number`, matching the legacy route's 404 check. Comparing a document
/// with itself is allowed and yields only unchanged pairs.
pub fn compare_docs(
    db: &ScasDb,
    doc_number: &str,
    doc_id_left: &str,
    doc_id_right: &str,
    options: CompareOptions,
) -> Result<Option<CompareResult>, ScasError> {
    compare_docs_with_specs_base(
        db,
        doc_number,
        doc_id_left,
        doc_id_right,
        options,
        DEFAULT_SPECS_BASE_URL,
    )
}

/// Configurable-Specs-base variant of [`compare_docs`].
pub fn compare_docs_with_specs_base(
    db: &ScasDb,
    doc_number: &str,
    doc_id_left: &str,
    doc_id_right: &str,
    options: CompareOptions,
    specs_base: &str,
) -> Result<Option<CompareResult>, ScasError> {
    let Some(left) = load_edition_for_doc_with_specs_base(db, doc_number, doc_id_left, specs_base)?
    else {
        return Ok(None);
    };
    let Some(right) =
        load_edition_for_doc_with_specs_base(db, doc_number, doc_id_right, specs_base)?
    else {
        return Ok(None);
    };

    let left_raw: Vec<ScasTest> = left.tests.iter().map(|test| test.raw.clone()).collect();
    let right_raw: Vec<ScasTest> = right.tests.iter().map(|test| test.raw.clone()).collect();
    let left_ais = attach_refinements_to_tests(&left_raw, doc_number, db)?;
    let right_ais = attach_refinements_to_tests(&right_raw, doc_number, db)?;

    Ok(Some(compare_editions_with_ais(
        &left, &right, &left_ais, &right_ais, options,
    )))
}
