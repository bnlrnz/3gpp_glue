//! Contribution, company and country chart renderers ported from
//! `gpp_stats/render/contributions.py` (P4-15).
//!
//! Every renderer is deterministic and pure Rust: analytics come from the
//! P4-13 `analytics::contributions` API, images are drawn with the P4-09
//! raster primitives and the bundled DejaVu Sans font, and each image is
//! paired with a same-stem `.txt` sidecar written atomically. No Python,
//! subprocesses, network, clocks or randomness are used.
//!
//! Sidecars match the legacy `render/contributions.py` format exactly:
//! `chart_class`, `kind`, `description`, `image_file`, then the chart settings
//! in legacy insertion order, `# ---`, and an LF CSV table with minimal RFC
//! 4180 quoting. Booleans render as `True`/`False`, list settings join with
//! `"; "`, numbers use compact formatting, NaN row cells render empty and
//! `None` header settings render as `None`. Legacy `None` row values are also
//! written as empty CSV cells (matching Python `csv.DictWriter`).
//!
//! Chart classes (all 22):
//! - [`country_contributions`], [`country_contributions_gif`],
//! - [`country_leverage`] (writes `country_leverage.png` and
//!   `country_leverage_zoom.png`),
//! - [`country_outcomes`], [`company_outcomes`] (generic [`outcome_chart`]),
//! - [`concentration_chart`],
//! - [`host_effect_chart`],
//! - [`negative_host_effect_chart`], [`negative_host_effect_all_chart`],
//!   [`negative_host_effect_all_year_chart`],
//!   [`negative_host_effect_all_by_year_charts`],
//! - [`company_efficiency_chart`],
//! - [`country_spec_heatmap`], [`company_spec_heatmap`],
//!   [`country_wi_heatmap`], [`company_wi_heatmap`] (generic
//!   [`portfolio_heatmap`]),
//! - [`country_cooperation`], [`company_cooperation`] (generic
//!   [`cooperation_heatmap`]),
//! - [`presence_effect_chart`],
//! - [`rework_chart`],
//! - [`lifecycle_chart`],
//! - [`cross_group_chart`] / [`cross_group_chart_from_db`],
//! - [`render_all`] / [`render_all_with_options`].
//!
//! Functions accept either a directory (legacy `out_dir`, appending the
//! legacy filename) or an explicit image file path (`.png`/`.gif`) as their
//! output target, so callers can use either convention.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use plotters::style::text_anchor::{HPos, VPos};
use rusqlite::Connection;
use thiserror::Error;

use super::attendance::{
    format_compact_number, format_csv_number, AttendanceRenderError, AttendanceSidecar,
    AttendanceSidecarValue,
};
use super::bars::{
    render_horizontal_bar_png, render_horizontal_bar_rgb, render_stacked_bar_png,
    HorizontalBarSpec, StackedBarRow, StackedBarSeries, StackedBarSpec,
};
use super::canvas::{
    compose_horizontal, compose_vertical, draw_image, ChartOptions, FontSizes, RgbImage,
};
use super::chart::{render_static_bar_png_sized, ChartSpec, Dimensions};
use super::gif_encode::{encode_rgb_gif, GifFrame};
use super::heatmap::{
    render_heatmap_png, DivergingPalette, HeatmapColorMap, HeatmapSpec, HEATMAP_MISSING_COLOR,
};
use super::line::{render_line_chart_png, render_line_chart_rgb, LineChartSpec, LineSeries};
use super::scatter::{render_scatter_png, ScatterPoint, ScatterReferenceLine, ScatterSpec};
use super::{RenderError, RgbColor, ANIMATION_TIMELINE_KIND, STATIC_CHART_KIND};
use crate::analytics::{
    company_display_names, concentration_series_with, cooperation_pairs_with,
    cross_group_footprint_with, host_effect, lifecycle_series_with, negative_host_effect,
    negative_host_effect_all_groups, negative_host_effect_all_groups_by_year, outcome_table_top,
    portfolio_table_top, rework_table_with, select, totals, totals_with, AttendanceTables,
    ContributionData, ContributionsError, CooperationRow, CrossGroupRow, Dimension, HostEffectRow,
    NegativeHostCoverage, NegativeHostOptions, NegativeHostPayload, NegativeHostRow,
    PortfolioColumn, Presence,
};
use crate::resolve::embedded_labels;

// --- default output filenames (legacy names) -------------------------------

pub const DEFAULT_COUNTRY_CONTRIBUTIONS_FILE: &str = "country_contributions.png";
pub const DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE: &str = "country_contributions_timeline.gif";
pub const DEFAULT_COUNTRY_LEVERAGE_FILE: &str = "country_leverage.png";
pub const DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE: &str = "country_leverage_zoom.png";
pub const DEFAULT_COUNTRY_OUTCOMES_FILE: &str = "country_outcomes.png";
pub const DEFAULT_COMPANY_OUTCOMES_FILE: &str = "company_outcomes.png";
pub const DEFAULT_CONTRIBUTION_CONCENTRATION_FILE: &str = "contribution_concentration.png";
pub const DEFAULT_HOST_EFFECT_FILE: &str = "host_effect.png";
pub const DEFAULT_NEGATIVE_HOST_EFFECT_FILE: &str = "negative_host_effect.png";
pub const DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE: &str = "negative_host_effect_all.png";
pub const DEFAULT_COMPANY_EFFICIENCY_FILE: &str = "company_efficiency.png";
pub const DEFAULT_COUNTRY_SPEC_HEATMAP_FILE: &str = "country_spec_heatmap.png";
pub const DEFAULT_COMPANY_SPEC_HEATMAP_FILE: &str = "company_spec_heatmap.png";
pub const DEFAULT_COUNTRY_WI_HEATMAP_FILE: &str = "country_wi_heatmap.png";
pub const DEFAULT_COMPANY_WI_HEATMAP_FILE: &str = "company_wi_heatmap.png";
pub const DEFAULT_COUNTRY_COOPERATION_FILE: &str = "country_cooperation.png";
pub const DEFAULT_COMPANY_COOPERATION_FILE: &str = "company_cooperation.png";
pub const DEFAULT_PRESENCE_EFFECT_FILE: &str = "presence_effect.png";
pub const DEFAULT_REWORK_RATE_FILE: &str = "rework_rate.png";
pub const DEFAULT_COMPANY_LIFECYCLE_FILE: &str = "company_lifecycle.png";
pub const DEFAULT_COMPANY_CROSS_GROUP_FILE: &str = "company_cross_group.png";

/// Fixed colour-scale cap used by the per-year negative-host-effect family.
pub const NEGATIVE_HOST_BY_YEAR_VMAX: f64 = 2.0;

/// Sidecar column order for negative host effect heatmaps.
pub const NEGATIVE_HOST_FIELDS: &[&str] = &[
    "host_country",
    "delegate_country",
    "eligible",
    "mask_reason",
    "n_hosted_meetings",
    "hosted_meetings",
    "n_baseline_meetings",
    "actual_people",
    "expected_people",
    "baseline_people",
    "actual_share_pct",
    "baseline_share_pct",
    "presence_ratio",
    "deficit_pp",
    "delegate_kind",
];

pub const DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "country_contributions",
        r#"Bar chart of clean SA3 contributions by owner country (all sources, co-authored docs split 1/n, institutions excluded). Read: bar length = written input weight per country, i.e. who fills the SA3 agenda. Longer = more agenda influence through documents (not attendance). Caveat: unresolved companies and SDO/chair sources are excluded; see the sidecar for each country's share."#,
    ),
    (
        "country_contributions_timeline",
        r#"Animated cumulative bar chart of clean SA3 contributions by owner country, one frame per meeting. Read: bars only grow; the final frame is the all-time total. Watch for overtakes (rank changes), late surges and countries that plateau after early dominance. Category order/colours are fixed from the final totals so movement is comparable across frames."#,
    ),
    (
        "country_leverage",
        r#"Scatter of contribution share (y) vs confirmed face-to-face delegate share (x) by country, matched SA3 meetings only. Read: the dashed diagonal = voice proportional to presence. Above the diagonal a country punches above its physical weight (many docs per delegate); below it, presence-heavy but document-light. Distance from the diagonal, not just position, is the signal; small countries swing most, so treat tiny shares cautiously."#,
    ),
    (
        "country_leverage_zoom",
        r#"Zoomed variant of country_leverage, restricted to the countries clustered near the origin (both shares at or below the zoom limit in the sidecar settings) so their separation and labels are legible instead of overlapping. Read exactly as country_leverage — dashed diagonal = proportional voice, above it punches above weight — but only the small-share countries are shown; large countries outside the zoom window stay in country_leverage.png and are listed by the main chart's sidecar."#,
    ),
    (
        "country_outcomes",
        r#"100% stacked bars of outcome mix (positive/pending/negative) for clean technical contributions by country. Read: the green share = fraction of technically-submitted docs ending approved/agreed/merged/endorsed — a success-rate proxy, not volume (bar order is by volume). Long red = many withdrawn/not-pursued docs; long orange = undecided/unfinished business. Compare countries of similar volume; outcome also reflects topic contention, not only document quality."#,
    ),
    (
        "company_outcomes",
        r#"100% stacked bars of outcome mix (positive/pending/negative) for clean technical contributions by company. Read like country_outcomes: green share = success rate among technical docs, red = rejection/withdrawal, orange = pending. A company high in the list with a long green bar is both prolific and successful; a long orange bar points to contested or unfinished work items rather than outright failure."#,
    ),
    (
        "contribution_concentration",
        r#"Per-meeting concentration lines: HHI (top panel, 0-1) and top-5 share (bottom) of clean contributions by country and by company, plus grey attendance-country HHI. Read: HHI near 1 = one player dominates the meeting's input, near 0 = spread across many. Rising lines mean SA3 input is consolidating into fewer hands; a gap between contribution HHI and attendance HHI shows documents are more (or less) concentrated than the people in the room."#,
    ),
    (
        "host_effect",
        r#"Two panels per meeting. Top: host country's share of clean contributions, with a diamond marking that country's own share in the nearest meetings it did NOT host (its non-host baseline). Bottom: excess = local share minus that baseline, in percentage points (blue above zero, red below). Read the bottom panel for a home-team boost: a big country (e.g. China in Wuhan/Dalian) has a tall top bar even with no boost if its baseline diamond is just as high, while a small country can show a large excess from a modest-looking top bar. Meetings with unknown/online location are excluded, and rows with too few non-host meetings for a baseline are marked in the sidecar."#,
    ),
    (
        "negative_host_effect",
        r#"Heatmap of the negative host effect on confirmed face-to-face attendance: rows are host countries, columns are delegate countries. Each cell is the ratio of a delegate country's actual confirmed-F2F share at meetings hosted in that country to its own baseline share in the nearest meetings not hosted there (host-country delegates excluded from both denominators). 1.0 = baseline presence; cells well below 1 (deep in the red) mean that country's delegates are largely absent in person when the meeting is hosted there — consistent with visa/entry barriers for that country pair, though distance, cost and travel policy also contribute. Colours: red = fewer attendances than usual (ratio towards 0), neutral near 1.0 = as usual, green = more than usual. Grey cells are insufficient data, cut off at fewer than 2 hosted meetings, fewer than 3 baseline meetings, or fewer than 30 baseline-expected people (see sidecar mask reasons); the diagonal is the host country itself (the positive host effect, see host_effect). Only major delegate countries are shown — at least the 10 largest by confirmed-F2F attendance always (e.g. China, US, UK, Germany, India, Korea, Sweden, Finland, Spain, Italy), beyond those only countries reaching 2% of all delegates — and hosts with no eligible cell are dropped — small countries would otherwise produce dramatic-looking ratios from a handful of people. Matched SA3 meetings only, confirmed F2F attendance only — online presence is not counted. The US Gov and UK Gov columns on the right are agency-based overlays (subsets of US/UK delegates, same non-host denominator and ratio scale); they use a lower expected-people cutoff (>=5 vs >=30) because those groups are small."#,
    ),
    (
        "negative_host_effect_all",
        r#"All-3GPP-groups variant of negative_host_effect: rows are host countries, columns are delegate countries, cells are confirmed-F2F presence ratios (actual share at meetings hosted in that country vs the country's baseline share in the nearest meetings not hosted there, host excluded from denominators) pooled over every 3GPP group in the portal DB, not just SA3. 1.0 = baseline; red cells well below 1 mean a country's delegates rarely appear in person in that host country, consistent with visa/entry barriers for that pair. Colours: red = fewer attendances than usual (ratio towards 0), neutral near 1.0 = as usual, green = more than usual. Grey = insufficient data (cutoff: fewer than 2 hosted or 3 baseline meetings, or fewer than 30 baseline-expected people; at least the 10 largest delegate countries always shown, other countries below 2% of all delegates excluded). Only meetings whose location maps to a known country are included (see sidecar coverage); confirmed F2F attendance only. The US Gov and UK Gov columns on the right are agency-based overlays (subsets of US/UK delegates, same non-host denominator and ratio scale) with a lower expected-people cutoff (>=5 vs >=30)."#,
    ),
    (
        "negative_host_effect_all_by_year",
        r#"Per-calendar-year variant of negative_host_effect_all: one heatmap per meeting start year, same confirmed-F2F presence-ratio definition and thresholds, but pooled only over meetings starting in that year (actual and baseline meetings alike; the year and period are in the title and sidecar settings, and coverage counts only that year's meetings). Read like negative_host_effect_all, but note the major delegate countries are selected within the year, so columns can differ between years, and sparse years/hosts fall grey more often. All years share one fixed colour scale (vmax 2.0, recorded in the sidecar) so colours are comparable across years. The pooled negative_host_effect_all chart over the complete period is generated unchanged alongside these files. US Gov / UK Gov overlay columns use the same lower expected-people cutoff (>=5 vs >=30) but are usually even sparser within a single year."#,
    ),
    (
        "company_efficiency",
        r#"Scatter per company: clean contributions (y, weighted 1/n) vs distinct confirmed face-to-face delegates summed per matched meeting (x); bubble size = meetings attended. Read: upper-left = high written output per delegate (small expert teams that punch above their presence); lower-right = large delegations with little per-capita output (presence without drafting). Large bubbles are regulars; small bubbles far up are one-meeting bursts. Matched SA3 meetings only — companies absent from the portal DB are missing, not zero."#,
    ),
    (
        "country_spec_heatmap",
        r#"Heatmap of clean contributions by country (rows) and specification (columns), row-normalised to % of the row's total. Read: bright cells = a country's specialisations (where an outsized share of its own output goes); read across a row for its profile, down a column to see which countries concentrate most on that spec. It shows relative focus, not volume — pair with country_contributions for absolute weight."#,
    ),
    (
        "company_spec_heatmap",
        r#"Heatmap of clean contributions by company (rows) and specification (columns), row-normalised to % of the row's total. Read: bright cells = company specialisations; a row dominated by one spec is a specialist, an even row a generalist. Down a column compares focus on a spec, not who writes most on it — use the sidecar totals for volume."#,
    ),
    (
        "country_wi_heatmap",
        r#"Heatmap of clean contributions by country (rows) and work item (columns), row-normalised to % of the row's total. Read: bright cells = countries driving (or heavily engaged in) particular WIs; useful for spotting ownership of short-lived items. Because WIs die quickly, treat isolated bright cells as single-meeting campaigns unless the sidecar meetings confirm persistence."#,
    ),
    (
        "company_wi_heatmap",
        r#"Heatmap of clean contributions by company (rows) and work item (columns), row-normalised to % of the row's total. Read: bright cells = the WIs a company invests in; rows with one bright cell are single-issue players, broad rows are portfolio contributors. As with the spec heatmap this is focus (% of own output), not absolute volume."#,
    ),
    (
        "country_cooperation",
        r#"Co-authorship lift heatmap between countries (clean docs): cell >1 = the pair co-authors more often than expected from their individual volumes, <1 = less, diagonal ignored. Read: dark off-diagonal cells are real alliances/blocs; pale cells are pairs that rarely write together despite their size. Lift can spike for rare pairs — cross-check the doc counts in the sidecar before calling something a bloc."#,
    ),
    (
        "company_cooperation",
        r#"Co-authorship lift heatmap between companies (clean docs): cell >1 = co-author more than chance given both volumes, <1 = less, diagonal ignored. Read: dark cells mark habitual co-authorship partnerships; compare with the SA3-only coop chart, which shows raw counts for one selected source. Rare pairs can show extreme lift on tiny counts — verify in the sidecar. Agency keys are folded into synthetic UK Gov / US Gov nodes (always shown, like BSI); Radix Security counts as Montsecure."#,
    ),
    (
        "presence_effect",
        r#"Per matched meeting: bars = clean contribution volume (red bars = online meetings), line = country concentration (HHI). Read: compare red vs ordinary bars — if online meetings keep volume but the HHI line rises, remote participation narrows the contributor base to the big players; if volume drops with stable HHI, remote mainly costs output, not diversity. Only portal-matched meetings are shown."#,
    ),
    (
        "rework_rate",
        r#"Horizontal bars: revised (unclean) docs per clean doc by company (companies with at least 10 clean weighted docs). Read: 0.30 means ~30 revisions per 100 clean docs — an iteration/process-cost signal, not a quality verdict. High values suggest contested topics, late editorial churn or a fast-moving work item; low values suggest documents pass with few revisions. Compare companies of similar volume (sidecar) — small denominators are filtered out."#,
    ),
    (
        "company_lifecycle",
        r#"Grouped bars per meeting: green = companies contributing for the first time, red = companies seen for the last time, blue line = active companies that meeting (only companies with at least 5 clean weighted docs count). Read: green consistently above red = an expanding contributor base; red spikes = exit waves. Caveat: the final meeting mechanically shows many 'departing' companies (their last appearance is the last meeting) — discount the last bar pair."#,
    ),
    (
        "company_cross_group",
        r#"Bars for top SA3 contributors: distinct other 3GPP groups attended (confirmed F2F), annotated with distinct people outside SA3 vs in SA3 and SA3 doc weight. Read: long bars = broad 3GPP footprint (generalists present everywhere); short bars with high SA3 weight = SA3 specialists. Compare the annotation: many people outside SA3 but few SA3 docs means the company's 3GPP centre of gravity lies elsewhere. Attendance-side only — says nothing about their other-group docs."#,
    ),
];

