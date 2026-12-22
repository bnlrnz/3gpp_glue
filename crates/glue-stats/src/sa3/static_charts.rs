//! Static SA3 contribution charts ported from `gppstats/charts.py`
//! (`render_meetings`, `render_meetings_positive`, `render_chart`,
//! `save_bar`) and the single-meeting charts in `stats.py::cmd_single`.
//!
//! Builders produce data-level [`StaticChart`] values (plot spec, pixel
//! dimensions, file name and exact [`StatsSidecar`] table) that can be
//! inspected in tests without touching disk. Rendering delegates to the
//! P4-08 `render_static_bar_png_sized` /
//! `render_static_overlay_png_sized` primitives with deterministic dimensions
//! computed from `figsize * dpi`.
//!
//! Static chart defaults:
//! - `meetings` / `meetings-positive`: figsize `10x7`, no `title` setting,
//!   settings end with `chart_type`, `dpi`, `figsize`.
//! - `spec`/`wi`/`scas`/`delegate`/`coop`: figsize `10x6`, `save_bar`
//!   settings `title`, `dpi`, `figsize`, `sorted_descending`, then the
//!   legacy base settings (`variant`, `source`, `meetings_count`,
//!   `meetings_first`, `meetings_last`, `meetings`, optional
//!   `source_filter`).
//! - `single-wi` / `single-agenda`: clean only, figsize `10x6`, kind
//!   `single_meeting_chart`, same-stem file names based on the meeting
//!   workbook's final stem, hardcoded `BSI-Contributions` WI column, and
//!   `single-wi`/`single-agenda` descriptions.
//!
//! The intentional clean revision filtering lives in
//! [`crate::sa3::metrics`]; these renderers simply consume the clean or
//! unclean metrics they are given.

use std::path::Path;

use crate::render::{
    render_static_bar_png_sized, render_static_overlay_png_sized, ChartSpec, Dimensions,
    OverlayBarSpec, OverlayCategory, STATIC_DPI,
};
use crate::sa3::config::{resolve_source, ResolvedSource, DELEGATES};
use crate::sa3::descriptions::STATIC_CHART_KEYS;
use crate::sa3::meetings::{label_from_file, MeetingEntry, TdocWorkbook};
use crate::sa3::metrics::{
    compute_meeting_with_regex, merge_case_variants, sum_dicts, CountList, MeetingMetrics,
};
use crate::sa3::sidecar::{SidecarValue, StatsSidecar};
use crate::sa3::{Sa3Error, StaticChartError};

/// Sidecar `kind` for static charts.
pub const STATIC_CHART_KIND: &str = crate::render::STATIC_CHART_KIND;

/// Sidecar `kind` for single-meeting charts.
pub const SINGLE_MEETING_CHART_KIND: &str = "single_meeting_chart";

/// Default static dpi (300) matching legacy CLI defaults.
pub const DEFAULT_STATIC_DPI: u32 = STATIC_DPI;

/// Default figure size for `meetings` and `meetings-positive`.
pub const DEFAULT_MEETINGS_FIGSIZE: (f64, f64) = (10.0, 7.0);

/// Default figure size for all other static and single-meeting charts.
pub const DEFAULT_STATIC_FIGSIZE: (f64, f64) = (10.0, 6.0);

/// Clean/unclean metric variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StaticVariant {
    /// Excludes revised TDocs from every metric (intentional uniform change).
    Clean,
    /// Includes revised TDocs everywhere.
    Unclean,
}

impl StaticVariant {
    /// Legacy variant name (`clean` or `unclean`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Unclean => "unclean",
        }
    }

    /// True for [`StaticVariant::Unclean`].
    pub fn is_unclean(self) -> bool {
        matches!(self, Self::Unclean)
    }

    /// Parses `clean` or `unclean`.
    pub fn parse(value: &str) -> Result<Self, StaticChartError> {
        match value {
            "clean" => Ok(Self::Clean),
            "unclean" => Ok(Self::Unclean),
            other => Err(StaticChartError::UnknownVariant(other.to_owned())),
        }
    }
}

/// `--variant` selection: `clean`, `unclean` or `both`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VariantSelection {
    /// Clean only.
    Clean,
    /// Unclean only.
    Unclean,
    /// Clean then unclean (legacy order).
    Both,
}

