//! SCAS viewer read models: release matrix, document families and editions.
//!
//! The grouping, ordering, filtering and AIS badge rules mirror the legacy
//! `scas_browser` `_document_index`, `_family_index`, `_release_column` and
//! `/<doc_num>` routes:
//!
//! - Release columns hold releases `>= 17` individually; every other value
//!   (including `NULL`, `0` and old 1/4/5/16 releases) collapses into `Other`
//!   (`key = 0`), which is displayed last.
//! - The `q` filter is applied to documents before grouping, so columns only
//!   contain releases still present in the filtered result.
//! - Families are keyed by exact `doc_number`; the `nf_name` is taken from the
//!   first document (`doc_id` order) in the family.
//! - Matrix cells keep the lexicographically last `doc_id` as latest and count
//!   all documents in that cell.
//! - AIS badge ids come from the latest AIS version only and match document
//!   numbers with dots/whitespace stripped.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::db::{ScasDb, ScasError};
use crate::helpers::{doc_number_key, release_column_label, spec_number_display};

/// A release column shown in the document matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseColumn {
    /// Release column key (`0` for the trailing `Other` column).
    pub key: u32,
    /// Legacy display label: `Rel 17` or `Other`.
    pub label: String,
}

/// The latest edition and edition count for one family in one release column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixCell {
    /// Lexicographically last `doc_id` in this release cell.
    pub latest_doc_id: String,
    /// Legacy version display (`"{release}.{mid_v}.{min_v}"`) of the latest
    /// edition.
    pub latest_version: String,
    /// Raw release value of the latest edition.
    pub latest_release: Option<i64>,
    /// Number of documents in this release cell.
    pub count: usize,
    /// AIS refinement ids for the family from the latest AIS version, ordered
    /// by `refinement_id`. Mirrors the family-level list so templates can
    /// render the badge from either level.
    pub ais_badge_ids: Vec<String>,
}

/// One document family (all editions sharing an exact `doc_number`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixFamily {
    pub doc_number: String,
    pub nf_name: String,
    /// Display form of `doc_number` (`33.511` for `33511`).
    pub display_number: String,
    /// AIS refinement ids for this family from the latest AIS version, ordered
    /// by `refinement_id`.
    pub ais_badge_ids: Vec<String>,
    /// Present release cells keyed by [`crate::helpers::release_column`].
    pub release_cells: BTreeMap<u32, MatrixCell>,
}

impl MatrixFamily {
    /// Alias for [`MatrixFamily::release_cells`].
    pub fn cell_releases(&self) -> &BTreeMap<u32, MatrixCell> {
        &self.release_cells
    }
}

/// Release matrix home-page read model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseMatrix {
    /// Present release columns in display order: ascending releases with
    /// `Other` (`0`) last.
    pub columns: Vec<ReleaseColumn>,
    /// Families ordered by `(doc_number, nf_name)` case-insensitively.
    pub families: Vec<MatrixFamily>,
}

impl ReleaseMatrix {
    /// Alias for [`ReleaseMatrix::families`] for row-oriented consumers.
    pub fn rows(&self) -> &[MatrixFamily] {
        &self.families
    }

    /// Look up a family by its exact `doc_number`.
    pub fn family(&self, doc_number: &str) -> Option<&MatrixFamily> {
        self.families
            .iter()
            .find(|family| family.doc_number == doc_number)
    }
}

/// One edition row on a document-family page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyEdition {
    pub doc_id: String,
    pub nf_name: String,
    /// Raw release value from the `doc` row.
    pub release: Option<i64>,
    /// Matrix/edition column key (`0` for `Other`).
    pub release_key: u32,
    /// Legacy display label for [`FamilyEdition::release_key`].
    pub release_label: String,
    /// Legacy version display (`"{release}.{mid_v}.{min_v}"`).
    pub version: String,
    /// Number of linked tests (zero when the edition has none).
    pub test_count: usize,
    /// AIS refinement ids for this family from the latest AIS version.
    pub ais_badge_ids: Vec<String>,
}

/// Document-family page read model for an exact `doc_number`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyDetail {
    pub doc_number: String,
    pub nf_name: String,
    pub display_number: String,
    /// Editions ordered by release column (ascending, `Other` last) and then
    /// lexicographic `doc_id`, matching the legacy document page.
    pub editions: Vec<FamilyEdition>,
}

impl ScasDb {
    /// Build the release matrix, optionally filtering by `q`.
    pub fn release_matrix(&self, q: Option<&str>) -> Result<ReleaseMatrix, ScasError> {
        release_matrix(self, q)
    }

    /// Build the document-family page model for an exact `doc_number`.
    pub fn family_detail(&self, doc_number: &str) -> Result<Option<FamilyDetail>, ScasError> {
        family_detail(self, doc_number)
    }
}