/// Looks up the exact legacy description for one contribution chart class.
pub fn chart_description(chart_class: &str) -> Option<&'static str> {
    DESCRIPTIONS
        .iter()
        .find(|(key, _)| *key == chart_class)
        .map(|(_, description)| *description)
}

/// Typed errors from contribution chart rendering and sidecars.
#[derive(Debug, Error)]
pub enum ContributionRenderError {
    /// Analytics query/aggregation failure.
    #[error(transparent)]
    Analytics(#[from] ContributionsError),

    /// Rendering primitive failure.
    #[error(transparent)]
    Render(#[from] RenderError),

    /// Sidecar validation failure.
    #[error(transparent)]
    Sidecar(#[from] glue_core::SidecarError),

    /// Atomic file write failure.
    #[error(transparent)]
    Fs(#[from] glue_core::FsError),

    /// Attendance sidecar helper failure.
    #[error(transparent)]
    Attendance(#[from] AttendanceRenderError),

    /// The requested selection produced no rows to render.
    #[error("no data for the requested contribution chart")]
    NoData,

    /// Unknown contribution chart class in a sidecar.
    #[error("unknown contribution chart class: {0}")]
    UnknownChartClass(String),

    /// Invalid option value.
    #[error("invalid option {field}: {reason}")]
    InvalidOption { field: &'static str, reason: String },
}

/// Paths of one rendered image and its same-stem `.txt` sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartOutput {
    /// Resolved output image path.
    pub image_path: PathBuf,
    /// Same-stem `.txt` sidecar path.
    pub sidecar_path: PathBuf,
}

/// Result of [`country_leverage`], including the zoom variant it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountryLeverageOutput {
    pub image_path: PathBuf,
    pub sidecar_path: PathBuf,
    pub zoom_image_path: PathBuf,
    pub zoom_sidecar_path: PathBuf,
}

// --- typed options with legacy defaults ------------------------------------

/// Options for [`country_contributions`].
#[derive(Debug, Clone, PartialEq)]
pub struct CountryContributionsOptions {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryContributionsOptions {
    fn default() -> Self {
        Self {
            top: 15,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

/// Options for [`country_contributions_gif`].
#[derive(Debug, Clone, PartialEq)]
pub struct CountryContributionsTimelineOptions {
    pub top: usize,
    pub fps: f64,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryContributionsTimelineOptions {
    fn default() -> Self {
        Self {
            top: 12,
            fps: 1.5,
            dpi: 100,
            figsize: (12.0, 7.0),
        }
    }
}

/// Options for [`country_leverage`] (also controls the zoom variant).
#[derive(Debug, Clone, PartialEq)]
pub struct CountryLeverageOptions {
    pub min_share: f64,
    pub zoom_max_share: f64,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryLeverageOptions {
    fn default() -> Self {
        Self {
            min_share: 0.5,
            zoom_max_share: 5.0,
            dpi: 150,
            figsize: (11.0, 7.0),
        }
    }
}

/// Options for the country/company outcome charts.
#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeChartOptions {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for OutcomeChartOptions {
    fn default() -> Self {
        Self {
            top: 15,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

/// Options for [`concentration_chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct ConcentrationChartOptions {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for ConcentrationChartOptions {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 8.0),
        }
    }
}

/// Options for [`host_effect_chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct HostEffectChartOptions {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for HostEffectChartOptions {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 8.0),
        }
    }
}

/// Options for the negative host effect heatmap family.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NegativeHostEffectOptions {
    /// Optional explicit colour-scale maximum; `None` keeps the legacy
    /// automatic scale (`min(max(finite_max, 1.25), 2.0)`).
    pub vmax: Option<f64>,
}

/// Options for [`company_efficiency_chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompanyEfficiencyOptions {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CompanyEfficiencyOptions {
    fn default() -> Self {
        Self {
            top: 25,
            dpi: 150,
            figsize: (12.0, 7.0),
        }
    }
}

/// Options for the portfolio (`spec`/`wi`) heatmaps.
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioHeatmapOptions {
    pub top_rows: usize,
    pub top_cols: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for PortfolioHeatmapOptions {
    fn default() -> Self {
        Self {
            top_rows: 15,
            top_cols: 15,
            dpi: 150,
            figsize: (14.0, 7.0),
        }
    }
}

/// Options for the cooperation lift heatmaps.
#[derive(Debug, Clone, PartialEq)]
pub struct LiftHeatmapOptions {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for LiftHeatmapOptions {
    fn default() -> Self {
        Self {
            top: 15,
            dpi: 150,
            figsize: (11.0, 9.0),
        }
    }
}

/// Options for [`presence_effect_chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct PresenceEffectOptions {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for PresenceEffectOptions {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

/// Options for [`rework_chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReworkChartOptions {
    pub min_clean: f64,
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for ReworkChartOptions {
    fn default() -> Self {
        Self {
            min_clean: 10.0,
            top: 25,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

/// Options for [`lifecycle_chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct LifecycleChartOptions {
    pub min_docs: f64,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for LifecycleChartOptions {
    fn default() -> Self {
        Self {
            min_docs: 5.0,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

/// Options for [`cross_group_chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct CrossGroupChartOptions {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CrossGroupChartOptions {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

/// Options accepted by [`render_all_with_options`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RenderAllOptions {
    pub country_contributions: CountryContributionsOptions,
    pub country_contributions_timeline: CountryContributionsTimelineOptions,
    pub outcomes: OutcomeChartOptions,
    pub concentration: ConcentrationChartOptions,
    pub portfolio: PortfolioHeatmapOptions,
    pub cooperation: LiftHeatmapOptions,
    pub rework: ReworkChartOptions,
    pub lifecycle: LifecycleChartOptions,
    pub cross_group: CrossGroupChartOptions,
    pub country_leverage: CountryLeverageOptions,
    pub host_effect: HostEffectChartOptions,
    pub negative_host_effect: NegativeHostEffectOptions,
    pub company_efficiency: CompanyEfficiencyOptions,
    pub presence_effect: PresenceEffectOptions,
}

/// Optional attendance and precomputed attendance-side analytics for
/// [`render_all`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ContributionRenderInputs<'a> {
    /// Matched attendance tables; enables the attendance-side charts.
    pub attendance: Option<&'a AttendanceTables>,
    /// Precomputed cross-group footprint rows.
    pub cross_group: Option<&'a [CrossGroupRow]>,
    /// Precomputed pooled all-groups negative host effect payload.
    pub negative_host_all: Option<&'a NegativeHostPayload>,
    /// Precomputed per-year all-groups negative host effect payloads.
    pub negative_host_all_by_year: Option<&'a BTreeMap<i32, NegativeHostPayload>>,
}

// --- shared helpers ---------------------------------------------------------

fn resolve_image_path(target: impl AsRef<Path>, default_filename: &str) -> PathBuf {
    let target = target.as_ref();
    if target.is_dir() || target.extension().is_none() {
        target.join(default_filename)
    } else {
        target.to_path_buf()
    }
}

fn split_title(title: &str) -> (String, Option<String>) {
    let mut lines = title.split('\n');
    let first = lines.next().unwrap_or("").to_owned();
    let rest: Vec<&str> = lines.collect();
    let subtitle = if rest.is_empty() {
        None
    } else {
        Some(rest.join(" "))
    };
    (first, subtitle)
}

fn chart_options(
    title: &str,
    x_label: Option<&str>,
    y_label: Option<&str>,
    figsize: (f64, f64),
    dpi: u32,
) -> ChartOptions {
    let (first, subtitle) = split_title(title);
    let mut options = ChartOptions::new(first)
        .with_subtitle_opt(subtitle)
        .with_figsize(figsize, dpi);
    if let Some(label) = x_label {
        options = options.with_x_label(label);
    }
    if let Some(label) = y_label {
        options = options.with_y_label(label);
    }
    options
}

fn round_to(value: f64, decimals: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.decimals$}")
        .parse::<f64>()
        .unwrap_or(value)
}

fn sum_f64(values: impl IntoIterator<Item = f64>) -> f64 {
    values.into_iter().fold(0.0, |total, value| total + value)
}

fn format_figsize_pair(figsize: (f64, f64)) -> String {
    format!(
        "{}x{}",
        format_compact_number(figsize.0),
        format_compact_number(figsize.1)
    )
}

fn fmt_opt_f64(value: Option<f64>) -> String {
    match value {
        Some(value) => format_csv_number(value),
        None => String::new(),
    }
}

fn fmt_opt_i64(value: Option<i64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => String::new(),
    }
}

fn fmt_opt_str(value: Option<&str>) -> String {
    value.unwrap_or("").to_owned()
}

fn fmt_bool(value: bool) -> String {
    if value { "True" } else { "False" }.to_owned()
}

fn ordered_add_f64(entries: &mut Vec<(String, f64)>, key: &str, delta: f64) {
    if let Some((_, value)) = entries.iter_mut().find(|(existing, _)| existing == key) {
        *value += delta;
    } else {
        entries.push((key.to_owned(), delta));
    }
}

fn ordered_add_i64(entries: &mut Vec<(String, i64)>, key: &str, delta: i64) {
    if let Some((_, value)) = entries.iter_mut().find(|(existing, _)| existing == key) {
        *value += delta;
    } else {
        entries.push((key.to_owned(), delta));
    }
}

fn ordered_lookup_f64(entries: &[(String, f64)], key: &str) -> f64 {
    entries
        .iter()
        .find(|(existing, _)| existing == key)
        .map(|(_, value)| *value)
        .unwrap_or(0.0)
}

fn ordered_lookup_i64(entries: &[(String, i64)], key: &str) -> i64 {
    entries
        .iter()
        .find(|(existing, _)| existing == key)
        .map(|(_, value)| *value)
        .unwrap_or(0)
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

fn build_sidecar(
    chart_class: &str,
    kind: &str,
    settings: Vec<(String, AttendanceSidecarValue)>,
    columns: &[&str],
    rows: Vec<Vec<String>>,
) -> Result<AttendanceSidecar, ContributionRenderError> {
    let description = chart_description(chart_class)
        .ok_or_else(|| ContributionRenderError::UnknownChartClass(chart_class.to_owned()))?;
    let mut sidecar = AttendanceSidecar::new(chart_class, kind).with_description(description);
    for (key, value) in settings {
        sidecar.push_setting(key, value)?;
    }
    sidecar.set_columns(columns.iter().map(|column| (*column).to_owned()))?;
    for row in rows {
        sidecar.push_row(row)?;
    }
    Ok(sidecar)
}

/// Writes a same-stem `.txt` sidecar for a contribution chart class.
///
/// This mirrors legacy `write_sidecar` for callers that manage image bytes
/// themselves. Chart renderers use the same builder and also write the image
/// atomically.
pub fn write_sidecar(
    image_path: impl AsRef<Path>,
    chart_class: &str,
    kind: &str,
    settings: &[(String, AttendanceSidecarValue)],
    columns: &[&str],
    rows: &[Vec<String>],
) -> Result<PathBuf, ContributionRenderError> {
    let sidecar = build_sidecar(chart_class, kind, settings.to_vec(), columns, rows.to_vec())?;
    Ok(sidecar.write_sidecar_for_image(image_path.as_ref())?)
}

fn finish_chart(
    image_path: PathBuf,
    image_bytes: &[u8],
    sidecar: AttendanceSidecar,
) -> Result<ChartOutput, ContributionRenderError> {
    let sidecar_path = sidecar.write_image_and_sidecar(&image_path, image_bytes)?;
    Ok(ChartOutput {
        image_path,
        sidecar_path,
    })
}

fn bar_upper(max_value: f64, factor: f64, fallback: f64) -> f64 {
    if max_value.is_finite() && max_value > 0.0 {
        max_value * factor
    } else {
        fallback
    }
}

#[allow(clippy::too_many_arguments)]
fn render_horizontal_chart(
    title: &str,
    x_label: &str,
    y_label: &str,
    labels: Vec<String>,
    values: Vec<f64>,
    colors: Vec<RgbColor>,
    annotations: Vec<Option<String>>,
    value_range: Option<(f64, f64)>,
    figsize: (f64, f64),
    dpi: u32,
) -> Result<Vec<u8>, ContributionRenderError> {
    let rows: Vec<(String, f64)> = labels.into_iter().zip(values).collect();
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let options = chart_options(title, Some(x_label), Some(y_label), figsize, dpi);
    let mut spec = HorizontalBarSpec::new(options, rows);
    if !colors.is_empty() {
        spec = spec.with_colors(colors);
    }
    if !annotations.is_empty() {
        spec = spec.with_annotations(annotations);
    }
    if let Some(range) = value_range {
        spec = spec.with_value_range(range);
    }
    Ok(render_horizontal_bar_png(&spec)?)
}

// --- country contributions --------------------------------------------------

/// Horizontal bar chart of clean SA3 contributions by owner country.
///
/// Writes the image and sidecar to `out_path` (a directory appends
/// `country_contributions.png`).
pub fn country_contributions(
    data: &ContributionData,
    options: impl Borrow<CountryContributionsOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let all_rows = totals(&data.parts, Dimension::Country);
    let total = sum_f64(all_rows.iter().map(|row| row.value));
    let total = if total == 0.0 { 1.0 } else { total };
    let rows: Vec<_> = all_rows.into_iter().take(options.top).collect();
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let names: Vec<String> = rows.iter().map(|row| row.name.clone()).collect();
    let values: Vec<f64> = rows.iter().map(|row| row.value).collect();
    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.name.clone(),
                format_csv_number(row.value),
                format_csv_number(round_to(100.0 * row.value / total, 2)),
            ]
        })
        .collect();
    let max_value = values.iter().copied().fold(0.0_f64, f64::max);
    let png = render_horizontal_chart(
        "Clean SA3 contributions by owner country\n(all sources, co-authored 1/n, institutions excluded)",
        "Contributions",
        "Country",
        names,
        values,
        Vec::new(),
        Vec::new(),
        Some((0.0, bar_upper(max_value, 1.15, 1.0))),
        options.figsize,
        options.dpi,
    )?;
    let settings = vec![
        ("top".to_owned(), AttendanceSidecarValue::from(options.top)),
        (
            "docs_total".to_owned(),
            AttendanceSidecarValue::from(data.docs_total),
        ),
        (
            "docs_clean".to_owned(),
            AttendanceSidecarValue::from(data.docs_clean),
        ),
        (
            "unresolved_country_parts".to_owned(),
            AttendanceSidecarValue::from(data.parts_unresolved_country),
        ),
        (
            "institution_parts_excluded".to_owned(),
            AttendanceSidecarValue::from(data.parts_institution),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "country_contributions",
        STATIC_CHART_KIND,
        settings,
        &["country", "contributions", "share_pct"],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_COUNTRY_CONTRIBUTIONS_FILE);
    finish_chart(image_path, &png, sidecar)
}

/// Animated cumulative country contributions GIF (one frame per meeting).
pub fn country_contributions_gif(
    data: &ContributionData,
    options: impl Borrow<CountryContributionsTimelineOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    if !options.fps.is_finite() || options.fps <= 0.0 {
        return Err(ContributionRenderError::InvalidOption {
            field: "fps",
            reason: "must be a positive finite number".to_owned(),
        });
    }
    let raw_delay = 1000.0 / options.fps;
    if !raw_delay.is_finite() || raw_delay <= 0.0 {
        return Err(ContributionRenderError::InvalidOption {
            field: "fps",
            reason: "produces an invalid frame delay".to_owned(),
        });
    }
    let duration_ms = (raw_delay as u32).max(100);

    let labels: Vec<String> = data
        .meetings
        .iter()
        .map(|meta| meta.label.clone())
        .collect();
    if labels.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let mut by_meeting: BTreeMap<String, Vec<(String, f64)>> = BTreeMap::new();
    for part in &data.parts {
        if part.clean {
            if let Some(country) = part.country.as_deref().filter(|value| !value.is_empty()) {
                ordered_add_f64(
                    by_meeting.entry(part.meeting.clone()).or_default(),
                    country,
                    part.weight,
                );
            }
        }
    }
    let mut totals_all: Vec<(String, f64)> = Vec::new();
    for label in &labels {
        if let Some(counts) = by_meeting.get(label) {
            for (country, value) in counts {
                ordered_add_f64(&mut totals_all, country, *value);
            }
        }
    }
    let mut ranked_totals = totals_all;
    ranked_totals.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let countries: Vec<String> = ranked_totals
        .into_iter()
        .take(options.top)
        .map(|(country, _)| country)
        .collect();
    if countries.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let colors: Vec<RgbColor> = countries
        .iter()
        .map(|country| configured_color(country).unwrap_or(RgbColor::new(76, 120, 168)))
        .collect();

    let mut cumulative: Vec<(String, f64)> = Vec::new();
    let mut frames_data: Vec<Vec<(String, f64)>> = Vec::new();
    let mut frames: Vec<GifFrame> = Vec::new();
    for label in &labels {
        if let Some(counts) = by_meeting.get(label) {
            for (country, value) in counts {
                ordered_add_f64(&mut cumulative, country, *value);
            }
        }
        frames_data.push(cumulative.clone());
        let values: Vec<f64> = countries
            .iter()
            .map(|country| ordered_lookup_f64(&cumulative, country))
            .collect();
        let max_value = values.iter().copied().fold(0.0_f64, f64::max);
        let chart_opts = chart_options(
            &format!("SA3 contributions by country\nthrough {label}"),
            Some("Cumulative clean contributions (1/n split)"),
            None,
            options.figsize,
            options.dpi,
        );
        let rows: Vec<(String, f64)> = countries.iter().cloned().zip(values).collect();
        let spec = HorizontalBarSpec::new(chart_opts, rows)
            .with_colors(colors.clone())
            .with_value_range((0.0, bar_upper(max_value, 1.2, 1.0)));
        let image: RgbImage = render_horizontal_bar_rgb(&spec)?;
        frames.push(GifFrame::new(image, duration_ms));
    }
    let gif = encode_rgb_gif(&frames, true)?;

    let mut sidecar_rows = Vec::new();
    for (index, (label, counts)) in labels.iter().zip(&frames_data).enumerate() {
        let raw_total = sum_f64(counts.iter().map(|(_, value)| *value));
        let total = if raw_total == 0.0 { 1.0 } else { raw_total };
        for country in &countries {
            let value = ordered_lookup_f64(counts, country);
            sidecar_rows.push(vec![
                (index + 1).to_string(),
                label.clone(),
                country.clone(),
                format_csv_number(round_to(value, 2)),
                format_csv_number(round_to(100.0 * value / total, 2)),
            ]);
        }
        let others = sum_f64(
            counts
                .iter()
                .filter(|(country, _)| !countries.iter().any(|known| known == country))
                .map(|(_, value)| *value),
        );
        sidecar_rows.push(vec![
            (index + 1).to_string(),
            label.clone(),
            "others".to_owned(),
            format_csv_number(round_to(others, 2)),
            format_csv_number(0.0),
        ]);
    }
    let settings = vec![
        ("top".to_owned(), AttendanceSidecarValue::from(options.top)),
        (
            "fps".to_owned(),
            AttendanceSidecarValue::number(options.fps),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
        (
            "meetings".to_owned(),
            AttendanceSidecarValue::list(labels.iter().map(String::as_str)),
        ),
    ];
    let sidecar = build_sidecar(
        "country_contributions_timeline",
        ANIMATION_TIMELINE_KIND,
        settings,
        &["frame", "meeting", "country", "cumulative", "share_pct"],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE);
    finish_chart(image_path, &gif, sidecar)
}

// --- country leverage -------------------------------------------------------

struct LeverageRow {
    country: String,
    contribution_share_pct: f64,
    delegate_share_pct: f64,
    leverage: Option<f64>,
    contributions: f64,
    delegates: i64,
}

fn leverage_rows(
    data: &ContributionData,
    att: &AttendanceTables,
    min_share: f64,
) -> Vec<LeverageRow> {
    let mut people: Vec<(String, i64)> = Vec::new();
    for counts in att.by_meeting_people_country.values() {
        for (country, count) in counts {
            if country != "(unresolved)" {
                ordered_add_i64(&mut people, country, *count);
            }
        }
    }
    let matched_labels: BTreeSet<String> = att.matched.keys().cloned().collect();
    let contrib_rows = totals_with(
        &data.parts,
        Dimension::Country,
        true,
        false,
        Some(&matched_labels),
    );
    let contrib: BTreeMap<String, f64> = contrib_rows
        .into_iter()
        .map(|row| (row.key, row.value))
        .collect();
    let ct_raw = sum_f64(contrib.values().copied());
    let ct = if ct_raw == 0.0 { 1.0 } else { ct_raw };
    let pt_raw: i64 = people.iter().map(|(_, count)| *count).sum();
    let pt = if pt_raw == 0 { 1 } else { pt_raw } as f64;
    let countries: BTreeSet<String> = contrib
        .keys()
        .cloned()
        .chain(people.iter().map(|(country, _)| country.clone()))
        .collect();
    let mut rows = Vec::new();
    for country in countries {
        let contribution = contrib.get(&country).copied().unwrap_or(0.0);
        let delegates = ordered_lookup_i64(&people, &country);
        let cs = 100.0 * contribution / ct;
        let ps = 100.0 * delegates as f64 / pt;
        if cs.max(ps) < min_share {
            continue;
        }
        rows.push(LeverageRow {
            contribution_share_pct: round_to(cs, 2),
            delegate_share_pct: round_to(ps, 2),
            leverage: if ps != 0.0 {
                Some(round_to(cs / ps, 2))
            } else {
                None
            },
            contributions: round_to(contribution, 1),
            delegates,
            country,
        });
    }
    rows.sort_by(|left, right| {
        right
            .contribution_share_pct
            .partial_cmp(&left.contribution_share_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

fn leverage_scatter_png(
    rows: &[LeverageRow],
    limit: f64,
    title: &str,
    figsize: (f64, f64),
    dpi: u32,
) -> Result<Vec<u8>, ContributionRenderError> {
    let points: Vec<ScatterPoint> = rows
        .iter()
        .map(|row| {
            ScatterPoint::new(
                row.country.clone(),
                row.delegate_share_pct,
                row.contribution_share_pct,
            )
        })
        .collect();
    let reference =
        ScatterReferenceLine::new(0.0, 0.0, limit, limit, RgbColor::new(128, 128, 128), true)
            .with_label("proportional (leverage 1)");
    let options = chart_options(
        title,
        Some("Share of confirmed F2F delegates in matched SA3 meetings (%)"),
        Some("Share of clean contributions in matched SA3 meetings (%)"),
        figsize,
        dpi,
    );
    let spec = ScatterSpec::new(options, points)
        .with_x_range((0.0, limit))
        .with_y_range((0.0, limit))
        .with_reference(reference);
    Ok(render_scatter_png(&spec)?)
}

/// Scatter of contribution share vs confirmed face-to-face delegate share by
/// country, plus the near-origin `country_leverage_zoom` variant.
pub fn country_leverage(
    data: &ContributionData,
    att: &AttendanceTables,
    options: impl Borrow<CountryLeverageOptions>,
    out_path: impl AsRef<Path>,
) -> Result<CountryLeverageOutput, ContributionRenderError> {
    let options = options.borrow();
    let rows = leverage_rows(data, att, options.min_share);
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let mut max_share = 1.0_f64;
    for row in &rows {
        max_share = max_share.max(row.contribution_share_pct);
        max_share = max_share.max(row.delegate_share_pct);
    }
    let limit = max_share * 1.1;
    let matched: Vec<String> = att.matched.keys().cloned().collect();
    let main_title = format!(
        "Voice vs presence by country (matched SA3 meetings)\n{} meetings matched; above diagonal = punches above weight",
        att.matched.len()
    );
    let main_png = leverage_scatter_png(&rows, limit, &main_title, options.figsize, options.dpi)?;

    let mut zoom_lim = options.zoom_max_share.min(limit);
    let mut zoom_rows: Vec<&LeverageRow> = rows
        .iter()
        .filter(|row| row.contribution_share_pct.max(row.delegate_share_pct) <= zoom_lim)
        .collect();
    if zoom_rows.is_empty() && !rows.is_empty() {
        let closest = rows
            .iter()
            .map(|row| row.contribution_share_pct.max(row.delegate_share_pct))
            .fold(f64::INFINITY, f64::min);
        zoom_lim = closest * 1.1;
        zoom_rows = rows
            .iter()
            .filter(|row| row.contribution_share_pct.max(row.delegate_share_pct) <= zoom_lim)
            .collect();
    }
    let zoom_owned: Vec<LeverageRow> = zoom_rows
        .into_iter()
        .map(|row| LeverageRow {
            country: row.country.clone(),
            contribution_share_pct: row.contribution_share_pct,
            delegate_share_pct: row.delegate_share_pct,
            leverage: row.leverage,
            contributions: row.contributions,
            delegates: row.delegates,
        })
        .collect();
    let zoom_title = format!(
        "Voice vs presence by country — zoom near origin (matched SA3 meetings)\nboth shares <= {}%; {} of {} countries; above diagonal = punches above weight",
        format_compact_number(zoom_lim),
        zoom_owned.len(),
        rows.len()
    );
    let zoom_png = leverage_scatter_png(
        &zoom_owned,
        zoom_lim,
        &zoom_title,
        options.figsize,
        options.dpi,
    )?;

    let columns = [
        "country",
        "contribution_share_pct",
        "delegate_share_pct",
        "leverage",
        "contributions",
        "delegates",
    ];
    let sidecar_rows = |source: &[LeverageRow]| -> Vec<Vec<String>> {
        source
            .iter()
            .map(|row| {
                vec![
                    row.country.clone(),
                    format_csv_number(row.contribution_share_pct),
                    format_csv_number(row.delegate_share_pct),
                    fmt_opt_f64(row.leverage),
                    format_csv_number(row.contributions),
                    row.delegates.to_string(),
                ]
            })
            .collect()
    };
    let mut settings = vec![
        (
            "meetings_matched".to_owned(),
            AttendanceSidecarValue::list(matched.iter().map(String::as_str)),
        ),
        (
            "min_share_pct".to_owned(),
            AttendanceSidecarValue::number(options.min_share),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let main_sidecar = build_sidecar(
        "country_leverage",
        STATIC_CHART_KIND,
        settings.clone(),
        &columns,
        sidecar_rows(&rows),
    )?;
    settings.push((
        "zoom_max_share_pct".to_owned(),
        AttendanceSidecarValue::number(round_to(zoom_lim, 2)),
    ));
    settings.push((
        "countries_shown".to_owned(),
        AttendanceSidecarValue::from(zoom_owned.len()),
    ));
    settings.push((
        "countries_total".to_owned(),
        AttendanceSidecarValue::from(rows.len()),
    ));
    let zoom_sidecar = build_sidecar(
        "country_leverage_zoom",
        STATIC_CHART_KIND,
        settings,
        &columns,
        sidecar_rows(&zoom_owned),
    )?;

    let image_path = resolve_image_path(out_path, DEFAULT_COUNTRY_LEVERAGE_FILE);
    let zoom_image_path = image_path
        .parent()
        .map(|parent| parent.join(DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE));
    let main = finish_chart(image_path, &main_png, main_sidecar)?;
    let zoom = finish_chart(zoom_image_path, &zoom_png, zoom_sidecar)?;
    Ok(CountryLeverageOutput {
        image_path: main.image_path,
        sidecar_path: main.sidecar_path,
        zoom_image_path: zoom.image_path,
        zoom_sidecar_path: zoom.sidecar_path,
    })
}

// --- outcome charts ---------------------------------------------------------

fn outcome_chart_for(
    data: &ContributionData,
    by: Dimension,
    options: &OutcomeChartOptions,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let rows = outcome_table_top(&data.parts, by, options.top);
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let kind = by.as_str();
    let chart_class = match by {
        Dimension::Country => "country_outcomes",
        Dimension::Company => "company_outcomes",
    };
    let default_file = match by {
        Dimension::Country => DEFAULT_COUNTRY_OUTCOMES_FILE,
        Dimension::Company => DEFAULT_COMPANY_OUTCOMES_FILE,
    };
    let series = vec![
        StackedBarSeries::new("positive", RgbColor::new(44, 160, 44)),
        StackedBarSeries::new("pending", RgbColor::new(255, 127, 14)),
        StackedBarSeries::new("negative", RgbColor::new(214, 39, 40)),
    ];
    let bar_rows: Vec<StackedBarRow> = rows
        .iter()
        .map(|row| {
            StackedBarRow::new(
                row.name.clone(),
                vec![row.positive, row.pending, row.negative],
            )
        })
        .collect();
    let chart_opts = chart_options(
        &format!("Outcome mix of clean technical contributions by {kind}\n(positive = approved/agreed/merged/endorsed)"),
        Some("Share of clean technical contributions (%)"),
        None,
        options.figsize,
        options.dpi,
    );
    let spec = StackedBarSpec::new(chart_opts, bar_rows, series).with_segment_labels(true);
    let png = render_stacked_bar_png(&spec)?;

    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.key.clone(),
                row.name.clone(),
                format_csv_number(row.total),
                format_csv_number(row.positive),
                format_csv_number(row.pending),
                format_csv_number(row.negative),
            ]
        })
        .collect();
    let settings = vec![
        ("top".to_owned(), AttendanceSidecarValue::from(options.top)),
        (
            "types".to_owned(),
            AttendanceSidecarValue::text("pcr/cr/draftCR/draft TR/draft TS/TS or TR cover"),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        chart_class,
        STATIC_CHART_KIND,
        settings,
        &["key", "name", "total", "positive", "pending", "negative"],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, default_file);
    finish_chart(image_path, &png, sidecar)
}

/// Renders the country or company outcome-mix 100% stacked bars.
pub fn outcome_chart(
    data: &ContributionData,
    by: Dimension,
    options: impl Borrow<OutcomeChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    outcome_chart_for(data, by, options.borrow(), out_path)
}

/// Outcome mix of clean technical contributions by country.
pub fn country_outcomes(
    data: &ContributionData,
    options: impl Borrow<OutcomeChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    outcome_chart_for(data, Dimension::Country, options.borrow(), out_path)
}

/// Outcome mix of clean technical contributions by company.
pub fn company_outcomes(
    data: &ContributionData,
    options: impl Borrow<OutcomeChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    outcome_chart_for(data, Dimension::Company, options.borrow(), out_path)
}

// --- concentration ----------------------------------------------------------

/// Per-meeting HHI and top-5 concentration lines for contributions and
/// attendance.
pub fn concentration_chart(
    data: &ContributionData,
    att: Option<&AttendanceTables>,
    options: impl Borrow<ConcentrationChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let rows = concentration_series_with(
        &data.parts,
        &data.meetings,
        att.map(|tables| &tables.by_meeting_country),
    );
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let x_labels: Vec<String> = rows.iter().map(|row| row.meeting.clone()).collect();
    let hhi_series = vec![
        LineSeries::new(
            "contributions by country",
            rows.iter().map(|row| row.country_hhi).collect(),
            RgbColor::new(31, 119, 180),
        ),
        LineSeries::new(
            "contributions by company",
            rows.iter().map(|row| row.company_hhi).collect(),
            RgbColor::new(255, 127, 14),
        ),
        LineSeries::new(
            "attendance by country",
            rows.iter().map(|row| row.attendance_country_hhi).collect(),
            RgbColor::new(128, 128, 128),
        ),
    ];
    let top_series = vec![
        LineSeries::new(
            "top-5 countries",
            rows.iter().map(|row| row.country_top5).collect(),
            RgbColor::new(31, 119, 180),
        ),
        LineSeries::new(
            "top-5 companies",
            rows.iter().map(|row| row.company_top5).collect(),
            RgbColor::new(255, 127, 14),
        ),
    ];
    let panel_figsize = (options.figsize.0, options.figsize.1 / 2.0);
    let top_options = chart_options(
        "Concentration of SA3 contributions per meeting",
        None,
        Some("HHI (0..1)"),
        panel_figsize,
        options.dpi,
    );
    let bottom_options = chart_options(
        "",
        Some("Meeting"),
        Some("Top-5 share"),
        panel_figsize,
        options.dpi,
    );
    let top_spec = LineChartSpec::new(top_options, x_labels.clone(), hhi_series);
    let bottom_spec = LineChartSpec::new(bottom_options, x_labels, top_series);
    let top_image = render_line_chart_rgb(&top_spec)?;
    let bottom_image = render_line_chart_rgb(&bottom_spec)?;
    let png = compose_vertical(&[top_image, bottom_image], RgbColor::new(255, 255, 255), 0)?
        .encode_png()?;

    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.meeting.clone(),
                fmt_opt_str(row.date.as_deref()),
                fmt_opt_f64(row.country_hhi),
                fmt_opt_f64(row.country_top1),
                fmt_opt_f64(row.country_top5),
                fmt_opt_f64(row.company_hhi),
                fmt_opt_f64(row.company_top1),
                fmt_opt_f64(row.company_top5),
                fmt_opt_f64(row.attendance_country_hhi),
                format_csv_number(row.docs),
            ]
        })
        .collect();
    let settings = vec![
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "contribution_concentration",
        STATIC_CHART_KIND,
        settings,
        &[
            "meeting",
            "date",
            "country_hhi",
            "country_top1",
            "country_top5",
            "company_hhi",
            "company_top1",
            "company_top5",
            "attendance_country_hhi",
            "docs",
        ],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_CONTRIBUTION_CONCENTRATION_FILE);
    finish_chart(image_path, &png, sidecar)
}

// --- host effect ------------------------------------------------------------

/// Host-country share of clean contributions vs its own non-host baseline.
pub fn host_effect_chart(
    data: &ContributionData,
    att: &AttendanceTables,
    options: impl Borrow<HostEffectChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let rows: Vec<HostEffectRow> = host_effect(data, &att.matched)
        .into_iter()
        .filter(|row| !row.host_country.is_empty())
        .collect();
    let known: Vec<&HostEffectRow> = rows
        .iter()
        .filter(|row| row.local_doc_share_pct.is_some())
        .collect();
    if known.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let local_mean = sum_f64(
        known
            .iter()
            .map(|row| row.local_doc_share_pct.unwrap_or(0.0)),
    ) / known.len() as f64;

    let panel_figsize = (options.figsize.0, options.figsize.1 / 2.0);
    let panel_dimensions = Dimensions::from_figsize(panel_figsize, options.dpi)?;
    let top_spec = ChartSpec::new(
        "Host-country effect: local share of contributions per SA3 meeting",
        known
            .iter()
            .map(|row| (row.meeting.clone(), row.local_doc_share_pct.unwrap_or(0.0)))
            .collect(),
    )
    .with_y_label("Host-country share of clean contributions (%)");
    let top_png = render_static_bar_png_sized(&top_spec, panel_dimensions)?;
    let bottom_colors: Vec<RgbColor> = known
        .iter()
        .map(|row| {
            if row.excess_pp.unwrap_or(0.0) >= 0.0 {
                RgbColor::new(76, 120, 168)
            } else {
                RgbColor::new(196, 78, 82)
            }
        })
        .collect();
    let bottom_spec = ChartSpec::new(
        "Excess over non-host baseline",
        known
            .iter()
            .map(|row| (row.meeting.clone(), row.excess_pp.unwrap_or(0.0)))
            .collect(),
    )
    .with_y_label("Excess over non-host baseline (pp)")
    .with_colors(bottom_colors);
    let bottom_png = render_static_bar_png_sized(&bottom_spec, panel_dimensions)?;
    let top_rgb = decode_png_to_rgb(&top_png)?;
    let bottom_rgb = decode_png_to_rgb(&bottom_png)?;
    let png =
        compose_vertical(&[top_rgb, bottom_rgb], RgbColor::new(255, 255, 255), 0)?.encode_png()?;

    let mut sidecar_rows: Vec<Vec<String>> = Vec::new();
    for row in &rows {
        sidecar_rows.push(vec![
            row.meeting.clone(),
            fmt_opt_str(row.date.as_deref()),
            fmt_opt_str(row.location.as_deref()),
            row.host_country.clone(),
            fmt_opt_i64(row.online),
            format_csv_number(row.docs),
            format_csv_number(row.local_docs),
            fmt_opt_f64(row.local_doc_share_pct),
            fmt_opt_f64(row.baseline_nonhost_share_pct),
            fmt_opt_f64(row.excess_pp),
            fmt_opt_f64(row.lift_ratio),
            row.n_baseline_meetings.to_string(),
        ]);
    }
    let global_rows = totals(&data.parts, Dimension::Country);
    let global_total_raw = sum_f64(global_rows.iter().map(|row| row.value));
    let global_total = if global_total_raw == 0.0 {
        1.0
    } else {
        global_total_raw
    };
    for global in &global_rows {
        sidecar_rows.push(vec![
            "(global baseline)".to_owned(),
            String::new(),
            String::new(),
            global.name.clone(),
            String::new(),
            String::new(),
            String::new(),
            format_csv_number(round_to(100.0 * global.value / global_total, 2)),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]);
    }
    let settings = vec![
        (
            "mean_local_share_pct".to_owned(),
            AttendanceSidecarValue::number(round_to(local_mean, 2)),
        ),
        (
            "baseline".to_owned(),
            AttendanceSidecarValue::text(
                "nearest up to 8 known-location meetings not hosted in the country (min 3)",
            ),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "host_effect",
        STATIC_CHART_KIND,
        settings,
        &[
            "meeting",
            "date",
            "location",
            "host_country",
            "online",
            "docs",
            "local_docs",
            "local_doc_share_pct",
            "baseline_nonhost_share_pct",
            "excess_pp",
            "lift_ratio",
            "n_baseline_meetings",
        ],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_HOST_EFFECT_FILE);
    finish_chart(image_path, &png, sidecar)
}

fn decode_png_to_rgb(bytes: &[u8]) -> Result<RgbImage, ContributionRenderError> {
    let decoder = png::Decoder::new(bytes);
    let mut reader = decoder.read_info().map_err(|error| {
        ContributionRenderError::Render(RenderError::Drawing(format!("PNG decode failed: {error}")))
    })?;
    let mut buffer = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).map_err(|error| {
        ContributionRenderError::Render(RenderError::Drawing(format!(
            "PNG frame decode failed: {error}"
        )))
    })?;
    let width = info.width;
    let height = info.height;
    let pixels = buffer[..info.buffer_size()].to_vec();
    Ok(RgbImage::new(width, height, pixels)?)
}

// --- negative host effect ---------------------------------------------------

fn push_negative_host_coverage(
    settings: &mut Vec<(String, AttendanceSidecarValue)>,
    coverage: Option<&NegativeHostCoverage>,
) {
    let Some(coverage) = coverage else {
        return;
    };
    settings.push((
        "meetings_total".to_owned(),
        AttendanceSidecarValue::from(coverage.meetings_total),
    ));
    settings.push((
        "meetings_used".to_owned(),
        AttendanceSidecarValue::from(coverage.meetings_used),
    ));
    settings.push((
        "online".to_owned(),
        AttendanceSidecarValue::from(coverage.online),
    ));
    settings.push((
        "unknown_location".to_owned(),
        AttendanceSidecarValue::from(coverage.unknown_location),
    ));
    if let Some(unmatched) = coverage.unmatched {
        settings.push((
            "unmatched".to_owned(),
            AttendanceSidecarValue::from(unmatched),
        ));
    }
    settings.push((
        "no_f2f".to_owned(),
        AttendanceSidecarValue::from(coverage.no_f2f),
    ));
}

fn negative_host_rows(rows: &[NegativeHostRow]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| {
            vec![
                row.host_country.clone(),
                row.delegate_country.clone(),
                fmt_bool(row.eligible),
                row.mask_reason.clone(),
                row.n_hosted_meetings.to_string(),
                row.hosted_meetings.clone(),
                row.n_baseline_meetings.to_string(),
                row.actual_people.to_string(),
                fmt_opt_f64(row.expected_people),
                row.baseline_people.to_string(),
                fmt_opt_f64(row.actual_share_pct),
                fmt_opt_f64(row.baseline_share_pct),
                fmt_opt_f64(row.presence_ratio),
                fmt_opt_f64(row.deficit_pp),
                row.delegate_kind.clone(),
            ]
        })
        .collect()
}

fn negative_host_meetings_used(payload: &NegativeHostPayload) -> i64 {
    payload
        .coverage
        .as_ref()
        .map(|coverage| coverage.meetings_used)
        .unwrap_or_else(|| i64::try_from(payload.meetings_used).unwrap_or(i64::MAX))
}

fn render_negative_host_heatmap(
    payload: &NegativeHostPayload,
    out_target: impl AsRef<Path>,
    default_file: &str,
    chart_class: &str,
    title: &str,
    caller_settings: Vec<(String, AttendanceSidecarValue)>,
    vmax: Option<f64>,
) -> Result<ChartOutput, ContributionRenderError> {
    let defaults = NegativeHostOptions::default();
    let sidecar_rows = negative_host_rows(&payload.rows);
    let image_path = resolve_image_path(out_target, default_file);
    if payload.hosts.is_empty() || payload.delegate_countries.is_empty() {
        let mut settings = vec![
            (
                "presence".to_owned(),
                AttendanceSidecarValue::text("confirmed_f2f"),
            ),
            ("basis".to_owned(), AttendanceSidecarValue::text("owner")),
            (
                "min_expected_people".to_owned(),
                AttendanceSidecarValue::number(defaults.min_expected),
            ),
            (
                "min_expected_people_gov".to_owned(),
                AttendanceSidecarValue::number(defaults.min_expected_gov),
            ),
            (
                "note".to_owned(),
                AttendanceSidecarValue::text("no eligible host x major-delegate pairs"),
            ),
        ];
        push_negative_host_coverage(&mut settings, payload.coverage.as_ref());
        settings.extend(caller_settings);
        let dimensions = Dimensions::from_figsize((10.0, 4.0), 150)?;
        let png = draw_image(dimensions, |surface| {
            let fonts = FontSizes::for_dimensions(dimensions);
            let margin = (f64::from(dimensions.width_px.min(dimensions.height_px)) * 0.03)
                .round()
                .clamp(12.0, 96.0) as u32;
            let max_width = dimensions.width_px.saturating_sub(margin * 2).max(1);
            let (title_line, title_sub) = split_title(title);
            let title_text = match title_sub {
                Some(subtitle) => format!("{title_line} {subtitle}"),
                None => title_line,
            };
            let fitted_title = surface.fit_text(&title_text, max_width, fonts.title, true)?;
            if !fitted_title.is_empty() {
                surface.draw_text(
                    &fitted_title,
                    (dimensions.width_px / 2) as i32,
                    margin as i32,
                    fonts.title,
                    true,
                    RgbColor::new(0, 0, 0),
                    HPos::Center,
                    VPos::Top,
                )?;
            }
            let line_gap = (fonts.subtitle * 1.4).round().max(2.0) as i32;
            let start_y = (dimensions.height_px / 2) as i32 - line_gap;
            for (index, line) in [
                "insufficient data: no host x major-delegate pair",
                "meets the minimum-meeting / expected-people thresholds",
            ]
            .iter()
            .enumerate()
            {
                let fitted = surface.fit_text(line, max_width, fonts.subtitle, false)?;
                if !fitted.is_empty() {
                    surface.draw_text(
                        &fitted,
                        (dimensions.width_px / 2) as i32,
                        start_y + index as i32 * line_gap,
                        fonts.subtitle,
                        false,
                        RgbColor::new(0, 0, 0),
                        HPos::Center,
                        VPos::Top,
                    )?;
                }
            }
            Ok(())
        })?
        .encode_png()?;
        let sidecar = build_sidecar(
            chart_class,
            STATIC_CHART_KIND,
            settings,
            NEGATIVE_HOST_FIELDS,
            sidecar_rows,
        )?;
        return finish_chart(image_path, &png, sidecar);
    }

    let mut by_pair: BTreeMap<(String, String), &NegativeHostRow> = BTreeMap::new();
    for row in &payload.rows {
        by_pair.insert(
            (row.host_country.clone(), row.delegate_country.clone()),
            row,
        );
    }
    let mut matrix: Vec<Vec<Option<f64>>> = Vec::with_capacity(payload.hosts.len());
    for host in &payload.hosts {
        let mut matrix_row = Vec::with_capacity(payload.delegate_countries.len());
        for delegate in &payload.delegate_countries {
            let row = by_pair.get(&(host.clone(), delegate.clone()));
            let value = row.and_then(|row| {
                if row.eligible {
                    row.presence_ratio
                } else {
                    None
                }
            });
            matrix_row.push(value);
        }
        matrix.push(matrix_row);
    }
    let finite_max = matrix
        .iter()
        .flat_map(|row| row.iter().flatten())
        .copied()
        .fold(None::<f64>, |current, value| {
            Some(match current {
                Some(existing) => existing.max(value),
                None => value,
            })
        });
    let vmax = match vmax {
        Some(value) => value,
        None => {
            let maximum = finite_max.unwrap_or(1.0).max(1.25);
            maximum.min(2.0)
        }
    };
    let gov_delegates: BTreeSet<&str> = payload.gov_delegates.iter().map(String::as_str).collect();
    let x_labels: Vec<String> = payload
        .delegate_countries
        .iter()
        .map(|country| {
            if gov_delegates.contains(country.as_str()) {
                format!("{country} *")
            } else {
                country.clone()
            }
        })
        .collect();
    let first_gov = payload
        .delegate_countries
        .iter()
        .position(|country| gov_delegates.contains(country.as_str()));
    let width_in = (payload.delegate_countries.len() as f64 * 0.95 + 2.0).max(10.0);
    let height_in = (payload.hosts.len() as f64 * 0.6 + 1.5).max(5.5);
    let chart_opts = chart_options(
        title,
        Some("Delegate country (confirmed F2F, owner basis) Grey = insufficient data (cutoff: >=2 hosted, >=3 baseline meetings, >=30 expected people; at least the 10 largest delegate countries always shown, others below 2% of all delegates excluded) * Gov columns are agency-based subsets of US/UK delegates with a lower expected-people cutoff (>=5 vs >=30); same ratio scale and host exclusion"),
        Some("Host country"),
        (width_in, height_in),
        150,
    );
    let mut spec = HeatmapSpec::new(chart_opts, payload.hosts.clone(), x_labels, matrix)
        .with_color_map(HeatmapColorMap::diverging_palette(
            DivergingPalette::RedYellowGreen,
            1.0,
            0.0,
            vmax,
        ))
        .with_missing_color(HEATMAP_MISSING_COLOR)
        .with_annotations(2, None)
        .with_colorbar(
            true,
            Some("Actual / expected confirmed-F2F presence · 1.0 = baseline (as usual) · red = fewer than usual · green = more than usual".to_owned()),
        );
    if let Some(first) = first_gov {
        if first > 0 {
            spec = spec.with_column_separator_after(first - 1);
        }
    }
    let png = render_heatmap_png(&spec)?;

    let mut settings = vec![
        (
            "presence".to_owned(),
            AttendanceSidecarValue::text("confirmed_f2f"),
        ),
        ("basis".to_owned(), AttendanceSidecarValue::text("owner")),
        (
            "denominator".to_owned(),
            AttendanceSidecarValue::text("non-host-country confirmed-F2F people"),
        ),
        (
            "baseline".to_owned(),
            AttendanceSidecarValue::text(
                "nearest non-host meetings around each hosted meeting (era-matched; see sidecar coverage)",
            ),
        ),
        (
            "min_hosted_meetings".to_owned(),
            AttendanceSidecarValue::from(defaults.min_hosted),
        ),
        (
            "min_baseline_meetings".to_owned(),
            AttendanceSidecarValue::from(defaults.min_baseline),
        ),
        (
            "min_expected_people".to_owned(),
            AttendanceSidecarValue::number(defaults.min_expected),
        ),
        (
            "min_expected_people_gov".to_owned(),
            AttendanceSidecarValue::number(defaults.min_expected_gov),
        ),
        (
            "min_delegate_share_pct".to_owned(),
            AttendanceSidecarValue::number(defaults.min_delegate_share_pct),
        ),
        (
            "min_delegate_countries".to_owned(),
            AttendanceSidecarValue::from(defaults.min_countries),
        ),
        (
            "excluded_hosts".to_owned(),
            AttendanceSidecarValue::list(payload.excluded_hosts.iter().map(String::as_str)),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(150_u32)),
    ];
    push_negative_host_coverage(&mut settings, payload.coverage.as_ref());
    settings.extend(caller_settings);
    let sidecar = build_sidecar(
        chart_class,
        STATIC_CHART_KIND,
        settings,
        NEGATIVE_HOST_FIELDS,
        sidecar_rows,
    )?;
    finish_chart(image_path, &png, sidecar)
}

/// Negative host effect on confirmed F2F attendance (matched SA3 meetings).
pub fn negative_host_effect_chart(
    data: &ContributionData,
    att: &AttendanceTables,
    options: impl Borrow<NegativeHostEffectOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let payload = negative_host_effect(data, att, &att.matched);
    let eligible = payload.rows.iter().filter(|row| row.eligible).count();
    let title = format!(
        "Negative host effect on confirmed F2F attendance (matched SA3 meetings)\ncell = actual / expected presence vs non-host baseline; {} meetings used, {} eligible pairs (grey = insufficient data)",
        negative_host_meetings_used(&payload),
        eligible
    );
    render_negative_host_heatmap(
        &payload,
        out_path,
        DEFAULT_NEGATIVE_HOST_EFFECT_FILE,
        "negative_host_effect",
        &title,
        vec![
            (
                "scope".to_owned(),
                AttendanceSidecarValue::text("SA3 matched meetings"),
            ),
            ("figsize".to_owned(), AttendanceSidecarValue::text("auto")),
        ],
        options.vmax,
    )
}

/// Negative host effect heatmap over all 3GPP groups (precomputed payload).
pub fn negative_host_effect_all_chart(
    payload: &NegativeHostPayload,
    options: impl Borrow<NegativeHostEffectOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let eligible = payload.rows.iter().filter(|row| row.eligible).count();
    let title = format!(
        "Negative host effect on confirmed F2F attendance (all 3GPP groups)\ncell = actual / expected presence vs non-host baseline; {} meetings used, {} eligible pairs (grey = insufficient data)",
        negative_host_meetings_used(payload),
        eligible
    );
    render_negative_host_heatmap(
        payload,
        out_path,
        DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE,
        "negative_host_effect_all",
        &title,
        vec![
            (
                "scope".to_owned(),
                AttendanceSidecarValue::text("all 3GPP groups"),
            ),
            ("figsize".to_owned(), AttendanceSidecarValue::text("auto")),
        ],
        options.vmax,
    )
}

/// One calendar-year all-groups negative host effect heatmap.
///
/// `out_target` may be a directory (uses
/// `negative_host_effect_all_<year>.png`) or an explicit image path.
pub fn negative_host_effect_all_year_chart(
    payload: &NegativeHostPayload,
    year: i32,
    out_target: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let eligible = payload.rows.iter().filter(|row| row.eligible).count();
    let title = format!(
        "Negative host effect on confirmed F2F attendance (all 3GPP groups, {year})\ncell = actual / expected presence vs non-host baseline; {} meetings used in {year}, {} eligible pairs (grey = insufficient data)",
        negative_host_meetings_used(payload),
        eligible
    );
    let default_file = format!("negative_host_effect_all_{year}.png");
    render_negative_host_heatmap(
        payload,
        out_target,
        &default_file,
        "negative_host_effect_all_by_year",
        &title,
        vec![
            (
                "scope".to_owned(),
                AttendanceSidecarValue::text("all 3GPP groups"),
            ),
            (
                "year".to_owned(),
                AttendanceSidecarValue::from(i64::from(year)),
            ),
            (
                "period".to_owned(),
                AttendanceSidecarValue::text(format!(
                    "{year}-01-01..{year}-12-31 (by meeting start date)"
                )),
            ),
            (
                "color_scale_vmax".to_owned(),
                AttendanceSidecarValue::number(NEGATIVE_HOST_BY_YEAR_VMAX),
            ),
            ("figsize".to_owned(), AttendanceSidecarValue::text("auto")),
        ],
        Some(NEGATIVE_HOST_BY_YEAR_VMAX),
    )
}

/// Writes one `negative_host_effect_all_<year>.png` per year, ascending.
pub fn negative_host_effect_all_by_year_charts(
    by_year: &BTreeMap<i32, NegativeHostPayload>,
    out_dir: impl AsRef<Path>,
) -> Result<Vec<PathBuf>, ContributionRenderError> {
    let out_dir = out_dir.as_ref();
    let mut paths = Vec::with_capacity(by_year.len());
    for (year, payload) in by_year {
        let file = format!("negative_host_effect_all_{year}.png");
        let output = negative_host_effect_all_year_chart(payload, *year, out_dir.join(file))?;
        paths.push(output.image_path);
    }
    Ok(paths)
}

/// DB-level wrapper for [`negative_host_effect_all_chart`] using the portal
/// database's all-groups meetings.
pub fn negative_host_effect_all_chart_from_db(
    conn: &Connection,
    year: Option<i32>,
    options: impl Borrow<NegativeHostEffectOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let payload = negative_host_effect_all_groups(conn, year)?;
    negative_host_effect_all_chart(&payload, options, out_path)
}

/// DB-level wrapper for [`negative_host_effect_all_by_year_charts`].
pub fn negative_host_effect_all_by_year_charts_from_db(
    conn: &Connection,
    out_dir: impl AsRef<Path>,
) -> Result<Vec<PathBuf>, ContributionRenderError> {
    let by_year = negative_host_effect_all_groups_by_year(conn)?;
    negative_host_effect_all_by_year_charts(&by_year, out_dir)
}

// --- company efficiency -----------------------------------------------------

struct EfficiencyRow {
    company_key: String,
    company: String,
    country: String,
    contributions: f64,
    delegates: i64,
    meetings: usize,
}

/// Scatter of clean contributions vs distinct confirmed F2F delegates per
/// company (bubble size = meetings attended).
pub fn company_efficiency_chart(
    data: &ContributionData,
    att: &AttendanceTables,
    options: impl Borrow<CompanyEfficiencyOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let matched: BTreeSet<String> = att.matched.keys().cloned().collect();
    let contrib_rows = totals_with(&data.parts, Dimension::Company, true, false, Some(&matched));
    let contrib: BTreeMap<String, f64> = contrib_rows
        .into_iter()
        .map(|row| (row.key, row.value))
        .collect();
    let mut people: Vec<(String, i64)> = Vec::new();
    let mut meetings_seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (label, counts) in &att.by_meeting_company_people {
        for (key, count) in counts {
            ordered_add_i64(&mut people, key, *count);
            meetings_seen
                .entry(key.clone())
                .or_default()
                .insert(label.clone());
        }
    }
    let mut names = company_display_names(&data.parts);
    for key in att.company_country.keys() {
        names.entry(key.clone()).or_insert_with(|| key.clone());
    }
    let union: BTreeSet<String> = contrib
        .keys()
        .cloned()
        .chain(people.iter().map(|(key, _)| key.clone()))
        .collect();
    let mut keys: Vec<String> = union.into_iter().collect();
    keys.sort_by(|left, right| {
        let left_score =
            contrib.get(left).copied().unwrap_or(0.0) + ordered_lookup_i64(&people, left) as f64;
        let right_score =
            contrib.get(right).copied().unwrap_or(0.0) + ordered_lookup_i64(&people, right) as f64;
        right_score
            .partial_cmp(&left_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    keys.truncate(options.top);
    if keys.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let rows: Vec<EfficiencyRow> = keys
        .into_iter()
        .map(|key| EfficiencyRow {
            company: names.get(&key).cloned().unwrap_or_else(|| key.clone()),
            country: att.company_country.get(&key).cloned().unwrap_or_default(),
            contributions: round_to(contrib.get(&key).copied().unwrap_or(0.0), 1),
            delegates: ordered_lookup_i64(&people, &key),
            meetings: meetings_seen.get(&key).map(BTreeSet::len).unwrap_or(0),
            company_key: key,
        })
        .collect();

    let points: Vec<ScatterPoint> = rows
        .iter()
        .map(|row| {
            let x = if row.delegates == 0 {
                0.05
            } else {
                row.delegates as f64
            };
            ScatterPoint::new(row.company.clone(), x, row.contributions)
                .with_size(40.0 + 30.0 * row.meetings as f64)
        })
        .collect();
    let chart_opts = chart_options(
        "Company efficiency: contributions vs physical presence\n(bubble size = meetings attended)",
        Some("Distinct confirmed F2F delegates (matched SA3 meetings, summed per meeting)"),
        Some("Clean contributions (matched SA3 meetings)"),
        options.figsize,
        options.dpi,
    );
    let spec = ScatterSpec::new(chart_opts, points);
    let png = render_scatter_png(&spec)?;

    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.company_key.clone(),
                row.company.clone(),
                row.country.clone(),
                format_csv_number(row.contributions),
                row.delegates.to_string(),
                row.meetings.to_string(),
            ]
        })
        .collect();
    let settings = vec![
        ("top".to_owned(), AttendanceSidecarValue::from(options.top)),
        (
            "meetings_matched".to_owned(),
            AttendanceSidecarValue::list(matched.iter().map(String::as_str)),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "company_efficiency",
        STATIC_CHART_KIND,
        settings,
        &[
            "company_key",
            "company",
            "country",
            "contributions",
            "delegates",
            "meetings",
        ],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_COMPANY_EFFICIENCY_FILE);
    finish_chart(image_path, &png, sidecar)
}

// --- portfolio heatmaps -----------------------------------------------------

fn portfolio_heatmap_for(
    data: &ContributionData,
    row_by: Dimension,
    col: PortfolioColumn,
    options: &PortfolioHeatmapOptions,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let (rows, columns, _) =
        portfolio_table_top(&data.parts, row_by, col, options.top_rows, options.top_cols);
    if rows.is_empty() || columns.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let (chart_class, default_file) = match (row_by, col) {
        (Dimension::Country, PortfolioColumn::Spec) => {
            ("country_spec_heatmap", DEFAULT_COUNTRY_SPEC_HEATMAP_FILE)
        }
        (Dimension::Company, PortfolioColumn::Spec) => {
            ("company_spec_heatmap", DEFAULT_COMPANY_SPEC_HEATMAP_FILE)
        }
        (Dimension::Country, PortfolioColumn::Wi) => {
            ("country_wi_heatmap", DEFAULT_COUNTRY_WI_HEATMAP_FILE)
        }
        (Dimension::Company, PortfolioColumn::Wi) => {
            ("company_wi_heatmap", DEFAULT_COMPANY_WI_HEATMAP_FILE)
        }
    };
    let kind = row_by.as_str();
    let col_label = col.as_str().to_uppercase();
    let cells: Vec<Vec<Option<f64>>> = rows
        .iter()
        .map(|row| {
            columns
                .iter()
                .map(|column| Some(row.value(column)))
                .collect()
        })
        .collect();
    let chart_opts = chart_options(
        &format!("Contribution mix by {kind} and {col_label} (row-normalised %)"),
        None,
        None,
        options.figsize,
        options.dpi,
    );
    let spec = HeatmapSpec::new(
        chart_opts,
        rows.iter().map(|row| row.name.clone()).collect(),
        columns.clone(),
        cells,
    )
    .with_color_map(HeatmapColorMap::viridis())
    .with_colorbar(true, Some("% of row".to_owned()))
    .with_annotations(0, Some(5.0));
    let png = render_heatmap_png(&spec)?;

    let mut sidecar_columns: Vec<String> =
        vec!["key".to_owned(), "name".to_owned(), "total".to_owned()];
    sidecar_columns.extend(columns.iter().cloned());
    let column_refs: Vec<&str> = sidecar_columns.iter().map(String::as_str).collect();
    let mut sidecar_rows = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut csv_row = vec![
            row.key.clone(),
            row.name.clone(),
            format_csv_number(row.total),
        ];
        for column in &columns {
            csv_row.push(format_csv_number(row.value(column)));
        }
        sidecar_rows.push(csv_row);
    }
    let settings = vec![
        (
            "top_rows".to_owned(),
            AttendanceSidecarValue::from(options.top_rows),
        ),
        (
            "top_cols".to_owned(),
            AttendanceSidecarValue::from(options.top_cols),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        chart_class,
        STATIC_CHART_KIND,
        settings,
        &column_refs,
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, default_file);
    finish_chart(image_path, &png, sidecar)
}

/// Renders a country/company x spec/work-item portfolio heatmap.
pub fn portfolio_heatmap(
    data: &ContributionData,
    row_by: Dimension,
    col: PortfolioColumn,
    options: impl Borrow<PortfolioHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    portfolio_heatmap_for(data, row_by, col, options.borrow(), out_path)
}

/// Clean contributions by country and specification heatmap.
pub fn country_spec_heatmap(
    data: &ContributionData,
    options: impl Borrow<PortfolioHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    portfolio_heatmap_for(
        data,
        Dimension::Country,
        PortfolioColumn::Spec,
        options.borrow(),
        out_path,
    )
}

/// Clean contributions by company and specification heatmap.
pub fn company_spec_heatmap(
    data: &ContributionData,
    options: impl Borrow<PortfolioHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    portfolio_heatmap_for(
        data,
        Dimension::Company,
        PortfolioColumn::Spec,
        options.borrow(),
        out_path,
    )
}

/// Clean contributions by country and work item heatmap.
pub fn country_wi_heatmap(
    data: &ContributionData,
    options: impl Borrow<PortfolioHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    portfolio_heatmap_for(
        data,
        Dimension::Country,
        PortfolioColumn::Wi,
        options.borrow(),
        out_path,
    )
}

/// Clean contributions by company and work item heatmap.
pub fn company_wi_heatmap(
    data: &ContributionData,
    options: impl Borrow<PortfolioHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    portfolio_heatmap_for(
        data,
        Dimension::Company,
        PortfolioColumn::Wi,
        options.borrow(),
        out_path,
    )
}

// --- cooperation lift heatmaps ---------------------------------------------

/// Top `top` nodes by co-authored documents, plus any forced nodes present.
///
/// `node_docs` is an insertion-ordered list of `(key, doc_count)` pairs
/// matching legacy Python `Counter.most_common` tie ordering.
pub fn lift_nodes(node_docs: &[(String, i64)], top: usize, forced: &[&str]) -> Vec<String> {
    let mut ranked: Vec<&(String, i64)> = node_docs.iter().collect();
    ranked.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let mut nodes: Vec<String> = ranked
        .into_iter()
        .take(top)
        .map(|(key, _)| key.clone())
        .collect();
    for key in forced {
        let present = node_docs.iter().any(|(existing, _)| existing == key);
        if present && !nodes.iter().any(|existing| existing == key) {
            nodes.push((*key).to_owned());
        }
    }
    nodes
}

fn cooperation_heatmap_for(
    data: &ContributionData,
    by: Dimension,
    options: &LiftHeatmapOptions,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let pairs: Vec<CooperationRow> = cooperation_pairs_with(data, by, by == Dimension::Company);
    if pairs.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let mut node_docs: Vec<(String, i64)> = Vec::new();
    for row in &pairs {
        ordered_add_i64(&mut node_docs, &row.a, row.docs);
        ordered_add_i64(&mut node_docs, &row.b, row.docs);
    }
    let forced: &[&str] = if by == Dimension::Company {
        &["bsi", "uk gov", "us gov"]
    } else {
        &[]
    };
    let nodes = lift_nodes(&node_docs, options.top, forced);
    if nodes.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let names: Vec<String> = if by == Dimension::Company {
        let display = company_display_names(&data.parts);
        nodes
            .iter()
            .map(|key| match key.as_str() {
                "uk gov" => "UK Gov".to_owned(),
                "us gov" => "US Gov".to_owned(),
                other => display
                    .get(other)
                    .cloned()
                    .unwrap_or_else(|| other.to_owned()),
            })
            .collect()
    } else {
        nodes.clone()
    };
    let index: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(position, key)| (key.as_str(), position))
        .collect();
    let size = nodes.len();
    let mut matrix = vec![vec![0.0_f64; size]; size];
    for row in &pairs {
        if let (Some(&left), Some(&right)) = (index.get(row.a.as_str()), index.get(row.b.as_str()))
        {
            matrix[left][right] = row.lift;
            matrix[right][left] = row.lift;
        }
    }
    let mut vmax = 1.0_f64;
    let mut saw_value = false;
    for row in &matrix {
        for value in row {
            if !saw_value || *value > vmax {
                vmax = *value;
                saw_value = true;
            }
        }
    }
    let vmax = if vmax > 0.0 { vmax } else { 1.0 };
    let cells: Vec<Vec<Option<f64>>> = matrix
        .iter()
        .map(|row| row.iter().map(|value| Some(*value)).collect())
        .collect();
    let kind = by.as_str();
    let chart_opts = chart_options(
        &format!("Co-authorship lift between {kind}s (clean documents)\n>1 = co-author more often than expected by chance"),
        None,
        None,
        options.figsize,
        options.dpi,
    );
    let spec = HeatmapSpec::new(chart_opts, names.clone(), names, cells)
        .with_color_map(HeatmapColorMap::yl_or_rd_range(0.0, vmax))
        .with_colorbar(true, Some("lift".to_owned()))
        .with_annotations(1, Some(f64::MIN_POSITIVE))
        .with_diagonal_annotation(false);
    let png = render_heatmap_png(&spec)?;

    let sidecar_rows: Vec<Vec<String>> = pairs
        .iter()
        .map(|row| {
            vec![
                row.a.clone(),
                row.b.clone(),
                row.docs.to_string(),
                format_csv_number(row.lift),
                row.meetings_a.to_string(),
                row.meetings_b.to_string(),
            ]
        })
        .collect();
    let (chart_class, default_file) = match by {
        Dimension::Country => ("country_cooperation", DEFAULT_COUNTRY_COOPERATION_FILE),
        Dimension::Company => ("company_cooperation", DEFAULT_COMPANY_COOPERATION_FILE),
    };
    let settings = vec![
        ("top".to_owned(), AttendanceSidecarValue::from(options.top)),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        chart_class,
        STATIC_CHART_KIND,
        settings,
        &["a", "b", "docs", "lift", "meetings_a", "meetings_b"],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, default_file);
    finish_chart(image_path, &png, sidecar)
}

/// Co-authorship lift heatmap between countries or companies.
pub fn cooperation_heatmap(
    data: &ContributionData,
    by: Dimension,
    options: impl Borrow<LiftHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    cooperation_heatmap_for(data, by, options.borrow(), out_path)
}

/// Co-authorship lift heatmap between countries (clean docs).
pub fn country_cooperation(
    data: &ContributionData,
    options: impl Borrow<LiftHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    cooperation_heatmap_for(data, Dimension::Country, options.borrow(), out_path)
}

/// Co-authorship lift heatmap between companies (clean docs, government
/// agencies folded into UK Gov / US Gov).
pub fn company_cooperation(
    data: &ContributionData,
    options: impl Borrow<LiftHeatmapOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    cooperation_heatmap_for(data, Dimension::Company, options.borrow(), out_path)
}

// --- presence effect --------------------------------------------------------

struct PresenceEffectRow {
    meeting: String,
    date: Option<String>,
    online_meeting: Option<i64>,
    meeting_type: Option<String>,
    docs: f64,
    attendees: i64,
    country_hhi: Option<f64>,
}

/// Per matched meeting: clean contribution volume bars (red when online) and
/// contribution country-HHI line.
pub fn presence_effect_chart(
    data: &ContributionData,
    att: &AttendanceTables,
    options: impl Borrow<PresenceEffectOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let mut rows = Vec::new();
    for meta in &data.meetings {
        let Some(attendance) = att.matched.get(&meta.label) else {
            continue;
        };
        let mut labels = BTreeSet::new();
        labels.insert(meta.label.clone());
        let selected = select(&data.parts, true, false, Some(&labels));
        let docs = sum_f64(selected.iter().map(|part| part.weight));
        let attendees: i64 = att
            .by_meeting_country
            .get(&meta.label)
            .map(|counts| counts.values().sum())
            .unwrap_or(0);
        let concentration = concentration_series_with(
            &data.parts,
            std::slice::from_ref(meta),
            Some(&att.by_meeting_country),
        );
        let hhi = concentration.first().and_then(|row| row.country_hhi);
        rows.push(PresenceEffectRow {
            meeting: meta.label.clone(),
            date: meta.date.clone(),
            online_meeting: attendance.online,
            meeting_type: attendance.r#type.clone(),
            docs: round_to(docs, 1),
            attendees,
            country_hhi: hhi,
        });
    }
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let panel_figsize = (options.figsize.0 / 2.0, options.figsize.1);
    let mut meetings_reversed: Vec<&PresenceEffectRow> = rows.iter().collect();
    meetings_reversed.reverse();
    let bar_opts = chart_options(
        "Clean contributions per matched meeting\n(colour = online meetings in red)",
        None,
        None,
        panel_figsize,
        options.dpi,
    );
    let bar_rows: Vec<(String, f64)> = meetings_reversed
        .iter()
        .map(|row| (row.meeting.clone(), row.docs))
        .collect();
    let bar_colors: Vec<RgbColor> = meetings_reversed
        .iter()
        .map(|row| {
            if row.online_meeting.is_some_and(|value| value != 0) {
                RgbColor::new(214, 39, 40)
            } else {
                RgbColor::new(76, 120, 168)
            }
        })
        .collect();
    let left_spec = HorizontalBarSpec::new(bar_opts, bar_rows).with_colors(bar_colors);
    let left_image = render_horizontal_bar_rgb(&left_spec)?;
    let x_labels: Vec<String> = rows.iter().map(|row| row.meeting.clone()).collect();
    let line_series = LineSeries::new(
        "country concentration (HHI)",
        rows.iter().map(|row| row.country_hhi).collect(),
        RgbColor::new(255, 127, 14),
    );
    let line_options = chart_options(
        "Country concentration (HHI) of contributions",
        None,
        Some("HHI"),
        panel_figsize,
        options.dpi,
    );
    let line_spec =
        LineChartSpec::new(line_options, x_labels, vec![line_series]).with_legend(false);
    let right_image = render_line_chart_rgb(&line_spec)?;
    let png = compose_horizontal(&[left_image, right_image], RgbColor::new(255, 255, 255), 0)?
        .encode_png()?;

    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.meeting.clone(),
                fmt_opt_str(row.date.as_deref()),
                fmt_opt_i64(row.online_meeting),
                fmt_opt_str(row.meeting_type.as_deref()),
                format_csv_number(row.docs),
                row.attendees.to_string(),
                fmt_opt_f64(row.country_hhi),
                fmt_opt_f64(row.country_hhi),
            ]
        })
        .collect();
    let settings = vec![
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "presence_effect",
        STATIC_CHART_KIND,
        settings,
        &[
            "meeting",
            "date",
            "online_meeting",
            "type",
            "docs",
            "attendees",
            "country_hhi",
            "contribution_country_hhi",
        ],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_PRESENCE_EFFECT_FILE);
    finish_chart(image_path, &png, sidecar)
}

// --- rework rate ------------------------------------------------------------

/// Horizontal bars of revised (unclean) docs per clean doc by company.
pub fn rework_chart(
    data: &ContributionData,
    options: impl Borrow<ReworkChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let mut rows = rework_table_with(
        &data.parts,
        Dimension::Company,
        options.min_clean,
        options.top,
    );
    rows.reverse();
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let names: Vec<String> = rows.iter().map(|row| row.name.clone()).collect();
    let values: Vec<f64> = rows.iter().map(|row| row.ratio.unwrap_or(0.0)).collect();
    let max_value = values.iter().copied().fold(0.0_f64, f64::max);
    let png = render_horizontal_chart(
        "Rework intensity by company\n(revised docs per clean doc, all sources, 1/n split)",
        "Revised per clean doc",
        "Company",
        names,
        values,
        Vec::new(),
        Vec::new(),
        Some((0.0, bar_upper(max_value, 1.15, 1.0))),
        options.figsize,
        options.dpi,
    )?;
    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.key.clone(),
                row.name.clone(),
                row.country.clone(),
                format_csv_number(row.clean),
                format_csv_number(row.revised),
                format_csv_number(row.total),
                fmt_opt_f64(row.ratio),
            ]
        })
        .collect();
    let settings = vec![
        (
            "min_clean".to_owned(),
            AttendanceSidecarValue::number(options.min_clean),
        ),
        ("top".to_owned(), AttendanceSidecarValue::from(options.top)),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "rework_rate",
        STATIC_CHART_KIND,
        settings,
        &[
            "key", "name", "country", "clean", "revised", "total", "ratio",
        ],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_REWORK_RATE_FILE);
    finish_chart(image_path, &png, sidecar)
}

// --- lifecycle --------------------------------------------------------------

/// Per-meeting company entry/exit/active counts.
pub fn lifecycle_chart(
    data: &ContributionData,
    options: impl Borrow<LifecycleChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    let rows = lifecycle_series_with(&data.parts, &data.meetings, options.min_docs);
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let x_labels: Vec<String> = rows.iter().map(|row| row.meeting.clone()).collect();
    let series = vec![
        LineSeries::from_values(
            "new companies",
            rows.iter().map(|row| row.new_companies as f64).collect(),
            RgbColor::new(44, 160, 44),
        ),
        LineSeries::from_values(
            "departing (last seen)",
            rows.iter()
                .map(|row| row.departing_companies as f64)
                .collect(),
            RgbColor::new(214, 39, 40),
        ),
        LineSeries::from_values(
            "active companies",
            rows.iter().map(|row| row.active_companies as f64).collect(),
            RgbColor::new(76, 120, 168),
        ),
    ];
    let chart_opts = chart_options(
        &format!(
            "SA3 contributor lifecycle\n(companies with >= {} clean weighted docs)",
            format_compact_number(options.min_docs)
        ),
        None,
        Some("Companies"),
        options.figsize,
        options.dpi,
    );
    let spec = LineChartSpec::new(chart_opts, x_labels, series);
    let png = render_line_chart_png(&spec)?;
    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.meeting.clone(),
                row.date.clone(),
                row.active_companies.to_string(),
                row.within_span.to_string(),
                row.new_companies.to_string(),
                row.departing_companies.to_string(),
                row.eligible_companies.to_string(),
            ]
        })
        .collect();
    let settings = vec![
        (
            "min_docs".to_owned(),
            AttendanceSidecarValue::number(options.min_docs),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "company_lifecycle",
        STATIC_CHART_KIND,
        settings,
        &[
            "meeting",
            "date",
            "active_companies",
            "within_span",
            "new_companies",
            "departing_companies",
            "eligible_companies",
        ],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_COMPANY_LIFECYCLE_FILE);
    finish_chart(image_path, &png, sidecar)
}