impl VariantSelection {
    /// Parses `clean`, `unclean` or `both`.
    pub fn parse(value: &str) -> Result<Self, StaticChartError> {
        match value {
            "clean" => Ok(Self::Clean),
            "unclean" => Ok(Self::Unclean),
            "both" => Ok(Self::Both),
            other => Err(StaticChartError::UnknownVariant(other.to_owned())),
        }
    }

    /// Legacy name (`clean`, `unclean`, `both`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Unclean => "unclean",
            Self::Both => "both",
        }
    }

    /// Variants in legacy recipe order.
    pub fn variants(self) -> Vec<StaticVariant> {
        match self {
            Self::Clean => vec![StaticVariant::Clean],
            Self::Unclean => vec![StaticVariant::Unclean],
            Self::Both => vec![StaticVariant::Clean, StaticVariant::Unclean],
        }
    }
}

/// Legacy `_prefix(unclean)`: image/sidecar file prefix.
pub fn unclean_prefix(unclean: bool) -> &'static str {
    if unclean {
        "unclean_"
    } else {
        ""
    }
}

/// Legacy `_column_prefix(unclean)`: CSV column prefix.
pub fn column_prefix(unclean: bool) -> &'static str {
    if unclean {
        "unclean"
    } else {
        ""
    }
}

/// Legacy `_source_column(source)`: source name for `BSI`/`Huawei`, else
/// `Selected`.
pub fn source_column_name(source: &str) -> &str {
    if source == "BSI" || source == "Huawei" {
        source
    } else {
        "Selected"
    }
}

/// Legacy `_title(unclean, text)`.
pub fn prefixed_title(unclean: bool, text: &str) -> String {
    if unclean {
        format!("[unclean] {text}")
    } else {
        text.to_owned()
    }
}

/// Formats a `(width, height)` figure size like Python's `f"{w:g}x{h:g}"`.
pub fn format_figsize(figsize: (f64, f64)) -> String {
    format!(
        "{}x{}",
        format_general_value(figsize.0),
        format_general_value(figsize.1)
    )
}

fn format_general_value(value: f64) -> String {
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
    let digits_all: String = mantissa.chars().filter(|ch| *ch != '.').collect();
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

/// Visual plot family for a built static chart.
#[derive(Debug, Clone, PartialEq)]
pub enum StaticPlot {
    /// Standard bar chart rendered with `render_static_bar_png_sized`.
    Bar(ChartSpec),
    /// Overlay-positive chart rendered with `render_static_overlay_png_sized`.
    OverlayPositive(OverlayBarSpec),
}

/// Fully described static chart ready to render or inspect.
#[derive(Debug, Clone, PartialEq)]
pub struct StaticChart {
    /// Chart class/key (`meetings`, `spec`, `single-wi`, ...).
    pub key: String,
    /// Clean/unclean variant.
    pub variant: StaticVariant,
    /// Output image file name (includes `unclean_` prefix where applicable).
    pub file_name: String,
    /// DPI recorded in the sidecar and used for pixel dimensions.
    pub dpi: u32,
    /// Pixel canvas dimensions derived from `figsize * dpi`.
    pub dimensions: Dimensions,
    /// Plot data/title/labels.
    pub plot: StaticPlot,
    /// Exact sidecar metadata and CSV table.
    pub sidecar: StatsSidecar,
}

/// Paths produced by writing one chart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticChartOutput {
    /// Chart class/key.
    pub chart_class: String,
    /// Variant written.
    pub variant: StaticVariant,
    /// Written PNG path under the output directory.
    pub image_path: std::path::PathBuf,
    /// Written sidecar path, or `None` when data writing was disabled.
    pub sidecar_path: Option<std::path::PathBuf>,
}

impl StaticChart {
    /// Renders deterministic PNG bytes without writing files.
    pub fn render_png(&self) -> Result<Vec<u8>, StaticChartError> {
        match &self.plot {
            StaticPlot::Bar(spec) => Ok(render_static_bar_png_sized(spec, self.dimensions)?),
            StaticPlot::OverlayPositive(spec) => {
                Ok(render_static_overlay_png_sized(spec, self.dimensions)?)
            }
        }
    }

