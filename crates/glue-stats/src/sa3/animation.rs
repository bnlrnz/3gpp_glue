//! SA3 timeline animation frames, preparation, recipes, GIF rendering and
//! exact sidecars, ported from `gppstats/animation.py` and the `animate`
//! / animation portion of `all` in `stats.py`.
//!
//! - [`build_frames`] builds per-meeting (`meetings`, `meetings-positive`)
//!   and aggregate (`spec`, `wi`, `scas`, `delegate`, `coop`) frames from
//!   [`MeetingEntry`] labels and [`MeetingMetrics`] in cumulative or single
//!   mode. Aggregate sums preserve first-seen order via `sum_dicts`; `coop`
//!   re-applies `merge_case_variants` after summation.
//! - [`prepare_frames`] builds the displayed frame values (ranking, `top` /
//!   `min_value` precedence, `"Other"` folding with legacy insertion order,
//!   `sort` ordering and stable `tab20`/grey colours).
//! - [`AnimateOptions`] mirrors the legacy `animate` CLI defaults and
//!   validation. [`render_animation`] and
//!   [`render_animation_from_directory`] run the complete recipe: selection,
//!   metric loading, preparation, dry-run summary, deterministic GIF output,
//!   exact sidecar and optional raw CSV (`--save-data`).
//! - [`render_all_animations`] and
//!   [`render_all_animations_from_directory`] run the clean-variant default
//!   animations for all seven chart keys into an output directory.
//!
//! Rendering delegates to the P4-08 rich animation renderer
//! ([`render_rich_bar_gif`]) with zero-filled `RichFrame` values in base
//! `order` (captions from the legacy progress labels), legacy floored
//! millisecond timings, fixed/frame scaling, per-frame sorting, overlay
//! positives and labels/title toggles.
//!
//! No function prints to stdout/stderr. The intentional uniform clean
//! revision filtering (including `delegate` and `coop`) lives in
//! [`crate::sa3::metrics`] and is consumed unchanged here.

use std::collections::HashSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use glue_core::fs::atomic_write_create_parents;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::render::{
    chart_sidecar_path, render_rich_bar_gif, AnimationScale, Dimensions, RenderError, RgbColor,
    RichAnimationOptions, RichFrame, ANIMATION_TIMELINE_KIND, DEFAULT_FIGSIZE_IN, OTHER_COLOR,
    TAB20,
};
use crate::sa3::config::{resolve_source, ResolvedSource};
use crate::sa3::descriptions::ANIMATION_CHART_KEYS;
use crate::sa3::meetings::{load_meetings, MeetingEntry, TdocWorkbook};
use crate::sa3::metrics::{merge_case_variants, sum_dicts, CountList, MeetingMetrics};
use crate::sa3::recipes::load_metrics;
use crate::sa3::selectors::{select_indices, select_range, MeetingSelection, SelectorError};
use crate::sa3::sidecar::{SidecarValue, StatsSidecar};
use crate::sa3::static_charts::{format_figsize, StaticVariant};
use crate::sa3::{Sa3Error, StaticChartError};

/// Default animation DPI (legacy `--dpi 120`).
pub const DEFAULT_ANIMATION_DPI: u32 = crate::render::DEFAULT_DPI;

/// Default animation figure size (legacy 12x7 inches).
pub const DEFAULT_ANIMATION_FIGSIZE: (f64, f64) = DEFAULT_FIGSIZE_IN;

/// Legacy animation sidecar `data_format` value (differs from the generic
/// zero-filled renderer sidecar text: values are as displayed, without
/// zero-filled absent aggregate categories).
pub const ANIMATION_DATA_FORMAT: &str =
    "long (frame, meeting, series, category, value); values as displayed, including Other folding for --top";

/// Legacy sidecar `kind` value for animated timelines.
pub const ANIMATION_KIND: &str = ANIMATION_TIMELINE_KIND;

/// Legacy `--mode`: cumulative reveal or one-meeting-at-a-time frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnimationMode {
    /// Accumulate all meetings up to and including the frame's meeting.
    Cumulative,
    /// Show only the frame's meeting.
    Single,
}

impl AnimationMode {
    /// Legacy name (`cumulative` or `single`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cumulative => "cumulative",
            Self::Single => "single",
        }
    }

    /// Parses `cumulative` or `single` (the serde representation).
    pub fn parse(value: &str) -> Result<Self, AnimationError> {
        match value {
            "cumulative" => Ok(Self::Cumulative),
            "single" => Ok(Self::Single),
            other => Err(AnimationError::UnknownMode(other.to_owned())),
        }
    }

    /// Parses the CLI argument value where `auto` resolves to cumulative.
    pub fn parse_arg(value: &str) -> Result<Self, AnimationError> {
        if value == "auto" {
            Ok(Self::Cumulative)
        } else {
            Self::parse(value)
        }
    }
}

impl FromStr for AnimationMode {
    type Err = AnimationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl fmt::Display for AnimationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Legacy `--sort`: category ordering (`final` and `frame` share the base
/// final-value order; `name` sorts case-insensitively).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnimationSort {
    /// Rank categories by final values descending, then case-insensitive name.
    Final,
    /// Same base order as final; the renderer additionally sorts each frame.
    Frame,
    /// Case-insensitive category name ascending.
    Name,
}

impl AnimationSort {
    /// Legacy name (`final`, `frame` or `name`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::Frame => "frame",
            Self::Name => "name",
        }
    }

    /// Parses `final`, `frame` or `name`.
    pub fn parse(value: &str) -> Result<Self, AnimationError> {
        match value {
            "final" => Ok(Self::Final),
            "frame" => Ok(Self::Frame),
            "name" => Ok(Self::Name),
            other => Err(AnimationError::UnknownSort(other.to_owned())),
        }
    }
}

impl FromStr for AnimationSort {
    type Err = AnimationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl fmt::Display for AnimationSort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parses the legacy `--scale` value (`fixed` or `frame`).
pub fn parse_animation_scale(value: &str) -> Result<AnimationScale, AnimationError> {
    match value {
        "fixed" => Ok(AnimationScale::Fixed),
        "frame" => Ok(AnimationScale::Frame),
        other => Err(AnimationError::UnknownScale(other.to_owned())),
    }
}

/// Legacy sidecar/CLI name for [`AnimationScale`].
pub fn animation_scale_as_str(scale: AnimationScale) -> &'static str {
    match scale {
        AnimationScale::Fixed => "fixed",
        AnimationScale::Frame => "frame",
    }
}