// --- cross-group footprint --------------------------------------------------

/// Horizontal bars of distinct other 3GPP groups attended by top SA3
/// contributors, annotated with people and SA3 weight.
pub fn cross_group_chart(
    rows: &[CrossGroupRow],
    options: impl Borrow<CrossGroupChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let options = options.borrow();
    if rows.is_empty() {
        return Err(ContributionRenderError::NoData);
    }
    let names: Vec<String> = rows.iter().map(|row| row.name.clone()).collect();
    let values: Vec<f64> = rows.iter().map(|row| row.other_groups as f64).collect();
    let annotations: Vec<Option<String>> = rows
        .iter()
        .map(|row| {
            Some(format!(
                " {} groups, {} people (SA3: {} people, {} docs)",
                row.other_groups,
                row.other_people,
                row.sa3_people,
                format_compact_number(row.sa3_weight)
            ))
        })
        .collect();
    let max_groups = rows
        .iter()
        .map(|row| row.other_groups as f64)
        .fold(0.0_f64, f64::max);
    let max_groups = if max_groups > 0.0 { max_groups } else { 1.0 };
    let png = render_horizontal_chart(
        "Cross-group footprint of top SA3 contributors\nattendance outside SA3, same presence basis as other charts",
        "Distinct other 3GPP groups attended (confirmed F2F)",
        "Company (top SA3 contributors)",
        names,
        values,
        Vec::new(),
        annotations,
        Some((0.0, max_groups * 1.6)),
        options.figsize,
        options.dpi,
    )?;
    let sidecar_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.key.clone(),
                row.name.clone(),
                row.country.clone(),
                format_csv_number(row.sa3_weight),
                row.other_groups.to_string(),
                row.other_people.to_string(),
                row.sa3_people.to_string(),
            ]
        })
        .collect();
    let settings = vec![
        (
            "presence".to_owned(),
            AttendanceSidecarValue::text("confirmed_f2f"),
        ),
        ("dpi".to_owned(), AttendanceSidecarValue::from(options.dpi)),
        (
            "figsize".to_owned(),
            AttendanceSidecarValue::text(format_figsize_pair(options.figsize)),
        ),
    ];
    let sidecar = build_sidecar(
        "company_cross_group",
        STATIC_CHART_KIND,
        settings,
        &[
            "key",
            "name",
            "country",
            "sa3_weight",
            "other_groups",
            "other_people",
            "sa3_people",
        ],
        sidecar_rows,
    )?;
    let image_path = resolve_image_path(out_path, DEFAULT_COMPANY_CROSS_GROUP_FILE);
    finish_chart(image_path, &png, sidecar)
}