    /// Renders and atomically writes the PNG (and, when `write_data`, the
    /// same-stem `.txt` sidecar) under `output_dir`.
    pub fn render_to(
        &self,
        output_dir: &Path,
        write_data: bool,
    ) -> Result<StaticChartOutput, StaticChartError> {
        let png = self.render_png()?;
        let image_path = output_dir.join(&self.file_name);
        let sidecar_path = if write_data {
            Some(self.sidecar.write_image_and_sidecar(&image_path, &png)?)
        } else {
            glue_core::fs::atomic_write_create_parents(&image_path, &png)?;
            None
        };
        Ok(StaticChartOutput {
            chart_class: self.sidecar.chart_class.clone(),
            variant: self.variant,
            image_path,
            sidecar_path,
        })
    }
}

/// DPI and optional figure-size override for static chart builders.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticChartLayout {
    /// DPI (legacy default 300).
    pub dpi: u32,
    /// Optional `(width_in, height_in)` override.
    pub figsize: Option<(f64, f64)>,
}

impl Default for StaticChartLayout {
    fn default() -> Self {
        Self {
            dpi: DEFAULT_STATIC_DPI,
            figsize: None,
        }
    }
}

/// Inputs to [`build_static_chart`].
#[derive(Debug, Clone, Copy)]
pub struct StaticChartRequest<'a> {
    /// Static chart key from [`STATIC_CHART_KEYS`].
    pub key: &'a str,
    /// Meeting entries in timeline order (labels drive settings/axes).
    pub meetings: &'a [MeetingEntry],
    /// Metrics matching `meetings` one-to-one.
    pub metrics: &'a [MeetingMetrics],
    /// Clean/unclean variant (drives file prefix/titles/columns).
    pub variant: StaticVariant,
    /// Resolved source label (for example `BSI`, `Huawei` or a custom value).
    pub source: &'a str,
    /// Optional resolved source regex added as `source_filter` setting.
    pub source_filter: Option<&'a str>,
    /// DPI and figure-size options.
    pub layout: StaticChartLayout,
}

pub(crate) fn resolve_source_checked(value: &str) -> Result<ResolvedSource, StaticChartError> {
    resolve_source(value).map_err(|error| match error {
        Sa3Error::InvalidRegex {
            pattern, message, ..
        } => StaticChartError::InvalidSource {
            value: value.to_owned(),
            pattern,
            message,
        },
        other => StaticChartError::Sa3(other),
    })
}

fn base_settings(
    meetings: &[MeetingEntry],
    variant: StaticVariant,
    source: &str,
    source_filter: Option<&str>,
) -> Vec<(String, SidecarValue)> {
    let labels: Vec<String> = meetings
        .iter()
        .map(|meeting| meeting.label.clone())
        .collect();
    let meetings_first = labels.first().cloned().unwrap_or_default();
    let meetings_last = labels.last().cloned().unwrap_or_default();
    let mut settings = vec![
        (
            "variant".to_owned(),
            SidecarValue::Text(variant.as_str().to_owned()),
        ),
        ("source".to_owned(), SidecarValue::Text(source.to_owned())),
        (
            "meetings_count".to_owned(),
            SidecarValue::integer(meetings.len() as i64),
        ),
        (
            "meetings_first".to_owned(),
            SidecarValue::Text(meetings_first),
        ),
        (
            "meetings_last".to_owned(),
            SidecarValue::Text(meetings_last),
        ),
        ("meetings".to_owned(), SidecarValue::List(labels)),
    ];
    if let Some(filter) = source_filter {
        settings.push((
            "source_filter".to_owned(),
            SidecarValue::Text(filter.to_owned()),
        ));
    }
    settings
}

fn sort_descending_stable(values: CountList) -> CountList {
    let mut sorted = values;
    sorted.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    sorted
}

struct BarChartInput {
    key: String,
    kind: &'static str,
    variant: StaticVariant,
    title: String,
    x_label: &'static str,
    y_label: &'static str,
    values: CountList,
    sorted_descending: bool,
    columns: [String; 2],
    file_name: String,
    base_settings: Vec<(String, SidecarValue)>,
    figsize: (f64, f64),
    dpi: u32,
}