/// Parses the legacy `--variant` value (`clean` or `unclean`).
pub fn parse_animation_variant(value: &str) -> Result<StaticVariant, AnimationError> {
    StaticVariant::parse(value).map_err(|error| match error {
        StaticChartError::UnknownVariant(other) => AnimationError::UnknownVariant(other),
        other => other.into(),
    })
}

/// One animation frame: primary values in legacy insertion order and an
/// optional secondary (positive) series for `meetings-positive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Frame label (meeting label).
    pub label: String,
    /// Primary `(category, value)` pairs in insertion order.
    pub values: CountList,
    /// Optional secondary `(category, positive)` pairs in insertion order.
    pub secondary: Option<CountList>,
    /// Primary series name in sidecar rows (legacy `value`).
    pub primary_name: String,
    /// Secondary series name in sidecar rows (legacy `positive`).
    pub secondary_name: String,
}

/// Alias for callers using the renderer-style name.
pub type AnimationFrameData = Frame;

impl Frame {
    /// Creates a frame with default series names (`value` / `positive`).
    pub fn new(label: impl Into<String>, values: CountList) -> Self {
        Self {
            label: label.into(),
            values,
            secondary: None,
            primary_name: "value".to_owned(),
            secondary_name: "positive".to_owned(),
        }
    }

    /// Sets the optional secondary series.
    pub fn with_secondary(mut self, secondary: CountList) -> Self {
        self.secondary = Some(secondary);
        self
    }

    /// Sets the primary series name.
    pub fn with_primary_name(mut self, name: impl Into<String>) -> Self {
        self.primary_name = name.into();
        self
    }

    /// Sets the secondary series name.
    pub fn with_secondary_name(mut self, name: impl Into<String>) -> Self {
        self.secondary_name = name.into();
        self
    }
}

/// Prepared animation data: folded frames (legacy sidecar insertion order),
/// base category order and colours parallel to that order.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedAnimation {
    /// Prepared frames (per-meeting: all labels per frame; aggregate: folded
    /// values in legacy insertion order, without zero-filling absent
    /// categories; `"Other"` appended only when nonzero).
    pub frames: Vec<Frame>,
    /// Base category order used for rendering and colour assignment.
    pub order: Vec<String>,
    /// Colours parallel to [`Self::order`] (`Other` grey, else tab20 by
    /// index in `order`).
    pub colors: Vec<RgbColor>,
}

impl PreparedAnimation {
    /// Colour for a category from the base order, if present.
    pub fn color_for(&self, category: &str) -> Option<RgbColor> {
        self.order
            .iter()
            .position(|entry| entry == category)
            .map(|index| self.colors[index])
    }
}

/// Resolved legacy CLI numbers and frames for the dry-run summary.
#[derive(Debug, Clone, PartialEq)]
pub struct DryRunInfo {
    /// Chart key (`meetings`, `spec`, ...).
    pub graph: String,
    /// Resolved source label (`BSI`, `Huawei` or custom).
    pub source: String,
    /// Resolved mode (`cumulative` or `single`).
    pub mode: AnimationMode,
    /// Number of selected meetings/frames.
    pub meetings_count: usize,
    /// First frame label.
    pub first_label: String,
    /// Last frame label.
    pub last_label: String,
    /// Number of frames.
    pub frames: usize,
    /// Effective seconds per frame (after `fps` resolution).
    pub frame_duration_s: f64,
    /// Extra seconds on the final frame.
    pub hold_last_s: f64,
    /// Extra seconds on the first frame.
    pub hold_first_s: f64,
    /// Legacy dry-run duration:
    /// `frames * frame_duration + hold_last + hold_first`.
    pub total_duration_s: f64,
    /// Output GIF path with the `.gif` suffix enforced.
    pub output: PathBuf,
}

impl DryRunInfo {
    /// Legacy `print_dry_run` text (five lines, no trailing newline).
    pub fn format_text(&self) -> String {
        format!(
            "Graph:   {} ({})\nMode:    {}\nMeetings: {} ({} ... {})\nFrames:  {} at {}s + {}s hold = {}s\nOutput:  {}",
            self.graph,
            self.source,
            self.mode.as_str(),
            self.meetings_count,
            self.first_label,
            self.last_label,
            self.frames,
            format_general(self.frame_duration_s),
            format_general(self.hold_last_s),
            format_general(self.total_duration_s),
            self.output.display()
        )
    }
}

impl fmt::Display for DryRunInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_text())
    }
}

/// Result of a rendered animation or a dry run.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationOutput {
    /// Chart key.
    pub graph: String,
    /// Resolved source label.
    pub source: String,
    /// Clean/unclean variant.
    pub variant: StaticVariant,
    /// Resolved mode.
    pub mode: AnimationMode,
    /// GIF path with `.gif` enforced (not written for dry runs).
    pub output_path: PathBuf,
    /// Written sidecar path (`None` for `--no-data` or dry runs).
    pub sidecar_path: Option<PathBuf>,
    /// Written raw CSV path (`None` when not requested, conflict-skipped or
    /// dry run).
    pub save_data_path: Option<PathBuf>,
    /// Structured dry-run summary when `dry_run` was set.
    pub dry_run: Option<DryRunInfo>,
}

impl AnimationOutput {
    /// True for a dry run (no files written).
    pub fn is_dry_run(&self) -> bool {
        self.dry_run.is_some()
    }
}

/// Options for the `animate` recipe (defaults mirror the legacy CLI parser).
#[derive(Debug, Clone, PartialEq)]
pub struct AnimateOptions {
    /// Graph key from [`ANIMATION_CHART_KEYS`] (required; default empty).
    pub graph: String,
    /// `--variant clean|unclean` (default clean).
    pub variant: StaticVariant,
    /// `--source` preset (`bsi`, `huawei`) or custom regex (default `bsi`).
    pub source: String,
    /// `--from` first meeting token.
    pub from: Option<String>,
    /// `--to` last meeting token.
    pub to: Option<String>,
    /// `--last` use the last N meetings.
    pub last: Option<usize>,
    /// `--step` use every Nth meeting (default 1).
    pub step: usize,
    /// `--mode`: resolved `cumulative`/`single` (default cumulative, legacy
    /// `auto`).
    pub mode: AnimationMode,
    /// `--top` keep the top N final categories (0 = all, default 15).
    pub top: i64,
    /// `--min-value` minimum final contribution; `None` means the effective
    /// default (6 for `coop`, 0 otherwise).
    pub min_value: Option<i64>,
    /// `--sort final|frame|name` (default final).
    pub sort: AnimationSort,
    /// `--scale fixed|frame` (default fixed).
    pub scale: AnimationScale,
    /// `--frame-duration` seconds per frame (default 1.0).
    pub frame_duration: f64,
    /// `--fps` frames per second (mutually exclusive with a non-default
    /// `frame_duration`; resolves to `frame_duration = 1 / fps`).
    pub fps: Option<f64>,
    /// `--hold-last` extra seconds on the final frame (default 3.0).
    pub hold_last: f64,
    /// `--hold-first` extra seconds on the first frame (default 0.0).
    pub hold_first: f64,
    /// `--output` GIF path (default `<graph>_timeline.gif`; suffix forced).
    pub output: Option<PathBuf>,
    /// `--dpi` (default 120).
    pub dpi: u32,
    /// `--figsize WIDTHxHEIGHT` (default 12x7).
    pub figsize: Option<(f64, f64)>,
    /// `--no-loop` play the GIF once.
    pub no_loop: bool,
    /// `--no-labels` hide value labels.
    pub no_labels: bool,
    /// `--title` override the chart title.
    pub title: Option<String>,
    /// `--save-data` raw CSV path.
    pub save_data: Option<PathBuf>,
    /// `--no-data` suppress the `.txt` sidecar.
    pub no_data: bool,
    /// `--dry-run` return the summary without rendering/writing.
    pub dry_run: bool,
}

