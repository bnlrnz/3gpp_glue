//! SA3 TDoc meeting registry, selectors, workbook loading and per-meeting
//! contribution metrics (P4-07).
//!
//! This module ports the legacy `gppstats`/`stats.py` SA3 data layer:
//!
//! - [`meetings`]: `meetings.toml` registry loading, fallback discovery of
//!   `TDoc_List_Meeting_SA3#*.xlsx`, and TDoc workbook loading through
//!   `glue_3gpp::workbook`.
//! - [`selectors`]: meeting token resolution (`109`, labels, filenames,
//!   fragments, ad-hoc preference) and animation range selection
//!   (`--from`/`--to`/`--last`/`--step`).
//! - [`config`]: exact source presets/regexes, delegates, SCAS contributors
//!   and cooperation grouping.
//! - [`metrics`]: per-meeting contribution metrics (`compute_meeting`).
//!
//! # Intentional change: uniform clean revision filtering
//!
//! Legacy clean metrics excluded revised TDocs except for `delegate` and
//! `coop`. Per SPEC §9.5 and PARITY.md, clean now excludes revised TDocs from
//! **every** metric including `delegate` and `coop`; unclean includes revised
//! TDocs everywhere. See [`metrics`] and the `sa3_metrics` test suite
//! (`G-STATS-EXPECTED-CHANGE`). All other historical semantics, including
//! source presets, coop grouping and the existing metric quirks, are retained.

use std::io;
use std::path::PathBuf;

use glue_3gpp::workbook::WorkbookError;
use thiserror::Error;

pub mod config;
pub mod meetings;
pub mod metrics;
pub mod selectors;

pub use config::{
    compile_regex, resolve_source, validate_regex, ResolvedSource, BSI_SOURCE_REGEX, COOP_GROUPING,
    DELEGATES, HUAWEI_SOURCE_REGEX, SCAS_CONTRIBUTORS, SCAS_WI_REGEX, SOURCE_PRESETS,
};
pub use meetings::{
    discover_meetings, is_adhoc_filename, label_from_file, load_meeting_workbook, load_meetings,
    number_from_filename, read_registry, registry_path, LoadedMeeting, MeetingEntry,
    MeetingWorkbook, TdocRow, TdocWorkbook, FALLBACK_MEETING_PREFIX, FALLBACK_MEETING_SUFFIX,
    MEETING_FILE_PREFIX, OPTIONAL_COLUMNS, REQUIRED_COLUMNS, TDOC_MAX_ROWS,
};
pub use metrics::{
    compute_meeting, compute_meeting_with_regex, merge_case_variants, sum_categories_keep_others,
    sum_dicts, CountList, MeetingMetrics,
};
pub use selectors::{
    resolve_meeting, resolve_meeting_entry, select_indices, select_range, MeetingSelection,
    SelectorError,
};

/// Typed errors from loading SA3 registries/workbooks, resolving config and
/// computing metrics.
#[derive(Debug, Error)]
pub enum Sa3Error {
    /// Filesystem read failure with the affected path.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// Path being read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// Malformed `meetings.toml` (parse error or missing fields).
    #[error("malformed meeting registry {path}: {source}")]
    Registry {
        /// Registry path.
        path: PathBuf,
        /// TOML deserialization error.
        #[source]
        source: toml::de::Error,
    },

    /// Fallback discovery found no matching meeting workbooks.
    #[error("no TDoc_List_Meeting_SA3#*.xlsx files in {path}")]
    NoMeetings {
        /// Data directory searched.
        path: PathBuf,
    },

    /// A configured or discovered meeting workbook does not exist.
    #[error("meeting file not found: {path}")]
    MeetingNotFound {
        /// Resolved workbook path.
        path: PathBuf,
    },

    /// A workbook could not be opened or read through `glue_3gpp::workbook`.
    #[error("workbook error for {path}: {source}")]
    Workbook {
        /// Workbook path.
        path: PathBuf,
        /// Underlying workbook error.
        #[source]
        source: WorkbookError,
    },

    /// A required TDoc workbook column is missing from the worksheet.
    #[error("workbook {workbook} sheet {sheet:?} is missing required column `{column}`")]
    MissingRequiredColumn {
        /// Workbook name/path or `<memory>`.
        workbook: String,
        /// Worksheet name.
        sheet: String,
        /// Missing required column.
        column: String,
    },

    /// A source or metric regex is invalid or uses unsupported constructs.
    #[error("invalid source regex `{pattern}`: {message}")]
    InvalidRegex {
        /// Pattern text.
        pattern: String,
        /// Regex parser error message.
        message: String,
    },
}
