#![forbid(unsafe_code)]
//! SCAS role: ingestion, document IR adapters, schema/query/diff, ETSI/AIS/NESAS.

pub mod db;
pub mod helpers;
pub mod matrix;
pub mod model;
pub mod status;

pub use db::{Capabilities, ScasDb, ScasError};
pub use helpers::{
    doc_number_key, normalize_match, occurrence_matches, parse_section_nr, release_column,
    release_column_label, sanitize_attachment_filename, section_matches, spec_number_display,
    version_display, version_string,
};
pub use matrix::{
    family_detail, release_matrix, FamilyDetail, FamilyEdition, MatrixCell, MatrixFamily,
    ReleaseColumn, ReleaseMatrix,
};
pub use model::{AisDoc, AisField, AisLink, AisRefinement, AisSpan, Doc, DocFamily, ScasTest};
pub use status::{status_snapshot, ScasCounts, StatusSnapshot};