fn build_bar_chart(input: BarChartInput) -> Result<StaticChart, StaticChartError> {
    let dimensions = Dimensions::from_figsize(input.figsize, input.dpi)?;
    let categories: Vec<(String, f64)> = input
        .values
        .iter()
        .map(|(label, value)| (label.clone(), *value as f64))
        .collect();
    let spec = ChartSpec::new(input.title.clone(), categories)
        .with_x_label(input.x_label.to_owned())
        .with_y_label(input.y_label.to_owned());

    let mut sidecar = StatsSidecar::new(&input.key).with_kind(input.kind);
    sidecar.push_setting("title", input.title.clone())?;
    sidecar.push_setting("dpi", input.dpi)?;
    sidecar.push_setting("figsize", format_figsize(input.figsize))?;
    sidecar.push_setting("sorted_descending", input.sorted_descending)?;
    for (key, value) in &input.base_settings {
        sidecar.push_setting(key.clone(), value.clone())?;
    }
    sidecar.set_columns(input.columns)?;
    for (label, value) in &input.values {
        sidecar.push_row([label.clone(), value.to_string()])?;
    }

    Ok(StaticChart {
        key: input.key,
        variant: input.variant,
        file_name: input.file_name,
        dpi: input.dpi,
        dimensions,
        plot: StaticPlot::Bar(spec),
        sidecar,
    })
}

