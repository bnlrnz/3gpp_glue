//! Pure-Rust chart and GIF rendering foundation for the Stats role.
//!
//! Static charts and animated GIFs are drawn with `plotters` using the
//! `ab_glyph` backend and a bundled DejaVu Sans font. No system fonts,
//! subprocesses, clocks or randomness are used, so identical inputs produce
//! identical bytes on every run.
//!
//! The module provides:
//! - [`Dimensions`] / dpi-to-pixel helpers with bounded canvas sizes,
//! - [`ChartSpec`] and [`render_static_bar_png`] for deterministic PNG bar charts,
//! - [`OverlayBarSpec`] and [`render_static_overlay_png`] for legacy
//!   overlay-positive PNG bar charts (grey totals + yellow positives),
//! - [`AnimationFrame`], [`AnimationOptions`] and [`render_bar_gif`] for
//!   deterministic GIF bar-chart animations,
//! - [`RichFrame`], [`RichAnimationOptions`], [`AnimationScale`] and
//!   [`render_rich_bar_gif`] for SA3 timelines (per-frame sort/scale,
//!   overlay-positive frames, captions, label/total toggles),
//! - [`ChartSidecar`] for deterministic `# key: value` metadata plus CSV rows,
//!   written next to the image with the same stem and a `.txt` extension.
//!
//! Phase 4 builds the legacy chart classes, recipes and chart descriptions on
//! top of these primitives.

pub mod animation;
pub mod attendance;
pub mod bars;
pub mod canvas;
pub mod chart;
pub mod contributions;
pub mod font;
pub mod gif_encode;
pub mod heatmap;
pub mod line;
pub mod pie;
pub mod scatter;
pub mod sidecar;

