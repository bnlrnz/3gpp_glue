//! SCAS edition/test read models, test matching and version chains.
//!
//! Legacy semantics ported from `scas_browser.py`:
//!
//! - [`match_rank`] mirrors `_match_rank`: test names are strongest (rank 4,
//!   all-or-nothing when both sides have a name); otherwise normalized section
//!   titles rank 3/2 depending on raw section-number equality; raw exact
//!   section numbers are the last resort (rank 1).
//! - Version chains mirror `_build_version_chain`: for every candidate test in
//!   the same `doc_number` family keep the best-ranked candidate per `doc_id`
//!   (first tie wins), force-include the currently rendered document with rank
//!   `10^9`, sort by `doc_id`, and group consecutive entries sharing the same
//!   matched `test_id` into numbered groups.
//! - Edition tests keep the raw [`ScasTest`] model next to
//!   [`RenderedFields`]. Raw/model rows use the DB column name `evidence_form`;
//!   rendered and compare-facing fields use the legacy browser name
//!   `evidence_for`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::db::{ScasDb, ScasError};
use crate::helpers::normalize_match;
use crate::model::{Doc, ScasTest};
use crate::render::{render_markdown_with_base, specs_search_link, DEFAULT_SPECS_BASE_URL};

/// Rank assigned to the document currently being rendered (`10**9` legacy).
pub const CURRENT_TEST_RANK: u32 = 1_000_000_000;

/// Rank two tests for cross-edition identity, matching legacy `_match_rank`.
///
/// Rules, in order:
///
/// 1. If both normalized (whitespace removed, lowercased) test names are
///    non-empty, return `Some(4)` when equal, otherwise `None`. A present but
///    different test name blocks all weaker fallbacks.
/// 2. If both normalized section titles are non-empty and equal, return
///    `Some(3)` when the raw section numbers are non-empty and identical,
///    otherwise `Some(2)`.
/// 3. If the raw section numbers are non-empty and identical, return `Some(1)`.
/// 4. Otherwise return `None`.
///
/// Section-number equality intentionally uses the raw strings (no whitespace
/// or case normalization), exactly like legacy `_match_rank`.
pub fn match_rank(test_a: &ScasTest, test_b: &ScasTest) -> Option<u8> {
    rank_fields(
        test_a.test_name.as_deref(),
        test_b.test_name.as_deref(),
        test_a.section_nr.as_deref(),
        test_b.section_nr.as_deref(),
        test_a.section_title.as_deref(),
        test_b.section_title.as_deref(),
    )
}

fn rank_fields(
    name_a: Option<&str>,
    name_b: Option<&str>,
    section_nr_a: Option<&str>,
    section_nr_b: Option<&str>,
    section_title_a: Option<&str>,
    section_title_b: Option<&str>,
) -> Option<u8> {
    let name_a = normalize_match(name_a.unwrap_or(""));
    let name_b = normalize_match(name_b.unwrap_or(""));

    if !name_a.is_empty() && !name_b.is_empty() {
        return (name_a == name_b).then_some(4);
    }

    let section_equal = matches!(
        (section_nr_a, section_nr_b),
        (Some(left), Some(right)) if !left.is_empty() && left == right
    );

    let title_a = normalize_match(section_title_a.unwrap_or(""));
    let title_b = normalize_match(section_title_b.unwrap_or(""));

    if !title_a.is_empty() && title_a == title_b {
        return Some(if section_equal { 3 } else { 2 });
    }
    if section_equal {
        return Some(1);
    }
    None
}

/// Minimal test identity row used by version-chain matching.
///
/// Mirrors legacy `FamilyTest(doc_id, test_id, section_nr, section_title,
/// test_name)` loaded across every edition of one document family. Raw
/// database values are kept as `Option<String>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyTest {
    pub doc_id: String,
    pub test_id: String,
    pub section_nr: Option<String>,
    pub section_title: Option<String>,
    pub test_name: Option<String>,
}