/// Builds one static chart from meeting entries and matching metrics.
pub fn build_static_chart(
    request: &StaticChartRequest<'_>,
) -> Result<StaticChart, StaticChartError> {
    let key = request.key;
    if !STATIC_CHART_KEYS.contains(&key) {
        return Err(StaticChartError::UnknownCharts(key.to_owned()));
    }
    if request.meetings.len() != request.metrics.len() {
        return Err(StaticChartError::WorkbookCountMismatch {
            meetings: request.meetings.len(),
            workbooks: request.metrics.len(),
        });
    }
    let variant = request.variant;
    let unclean = variant.is_unclean();
    let prefix = unclean_prefix(unclean);
    let column_prefix = column_prefix(unclean);
    let source_column = source_column_name(request.source);
    let meetings = request.meetings;
    let metrics = request.metrics;
    let source = request.source;
    let settings = base_settings(meetings, variant, source, request.source_filter);
    let labels: Vec<String> = meetings
        .iter()
        .map(|meeting| meeting.label.clone())
        .collect();
    let first = labels.first().cloned().unwrap_or_default();
    let dpi = request.layout.dpi;

    match key {
        "meetings" | "meetings-positive" => {
            let effective_figsize = request.layout.figsize.unwrap_or(DEFAULT_MEETINGS_FIGSIZE);
            let dimensions = Dimensions::from_figsize(effective_figsize, dpi)?;
            let totals: Vec<i64> = metrics.iter().map(|metric| metric.bsi_count).collect();
            let mut sidecar = StatsSidecar::new(key).with_kind(STATIC_CHART_KIND);
            for (setting_key, value) in &settings {
                sidecar.push_setting(setting_key.clone(), value.clone())?;
            }
            let second_column = format!("{column_prefix}{source_column}-Contributions");
            let (plot, file_name, chart_type) = if key == "meetings" {
                let title = prefixed_title(unclean, &format!("{source} Contributions per Meeting"));
                let categories: Vec<(String, f64)> = labels
                    .iter()
                    .zip(&totals)
                    .map(|(label, value)| (label.clone(), *value as f64))
                    .collect();
                let spec = ChartSpec::new(title, categories);
                (
                    StaticPlot::Bar(spec),
                    format!("{prefix}contributions_per_meeting.png"),
                    "bar",
                )
            } else {
                let title = prefixed_title(
                    unclean,
                    &format!("{source} Contributions per Meeting (positive outcome)"),
                );
                let positives: Vec<i64> =
                    metrics.iter().map(|metric| metric.bsi_positive).collect();
                let categories: Vec<OverlayCategory> = labels
                    .iter()
                    .zip(&totals)
                    .zip(&positives)
                    .map(|((label, total), positive)| {
                        OverlayCategory::new(label.clone(), *total as f64, *positive as f64)
                    })
                    .collect();
                let spec = OverlayBarSpec::new(title, categories);
                (
                    StaticPlot::OverlayPositive(spec),
                    format!("{prefix}contributions_per_meeting_positive.png"),
                    "bar_overlay_positive",
                )
            };
            sidecar.push_setting("chart_type", chart_type)?;
            sidecar.push_setting("dpi", dpi)?;
            sidecar.push_setting("figsize", format_figsize(effective_figsize))?;
            if key == "meetings" {
                sidecar.set_columns(["Meeting", second_column.as_str()])?;
                for (label, value) in labels.iter().zip(&totals) {
                    sidecar.push_row([label.clone(), value.to_string()])?;
                }
            } else {
                let positives: Vec<i64> =
                    metrics.iter().map(|metric| metric.bsi_positive).collect();
                sidecar.set_columns(["Meeting", second_column.as_str(), "positive_outcome"])?;
                for ((label, total), positive) in labels.iter().zip(&totals).zip(&positives) {
                    sidecar.push_row([label.clone(), total.to_string(), positive.to_string()])?;
                }
            }
            Ok(StaticChart {
                key: key.to_owned(),
                variant,
                file_name,
                dpi,
                dimensions,
                plot,
                sidecar,
            })
        }
        "delegate" => {
            let summed = sum_dicts(metrics.iter().map(|metric| &metric.delegate));
            let values: CountList = DELEGATES
                .iter()
                .map(|name| {
                    let count = summed
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| *value)
                        .unwrap_or(0);
                    ((*name).to_owned(), count)
                })
                .collect();
            let figsize = request.layout.figsize.unwrap_or(DEFAULT_STATIC_FIGSIZE);
            let title = prefixed_title(
                unclean,
                &format!("Contributions per delegate since {first}"),
            );
            build_bar_chart(BarChartInput {
                key: key.to_owned(),
                kind: STATIC_CHART_KIND,
                variant,
                title,
                x_label: "Contributions per delegate",
                y_label: "Contributions",
                values,
                sorted_descending: false,
                columns: [
                    "Contributions per delegate".to_owned(),
                    format!("{column_prefix}BSI-Contributions"),
                ],
                file_name: format!("{prefix}contributions_per_delegate.png"),
                base_settings: settings,
                figsize,
                dpi,
            })
        }
        "coop" => {
            let summed = sum_dicts(metrics.iter().map(|metric| &metric.coop));
            let merged = merge_case_variants(&summed);
            let filtered: CountList = merged
                .into_iter()
                .filter(|(_, value)| *value != 0)
                .collect();
            let values = sort_descending_stable(filtered);
            let figsize = request.layout.figsize.unwrap_or(DEFAULT_STATIC_FIGSIZE);
            let title = prefixed_title(
                unclean,
                &format!("Contributions with cooperations since {first}"),
            );
            build_bar_chart(BarChartInput {
                key: key.to_owned(),
                kind: STATIC_CHART_KIND,
                variant,
                title,
                x_label: "Contributions with cooperations",
                y_label: "Contributions",
                values,
                sorted_descending: true,
                columns: [
                    "Contributions with cooperations".to_owned(),
                    format!("{column_prefix}{source_column}-Contributions"),
                ],
                file_name: format!("{prefix}contributions_coop.png"),
                base_settings: settings,
                figsize,
                dpi,
            })
        }
        "spec" | "wi" | "scas" => {
            let (raw_values, x_label, y_label, column, raw_title, filename) = match key {
                "spec" => (
                    sum_dicts(metrics.iter().map(|metric| &metric.spec)),
                    "3GPP Specifications",
                    "Contributions",
                    "Spec",
                    format!("Contributions of {source} to the specifications"),
                    "contributions_per_spec.png",
                ),
                "wi" => (
                    sum_dicts(metrics.iter().map(|metric| &metric.wi)),
                    "WI of Contribution",
                    "Contributions",
                    "Work Item",
                    format!("Work Items of contributions of {source} to the specifications"),
                    "contributions_per_WI.png",
                ),
                _ => (
                    sum_dicts(metrics.iter().map(|metric| &metric.scas)),
                    "Contributors",
                    "Contributions",
                    "Contributor",
                    format!(
                        "Contributions per Contributor to SCAS related Work Items (Since {first})"
                    ),
                    "contributions_scas_per_contributor.png",
                ),
            };
            let values = sort_descending_stable(raw_values);
            let title = prefixed_title(unclean, &raw_title);
            let second_column = if key == "scas" {
                format!("{column_prefix}Contributions")
            } else {
                format!("{column_prefix}{source_column}-Contributions")
            };
            let figsize = request.layout.figsize.unwrap_or(DEFAULT_STATIC_FIGSIZE);
            build_bar_chart(BarChartInput {
                key: key.to_owned(),
                kind: STATIC_CHART_KIND,
                variant,
                title,
                x_label,
                y_label,
                values,
                sorted_descending: true,
                columns: [column.to_owned(), second_column],
                file_name: format!("{prefix}{filename}"),
                base_settings: settings,
                figsize,
                dpi,
            })
        }
        _ => unreachable!("validated static chart key"),
    }
}

