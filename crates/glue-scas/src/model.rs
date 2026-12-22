//! Canonical SCAS read models.
//!
//! All fields keep raw database values. Legacy SCAS tables are schemaless
//! (SQLite columns have no `NOT NULL` constraints), so string and numeric
//! columns are represented as `Option<T>` instead of silently substituting
//! defaults during mapping.

use serde::{Deserialize, Serialize};

use crate::helpers::{release_column, spec_number_display, version_display};

/// A row from the SCAS `doc` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doc {
    pub doc_id: Option<String>,
    pub doc_number: Option<String>,
    pub nf_name: Option<String>,
    pub release: Option<i64>,
    pub mid_v: Option<i64>,
    pub min_v: Option<i64>,
}

impl Doc {
    /// Raw `doc_id` or an empty string when SQLite stored `NULL`.
    pub fn doc_id(&self) -> &str {
        self.doc_id.as_deref().unwrap_or("")
    }

    /// Raw `doc_number` or an empty string when SQLite stored `NULL`.
    pub fn doc_number(&self) -> &str {
        self.doc_number.as_deref().unwrap_or("")
    }

    /// Raw `nf_name` or an empty string when SQLite stored `NULL`.
    pub fn nf_name(&self) -> &str {
        self.nf_name.as_deref().unwrap_or("")
    }

    /// Version display used by the legacy browser: `"{release}.{mid_v}.{min_v}"`.
    ///
    /// Missing numeric components fall back to `0`, preserving the legacy
    /// dotted three-part shape.
    pub fn version_string(&self) -> String {
        version_display(self.release, self.mid_v, self.min_v)
    }

    /// Display form of the document number (`33.511` for `33511`).
    pub fn doc_number_display(&self) -> String {
        spec_number_display(self.doc_number())
    }

    /// Matrix/edition column for this document's release.
    pub fn release_column(&self) -> u32 {
        release_column(self.release.unwrap_or(0))
    }
}

/// A raw row from the SCAS `test` table.
///
/// The database column is named `evidence_form`; the legacy browser exposes
/// the same value as `evidence_for`. This model keeps the database name
/// verbatim and leaves the browser/export alias mapping to S2-04.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasTest {
    pub test_id: Option<String>,
    pub section_nr: Option<String>,
    pub section_title: Option<String>,
    pub threat_refs: Option<String>,
    pub test_name: Option<String>,
    pub req_name: Option<String>,
    pub req_ref: Option<String>,
    pub req_desc: Option<String>,
    pub purpose: Option<String>,
    pub pre_conditions: Option<String>,
    pub exec_steps: Option<String>,
    pub exp_results: Option<String>,
    pub evidence_form: Option<String>,
}

impl ScasTest {
    /// Raw `test_id` or an empty string when SQLite stored `NULL`.
    pub fn test_id(&self) -> &str {
        self.test_id.as_deref().unwrap_or("")
    }

    /// Raw `section_nr` or an empty string when SQLite stored `NULL`.
    pub fn section_nr(&self) -> &str {
        self.section_nr.as_deref().unwrap_or("")
    }

    /// Raw `test_name` or an empty string when SQLite stored `NULL`.
    pub fn test_name(&self) -> &str {
        self.test_name.as_deref().unwrap_or("")
    }
}

/// A row from the SCAS `ais_doc` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisDoc {
    pub ais_version: Option<String>,
    pub ais_date: Option<String>,
    pub source_file: Option<String>,
    pub sha256: Option<String>,
    pub ingested_at: Option<String>,
}

/// A row from the SCAS `ais_refinement` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisRefinement {
    pub ais_version: Option<String>,
    pub sha256: Option<String>,
    pub refinement_id: Option<String>,
    pub doc_number: Option<String>,
    pub section_nr: Option<String>,
    pub occurrence: Option<i64>,
    pub section_title: Option<String>,
    pub valid_as_of: Option<String>,
    pub test_name: Option<String>,
}

impl AisRefinement {
    /// Raw `refinement_id` or an empty string when SQLite stored `NULL`.
    pub fn refinement_id(&self) -> &str {
        self.refinement_id.as_deref().unwrap_or("")
    }

    /// Raw `doc_number` or an empty string when SQLite stored `NULL`.
    pub fn doc_number(&self) -> &str {
        self.doc_number.as_deref().unwrap_or("")
    }

    /// Raw `section_nr` or an empty string when SQLite stored `NULL`.
    pub fn section_nr(&self) -> &str {
        self.section_nr.as_deref().unwrap_or("")
    }

    /// Raw `test_name` or an empty string when SQLite stored `NULL`.
    pub fn test_name(&self) -> &str {
        self.test_name.as_deref().unwrap_or("")
    }
}

/// A row from the SCAS `ais_refinement_field` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisField {
    pub refinement_id: Option<String>,
    pub field: Option<String>,
    pub baseline_text: Option<String>,
    pub refined_text: Option<String>,
    pub plain_text: Option<String>,
}

/// A row from the SCAS `ais_refinement_span` table.
///
/// `token_start` is optional because older databases predate that column.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisSpan {
    pub refinement_id: Option<String>,
    pub field: Option<String>,
    pub kind: Option<String>,
    pub text: Option<String>,
    pub baseline_start: Option<i64>,
    pub baseline_end: Option<i64>,
    pub seq_no: Option<i64>,
    pub token_start: Option<i64>,
}

/// A row from the SCAS `ais_refinement_link` table.
///
/// `field_ratios` is optional because older databases predate that column.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AisLink {
    pub refinement_id: Option<String>,
    pub doc_id: Option<String>,
    pub test_id: Option<String>,
    pub match_method: Option<String>,
    pub match_ratio: Option<f64>,
    pub field_ratios: Option<String>,
}

/// Distinct `(doc_number, nf_name)` pair from the SCAS `doc` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocFamily {
    pub doc_number: Option<String>,
    pub nf_name: Option<String>,
}

impl DocFamily {
    /// Raw `doc_number` or an empty string when SQLite stored `NULL`.
    pub fn doc_number(&self) -> &str {
        self.doc_number.as_deref().unwrap_or("")
    }

    /// Raw `nf_name` or an empty string when SQLite stored `NULL`.
    pub fn nf_name(&self) -> &str {
        self.nf_name.as_deref().unwrap_or("")
    }
}