impl FamilyTest {
    /// Rank this family candidate against a raw test using [`match_rank`]'s
    /// field rules.
    pub fn match_rank(&self, test: &ScasTest) -> Option<u8> {
        rank_fields(
            test.test_name.as_deref(),
            self.test_name.as_deref(),
            test.section_nr.as_deref(),
            self.section_nr.as_deref(),
            test.section_title.as_deref(),
            self.section_title.as_deref(),
        )
    }
}

/// One selected document in a test's version chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionChainEntry {
    pub doc_id: String,
    /// Matched test id in this edition (the rendered test's own id for the
    /// current edition).
    pub test_id: String,
    /// Match rank (`4/3/2/1`, or [`CURRENT_TEST_RANK`] for the current doc).
    pub rank: u32,
    /// True for the edition currently being rendered.
    pub is_current: bool,
}

/// Consecutive run of selected editions sharing one matched `test_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionChainGroup {
    /// Zero-based group number, matching the legacy `same_version_docs` key.
    pub group: usize,
    pub test_id: String,
    /// Edition `doc_id`s in lexicographic order.
    pub doc_ids: Vec<String>,
}

/// Version history for one test, matching legacy `same_version_docs`.
///
/// `entries` is sorted lexicographically by `doc_id` and always contains the
/// current document. `groups` is the consecutive same-`test_id` grouping of
/// those entries with zero-based group numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionChain {
    pub entries: Vec<VersionChainEntry>,
    pub groups: Vec<VersionChainGroup>,
}

impl VersionChain {
    /// All selected edition `doc_id`s in chain order.
    pub fn doc_ids(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.doc_id.as_str())
            .collect()
    }

    /// The forced current-document entry.
    pub fn current(&self) -> Option<&VersionChainEntry> {
        self.entries.iter().find(|entry| entry.is_current)
    }

    /// Legacy `same_version_docs` map shape (`group -> doc_ids`).
    pub fn same_version_docs(&self) -> BTreeMap<usize, Vec<String>> {
        self.groups
            .iter()
            .map(|group| (group.group, group.doc_ids.clone()))
            .collect()
    }
}

/// Rendered Markdown/HTML field values for one test.
///
/// Field names follow the legacy browser/compare model: the raw database
/// `evidence_form` column is exposed as `evidence_for`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedFields {
    pub threat_refs: String,
    pub req_name: String,
    pub req_ref: String,
    pub req_desc: String,
    pub purpose: String,
    pub pre_conditions: String,
    pub exec_steps: String,
    pub exp_results: String,
    pub evidence_for: String,
}

impl RenderedFields {
    /// Render every legacy [`crate::render::MARKDOWN_FIELDS`] value from a raw
    /// test (mapping raw `evidence_form` to `evidence_for`).
    pub fn from_raw(raw: &ScasTest, specs_base: &str) -> Self {
        Self {
            threat_refs: render_markdown_with_base(
                raw.threat_refs.as_deref().unwrap_or(""),
                specs_base,
            ),
            req_name: render_markdown_with_base(raw.req_name.as_deref().unwrap_or(""), specs_base),
            req_ref: render_markdown_with_base(raw.req_ref.as_deref().unwrap_or(""), specs_base),
            req_desc: render_markdown_with_base(raw.req_desc.as_deref().unwrap_or(""), specs_base),
            purpose: render_markdown_with_base(raw.purpose.as_deref().unwrap_or(""), specs_base),
            pre_conditions: render_markdown_with_base(
                raw.pre_conditions.as_deref().unwrap_or(""),
                specs_base,
            ),
            exec_steps: render_markdown_with_base(
                raw.exec_steps.as_deref().unwrap_or(""),
                specs_base,
            ),
            exp_results: render_markdown_with_base(
                raw.exp_results.as_deref().unwrap_or(""),
                specs_base,
            ),
            evidence_for: render_markdown_with_base(
                raw.evidence_form.as_deref().unwrap_or(""),
                specs_base,
            ),
        }
    }