/// Build the SCAS release matrix, optionally filtering by `q`.
///
/// `q` is trimmed and matched as a case-insensitive substring against each
/// document's `nf_name` and `doc_number`, matching legacy
/// `_document_index(con, q)`. Filtering happens before family grouping, AIS
/// badge lookup and column discovery.
pub fn release_matrix(db: &ScasDb, q: Option<&str>) -> Result<ReleaseMatrix, ScasError> {
    let mut documents = db.documents()?;
    let needle = casefold(q.unwrap_or("").trim());
    if !needle.is_empty() {
        documents.retain(|document| {
            casefold(document.nf_name()).contains(&needle)
                || casefold(document.doc_number()).contains(&needle)
        });
    }
    // Legacy `_load_documents` and `_family_index` both order by `doc_id`.
    documents.sort_by(|a, b| a.doc_id().cmp(b.doc_id()));

    let badges_by_doc = ais_badges_by_doc(db)?;

    let mut families: Vec<MatrixFamily> = Vec::new();
    let mut family_index: HashMap<String, usize> = HashMap::new();
    let mut column_keys: BTreeSet<u32> = BTreeSet::new();

    for document in &documents {
        let doc_number = document.doc_number().to_owned();
        let column_key = document.release_column();
        column_keys.insert(column_key);

        let index = match family_index.get(&doc_number) {
            Some(index) => *index,
            None => {
                let family = MatrixFamily {
                    nf_name: document.nf_name().to_owned(),
                    display_number: spec_number_display(&doc_number),
                    ais_badge_ids: badges_by_doc
                        .get(&doc_number_key(&doc_number))
                        .cloned()
                        .unwrap_or_default(),
                    release_cells: BTreeMap::new(),
                    doc_number,
                };
                let index = families.len();
                families.push(family);
                family_index.insert(families[index].doc_number.clone(), index);
                index
            }
        };

        let family = &mut families[index];
        let family_badges = family.ais_badge_ids.clone();
        let doc_id = document.doc_id().to_owned();
        let edition = CellEdition {
            doc_id,
            version: document.version_string(),
            release: document.release,
        };

        match family.release_cells.get_mut(&column_key) {
            Some(cell) => {
                cell.count += 1;
                if edition.doc_id >= cell.latest_doc_id {
                    cell.latest_doc_id = edition.doc_id;
                    cell.latest_version = edition.version;
                    cell.latest_release = edition.release;
                }
            }
            None => {
                family.release_cells.insert(
                    column_key,
                    MatrixCell {
                        latest_doc_id: edition.doc_id,
                        latest_version: edition.version,
                        latest_release: edition.release,
                        count: 1,
                        ais_badge_ids: family_badges,
                    },
                );
            }
        }
    }

    // Stable sort preserves legacy insertion order when casefolded keys tie.
    families.sort_by(|a, b| {
        casefold(&a.doc_number)
            .cmp(&casefold(&b.doc_number))
            .then_with(|| casefold(&a.nf_name).cmp(&casefold(&b.nf_name)))
    });

    let columns = ordered_columns(column_keys)
        .into_iter()
        .map(|key| ReleaseColumn {
            key,
            label: release_column_label(key),
        })
        .collect();

    Ok(ReleaseMatrix { columns, families })
}

/// Build the document-family page model for an exact `doc_number`.
///
/// Returns `Ok(None)` when no documents carry exactly `doc_number`.
pub fn family_detail(db: &ScasDb, doc_number: &str) -> Result<Option<FamilyDetail>, ScasError> {
    let mut documents = db.documents_by_number(doc_number)?;
    if documents.is_empty() {
        return Ok(None);
    }
    documents.sort_by(|a, b| a.doc_id().cmp(b.doc_id()));

    let test_counts = db.test_count_by_doc()?;
    let badges_by_doc = ais_badges_by_doc(db)?;
    let badges = badges_by_doc
        .get(&doc_number_key(doc_number))
        .cloned()
        .unwrap_or_default();

    let first = &documents[0];
    let family_doc_number = first.doc_number().to_owned();
    let nf_name = first.nf_name().to_owned();

    let mut by_release: BTreeMap<u32, Vec<FamilyEdition>> = BTreeMap::new();
    for document in documents {
        let release_key = document.release_column();
        let doc_id = document.doc_id().to_owned();
        let test_count = test_counts.get(&doc_id).copied().unwrap_or(0);
        by_release
            .entry(release_key)
            .or_default()
            .push(FamilyEdition {
                nf_name: document.nf_name().to_owned(),
                release: document.release,
                release_key,
                release_label: release_column_label(release_key),
                version: document.version_string(),
                test_count,
                ais_badge_ids: badges.clone(),
                doc_id,
            });
    }

    let mut editions = Vec::new();
    for key in ordered_columns(by_release.keys().copied().collect()) {
        if let Some(mut section) = by_release.remove(&key) {
            section.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
            editions.extend(section);
        }
    }

    Ok(Some(FamilyDetail {
        display_number: spec_number_display(&family_doc_number),
        doc_number: family_doc_number,
        nf_name,
        editions,
    }))
}

struct CellEdition {
    doc_id: String,
    version: String,
    release: Option<i64>,
}

/// Map dot/whitespace-stripped document number to refinement ids from the
/// latest AIS version, each list ordered by `refinement_id`.
fn ais_badges_by_doc(db: &ScasDb) -> Result<BTreeMap<String, Vec<String>>, ScasError> {
    let mut by_doc: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for refinement in db.ais_refinements(None)? {
        by_doc
            .entry(doc_number_key(refinement.doc_number()))
            .or_default()
            .push(refinement.refinement_id().to_owned());
    }
    for ids in by_doc.values_mut() {
        ids.sort();
    }
    Ok(by_doc)
}

/// Legacy column order: ascending release keys with `Other` (`0`) last.
fn ordered_columns(keys: BTreeSet<u32>) -> Vec<u32> {
    let mut keys: Vec<u32> = keys.into_iter().collect();
    keys.sort_by_key(|key| (*key == 0, *key));
    keys
}

/// Close approximation of Python `str.casefold()` preserving whitespace.
///
/// This mirrors [`crate::helpers::normalize_match`]'s Unicode lowering without
/// stripping whitespace (the legacy document filter and family sort keep
/// internal whitespace).
fn casefold(value: &str) -> String {
    value.chars().flat_map(char::to_lowercase).collect()
}