impl Default for AnimateOptions {
    fn default() -> Self {
        Self {
            graph: String::new(),
            variant: StaticVariant::Clean,
            source: "bsi".to_owned(),
            from: None,
            to: None,
            last: None,
            step: 1,
            mode: AnimationMode::Cumulative,
            top: 15,
            min_value: None,
            sort: AnimationSort::Final,
            scale: AnimationScale::Fixed,
            frame_duration: 1.0,
            fps: None,
            hold_last: 3.0,
            hold_first: 0.0,
            output: None,
            dpi: DEFAULT_ANIMATION_DPI,
            figsize: None,
            no_loop: false,
            no_labels: false,
            title: None,
            save_data: None,
            no_data: false,
            dry_run: false,
        }
    }
}

impl AnimateOptions {
    /// Creates options for `graph` with all legacy CLI defaults.
    pub fn new(graph: impl Into<String>) -> Self {
        Self {
            graph: graph.into(),
            ..Self::default()
        }
    }
}

/// Typed errors from animation preparation, validation, rendering, sidecars
/// and recipe IO.
#[derive(Debug, Error)]
pub enum AnimationError {
    /// Unknown graph key.
    #[error("unknown animation graph `{0}`")]
    UnknownGraph(String),

    /// Unknown variant value.
    #[error("unknown variant `{0}` (expected clean or unclean)")]
    UnknownVariant(String),

    /// Unknown mode value.
    #[error("unknown animation mode `{0}` (expected auto, cumulative or single)")]
    UnknownMode(String),

    /// Unknown sort value.
    #[error("unknown animation sort `{0}` (expected final, frame or name)")]
    UnknownSort(String),

    /// Unknown scale value.
    #[error("unknown animation scale `{0}` (expected fixed or frame)")]
    UnknownScale(String),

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

    /// `--step` must be at least 1.
    #[error("--step must be at least 1")]
    InvalidStep,

    /// `--last` must be at least 1.
    #[error("--last must be at least 1")]
    InvalidLast,

    /// `--last` was combined with `--from`/`--to`.
    #[error("--last cannot be combined with --from/--to")]
    LastWithRange,

    /// Resolved `--from` comes after resolved `--to`.
    #[error("--from must not come after --to")]
    FromAfterTo,

    /// Meeting token did not match any meeting.
    #[error("unknown meeting: '{0}'")]
    UnknownMeeting(String),

    /// Meeting token matched multiple meetings.
    #[error("'{token}' matches multiple meetings: {}", .labels.join(", "))]
    AmbiguousMeeting {
        /// Offending token.
        token: String,
        /// Matching labels.
        labels: Vec<String>,
    },

    /// `--top` must be zero or greater.
    #[error("--top must be zero or greater")]
    InvalidTop(i64),

    /// `--min-value` must be zero or greater.
    #[error("--min-value must be zero or greater")]
    InvalidMinValue(i64),

    /// Holds must be finite and non-negative.
    #[error("--hold-last and --hold-first must not be negative")]
    InvalidHold {
        /// Offending first hold.
        hold_first: f64,
        /// Offending last hold.
        hold_last: f64,
    },

    /// `--fps` must be finite and greater than zero.
    #[error("--fps must be greater than zero")]
    InvalidFps(f64),

    /// `--frame-duration` must be finite and greater than zero.
    #[error("--frame-duration must be greater than zero")]
    InvalidFrameDuration(f64),

    /// `--frame-duration` and `--fps` were both specified.
    #[error("--frame-duration and --fps cannot both be specified")]
    FrameDurationFpsConflict,

    /// The selected timeline has no frames.
    #[error("animation has no frames")]
    EmptyFrames,

    /// Meeting and workbook counts differ.
    #[error("meeting/workbook count mismatch: {meetings} meetings, {workbooks} workbooks")]
    CountMismatch {
        /// Number of meeting entries.
        meetings: usize,
        /// Number of workbooks.
        workbooks: usize,
    },

    /// Meeting and metric counts differ.
    #[error("meeting/metric count mismatch: {meetings} meetings, {metrics} metrics")]
    MeetingsMetricsMismatch {
        /// Number of meeting entries.
        meetings: usize,
        /// Number of metrics.
        metrics: usize,
    },

    /// Timing seconds cannot be represented in whole milliseconds.
    #[error("invalid timing: {reason}")]
    InvalidTiming {
        /// Explanation.
        reason: String,
    },