pub use animation::{
    render_bar_gif, render_rich_bar_gif, AnimationFrame, AnimationOptions, AnimationScale,
    RichAnimationOptions, RichFrame, GIF_MAX_CENTISECOND_DELAY, MAX_ANIMATION_FRAMES,
};
pub use attendance::{
    animated_pie, animated_pie_with_rows, chart_description, collapse_header_value, country_pie,
    country_pie_with_shares, country_timeline, country_timeline_with_rows, format_compact_number,
    format_csv_number, group_bridges_heatmap, group_bridges_heatmap_from_bridges, org_lift_heatmap,
    period_setting, prepare_group_bridges_heatmap, prepare_org_lift_heatmap, render_animated_pie,
    render_country_pie, render_country_timeline, render_group_bridges_heatmap,
    render_org_lift_heatmap, render_roles_pie, roles_pie, roles_pie_with_shares,
    write_stats_sidecar, AnimatedPieOptions, AnimatedPieOutput, AnimatedPieRow,
    AttendanceRenderError, AttendanceSidecar, AttendanceSidecarValue, CountryPieOptions,
    CountryPieOutput, CountryPieRow, CountryTimelineOptions, CountryTimelineOutput,
    CountryTimelineRow, GroupBridgesHeatmapData, GroupBridgesHeatmapOutput, OrgLiftHeatmapData,
    OrgLiftHeatmapOutput, OrgLiftHeatmapRow, OrgLiftSource, RolesPieOptions, RolesPieOutput,
    RolesPieRow, CHART_DESCRIPTIONS, DEFAULT_ANIMATED_PIE_FILE, DEFAULT_COUNTRY_PIE_FILE,
    DEFAULT_COUNTRY_TIMELINE_FILE, DEFAULT_GROUP_BRIDGES_FILE, DEFAULT_GROUP_BRIDGES_MAX_GROUPS,
    DEFAULT_ORG_LIFT_FILE, DEFAULT_ROLES_PIE_FILE,
};
pub use bars::{
    render_horizontal_bar_png, render_horizontal_bar_rgb, render_stacked_bar_png,
    render_stacked_bar_rgb, HorizontalBarSpec, StackedBarRow, StackedBarSeries, StackedBarSpec,
    HORIZONTAL_BAR_DEFAULT_COLOR,
};
pub use canvas::{compose_horizontal, compose_vertical, ChartOptions, MarkerShape, RgbImage};
pub use chart::{
    encode_rgb_png, render_static_bar_png, render_static_bar_png_sized, render_static_overlay_png,
    render_static_overlay_png_sized, ChartSpec, Dimensions, OverlayBarSpec, OverlayCategory,
    OVERLAY_BACKGROUND_BAR_WIDTH, OVERLAY_BACKGROUND_COLOR, OVERLAY_FOREGROUND_BAR_WIDTH,
    OVERLAY_FOREGROUND_COLOR, STATIC_DPI,
};
pub use contributions::{
    chart_description as contribution_chart_description, company_cooperation,
    company_efficiency_chart, company_outcomes, company_spec_heatmap, company_wi_heatmap,
    concentration_chart, cooperation_heatmap, country_contributions, country_contributions_gif,
    country_cooperation, country_leverage, country_outcomes, country_spec_heatmap,
    country_wi_heatmap, cross_group_chart, cross_group_chart_from_db, host_effect_chart,
    lifecycle_chart, lift_nodes, negative_host_effect_all_by_year_charts,
    negative_host_effect_all_by_year_charts_from_db, negative_host_effect_all_chart,
    negative_host_effect_all_chart_from_db, negative_host_effect_all_year_chart,
    negative_host_effect_chart, outcome_chart, portfolio_heatmap, presence_effect_chart,
    render_all, render_all_with_options, rework_chart, write_sidecar, ChartOutput,
    CompanyEfficiencyOptions, ConcentrationChartOptions, ContributionRenderError,
    ContributionRenderInputs, CountryContributionsOptions, CountryContributionsTimelineOptions,
    CountryLeverageOptions, CountryLeverageOutput, CrossGroupChartOptions, HostEffectChartOptions,
    LifecycleChartOptions, LiftHeatmapOptions, NegativeHostEffectOptions, OutcomeChartOptions,
    PortfolioHeatmapOptions, PresenceEffectOptions, RenderAllOptions, ReworkChartOptions,
    DEFAULT_COMPANY_COOPERATION_FILE, DEFAULT_COMPANY_CROSS_GROUP_FILE,
    DEFAULT_COMPANY_EFFICIENCY_FILE, DEFAULT_COMPANY_LIFECYCLE_FILE, DEFAULT_COMPANY_OUTCOMES_FILE,
    DEFAULT_COMPANY_SPEC_HEATMAP_FILE, DEFAULT_COMPANY_WI_HEATMAP_FILE,
    DEFAULT_CONTRIBUTION_CONCENTRATION_FILE, DEFAULT_COUNTRY_CONTRIBUTIONS_FILE,
    DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE, DEFAULT_COUNTRY_COOPERATION_FILE,
    DEFAULT_COUNTRY_LEVERAGE_FILE, DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE,
    DEFAULT_COUNTRY_OUTCOMES_FILE, DEFAULT_COUNTRY_SPEC_HEATMAP_FILE,
    DEFAULT_COUNTRY_WI_HEATMAP_FILE, DEFAULT_HOST_EFFECT_FILE,
    DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE, DEFAULT_NEGATIVE_HOST_EFFECT_FILE,
    DEFAULT_PRESENCE_EFFECT_FILE, DEFAULT_REWORK_RATE_FILE,
    DESCRIPTIONS as CONTRIBUTION_DESCRIPTIONS, NEGATIVE_HOST_BY_YEAR_VMAX, NEGATIVE_HOST_FIELDS,
};
pub use font::{load_bundled_font, BUNDLED_FONT_BOLD, BUNDLED_FONT_REGULAR, FONT_FAMILY};
pub use gif_encode::{encode_rgb_gif, GifFrame};
pub use heatmap::{
    render_heatmap_png, render_heatmap_rgb, DivergingPalette, HeatmapColorMap, HeatmapSpec,
    SequentialPalette, HEATMAP_MISSING_COLOR,
};
pub use line::{render_line_chart_png, render_line_chart_rgb, LineChartSpec, LineSeries};
pub use pie::{
    render_pie_png, render_pie_rgb, LegendPosition, PieSlice, PieSpec, DEFAULT_PIE_COLORS,
};
pub use scatter::{
    render_scatter_png, render_scatter_rgb, ScatterLegendEntry, ScatterMarker, ScatterPoint,
    ScatterReferenceLine, ScatterSpec,
};
pub use sidecar::{
    chart_sidecar_path, format_sidecar_number, ChartSidecar, ANIMATION_DATA_FORMAT,
    ANIMATION_TIMELINE_KIND, STATIC_CHART_KIND,
};

use thiserror::Error;

/// Largest allowed width or height in pixels.
pub const MAX_DIMENSION_PX: u32 = 8192;

/// Largest allowed total pixel count (`width * height`) to bound memory.
pub const MAX_PIXELS: u64 = 16_000_000;

/// Largest allowed number of bar categories in one chart or animation.
pub const MAX_CATEGORIES: usize = 512;

/// Largest allowed number of series in one line chart.
pub const MAX_SERIES: usize = 64;

/// Largest allowed absolute numeric value rendered on a bar.
pub const MAX_ABS_VALUE: f64 = 1e15;

/// Default figure size in inches (legacy animation default).
pub const DEFAULT_FIGSIZE_IN: (f64, f64) = (12.0, 7.0);

/// Default animation dpi matching [`DEFAULT_FIGSIZE_IN`].
pub const DEFAULT_DPI: u32 = 120;

/// RGB colour in the public rendering API (independent of plotters types).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// Stable 20-colour palette following matplotlib's `tab20` colours.
pub const TAB20: [RgbColor; 20] = [
    RgbColor::new(31, 119, 180),
    RgbColor::new(174, 199, 232),
    RgbColor::new(255, 127, 14),
    RgbColor::new(255, 187, 120),
    RgbColor::new(44, 160, 44),
    RgbColor::new(152, 223, 138),
    RgbColor::new(214, 39, 40),
    RgbColor::new(255, 152, 150),
    RgbColor::new(148, 103, 189),
    RgbColor::new(197, 176, 213),
    RgbColor::new(140, 86, 75),
    RgbColor::new(196, 156, 148),
    RgbColor::new(227, 119, 194),
    RgbColor::new(247, 182, 210),
    RgbColor::new(127, 127, 127),
    RgbColor::new(199, 199, 199),
    RgbColor::new(188, 189, 34),
    RgbColor::new(219, 219, 141),
    RgbColor::new(23, 190, 207),
    RgbColor::new(158, 218, 229),
];