    /// Look up a rendered field by its browser/compare field name.
    ///
    /// Only `evidence_for` is accepted for the evidence field; the raw
    /// database name `evidence_form` is intentionally not an alias here.
    pub fn get(&self, field: &str) -> Option<&str> {
        match field {
            "threat_refs" => Some(&self.threat_refs),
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

/// One test on an edition page: raw DB fields, rendered fields and version
/// chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedTest {
    /// Raw test id (also present in `raw.test_id`).
    pub test_id: String,
    /// Unmodified raw `test` row, including `evidence_form`.
    pub raw: ScasTest,
    /// Markdown/HTML rendered UI fields (with `evidence_for`).
    pub rendered: RenderedFields,
    /// Version history across the document family.
    pub version_chain: VersionChain,
}

impl RenderedTest {
    /// Legacy `same_version_docs` map shape for templates.
    pub fn same_version_docs(&self) -> BTreeMap<usize, Vec<String>> {
        self.version_chain.same_version_docs()
    }

    /// Raw section number (test page anchor and sort key).
    pub fn section_nr(&self) -> &str {
        self.raw.section_nr()
    }

    /// Raw section title.
    pub fn section_title(&self) -> &str {
        self.raw.section_title.as_deref().unwrap_or("")
    }

    /// Raw test name.
    pub fn test_name(&self) -> &str {
        self.raw.test_name()
    }
}

/// Edition/test-page read model for one `doc_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditionDetail {
    /// The requested edition's `doc` row.
    pub doc: Doc,
    /// Every document in the same `doc_number` family, ordered by `doc_id`
    /// (includes the current edition). A document whose DB `doc_number` is
    /// NULL has no family query and yields only itself.
    pub family: Vec<Doc>,
    /// Specs "PDFs" link for `doc.doc_number` when the Specs base is
    /// non-empty, using the legacy `{base}?search_input={doc_number}` form.
    pub specs_search_link: Option<String>,
    /// Tests linked to this edition, ordered by `section_nr` then `test_id`
    /// (existing [`ScasDb::tests_for_doc`] order), with rendered fields and
    /// version chains attached.
    pub tests: Vec<RenderedTest>,
}

impl EditionDetail {
    /// Raw edition id (`doc_id`).
    pub fn doc_id(&self) -> &str {
        self.doc.doc_id()
    }

    /// Raw document number (`doc_number`, for example `33511`).
    pub fn doc_number(&self) -> &str {
        self.doc.doc_number()
    }

    /// Display document number (`33.511` for `33511`).
    pub fn display_number(&self) -> String {
        self.doc.doc_number_display()
    }

    /// Network-function name.
    pub fn nf_name(&self) -> &str {
        self.doc.nf_name()
    }

    /// Legacy version display (`"{release}.{mid_v}.{min_v}"`).
    pub fn version(&self) -> String {
        self.doc.version_string()
    }

    /// Number of tests in this edition.
    pub fn test_count(&self) -> usize {
        self.tests.len()
    }
}

impl ScasDb {
    /// Load an edition page model using the default Specs base URL.
    pub fn edition(&self, doc_id: &str) -> Result<Option<EditionDetail>, ScasError> {
        load_edition(self, doc_id)
    }

    /// Load an edition page model with an explicit Specs base URL.
    pub fn edition_with_specs_base(
        &self,
        doc_id: &str,
        specs_base: &str,
    ) -> Result<Option<EditionDetail>, ScasError> {
        load_edition_with_specs_base(self, doc_id, specs_base)
    }

    /// Load an edition page model validating the route `doc_number`.
    pub fn edition_for_doc(
        &self,
        doc_number: &str,
        doc_id: &str,
    ) -> Result<Option<EditionDetail>, ScasError> {
        load_edition_for_doc(self, doc_number, doc_id)
    }

