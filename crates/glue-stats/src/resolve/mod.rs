//! Stats policy assets, organisation normalization, versioned ownership
//! resolution and human-review workflow (P4-03).
//!
//! This module ports the legacy `gpp_stats.resolve` package:
//!
//! - [`labels`]: embedded `labels.yaml` policy (`Labels`/`Policy`, country
//!   policy, display names, presence, meeting weights and colours).
//! - [`entities`]: [`normalize_name`], [`base_name`], stopwords and candidate
//!   keys.
//! - [`ownership`]: embedded seed/legacy maps, versioned resolution
//!   (`resolve_v0`/`resolve_v1`) and [`seed_key`].
//! - [`workflow`]: unresolved-organisation review CSV export and apply
//!   workflow ([`export_review`], [`apply_review`]).
//! - [`source_bridge`]: TDoc Source splitting, institution/company
//!   classification and [`company_key`] grouping (P4-04).
//!
//! Version 1 resolution preserves the legacy implementation order exactly:
//!
//! `review override -> curated seed exact -> subsidiary match -> geographic
//! policy keyword -> unresolved`
//!
//! The documented "exact alias" step against `org_alias` is not implemented
//! in the legacy resolver and is intentionally not added here; unresolved is
//! a first-class outcome rather than a guess.
//!
//! Embedded assets are read with `include_str!`; optional external overrides
//! live behind a [`Resolver`] instance (no mutable global caches or process
//! environment dependencies). Resolvers are `Clone + Send + Sync`.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

pub mod entities;
pub mod labels;
pub mod ownership;
pub mod source_bridge;
pub mod workflow;

pub use entities::{base_name, candidates, is_stopword, normalize_name, STOPWORDS};
pub use labels::{
    canonical_country, display_name, embedded_labels, Labels, Policy, Presence, BUNDLED_LABELS_YAML,
};
pub use ownership::{
    embedded_resolver, legacy_map, resolve, resolve_v0, resolve_v1, seed_key, seed_normalized,
    Resolution, Resolver, BUNDLED_LEGACY_CSV, BUNDLED_SEED_CSV,
};
pub use source_bridge::{
    canonical, classify_part, company_key, is_institution, resolve_sources, split_sources,
    split_sources_str, OrgInfo, FUNCTIONAL_RE, GEOGRAPHIC_FRAGMENTS, GROUP_ALIASES, GROUP_CODE_RE,
    INSTITUTION_NAMES, INSTITUTION_PREFIXES, KIND_COMPANY, KIND_INSTITUTION, LEGAL_SUFFIX_TOKENS,
    METHOD_INSTITUTION, TDOC_JUNK_RE,
};
pub use workflow::{apply_review, export_review, read_merge_overrides, read_review_decisions};

/// Typed errors from loading resolution policy assets, normalization,
/// SQLite workflow operations and CSV reading/writing.
#[derive(Debug, Error)]
pub enum ResolveError {
    /// Filesystem read/write failure with the affected path.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// Path being read or written.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// CSV parsing or writing failure with the affected path.
    #[error("CSV error at {path}: {source}")]
    Csv {
        /// Path being parsed or written.
        path: PathBuf,
        /// Underlying CSV error.
        #[source]
        source: csv::Error,
    },

    /// A required CSV header column is missing.
    #[error("CSV at {path} is missing required column `{column}`")]
    CsvColumn {
        /// Path being parsed.
        path: PathBuf,
        /// Missing column name.
        column: String,
    },

    /// YAML policy asset parse failure.
    #[error("YAML error: {0}")]
    Yaml(#[from] serde_yaml::Error),

    /// SQLite query/update failure.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Required Stats tables are missing from the database.
    #[error("Stats schema error: {0}")]
    Schema(String),

    /// Requested ownership resolution version is not implemented.
    #[error("unsupported resolution version: {version}")]
    UnsupportedVersion {
        /// Requested version number.
        version: i64,
    },
}