/// Default static bar colour (`tab:blue`).
pub const DEFAULT_BAR_COLOR: RgbColor = TAB20[0];

/// Colour used for folded `Other` categories, matching legacy `0.6` grey.
pub const OTHER_COLOR: RgbColor = RgbColor::new(153, 153, 153);

/// Errors from chart/GIF rendering and sidecar generation.
#[derive(Debug, Error)]
pub enum RenderError {
    #[error("chart has no data categories")]
    EmptyData,

    #[error("animation has no frames")]
    EmptyAnimation,

    #[error("animation frame {frame:?} has no data categories")]
    EmptyFrame { frame: String },

    #[error("invalid dimensions {width}x{height}: {reason}")]
    InvalidDimensions {
        width: u32,
        height: u32,
        reason: &'static str,
    },

    #[error("invalid figure size {width_in}x{height_in} at {dpi} dpi")]
    InvalidFigsize {
        width_in: f64,
        height_in: f64,
        dpi: u32,
    },

    #[error(
        "dimensions {width}x{height} exceed the limit of {max_dimension}px per side and {max_pixels} pixels"
    )]
    DimensionsTooLarge {
        width: u32,
        height: u32,
        max_dimension: u32,
        max_pixels: u64,
    },

    #[error("too many categories: {count} (limit {max})")]
    TooManyCategories { count: usize, max: usize },

    #[error("too many animation frames: {count} (limit {max})")]
    TooManyFrames { count: usize, max: usize },

    #[error("too many series: {count} (limit {max})")]
    TooManySeries { count: usize, max: usize },

    #[error("series {field} has {got} values, expected {expected}")]
    MismatchedSeriesLength {
        field: &'static str,
        expected: usize,
        got: usize,
    },

    #[error(
        "GIF frame {frame} has dimensions {width}x{height}, expected {expected_width}x{expected_height}"
    )]
    MismatchedFrameDimensions {
        frame: usize,
        expected_width: u32,
        expected_height: u32,
        width: u32,
        height: u32,
    },

    #[error("invalid {field} axis range {min}..{max}")]
    InvalidAxisRange {
        field: &'static str,
        min: f64,
        max: f64,
    },

    #[error("{context} value is invalid: {value} ({reason})")]
    InvalidValue {
        context: String,
        value: f64,
        reason: &'static str,
    },

    #[error("invalid option {field}: {reason}")]
    InvalidOption { field: &'static str, reason: String },

    #[error("label for {field} contains control characters: {value:?}")]
    InvalidLabel { field: &'static str, value: String },

    #[error("value for category {category:?} is not finite: {value}")]
    NonFiniteValue { category: String, value: f64 },

    #[error("value for category {category:?} is outside the supported range: {value}")]
    ValueOutOfRange { category: String, value: f64 },

    #[error("duplicate category {category:?} in frame {frame:?}")]
    DuplicateCategory { frame: String, category: String },

    #[error("invalid timing: {reason}")]
    InvalidTiming { reason: String },

    #[error("duplicate sidecar setting {0:?}")]
    DuplicateSetting(String),

    #[error("sidecar row has {got} fields, expected {expected}")]
    RowWidthMismatch { expected: usize, got: usize },

    #[error("sidecar image path has no file name: {0}")]
    MissingImageFileName(String),

    #[error("failed to register bundled font: {0}")]
    Font(String),

    #[error("drawing backend error: {0}")]
    Drawing(String),

    #[error("PNG encoding error: {0}")]
    Png(#[from] png::EncodingError),

    #[error("GIF encoding error: {0}")]
    Gif(#[from] gif::EncodingError),

    #[error(transparent)]
    Sidecar(#[from] glue_core::SidecarError),

    #[error(transparent)]
    Fs(#[from] glue_core::FsError),
}

pub(crate) fn validate_single_line(field: &'static str, value: &str) -> Result<(), RenderError> {
    if value.chars().any(char::is_control) {
        return Err(RenderError::InvalidLabel {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn validate_value(category: &str, value: f64) -> Result<(), RenderError> {
    if !value.is_finite() {
        return Err(RenderError::NonFiniteValue {
            category: category.to_owned(),
            value,
        });
    }
    if value.abs() > MAX_ABS_VALUE {
        return Err(RenderError::ValueOutOfRange {
            category: category.to_owned(),
            value,
        });
    }
    Ok(())
}

pub(crate) fn format_number(value: f64) -> String {
    let value = if value == 0.0 { 0.0 } else { value };
    if !value.is_finite() {
        return value.to_string();
    }
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{value:.0}");
    }
    let mut text = format!("{value:.3}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text == "-0" {
        "0".to_owned()
    } else {
        text
    }
}
