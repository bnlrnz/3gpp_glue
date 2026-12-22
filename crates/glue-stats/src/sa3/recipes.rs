//! SA3 chart recipes ported from `stats.py` (`cmd_plot`, `cmd_single` and
//! the static-chart portion of `cmd_all`).
//!
//! - [`render_static_charts`] (`plot`): validates `--only`/`--skip` against
//!   [`STATIC_CHART_KEYS`] in legacy order, resolves `--source` presets or
//!   regexes, computes clean/unclean metrics for the selected variants and
//!   writes the selected charts as PNG plus deterministic `.txt` sidecars
//!   (`write_data = false` corresponds to `--no-data`). `top` is accepted
//!   and ignored, matching the legacy `--top` compatibility option.
//! - [`render_single_charts`] (`single`): clean-only single-meeting
//!   `single-wi` and `single-agenda` charts with the meeting's final stem
//!   (for example `contributions_per_WI_TDoc_List_Meeting_SA3#126.png`).
//! - [`render_all_static`]: all seven static charts for both clean and
//!   unclean variants with legacy `all` defaults (dpi 300, default figure
//!   sizes, data sidecars enabled, `top = 15` ignored). Animations live in
//!   [`crate::sa3::animation`] (re-exported below); attendance/country
//!   outputs are rendered by later recipes.
//!
//! No functions print to stdout/stderr, and writes are atomic through
//! `glue_core::fs`/`StatsSidecar`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regex::Regex;

use crate::sa3::config::{compile_regex, ResolvedSource};
use crate::sa3::descriptions::STATIC_CHART_KEYS;
use crate::sa3::meetings::{load_meetings, read_registry, MeetingEntry, TdocWorkbook};
use crate::sa3::metrics::{compute_meeting_with_regex, MeetingMetrics};
use crate::sa3::static_charts::{
    build_single_charts, build_static_chart, resolve_source_checked, StaticChartLayout,
    StaticChartOutput, StaticChartRequest, StaticVariant, VariantSelection, DEFAULT_STATIC_DPI,
};
use crate::sa3::{Sa3Error, StaticChartError};

pub use crate::sa3::animation::{
    render_all_animations, render_all_animations_from_directory, render_animation,
    render_animation_from_directory, AnimateOptions, AnimationError, AnimationOutput, DryRunInfo,
};

/// Options for the `plot` recipe (`PlotOptions` default mirrors the CLI
/// `plot` parser defaults).
#[derive(Debug, Clone, PartialEq)]
pub struct PlotOptions {
    /// `--variant clean|unclean|both` (default `both`).
    pub variant: VariantSelection,
    /// `--only` comma-separated chart keys (each element may also contain
    /// commas; whitespace/empty items are ignored).
    pub only: Option<Vec<String>>,
    /// `--skip` comma-separated chart keys.
    pub skip: Option<Vec<String>>,
    /// `--output-dir` (default `.`).
    pub output_dir: PathBuf,
    /// `--dpi` (default 300).
    pub dpi: u32,
    /// `--figsize WIDTHxHEIGHT` (default per-chart: 10x7 meetings, 10x6
    /// other static charts).
    pub figsize: Option<(f64, f64)>,
    /// `--source` preset (`bsi`, `huawei`) or a custom regex (default `bsi`).
    pub source: String,
    /// `--top` compatibility option, accepted and ignored by static charts
    /// (default 15).
    pub top: i64,
    /// Whether to write `.txt` sidecars (inverse of `--no-data`; default
    /// `true`).
    pub write_data: bool,
}

impl Default for PlotOptions {
    fn default() -> Self {
        Self {
            variant: VariantSelection::Both,
            only: None,
            skip: None,
            output_dir: PathBuf::from("."),
            dpi: DEFAULT_STATIC_DPI,
            figsize: None,
            source: "bsi".to_owned(),
            top: 15,
            write_data: true,
        }
    }
}

/// Options for the `single` recipe.
#[derive(Debug, Clone, PartialEq)]
pub struct SingleOptions {
    /// `--output-dir` (default `.`).
    pub output_dir: PathBuf,
    /// `--dpi` (default 300).
    pub dpi: u32,
    /// `--source` preset or regex (default `bsi`).
    pub source: String,
}

