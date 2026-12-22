//! Attendance, country and graph chart renderers ported from
//! `gpp_stats/render/{pies,timeline,animate,network}.py` (P4-14).
//!
//! Every renderer is deterministic and pure Rust: it queries the canonical
//! attendance facts through the P4-12 analytics API, draws through the P4-09
//! raster primitives, and writes the image plus its same-stem `.txt` sidecar
//! atomically, creating missing parent directories.
//!
//! Sidecars follow the legacy `gpp_stats/render/sidecar.py` format exactly:
//! `chart_class`, `kind`, `description`, `image_file`, then caller settings in
//! insertion order, `# ---`, and an LF CSV table with minimal RFC 4180
//! quoting. Lists in header values are joined with `"; "`, newlines are
//! collapsed to spaces, booleans render as `True`/`False`, `None` renders as
//! `None`, and NaN CSV cells render as an empty field. No timestamp, host
//! name, randomness or subprocess is used.
//!
//! The renderers are:
//! - [`country_pie`] / [`render_country_pie`] (`country_pie`),
//! - [`roles_pie`] / [`render_roles_pie`] (`roles_pie`),
//! - [`country_timeline`] / [`render_country_timeline`] (`country_timeline`),
//! - [`animated_pie`] / [`render_animated_pie`] (`animated_pie`),
//! - [`group_bridges_heatmap`] / [`render_group_bridges_heatmap`]
//!   (`group_bridges_heatmap`),
//! - [`org_lift_heatmap`] / [`render_org_lift_heatmap`] (`org_lift_heatmap`).

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use glue_core::fs::atomic_write_create_parents;
use glue_core::sidecar::Sidecar;
use rusqlite::Connection;
use thiserror::Error;

use crate::analytics::{
    country_series, country_shares, group_bridges, org_lift, AnalyticsError, Basis, CountryShares,
    Grain, GroupBridgeRow, OrgLift, Presence, SeriesRow, ORG_LIFT_DEFAULT_MIN_CO,
    ORG_LIFT_DEFAULT_TOP_N, UNRESOLVED,
};
use crate::render::{
    chart_sidecar_path, compose_horizontal, encode_rgb_gif, render_heatmap_png,
    render_line_chart_png, render_pie_png, render_pie_rgb, ChartOptions, DivergingPalette,
    GifFrame, HeatmapColorMap, HeatmapSpec, LegendPosition, LineChartSpec, LineSeries, PieSlice,
    PieSpec, RenderError, RgbColor, RgbImage, ANIMATION_TIMELINE_KIND, STATIC_CHART_KIND, TAB20,
};
use crate::resolve::{display_name, embedded_labels};

/// Default maximum working groups selected for the group-bridges heatmap.
pub const DEFAULT_GROUP_BRIDGES_MAX_GROUPS: usize = 18;

/// Default filename for the country-share pie report.
pub const DEFAULT_COUNTRY_PIE_FILE: &str = "country_shares.png";
/// Default filename for the role-share pie report.
pub const DEFAULT_ROLES_PIE_FILE: &str = "role_shares.png";
/// Default filename for the country attendance timeline.
pub const DEFAULT_COUNTRY_TIMELINE_FILE: &str = "country_attendance_timeline.png";
/// Default filename for the animated country pie.
pub const DEFAULT_ANIMATED_PIE_FILE: &str = "country_shares_timeline.gif";
/// Default filename for the group-bridges heatmap.
pub const DEFAULT_GROUP_BRIDGES_FILE: &str = "group_bridges.png";
/// Default filename for the organisation-lift heatmap.
pub const DEFAULT_ORG_LIFT_FILE: &str = "org_lift.png";

/// Exact legacy `CHART_DESCRIPTIONS` map for the six attendance chart
/// classes, copied verbatim from `gpp_stats/render/sidecar.py`.
pub const CHART_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "country_pie",
        r#"Delegate share by country as a pie for the selected basis/presence/period. Read: slice size = that country's share of all delegates; big slices dominate the room, the others/unresolved remainder shows how much is long tail vs unattributed. Pair with the timeline for absolute numbers — a pie only ever shows relative share."#,
    ),
    (
        "roles_pie",
        r#"Chair and vice-chair positions by country as paired pies. Read: compare the same slice between the two pies — a country larger in leadership than in the delegate pie (country_shares) is over-represented in roles relative to its presence; a country big in attendance but absent here holds presence without formal leadership."#,
    ),
    (
        "country_timeline",
        r#"Attendance over time for the top countries (smoothed lines). Read: height = delegates per period on the selected presence/basis; peaks are meeting seasons, sustained slopes are growth/decline of a national contingent. Use the F2F-only vs F2F+remote variant (settings) to separate physical presence from total engagement — the gap between them is the remote share."#,
    ),
    (
        "animated_pie",
        r#"Animated pie of delegate share by country over successive periods, fixed slice order/colours. Read: slices that grow are gaining relative share even if all countries grow absolutely — the pie always sums to 100%, so use the country timeline for absolute headcounts and this for shifts in balance/overtakes."#,
    ),
    (
        "group_bridges_heatmap",
        r#"Heatmap of distinct people attending pairs of working groups (groups ordered alphabetically on both axes; the top max_groups by shared people are selected). Read: bright off-diagonal cells = large shared delegate pools (the same people carry both groups' work); the diagonal is each group's own size. Bright bridges between otherwise distant groups flag where expertise (or scheduling conflicts) transfers across 3GPP."#,
    ),
    (
        "org_lift_heatmap",
        r#"Heatmap of organisation co-presence lift across meetings. Read: cell >1 = the pair attends the same meetings more often than chance given their sizes, <1 = they tend to appear separately; 1 is independence. Dark cells mark organisations that move in the same circles; check counts in the sidecar — rare organisations can show extreme lift on few meetings."#,
    ),
];

/// Looks up the exact generic description for one of the six attendance
/// chart classes.
pub fn chart_description(chart_class: &str) -> Option<&'static str> {
    CHART_DESCRIPTIONS
        .iter()
        .find(|(key, _)| *key == chart_class)
        .map(|(_, description)| *description)
}