    /// SA3 registry, workbook or metric error.
    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    /// Rendering error from the P4-08 chart API.
    #[error(transparent)]
    Render(#[from] RenderError),

    /// Sidecar formatting/validation error from `glue_core`.
    #[error(transparent)]
    Sidecar(#[from] glue_core::SidecarError),

    /// Atomic filesystem write error from `glue_core`.
    #[error(transparent)]
    Fs(#[from] glue_core::FsError),

    /// Static chart/sidecar helper error (typically metric loading or
    /// sidecar table validation).
    #[error(transparent)]
    StaticChart(StaticChartError),
}

impl From<StaticChartError> for AnimationError {
    fn from(error: StaticChartError) -> Self {
        match error {
            StaticChartError::Sa3(error) => Self::Sa3(error),
            StaticChartError::Render(error) => Self::Render(error),
            StaticChartError::Sidecar(error) => Self::Sidecar(error),
            StaticChartError::Fs(error) => Self::Fs(error),
            other => Self::StaticChart(other),
        }
    }
}

fn map_selector_error(error: SelectorError) -> AnimationError {
    match error {
        SelectorError::InvalidStep => AnimationError::InvalidStep,
        SelectorError::LastWithRange => AnimationError::LastWithRange,
        SelectorError::InvalidLast => AnimationError::InvalidLast,
        SelectorError::FromAfterTo => AnimationError::FromAfterTo,
        SelectorError::UnknownMeeting { token } => AnimationError::UnknownMeeting(token),
        SelectorError::Ambiguous { token, labels } => {
            AnimationError::AmbiguousMeeting { token, labels }
        }
    }
}

fn check_graph(graph: &str) -> Result<(), AnimationError> {
    if ANIMATION_CHART_KEYS.contains(&graph) {
        Ok(())
    } else {
        Err(AnimationError::UnknownGraph(graph.to_owned()))
    }
}

fn resolve_source_checked(value: &str) -> Result<ResolvedSource, AnimationError> {
    resolve_source(value).map_err(|error| match error {
        Sa3Error::InvalidRegex {
            pattern, message, ..
        } => AnimationError::InvalidSource {
            value: value.to_owned(),
            pattern,
            message,
        },
        other => AnimationError::Sa3(other),
    })
}

/// Resolves the effective `--min-value`: `None` means 6 for `coop` and 0
/// otherwise; `Some(0)` disables the coop threshold too.
pub fn effective_min_value(graph: &str, options: &AnimateOptions) -> Result<i64, AnimationError> {
    check_graph(graph)?;
    match options.min_value {
        Some(value) if value < 0 => Err(AnimationError::InvalidMinValue(value)),
        Some(value) => Ok(value),
        None => Ok(if graph == "coop" { 6 } else { 0 }),
    }
}

fn effective_frame_duration(options: &AnimateOptions) -> Result<f64, AnimationError> {
    if let Some(fps) = options.fps {
        if !fps.is_finite() || fps <= 0.0 {
            return Err(AnimationError::InvalidFps(fps));
        }
        if options.frame_duration != 1.0 {
            return Err(AnimationError::FrameDurationFpsConflict);
        }
        Ok(1.0 / fps)
    } else {
        if !options.frame_duration.is_finite() || options.frame_duration <= 0.0 {
            return Err(AnimationError::InvalidFrameDuration(options.frame_duration));
        }
        Ok(options.frame_duration)
    }
}

fn validate_and_resolve(options: &AnimateOptions) -> Result<ResolvedSource, AnimationError> {
    check_graph(&options.graph)?;
    let source = resolve_source_checked(&options.source)?;
    if options.last.is_some() && (options.from.is_some() || options.to.is_some()) {
        return Err(AnimationError::LastWithRange);
    }
    if options.step < 1 {
        return Err(AnimationError::InvalidStep);
    }
    if options.last == Some(0) {
        return Err(AnimationError::InvalidLast);
    }
    if options.top < 0 {
        return Err(AnimationError::InvalidTop(options.top));
    }
    if let Some(min_value) = options.min_value {
        if min_value < 0 {
            return Err(AnimationError::InvalidMinValue(min_value));
        }
    }
    if !options.hold_first.is_finite()
        || !options.hold_last.is_finite()
        || options.hold_first < 0.0
        || options.hold_last < 0.0
    {
        return Err(AnimationError::InvalidHold {
            hold_first: options.hold_first,
            hold_last: options.hold_last,
        });
    }
    effective_frame_duration(options)?;
    Ok(source)
}

/// Validates animation options without loading meeting data.
///
/// Selection tokens (`from`/`to`) are resolved later by
/// [`render_animation`]/[`render_animation_from_directory`].
pub fn validate_animation_options(options: &AnimateOptions) -> Result<(), AnimationError> {
    validate_and_resolve(options).map(|_| ())
}

/// Resolves the effective title: custom non-empty titles replace the default
/// verbatim (no unclean prefix); otherwise the default title is prefixed with
/// `"[unclean] "` for the unclean variant.
pub fn resolve_animation_title(
    graph: &str,
    source: &str,
    unclean: bool,
    title_override: Option<&str>,
) -> Result<String, AnimationError> {
    check_graph(graph)?;
    if let Some(title) = title_override {
        if !title.is_empty() {
            return Ok(title.to_owned());
        }
    }
    let title = match graph {
        "meetings" => format!("{source} Contributions per Meeting"),
        "meetings-positive" => format!("{source} Contributions per Meeting (positive outcome)"),
        "spec" => format!("Contributions of {source} to the specifications"),
        "wi" => format!("Work Items of contributions of {source} to the specifications"),
        "scas" => "Contributions per Contributor to SCAS related Work Items".to_owned(),
        "delegate" => "Contributions per delegate".to_owned(),
        "coop" => "Contributions with cooperations".to_owned(),
        _ => return Err(AnimationError::UnknownGraph(graph.to_owned())),
    };
    if unclean {
        Ok(format!("[unclean] {title}"))
    } else {
        Ok(title)
    }
}

fn aggregate_metric<'a>(graph: &str, metric: &'a MeetingMetrics) -> &'a CountList {
    match graph {
        "spec" => &metric.spec,
        "wi" => &metric.wi,
        "scas" => &metric.scas,
        "delegate" => &metric.delegate,
        "coop" => &metric.coop,
        _ => unreachable!("validated aggregate graph key"),
    }
}

/// Builds timeline frames in legacy order for `graph`.
///
/// Per-meeting charts (`meetings`, `meetings-positive`) initialize every
/// meeting label in order to zero and fill positions `<= index` (cumulative)
/// or only `index` (single); `meetings-positive` carries `bsi_positive` as
/// the secondary series. Aggregate charts sum the metric getter over
/// `metrics[..=index]` (cumulative) or `[metrics[index]]` (single) with
/// `sum_dicts`; `coop` applies `merge_case_variants` after summing.
pub fn build_frames(
    graph: &str,
    meetings: &[MeetingEntry],
    metrics: &[MeetingMetrics],
    mode: AnimationMode,
) -> Result<Vec<Frame>, AnimationError> {
    check_graph(graph)?;
    if meetings.len() != metrics.len() {
        return Err(AnimationError::MeetingsMetricsMismatch {
            meetings: meetings.len(),
            metrics: metrics.len(),
        });
    }
    let labels: Vec<String> = meetings
        .iter()
        .map(|meeting| meeting.label.clone())
        .collect();
    let mut frames = Vec::with_capacity(meetings.len());

    if matches!(graph, "meetings" | "meetings-positive") {
        for (index, meeting) in meetings.iter().enumerate() {
            let mut values: CountList = labels.iter().map(|label| (label.clone(), 0)).collect();
            let mut secondary = if graph == "meetings-positive" {
                Some(
                    labels
                        .iter()
                        .map(|label| (label.clone(), 0))
                        .collect::<CountList>(),
                )
            } else {
                None
            };
            for (position, metric) in metrics.iter().enumerate() {
                match mode {
                    AnimationMode::Cumulative if position > index => continue,
                    AnimationMode::Single if position != index => continue,
                    _ => {}
                }
                assign_count(&mut values, &labels[position], metric.bsi_count);
                if let Some(secondary) = secondary.as_mut() {
                    assign_count(secondary, &labels[position], metric.bsi_positive);
                }
            }
            let mut frame = Frame::new(meeting.label.clone(), values);
            if let Some(secondary) = secondary {
                frame = frame.with_secondary(secondary);
            }
            frames.push(frame);
        }
        return Ok(frames);
    }

    for (index, meeting) in meetings.iter().enumerate() {
        let mut values = match mode {
            AnimationMode::Cumulative => sum_dicts(
                metrics[..=index]
                    .iter()
                    .map(|metric| aggregate_metric(graph, metric)),
            ),
            AnimationMode::Single => aggregate_metric(graph, &metrics[index]).clone(),
        };
        if graph == "coop" {
            values = merge_case_variants(&values);
        }
        frames.push(Frame::new(meeting.label.clone(), values));
    }
    Ok(frames)
}

fn assign_count(values: &mut CountList, key: &str, value: i64) {
    if let Some((_, existing)) = values.iter_mut().find(|(existing, _)| existing == key) {
        *existing = value;
    } else {
        values.push((key.to_owned(), value));
    }
}

fn add_count(values: &mut CountList, key: &str, value: i64) {
    if let Some((_, existing)) = values.iter_mut().find(|(existing, _)| existing == key) {
        *existing += value;
    } else {
        values.push((key.to_owned(), value));
    }
}

fn lookup_count(values: &CountList, key: &str) -> i64 {
    values
        .iter()
        .find(|(existing, _)| existing == key)
        .map(|(_, value)| *value)
        .unwrap_or(0)
}

fn final_values(
    frames: &[Frame],
    mode: AnimationMode,
    secondary: bool,
) -> Result<CountList, AnimationError> {
    let last = frames.last().ok_or(AnimationError::EmptyFrames)?;
    if mode == AnimationMode::Cumulative {
        let mut values = last.values.clone();
        if secondary {
            if let Some(last_secondary) = &last.secondary {
                for (key, value) in last_secondary {
                    add_count(&mut values, key, *value);
                }
            }
        }
        return Ok(values);
    }

    let mut total = sum_dicts(frames.iter().map(|frame| &frame.values));
    if secondary {
        let extra = sum_dicts(frames.iter().filter_map(|frame| frame.secondary.as_ref()));
        for (key, value) in &extra {
            add_count(&mut total, key, *value);
        }
    }
    Ok(total)
}

/// Computes the final-frame (cumulative) or summed (single) values used for
/// ranking; with `secondary = true` secondary values are added into the
/// totals exactly like legacy `_final_values`.
pub fn animation_final_values(
    frames: &[Frame],
    mode: AnimationMode,
    secondary: bool,
) -> Result<CountList, AnimationError> {
    final_values(frames, mode, secondary)
}

fn fold_values(values: &CountList, keep: &HashSet<&str>) -> CountList {
    let mut result: CountList = Vec::new();
    let mut other = 0_i64;
    for (key, value) in values {
        if keep.contains(key.as_str()) {
            result.push((key.clone(), *value));
        } else {
            other += *value;
        }
    }
    if other != 0 {
        if let Some((_, existing)) = result.iter_mut().find(|(key, _)| key == "Other") {
            *existing = other;
        } else {
            result.push(("Other".to_owned(), other));
        }
    }
    result
}

/// Prepares frames for display and sidecar output.
///
/// Per-meeting charts keep all categories in frame insertion order and ignore
/// `top`, `min_value` and `sort` for ordering. Aggregate charts rank the
/// final values by `(-value, name.to_lowercase())`; `min_value > 0` keeps
/// categories with final value `>= min_value` (precedence over `top`), else
/// `top > 0 && len > top` keeps the top N, else all. When folding occurs each
/// frame keeps the kept keys in original insertion order and sums the rest
/// into `"Other"` only if nonzero; `categories` is the kept keys plus
/// `"Other"` when any frame has a nonzero Other. Ordering is case-insensitive
/// name for `sort == Name`, else by `(-final, lowercase name)` for both
/// `Final` and `Frame`. Colours are assigned at the category's index in
/// `order`: `"Other"` is grey, every other category is `TAB20[index % 20]`.
/// Returned frames are not zero-filled for aggregate categories absent from a
/// frame, matching legacy sidecar rows.
pub fn prepare_frames(
    graph: &str,
    frames: Vec<Frame>,
    mode: AnimationMode,
    top: i64,
    sort: AnimationSort,
    min_value: i64,
) -> Result<PreparedAnimation, AnimationError> {
    check_graph(graph)?;
    if frames.is_empty() {
        return Err(AnimationError::EmptyFrames);
    }
    let per_meeting = matches!(graph, "meetings" | "meetings-positive");
    let mut frames = frames;
    let order: Vec<String>;

    if per_meeting {
        order = frames[0]
            .values
            .iter()
            .map(|(key, _)| key.clone())
            .collect();
    } else {
        let mut finals = final_values(&frames, mode, false)?;
        let mut categories: Vec<String> = finals.iter().map(|(key, _)| key.clone()).collect();
        let mut ranked: Vec<(String, i64)> = finals.clone();
        ranked.sort_by(|left, right| {
            right
                .1
                .cmp(&left.1)
                .then_with(|| left.0.to_lowercase().cmp(&right.0.to_lowercase()))
        });
        let keep_keys: Vec<String> = if min_value > 0 {
            ranked
                .iter()
                .filter(|(_, value)| *value >= min_value)
                .map(|(key, _)| key.clone())
                .collect()
        } else if top > 0 && finals.len() > usize::try_from(top).unwrap_or(usize::MAX) {
            ranked
                .iter()
                .take(usize::try_from(top).unwrap_or(usize::MAX))
                .map(|(key, _)| key.clone())
                .collect()
        } else {
            ranked.iter().map(|(key, _)| key.clone()).collect()
        };
        if keep_keys.len() < finals.len() {
            let keep_set: HashSet<&str> = keep_keys.iter().map(String::as_str).collect();
            for frame in &mut frames {
                frame.values = fold_values(&frame.values, &keep_set);
            }
            let has_other = frames.iter().any(|frame| {
                frame
                    .values
                    .iter()
                    .any(|(key, value)| key == "Other" && *value != 0)
            });
            categories = keep_keys;
            if has_other {
                categories.push("Other".to_owned());
            }
            finals = final_values(&frames, mode, false)?;
        }

        if sort == AnimationSort::Name {
            categories.sort_by_key(|category| category.to_lowercase());
            order = categories;
        } else {
            categories.sort_by(|left, right| {
                let left_value = lookup_count(&finals, left);
                let right_value = lookup_count(&finals, right);
                right_value
                    .cmp(&left_value)
                    .then_with(|| left.to_lowercase().cmp(&right.to_lowercase()))
            });
            order = categories;
        }
    }

    let colors: Vec<RgbColor> = order
        .iter()
        .enumerate()
        .map(|(index, category)| {
            if category == "Other" {
                OTHER_COLOR
            } else {
                TAB20[index % TAB20.len()]
            }
        })
        .collect();

    Ok(PreparedAnimation {
        frames,
        order,
        colors,
    })
}

/// Legacy progress caption for frame `index` of `total`.
pub fn progress_label(mode: AnimationMode, index: usize, total: usize) -> String {
    match mode {
        AnimationMode::Cumulative => {
            format!("cumulative through {}/{}", index + 1, total)
        }
        AnimationMode::Single => format!("{}/{}", index + 1, total),
    }
}

/// Builds renderer frames: each frame zero-fills every category in
/// `prepared.order`, carries `prepared.frames` secondary values (if any)
/// across the same order, and adds the legacy progress caption.
pub fn build_render_frames(prepared: &PreparedAnimation, mode: AnimationMode) -> Vec<RichFrame> {
    let total = prepared.frames.len();
    prepared
        .frames
        .iter()
        .enumerate()
        .map(|(index, frame)| {
            let values: Vec<(String, f64)> = prepared
                .order
                .iter()
                .map(|category| {
                    (
                        category.clone(),
                        lookup_count(&frame.values, category) as f64,
                    )
                })
                .collect();
            let mut rich = RichFrame::new(frame.label.clone(), values)
                .with_caption(progress_label(mode, index, total));
            if let Some(secondary) = &frame.secondary {
                let values: Vec<(String, f64)> = prepared
                    .order
                    .iter()
                    .map(|category| (category.clone(), lookup_count(secondary, category) as f64))
                    .collect();
                rich = rich.with_secondary(values);
            }
            rich
        })
        .collect()
}

fn seconds_to_floor_millis(seconds: f64) -> Result<u32, AnimationError> {
    let millis = (seconds * 1000.0).trunc();
    if !millis.is_finite() || millis < 0.0 || millis > f64::from(u32::MAX) {
        return Err(AnimationError::InvalidTiming {
            reason: format!("{seconds}s does not fit in whole milliseconds"),
        });
    }
    Ok(millis as u32)
}

/// Builds P4-08 rich animation options from recipe options.
///
/// `colors` must be parallel to the prepared base category order. Title
/// resolution, dimensions from `figsize * dpi`, floored millisecond timings,
/// loop/labels/total toggles, per-frame sorting for `sort = frame` and
/// fixed/frame y-scaling follow legacy `animation.render`.
pub fn build_rich_options(
    options: &AnimateOptions,
    source: &str,
    colors: Vec<RgbColor>,
) -> Result<RichAnimationOptions, AnimationError> {
    validate_animation_options(options)?;
    let graph = options.graph.as_str();
    let unclean = options.variant.is_unclean();
    let title = resolve_animation_title(graph, source, unclean, options.title.as_deref())?;
    let figsize = options.figsize.unwrap_or(DEFAULT_ANIMATION_FIGSIZE);
    let dimensions = Dimensions::from_figsize(figsize, options.dpi)?;
    let frame_duration = effective_frame_duration(options)?;
    let frame_duration_ms = seconds_to_floor_millis(frame_duration)?;
    let hold_first_ms = seconds_to_floor_millis(options.hold_first)?;
    let hold_last_ms = seconds_to_floor_millis(options.hold_last)?;
    let mut rich = RichAnimationOptions::new(title, dimensions);
    rich.x_label = None;
    rich.y_label = Some("Contributions".to_owned());
    rich.frame_duration_ms = frame_duration_ms;
    rich.hold_first_ms = hold_first_ms;
    rich.hold_last_ms = hold_last_ms;
    rich.loop_forever = !options.no_loop;
    rich.colors = colors;
    rich.show_labels = !options.no_labels;
    rich.total_annotation = true;
    rich.sort_by_frame = options.sort == AnimationSort::Frame;
    rich.scale = options.scale;
    rich.series_name = "value".to_owned();
    Ok(rich)
}

/// Formats a floating metadata value using Python `str(float)` conventions
/// (`1.0` rather than `1`) so sidecars match legacy text exactly.
fn python_float_string(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "inf".to_owned()
        } else {
            "-inf".to_owned()
        };
    }
    let text = format!("{value:?}");
    let Some(position) = text.find('e') else {
        return text;
    };
    let (mantissa, exponent) = text.split_at(position);
    let Ok(exponent) = exponent[1..].parse::<i32>() else {
        return text;
    };
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.abs())
}