    /// Load an edition page model validating the route `doc_number`, with an
    /// explicit Specs base URL.
    pub fn edition_for_doc_with_specs_base(
        &self,
        doc_number: &str,
        doc_id: &str,
        specs_base: &str,
    ) -> Result<Option<EditionDetail>, ScasError> {
        load_edition_for_doc_with_specs_base(self, doc_number, doc_id, specs_base)
    }
}

/// Load family test identities for an exact `doc_number`, ordered by `doc_id`
/// and then [`ScasDb::tests_for_doc`] order (`section_nr`, `test_id`).
pub fn family_tests_for_doc_number(
    db: &ScasDb,
    doc_number: &str,
) -> Result<Vec<FamilyTest>, ScasError> {
    let documents = db.documents_by_number(doc_number)?;
    family_tests_from_docs(db, &documents)
}

fn family_tests_from_docs(db: &ScasDb, documents: &[Doc]) -> Result<Vec<FamilyTest>, ScasError> {
    let mut family = Vec::new();
    for document in documents {
        let doc_id = document.doc_id().to_owned();
        for test in db.tests_for_doc(&doc_id)? {
            let test_id = test.test_id().to_owned();
            family.push(FamilyTest {
                doc_id: doc_id.clone(),
                test_id,
                section_nr: test.section_nr,
                section_title: test.section_title,
                test_name: test.test_name,
            });
        }
    }
    Ok(family)
}

/// Build a version chain for `test` against an already loaded family.
///
/// Implements legacy `_build_version_chain`: best rank per candidate `doc_id`
/// with first tie wins, forced current doc at rank [`CURRENT_TEST_RANK`],
/// lexicographic `doc_id` ordering, consecutive same-`test_id` groups numbered
/// from zero.
pub fn build_version_chain_from_family(
    test: &ScasTest,
    family: &[FamilyTest],
    doc_id: &str,
) -> VersionChain {
    let mut best_by_doc: BTreeMap<String, (u32, String)> = BTreeMap::new();
    for candidate in family {
        let Some(rank) = candidate.match_rank(test) else {
            continue;
        };
        let rank = u32::from(rank);
        match best_by_doc.get(&candidate.doc_id) {
            Some((current_rank, _)) if rank <= *current_rank => {}
            _ => {
                best_by_doc.insert(candidate.doc_id.clone(), (rank, candidate.test_id.clone()));
            }
        }
    }

    // Always include the edition currently being rendered, overriding any
    // candidate match previously recorded for the same doc_id.
    best_by_doc.insert(
        doc_id.to_owned(),
        (CURRENT_TEST_RANK, test.test_id().to_owned()),
    );

    let ordered: Vec<(String, (u32, String))> = best_by_doc.into_iter().collect();
    let entries: Vec<VersionChainEntry> = ordered
        .iter()
        .map(|(entry_doc_id, (rank, test_id))| VersionChainEntry {
            doc_id: entry_doc_id.clone(),
            test_id: test_id.clone(),
            rank: *rank,
            is_current: entry_doc_id == doc_id,
        })
        .collect();

    let mut groups: Vec<VersionChainGroup> = Vec::new();
    if let Some((first_doc_id, (_, first_test_id))) = ordered.first() {
        let mut current_test_id = first_test_id.clone();
        groups.push(VersionChainGroup {
            group: 0,
            test_id: current_test_id.clone(),
            doc_ids: vec![first_doc_id.clone()],
        });
        for (inner_doc_id, (_, inner_test_id)) in ordered.iter().skip(1) {
            if *inner_test_id == current_test_id {
                if let Some(last) = groups.last_mut() {
                    last.doc_ids.push(inner_doc_id.clone());
                }
            } else {
                current_test_id = inner_test_id.clone();
                let group = groups.len();
                groups.push(VersionChainGroup {
                    group,
                    test_id: current_test_id.clone(),
                    doc_ids: vec![inner_doc_id.clone()],
                });
            }
        }
    }

    VersionChain { entries, groups }
}

/// Build a version chain for `test` in `doc_id`, loading the document family
/// from the database once.
///
/// If `doc_id` has no `doc` row (or its `doc_number` is NULL) the chain still
/// includes the current test at rank [`CURRENT_TEST_RANK`].
pub fn build_version_chain(
    db: &ScasDb,
    test: &ScasTest,
    doc_id: &str,
) -> Result<VersionChain, ScasError> {
    let documents = match db.document(doc_id)? {
        Some(document) => match document.doc_number.as_deref() {
            Some(doc_number) => db.documents_by_number(doc_number)?,
            None => vec![document],
        },
        None => Vec::new(),
    };
    let family = family_tests_from_docs(db, &documents)?;
    Ok(build_version_chain_from_family(test, &family, doc_id))
}

/// Load an edition/test page model using the default Specs base URL.
///
/// Returns `Ok(None)` when `doc_id` does not exist.
pub fn load_edition(db: &ScasDb, doc_id: &str) -> Result<Option<EditionDetail>, ScasError> {
    load_edition_with_specs_base(db, doc_id, DEFAULT_SPECS_BASE_URL)
}

/// Load an edition/test page model with an explicit Specs base URL.
pub fn load_edition_with_specs_base(
    db: &ScasDb,
    doc_id: &str,
    specs_base: &str,
) -> Result<Option<EditionDetail>, ScasError> {
    let Some(document) = db.document(doc_id)? else {
        return Ok(None);
    };
    load_edition_from_doc(db, document, specs_base).map(Some)
}

/// Load an edition/test page model validating the route `doc_number`.
///
/// Mirrors legacy `_get_document(con, doc_id, doc_num)`: look up by `doc_id`,
/// then compare the raw `doc_number` value exactly. Missing document or a
/// mismatching (including NULL) `doc_number` returns `Ok(None)`.
pub fn load_edition_for_doc(
    db: &ScasDb,
    doc_number: &str,
    doc_id: &str,
) -> Result<Option<EditionDetail>, ScasError> {
    load_edition_for_doc_with_specs_base(db, doc_number, doc_id, DEFAULT_SPECS_BASE_URL)
}

/// Configurable-base variant of [`load_edition_for_doc`].
pub fn load_edition_for_doc_with_specs_base(
    db: &ScasDb,
    doc_number: &str,
    doc_id: &str,
    specs_base: &str,
) -> Result<Option<EditionDetail>, ScasError> {
    let Some(document) = db.document(doc_id)? else {
        return Ok(None);
    };
    if document.doc_number.as_deref() != Some(doc_number) {
        return Ok(None);
    }
    load_edition_from_doc(db, document, specs_base).map(Some)
}

fn load_edition_from_doc(
    db: &ScasDb,
    document: Doc,
    specs_base: &str,
) -> Result<EditionDetail, ScasError> {
    let doc_id = document.doc_id().to_owned();
    let family = match document.doc_number.as_deref() {
        Some(doc_number) => db.documents_by_number(doc_number)?,
        None => vec![document.clone()],
    };
    let family_tests = match document.doc_number.as_deref() {
        Some(_) => family_tests_from_docs(db, &family)?,
        None => Vec::new(),
    };

    let raw_tests = db.tests_for_doc(&doc_id)?;
    let mut tests = Vec::with_capacity(raw_tests.len());
    for raw in raw_tests {
        let rendered = RenderedFields::from_raw(&raw, specs_base);
        let version_chain = build_version_chain_from_family(&raw, &family_tests, &doc_id);
        tests.push(RenderedTest {
            test_id: raw.test_id().to_owned(),
            raw,
            rendered,
            version_chain,
        });
    }

    let specs_search_link = specs_search_link(specs_base, document.doc_number());
    Ok(EditionDetail {
        doc: document,
        family,
        specs_search_link,
        tests,
    })
}