fn validate_single_file_path(file_path: &Path) -> Result<(String, String), StaticChartError> {
    let display = file_path.display().to_string();
    let file_name = file_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| StaticChartError::InvalidMeetingFile {
            path: display.clone(),
            reason: "missing UTF-8 file name",
        })?;
    let stem = file_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| StaticChartError::InvalidMeetingFile {
            path: display.clone(),
            reason: "missing UTF-8 file stem",
        })?;
    if file_name.chars().any(char::is_control)
        || stem == "."
        || stem == ".."
        || stem.contains('/')
        || stem.contains('\\')
    {
        return Err(StaticChartError::InvalidMeetingFile {
            path: display,
            reason: "file name/stem is not a safe single path component",
        });
    }
    Ok((file_name.to_owned(), stem.to_owned()))
}

/// Builds the two clean single-meeting charts (`single-wi` then
/// `single-agenda`) for one workbook.
///
/// The meeting file's final extension is dropped for the output stem
/// (`TDoc_List_Meeting_SA3#126.xlsx` -> `TDoc_List_Meeting_SA3#126`). When
/// `entry` is supplied its label/date are used; otherwise the label comes
/// from the filename (`TDoc_List_Meeting_` prefix stripped) and the meeting
/// date is empty.
pub fn build_single_charts(
    workbook: &TdocWorkbook,
    file_path: &Path,
    entry: Option<&MeetingEntry>,
    source: &str,
    dpi: u32,
) -> Result<Vec<StaticChart>, StaticChartError> {
    let (file_name, stem) = validate_single_file_path(file_path)?;
    let resolved = resolve_source_checked(source)?;
    let clean = compute_meeting_with_regex(workbook, &resolved.regex, false)?;
    let label = match entry {
        Some(entry) => entry.label.clone(),
        None => label_from_file(&file_name),
    };
    let meeting_date = entry
        .and_then(|entry| entry.date.clone())
        .unwrap_or_default();
    let source_filter = resolved.pattern.clone();
    let base_settings = vec![
        ("variant".to_owned(), SidecarValue::Text("clean".to_owned())),
        (
            "source".to_owned(),
            SidecarValue::Text(resolved.label.clone()),
        ),
        (
            "source_filter".to_owned(),
            SidecarValue::Text(source_filter),
        ),
        (
            "meeting_file".to_owned(),
            SidecarValue::Text(file_name.clone()),
        ),
        ("meeting_label".to_owned(), SidecarValue::Text(label)),
        ("meeting_date".to_owned(), SidecarValue::Text(meeting_date)),
    ];

    let wi_values = sort_descending_stable(clean.wi);
    let agenda_values = sort_descending_stable(clean.agenda);

    let wi = build_bar_chart(BarChartInput {
        key: "single-wi".to_owned(),
        kind: SINGLE_MEETING_CHART_KIND,
        variant: StaticVariant::Clean,
        title: format!(
            "Work Items of contributions of {} to the specifications",
            resolved.label
        ),
        x_label: "WI of Contribution",
        y_label: "Contributions",
        values: wi_values,
        sorted_descending: true,
        columns: ["Work Item".to_owned(), "BSI-Contributions".to_owned()],
        file_name: format!("contributions_per_WI_{stem}.png"),
        base_settings: base_settings.clone(),
        figsize: DEFAULT_STATIC_FIGSIZE,
        dpi,
    })?;
    let agenda = build_bar_chart(BarChartInput {
        key: "single-agenda".to_owned(),
        kind: SINGLE_MEETING_CHART_KIND,
        variant: StaticVariant::Clean,
        title: "Documents per Agenda Item".to_owned(),
        x_label: "Agenda Item",
        y_label: "Documents",
        values: agenda_values,
        sorted_descending: true,
        columns: ["Agenda item".to_owned(), "Documents".to_owned()],
        file_name: format!("contributions_per_agenda_{stem}.png"),
        base_settings,
        figsize: DEFAULT_STATIC_FIGSIZE,
        dpi,
    })?;
    Ok(vec![wi, agenda])
}