fn format_general(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if !value.is_finite() {
        return value.to_string();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let abs = value.abs();
    let scientific = format!("{abs:.5e}");
    let (mantissa, exponent_text) = scientific
        .split_once('e')
        .expect("Rust scientific formatting always contains `e`");
    let exponent: i32 = exponent_text.parse().expect("valid scientific exponent");
    let digits_all: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let trimmed = digits_all.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };

    if !(-4..6).contains(&exponent) {
        let mut result = String::from(sign);
        let mut chars = digits.chars();
        if let Some(first) = chars.next() {
            result.push(first);
        }
        let rest: String = chars.collect();
        if !rest.is_empty() {
            result.push('.');
            result.push_str(&rest);
        }
        if exponent >= 0 {
            result.push_str(&format!("e+{exponent:02}"));
        } else {
            result.push_str(&format!("e-{:02}", -exponent));
        }
        return result;
    }

    let decimal_pos = exponent + 1;
    let mut result = String::from(sign);
    if decimal_pos <= 0 {
        result.push_str("0.");
        for _ in 0..(-decimal_pos) {
            result.push('0');
        }
        result.push_str(digits);
    } else if decimal_pos as usize >= digits.len() {
        result.push_str(digits);
        for _ in 0..(decimal_pos as usize - digits.len()) {
            result.push('0');
        }
    } else {
        let position = decimal_pos as usize;
        result.push_str(&digits[..position]);
        result.push('.');
        result.push_str(&digits[position..]);
    }
    result
}