impl Default for SingleOptions {
    fn default() -> Self {
        Self {
            output_dir: PathBuf::from("."),
            dpi: DEFAULT_STATIC_DPI,
            source: "bsi".to_owned(),
        }
    }
}

/// Parses a legacy `--figsize` string (`WIDTHxHEIGHT`, case-insensitive `x`,
/// e.g. `12x7`).
pub fn parse_figsize(value: &str) -> Result<(f64, f64), StaticChartError> {
    let lowered = value.to_lowercase();
    let parts: Vec<&str> = lowered.split('x').collect();
    if parts.len() != 2 {
        return Err(StaticChartError::InvalidFigsize(value.to_owned()));
    }
    let width = parts[0]
        .trim()
        .parse::<f64>()
        .map_err(|_| StaticChartError::InvalidFigsize(value.to_owned()))?;
    let height = parts[1]
        .trim()
        .parse::<f64>()
        .map_err(|_| StaticChartError::InvalidFigsize(value.to_owned()))?;
    Ok((width, height))
}

fn key_set(items: Option<&[String]>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if let Some(values) = items {
        for value in values {
            for item in value.split(',') {
                let trimmed = item.trim();
                if !trimmed.is_empty() {
                    keys.insert(trimmed.to_owned());
                }
            }
        }
    }
    keys
}

fn selected_static_keys(options: &PlotOptions) -> Result<Vec<&'static str>, StaticChartError> {
    let requested = key_set(options.only.as_deref());
    let skipped = key_set(options.skip.as_deref());
    let mut unknown: Vec<String> = requested
        .union(&skipped)
        .filter(|key| !STATIC_CHART_KEYS.contains(&key.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(StaticChartError::UnknownCharts(unknown.join(", ")));
    }
    let keys: Vec<&'static str> = STATIC_CHART_KEYS
        .iter()
        .copied()
        .filter(|key| (requested.is_empty() || requested.contains(*key)) && !skipped.contains(*key))
        .collect();
    if keys.is_empty() {
        return Err(StaticChartError::NoChartsSelected);
    }
    Ok(keys)
}

fn validate_plot_selection(
    options: &PlotOptions,
) -> Result<(Vec<&'static str>, ResolvedSource), StaticChartError> {
    let keys = selected_static_keys(options)?;
    let source = resolve_source_checked(&options.source)?;
    Ok((keys, source))
}

fn load_metrics_with_regex(
    workbooks: &[TdocWorkbook],
    source_regex: &Regex,
    variant: StaticVariant,
) -> Result<Vec<MeetingMetrics>, StaticChartError> {
    workbooks
        .iter()
        .map(|workbook| {
            Ok(compute_meeting_with_regex(
                workbook,
                source_regex,
                variant.is_unclean(),
            )?)
        })
        .collect()
}

/// Computes per-meeting metrics for one variant from loaded workbooks using
/// a source regex pattern/preset value.
pub fn load_metrics(
    workbooks: &[TdocWorkbook],
    source_regex: &str,
    variant: StaticVariant,
) -> Result<Vec<MeetingMetrics>, StaticChartError> {
    let compiled = compile_regex(source_regex).map_err(|error| match error {
        Sa3Error::InvalidRegex {
            pattern, message, ..
        } => StaticChartError::InvalidSource {
            value: source_regex.to_owned(),
            pattern,
            message,
        },
        other => StaticChartError::Sa3(other),
    })?;
    load_metrics_with_regex(workbooks, &compiled, variant)
}