/// Typed errors from attendance/country/graph chart rendering and sidecars.
#[derive(Debug, Error)]
pub enum AttendanceRenderError {
    /// Analytics query failure.
    #[error(transparent)]
    Analytics(#[from] AnalyticsError),

    /// Rendering primitive failure.
    #[error(transparent)]
    Render(#[from] RenderError),

    /// Sidecar validation/writing failure.
    #[error(transparent)]
    Sidecar(#[from] glue_core::SidecarError),

    /// Atomic file write failure.
    #[error(transparent)]
    Fs(#[from] glue_core::FsError),

    /// Unknown attendance chart class in a sidecar.
    #[error("unknown attendance chart class: {0}")]
    UnknownChartClass(String),

    /// Requested selection produced no attendance rows.
    #[error("no data for the requested selection")]
    NoData,

    /// Every period was filtered out by `min_attendees`.
    #[error("no periods above --min-attendees")]
    NoPeriodsAboveMinAttendees,

    /// A sidecar table was created without any column headers.
    #[error("sidecar must define at least one column")]
    MissingColumns,

    /// A sidecar CSV row does not match the column count.
    #[error("sidecar row has {got} fields, expected {expected}")]
    RowWidthMismatch { expected: usize, got: usize },

    /// The image path supplied for a sidecar has no file name.
    #[error("sidecar image path has no file name: {0}")]
    MissingImageFileName(String),

    /// Invalid option value.
    #[error("invalid option {field}: {reason}")]
    InvalidOption { field: &'static str, reason: String },
}

// --- generic deterministic sidecar writer ----------------------------------

/// Header setting value for attendance sidecars: plain text or a list joined
/// with `"; "` before newline collapsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttendanceSidecarValue {
    /// Single-line text value (newlines are collapsed when emitted).
    Text(String),
    /// List of values joined with `"; "` when emitted.
    List(Vec<String>),
}

impl AttendanceSidecarValue {
    /// Plain text value.
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    /// List value.
    pub fn list<I, S>(items: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::List(items.into_iter().map(Into::into).collect())
    }

    /// Integer setting value.
    pub fn integer(value: i64) -> Self {
        Self::Text(value.to_string())
    }

    /// Boolean setting value formatted like Python `str(True)`/`str(False)`.
    pub fn boolean(value: bool) -> Self {
        Self::Text(if value { "True" } else { "False" }.to_owned())
    }

    /// Compact finite number formatting (full precision, integral without
    /// trailing `.0`).
    pub fn number(value: f64) -> Self {
        Self::Text(format_compact_number(value))
    }

    /// Header representation following legacy `_header_value`: lists join
    /// with `"; "`, newlines collapse to spaces, surrounding whitespace is
    /// trimmed.
    pub fn header_value(&self) -> String {
        match self {
            Self::Text(value) => collapse_header_value(value),
            Self::List(items) => collapse_header_value(&items.join("; ")),
        }
    }
}

impl From<&str> for AttendanceSidecarValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for AttendanceSidecarValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&String> for AttendanceSidecarValue {
    fn from(value: &String) -> Self {
        Self::Text(value.clone())
    }
}

impl From<i64> for AttendanceSidecarValue {
    fn from(value: i64) -> Self {
        Self::integer(value)
    }
}

impl From<u32> for AttendanceSidecarValue {
    fn from(value: u32) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<usize> for AttendanceSidecarValue {
    fn from(value: usize) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<bool> for AttendanceSidecarValue {
    fn from(value: bool) -> Self {
        Self::boolean(value)
    }
}

impl From<f64> for AttendanceSidecarValue {
    fn from(value: f64) -> Self {
        Self::number(value)
    }
}

impl From<Vec<String>> for AttendanceSidecarValue {
    fn from(value: Vec<String>) -> Self {
        Self::List(value)
    }
}

impl From<&Vec<String>> for AttendanceSidecarValue {
    fn from(value: &Vec<String>) -> Self {
        Self::List(value.clone())
    }
}

/// Collapse newlines to single spaces and trim, matching legacy
/// `" ".join(str(value).splitlines()).strip()`.
pub fn collapse_header_value(value: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut saw_break = false;
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
                saw_break = true;
            }
            '\n' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => {
                lines.push(std::mem::take(&mut current));
                saw_break = true;
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() || !saw_break {
        lines.push(current);
    }
    lines.join(" ").trim().to_owned()
}

/// Formats a finite number compactly at full round-trip precision.
///
/// NaN returns `"nan"` here; CSV cells use [`format_csv_number`] so NaN maps
/// to an empty field. Integral finite values omit a trailing `.0` (`2.0` ->
/// `"2"`), non-integral values use the shortest round-trip representation
/// (`1.7` -> `"1.7"`, `4/3` -> `"1.3333333333333333"`).
pub fn format_compact_number(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    value.to_string()
}

/// Formats a sidecar CSV numeric cell: NaN becomes the empty string.
pub fn format_csv_number(value: f64) -> String {
    if value.is_nan() {
        String::new()
    } else {
        format_compact_number(value)
    }
}

/// Formats a period setting: `Some((start, end))` emits a list joined with
/// `"; "`; `None` emits Python `str(None)` = `"None"`.
pub fn period_setting(period: &Option<(String, String)>) -> AttendanceSidecarValue {
    match period {
        Some((start, end)) => AttendanceSidecarValue::List(vec![start.clone(), end.clone()]),
        None => AttendanceSidecarValue::Text("None".to_owned()),
    }
}

/// Deterministic sidecar builder and atomic writer for Stats images.
///
/// Header order is always `chart_class`, `kind`, `description`, `image_file`,
/// then settings in insertion order, `# ---`, and the CSV table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttendanceSidecar {
    pub chart_class: String,
    pub kind: String,
    pub description_override: Option<String>,
    pub settings: Vec<(String, AttendanceSidecarValue)>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl AttendanceSidecar {
    /// Starts a sidecar for `chart_class` with the given `kind`
    /// (`static_chart` or `animation_timeline`). The description is looked up
    /// from [`CHART_DESCRIPTIONS`] unless overridden.
    pub fn new(chart_class: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            chart_class: chart_class.into(),
            kind: kind.into(),
            description_override: None,
            settings: Vec::new(),
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    /// Overrides the class description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description_override = Some(description.into());
        self
    }

    /// Appends a setting in insertion order, rejecting duplicates.
    pub fn push_setting(
        &mut self,
        key: impl Into<String>,
        value: impl Into<AttendanceSidecarValue>,
    ) -> Result<(), AttendanceRenderError> {
        let key = key.into();
        if self.settings.iter().any(|(existing, _)| existing == &key) {
            return Err(glue_core::SidecarError::DuplicateKey(key).into());
        }
        self.settings.push((key, value.into()));
        Ok(())
    }

    /// Sets the CSV column headers.
    pub fn set_columns<I, S>(&mut self, columns: I) -> Result<(), AttendanceRenderError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let columns: Vec<String> = columns.into_iter().map(Into::into).collect();
        if columns.is_empty() {
            return Err(AttendanceRenderError::MissingColumns);
        }
        if self.rows.iter().any(|row| row.len() != columns.len()) {
            return Err(AttendanceRenderError::RowWidthMismatch {
                expected: columns.len(),
                got: self.rows.first().map(Vec::len).unwrap_or(0),
            });
        }
        self.columns = columns;
        Ok(())
    }

    /// Appends one CSV row; its width must match the current column headers.
    pub fn push_row<I, S>(&mut self, row: I) -> Result<(), AttendanceRenderError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let row: Vec<String> = row.into_iter().map(Into::into).collect();
        if self.columns.is_empty() {
            return Err(AttendanceRenderError::MissingColumns);
        }
        if row.len() != self.columns.len() {
            return Err(AttendanceRenderError::RowWidthMismatch {
                expected: self.columns.len(),
                got: row.len(),
            });
        }
        self.rows.push(row);
        Ok(())
    }

    fn resolved_description(&self) -> Result<&str, AttendanceRenderError> {
        if let Some(description) = &self.description_override {
            if !description.is_empty() {
                return Ok(description);
            }
        }
        chart_description(&self.chart_class)
            .ok_or_else(|| AttendanceRenderError::UnknownChartClass(self.chart_class.clone()))
    }

    /// Builds the underlying `glue_core::Sidecar` for `image_path`.
    pub fn to_sidecar(&self, image_path: &Path) -> Result<Sidecar, AttendanceRenderError> {
        let description = self.resolved_description()?;
        let file_name = image_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| {
                AttendanceRenderError::MissingImageFileName(image_path.display().to_string())
            })?;
        let mut sidecar = Sidecar::new();
        sidecar.push_metadata("chart_class", self.chart_class.clone())?;
        sidecar.push_metadata("kind", self.kind.clone())?;
        sidecar.push_metadata("description", collapse_header_value(description))?;
        sidecar.push_metadata("image_file", file_name)?;
        for (key, value) in &self.settings {
            sidecar.push_metadata(key.clone(), value.header_value())?;
        }
        if self.columns.is_empty() {
            return Err(AttendanceRenderError::MissingColumns);
        }
        sidecar.push_row(self.columns.iter().cloned())?;
        for row in &self.rows {
            if row.len() != self.columns.len() {
                return Err(AttendanceRenderError::RowWidthMismatch {
                    expected: self.columns.len(),
                    got: row.len(),
                });
            }
            sidecar.push_row(row.iter().cloned())?;
        }
        Ok(sidecar)
    }

    /// Renders the complete sidecar text for `image_path`.
    pub fn render_text(&self, image_path: &Path) -> Result<String, AttendanceRenderError> {
        Ok(self.to_sidecar(image_path)?.to_string())
    }

    /// Writes only the same-stem `.txt` sidecar atomically, creating parents.
    pub fn write_sidecar_for_image(
        &self,
        image_path: &Path,
    ) -> Result<PathBuf, AttendanceRenderError> {
        let text = self.render_text(image_path)?;
        let sidecar_path = chart_sidecar_path(image_path);
        atomic_write_create_parents(&sidecar_path, text.as_bytes())?;
        Ok(sidecar_path)
    }

    /// Writes the image and same-stem `.txt` sidecar atomically, creating
    /// parent directories. Returns the sidecar path.
    pub fn write_image_and_sidecar(
        &self,
        image_path: &Path,
        image_bytes: &[u8],
    ) -> Result<PathBuf, AttendanceRenderError> {
        let text = self.render_text(image_path)?;
        atomic_write_create_parents(image_path, image_bytes)?;
        let sidecar_path = chart_sidecar_path(image_path);
        atomic_write_create_parents(&sidecar_path, text.as_bytes())?;
        Ok(sidecar_path)
    }
}

/// Writes a sidecar for `image_path` with explicit description/settings.
///
/// Reusable by later Stats renderers; image bytes are written by the caller
/// (or use [`AttendanceSidecar::write_image_and_sidecar`]).
#[allow(clippy::too_many_arguments)]
pub fn write_stats_sidecar(
    image_path: &Path,
    chart_class: &str,
    kind: &str,
    description: Option<&str>,
    settings: &[(String, AttendanceSidecarValue)],
    columns: &[&str],
    rows: &[Vec<String>],
) -> Result<PathBuf, AttendanceRenderError> {
    let mut sidecar = AttendanceSidecar::new(chart_class, kind);
    if let Some(description) = description {
        sidecar.description_override = Some(description.to_owned());
    }
    for (key, value) in settings {
        sidecar.push_setting(key.clone(), value.clone())?;
    }
    sidecar.set_columns(columns.iter().map(|column| (*column).to_owned()))?;
    for row in rows {
        sidecar.push_row(row.iter().cloned())?;
    }
    sidecar.write_sidecar_for_image(image_path)
}

// --- shared rendering helpers ----------------------------------------------

fn invalid_option(field: &'static str, reason: impl Into<String>) -> AttendanceRenderError {
    AttendanceRenderError::InvalidOption {
        field,
        reason: reason.into(),
    }
}

fn parse_hex_color(text: &str) -> Option<RgbColor> {
    let hex = text.trim().strip_prefix('#').unwrap_or(text.trim());
    match hex.len() {
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(RgbColor::new(r, g, b))
        }
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
            Some(RgbColor::new(r * 17, g * 17, b * 17))
        }
        _ => None,
    }
}

fn configured_color(key: &str) -> Option<RgbColor> {
    embedded_labels().color(key).and_then(parse_hex_color)
}

const FALLBACK_COLORS: [RgbColor; 10] = [
    RgbColor::new(0x1f, 0x77, 0xb4),
    RgbColor::new(0xff, 0x7f, 0x0e),
    RgbColor::new(0x2c, 0xa0, 0x2c),
    RgbColor::new(0xd6, 0x27, 0x28),
    RgbColor::new(0x94, 0x67, 0xbd),
    RgbColor::new(0x8c, 0x56, 0x4b),
    RgbColor::new(0xe3, 0x77, 0xc2),
    RgbColor::new(0x7f, 0x7f, 0x7f),
    RgbColor::new(0xbc, 0xbd, 0x22),
    RgbColor::new(0x17, 0xbe, 0xcf),
];

/// Legacy `_colors_for`: configured palette by displayed key, otherwise the
/// `tab20` fallback cycled over unconfigured keys only.
fn pie_colors(keys: &[String]) -> Vec<RgbColor> {
    let mut fallback_index = 0usize;
    keys.iter()
        .map(|key| {
            if let Some(color) = configured_color(key) {
                color
            } else {
                let color = TAB20[fallback_index % TAB20.len()];
                fallback_index += 1;
                color
            }
        })
        .collect()
}

/// Legacy animated-pie `_color`: `(unresolved)` and `others` have dedicated
/// configured colours, other keys use configured colours or the 10-colour
/// fallback indexed by slice position.
fn animated_colors(keys: &[String]) -> Vec<RgbColor> {
    keys.iter()
        .enumerate()
        .map(|(index, key)| {
            if key == UNRESOLVED {
                configured_color("unresolved").unwrap_or(RgbColor::new(0, 0, 0))
            } else if key == "others" {
                configured_color("others").unwrap_or(RgbColor::new(0xb0, 0xb0, 0xb0))
            } else {
                configured_color(key).unwrap_or(FALLBACK_COLORS[index % FALLBACK_COLORS.len()])
            }
        })
        .collect()
}

/// Legacy timeline `_color`: configured colour by country, else the 10-colour
/// fallback indexed by series position.
fn timeline_color(country: &str, index: usize) -> RgbColor {
    configured_color(country).unwrap_or(FALLBACK_COLORS[index % FALLBACK_COLORS.len()])
}

fn display_form(key: &str) -> String {
    display_name(Some(key))
}

fn format_figsize_pair(figsize: (f64, f64)) -> String {
    format!(
        "{}x{}",
        format_compact_number(figsize.0),
        format_compact_number(figsize.1)
    )
}

fn sum_positive_zero(values: impl IntoIterator<Item = f64>) -> f64 {
    values.into_iter().fold(0.0, |total, value| total + value)
}

// --- country_pie -----------------------------------------------------------

/// Options for [`country_pie`].
#[derive(Debug, Clone, PartialEq)]
pub struct CountryPieOptions {
    /// Ownership resolution version.
    pub version: i64,
    /// Country basis (`owner` or `registration`).
    pub basis: Basis,
    /// Presence definition.
    pub presence: Presence,
    /// Weight attendance rows by meeting weight.
    pub weighted: bool,
    /// Optional inclusive `(start, end)` date period.
    pub period: Option<(String, String)>,
    /// Number of named countries shown before folding the tail into `others`.
    pub top: usize,
    /// Output dpi (sidecar setting).
    pub dpi: u32,
    /// Output figure size in inches (not a legacy sidecar setting).
    pub figsize: (f64, f64),
}

impl Default for CountryPieOptions {
    fn default() -> Self {
        Self {
            version: 1,
            basis: Basis::Owner,
            presence: Presence::ConfirmedF2f,
            weighted: false,
            period: None,
            top: 13,
            dpi: 150,
            figsize: (6.4, 4.8),
        }
    }
}

/// One sidecar/result row of the country pie.
#[derive(Debug, Clone, PartialEq)]
pub struct CountryPieRow {
    pub country: String,
    pub value: f64,
    pub share_pct: f64,
}

/// Outcome of rendering a country pie.
#[derive(Debug, Clone, PartialEq)]
pub struct CountryPieOutput {
    /// Full country shares for the selection.
    pub shares: CountryShares,
    /// Top-N folded shares actually plotted.
    pub displayed: CountryShares,
    /// Plotted rows in sidecar order.
    pub rows: Vec<CountryPieRow>,
    pub image_path: PathBuf,
    pub sidecar_path: PathBuf,
}

fn build_country_pie_rows(
    shares: &CountryShares,
    top: usize,
) -> (Vec<CountryPieRow>, Vec<String>, Vec<f64>) {
    let displayed = shares.top(top);
    let keys: Vec<String> = displayed
        .rows
        .iter()
        .map(|(key, _)| display_form(key))
        .collect();
    let values: Vec<f64> = displayed.rows.iter().map(|(_, value)| *value).collect();
    let total = if sum_positive_zero(values.iter().copied()) == 0.0 {
        1.0
    } else {
        sum_positive_zero(values.iter().copied())
    };
    let rows = keys
        .iter()
        .zip(&values)
        .map(|(country, value)| CountryPieRow {
            country: country.clone(),
            value: *value,
            share_pct: 100.0 * value / total,
        })
        .collect();
    (rows, keys, values)
}

fn country_pie_from_shares(
    shares: &CountryShares,
    options: &CountryPieOptions,
    out_path: &Path,
) -> Result<CountryPieOutput, AttendanceRenderError> {
    let (rows, keys, values) = build_country_pie_rows(shares, options.top);
    if values.is_empty() {
        return Err(RenderError::EmptyData.into());
    }
    let span = match &options.period {
        Some((start, end)) => format!("{start} to {end}"),
        None => "all dates".to_owned(),
    };
    let note = shares.coverage_note();
    let chart_options =
        ChartOptions::new("Delegates to 3GPP meetings, grouped by country of 'Hiring Company'")
            .with_subtitle(format!("{span} — {note}"))
            .with_figsize(options.figsize, options.dpi);
    let slices: Vec<PieSlice> = keys
        .iter()
        .zip(&values)
        .map(|(key, value)| PieSlice::new(key.clone(), *value))
        .collect();
    let spec = PieSpec::new(chart_options, slices)
        .with_colors(pie_colors(&keys))
        .with_legend_position(LegendPosition::Left)
        .with_percentage_decimals(2);
    let png = render_pie_png(&spec)?;

    let mut sidecar = AttendanceSidecar::new("country_pie", STATIC_CHART_KIND);
    sidecar.push_setting("version", options.version)?;
    sidecar.push_setting("basis", options.basis.as_str())?;
    sidecar.push_setting("presence", options.presence.as_str())?;
    sidecar.push_setting("weighted", options.weighted)?;
    sidecar.push_setting("period", period_setting(&options.period))?;
    sidecar.push_setting("top", options.top)?;
    sidecar.push_setting("dpi", options.dpi)?;
    sidecar.set_columns(["country", "value", "share_pct"])?;
    for row in &rows {
        sidecar.push_row([
            row.country.clone(),
            format_csv_number(row.value),
            format_csv_number(row.share_pct),
        ])?;
    }
    let sidecar_path = sidecar.write_image_and_sidecar(out_path, &png)?;
    Ok(CountryPieOutput {
        shares: shares.clone(),
        displayed: shares.top(options.top),
        rows,
        image_path: out_path.to_path_buf(),
        sidecar_path,
    })
}

/// Queries country shares and renders the country pie PNG plus sidecar.
pub fn country_pie(
    conn: &Connection,
    options: impl Borrow<CountryPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<CountryPieOutput, AttendanceRenderError> {
    let options = options.borrow();
    let shares = country_shares(
        conn,
        options.version,
        options.basis,
        options.presence,
        options.weighted,
        None,
        None,
        options
            .period
            .as_ref()
            .map(|(start, end)| (start.as_str(), end.as_str())),
        false,
    )?;
    country_pie_from_shares(&shares, options, out_path.as_ref())
}

/// Renders the country pie from precomputed shares (data-level entry point).
pub fn country_pie_with_shares(
    shares: &CountryShares,
    options: impl Borrow<CountryPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<CountryPieOutput, AttendanceRenderError> {
    country_pie_from_shares(shares, options.borrow(), out_path.as_ref())
}

/// Alias for [`country_pie`].
pub fn render_country_pie(
    conn: &Connection,
    options: impl Borrow<CountryPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<CountryPieOutput, AttendanceRenderError> {
    country_pie(conn, options, out_path)
}

// --- roles_pie -------------------------------------------------------------

/// Options for [`roles_pie`].
#[derive(Debug, Clone, PartialEq)]
pub struct RolesPieOptions {
    pub version: i64,
    pub basis: Basis,
    pub presence: Presence,
    pub weighted: bool,
    pub period: Option<(String, String)>,
    pub title_suffix: String,
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for RolesPieOptions {
    fn default() -> Self {
        Self {
            version: 1,
            basis: Basis::Owner,
            presence: Presence::ConfirmedF2f,
            weighted: false,
            period: None,
            title_suffix: String::new(),
            top: 9,
            dpi: 150,
            figsize: (18.0, 7.0),
        }
    }
}

/// One sidecar/result row of the paired role pies.
#[derive(Debug, Clone, PartialEq)]
pub struct RolesPieRow {
    pub series: String,
    pub country: String,
    pub value: f64,
    pub share_pct: f64,
}

/// Outcome of rendering the paired role pies.
#[derive(Debug, Clone, PartialEq)]
pub struct RolesPieOutput {
    pub chair: CountryShares,
    pub vice_chair: CountryShares,
    pub rows: Vec<RolesPieRow>,
    pub image_path: PathBuf,
    pub sidecar_path: PathBuf,
}

fn prep_pie_panel(shares: &CountryShares, top: usize) -> (Vec<String>, Vec<f64>) {
    let displayed = shares.top(top);
    let keys = displayed
        .rows
        .iter()
        .map(|(key, _)| display_form(key))
        .collect();
    let values = displayed.rows.iter().map(|(_, value)| *value).collect();
    (keys, values)
}

fn roles_pie_from_shares(
    chair: &CountryShares,
    vice: &CountryShares,
    options: &RolesPieOptions,
    out_path: &Path,
) -> Result<RolesPieOutput, AttendanceRenderError> {
    let (chair_keys, chair_values) = prep_pie_panel(chair, options.top);
    let (vice_keys, vice_values) = prep_pie_panel(vice, options.top);
    if chair_values.is_empty() || vice_values.is_empty() {
        return Err(RenderError::EmptyData.into());
    }

    let half_width = options.figsize.0 / 2.0;
    let panel_figsize = (half_width, options.figsize.1);
    let chair_options = ChartOptions::new(format!(
        "Chair positions by country{}",
        options.title_suffix
    ))
    .with_figsize(panel_figsize, options.dpi);
    let chair_slices: Vec<PieSlice> = chair_keys
        .iter()
        .zip(&chair_values)
        .map(|(key, value)| PieSlice::new(key.clone(), *value))
        .collect();
    let chair_spec = PieSpec::new(chair_options, chair_slices)
        .with_colors(pie_colors(&chair_keys))
        .with_legend_position(LegendPosition::Right)
        .with_percentage_decimals(2);
    let chair_image = render_pie_rgb(&chair_spec)?;

    let vice_options = ChartOptions::new(format!(
        "Vice-chair positions by country{}",
        options.title_suffix
    ))
    .with_figsize(panel_figsize, options.dpi);
    let vice_slices: Vec<PieSlice> = vice_keys
        .iter()
        .zip(&vice_values)
        .map(|(key, value)| PieSlice::new(key.clone(), *value))
        .collect();
    let vice_spec = PieSpec::new(vice_options, vice_slices)
        .with_colors(pie_colors(&vice_keys))
        .with_legend_position(LegendPosition::Right)
        .with_percentage_decimals(2);
    let vice_image = render_pie_rgb(&vice_spec)?;
    let combined = compose_horizontal(&[chair_image, vice_image], RgbColor::new(255, 255, 255), 0)?;
    let png = combined.encode_png()?;

    let mut rows = Vec::new();
    for (series_name, keys, values) in [
        ("chair", &chair_keys, &chair_values),
        ("vice_chair", &vice_keys, &vice_values),
    ] {
        let raw_total = sum_positive_zero(values.iter().copied());
        let total = if raw_total == 0.0 { 1.0 } else { raw_total };
        for (key, value) in keys.iter().zip(values) {
            rows.push(RolesPieRow {
                series: series_name.to_owned(),
                country: key.clone(),
                value: *value,
                share_pct: 100.0 * value / total,
            });
        }
    }

    let mut sidecar = AttendanceSidecar::new("roles_pie", STATIC_CHART_KIND);
    sidecar.push_setting("version", options.version)?;
    sidecar.push_setting("basis", options.basis.as_str())?;
    sidecar.push_setting("presence", options.presence.as_str())?;
    sidecar.push_setting("weighted", options.weighted)?;
    sidecar.push_setting("period", period_setting(&options.period))?;
    sidecar.push_setting("top", options.top)?;
    sidecar.push_setting("dpi", options.dpi)?;
    sidecar.push_setting("figsize", format_figsize_pair(options.figsize))?;
    sidecar.set_columns(["series", "country", "value", "share_pct"])?;
    for row in &rows {
        sidecar.push_row([
            row.series.clone(),
            row.country.clone(),
            format_csv_number(row.value),
            format_csv_number(row.share_pct),
        ])?;
    }
    let sidecar_path = sidecar.write_image_and_sidecar(out_path, &png)?;
    Ok(RolesPieOutput {
        chair: chair.clone(),
        vice_chair: vice.clone(),
        rows,
        image_path: out_path.to_path_buf(),
        sidecar_path,
    })
}

/// Queries chair/vice-chair country shares and renders paired role pies.
pub fn roles_pie(
    conn: &Connection,
    options: impl Borrow<RolesPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<RolesPieOutput, AttendanceRenderError> {
    let options = options.borrow();
    let chair_classes = vec!["chair".to_owned(), "subgroup_chair".to_owned()];
    let vice_classes = vec!["vice_chair".to_owned()];
    let period = options
        .period
        .as_ref()
        .map(|(start, end)| (start.as_str(), end.as_str()));
    let chair = country_shares(
        conn,
        options.version,
        options.basis,
        options.presence,
        options.weighted,
        Some(&chair_classes),
        None,
        period,
        false,
    )?;
    let vice = country_shares(
        conn,
        options.version,
        options.basis,
        options.presence,
        options.weighted,
        Some(&vice_classes),
        None,
        period,
        false,
    )?;
    roles_pie_from_shares(&chair, &vice, options, out_path.as_ref())
}

/// Renders the paired role pies from precomputed shares (data-level entry
/// point).
pub fn roles_pie_with_shares(
    chair: &CountryShares,
    vice_chair: &CountryShares,
    options: impl Borrow<RolesPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<RolesPieOutput, AttendanceRenderError> {
    roles_pie_from_shares(chair, vice_chair, options.borrow(), out_path.as_ref())
}

/// Alias for [`roles_pie`].
pub fn render_roles_pie(
    conn: &Connection,
    options: impl Borrow<RolesPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<RolesPieOutput, AttendanceRenderError> {
    roles_pie(conn, options, out_path)
}

// --- country_timeline ------------------------------------------------------

/// Options for [`country_timeline`].
#[derive(Debug, Clone, PartialEq)]
pub struct CountryTimelineOptions {
    pub version: i64,
    pub basis: Basis,
    pub presence: Presence,
    pub weighted: bool,
    pub grain: Grain,
    pub top: usize,
    pub smooth: usize,
    pub min_attendees: f64,
    pub period: Option<(String, String)>,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryTimelineOptions {
    fn default() -> Self {
        Self {
            version: 1,
            basis: Basis::Owner,
            presence: Presence::Confirmed,
            weighted: false,
            grain: Grain::Quarter,
            top: 6,
            smooth: 4,
            min_attendees: 0.0,
            period: None,
            dpi: 150,
            figsize: (12.0, 6.0),
        }
    }
}

/// One sidecar/result row of the country attendance timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct CountryTimelineRow {
    pub period: String,
    pub country: String,
    pub share_pct: f64,
    pub smoothed_share_pct: f64,
    pub total_attendees: f64,
    pub active: bool,
}

/// Outcome of rendering the country attendance timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct CountryTimelineOutput {
    pub periods: Vec<String>,
    pub countries: Vec<String>,
    pub active: Vec<bool>,
    pub rows: Vec<CountryTimelineRow>,
    pub image_path: PathBuf,
    pub sidecar_path: PathBuf,
}

fn parse_period_parts(period: &str, grain: Grain) -> Result<(i32, i32), AttendanceRenderError> {
    match grain {
        Grain::Year => {
            let year = period
                .get(0..4)
                .and_then(|text| text.parse::<i32>().ok())
                .ok_or_else(|| invalid_option("period", format!("invalid year `{period}`")))?;
            Ok((year, 1))
        }
        Grain::Month => {
            let year = period
                .get(0..4)
                .and_then(|text| text.parse::<i32>().ok())
                .ok_or_else(|| invalid_option("period", format!("invalid month `{period}`")))?;
            let month = period
                .get(5..7)
                .and_then(|text| text.parse::<i32>().ok())
                .ok_or_else(|| invalid_option("period", format!("invalid month `{period}`")))?;
            if !(1..=12).contains(&month) {
                return Err(invalid_option(
                    "period",
                    format!("invalid month `{period}`"),
                ));
            }
            Ok((year, month))
        }
        Grain::Quarter => {
            let year = period
                .get(0..4)
                .and_then(|text| text.parse::<i32>().ok())
                .ok_or_else(|| invalid_option("period", format!("invalid quarter `{period}`")))?;
            let quarter = period
                .get(6..)
                .and_then(|text| text.parse::<i32>().ok())
                .ok_or_else(|| invalid_option("period", format!("invalid quarter `{period}`")))?;
            if !(1..=4).contains(&quarter) {
                return Err(invalid_option(
                    "period",
                    format!("invalid quarter `{period}`"),
                ));
            }
            Ok((year, quarter))
        }
    }
}

/// Legacy `_all_periods`: fill every calendar period between `first` and
/// `last` so gaps are visible.
fn all_periods(
    first: &str,
    last: &str,
    grain: Grain,
) -> Result<Vec<String>, AttendanceRenderError> {
    let (start_year, start_unit) = parse_period_parts(first, grain)?;
    let (end_year, end_unit) = parse_period_parts(last, grain)?;
    let max_unit = match grain {
        Grain::Year => 1,
        Grain::Month => 12,
        Grain::Quarter => 4,
    };
    let mut year = start_year;
    let mut unit = start_unit;
    let mut out = Vec::new();
    while (year, unit) <= (end_year, end_unit) {
        match grain {
            Grain::Year => out.push(format!("{year:04}")),
            Grain::Month => out.push(format!("{year:04}-{unit:02}")),
            Grain::Quarter => out.push(format!("{year:04}-Q{unit}")),
        }
        unit += 1;
        if unit > max_unit {
            year += 1;
            unit = 1;
        }
    }
    Ok(out)
}

/// Legacy `_top_countries`: countries ranked by summed measure excluding
/// `(unresolved)`, stable by first-seen row order on ties.
fn top_countries(rows: &[SeriesRow], n: usize) -> Vec<String> {
    let mut totals: Vec<(String, f64)> = Vec::new();
    for row in rows {
        if row.country == UNRESOLVED {
            continue;
        }
        if let Some((_, total)) = totals
            .iter_mut()
            .find(|(country, _)| country == &row.country)
        {
            *total += row.n;
        } else {
            totals.push((row.country.clone(), row.n));
        }
    }
    totals.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
    totals
        .into_iter()
        .take(n)
        .map(|(country, _)| country)
        .collect()
}

/// Legacy `_rolling`: trailing rolling mean over non-NaN values; the current
/// NaN stays NaN and windows with no non-NaN values keep the current value.
fn rolling_mean(values: &[f64], window: usize) -> Vec<f64> {
    if window <= 1 {
        return values.to_vec();
    }
    let mut out = Vec::with_capacity(values.len());
    for index in 0..values.len() {
        let start = index.saturating_sub(window - 1);
        let mut sum = 0.0_f64;
        let mut count = 0usize;
        for value in &values[start..=index] {
            if !value.is_nan() {
                sum += *value;
                count += 1;
            }
        }
        let current = values[index];
        if current.is_nan() || count == 0 {
            out.push(current);
        } else {
            out.push(sum / count as f64);
        }
    }
    out
}

fn presence_label(presence: Presence) -> &'static str {
    match presence {
        Presence::Confirmed => "confirmed participation (physical + remote)",
        Presence::ConfirmedF2f => "confirmed physical attendance",
        Presence::Registered => "registrations",
        Presence::Online => "online participation",
    }
}

fn country_timeline_from_rows(
    rows: &[SeriesRow],
    options: &CountryTimelineOptions,
    out_path: &Path,
) -> Result<CountryTimelineOutput, AttendanceRenderError> {
    if rows.is_empty() {
        return Err(AttendanceRenderError::NoData);
    }
    if !options.min_attendees.is_finite() {
        return Err(invalid_option("min_attendees", "must be a finite number"));
    }
    let first = rows
        .iter()
        .map(|row| row.period.as_str())
        .min()
        .unwrap_or_default();
    let last = rows
        .iter()
        .map(|row| row.period.as_str())
        .max()
        .unwrap_or_default();
    let periods = all_periods(first, last, options.grain)?;
    let period_index: BTreeMap<&str, usize> = periods
        .iter()
        .enumerate()
        .map(|(index, period)| (period.as_str(), index))
        .collect();

    let mut totals = vec![0.0_f64; periods.len()];
    let mut counts: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for row in rows {
        let Some(&index) = period_index.get(row.period.as_str()) else {
            continue;
        };
        totals[index] += row.n;
        let entry = counts
            .entry(row.country.clone())
            .or_insert_with(|| vec![0.0_f64; periods.len()]);
        entry[index] += row.n;
    }

    let active: Vec<bool> = totals
        .iter()
        .map(|total| *total > 0.0 && *total >= options.min_attendees)
        .collect();
    if !active.iter().any(|flag| *flag) {
        return Err(AttendanceRenderError::NoPeriodsAboveMinAttendees);
    }

    let countries = top_countries(rows, options.top);
    struct LineData {
        country: String,
        shares: Vec<f64>,
        smoothed: Vec<f64>,
    }
    let lines: Vec<LineData> = countries
        .iter()
        .map(|country| {
            let shares: Vec<f64> = (0..periods.len())
                .map(|index| {
                    if !active[index] {
                        f64::NAN
                    } else {
                        let count = counts
                            .get(country)
                            .and_then(|series| series.get(index))
                            .copied()
                            .unwrap_or(0.0);
                        let denominator = if totals[index] == 0.0 {
                            1.0
                        } else {
                            totals[index]
                        };
                        100.0 * count / denominator
                    }
                })
                .collect();
            let smoothed = rolling_mean(&shares, options.smooth);
            LineData {
                country: country.clone(),
                shares,
                smoothed,
            }
        })
        .collect();

    let label_presence = presence_label(options.presence);
    let window_label = if options.smooth > 1 {
        format!("{}-period rolling mean", options.smooth)
    } else {
        "raw".to_owned()
    };
    let title = format!(
        "Top {} countries by 3GPP participation - {}ly",
        countries.len(),
        options.grain.as_str()
    );
    let subtitle = format!("{label_presence}, {window_label}");
    let chart_options = ChartOptions::new(title)
        .with_subtitle(subtitle)
        .with_y_label(format!("share of {label_presence} (%)"))
        .with_figsize(options.figsize, options.dpi);

    let primary: Vec<LineSeries> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            LineSeries::new(
                display_form(&line.country),
                line.smoothed
                    .iter()
                    .map(|value| if value.is_nan() { None } else { Some(*value) })
                    .collect(),
                timeline_color(&line.country, index),
            )
            .with_markers(true)
        })
        .collect();
    let raw_totals: Vec<Option<f64>> = (0..periods.len())
        .map(|index| {
            if active[index] {
                Some(totals[index])
            } else {
                None
            }
        })
        .collect();
    let secondary = vec![LineSeries::new(
        "total attendees",
        raw_totals,
        RgbColor::new(0xb0, 0xb0, 0xb0),
    )
    .with_dashed(true)
    .with_markers(true)];
    let spec = LineChartSpec::new(chart_options, periods.clone(), primary)
        .with_secondary(secondary)
        .with_secondary_y_label("total attendees (raw)");
    let png = render_line_chart_png(&spec)?;

    let mut result_rows = Vec::new();
    for line in &lines {
        let country = display_form(&line.country);
        for (index, period) in periods.iter().enumerate() {
            result_rows.push(CountryTimelineRow {
                period: period.clone(),
                country: country.clone(),
                share_pct: line.shares[index],
                smoothed_share_pct: line.smoothed[index],
                total_attendees: if active[index] {
                    totals[index]
                } else {
                    f64::NAN
                },
                active: active[index],
            });
        }
    }

    let mut sidecar = AttendanceSidecar::new("country_timeline", STATIC_CHART_KIND);
    sidecar.push_setting("grain", options.grain.as_str())?;
    sidecar.push_setting("top", options.top)?;
    sidecar.push_setting("smooth", options.smooth)?;
    sidecar.push_setting("min_attendees", options.min_attendees)?;
    sidecar.push_setting("presence", options.presence.as_str())?;
    sidecar.push_setting("basis", options.basis.as_str())?;
    sidecar.push_setting("version", options.version)?;
    sidecar.push_setting("weighted", options.weighted)?;
    sidecar.push_setting("period", period_setting(&options.period))?;
    sidecar.push_setting("dpi", options.dpi)?;
    sidecar.push_setting("figsize", format_figsize_pair(options.figsize))?;
    sidecar.set_columns([
        "period",
        "country",
        "share_pct",
        "smoothed_share_pct",
        "total_attendees",
        "active",
    ])?;
    for row in &result_rows {
        sidecar.push_row([
            row.period.clone(),
            row.country.clone(),
            format_csv_number(row.share_pct),
            format_csv_number(row.smoothed_share_pct),
            format_csv_number(row.total_attendees),
            if row.active { "True" } else { "False" }.to_owned(),
        ])?;
    }
    let sidecar_path = sidecar.write_image_and_sidecar(out_path, &png)?;
    Ok(CountryTimelineOutput {
        periods,
        countries,
        active,
        rows: result_rows,
        image_path: out_path.to_path_buf(),
        sidecar_path,
    })
}

/// Queries the attendance series and renders the timeline PNG plus sidecar.
pub fn country_timeline(
    conn: &Connection,
    options: impl Borrow<CountryTimelineOptions>,
    out_path: impl AsRef<Path>,
) -> Result<CountryTimelineOutput, AttendanceRenderError> {
    let options = options.borrow();
    let rows = country_series(
        conn,
        options.version,
        options.basis,
        options.presence,
        options.grain,
        options.weighted,
        None,
        options
            .period
            .as_ref()
            .map(|(start, end)| (start.as_str(), end.as_str())),
    )?;
    country_timeline_from_rows(&rows, options, out_path.as_ref())
}

/// Renders the timeline from precomputed series rows (data-level entry point).
pub fn country_timeline_with_rows(
    rows: &[SeriesRow],
    options: impl Borrow<CountryTimelineOptions>,
    out_path: impl AsRef<Path>,
) -> Result<CountryTimelineOutput, AttendanceRenderError> {
    country_timeline_from_rows(rows, options.borrow(), out_path.as_ref())
}

/// Alias for [`country_timeline`].
pub fn render_country_timeline(
    conn: &Connection,
    options: impl Borrow<CountryTimelineOptions>,
    out_path: impl AsRef<Path>,
) -> Result<CountryTimelineOutput, AttendanceRenderError> {
    country_timeline(conn, options, out_path)
}

// --- animated_pie ----------------------------------------------------------

/// Options for [`animated_pie`].
#[derive(Debug, Clone, PartialEq)]
pub struct AnimatedPieOptions {
    pub version: i64,
    pub basis: Basis,
    pub presence: Presence,
    pub weighted: bool,
    pub grain: Grain,
    pub top: usize,
    pub fps: f64,
    pub period: Option<(String, String)>,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for AnimatedPieOptions {
    fn default() -> Self {
        Self {
            version: 1,
            basis: Basis::Owner,
            presence: Presence::ConfirmedF2f,
            weighted: false,
            grain: Grain::Quarter,
            top: 13,
            fps: 1.5,
            period: None,
            dpi: 100,
            figsize: (12.0, 7.0),
        }
    }
}

/// One sidecar/result row of the animated pie.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimatedPieRow {
    pub period: String,
    pub country: String,
    pub value: f64,
    pub share_pct: f64,
}

/// Outcome of rendering the animated country pie.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimatedPieOutput {
    pub periods: Vec<String>,
    pub keys: Vec<String>,
    pub frame_delay_ms: u32,
    pub rows: Vec<AnimatedPieRow>,
    pub image_path: PathBuf,
    pub sidecar_path: PathBuf,
}

fn ordered_accumulate(entries: &mut Vec<(String, f64)>, key: &str, value: f64) {
    if let Some((_, total)) = entries.iter_mut().find(|(existing, _)| existing == key) {
        *total += value;
    } else {
        entries.push((key.to_owned(), value));
    }
}

fn ordered_lookup(entries: &[(String, f64)], key: &str) -> f64 {
    entries
        .iter()
        .find(|(existing, _)| existing == key)
        .map(|(_, value)| *value)
        .unwrap_or(0.0)
}

fn animated_values(counts: &[(String, f64)], keys: &[String]) -> Vec<f64> {
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if key == "others" {
            let head = if keys.last().map(|last| last == UNRESOLVED).unwrap_or(false) {
                &keys[..keys.len() - 1]
            } else {
                keys
            };
            let mut sum = 0.0;
            for (country, value) in counts {
                if country != UNRESOLVED && !head.iter().any(|entry| entry == country) {
                    sum += *value;
                }
            }
            out.push(sum);
        } else {
            out.push(ordered_lookup(counts, key));
        }
    }
    out
}

fn animated_pie_from_rows(
    rows: &[SeriesRow],
    options: &AnimatedPieOptions,
    out_path: &Path,
) -> Result<AnimatedPieOutput, AttendanceRenderError> {
    if rows.is_empty() {
        return Err(AttendanceRenderError::NoData);
    }
    if !options.fps.is_finite() || options.fps <= 0.0 {
        return Err(invalid_option("fps", "must be a positive finite number"));
    }
    let raw_delay = 1000.0 / options.fps;
    if !raw_delay.is_finite() || raw_delay <= 0.0 {
        return Err(invalid_option("fps", "produces an invalid frame delay"));
    }
    let duration_ms = (raw_delay as u32).max(100);

    let period_set: BTreeSet<String> = rows.iter().map(|row| row.period.clone()).collect();
    let periods: Vec<String> = period_set.into_iter().collect();
    let mut by_period: BTreeMap<String, Vec<(String, f64)>> = BTreeMap::new();
    for period in &periods {
        by_period.insert(period.clone(), Vec::new());
    }
    for row in rows {
        if let Some(entries) = by_period.get_mut(&row.period) {
            ordered_accumulate(entries, &row.country, row.n);
        }
    }

    let mut totals: Vec<(String, f64)> = Vec::new();
    for period in &periods {
        if let Some(entries) = by_period.get(period) {
            for (country, value) in entries {
                ordered_accumulate(&mut totals, country, *value);
            }
        }
    }
    let mut named: Vec<(String, f64)> = totals
        .iter()
        .filter(|(country, _)| country != UNRESOLVED)
        .cloned()
        .collect();
    named.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
    let mut keys: Vec<String> = named
        .iter()
        .take(options.top)
        .map(|(country, _)| country.clone())
        .collect();
    if named.len() > options.top {
        keys.push("others".to_owned());
    }
    let has_unresolved = periods.iter().any(|period| {
        by_period
            .get(period)
            .map(|entries| ordered_lookup(entries, UNRESOLVED) != 0.0)
            .unwrap_or(false)
    });
    if has_unresolved {
        keys.push(UNRESOLVED.to_owned());
    }
    if keys.is_empty() {
        return Err(RenderError::EmptyData.into());
    }
    let colors = animated_colors(&keys);

    let mut frames: Vec<GifFrame> = Vec::with_capacity(periods.len());
    for period in &periods {
        let counts = by_period.get(period).map(Vec::as_slice).unwrap_or(&[]);
        let values = animated_values(counts, &keys);
        let raw_total = sum_positive_zero(values.iter().copied());
        let total = if raw_total == 0.0 { 1.0 } else { raw_total };
        let unresolved = ordered_lookup(counts, UNRESOLVED);
        let note = format!("{:.0}% resolved", 100.0 * (total - unresolved) / total);
        let chart_options = ChartOptions::new(format!(
            "Delegates by country of 'Hiring Company' - {period}"
        ))
        .with_subtitle(format!("confirmed physical attendance, {note}"))
        .with_figsize(options.figsize, options.dpi);
        let slices: Vec<PieSlice> = keys
            .iter()
            .zip(&values)
            .map(|(key, value)| {
                let adjusted = if *value > 0.0 { *value } else { 1e-12 };
                PieSlice::new(display_form(key), adjusted).with_percentage(100.0 * value / total)
            })
            .collect();
        let spec = PieSpec::new(chart_options, slices)
            .with_colors(colors.clone())
            .with_legend_position(LegendPosition::Left)
            .with_percentage_decimals(1);
        let image: RgbImage = render_pie_rgb(&spec)?;
        frames.push(GifFrame::new(image, duration_ms));
    }
    let gif = encode_rgb_gif(&frames, true)?;

    let mut result_rows = Vec::new();
    for period in &periods {
        let counts = by_period.get(period).map(Vec::as_slice).unwrap_or(&[]);
        let values = animated_values(counts, &keys);
        let raw_total = sum_positive_zero(values.iter().copied());
        let total = if raw_total == 0.0 { 1.0 } else { raw_total };
        for (key, value) in keys.iter().zip(&values) {
            result_rows.push(AnimatedPieRow {
                period: period.clone(),
                country: display_form(key),
                value: *value,
                share_pct: 100.0 * value / total,
            });
        }
    }

    let mut sidecar = AttendanceSidecar::new("animated_pie", ANIMATION_TIMELINE_KIND);
    sidecar.push_setting("grain", options.grain.as_str())?;
    sidecar.push_setting("top", options.top)?;
    sidecar.push_setting("fps", options.fps)?;
    sidecar.push_setting("presence", options.presence.as_str())?;
    sidecar.push_setting("basis", options.basis.as_str())?;
    sidecar.push_setting("version", options.version)?;
    sidecar.push_setting("weighted", options.weighted)?;
    sidecar.push_setting("period", period_setting(&options.period))?;
    sidecar.push_setting("dpi", options.dpi)?;
    sidecar.push_setting("figsize", format_figsize_pair(options.figsize))?;
    sidecar.set_columns(["period", "country", "value", "share_pct"])?;
    for row in &result_rows {
        sidecar.push_row([
            row.period.clone(),
            row.country.clone(),
            format_csv_number(row.value),
            format_csv_number(row.share_pct),
        ])?;
    }
    let sidecar_path = sidecar.write_image_and_sidecar(out_path, &gif)?;
    Ok(AnimatedPieOutput {
        periods,
        keys,
        frame_delay_ms: duration_ms,
        rows: result_rows,
        image_path: out_path.to_path_buf(),
        sidecar_path,
    })
}

/// Queries the attendance series and renders the animated country pie GIF.
pub fn animated_pie(
    conn: &Connection,
    options: impl Borrow<AnimatedPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<AnimatedPieOutput, AttendanceRenderError> {
    let options = options.borrow();
    let rows = country_series(
        conn,
        options.version,
        options.basis,
        options.presence,
        options.grain,
        options.weighted,
        None,
        options
            .period
            .as_ref()
            .map(|(start, end)| (start.as_str(), end.as_str())),
    )?;
    animated_pie_from_rows(&rows, options, out_path.as_ref())
}

/// Renders the animated pie from precomputed series rows (data-level entry
/// point).
pub fn animated_pie_with_rows(
    rows: &[SeriesRow],
    options: impl Borrow<AnimatedPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<AnimatedPieOutput, AttendanceRenderError> {
    animated_pie_from_rows(rows, options.borrow(), out_path.as_ref())
}

/// Alias for [`animated_pie`].
pub fn render_animated_pie(
    conn: &Connection,
    options: impl Borrow<AnimatedPieOptions>,
    out_path: impl AsRef<Path>,
) -> Result<AnimatedPieOutput, AttendanceRenderError> {
    animated_pie(conn, options, out_path)
}

// --- group_bridges_heatmap -------------------------------------------------

/// Prepared group-bridge heatmap data.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupBridgesHeatmapData {
    /// Selected groups, alphabetically sorted (used on both axes).
    pub groups: Vec<String>,
    /// Symmetric people matrix in `groups` order (diagonal zero).
    pub matrix: Vec<Vec<f64>>,
    /// Bridge rows filtered to selected groups, in legacy bridge order.
    pub rows: Vec<GroupBridgeRow>,
}

/// Selects the top groups by summed bridge people and builds the symmetric
/// heatmap matrix with alphabetical axes.
pub fn prepare_group_bridges_heatmap(
    bridges: &[GroupBridgeRow],
    max_groups: usize,
) -> GroupBridgesHeatmapData {
    let mut totals: Vec<(String, i64)> = Vec::new();
    for row in bridges {
        for group in [&row.group_a, &row.group_b] {
            if let Some((_, total)) = totals.iter_mut().find(|(name, _)| name == group) {
                *total += row.people;
            } else {
                totals.push((group.clone(), row.people));
            }
        }
    }
    totals.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    totals.truncate(max_groups);
    let mut groups: Vec<String> = totals.into_iter().map(|(group, _)| group).collect();
    groups.sort();
    let index: BTreeMap<&str, usize> = groups
        .iter()
        .enumerate()
        .map(|(position, group)| (group.as_str(), position))
        .collect();
    let count = groups.len();
    let mut matrix = vec![vec![0.0_f64; count]; count];
    for row in bridges {
        if let (Some(&left), Some(&right)) = (
            index.get(row.group_a.as_str()),
            index.get(row.group_b.as_str()),
        ) {
            let value = row.people as f64;
            matrix[left][right] = value;
            matrix[right][left] = value;
        }
    }
    let rows = bridges
        .iter()
        .filter(|row| {
            index.contains_key(row.group_a.as_str()) && index.contains_key(row.group_b.as_str())
        })
        .cloned()
        .collect();
    GroupBridgesHeatmapData {
        groups,
        matrix,
        rows,
    }
}

/// Outcome of rendering the group-bridges heatmap.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupBridgesHeatmapOutput {
    pub groups: Vec<String>,
    pub matrix: Vec<Vec<f64>>,
    pub rows: Vec<GroupBridgeRow>,
    pub image_path: PathBuf,
    pub sidecar_path: PathBuf,
}

/// Renders the group-bridges heatmap from precomputed bridge rows.
pub fn group_bridges_heatmap_from_bridges(
    bridges: &[GroupBridgeRow],
    out_path: impl AsRef<Path>,
    max_groups: usize,
) -> Result<GroupBridgesHeatmapOutput, AttendanceRenderError> {
    let out_path = out_path.as_ref();
    let data = prepare_group_bridges_heatmap(bridges, max_groups);
    if data.groups.is_empty() {
        return Err(RenderError::EmptyData.into());
    }
    let chart_options =
        ChartOptions::new("People attending both working groups").with_figsize((10.0, 8.0), 150);
    let cells: Vec<Vec<Option<f64>>> = data
        .matrix
        .iter()
        .map(|row| row.iter().map(|value| Some(*value)).collect())
        .collect();
    let spec = HeatmapSpec::new(
        chart_options,
        data.groups.clone(),
        data.groups.clone(),
        cells,
    )
    .with_color_map(HeatmapColorMap::yl_or_rd())
    .with_colorbar(true, Some("distinct people".to_owned()));
    let png = render_heatmap_png(&spec)?;

    let mut sidecar = AttendanceSidecar::new("group_bridges_heatmap", STATIC_CHART_KIND);
    sidecar.push_setting("max_groups", max_groups)?;
    sidecar.push_setting("groups", data.groups.join("; "))?;
    sidecar.push_setting("dpi", 150_u32)?;
    sidecar.push_setting("figsize", "10x8")?;
    sidecar.set_columns(["group_a", "group_b", "people", "people_a", "people_b"])?;
    for row in &data.rows {
        sidecar.push_row([
            row.group_a.clone(),
            row.group_b.clone(),
            row.people.to_string(),
            row.people_a.to_string(),
            row.people_b.to_string(),
        ])?;
    }
    let sidecar_path = sidecar.write_image_and_sidecar(out_path, &png)?;
    Ok(GroupBridgesHeatmapOutput {
        groups: data.groups,
        matrix: data.matrix,
        rows: data.rows,
        image_path: out_path.to_path_buf(),
        sidecar_path,
    })
}

/// Queries group bridge counts and renders the group-bridges heatmap.
pub fn group_bridges_heatmap(
    conn: &Connection,
    out_path: impl AsRef<Path>,
    max_groups: usize,
) -> Result<GroupBridgesHeatmapOutput, AttendanceRenderError> {
    let bridges = group_bridges(conn)?;
    group_bridges_heatmap_from_bridges(&bridges, out_path, max_groups)
}

/// Renders the group-bridges heatmap with the legacy default `max_groups=18`.
pub fn render_group_bridges_heatmap(
    conn: &Connection,
    out_path: impl AsRef<Path>,
) -> Result<GroupBridgesHeatmapOutput, AttendanceRenderError> {
    group_bridges_heatmap(conn, out_path, DEFAULT_GROUP_BRIDGES_MAX_GROUPS)
}

// --- org_lift_heatmap ------------------------------------------------------

/// Prepared organisation-lift heatmap data.
#[derive(Debug, Clone, PartialEq)]
pub struct OrgLiftHeatmapData {
    /// Full labels in `OrgLift` order (used by sidecar rows).
    pub labels: Vec<String>,
    /// Display-truncated labels (first 26 characters) for axes/annotations.
    pub short_labels: Vec<String>,
    /// Matrix (`diagonal = 1.0`, off-diagonal lift or `0.0`).
    pub matrix: Vec<Vec<f64>>,
    /// Upper-triangle sidecar rows in `(i, j)` order with `i < j`.
    pub rows: Vec<OrgLiftHeatmapRow>,
    /// Colour scale upper bound (`max(2.0, max data)`).
    pub vmax: f64,
}

/// One sidecar/result row of the organisation-lift heatmap.
#[derive(Debug, Clone, PartialEq)]
pub struct OrgLiftHeatmapRow {
    pub org_a: String,
    pub org_b: String,
    pub lift: f64,
}

/// Builds the lift matrix, truncated labels and upper-triangle rows from an
/// [`OrgLift`] result.
pub fn prepare_org_lift_heatmap(lift: &OrgLift) -> OrgLiftHeatmapData {
    let ids = &lift.top_orgs;
    let count = ids.len();
    let labels: Vec<String> = (0..count)
        .map(|index| {
            lift.labels
                .get(index)
                .cloned()
                .unwrap_or_else(|| ids[index].to_string())
        })
        .collect();
    let short_labels: Vec<String> = labels
        .iter()
        .map(|label| label.chars().take(26).collect())
        .collect();
    let mut matrix = vec![vec![1.0_f64; count]; count];
    for (i, a) in ids.iter().enumerate() {
        for (j, b) in ids.iter().enumerate() {
            if i != j {
                matrix[i][j] = lift.matrix.get(&(*a, *b)).copied().unwrap_or(0.0);
            }
        }
    }
    let max_data = matrix
        .iter()
        .flat_map(|row| row.iter().copied())
        .fold(0.0_f64, |current, value| current.max(value));
    let vmax = max_data.max(2.0);
    let mut rows = Vec::new();
    for i in 0..count {
        for j in (i + 1)..count {
            rows.push(OrgLiftHeatmapRow {
                org_a: labels[i].clone(),
                org_b: labels[j].clone(),
                lift: lift.matrix.get(&(ids[i], ids[j])).copied().unwrap_or(0.0),
            });
        }
    }
    OrgLiftHeatmapData {
        labels,
        short_labels,
        matrix,
        rows,
        vmax,
    }
}

/// Outcome of rendering the organisation-lift heatmap.
#[derive(Debug, Clone, PartialEq)]
pub struct OrgLiftHeatmapOutput {
    pub labels: Vec<String>,
    pub rows: Vec<OrgLiftHeatmapRow>,
    pub matrix: Vec<Vec<f64>>,
    pub image_path: PathBuf,
    pub sidecar_path: PathBuf,
}

/// Source accepted by [`org_lift_heatmap`]: either an [`OrgLift`] result or a
/// database connection (computed with legacy defaults `top_n=30, min_co=10`).
pub trait OrgLiftSource {
    /// Resolves the lift report for heatmap rendering.
    fn resolve_org_lift(&self) -> Result<OrgLift, AttendanceRenderError>;
}

impl OrgLiftSource for OrgLift {
    fn resolve_org_lift(&self) -> Result<OrgLift, AttendanceRenderError> {
        Ok(self.clone())
    }
}

impl OrgLiftSource for Connection {
    fn resolve_org_lift(&self) -> Result<OrgLift, AttendanceRenderError> {
        Ok(org_lift(
            self,
            ORG_LIFT_DEFAULT_TOP_N,
            ORG_LIFT_DEFAULT_MIN_CO,
        )?)
    }
}

impl<T: OrgLiftSource + ?Sized> OrgLiftSource for &T {
    fn resolve_org_lift(&self) -> Result<OrgLift, AttendanceRenderError> {
        (*self).resolve_org_lift()
    }
}

/// Renders the organisation-lift heatmap from an [`OrgLift`] or a database
/// connection.
pub fn org_lift_heatmap<S: OrgLiftSource>(
    lift_or_db: S,
    out_path: impl AsRef<Path>,
) -> Result<OrgLiftHeatmapOutput, AttendanceRenderError> {
    let out_path = out_path.as_ref();
    let lift = lift_or_db.resolve_org_lift()?;
    let data = prepare_org_lift_heatmap(&lift);
    if data.labels.is_empty() {
        return Err(RenderError::EmptyData.into());
    }
    let count = data.labels.len();
    let center = data.vmax / 2.0;
    let chart_options = ChartOptions::new("Organisation co-presence lift (>1 = more than chance)")
        .with_figsize((11.0, 9.0), 150);
    let cells: Vec<Vec<Option<f64>>> = data
        .matrix
        .iter()
        .map(|row| row.iter().map(|value| Some(*value)).collect())
        .collect();
    let mut spec = HeatmapSpec::new(
        chart_options,
        data.short_labels.clone(),
        data.short_labels.clone(),
        cells,
    )
    .with_color_map(HeatmapColorMap::diverging_palette(
        DivergingPalette::RedBlue,
        center,
        0.0,
        data.vmax,
    ))
    .with_colorbar(true, Some("lift".to_owned()));
    if count <= 16 {
        spec = spec
            .with_annotations(1, Some(f64::MIN_POSITIVE))
            .with_diagonal_annotation(false);
    }
    let png = render_heatmap_png(&spec)?;

    let mut sidecar = AttendanceSidecar::new("org_lift_heatmap", STATIC_CHART_KIND);
    sidecar.push_setting("n_orgs", count)?;
    sidecar.push_setting("dpi", 150_u32)?;
    sidecar.push_setting("figsize", "11x9")?;
    sidecar.set_columns(["org_a", "org_b", "lift"])?;
    for row in &data.rows {
        sidecar.push_row([
            row.org_a.clone(),
            row.org_b.clone(),
            format_csv_number(row.lift),
        ])?;
    }
    let sidecar_path = sidecar.write_image_and_sidecar(out_path, &png)?;
    Ok(OrgLiftHeatmapOutput {
        labels: data.labels,
        rows: data.rows,
        matrix: data.matrix,
        image_path: out_path.to_path_buf(),
        sidecar_path,
    })
}

/// Renders the organisation-lift heatmap with legacy defaults (accepts an
/// [`OrgLift`] or a database connection).
pub fn render_org_lift_heatmap<S: OrgLiftSource>(
    lift_or_db: S,
    out_path: impl AsRef<Path>,
) -> Result<OrgLiftHeatmapOutput, AttendanceRenderError> {
    org_lift_heatmap(lift_or_db, out_path)
}