/// Queries the portal DB for the cross-group footprint and renders it.
pub fn cross_group_chart_from_db(
    data: &ContributionData,
    conn: &Connection,
    top: usize,
    presence: Presence,
    options: impl Borrow<CrossGroupChartOptions>,
    out_path: impl AsRef<Path>,
) -> Result<ChartOutput, ContributionRenderError> {
    let rows = cross_group_footprint_with(&data.parts, conn, top, presence)?;
    cross_group_chart(&rows, options, out_path)
}

// --- render_all -------------------------------------------------------------

/// Renders every contribution/company/country chart into `out_dir` in the
/// legacy `render_all` order and returns the image paths written.
///
/// Attendance-side charts run only when `inputs.attendance` is present;
/// cross-group rows and all-groups negative-host payloads are emitted when
/// supplied, matching the legacy `att` dictionary conditions.
pub fn render_all(
    data: &ContributionData,
    inputs: &ContributionRenderInputs<'_>,
    out_dir: impl AsRef<Path>,
) -> Result<Vec<PathBuf>, ContributionRenderError> {
    render_all_with_options(data, inputs, RenderAllOptions::default(), out_dir)
}

/// [`render_all`] with explicit per-chart options.
pub fn render_all_with_options(
    data: &ContributionData,
    inputs: &ContributionRenderInputs<'_>,
    options: impl Borrow<RenderAllOptions>,
    out_dir: impl AsRef<Path>,
) -> Result<Vec<PathBuf>, ContributionRenderError> {
    let options = options.borrow();
    let out_dir = out_dir.as_ref();
    let mut paths = vec![
        country_contributions(
            data,
            &options.country_contributions,
            out_dir.join(DEFAULT_COUNTRY_CONTRIBUTIONS_FILE),
        )?
        .image_path,
    ];
    paths.push(
        country_contributions_gif(
            data,
            &options.country_contributions_timeline,
            out_dir.join(DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE),
        )?
        .image_path,
    );
    paths.push(
        outcome_chart(
            data,
            Dimension::Country,
            &options.outcomes,
            out_dir.join(DEFAULT_COUNTRY_OUTCOMES_FILE),
        )?
        .image_path,
    );
    paths.push(
        outcome_chart(
            data,
            Dimension::Company,
            &options.outcomes,
            out_dir.join(DEFAULT_COMPANY_OUTCOMES_FILE),
        )?
        .image_path,
    );
    paths.push(
        concentration_chart(
            data,
            inputs.attendance,
            &options.concentration,
            out_dir.join(DEFAULT_CONTRIBUTION_CONCENTRATION_FILE),
        )?
        .image_path,
    );
    paths.push(
        portfolio_heatmap(
            data,
            Dimension::Country,
            PortfolioColumn::Spec,
            &options.portfolio,
            out_dir.join(DEFAULT_COUNTRY_SPEC_HEATMAP_FILE),
        )?
        .image_path,
    );
    paths.push(
        portfolio_heatmap(
            data,
            Dimension::Company,
            PortfolioColumn::Spec,
            &options.portfolio,
            out_dir.join(DEFAULT_COMPANY_SPEC_HEATMAP_FILE),
        )?
        .image_path,
    );
    paths.push(
        portfolio_heatmap(
            data,
            Dimension::Country,
            PortfolioColumn::Wi,
            &options.portfolio,
            out_dir.join(DEFAULT_COUNTRY_WI_HEATMAP_FILE),
        )?
        .image_path,
    );
    paths.push(
        portfolio_heatmap(
            data,
            Dimension::Company,
            PortfolioColumn::Wi,
            &options.portfolio,
            out_dir.join(DEFAULT_COMPANY_WI_HEATMAP_FILE),
        )?
        .image_path,
    );
    paths.push(
        cooperation_heatmap(
            data,
            Dimension::Country,
            &options.cooperation,
            out_dir.join(DEFAULT_COUNTRY_COOPERATION_FILE),
        )?
        .image_path,
    );
    paths.push(
        cooperation_heatmap(
            data,
            Dimension::Company,
            &options.cooperation,
            out_dir.join(DEFAULT_COMPANY_COOPERATION_FILE),
        )?
        .image_path,
    );
    paths.push(
        rework_chart(
            data,
            &options.rework,
            out_dir.join(DEFAULT_REWORK_RATE_FILE),
        )?
        .image_path,
    );
    paths.push(
        lifecycle_chart(
            data,
            &options.lifecycle,
            out_dir.join(DEFAULT_COMPANY_LIFECYCLE_FILE),
        )?
        .image_path,
    );
    if let Some(cross_group) = inputs.cross_group {
        paths.push(
            cross_group_chart(
                cross_group,
                &options.cross_group,
                out_dir.join(DEFAULT_COMPANY_CROSS_GROUP_FILE),
            )?
            .image_path,
        );
    }
    if let Some(att) = inputs.attendance {
        let leverage = country_leverage(
            data,
            att,
            &options.country_leverage,
            out_dir.join(DEFAULT_COUNTRY_LEVERAGE_FILE),
        )?;
        paths.push(leverage.image_path);
        paths.push(leverage.zoom_image_path);
        paths.push(
            host_effect_chart(
                data,
                att,
                &options.host_effect,
                out_dir.join(DEFAULT_HOST_EFFECT_FILE),
            )?
            .image_path,
        );
        paths.push(
            negative_host_effect_chart(
                data,
                att,
                &options.negative_host_effect,
                out_dir.join(DEFAULT_NEGATIVE_HOST_EFFECT_FILE),
            )?
            .image_path,
        );
        paths.push(
            company_efficiency_chart(
                data,
                att,
                &options.company_efficiency,
                out_dir.join(DEFAULT_COMPANY_EFFICIENCY_FILE),
            )?
            .image_path,
        );
        paths.push(
            presence_effect_chart(
                data,
                att,
                &options.presence_effect,
                out_dir.join(DEFAULT_PRESENCE_EFFECT_FILE),
            )?
            .image_path,
        );
        if let Some(payload) = inputs.negative_host_all {
            if !payload.rows.is_empty() {
                paths.push(
                    negative_host_effect_all_chart(
                        payload,
                        &options.negative_host_effect,
                        out_dir.join(DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE),
                    )?
                    .image_path,
                );
            }
        }
        if let Some(by_year) = inputs.negative_host_all_by_year {
            if !by_year.is_empty() {
                paths.extend(negative_host_effect_all_by_year_charts(by_year, out_dir)?);
            }
        }
    }
    Ok(paths)
}