/// Legacy sidecar table rows (`frame,meeting,series,category,value`):
/// 1-based frame numbers, primary rows in frame insertion order then
/// secondary rows, integer values as strings, no zero-filling for absent
/// aggregate categories.
pub fn frame_data_rows(frames: &[Frame]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        let number = (index + 1).to_string();
        for (category, value) in &frame.values {
            rows.push(vec![
                number.clone(),
                frame.label.clone(),
                frame.primary_name.clone(),
                category.clone(),
                value.to_string(),
            ]);
        }
        if let Some(secondary) = &frame.secondary {
            for (category, value) in secondary {
                rows.push(vec![
                    number.clone(),
                    frame.label.clone(),
                    frame.secondary_name.clone(),
                    category.clone(),
                    value.to_string(),
                ]);
            }
        }
    }
    rows
}

fn csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_owned()
    }
}

/// Raw `--save-data` CSV text: exact legacy header and rows, LF line endings.
pub fn frame_data_csv(frames: &[Frame]) -> String {
    let mut output = String::from("frame,meeting,series,category,value\n");
    for row in frame_data_rows(frames) {
        for (index, field) in row.iter().enumerate() {
            if index > 0 {
                output.push(',');
            }
            output.push_str(&csv_field(field));
        }
        output.push('\n');
    }
    output
}

