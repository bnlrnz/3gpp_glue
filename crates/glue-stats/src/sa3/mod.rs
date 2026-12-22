//! SA3 TDoc meeting registry, selectors, workbook loading and per-meeting
//! contribution metrics (P4-07), plus static charts, descriptions, exact
//! deterministic sidecars and the `plot`/`single`/static-`all` recipes
//! (P4-10).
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
//! - [`descriptions`]: the legacy `DESCRIPTIONS` map and static/animation
//!   chart class lists.
//! - [`sidecar`]: the reusable Stats sidecar writer (`StatsSidecar`) with
//!   the exact legacy metadata header order, `"; "` list joining, newline
//!   collapsing and atomic image/sidecar writes.
//! - [`static_charts`]: the seven static SA3 chart renderers built on the
//!   P4-08 rendering API.
//! - [`recipes`]: `plot`, `single` and static-`all` recipe orchestration.
//! - [`animation`]: timeline frame building/preparation, `animate` and
//!   animation-`all` recipes, deterministic GIF rendering and exact sidecars.
//!
//! # Intentional change: uniform clean revision filtering
//!
//! Legacy clean metrics excluded revised TDocs except for `delegate` and
//! `coop`. Per SPEC §9.5 and PARITY.md, clean now excludes revised TDocs from
//! **every** metric including `delegate` and `coop`; unclean includes revised
//! TDocs everywhere. See [`metrics`] and the `sa3_metrics` test suite
//! (`G-STATS-EXPECTED-CHANGE`). All other historical semantics, including
//! source presets, coop grouping and the existing metric quirks, are retained.
//!
//! # Empty data
//!
//! The static chart builders create empty category lists for a meeting list
//! or aggregate with no values (settings still carry `meetings_first: ""` and
//! `meetings_last: ""`). The P4-08 renderer rejects empty charts with
//! [`crate::render::RenderError::EmptyData`], surfaced as
//! [`StaticChartError::Render`]; legacy matplotlib would emit a blank image.

use std::io;
use std::path::PathBuf;

use glue_3gpp::workbook::WorkbookError;
use thiserror::Error;

use crate::render::RenderError;

pub mod animation;
pub mod config;
pub mod descriptions;
pub mod meetings;
pub mod metrics;
pub mod recipes;
pub mod selectors;
pub mod sidecar;
pub mod static_charts;

pub use animation::{
    animation_final_values, animation_output_path, animation_scale_as_str, build_animation_sidecar,
    build_frames, build_render_frames, build_rich_options, effective_min_value, frame_data_csv,
    frame_data_rows, parse_animation_scale, parse_animation_variant, prepare_frames,
    progress_label, render_all_animations, render_all_animations_from_directory, render_animation,
    render_animation_from_directory, resolve_animation_title, validate_animation_options,
    AnimateOptions, AnimationError, AnimationFrameData, AnimationMode, AnimationOutput,
    AnimationSort, DryRunInfo, Frame, PreparedAnimation, ANIMATION_DATA_FORMAT, ANIMATION_KIND,
    DEFAULT_ANIMATION_DPI, DEFAULT_ANIMATION_FIGSIZE,
};
pub use config::{
    compile_regex, resolve_source, validate_regex, ResolvedSource, BSI_SOURCE_REGEX, COOP_GROUPING,
    DELEGATES, HUAWEI_SOURCE_REGEX, SCAS_CONTRIBUTORS, SCAS_WI_REGEX, SOURCE_PRESETS,
};
pub use descriptions::{
    description_for, ANIMATION_CHART_KEYS, CHART_KEYS, DESCRIPTIONS, STATIC_CHART_KEYS,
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
pub use recipes::{
    load_metrics, parse_figsize, plot_from_directory, render_all_static,
    render_all_static_from_directory, render_single_charts, render_single_from_directory,
    render_static_charts, PlotOptions, SingleOptions,
};
pub use selectors::{
    resolve_meeting, resolve_meeting_entry, select_indices, select_range, MeetingSelection,
    SelectorError,
};
pub use sidecar::{collapse_metadata_value, SidecarValue, StatsSidecar, SIDECAR_SEPARATOR};
pub use static_charts::{
    build_single_charts, build_static_chart, column_prefix, format_figsize, prefixed_title,
    source_column_name, unclean_prefix, StaticChart, StaticChartLayout, StaticChartOutput,
    StaticChartRequest, StaticPlot, StaticVariant, VariantSelection, DEFAULT_MEETINGS_FIGSIZE,
    DEFAULT_STATIC_FIGSIZE, SINGLE_MEETING_CHART_KIND, STATIC_CHART_KIND,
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

/// Typed errors from SA3 static chart rendering, sidecar writing and recipe
/// orchestration.
#[derive(Debug, Error)]
pub enum StaticChartError {
    /// SA3 registry, workbook, metric or regex error.
    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    /// Invalid `--source` preset or custom regex.
    #[error("invalid source regex `{pattern}`: {message}")]
    InvalidSource {
        /// Original `--source` value.
        value: String,
        /// Pattern that failed to compile.
        pattern: String,
        /// Regex parser error message.
        message: String,
    },

    /// Unknown `--variant` value.
    #[error("unknown variant `{0}` (expected clean, unclean or both)")]
    UnknownVariant(String),

    /// Unknown chart keys in `--only` or `--skip`.
    #[error("unknown chart(s): {0}")]
    UnknownCharts(String),

    /// `--only`/`--skip` selected no charts.
    #[error("no charts selected")]
    NoChartsSelected,

    /// Invalid `--figsize` value.
    #[error("invalid figsize `{0}`: expected WIDTHxHEIGHT, e.g. 12x7")]
    InvalidFigsize(String),

    /// Single-meeting file name or stem cannot be used in an output name.
    #[error("invalid meeting file path `{path}`: {reason}")]
    InvalidMeetingFile {
        /// Offending path text.
        path: String,
        /// Why it was rejected.
        reason: &'static str,
    },

    /// Meeting entries and loaded workbooks differ in length.
    #[error("meeting/workbook count mismatch: {meetings} meetings, {workbooks} workbooks")]
    WorkbookCountMismatch {
        /// Number of entries.
        meetings: usize,
        /// Number of workbooks.
        workbooks: usize,
    },

    /// The image path supplied for a sidecar has no file name.
    #[error("sidecar image path has no file name: {0}")]
    MissingImageFileName(String),

    /// Sidecar table has no columns or rows were pushed before columns.
    #[error("sidecar must define at least one column before rows")]
    MissingColumns,

    /// Sidecar CSV row width does not match the column header.
    #[error("sidecar row has {got} fields, expected {expected}")]
    RowWidthMismatch {
        /// Expected number of fields.
        expected: usize,
        /// Actual number of fields.
        got: usize,
    },

    /// Rendering error from the P4-08 chart API.
    #[error(transparent)]
    Render(#[from] RenderError),

    /// Sidecar formatting/validation error from `glue_core`.
    #[error(transparent)]
    Sidecar(#[from] glue_core::SidecarError),

    /// Atomic filesystem write error from `glue_core`.
    #[error(transparent)]
    Fs(#[from] glue_core::FsError),
}