/// Runs the `plot` recipe on already-loaded meeting entries and workbooks.
///
/// Outputs are returned in legacy order: variants in [`VariantSelection`]
/// order (clean then unclean for `both`), and within each variant the chart
/// keys in [`STATIC_CHART_KEYS`] order.
pub fn render_static_charts(
    entries: &[MeetingEntry],
    workbooks: &[TdocWorkbook],
    options: &PlotOptions,
) -> Result<Vec<StaticChartOutput>, StaticChartError> {
    let (keys, resolved_source) = validate_plot_selection(options)?;
    if entries.len() != workbooks.len() {
        return Err(StaticChartError::WorkbookCountMismatch {
            meetings: entries.len(),
            workbooks: workbooks.len(),
        });
    }
    let layout = StaticChartLayout {
        dpi: options.dpi,
        figsize: options.figsize,
    };
    let variants = options.variant.variants();
    let mut metrics_by_variant: Vec<(StaticVariant, Vec<MeetingMetrics>)> =
        Vec::with_capacity(variants.len());
    for variant in variants {
        let metrics = load_metrics_with_regex(workbooks, &resolved_source.regex, variant)?;
        metrics_by_variant.push((variant, metrics));
    }
    let mut outputs = Vec::new();
    for (variant, metrics) in &metrics_by_variant {
        for key in &keys {
            let request = StaticChartRequest {
                key,
                meetings: entries,
                metrics,
                variant: *variant,
                source: &resolved_source.label,
                source_filter: Some(&resolved_source.pattern),
                layout,
            };
            let chart = build_static_chart(&request)?;
            outputs.push(chart.render_to(&options.output_dir, options.write_data)?);
        }
    }
    Ok(outputs)
}

/// Loads the meeting registry and workbooks from `data_dir` and runs the
/// `plot` recipe.
pub fn plot_from_directory(
    data_dir: &Path,
    registry: Option<&Path>,
    options: &PlotOptions,
) -> Result<Vec<StaticChartOutput>, StaticChartError> {
    // Match legacy CLI validation order: keys, then source, then registry and
    // workbook loading.
    validate_plot_selection(options)?;
    let entries = read_registry(data_dir, registry)?;
    let loaded = load_meetings(&entries, data_dir)?;
    let workbooks: Vec<TdocWorkbook> = loaded.into_iter().map(|loaded| loaded.workbook).collect();
    render_static_charts(&entries, &workbooks, options)
}

/// Runs the static-chart part of the `all` recipe: all seven static charts
/// for clean and unclean variants, dpi 300, default figure sizes, `.txt`
/// sidecars enabled and `top = 15` (ignored).
pub fn render_all_static(
    entries: &[MeetingEntry],
    workbooks: &[TdocWorkbook],
    output_dir: &Path,
) -> Result<Vec<StaticChartOutput>, StaticChartError> {
    let options = PlotOptions {
        output_dir: output_dir.to_path_buf(),
        ..PlotOptions::default()
    };
    render_static_charts(entries, workbooks, &options)
}

/// Directory-loading wrapper for [`render_all_static`].
pub fn render_all_static_from_directory(
    data_dir: &Path,
    registry: Option<&Path>,
    output_dir: &Path,
) -> Result<Vec<StaticChartOutput>, StaticChartError> {
    let options = PlotOptions {
        output_dir: output_dir.to_path_buf(),
        ..PlotOptions::default()
    };
    plot_from_directory(data_dir, registry, &options)
}

/// Runs the `single` recipe on an already-loaded workbook: clean metadata
/// plus `single-wi` and `single-agenda` PNG/sidecar pairs.
pub fn render_single_charts(
    workbook: &TdocWorkbook,
    file_path: &Path,
    entry: Option<&MeetingEntry>,
    options: &SingleOptions,
) -> Result<Vec<StaticChartOutput>, StaticChartError> {
    let charts = build_single_charts(workbook, file_path, entry, &options.source, options.dpi)?;
    charts
        .iter()
        .map(|chart| chart.render_to(&options.output_dir, true))
        .collect()
}

/// Loads one meeting workbook (resolved against `data_dir`), matches its
/// basename in the registry for label/date metadata (falling back to the
/// filename-derived label) and runs the `single` recipe.
pub fn render_single_from_directory(
    file_path: &Path,
    data_dir: &Path,
    registry: Option<&Path>,
    options: &SingleOptions,
) -> Result<Vec<StaticChartOutput>, StaticChartError> {
    let path = if file_path.is_absolute() {
        file_path.to_path_buf()
    } else {
        data_dir.join(file_path)
    };
    if !path.exists() {
        return Err(Sa3Error::MeetingNotFound { path }.into());
    }
    let entries = read_registry(data_dir, registry)?;
    let file_name = path.file_name();
    let entry = entries
        .iter()
        .find(|entry| entry.file.file_name() == file_name);
    let workbook = TdocWorkbook::load(&path)?;
    render_single_charts(&workbook, &path, entry, options)
}