/// Builds the exact animation sidecar for prepared frames.
///
/// Metadata order after the shared header (`chart_class`
/// `"{graph}_timeline"`, `kind` `animation_timeline`, description from
/// `DESCRIPTIONS`, `image_file` at write time) is: `variant`, `source`,
/// `chart_type`, `mode`, `top`, optional nonzero `min_value`, `sort`,
/// `scale`, `frame_duration_s`, `hold_first_s`, `hold_last_s`, `loop`,
/// `labels_shown`, `title`, `dpi`, `figsize`, `frames_count`,
/// `meetings_count`, `meetings_first`, `meetings_last`, `meetings`,
/// `data_format`, and optional trailing `source_filter`.
#[allow(clippy::too_many_arguments)]
pub fn build_animation_sidecar(
    graph: &str,
    frames: &[Frame],
    options: &AnimateOptions,
    mode: AnimationMode,
    source: &str,
    title: &str,
    figsize: (f64, f64),
    source_filter: Option<&str>,
) -> Result<StatsSidecar, AnimationError> {
    check_graph(graph)?;
    let min_value = effective_min_value(graph, options)?;
    let frame_duration = effective_frame_duration(options)?;
    let labels: Vec<String> = frames.iter().map(|frame| frame.label.clone()).collect();
    let mut sidecar = StatsSidecar::new(format!("{graph}_timeline")).with_kind(ANIMATION_KIND);
    sidecar.push_setting("variant", options.variant.as_str())?;
    sidecar.push_setting("source", source)?;
    sidecar.push_setting(
        "chart_type",
        if graph == "meetings-positive" {
            "bar_overlay_positive"
        } else {
            "bar"
        },
    )?;
    sidecar.push_setting("mode", mode.as_str())?;
    sidecar.push_setting("top", SidecarValue::from(options.top))?;
    if min_value != 0 {
        sidecar.push_setting("min_value", SidecarValue::from(min_value))?;
    }
    sidecar.push_setting("sort", options.sort.as_str())?;
    sidecar.push_setting("scale", animation_scale_as_str(options.scale))?;
    sidecar.push_setting(
        "frame_duration_s",
        SidecarValue::text(python_float_string(frame_duration)),
    )?;
    sidecar.push_setting(
        "hold_first_s",
        SidecarValue::text(python_float_string(options.hold_first)),
    )?;
    sidecar.push_setting(
        "hold_last_s",
        SidecarValue::text(python_float_string(options.hold_last)),
    )?;
    sidecar.push_setting("loop", SidecarValue::from(!options.no_loop))?;
    sidecar.push_setting("labels_shown", SidecarValue::from(!options.no_labels))?;
    sidecar.push_setting("title", title)?;
    sidecar.push_setting("dpi", SidecarValue::from(options.dpi))?;
    sidecar.push_setting("figsize", format_figsize(figsize))?;
    sidecar.push_setting("frames_count", SidecarValue::from(frames.len()))?;
    sidecar.push_setting("meetings_count", SidecarValue::from(labels.len()))?;
    sidecar.push_setting(
        "meetings_first",
        labels.first().cloned().unwrap_or_default(),
    )?;
    sidecar.push_setting("meetings_last", labels.last().cloned().unwrap_or_default())?;
    sidecar.push_setting("meetings", SidecarValue::list(labels))?;
    sidecar.push_setting("data_format", ANIMATION_DATA_FORMAT)?;
    if let Some(filter) = source_filter {
        sidecar.push_setting("source_filter", filter)?;
    }
    sidecar.set_columns(["frame", "meeting", "series", "category", "value"])?;
    for row in frame_data_rows(frames) {
        sidecar.push_row(row)?;
    }
    Ok(sidecar)
}

/// Output GIF path: explicit `--output` or `<graph>_timeline.gif`, with the
/// extension forced to `.gif` (case-insensitive suffix check).
pub fn animation_output_path(
    graph: &str,
    options: &AnimateOptions,
) -> Result<PathBuf, AnimationError> {
    check_graph(graph)?;
    let output = options
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{graph}_timeline.gif")));
    let is_gif = output
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("gif"));
    Ok(if is_gif {
        output
    } else {
        output.with_extension("gif")
    })
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn resolve_path_lenient(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            return canonical_parent.join(name);
        }
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    normalize_path_lexically(&absolute)
}

fn render_animation_with_metrics(
    entries: &[MeetingEntry],
    metrics: &[MeetingMetrics],
    options: &AnimateOptions,
    source: &ResolvedSource,
) -> Result<AnimationOutput, AnimationError> {
    let graph = options.graph.as_str();
    let min_value = effective_min_value(graph, options)?;
    let frames = build_frames(graph, entries, metrics, options.mode)?;
    let prepared = prepare_frames(
        graph,
        frames,
        options.mode,
        options.top,
        options.sort,
        min_value,
    )?;
    let output_path = animation_output_path(graph, options)?;
    let unclean = options.variant.is_unclean();
    let title = resolve_animation_title(graph, &source.label, unclean, options.title.as_deref())?;
    let figsize = options.figsize.unwrap_or(DEFAULT_ANIMATION_FIGSIZE);
    let frame_duration = effective_frame_duration(options)?;

    if options.dry_run {
        let info = DryRunInfo {
            graph: graph.to_owned(),
            source: source.label.clone(),
            mode: options.mode,
            meetings_count: prepared.frames.len(),
            first_label: prepared
                .frames
                .first()
                .map(|frame| frame.label.clone())
                .unwrap_or_default(),
            last_label: prepared
                .frames
                .last()
                .map(|frame| frame.label.clone())
                .unwrap_or_default(),
            frames: prepared.frames.len(),
            frame_duration_s: frame_duration,
            hold_last_s: options.hold_last,
            hold_first_s: options.hold_first,
            total_duration_s: prepared.frames.len() as f64 * frame_duration
                + options.hold_last
                + options.hold_first,
            output: output_path.clone(),
        };
        return Ok(AnimationOutput {
            graph: graph.to_owned(),
            source: source.label.clone(),
            variant: options.variant,
            mode: options.mode,
            output_path,
            sidecar_path: None,
            save_data_path: None,
            dry_run: Some(info),
        });
    }

    let rich_frames = build_render_frames(&prepared, options.mode);
    let rich_options = build_rich_options(options, &source.label, prepared.colors.clone())?;
    let gif = render_rich_bar_gif(&rich_frames, &rich_options)?;

    let mut save_data_path = None;
    if let Some(explicit) = &options.save_data {
        let sidecar_target = chart_sidecar_path(&output_path);
        if resolve_path_lenient(explicit) != resolve_path_lenient(&sidecar_target) {
            let csv = frame_data_csv(&prepared.frames);
            atomic_write_create_parents(explicit, csv.as_bytes())?;
            save_data_path = Some(explicit.clone());
        }
    }

    let mut sidecar_path = None;
    if options.no_data {
        atomic_write_create_parents(&output_path, &gif)?;
    } else {
        let sidecar = build_animation_sidecar(
            graph,
            &prepared.frames,
            options,
            options.mode,
            &source.label,
            &title,
            figsize,
            Some(&source.pattern),
        )?;
        sidecar_path = Some(sidecar.write_image_and_sidecar(&output_path, &gif)?);
    }

    Ok(AnimationOutput {
        graph: graph.to_owned(),
        source: source.label.clone(),
        variant: options.variant,
        mode: options.mode,
        output_path,
        sidecar_path,
        save_data_path,
        dry_run: None,
    })
}

/// Runs the `animate` recipe on already-loaded meeting entries and workbooks.
///
/// Selection (`from`/`to`/`last`/`step`) is applied to entries and matching
/// metrics; clean/unclean metrics are loaded through `load_metrics`. Dry runs
/// validate, build and prepare frames, then return the summary without
/// rendering GIF bytes or writing any files (including `--save-data`).
pub fn render_animation(
    entries: &[MeetingEntry],
    workbooks: &[TdocWorkbook],
    options: &AnimateOptions,
) -> Result<AnimationOutput, AnimationError> {
    let source = validate_and_resolve(options)?;
    if entries.len() != workbooks.len() {
        return Err(AnimationError::CountMismatch {
            meetings: entries.len(),
            workbooks: workbooks.len(),
        });
    }
    let selection = MeetingSelection {
        from: options.from.clone(),
        to: options.to.clone(),
        last: options.last,
        step: options.step,
    };
    let indices = select_indices(entries, &selection).map_err(map_selector_error)?;
    let selected_entries: Vec<MeetingEntry> = indices
        .iter()
        .map(|&index| entries[index].clone())
        .collect();
    let selected_workbooks: Vec<TdocWorkbook> = indices
        .iter()
        .map(|&index| workbooks[index].clone())
        .collect();
    let selected_metrics = load_metrics(&selected_workbooks, &source.pattern, options.variant)?;
    render_animation_with_metrics(&selected_entries, &selected_metrics, options, &source)
}

/// Loads the meeting registry/workbooks from `data_dir`, applies selection
/// before loading workbooks, and runs the `animate` recipe.
pub fn render_animation_from_directory(
    data_dir: &Path,
    registry: Option<&Path>,
    options: &AnimateOptions,
) -> Result<AnimationOutput, AnimationError> {
    let source = validate_and_resolve(options)?;
    let entries = crate::sa3::meetings::read_registry(data_dir, registry)?;
    let selection = MeetingSelection {
        from: options.from.clone(),
        to: options.to.clone(),
        last: options.last,
        step: options.step,
    };
    let selected: Vec<MeetingEntry> = select_range(&entries, &selection)
        .map_err(map_selector_error)?
        .into_iter()
        .cloned()
        .collect();
    let loaded = load_meetings(&selected, data_dir)?;
    let workbooks: Vec<TdocWorkbook> = loaded.into_iter().map(|loaded| loaded.workbook).collect();
    let metrics = load_metrics(&workbooks, &source.pattern, options.variant)?;
    render_animation_with_metrics(&selected, &metrics, options, &source)
}

/// Runs the clean-variant default animations for all seven chart keys into
/// `output_dir` (`<key>_timeline.gif`, dpi 120, figsize 12x7, sidecars
/// enabled, source `bsi`, legacy animation defaults).
pub fn render_all_animations(
    entries: &[MeetingEntry],
    workbooks: &[TdocWorkbook],
    output_dir: &Path,
) -> Result<Vec<AnimationOutput>, AnimationError> {
    if entries.len() != workbooks.len() {
        return Err(AnimationError::CountMismatch {
            meetings: entries.len(),
            workbooks: workbooks.len(),
        });
    }
    let source = resolve_source_checked("bsi")?;
    let metrics = load_metrics(workbooks, &source.pattern, StaticVariant::Clean)?;
    let mut outputs = Vec::with_capacity(ANIMATION_CHART_KEYS.len());
    for key in ANIMATION_CHART_KEYS {
        let options = AnimateOptions {
            graph: (*key).to_owned(),
            output: Some(output_dir.join(format!("{key}_timeline.gif"))),
            ..AnimateOptions::default()
        };
        validate_animation_options(&options)?;
        outputs.push(render_animation_with_metrics(
            entries, &metrics, &options, &source,
        )?);
    }
    Ok(outputs)
}

/// Directory-loading wrapper for [`render_all_animations`].
pub fn render_all_animations_from_directory(
    data_dir: &Path,
    registry: Option<&Path>,
    output_dir: &Path,
) -> Result<Vec<AnimationOutput>, AnimationError> {
    let entries = crate::sa3::meetings::read_registry(data_dir, registry)?;
    let loaded = load_meetings(&entries, data_dir)?;
    let workbooks: Vec<TdocWorkbook> = loaded.into_iter().map(|loaded| loaded.workbook).collect();
    render_all_animations(&entries, &workbooks, output_dir)
}
