//! Stats recipe model and immutable recipe-to-run executor (P4-16b).
//!
//! Recipes are typed, serde-serializable parameter models for every existing
//! Stats renderer family: SA3 static plots, animations, single-meeting charts
//! and the legacy `all` composite; attendance/country/graph reports (and the
//! legacy `run`/`countries` composites); all 22 contribution charts plus
//! `render_all`; and legacy output import. [`Recipe`] serializes to
//! `{"recipe": "...", "params": {...}}`; [`Recipe::to_run_spec`] validates and
//! builds the canonical [`RunSpec`] keyed by recipe + canonical JSON params.
//! Output paths (`output_dir`, `output`, `save_data` paths) are never part of
//! recipe parameters or run identity; rendered artifacts always live inside
//! the immutable run.
//!
//! Execution renders into an isolated [`tempfile::TempDir`] (optionally under
//! a caller-supplied workspace), adds every produced file to the [`RunStore`]
//! in sorted artifact-name order with extension-based kinds and same-stem
//! sidecar associations, and finishes the run. All produced artifacts (images,
//! `.txt` sidecars, CSV/JSON/Markdown) are visible; sidecars are associated
//! with their same-stem PNG/GIF image when present. An existing run with the
//! same recipe + params is reused without rerendering. Any validation/render/
//! IO failure discards the isolated temp directory, aborts the run through
//! [`RunStore::abort_run`] (leaving neither a staging directory nor a
//! published partial run and emitting one `stats.run.failed` event), and
//! returns the typed error wrapped with the run id. Callers supply timestamps
//! through [`RecipeExecutionContext`]; no system clock is read. For the
//! multi-chart composites (`sa3.all`, `attendance.countries`,
//! `contributions.render_all`) artifacts are staged only after every chart
//! succeeds, so one failing chart fails the whole run cleanly.
//!
//! Dry-run animations do not write a GIF; the resolved dry-run summary is
//! stored as a deterministic `<graph>_timeline.dry_run.json` artifact instead.
//! Raw animation frame CSV (`save_data = true`) is stored as
//! `<graph>_frames.csv`. For individual `country_leverage`/
//! `country_leverage_zoom` recipes the renderer writes both variants; only the
//! requested variant is published. `country_leverage`/`zoom` also share the
//! same options schema.
//!
//! Legacy `all` defaults to `skip_countries = false`; when countries are
//! included and any country/contribution chart fails, the whole run fails
//! cleanly (unlike the legacy warning-only behaviour). `attendance.countries`
//! and `attendance.all`-countries render the legacy country suite file names
//! (`country_attendance_timeline_f2f*.png`,
//! `country_shares_timeline_f2f*.gif`) and the full contribution `render_all`
//! set. Individual attendance/contribution recipes use each renderer's
//! default output file name.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tempfile::Builder as TempDirBuilder;
use thiserror::Error;

use crate::analytics::{
    attendance_tables, cross_group_footprint, cross_group_footprint_with,
    load_contributions_from_workbooks, match_attendance_meetings, negative_host_effect_all_groups,
    negative_host_effect_all_groups_by_year, negative_host_effect_all_groups_with_by_year,
    org_lift, AnalyticsError, AttendanceTables, Basis, ContributionData, ContributionsError,
    CountryShares, CrossGroupRow, Grain, GroupBridgeRow, NegativeHostPayload, OrgLift, Presence,
    SeriesRow,
};
use crate::artifacts::{
    classify_artifact_kind, sidecar_image_candidates, ArtifactKind, ArtifactOptions, ArtifactRecord,
};
use crate::render::{
    animated_pie, animated_pie_with_rows, company_cooperation, company_efficiency_chart,
    company_outcomes, company_spec_heatmap, company_wi_heatmap, concentration_chart,
    country_contributions, country_contributions_gif, country_cooperation, country_outcomes,
    country_pie, country_pie_with_shares, country_spec_heatmap, country_timeline,
    country_timeline_with_rows, country_wi_heatmap, cross_group_chart, group_bridges_heatmap,
    group_bridges_heatmap_from_bridges, host_effect_chart, lifecycle_chart,
    negative_host_effect_all_by_year_charts, negative_host_effect_all_chart,
    negative_host_effect_chart, org_lift_heatmap, presence_effect_chart, render_all_with_options,
    rework_chart, roles_pie, roles_pie_with_shares, AnimatedPieOptions, AnimationScale,
    AttendanceRenderError, CompanyEfficiencyOptions, ConcentrationChartOptions,
    ContributionRenderError, ContributionRenderInputs, CountryContributionsOptions,
    CountryContributionsTimelineOptions, CountryLeverageOptions, CountryPieOptions,
    CountryTimelineOptions, CrossGroupChartOptions, HostEffectChartOptions, LifecycleChartOptions,
    LiftHeatmapOptions, NegativeHostEffectOptions, OutcomeChartOptions, PortfolioHeatmapOptions,
    PresenceEffectOptions, RenderAllOptions, ReworkChartOptions, RolesPieOptions,
    DEFAULT_ANIMATED_PIE_FILE, DEFAULT_COMPANY_COOPERATION_FILE, DEFAULT_COMPANY_CROSS_GROUP_FILE,
    DEFAULT_COMPANY_EFFICIENCY_FILE, DEFAULT_COMPANY_LIFECYCLE_FILE, DEFAULT_COMPANY_OUTCOMES_FILE,
    DEFAULT_COMPANY_SPEC_HEATMAP_FILE, DEFAULT_COMPANY_WI_HEATMAP_FILE,
    DEFAULT_CONTRIBUTION_CONCENTRATION_FILE, DEFAULT_COUNTRY_CONTRIBUTIONS_FILE,
    DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE, DEFAULT_COUNTRY_COOPERATION_FILE,
    DEFAULT_COUNTRY_LEVERAGE_FILE, DEFAULT_COUNTRY_OUTCOMES_FILE, DEFAULT_COUNTRY_PIE_FILE,
    DEFAULT_COUNTRY_SPEC_HEATMAP_FILE, DEFAULT_COUNTRY_TIMELINE_FILE,
    DEFAULT_COUNTRY_WI_HEATMAP_FILE, DEFAULT_GROUP_BRIDGES_FILE, DEFAULT_GROUP_BRIDGES_MAX_GROUPS,
    DEFAULT_HOST_EFFECT_FILE, DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE,
    DEFAULT_NEGATIVE_HOST_EFFECT_FILE, DEFAULT_ORG_LIFT_FILE, DEFAULT_PRESENCE_EFFECT_FILE,
    DEFAULT_REWORK_RATE_FILE, DEFAULT_ROLES_PIE_FILE,
};
use crate::runs::{
    LegacyImportReport, RunError, RunManifest, RunRecord, RunSpec, RunStore, SkippedLegacyFile,
    LEGACY_IMPORT_RECIPE,
};
use crate::sa3::{
    parse_figsize, render_all_animations, render_all_static, render_animation,
    render_single_charts, render_static_charts, resolve_source, validate_animation_options,
    AnimateOptions, AnimationError, AnimationMode, AnimationSort, MeetingEntry, PlotOptions,
    Sa3Error, SingleOptions, StaticChartError, StaticVariant, TdocWorkbook, VariantSelection,
    ANIMATION_CHART_KEYS, STATIC_CHART_KEYS,
};

/// Recipe name for the SA3 static plot recipe.
pub const SA3_PLOT_RECIPE: &str = "sa3.plot";
/// Recipe name for the SA3 animation recipe.
pub const SA3_ANIMATE_RECIPE: &str = "sa3.animate";
/// Recipe name for the SA3 single-meeting recipe.
pub const SA3_SINGLE_RECIPE: &str = "sa3.single";
/// Recipe name for the SA3 all-static-and-animations composite.
pub const SA3_ALL_RECIPE: &str = "sa3.all";
/// Recipe name for the attendance country pie report.
pub const ATTENDANCE_COUNTRY_PIE_RECIPE: &str = "attendance.country_pie";
/// Recipe name for the attendance roles pie report.
pub const ATTENDANCE_ROLES_PIE_RECIPE: &str = "attendance.roles_pie";
/// Recipe name for the country attendance timeline report.
pub const ATTENDANCE_COUNTRY_TIMELINE_RECIPE: &str = "attendance.country_timeline";
/// Recipe name for the animated country pie report.
pub const ATTENDANCE_ANIMATED_PIE_RECIPE: &str = "attendance.animated_pie";
/// Recipe name for the group-bridges heatmap report.
pub const ATTENDANCE_GROUP_BRIDGES_RECIPE: &str = "attendance.group_bridges";
/// Recipe name for the organisation-lift heatmap report.
pub const ATTENDANCE_ORG_LIFT_RECIPE: &str = "attendance.org_lift";
/// Recipe name for the render-only part of legacy `gpp_stats run`.
pub const ATTENDANCE_RUN_RECIPE: &str = "attendance.run";
/// Recipe name for the legacy country suite (reports + graph + contributions).
pub const ATTENDANCE_COUNTRIES_RECIPE: &str = "attendance.countries";
/// Recipe name for one individual contribution chart.
pub const CONTRIBUTIONS_CHART_RECIPE: &str = "contributions.chart";
/// Recipe name for all contribution charts.
pub const CONTRIBUTIONS_RENDER_ALL_RECIPE: &str = "contributions.render_all";

/// Canonical recipe names exposed by the executor (individual contribution
/// chart keys are selected by the `chart` parameter of
/// [`CONTRIBUTIONS_CHART_RECIPE`]).
pub const RECIPE_NAMES: &[&str] = &[
    SA3_PLOT_RECIPE,
    SA3_ANIMATE_RECIPE,
    SA3_SINGLE_RECIPE,
    SA3_ALL_RECIPE,
    ATTENDANCE_COUNTRY_PIE_RECIPE,
    ATTENDANCE_ROLES_PIE_RECIPE,
    ATTENDANCE_COUNTRY_TIMELINE_RECIPE,
    ATTENDANCE_ANIMATED_PIE_RECIPE,
    ATTENDANCE_GROUP_BRIDGES_RECIPE,
    ATTENDANCE_ORG_LIFT_RECIPE,
    ATTENDANCE_RUN_RECIPE,
    ATTENDANCE_COUNTRIES_RECIPE,
    CONTRIBUTIONS_CHART_RECIPE,
    CONTRIBUTIONS_RENDER_ALL_RECIPE,
    LEGACY_IMPORT_RECIPE,
];

// --- typed option enums ----------------------------------------------------

/// Serde-friendly country basis option matching [`Basis`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasisOption {
    #[default]
    Owner,
    Registration,
}

impl BasisOption {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Registration => "registration",
        }
    }

    pub const fn to_analytics(self) -> Basis {
        match self {
            Self::Owner => Basis::Owner,
            Self::Registration => Basis::Registration,
        }
    }
}

impl FromStr for BasisOption {
    type Err = RecipeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "owner" => Ok(Self::Owner),
            "registration" => Ok(Self::Registration),
            other => Err(RecipeError::InvalidOption {
                field: "basis".to_owned(),
                reason: format!("unknown basis `{other}` (expected owner or registration)"),
            }),
        }
    }
}

impl std::fmt::Display for BasisOption {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Serde-friendly attendance presence option matching [`Presence`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceOption {
    Registered,
    Online,
    Confirmed,
    #[default]
    ConfirmedF2f,
}

impl PresenceOption {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Online => "online",
            Self::Confirmed => "confirmed",
            Self::ConfirmedF2f => "confirmed_f2f",
        }
    }

    pub const fn to_analytics(self) -> Presence {
        match self {
            Self::Registered => Presence::Registered,
            Self::Online => Presence::Online,
            Self::Confirmed => Presence::Confirmed,
            Self::ConfirmedF2f => Presence::ConfirmedF2f,
        }
    }
}

impl FromStr for PresenceOption {
    type Err = RecipeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "registered" => Ok(Self::Registered),
            "online" => Ok(Self::Online),
            "confirmed" => Ok(Self::Confirmed),
            "confirmed_f2f" => Ok(Self::ConfirmedF2f),
            other => Err(RecipeError::InvalidOption {
                field: "presence".to_owned(),
                reason: format!(
                    "unknown presence `{other}` (expected registered, online, confirmed or confirmed_f2f)"
                ),
            }),
        }
    }
}

impl std::fmt::Display for PresenceOption {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Serde-friendly time-series grain option matching [`Grain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrainOption {
    Month,
    #[default]
    Quarter,
    Year,
}

impl GrainOption {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Month => "month",
            Self::Quarter => "quarter",
            Self::Year => "year",
        }
    }

    pub const fn to_analytics(self) -> Grain {
        match self {
            Self::Month => Grain::Month,
            Self::Quarter => Grain::Quarter,
            Self::Year => Grain::Year,
        }
    }
}

impl FromStr for GrainOption {
    type Err = RecipeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "month" => Ok(Self::Month),
            "quarter" => Ok(Self::Quarter),
            "year" => Ok(Self::Year),
            other => Err(RecipeError::InvalidOption {
                field: "grain".to_owned(),
                reason: format!("unknown grain `{other}` (expected month, quarter or year)"),
            }),
        }
    }
}

impl std::fmt::Display for GrainOption {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Clean/unclean/both variant selection for the SA3 `plot` recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlotVariant {
    Clean,
    Unclean,
    #[default]
    Both,
}

impl PlotVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Unclean => "unclean",
            Self::Both => "both",
        }
    }

    pub const fn to_selection(self) -> VariantSelection {
        match self {
            Self::Clean => VariantSelection::Clean,
            Self::Unclean => VariantSelection::Unclean,
            Self::Both => VariantSelection::Both,
        }
    }
}

/// Clean/unclean variant for the SA3 `animate` recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimationVariant {
    #[default]
    Clean,
    Unclean,
}

impl AnimationVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Unclean => "unclean",
        }
    }

    pub const fn to_static_variant(self) -> StaticVariant {
        match self {
            Self::Clean => StaticVariant::Clean,
            Self::Unclean => StaticVariant::Unclean,
        }
    }
}

/// Y-axis scale option for SA3 animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimationScaleOption {
    #[default]
    Fixed,
    Frame,
}

impl AnimationScaleOption {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Frame => "frame",
        }
    }

    pub const fn to_analytics(self) -> AnimationScale {
        match self {
            Self::Fixed => AnimationScale::Fixed,
            Self::Frame => AnimationScale::Frame,
        }
    }
}

/// Individual contribution chart/class key (all 22 legacy classes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContributionChartKey {
    CountryContributions,
    CountryContributionsTimeline,
    CountryLeverage,
    CountryLeverageZoom,
    CountryOutcomes,
    CompanyOutcomes,
    ContributionConcentration,
    HostEffect,
    NegativeHostEffect,
    NegativeHostEffectAll,
    NegativeHostEffectAllByYear,
    CompanyEfficiency,
    CountrySpecHeatmap,
    CompanySpecHeatmap,
    CountryWiHeatmap,
    CompanyWiHeatmap,
    CountryCooperation,
    CompanyCooperation,
    PresenceEffect,
    ReworkRate,
    CompanyLifecycle,
    CompanyCrossGroup,
}

impl ContributionChartKey {
    /// All 22 contribution chart keys in legacy chart-list order.
    pub const ALL: [Self; 22] = [
        Self::CountryContributions,
        Self::CountryContributionsTimeline,
        Self::CountryLeverage,
        Self::CountryLeverageZoom,
        Self::CountryOutcomes,
        Self::CompanyOutcomes,
        Self::ContributionConcentration,
        Self::HostEffect,
        Self::NegativeHostEffect,
        Self::NegativeHostEffectAll,
        Self::NegativeHostEffectAllByYear,
        Self::CompanyEfficiency,
        Self::CountrySpecHeatmap,
        Self::CompanySpecHeatmap,
        Self::CountryWiHeatmap,
        Self::CompanyWiHeatmap,
        Self::CountryCooperation,
        Self::CompanyCooperation,
        Self::PresenceEffect,
        Self::ReworkRate,
        Self::CompanyLifecycle,
        Self::CompanyCrossGroup,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CountryContributions => "country_contributions",
            Self::CountryContributionsTimeline => "country_contributions_timeline",
            Self::CountryLeverage => "country_leverage",
            Self::CountryLeverageZoom => "country_leverage_zoom",
            Self::CountryOutcomes => "country_outcomes",
            Self::CompanyOutcomes => "company_outcomes",
            Self::ContributionConcentration => "contribution_concentration",
            Self::HostEffect => "host_effect",
            Self::NegativeHostEffect => "negative_host_effect",
            Self::NegativeHostEffectAll => "negative_host_effect_all",
            Self::NegativeHostEffectAllByYear => "negative_host_effect_all_by_year",
            Self::CompanyEfficiency => "company_efficiency",
            Self::CountrySpecHeatmap => "country_spec_heatmap",
            Self::CompanySpecHeatmap => "company_spec_heatmap",
            Self::CountryWiHeatmap => "country_wi_heatmap",
            Self::CompanyWiHeatmap => "company_wi_heatmap",
            Self::CountryCooperation => "country_cooperation",
            Self::CompanyCooperation => "company_cooperation",
            Self::PresenceEffect => "presence_effect",
            Self::ReworkRate => "rework_rate",
            Self::CompanyLifecycle => "company_lifecycle",
            Self::CompanyCrossGroup => "company_cross_group",
        }
    }
}

impl FromStr for ContributionChartKey {
    type Err = RecipeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        for key in Self::ALL {
            if key.as_str() == value {
                return Ok(key);
            }
        }
        Err(RecipeError::UnknownChart(value.to_owned()))
    }
}

impl std::fmt::Display for ContributionChartKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

// --- parameter structs -----------------------------------------------------

/// Parameters for `sa3.plot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sa3PlotParams {
    pub variant: PlotVariant,
    pub only: Option<Vec<String>>,
    pub skip: Option<Vec<String>>,
    pub dpi: u32,
    pub figsize: Option<(f64, f64)>,
    pub source: String,
    pub no_data: bool,
}

impl Default for Sa3PlotParams {
    fn default() -> Self {
        Self {
            variant: PlotVariant::Both,
            only: None,
            skip: None,
            dpi: 300,
            figsize: None,
            source: "bsi".to_owned(),
            no_data: false,
        }
    }
}

/// Parameters for `sa3.animate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sa3AnimateParams {
    pub graph: String,
    pub variant: AnimationVariant,
    pub source: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub last: Option<usize>,
    pub step: usize,
    pub mode: AnimationMode,
    pub top: i64,
    pub min_value: Option<i64>,
    pub sort: AnimationSort,
    pub scale: AnimationScaleOption,
    pub frame_duration: f64,
    pub fps: Option<f64>,
    pub hold_last: f64,
    pub hold_first: f64,
    pub dpi: u32,
    pub figsize: Option<(f64, f64)>,
    pub no_loop: bool,
    pub no_labels: bool,
    pub title: Option<String>,
    pub save_data: bool,
    pub no_data: bool,
    pub dry_run: bool,
}

impl Default for Sa3AnimateParams {
    fn default() -> Self {
        Self {
            graph: String::new(),
            variant: AnimationVariant::Clean,
            source: "bsi".to_owned(),
            from: None,
            to: None,
            last: None,
            step: 1,
            mode: AnimationMode::Cumulative,
            top: 15,
            min_value: None,
            sort: AnimationSort::Final,
            scale: AnimationScaleOption::Fixed,
            frame_duration: 1.0,
            fps: None,
            hold_last: 3.0,
            hold_first: 0.0,
            dpi: 120,
            figsize: None,
            no_loop: false,
            no_labels: false,
            title: None,
            save_data: false,
            no_data: false,
            dry_run: false,
        }
    }
}

/// Parameters for `sa3.single`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sa3SingleParams {
    /// Meeting file name or registry label selecting the single workbook.
    pub meeting: String,
    pub dpi: u32,
    pub source: String,
}

impl Default for Sa3SingleParams {
    fn default() -> Self {
        Self {
            meeting: String::new(),
            dpi: 300,
            source: "bsi".to_owned(),
        }
    }
}

/// Shared attendance report options (legacy `--version/--basis/--presence/
/// --weighted/--start/--end`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CountriesParams {
    pub version: i64,
    pub basis: BasisOption,
    pub presence: PresenceOption,
    pub weighted: bool,
    pub grain: GrainOption,
    pub period: Option<(String, String)>,
}

impl Default for CountriesParams {
    fn default() -> Self {
        Self {
            version: 1,
            basis: BasisOption::Owner,
            presence: PresenceOption::ConfirmedF2f,
            weighted: false,
            grain: GrainOption::Quarter,
            period: None,
        }
    }
}

/// Parameters for `sa3.all`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sa3AllParams {
    pub skip_countries: bool,
    pub countries: CountriesParams,
}

/// Parameters for `attendance.country_pie`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CountryPieParams {
    pub version: i64,
    pub basis: BasisOption,
    pub presence: PresenceOption,
    pub weighted: bool,
    pub period: Option<(String, String)>,
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryPieParams {
    fn default() -> Self {
        Self {
            version: 1,
            basis: BasisOption::Owner,
            presence: PresenceOption::ConfirmedF2f,
            weighted: false,
            period: None,
            top: 13,
            dpi: 150,
            figsize: (6.4, 4.8),
        }
    }
}

/// Parameters for `attendance.roles_pie`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RolesPieParams {
    pub version: i64,
    pub basis: BasisOption,
    pub presence: PresenceOption,
    pub weighted: bool,
    pub period: Option<(String, String)>,
    pub title_suffix: String,
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for RolesPieParams {
    fn default() -> Self {
        Self {
            version: 1,
            basis: BasisOption::Owner,
            presence: PresenceOption::ConfirmedF2f,
            weighted: false,
            period: None,
            title_suffix: String::new(),
            top: 9,
            dpi: 150,
            figsize: (18.0, 7.0),
        }
    }
}

/// Parameters for `attendance.country_timeline`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CountryTimelineParams {
    pub version: i64,
    pub basis: BasisOption,
    pub presence: PresenceOption,
    pub weighted: bool,
    pub grain: GrainOption,
    pub top: usize,
    pub smooth: usize,
    pub min_attendees: f64,
    pub period: Option<(String, String)>,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryTimelineParams {
    fn default() -> Self {
        Self {
            version: 1,
            basis: BasisOption::Owner,
            presence: PresenceOption::Confirmed,
            weighted: false,
            grain: GrainOption::Quarter,
            top: 6,
            smooth: 4,
            min_attendees: 0.0,
            period: None,
            dpi: 150,
            figsize: (12.0, 6.0),
        }
    }
}

/// Parameters for `attendance.animated_pie`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AnimatedPieParams {
    pub version: i64,
    pub basis: BasisOption,
    pub presence: PresenceOption,
    pub weighted: bool,
    pub grain: GrainOption,
    pub top: usize,
    pub fps: f64,
    pub period: Option<(String, String)>,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for AnimatedPieParams {
    fn default() -> Self {
        Self {
            version: 1,
            basis: BasisOption::Owner,
            presence: PresenceOption::ConfirmedF2f,
            weighted: false,
            grain: GrainOption::Quarter,
            top: 13,
            fps: 1.5,
            period: None,
            dpi: 100,
            figsize: (12.0, 7.0),
        }
    }
}

/// Parameters for `attendance.group_bridges`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupBridgesParams {
    pub max_groups: usize,
}

impl Default for GroupBridgesParams {
    fn default() -> Self {
        Self {
            max_groups: DEFAULT_GROUP_BRIDGES_MAX_GROUPS,
        }
    }
}

/// Parameters for `attendance.org_lift`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrgLiftParams {
    pub top_n: usize,
    pub min_co: i64,
}

impl Default for OrgLiftParams {
    fn default() -> Self {
        Self {
            top_n: crate::analytics::ORG_LIFT_DEFAULT_TOP_N,
            min_co: crate::analytics::ORG_LIFT_DEFAULT_MIN_CO,
        }
    }
}

/// Parameters for legacy `attendance.run` (render-only pies + roles).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AttendanceRunParams {
    pub version: i64,
    pub basis: BasisOption,
    pub presence: PresenceOption,
    pub weighted: bool,
    pub period: Option<(String, String)>,
}

impl Default for AttendanceRunParams {
    fn default() -> Self {
        Self {
            version: 1,
            basis: BasisOption::Owner,
            presence: PresenceOption::ConfirmedF2f,
            weighted: false,
            period: None,
        }
    }
}

/// Parameters for `attendance.countries` (the legacy country suite).
pub type AttendanceCountriesParams = CountriesParams;

/// Options for [`country_contributions`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CountryContributionsParams {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryContributionsParams {
    fn default() -> Self {
        Self {
            top: 15,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

impl CountryContributionsParams {
    fn to_render(&self) -> CountryContributionsOptions {
        CountryContributionsOptions {
            top: self.top,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`country_contributions_gif`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CountryContributionsTimelineParams {
    pub top: usize,
    pub fps: f64,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryContributionsTimelineParams {
    fn default() -> Self {
        Self {
            top: 12,
            fps: 1.5,
            dpi: 100,
            figsize: (12.0, 7.0),
        }
    }
}

impl CountryContributionsTimelineParams {
    fn to_render(&self) -> CountryContributionsTimelineOptions {
        CountryContributionsTimelineOptions {
            top: self.top,
            fps: self.fps,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`country_leverage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CountryLeverageParams {
    pub min_share: f64,
    pub zoom_max_share: f64,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CountryLeverageParams {
    fn default() -> Self {
        Self {
            min_share: 0.5,
            zoom_max_share: 5.0,
            dpi: 150,
            figsize: (11.0, 7.0),
        }
    }
}

impl CountryLeverageParams {
    fn to_render(&self) -> CountryLeverageOptions {
        CountryLeverageOptions {
            min_share: self.min_share,
            zoom_max_share: self.zoom_max_share,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for outcome-mix charts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutcomeChartParams {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for OutcomeChartParams {
    fn default() -> Self {
        Self {
            top: 15,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

impl OutcomeChartParams {
    fn to_render(&self) -> OutcomeChartOptions {
        OutcomeChartOptions {
            top: self.top,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`concentration_chart`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConcentrationChartParams {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for ConcentrationChartParams {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 8.0),
        }
    }
}

impl ConcentrationChartParams {
    fn to_render(&self) -> ConcentrationChartOptions {
        ConcentrationChartOptions {
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`host_effect_chart`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostEffectChartParams {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for HostEffectChartParams {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 8.0),
        }
    }
}

impl HostEffectChartParams {
    fn to_render(&self) -> HostEffectChartOptions {
        HostEffectChartOptions {
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for the negative host effect heatmap family.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NegativeHostEffectParams {
    pub vmax: Option<f64>,
}

impl NegativeHostEffectParams {
    fn to_render(&self) -> NegativeHostEffectOptions {
        NegativeHostEffectOptions { vmax: self.vmax }
    }
}

/// Options for [`company_efficiency_chart`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompanyEfficiencyParams {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CompanyEfficiencyParams {
    fn default() -> Self {
        Self {
            top: 25,
            dpi: 150,
            figsize: (12.0, 7.0),
        }
    }
}

impl CompanyEfficiencyParams {
    fn to_render(&self) -> CompanyEfficiencyOptions {
        CompanyEfficiencyOptions {
            top: self.top,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for portfolio (`spec`/`wi`) heatmaps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PortfolioHeatmapParams {
    pub top_rows: usize,
    pub top_cols: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for PortfolioHeatmapParams {
    fn default() -> Self {
        Self {
            top_rows: 15,
            top_cols: 15,
            dpi: 150,
            figsize: (14.0, 7.0),
        }
    }
}

impl PortfolioHeatmapParams {
    fn to_render(&self) -> PortfolioHeatmapOptions {
        PortfolioHeatmapOptions {
            top_rows: self.top_rows,
            top_cols: self.top_cols,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for cooperation lift heatmaps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CooperationHeatmapParams {
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CooperationHeatmapParams {
    fn default() -> Self {
        Self {
            top: 15,
            dpi: 150,
            figsize: (11.0, 9.0),
        }
    }
}

impl CooperationHeatmapParams {
    fn to_render(&self) -> LiftHeatmapOptions {
        LiftHeatmapOptions {
            top: self.top,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`presence_effect_chart`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresenceEffectParams {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for PresenceEffectParams {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

impl PresenceEffectParams {
    fn to_render(&self) -> PresenceEffectOptions {
        PresenceEffectOptions {
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`rework_chart`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReworkChartParams {
    pub min_clean: f64,
    pub top: usize,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for ReworkChartParams {
    fn default() -> Self {
        Self {
            min_clean: 10.0,
            top: 25,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

impl ReworkChartParams {
    fn to_render(&self) -> ReworkChartOptions {
        ReworkChartOptions {
            min_clean: self.min_clean,
            top: self.top,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`lifecycle_chart`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleChartParams {
    pub min_docs: f64,
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for LifecycleChartParams {
    fn default() -> Self {
        Self {
            min_docs: 5.0,
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

impl LifecycleChartParams {
    fn to_render(&self) -> LifecycleChartOptions {
        LifecycleChartOptions {
            min_docs: self.min_docs,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for [`cross_group_chart`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrossGroupChartParams {
    pub dpi: u32,
    pub figsize: (f64, f64),
}

impl Default for CrossGroupChartParams {
    fn default() -> Self {
        Self {
            dpi: 150,
            figsize: (13.0, 6.0),
        }
    }
}

impl CrossGroupChartParams {
    fn to_render(&self) -> CrossGroupChartOptions {
        CrossGroupChartOptions {
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

/// Options for `contributions.render_all`, mirroring [`RenderAllOptions`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContributionsAllParams {
    pub country_contributions: CountryContributionsParams,
    pub country_contributions_timeline: CountryContributionsTimelineParams,
    pub outcomes: OutcomeChartParams,
    pub concentration: ConcentrationChartParams,
    pub portfolio: PortfolioHeatmapParams,
    pub cooperation: CooperationHeatmapParams,
    pub rework: ReworkChartParams,
    pub lifecycle: LifecycleChartParams,
    pub cross_group: CrossGroupChartParams,
    pub country_leverage: CountryLeverageParams,
    pub host_effect: HostEffectChartParams,
    pub negative_host_effect: NegativeHostEffectParams,
    pub company_efficiency: CompanyEfficiencyParams,
    pub presence_effect: PresenceEffectParams,
}

impl ContributionsAllParams {
    fn to_render(&self) -> RenderAllOptions {
        RenderAllOptions {
            country_contributions: self.country_contributions.to_render(),
            country_contributions_timeline: self.country_contributions_timeline.to_render(),
            outcomes: self.outcomes.to_render(),
            concentration: self.concentration.to_render(),
            portfolio: self.portfolio.to_render(),
            cooperation: self.cooperation.to_render(),
            rework: self.rework.to_render(),
            lifecycle: self.lifecycle.to_render(),
            cross_group: self.cross_group.to_render(),
            country_leverage: self.country_leverage.to_render(),
            host_effect: self.host_effect.to_render(),
            negative_host_effect: self.negative_host_effect.to_render(),
            company_efficiency: self.company_efficiency.to_render(),
            presence_effect: self.presence_effect.to_render(),
        }
    }
}

/// One individual contribution chart request (`chart` + typed `options`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "chart", content = "options", rename_all = "snake_case")]
pub enum ContributionChartRecipe {
    #[serde(rename = "country_contributions")]
    CountryContributions(CountryContributionsParams),
    #[serde(rename = "country_contributions_timeline")]
    CountryContributionsTimeline(CountryContributionsTimelineParams),
    #[serde(rename = "country_leverage")]
    CountryLeverage(CountryLeverageParams),
    #[serde(rename = "country_leverage_zoom")]
    CountryLeverageZoom(CountryLeverageParams),
    #[serde(rename = "country_outcomes")]
    CountryOutcomes(OutcomeChartParams),
    #[serde(rename = "company_outcomes")]
    CompanyOutcomes(OutcomeChartParams),
    #[serde(rename = "contribution_concentration")]
    ContributionConcentration(ConcentrationChartParams),
    #[serde(rename = "host_effect")]
    HostEffect(HostEffectChartParams),
    #[serde(rename = "negative_host_effect")]
    NegativeHostEffect(NegativeHostEffectParams),
    #[serde(rename = "negative_host_effect_all")]
    NegativeHostEffectAll(NegativeHostEffectParams),
    #[serde(rename = "negative_host_effect_all_by_year")]
    NegativeHostEffectAllByYear(NegativeHostEffectParams),
    #[serde(rename = "company_efficiency")]
    CompanyEfficiency(CompanyEfficiencyParams),
    #[serde(rename = "country_spec_heatmap")]
    CountrySpecHeatmap(PortfolioHeatmapParams),
    #[serde(rename = "company_spec_heatmap")]
    CompanySpecHeatmap(PortfolioHeatmapParams),
    #[serde(rename = "country_wi_heatmap")]
    CountryWiHeatmap(PortfolioHeatmapParams),
    #[serde(rename = "company_wi_heatmap")]
    CompanyWiHeatmap(PortfolioHeatmapParams),
    #[serde(rename = "country_cooperation")]
    CountryCooperation(CooperationHeatmapParams),
    #[serde(rename = "company_cooperation")]
    CompanyCooperation(CooperationHeatmapParams),
    #[serde(rename = "presence_effect")]
    PresenceEffect(PresenceEffectParams),
    #[serde(rename = "rework_rate")]
    ReworkRate(ReworkChartParams),
    #[serde(rename = "company_lifecycle")]
    CompanyLifecycle(LifecycleChartParams),
    #[serde(rename = "company_cross_group")]
    CompanyCrossGroup(CrossGroupChartParams),
}

impl ContributionChartRecipe {
    /// Chart key of this individual contribution recipe.
    pub fn key(&self) -> ContributionChartKey {
        match self {
            Self::CountryContributions(_) => ContributionChartKey::CountryContributions,
            Self::CountryContributionsTimeline(_) => {
                ContributionChartKey::CountryContributionsTimeline
            }
            Self::CountryLeverage(_) => ContributionChartKey::CountryLeverage,
            Self::CountryLeverageZoom(_) => ContributionChartKey::CountryLeverageZoom,
            Self::CountryOutcomes(_) => ContributionChartKey::CountryOutcomes,
            Self::CompanyOutcomes(_) => ContributionChartKey::CompanyOutcomes,
            Self::ContributionConcentration(_) => ContributionChartKey::ContributionConcentration,
            Self::HostEffect(_) => ContributionChartKey::HostEffect,
            Self::NegativeHostEffect(_) => ContributionChartKey::NegativeHostEffect,
            Self::NegativeHostEffectAll(_) => ContributionChartKey::NegativeHostEffectAll,
            Self::NegativeHostEffectAllByYear(_) => {
                ContributionChartKey::NegativeHostEffectAllByYear
            }
            Self::CompanyEfficiency(_) => ContributionChartKey::CompanyEfficiency,
            Self::CountrySpecHeatmap(_) => ContributionChartKey::CountrySpecHeatmap,
            Self::CompanySpecHeatmap(_) => ContributionChartKey::CompanySpecHeatmap,
            Self::CountryWiHeatmap(_) => ContributionChartKey::CountryWiHeatmap,
            Self::CompanyWiHeatmap(_) => ContributionChartKey::CompanyWiHeatmap,
            Self::CountryCooperation(_) => ContributionChartKey::CountryCooperation,
            Self::CompanyCooperation(_) => ContributionChartKey::CompanyCooperation,
            Self::PresenceEffect(_) => ContributionChartKey::PresenceEffect,
            Self::ReworkRate(_) => ContributionChartKey::ReworkRate,
            Self::CompanyLifecycle(_) => ContributionChartKey::CompanyLifecycle,
            Self::CompanyCrossGroup(_) => ContributionChartKey::CompanyCrossGroup,
        }
    }

    fn validate(&self) -> Result<(), RecipeError> {
        match self {
            Self::CountryContributions(p) => validate_top_dpi_figsize(p.top, p.dpi, p.figsize),
            Self::CountryContributionsTimeline(p) => {
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)?;
                validate_positive_finite("fps", p.fps)
            }
            Self::CountryLeverage(p) | Self::CountryLeverageZoom(p) => {
                validate_dpi_figsize(p.dpi, p.figsize)?;
                validate_non_negative_finite("min_share", p.min_share)?;
                validate_positive_finite("zoom_max_share", p.zoom_max_share)
            }
            Self::CountryOutcomes(p) | Self::CompanyOutcomes(p) => {
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)
            }
            Self::ContributionConcentration(p) => validate_dpi_figsize(p.dpi, p.figsize),
            Self::HostEffect(p) => validate_dpi_figsize(p.dpi, p.figsize),
            Self::NegativeHostEffect(p)
            | Self::NegativeHostEffectAll(p)
            | Self::NegativeHostEffectAllByYear(p) => {
                if let Some(vmax) = p.vmax {
                    validate_positive_finite("vmax", vmax)?;
                }
                Ok(())
            }
            Self::CompanyEfficiency(p) => validate_top_dpi_figsize(p.top, p.dpi, p.figsize),
            Self::CountrySpecHeatmap(p)
            | Self::CompanySpecHeatmap(p)
            | Self::CountryWiHeatmap(p)
            | Self::CompanyWiHeatmap(p) => {
                validate_dpi_figsize(p.dpi, p.figsize)?;
                validate_positive_usize("top_rows", p.top_rows)?;
                validate_positive_usize("top_cols", p.top_cols)
            }
            Self::CountryCooperation(p) | Self::CompanyCooperation(p) => {
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)
            }
            Self::PresenceEffect(p) => validate_dpi_figsize(p.dpi, p.figsize),
            Self::ReworkRate(p) => {
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)?;
                validate_non_negative_finite("min_clean", p.min_clean)
            }
            Self::CompanyLifecycle(p) => {
                validate_dpi_figsize(p.dpi, p.figsize)?;
                validate_non_negative_finite("min_docs", p.min_docs)
            }
            Self::CompanyCrossGroup(p) => validate_dpi_figsize(p.dpi, p.figsize),
        }
    }
}

/// Parameters for legacy output import.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LegacyImportParams {
    /// Existing legacy output directory to import read-only.
    pub source_dir: PathBuf,
    /// Optional provenance label (defaults to the source directory name).
    pub source_label: Option<String>,
}

impl Default for LegacyImportParams {
    fn default() -> Self {
        Self {
            source_dir: PathBuf::new(),
            source_label: None,
        }
    }
}

/// Typed recipe request across every Stats renderer/import family.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "recipe", content = "params")]
pub enum Recipe {
    #[serde(rename = "sa3.plot")]
    Sa3Plot(Sa3PlotParams),
    #[serde(rename = "sa3.animate")]
    Sa3Animate(Sa3AnimateParams),
    #[serde(rename = "sa3.single")]
    Sa3Single(Sa3SingleParams),
    #[serde(rename = "sa3.all")]
    Sa3All(Sa3AllParams),
    #[serde(rename = "attendance.country_pie")]
    CountryPie(CountryPieParams),
    #[serde(rename = "attendance.roles_pie")]
    RolesPie(RolesPieParams),
    #[serde(rename = "attendance.country_timeline")]
    CountryTimeline(CountryTimelineParams),
    #[serde(rename = "attendance.animated_pie")]
    AnimatedPie(AnimatedPieParams),
    #[serde(rename = "attendance.group_bridges")]
    GroupBridges(GroupBridgesParams),
    #[serde(rename = "attendance.org_lift")]
    OrgLift(OrgLiftParams),
    #[serde(rename = "attendance.run")]
    AttendanceRun(AttendanceRunParams),
    #[serde(rename = "attendance.countries")]
    Countries(AttendanceCountriesParams),
    #[serde(rename = "contributions.chart")]
    ContributionChart(ContributionChartRecipe),
    #[serde(rename = "contributions.render_all")]
    ContributionsAll(ContributionsAllParams),
    #[serde(rename = "legacy.import")]
    LegacyImport(LegacyImportParams),
}

/// Typed errors from recipe validation, parsing and execution.
#[derive(Debug, Error)]
pub enum RecipeError {
    #[error("unknown recipe `{0}`")]
    UnknownRecipe(String),

    #[error("unknown contribution chart `{0}`")]
    UnknownChart(String),

    #[error("invalid recipe option `{field}`: {reason}")]
    InvalidOption { field: String, reason: String },

    #[error("invalid recipe parameters: {0}")]
    InvalidParams(String),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("missing execution input for recipe `{recipe}`: {needed}")]
    MissingInput {
        recipe: String,
        needed: &'static str,
    },

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("I/O error at {path}: {source}")]
    IoAt {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    #[error(transparent)]
    StaticChart(#[from] StaticChartError),

    #[error(transparent)]
    Animation(Box<AnimationError>),

    #[error(transparent)]
    Attendance(#[from] AttendanceRenderError),

    #[error(transparent)]
    Contribution(#[from] ContributionRenderError),

    #[error(transparent)]
    Analytics(#[from] AnalyticsError),

    #[error(transparent)]
    Contributions(#[from] ContributionsError),

    #[error(transparent)]
    Run(#[from] RunError),

    #[error("recipe run {run_id} produced no artifacts")]
    NoArtifacts { run_id: String },

    #[error("recipe execution failed for run {run_id}: {source}")]
    ExecutionFailed {
        run_id: String,
        #[source]
        source: Box<RecipeError>,
    },

    #[error("recipe run {run_id} failed ({message}) and cleanup failed: {abort}")]
    CleanupFailed {
        run_id: String,
        message: String,
        abort: Box<RunError>,
    },
}

impl From<AnimationError> for RecipeError {
    fn from(error: AnimationError) -> Self {
        Self::Animation(Box::new(error))
    }
}

// --- validation helpers ----------------------------------------------------

fn invalid_option(field: &str, reason: impl Into<String>) -> RecipeError {
    RecipeError::InvalidOption {
        field: field.to_owned(),
        reason: reason.into(),
    }
}

fn validate_positive_finite(field: &str, value: f64) -> Result<(), RecipeError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(invalid_option(field, "must be a positive finite number"))
    }
}

fn validate_non_negative_finite(field: &str, value: f64) -> Result<(), RecipeError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(invalid_option(
            field,
            "must be a non-negative finite number",
        ))
    }
}

fn validate_positive_usize(field: &str, value: usize) -> Result<(), RecipeError> {
    if value > 0 {
        Ok(())
    } else {
        Err(invalid_option(field, "must be greater than zero"))
    }
}

fn validate_dpi_figsize(dpi: u32, figsize: (f64, f64)) -> Result<(), RecipeError> {
    if dpi == 0 {
        return Err(invalid_option("dpi", "must be greater than zero"));
    }
    validate_positive_finite("figsize", figsize.0)?;
    validate_positive_finite("figsize", figsize.1)
}

fn validate_top_dpi_figsize(top: usize, dpi: u32, figsize: (f64, f64)) -> Result<(), RecipeError> {
    validate_positive_usize("top", top)?;
    validate_dpi_figsize(dpi, figsize)
}

fn validate_period(period: &Option<(String, String)>) -> Result<(), RecipeError> {
    let Some((start, end)) = period else {
        return Ok(());
    };
    let start_date = NaiveDate::parse_from_str(start, "%Y-%m-%d").map_err(|_| {
        invalid_option(
            "period",
            format!("invalid start date `{start}` (expected YYYY-MM-DD)"),
        )
    })?;
    let end_date = NaiveDate::parse_from_str(end, "%Y-%m-%d").map_err(|_| {
        invalid_option(
            "period",
            format!("invalid end date `{end}` (expected YYYY-MM-DD)"),
        )
    })?;
    if start_date > end_date {
        return Err(invalid_option(
            "period",
            format!("start date `{start}` is after end date `{end}`"),
        ));
    }
    Ok(())
}

fn normalize_key_list(list: &mut Option<Vec<String>>) {
    let Some(items) = list.take() else {
        return;
    };
    let mut keys: Vec<String> = items
        .iter()
        .flat_map(|item| item.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    keys.sort();
    keys.dedup();
    if !keys.is_empty() {
        *list = Some(keys);
    }
}

fn selected_static_keys(params: &Sa3PlotParams) -> Result<Vec<&'static str>, RecipeError> {
    let requested: Vec<&str> = params
        .only
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(String::as_str)
        .collect();
    let skipped: Vec<&str> = params
        .skip
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(String::as_str)
        .collect();
    let mut unknown: Vec<&str> = requested
        .iter()
        .chain(skipped.iter())
        .copied()
        .filter(|key| !STATIC_CHART_KEYS.contains(key))
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    if !unknown.is_empty() {
        return Err(invalid_option(
            "only/skip",
            format!("unknown chart(s): {}", unknown.join(", ")),
        ));
    }
    let keys: Vec<&'static str> = STATIC_CHART_KEYS
        .iter()
        .copied()
        .filter(|key| (requested.is_empty() || requested.contains(key)) && !skipped.contains(key))
        .collect();
    if keys.is_empty() {
        return Err(invalid_option("only/skip", "no charts selected"));
    }
    Ok(keys)
}

fn validate_source(field: &str, source: &str) -> Result<(), RecipeError> {
    resolve_source(source).map_err(|error| match error {
        Sa3Error::InvalidRegex {
            pattern, message, ..
        } => invalid_option(
            field,
            format!("invalid source regex `{pattern}`: {message}"),
        ),
        other => RecipeError::Sa3(other),
    })?;
    Ok(())
}

// --- recipe normalization/validation/parsing -------------------------------

impl Recipe {
    /// Canonical recipe name used in [`RunSpec`] and manifests.
    pub const fn recipe_name(&self) -> &'static str {
        match self {
            Self::Sa3Plot(_) => SA3_PLOT_RECIPE,
            Self::Sa3Animate(_) => SA3_ANIMATE_RECIPE,
            Self::Sa3Single(_) => SA3_SINGLE_RECIPE,
            Self::Sa3All(_) => SA3_ALL_RECIPE,
            Self::CountryPie(_) => ATTENDANCE_COUNTRY_PIE_RECIPE,
            Self::RolesPie(_) => ATTENDANCE_ROLES_PIE_RECIPE,
            Self::CountryTimeline(_) => ATTENDANCE_COUNTRY_TIMELINE_RECIPE,
            Self::AnimatedPie(_) => ATTENDANCE_ANIMATED_PIE_RECIPE,
            Self::GroupBridges(_) => ATTENDANCE_GROUP_BRIDGES_RECIPE,
            Self::OrgLift(_) => ATTENDANCE_ORG_LIFT_RECIPE,
            Self::AttendanceRun(_) => ATTENDANCE_RUN_RECIPE,
            Self::Countries(_) => ATTENDANCE_COUNTRIES_RECIPE,
            Self::ContributionChart(_) => CONTRIBUTIONS_CHART_RECIPE,
            Self::ContributionsAll(_) => CONTRIBUTIONS_RENDER_ALL_RECIPE,
            Self::LegacyImport(_) => LEGACY_IMPORT_RECIPE,
        }
    }

    /// Canonical parameter JSON object (normalized; never contains output
    /// paths).
    pub fn params_value(&self) -> Result<Value, RecipeError> {
        let value = match self {
            Self::Sa3Plot(p) => serde_json::to_value(p)?,
            Self::Sa3Animate(p) => serde_json::to_value(p)?,
            Self::Sa3Single(p) => serde_json::to_value(p)?,
            Self::Sa3All(p) => serde_json::to_value(p)?,
            Self::CountryPie(p) => serde_json::to_value(p)?,
            Self::RolesPie(p) => serde_json::to_value(p)?,
            Self::CountryTimeline(p) => serde_json::to_value(p)?,
            Self::AnimatedPie(p) => serde_json::to_value(p)?,
            Self::GroupBridges(p) => serde_json::to_value(p)?,
            Self::OrgLift(p) => serde_json::to_value(p)?,
            Self::AttendanceRun(p) => serde_json::to_value(p)?,
            Self::Countries(p) => serde_json::to_value(p)?,
            Self::ContributionChart(p) => serde_json::to_value(p)?,
            Self::ContributionsAll(p) => serde_json::to_value(p)?,
            Self::LegacyImport(p) => serde_json::to_value(p)?,
        };
        Ok(value)
    }

    /// Internal normalization (no IO, no validation errors except none).
    fn normalize_in_place(&mut self) {
        if let Self::Sa3Plot(params) = self {
            normalize_key_list(&mut params.only);
            normalize_key_list(&mut params.skip);
        }
        if let Self::Sa3Single(params) = self {
            let trimmed = params.meeting.trim();
            let name = Path::new(trimmed)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(trimmed);
            params.meeting = name.to_owned();
        }
        if let Self::LegacyImport(params) = self {
            if let Some(label) = &params.source_label {
                let trimmed = label.trim();
                params.source_label = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
            }
        }
    }

    /// Validates recipe parameters without touching the filesystem or database.
    pub fn validate(&self) -> Result<(), RecipeError> {
        match self {
            Self::Sa3Plot(p) => {
                selected_static_keys(p)?;
                validate_source("source", &p.source)?;
                if p.dpi == 0 {
                    return Err(invalid_option("dpi", "must be greater than zero"));
                }
                if let Some((width, height)) = p.figsize {
                    validate_positive_finite("figsize", width)?;
                    validate_positive_finite("figsize", height)?;
                }
                Ok(())
            }
            Self::Sa3Animate(p) => {
                if p.graph.is_empty() {
                    return Err(invalid_option("graph", "must not be empty"));
                }
                if !ANIMATION_CHART_KEYS.contains(&p.graph.as_str()) {
                    return Err(invalid_option(
                        "graph",
                        format!("unknown animation graph `{}`", p.graph),
                    ));
                }
                validate_dpi_figsize(p.dpi, p.figsize.unwrap_or((12.0, 7.0)))?;
                let options = p.to_animate_options(Path::new("unused"));
                validate_animation_options(&options)?;
                Ok(())
            }
            Self::Sa3Single(p) => {
                if p.meeting.trim().is_empty() {
                    return Err(invalid_option("meeting", "must not be empty"));
                }
                if p.dpi == 0 {
                    return Err(invalid_option("dpi", "must be greater than zero"));
                }
                validate_source("source", &p.source)
            }
            Self::Sa3All(p) => p.countries.validate(),
            Self::CountryPie(p) => {
                validate_attendance_common(p.version, &p.period)?;
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)
            }
            Self::RolesPie(p) => {
                validate_attendance_common(p.version, &p.period)?;
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)
            }
            Self::CountryTimeline(p) => {
                validate_attendance_common(p.version, &p.period)?;
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)?;
                if p.smooth == 0 {
                    return Err(invalid_option("smooth", "must be at least 1"));
                }
                validate_non_negative_finite("min_attendees", p.min_attendees)
            }
            Self::AnimatedPie(p) => {
                validate_attendance_common(p.version, &p.period)?;
                validate_top_dpi_figsize(p.top, p.dpi, p.figsize)?;
                validate_positive_finite("fps", p.fps)
            }
            Self::GroupBridges(p) => validate_positive_usize("max_groups", p.max_groups),
            Self::OrgLift(p) => {
                validate_positive_usize("top_n", p.top_n)?;
                if p.min_co < 0 {
                    return Err(invalid_option("min_co", "must not be negative"));
                }
                Ok(())
            }
            Self::AttendanceRun(p) => validate_attendance_common(p.version, &p.period),
            Self::Countries(p) => p.validate(),
            Self::ContributionChart(chart) => chart.validate(),
            Self::ContributionsAll(p) => {
                ContributionChartRecipe::CountryContributions(p.country_contributions.clone())
                    .validate()?;
                ContributionChartRecipe::CountryContributionsTimeline(
                    p.country_contributions_timeline.clone(),
                )
                .validate()?;
                ContributionChartRecipe::CountryOutcomes(p.outcomes.clone()).validate()?;
                ContributionChartRecipe::ContributionConcentration(p.concentration.clone())
                    .validate()?;
                ContributionChartRecipe::CountrySpecHeatmap(p.portfolio.clone()).validate()?;
                ContributionChartRecipe::CountryCooperation(p.cooperation.clone()).validate()?;
                ContributionChartRecipe::ReworkRate(p.rework.clone()).validate()?;
                ContributionChartRecipe::CompanyLifecycle(p.lifecycle.clone()).validate()?;
                ContributionChartRecipe::CompanyCrossGroup(p.cross_group.clone()).validate()?;
                ContributionChartRecipe::CountryLeverage(p.country_leverage.clone()).validate()?;
                ContributionChartRecipe::HostEffect(p.host_effect.clone()).validate()?;
                ContributionChartRecipe::NegativeHostEffect(p.negative_host_effect.clone())
                    .validate()?;
                ContributionChartRecipe::CompanyEfficiency(p.company_efficiency.clone())
                    .validate()?;
                ContributionChartRecipe::PresenceEffect(p.presence_effect.clone()).validate()
            }
            Self::LegacyImport(p) => {
                if p.source_dir.as_os_str().is_empty() {
                    return Err(invalid_option("source_dir", "must not be empty"));
                }
                Ok(())
            }
        }
    }

    /// Returns a validated, normalized clone of this recipe.
    pub fn normalized(&self) -> Result<Self, RecipeError> {
        let mut normalized = self.clone();
        normalized.normalize_in_place();
        normalized.validate()?;
        Ok(normalized)
    }

    /// Builds the canonical immutable-run spec for this recipe.
    pub fn to_run_spec(&self) -> Result<RunSpec, RecipeError> {
        let normalized = self.normalized()?;
        let params = normalized.params_value()?;
        Ok(RunSpec::new(normalized.recipe_name(), params)?)
    }

    /// Parses typed parameters from a recipe name and JSON params object.
    ///
    /// Legacy output options (`output_dir`, `output`, and path-valued
    /// `save_data`) are stripped/normalized before typing so they never affect
    /// run identity. String forms of `only`/`skip`/`figsize` and object/array
    /// `period` values are normalized to their canonical shapes.
    pub fn from_recipe_params(recipe_name: &str, params: &Value) -> Result<Self, RecipeError> {
        let mut params = params.clone();
        let object = params
            .as_object_mut()
            .ok_or_else(|| RecipeError::InvalidParams("params must be a JSON object".to_owned()))?;
        object.remove("output_dir");
        object.remove("output");

        match recipe_name {
            SA3_PLOT_RECIPE => {
                // Legacy `--top` is accepted and ignored by static charts.
                object.remove("top");
                normalize_string_list_field(object, "only")?;
                normalize_string_list_field(object, "skip")?;
            }
            SA3_ANIMATE_RECIPE => {
                normalize_save_data_field(object);
                if object.get("mode").and_then(Value::as_str) == Some("auto") {
                    object.insert("mode".to_owned(), Value::String("cumulative".to_owned()));
                }
                if object.get("sort").is_some_and(Value::is_null) {
                    object.remove("sort");
                }
                if object.get("mode").is_some_and(Value::is_null) {
                    object.remove("mode");
                }
            }
            SA3_SINGLE_RECIPE => {
                if !object.contains_key("meeting") {
                    if let Some(file) = object.remove("file") {
                        let meeting = match file.as_str() {
                            Some(text) => Path::new(text)
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or(text)
                                .to_owned(),
                            None => String::new(),
                        };
                        object.insert("meeting".to_owned(), Value::String(meeting));
                    }
                }
            }
            LEGACY_IMPORT_RECIPE => {
                if !object.contains_key("source_dir") {
                    if let Some(path) = object.remove("source_path") {
                        object.insert("source_dir".to_owned(), path);
                    }
                }
            }
            CONTRIBUTIONS_CHART_RECIPE => {}
            other if !RECIPE_NAMES.contains(&other) => {
                return Err(RecipeError::UnknownRecipe(other.to_owned()));
            }
            _ => {}
        }

        normalize_value_recursively(&mut params)?;

        let recipe = match recipe_name {
            SA3_PLOT_RECIPE => Self::Sa3Plot(serde_json::from_value(params)?),
            SA3_ANIMATE_RECIPE => Self::Sa3Animate(serde_json::from_value(params)?),
            SA3_SINGLE_RECIPE => Self::Sa3Single(serde_json::from_value(params)?),
            SA3_ALL_RECIPE => Self::Sa3All(serde_json::from_value(params)?),
            ATTENDANCE_COUNTRY_PIE_RECIPE => Self::CountryPie(serde_json::from_value(params)?),
            ATTENDANCE_ROLES_PIE_RECIPE => Self::RolesPie(serde_json::from_value(params)?),
            ATTENDANCE_COUNTRY_TIMELINE_RECIPE => {
                Self::CountryTimeline(serde_json::from_value(params)?)
            }
            ATTENDANCE_ANIMATED_PIE_RECIPE => Self::AnimatedPie(serde_json::from_value(params)?),
            ATTENDANCE_GROUP_BRIDGES_RECIPE => Self::GroupBridges(serde_json::from_value(params)?),
            ATTENDANCE_ORG_LIFT_RECIPE => Self::OrgLift(serde_json::from_value(params)?),
            ATTENDANCE_RUN_RECIPE => Self::AttendanceRun(serde_json::from_value(params)?),
            ATTENDANCE_COUNTRIES_RECIPE => Self::Countries(serde_json::from_value(params)?),
            CONTRIBUTIONS_RENDER_ALL_RECIPE => {
                Self::ContributionsAll(serde_json::from_value(params)?)
            }
            CONTRIBUTIONS_CHART_RECIPE => {
                let chart = parse_contribution_chart(params)?;
                Self::ContributionChart(chart)
            }
            LEGACY_IMPORT_RECIPE => Self::LegacyImport(serde_json::from_value(params)?),
            other => return Err(RecipeError::UnknownRecipe(other.to_owned())),
        };
        recipe.normalized()
    }

    /// Parses a recipe from a [`RunSpec`]'s recipe name and canonical params.
    pub fn from_run_spec(spec: &RunSpec) -> Result<Self, RecipeError> {
        Self::from_recipe_params(spec.recipe(), spec.params())
    }

    /// Parses `{"recipe": "...", "params": {...}}` JSON text.
    pub fn from_json(text: &str) -> Result<Self, RecipeError> {
        let value: Value = serde_json::from_str(text)?;
        let object = value.as_object().ok_or_else(|| {
            RecipeError::InvalidParams("recipe JSON must be an object".to_owned())
        })?;
        let Some(recipe) = object.get("recipe").and_then(Value::as_str) else {
            return Err(RecipeError::params_error("missing string `recipe` field"));
        };
        let params = object
            .get("params")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        Self::from_recipe_params(recipe, &params)
    }
}

impl RecipeError {
    fn params_error(reason: impl Into<String>) -> Self {
        Self::InvalidParams(reason.into())
    }
}

fn validate_attendance_common(
    version: i64,
    period: &Option<(String, String)>,
) -> Result<(), RecipeError> {
    if version < 0 {
        return Err(invalid_option("version", "must not be negative"));
    }
    validate_period(period)
}

impl CountriesParams {
    fn validate(&self) -> Result<(), RecipeError> {
        validate_attendance_common(self.version, &self.period)
    }
}

fn normalize_string_list_field(
    object: &mut Map<String, Value>,
    key: &str,
) -> Result<(), RecipeError> {
    let Some(value) = object.get(key).cloned() else {
        return Ok(());
    };
    match value {
        Value::Null => Ok(()),
        Value::String(text) => {
            let items: Vec<Value> = text
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(|item| Value::String(item.to_owned()))
                .collect();
            if items.is_empty() {
                object.insert(key.to_owned(), Value::Null);
            } else {
                object.insert(key.to_owned(), Value::Array(items));
            }
            Ok(())
        }
        Value::Array(_) => Ok(()),
        _ => Err(invalid_option(
            key,
            "must be a comma-separated string or an array of chart keys",
        )),
    }
}

fn normalize_save_data_field(object: &mut Map<String, Value>) {
    let Some(value) = object.get("save_data").cloned() else {
        return;
    };
    match value {
        Value::Bool(_) => {}
        Value::Null => {
            object.remove("save_data");
        }
        Value::String(text) => {
            object.insert("save_data".to_owned(), Value::Bool(!text.trim().is_empty()));
        }
        _ => {}
    }
}

fn normalize_value_recursively(value: &mut Value) -> Result<(), RecipeError> {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if key == "figsize" {
                    if let Value::String(text) = item {
                        let (width, height) = parse_figsize(text).map_err(|_| {
                            invalid_option(
                                "figsize",
                                format!(
                                    "invalid figsize `{text}`: expected WIDTHxHEIGHT, e.g. 12x7"
                                ),
                            )
                        })?;
                        *item = serde_json::json!([width, height]);
                    }
                } else if key == "period" {
                    if let Value::Object(period) = item {
                        let start = period.get("start").and_then(Value::as_str);
                        let end = period.get("end").and_then(Value::as_str);
                        if let (Some(start), Some(end)) = (start, end) {
                            *item = serde_json::json!([start, end]);
                        } else if period.is_empty() {
                            *item = Value::Null;
                        } else {
                            return Err(invalid_option(
                                "period",
                                "object period must contain string `start` and `end`",
                            ));
                        }
                    }
                }
                normalize_value_recursively(item)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_value_recursively(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_contribution_chart(params: Value) -> Result<ContributionChartRecipe, RecipeError> {
    let object = params.as_object().ok_or_else(|| {
        RecipeError::InvalidParams("contribution chart params must be an object".to_owned())
    })?;
    let key_text = object
        .get("chart")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_option("chart", "missing string `chart` key"))?;
    let key = ContributionChartKey::from_str(key_text)?;
    let options = object
        .get("options")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    if !options.is_object() {
        return Err(invalid_option("options", "must be a JSON object"));
    }
    let chart = match key {
        ContributionChartKey::CountryContributions => {
            ContributionChartRecipe::CountryContributions(serde_json::from_value(options)?)
        }
        ContributionChartKey::CountryContributionsTimeline => {
            ContributionChartRecipe::CountryContributionsTimeline(serde_json::from_value(options)?)
        }
        ContributionChartKey::CountryLeverage => {
            ContributionChartRecipe::CountryLeverage(serde_json::from_value(options)?)
        }
        ContributionChartKey::CountryLeverageZoom => {
            ContributionChartRecipe::CountryLeverageZoom(serde_json::from_value(options)?)
        }
        ContributionChartKey::CountryOutcomes => {
            ContributionChartRecipe::CountryOutcomes(serde_json::from_value(options)?)
        }
        ContributionChartKey::CompanyOutcomes => {
            ContributionChartRecipe::CompanyOutcomes(serde_json::from_value(options)?)
        }
        ContributionChartKey::ContributionConcentration => {
            ContributionChartRecipe::ContributionConcentration(serde_json::from_value(options)?)
        }
        ContributionChartKey::HostEffect => {
            ContributionChartRecipe::HostEffect(serde_json::from_value(options)?)
        }
        ContributionChartKey::NegativeHostEffect => {
            ContributionChartRecipe::NegativeHostEffect(serde_json::from_value(options)?)
        }
        ContributionChartKey::NegativeHostEffectAll => {
            ContributionChartRecipe::NegativeHostEffectAll(serde_json::from_value(options)?)
        }
        ContributionChartKey::NegativeHostEffectAllByYear => {
            ContributionChartRecipe::NegativeHostEffectAllByYear(serde_json::from_value(options)?)
        }
        ContributionChartKey::CompanyEfficiency => {
            ContributionChartRecipe::CompanyEfficiency(serde_json::from_value(options)?)
        }
        ContributionChartKey::CountrySpecHeatmap => {
            ContributionChartRecipe::CountrySpecHeatmap(serde_json::from_value(options)?)
        }
        ContributionChartKey::CompanySpecHeatmap => {
            ContributionChartRecipe::CompanySpecHeatmap(serde_json::from_value(options)?)
        }
        ContributionChartKey::CountryWiHeatmap => {
            ContributionChartRecipe::CountryWiHeatmap(serde_json::from_value(options)?)
        }
        ContributionChartKey::CompanyWiHeatmap => {
            ContributionChartRecipe::CompanyWiHeatmap(serde_json::from_value(options)?)
        }
        ContributionChartKey::CountryCooperation => {
            ContributionChartRecipe::CountryCooperation(serde_json::from_value(options)?)
        }
        ContributionChartKey::CompanyCooperation => {
            ContributionChartRecipe::CompanyCooperation(serde_json::from_value(options)?)
        }
        ContributionChartKey::PresenceEffect => {
            ContributionChartRecipe::PresenceEffect(serde_json::from_value(options)?)
        }
        ContributionChartKey::ReworkRate => {
            ContributionChartRecipe::ReworkRate(serde_json::from_value(options)?)
        }
        ContributionChartKey::CompanyLifecycle => {
            ContributionChartRecipe::CompanyLifecycle(serde_json::from_value(options)?)
        }
        ContributionChartKey::CompanyCrossGroup => {
            ContributionChartRecipe::CompanyCrossGroup(serde_json::from_value(options)?)
        }
    };
    Ok(chart)
}

// --- execution context/inputs/outcome --------------------------------------

/// Caller-supplied execution context (timestamps, temp workspace, optional
/// failure-message override). No clock is read by the executor.
#[derive(Debug, Clone)]
pub struct RecipeExecutionContext {
    /// Timestamp used for run/artifact creation and as the default finish time.
    pub created_at: DateTime<Utc>,
    /// Optional distinct terminal timestamp.
    pub finished_at: Option<DateTime<Utc>>,
    /// Optional workspace directory under which the isolated render temp dir
    /// is created (defaults to the platform temp directory).
    pub temp_root: Option<PathBuf>,
    /// Optional caller-supplied failure message recorded on render/IO errors
    /// instead of the underlying error text.
    pub error_message: Option<String>,
    /// When true, render and store a fresh run even if an identical
    /// recipe/params run already exists.
    pub force: bool,
}

impl RecipeExecutionContext {
    /// Creates a context with the injected timestamp and defaults elsewhere.
    pub fn new(created_at: DateTime<Utc>) -> Self {
        Self {
            created_at,
            finished_at: None,
            temp_root: None,
            error_message: None,
            force: false,
        }
    }

    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    pub fn with_finished_at(mut self, finished_at: DateTime<Utc>) -> Self {
        self.finished_at = Some(finished_at);
        self
    }

    pub fn with_temp_root(mut self, temp_root: impl Into<PathBuf>) -> Self {
        self.temp_root = Some(temp_root.into());
        self
    }

    pub fn with_error_message(mut self, message: impl Into<String>) -> Self {
        self.error_message = Some(message.into());
        self
    }

    fn finished_at(&self) -> DateTime<Utc> {
        self.finished_at.unwrap_or(self.created_at)
    }
}

/// Preloaded data inputs for recipe execution.
///
/// SA3 recipes use `sa3_entries` + `sa3_workbooks` (or the single-meeting
/// fields); attendance recipes use `db` or their data-level fields;
/// contribution recipes use `contribution_data` + `attendance_tables`/prior
/// outputs, and fall back to `db` + SA3 workbooks where straightforward.
#[derive(Default, Clone, Copy)]
pub struct RecipeInputs<'a> {
    pub sa3_entries: Option<&'a [MeetingEntry]>,
    pub sa3_workbooks: Option<&'a [TdocWorkbook]>,
    pub single_entry: Option<&'a MeetingEntry>,
    pub single_workbook: Option<&'a TdocWorkbook>,
    pub single_file_path: Option<&'a Path>,
    pub db: Option<&'a Connection>,
    pub contribution_data: Option<&'a ContributionData>,
    pub attendance_tables: Option<&'a AttendanceTables>,
    pub cross_group: Option<&'a [CrossGroupRow]>,
    pub negative_host_all: Option<&'a NegativeHostPayload>,
    pub negative_host_all_by_year: Option<&'a BTreeMap<i32, NegativeHostPayload>>,
    pub country_shares: Option<&'a CountryShares>,
    pub chair_shares: Option<&'a CountryShares>,
    pub vice_chair_shares: Option<&'a CountryShares>,
    pub country_series_rows: Option<&'a [SeriesRow]>,
    pub group_bridge_rows: Option<&'a [GroupBridgeRow]>,
    pub org_lift: Option<&'a OrgLift>,
}

impl<'a> RecipeInputs<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_db(mut self, db: &'a Connection) -> Self {
        self.db = Some(db);
        self
    }

    pub fn with_sa3(mut self, entries: &'a [MeetingEntry], workbooks: &'a [TdocWorkbook]) -> Self {
        self.sa3_entries = Some(entries);
        self.sa3_workbooks = Some(workbooks);
        self
    }

    pub fn with_contribution_data(mut self, data: &'a ContributionData) -> Self {
        self.contribution_data = Some(data);
        self
    }

    pub fn with_attendance_tables(mut self, tables: &'a AttendanceTables) -> Self {
        self.attendance_tables = Some(tables);
        self
    }
}

/// Outcome of executing (or reusing) a recipe run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeOutcome {
    /// Persisted run row.
    pub run: RunRecord,
    /// Published manifest (sorted artifacts, status, timestamps).
    pub manifest: RunManifest,
    /// Artifacts sorted by name (same list as `manifest.artifacts`).
    pub artifacts: Vec<ArtifactRecord>,
    /// True when an existing immutable run with the same recipe + params was
    /// reused without rendering or rewriting artifacts.
    pub reused: bool,
    /// Files skipped by a legacy import recipe (empty for generated runs).
    pub skipped: Vec<SkippedLegacyFile>,
}

impl RecipeOutcome {
    pub fn run_id(&self) -> &str {
        &self.run.run_id
    }

    pub fn artifact_names(&self) -> Vec<&str> {
        self.artifacts
            .iter()
            .map(|artifact| artifact.name.as_str())
            .collect()
    }
}

// --- public execute entry points -------------------------------------------

/// Executes a typed recipe against inputs, storing artifacts in `store`.
pub fn execute_recipe(
    recipe: &Recipe,
    inputs: &RecipeInputs<'_>,
    store: &RunStore,
    context: &RecipeExecutionContext,
) -> Result<RecipeOutcome, RecipeError> {
    let normalized = recipe.normalized()?;
    execute_normalized_recipe(&normalized, inputs, store, context)
}

/// Convenience variant of [`execute_recipe`] with a single injected timestamp.
pub fn execute_recipe_at(
    recipe: &Recipe,
    inputs: &RecipeInputs<'_>,
    store: &RunStore,
    created_at: DateTime<Utc>,
) -> Result<RecipeOutcome, RecipeError> {
    execute_recipe(
        recipe,
        inputs,
        store,
        &RecipeExecutionContext::new(created_at),
    )
}

/// Executes a recipe via its canonical [`RunSpec`] (recipe name + JSON
/// params), normalizing legacy option spellings before deriving run identity.
pub fn execute_run_spec(
    spec: &RunSpec,
    inputs: &RecipeInputs<'_>,
    store: &RunStore,
    context: &RecipeExecutionContext,
) -> Result<RecipeOutcome, RecipeError> {
    let recipe = Recipe::from_run_spec(spec)?;
    execute_normalized_recipe(&recipe, inputs, store, context)
}

/// Convenience variant of [`execute_run_spec`] with a single injected
/// timestamp.
pub fn execute_run_spec_at(
    spec: &RunSpec,
    inputs: &RecipeInputs<'_>,
    store: &RunStore,
    created_at: DateTime<Utc>,
) -> Result<RecipeOutcome, RecipeError> {
    execute_run_spec(
        spec,
        inputs,
        store,
        &RecipeExecutionContext::new(created_at),
    )
}

/// Convenience DB-only wrapper (useful for attendance/country/graph recipes).
pub fn execute_recipe_with_db(
    recipe: &Recipe,
    db: &Connection,
    store: &RunStore,
    context: &RecipeExecutionContext,
) -> Result<RecipeOutcome, RecipeError> {
    let inputs = RecipeInputs::new().with_db(db);
    execute_recipe(recipe, &inputs, store, context)
}

fn execute_normalized_recipe(
    recipe: &Recipe,
    inputs: &RecipeInputs<'_>,
    store: &RunStore,
    context: &RecipeExecutionContext,
) -> Result<RecipeOutcome, RecipeError> {
    if let Recipe::LegacyImport(params) = recipe {
        return execute_legacy_import(params, store, context);
    }

    let spec = recipe.to_run_spec()?;
    let handle = if context.force {
        store.begin_fresh_run(&spec, context.created_at)?
    } else {
        store.begin_run(&spec, context.created_at)?
    };
    if !handle.created {
        let manifest = store.get_manifest(&handle.run.run_id)?;
        let artifacts = manifest.artifacts.clone();
        return Ok(RecipeOutcome {
            run: handle.run,
            manifest,
            artifacts,
            reused: true,
            skipped: Vec::new(),
        });
    }
    let run_id = handle.run.run_id.clone();
    let result = (|| -> Result<RunRecord, RecipeError> {
        let temp_dir = create_temp_dir(context.temp_root.as_deref())?;
        render_recipe_into(recipe, inputs, temp_dir.path())?;
        let files = collect_relative_files(temp_dir.path())?;
        if files.is_empty() {
            return Err(RecipeError::NoArtifacts {
                run_id: run_id.clone(),
            });
        }
        add_artifacts(store, &run_id, &files, context.created_at)?;
        let run = store.finish_run(&run_id, context.finished_at())?;
        Ok(run)
    })();
    match result {
        Ok(run) => {
            let manifest = store.get_manifest(&run.run_id)?;
            let artifacts = manifest.artifacts.clone();
            Ok(RecipeOutcome {
                run,
                manifest,
                artifacts,
                reused: false,
                skipped: Vec::new(),
            })
        }
        Err(error) => {
            let message = context
                .error_message
                .clone()
                .unwrap_or_else(|| error.to_string());
            match store.abort_run(&run_id, &message, context.finished_at()) {
                Ok(()) => Err(RecipeError::ExecutionFailed {
                    run_id,
                    source: Box::new(error),
                }),
                Err(abort) => Err(RecipeError::CleanupFailed {
                    run_id,
                    message,
                    abort: Box::new(abort),
                }),
            }
        }
    }
}

fn execute_legacy_import(
    params: &LegacyImportParams,
    store: &RunStore,
    context: &RecipeExecutionContext,
) -> Result<RecipeOutcome, RecipeError> {
    let report: LegacyImportReport = store.import_legacy_outputs(
        &params.source_dir,
        params.source_label.as_deref(),
        context.created_at,
    )?;
    let manifest = store.get_manifest(&report.run.run_id)?;
    Ok(RecipeOutcome {
        reused: !report.created,
        run: report.run,
        artifacts: report.artifacts,
        manifest,
        skipped: report.skipped,
    })
}

fn create_temp_dir(temp_root: Option<&Path>) -> Result<tempfile::TempDir, RecipeError> {
    let mut builder = TempDirBuilder::new();
    builder.prefix("glue-stats-recipe-");
    let dir = match temp_root {
        Some(root) => {
            fs::create_dir_all(root).map_err(|source| RecipeError::IoAt {
                path: root.to_path_buf(),
                source,
            })?;
            builder
                .tempdir_in(root)
                .map_err(|source| RecipeError::IoAt {
                    path: root.to_path_buf(),
                    source,
                })?
        }
        None => builder.tempdir()?,
    };
    Ok(dir)
}

// --- artifact collection ---------------------------------------------------

fn collect_relative_files(root: &Path) -> Result<Vec<(String, PathBuf)>, RecipeError> {
    fn walk(
        directory: &Path,
        prefix: &str,
        output: &mut Vec<(String, PathBuf)>,
    ) -> Result<(), RecipeError> {
        let entries = fs::read_dir(directory).map_err(|source| RecipeError::IoAt {
            path: directory.to_path_buf(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| RecipeError::IoAt {
                path: directory.to_path_buf(),
                source,
            })?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|source| RecipeError::IoAt {
                path: path.clone(),
                source,
            })?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return Err(RecipeError::params_error(
                    "generated artifact path is not valid UTF-8",
                ));
            };
            let relative = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if metadata.is_dir() {
                walk(&path, &relative, output)?;
            } else if metadata.is_file() {
                output.push((relative, path));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    walk(root, "", &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn add_artifacts(
    store: &RunStore,
    run_id: &str,
    files: &[(String, PathBuf)],
    created_at: DateTime<Utc>,
) -> Result<(), RecipeError> {
    let names: std::collections::BTreeSet<&str> =
        files.iter().map(|(name, _)| name.as_str()).collect();
    for (name, path) in files {
        let kind = classify_artifact_kind(name);
        let mut options = ArtifactOptions::new().kind(kind).visible(true);
        if kind == ArtifactKind::Sidecar {
            if let Some(image) = sidecar_image_candidates(name)
                .into_iter()
                .find(|candidate| names.contains(candidate.as_str()))
            {
                options = options.sidecar_for(image);
            }
        }
        store.add_artifact_file(run_id, name, path, options, created_at)?;
    }
    Ok(())
}

// --- recipe render dispatch ------------------------------------------------

fn render_recipe_into(
    recipe: &Recipe,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    match recipe {
        Recipe::Sa3Plot(params) => render_sa3_plot(params, inputs, out_dir),
        Recipe::Sa3Animate(params) => render_sa3_animate(params, inputs, out_dir),
        Recipe::Sa3Single(params) => render_sa3_single(params, inputs, out_dir),
        Recipe::Sa3All(params) => render_sa3_all(params, inputs, out_dir),
        Recipe::CountryPie(params) => {
            render_country_pie_report(params, inputs, &out_dir.join(DEFAULT_COUNTRY_PIE_FILE))
        }
        Recipe::RolesPie(params) => {
            render_roles_pie_report(params, inputs, &out_dir.join(DEFAULT_ROLES_PIE_FILE))
        }
        Recipe::CountryTimeline(params) => render_country_timeline_report(
            params,
            inputs,
            &out_dir.join(DEFAULT_COUNTRY_TIMELINE_FILE),
        ),
        Recipe::AnimatedPie(params) => {
            render_animated_pie_report(params, inputs, &out_dir.join(DEFAULT_ANIMATED_PIE_FILE))
        }
        Recipe::GroupBridges(params) => {
            render_group_bridges_report(params, inputs, &out_dir.join(DEFAULT_GROUP_BRIDGES_FILE))
        }
        Recipe::OrgLift(params) => {
            render_org_lift_report(params, inputs, &out_dir.join(DEFAULT_ORG_LIFT_FILE))
        }
        Recipe::AttendanceRun(params) => render_attendance_run(params, inputs, out_dir),
        Recipe::Countries(params) => render_countries_suite(params, inputs, out_dir),
        Recipe::ContributionChart(chart) => render_contribution_chart(chart, inputs, out_dir),
        Recipe::ContributionsAll(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_RENDER_ALL_RECIPE, inputs)?;
            render_contribution_render_all(
                CONTRIBUTIONS_RENDER_ALL_RECIPE,
                data.as_ref(),
                inputs,
                &params.to_render(),
                out_dir,
            )
        }
        Recipe::LegacyImport(_) => Err(RecipeError::params_error(
            "legacy.import is executed through RunStore::import_legacy_outputs",
        )),
    }
}

// --- SA3 recipes -----------------------------------------------------------

fn require_sa3<'a>(
    recipe: &str,
    inputs: &RecipeInputs<'a>,
) -> Result<(&'a [MeetingEntry], &'a [TdocWorkbook]), RecipeError> {
    let entries = inputs
        .sa3_entries
        .ok_or_else(|| RecipeError::MissingInput {
            recipe: recipe.to_owned(),
            needed: "SA3 meeting entries",
        })?;
    let workbooks = inputs
        .sa3_workbooks
        .ok_or_else(|| RecipeError::MissingInput {
            recipe: recipe.to_owned(),
            needed: "SA3 workbooks",
        })?;
    Ok((entries, workbooks))
}

impl Sa3AnimateParams {
    fn to_animate_options(&self, out_dir: &Path) -> AnimateOptions {
        AnimateOptions {
            graph: self.graph.clone(),
            variant: self.variant.to_static_variant(),
            source: self.source.clone(),
            from: self.from.clone(),
            to: self.to.clone(),
            last: self.last,
            step: self.step,
            mode: self.mode,
            top: self.top,
            min_value: self.min_value,
            sort: self.sort,
            scale: self.scale.to_analytics(),
            frame_duration: self.frame_duration,
            fps: self.fps,
            hold_last: self.hold_last,
            hold_first: self.hold_first,
            output: Some(out_dir.join(format!("{}_timeline.gif", self.graph))),
            dpi: self.dpi,
            figsize: self.figsize,
            no_loop: self.no_loop,
            no_labels: self.no_labels,
            title: self.title.clone(),
            save_data: self
                .save_data
                .then(|| out_dir.join(format!("{}_frames.csv", self.graph))),
            no_data: self.no_data,
            dry_run: self.dry_run,
        }
    }
}

fn render_sa3_plot(
    params: &Sa3PlotParams,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    let (entries, workbooks) = require_sa3(SA3_PLOT_RECIPE, inputs)?;
    let options = PlotOptions {
        variant: params.variant.to_selection(),
        only: params.only.clone(),
        skip: params.skip.clone(),
        output_dir: out_dir.to_path_buf(),
        dpi: params.dpi,
        figsize: params.figsize,
        source: params.source.clone(),
        top: 15,
        write_data: !params.no_data,
    };
    render_static_charts(entries, workbooks, &options)?;
    Ok(())
}

fn render_sa3_animate(
    params: &Sa3AnimateParams,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    let (entries, workbooks) = require_sa3(SA3_ANIMATE_RECIPE, inputs)?;
    let options = params.to_animate_options(out_dir);
    let output = render_animation(entries, workbooks, &options)?;
    if let Some(info) = output.dry_run {
        let logical_name = format!("{}_timeline.gif", params.graph);
        let mut logical_info = info;
        logical_info.output = PathBuf::from(&logical_name);
        let summary_text = logical_info.format_text();
        let document = serde_json::json!({
            "dry_run": true,
            "graph": logical_info.graph,
            "source": logical_info.source,
            "mode": logical_info.mode.as_str(),
            "meetings_count": logical_info.meetings_count,
            "first_label": logical_info.first_label,
            "last_label": logical_info.last_label,
            "frames": logical_info.frames,
            "frame_duration_s": logical_info.frame_duration_s,
            "hold_last_s": logical_info.hold_last_s,
            "hold_first_s": logical_info.hold_first_s,
            "total_duration_s": logical_info.total_duration_s,
            "output": logical_name,
            "summary": summary_text,
        });
        let mut bytes = serde_json::to_vec_pretty(&document)?;
        bytes.push(b'\n');
        let path = out_dir.join(format!("{}_timeline.dry_run.json", params.graph));
        fs::write(&path, bytes).map_err(|source| RecipeError::IoAt { path, source })?;
    }
    Ok(())
}

fn render_sa3_single(
    params: &Sa3SingleParams,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    let options = SingleOptions {
        output_dir: out_dir.to_path_buf(),
        dpi: params.dpi,
        source: params.source.clone(),
    };
    if let Some(workbook) = inputs.single_workbook {
        let file_path = inputs
            .single_file_path
            .map(PathBuf::from)
            .or_else(|| inputs.single_entry.map(|entry| entry.file.clone()))
            .unwrap_or_else(|| PathBuf::from(&params.meeting));
        render_single_charts(workbook, &file_path, inputs.single_entry, &options)?;
        return Ok(());
    }
    let (entries, workbooks) = require_sa3(SA3_SINGLE_RECIPE, inputs)?;
    let index = entries
        .iter()
        .position(|entry| {
            entry.label == params.meeting
                || entry.file == Path::new(&params.meeting)
                || entry.file.file_name() == Some(std::ffi::OsStr::new(&params.meeting))
        })
        .ok_or_else(|| RecipeError::MissingInput {
            recipe: SA3_SINGLE_RECIPE.to_owned(),
            needed: "single-meeting entry/workbook matching `meeting`",
        })?;
    let workbook = workbooks
        .get(index)
        .ok_or_else(|| RecipeError::MissingInput {
            recipe: SA3_SINGLE_RECIPE.to_owned(),
            needed: "single-meeting workbook matching the selected entry",
        })?;
    render_single_charts(
        workbook,
        &entries[index].file,
        Some(&entries[index]),
        &options,
    )?;
    Ok(())
}

fn render_sa3_all(
    params: &Sa3AllParams,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    let (entries, workbooks) = require_sa3(SA3_ALL_RECIPE, inputs)?;
    render_all_static(entries, workbooks, out_dir)?;
    render_all_animations(entries, workbooks, out_dir)?;
    if !params.skip_countries {
        render_countries_suite(&params.countries, inputs, out_dir)?;
    }
    Ok(())
}

// --- attendance recipes ----------------------------------------------------

impl CountryPieParams {
    fn to_render(&self) -> CountryPieOptions {
        CountryPieOptions {
            version: self.version,
            basis: self.basis.to_analytics(),
            presence: self.presence.to_analytics(),
            weighted: self.weighted,
            period: self.period.clone(),
            top: self.top,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

impl RolesPieParams {
    fn to_render(&self) -> RolesPieOptions {
        RolesPieOptions {
            version: self.version,
            basis: self.basis.to_analytics(),
            presence: self.presence.to_analytics(),
            weighted: self.weighted,
            period: self.period.clone(),
            title_suffix: self.title_suffix.clone(),
            top: self.top,
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

impl CountryTimelineParams {
    fn to_render(&self) -> CountryTimelineOptions {
        CountryTimelineOptions {
            version: self.version,
            basis: self.basis.to_analytics(),
            presence: self.presence.to_analytics(),
            weighted: self.weighted,
            grain: self.grain.to_analytics(),
            top: self.top,
            smooth: self.smooth,
            min_attendees: self.min_attendees,
            period: self.period.clone(),
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

impl AnimatedPieParams {
    fn to_render(&self) -> AnimatedPieOptions {
        AnimatedPieOptions {
            version: self.version,
            basis: self.basis.to_analytics(),
            presence: self.presence.to_analytics(),
            weighted: self.weighted,
            grain: self.grain.to_analytics(),
            top: self.top,
            fps: self.fps,
            period: self.period.clone(),
            dpi: self.dpi,
            figsize: self.figsize,
        }
    }
}

fn require_db<'a>(recipe: &str, inputs: &RecipeInputs<'a>) -> Result<&'a Connection, RecipeError> {
    inputs.db.ok_or_else(|| RecipeError::MissingInput {
        recipe: recipe.to_owned(),
        needed: "SQLite connection",
    })
}

fn render_country_pie_report(
    params: &CountryPieParams,
    inputs: &RecipeInputs<'_>,
    out_path: &Path,
) -> Result<(), RecipeError> {
    let options = params.to_render();
    if let Some(shares) = inputs.country_shares {
        country_pie_with_shares(shares, options, out_path)?;
    } else {
        let db = require_db(ATTENDANCE_COUNTRY_PIE_RECIPE, inputs)?;
        country_pie(db, options, out_path)?;
    }
    Ok(())
}

fn render_roles_pie_report(
    params: &RolesPieParams,
    inputs: &RecipeInputs<'_>,
    out_path: &Path,
) -> Result<(), RecipeError> {
    let options = params.to_render();
    if let (Some(chair), Some(vice)) = (inputs.chair_shares, inputs.vice_chair_shares) {
        roles_pie_with_shares(chair, vice, options, out_path)?;
    } else if inputs.chair_shares.is_some() || inputs.vice_chair_shares.is_some() {
        if inputs.db.is_none() {
            return Err(RecipeError::MissingInput {
                recipe: ATTENDANCE_ROLES_PIE_RECIPE.to_owned(),
                needed: "matching chair and vice-chair shares (or database)",
            });
        }
        let db = require_db(ATTENDANCE_ROLES_PIE_RECIPE, inputs)?;
        roles_pie(db, options, out_path)?;
    } else {
        let db = require_db(ATTENDANCE_ROLES_PIE_RECIPE, inputs)?;
        roles_pie(db, options, out_path)?;
    }
    Ok(())
}

fn render_country_timeline_report(
    params: &CountryTimelineParams,
    inputs: &RecipeInputs<'_>,
    out_path: &Path,
) -> Result<(), RecipeError> {
    let options = params.to_render();
    if let Some(rows) = inputs.country_series_rows {
        country_timeline_with_rows(rows, options, out_path)?;
    } else {
        let db = require_db(ATTENDANCE_COUNTRY_TIMELINE_RECIPE, inputs)?;
        country_timeline(db, options, out_path)?;
    }
    Ok(())
}

fn render_animated_pie_report(
    params: &AnimatedPieParams,
    inputs: &RecipeInputs<'_>,
    out_path: &Path,
) -> Result<(), RecipeError> {
    let options = params.to_render();
    if let Some(rows) = inputs.country_series_rows {
        animated_pie_with_rows(rows, options, out_path)?;
    } else {
        let db = require_db(ATTENDANCE_ANIMATED_PIE_RECIPE, inputs)?;
        animated_pie(db, options, out_path)?;
    }
    Ok(())
}

fn render_group_bridges_report(
    params: &GroupBridgesParams,
    inputs: &RecipeInputs<'_>,
    out_path: &Path,
) -> Result<(), RecipeError> {
    if let Some(rows) = inputs.group_bridge_rows {
        group_bridges_heatmap_from_bridges(rows, out_path, params.max_groups)?;
    } else {
        let db = require_db(ATTENDANCE_GROUP_BRIDGES_RECIPE, inputs)?;
        group_bridges_heatmap(db, out_path, params.max_groups)?;
    }
    Ok(())
}

fn render_org_lift_report(
    params: &OrgLiftParams,
    inputs: &RecipeInputs<'_>,
    out_path: &Path,
) -> Result<(), RecipeError> {
    if let Some(lift) = inputs.org_lift {
        org_lift_heatmap(lift, out_path)?;
    } else {
        let db = require_db(ATTENDANCE_ORG_LIFT_RECIPE, inputs)?;
        let lift = org_lift(db, params.top_n, params.min_co)?;
        org_lift_heatmap(&lift, out_path)?;
    }
    Ok(())
}

fn render_attendance_run(
    params: &AttendanceRunParams,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    let country_pie_params = CountryPieParams {
        version: params.version,
        basis: params.basis,
        presence: params.presence,
        weighted: params.weighted,
        period: params.period.clone(),
        ..CountryPieParams::default()
    };
    let roles_params = RolesPieParams {
        version: params.version,
        basis: params.basis,
        presence: params.presence,
        weighted: params.weighted,
        period: params.period.clone(),
        ..RolesPieParams::default()
    };
    render_country_pie_report(
        &country_pie_params,
        inputs,
        &out_dir.join(DEFAULT_COUNTRY_PIE_FILE),
    )?;
    render_roles_pie_report(&roles_params, inputs, &out_dir.join(DEFAULT_ROLES_PIE_FILE))?;
    Ok(())
}

fn render_countries_suite(
    params: &CountriesParams,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    let country_pie = CountryPieParams {
        version: params.version,
        basis: params.basis,
        presence: params.presence,
        weighted: params.weighted,
        period: params.period.clone(),
        ..CountryPieParams::default()
    };
    render_country_pie_report(
        &country_pie,
        inputs,
        &out_dir.join(DEFAULT_COUNTRY_PIE_FILE),
    )?;

    let roles = RolesPieParams {
        version: params.version,
        basis: params.basis,
        presence: params.presence,
        weighted: params.weighted,
        period: params.period.clone(),
        ..RolesPieParams::default()
    };
    render_roles_pie_report(&roles, inputs, &out_dir.join(DEFAULT_ROLES_PIE_FILE))?;

    let timeline_f2f = CountryTimelineParams {
        version: params.version,
        basis: params.basis,
        presence: PresenceOption::ConfirmedF2f,
        weighted: params.weighted,
        grain: params.grain,
        period: params.period.clone(),
        ..CountryTimelineParams::default()
    };
    render_country_timeline_report(
        &timeline_f2f,
        inputs,
        &out_dir.join("country_attendance_timeline_f2f.png"),
    )?;

    let timeline_remote = CountryTimelineParams {
        presence: PresenceOption::Confirmed,
        ..timeline_f2f.clone()
    };
    render_country_timeline_report(
        &timeline_remote,
        inputs,
        &out_dir.join("country_attendance_timeline_f2f_remote.png"),
    )?;

    let animated_f2f = AnimatedPieParams {
        version: params.version,
        basis: params.basis,
        presence: PresenceOption::ConfirmedF2f,
        weighted: params.weighted,
        grain: params.grain,
        period: params.period.clone(),
        ..AnimatedPieParams::default()
    };
    render_animated_pie_report(
        &animated_f2f,
        inputs,
        &out_dir.join("country_shares_timeline_f2f.gif"),
    )?;

    let animated_remote = AnimatedPieParams {
        presence: PresenceOption::Confirmed,
        ..animated_f2f.clone()
    };
    render_animated_pie_report(
        &animated_remote,
        inputs,
        &out_dir.join("country_shares_timeline_f2f_remote.gif"),
    )?;

    render_group_bridges_report(
        &GroupBridgesParams::default(),
        inputs,
        &out_dir.join(DEFAULT_GROUP_BRIDGES_FILE),
    )?;
    render_org_lift_report(
        &OrgLiftParams::default(),
        inputs,
        &out_dir.join(DEFAULT_ORG_LIFT_FILE),
    )?;

    let data = resolve_contribution_data(ATTENDANCE_COUNTRIES_RECIPE, inputs)?;
    let data = match &params.period {
        Some((start, end)) => Cow::Owned(filter_contribution_data(data.as_ref(), start, end)),
        None => data,
    };
    render_contribution_render_all(
        ATTENDANCE_COUNTRIES_RECIPE,
        data.as_ref(),
        inputs,
        &ContributionsAllParams::default().to_render(),
        out_dir,
    )
}

// --- contribution recipes --------------------------------------------------

fn resolve_contribution_data<'a>(
    recipe: &str,
    inputs: &RecipeInputs<'a>,
) -> Result<Cow<'a, ContributionData>, RecipeError> {
    if let Some(data) = inputs.contribution_data {
        return Ok(Cow::Borrowed(data));
    }
    let (entries, workbooks) = require_sa3(recipe, inputs)?;
    let data = load_contributions_from_workbooks(entries, workbooks)?;
    Ok(Cow::Owned(data))
}

fn resolve_attendance_tables_optional<'a>(
    _recipe: &str,
    data: &ContributionData,
    inputs: &RecipeInputs<'a>,
) -> Result<Option<Cow<'a, AttendanceTables>>, RecipeError> {
    if let Some(tables) = inputs.attendance_tables {
        return Ok(Some(Cow::Borrowed(tables)));
    }
    let Some(db) = inputs.db else {
        return Ok(None);
    };
    let matched = match_attendance_meetings(db, &data.meetings)?;
    if matched.is_empty() {
        return Ok(None);
    }
    let tables = attendance_tables(db, &matched, Presence::ConfirmedF2f)?;
    Ok(Some(Cow::Owned(tables)))
}

fn require_attendance_tables<'a>(
    recipe: &str,
    data: &ContributionData,
    inputs: &RecipeInputs<'a>,
) -> Result<Cow<'a, AttendanceTables>, RecipeError> {
    if let Some(tables) = resolve_attendance_tables_optional(recipe, data, inputs)? {
        return Ok(tables);
    }
    if inputs.db.is_none() && inputs.attendance_tables.is_none() {
        return Err(RecipeError::MissingInput {
            recipe: recipe.to_owned(),
            needed: "attendance tables or database",
        });
    }
    Ok(Cow::Owned(AttendanceTables::default()))
}

fn resolve_cross_group_optional<'a>(
    data: &ContributionData,
    inputs: &RecipeInputs<'a>,
    allow_db: bool,
) -> Result<Option<Cow<'a, [CrossGroupRow]>>, RecipeError> {
    if let Some(rows) = inputs.cross_group {
        return Ok(Some(Cow::Borrowed(rows)));
    }
    if allow_db {
        if let Some(db) = inputs.db {
            let rows = cross_group_footprint_with(&data.parts, db, 20, Presence::ConfirmedF2f)?;
            return Ok(Some(Cow::Owned(rows)));
        }
    }
    Ok(None)
}

type NegativeAllInputs<'a> = (
    Option<Cow<'a, NegativeHostPayload>>,
    Option<Cow<'a, BTreeMap<i32, NegativeHostPayload>>>,
);

fn resolve_negative_all_inputs<'a>(
    inputs: &RecipeInputs<'a>,
) -> Result<NegativeAllInputs<'a>, RecipeError> {
    let has_all = inputs.negative_host_all.is_some();
    let has_year = inputs.negative_host_all_by_year.is_some();
    if has_all && has_year {
        return Ok((
            inputs.negative_host_all.map(Cow::Borrowed),
            inputs.negative_host_all_by_year.map(Cow::Borrowed),
        ));
    }
    let computed = if let Some(db) = inputs.db {
        Some(negative_host_effect_all_groups_with_by_year(db)?)
    } else {
        None
    };
    let overall = if let Some(payload) = inputs.negative_host_all {
        Some(Cow::Borrowed(payload))
    } else {
        computed
            .as_ref()
            .map(|(overall, _)| Cow::Owned(overall.clone()))
    };
    let by_year = if let Some(by_year) = inputs.negative_host_all_by_year {
        Some(Cow::Borrowed(by_year))
    } else {
        computed.map(|(_, by_year)| Cow::Owned(by_year))
    };
    Ok((overall, by_year))
}

fn render_contribution_render_all(
    recipe: &str,
    data: &ContributionData,
    inputs: &RecipeInputs<'_>,
    options: &RenderAllOptions,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    let attendance = resolve_attendance_tables_optional(recipe, data, inputs)?;
    let cross_group = resolve_cross_group_optional(data, inputs, attendance.is_some())?;
    let (negative_all, negative_by_year) = if attendance.is_some() {
        resolve_negative_all_inputs(inputs)?
    } else {
        (None, None)
    };
    let render_inputs = ContributionRenderInputs {
        attendance: attendance.as_deref(),
        cross_group: cross_group.as_deref().filter(|rows| !rows.is_empty()),
        negative_host_all: negative_all.as_deref(),
        negative_host_all_by_year: negative_by_year.as_deref(),
    };
    render_all_with_options(data, &render_inputs, options, out_dir)?;
    Ok(())
}

fn remove_generated_file(path: &Path) -> Result<(), RecipeError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(RecipeError::IoAt {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn render_contribution_chart(
    chart: &ContributionChartRecipe,
    inputs: &RecipeInputs<'_>,
    out_dir: &Path,
) -> Result<(), RecipeError> {
    match chart {
        ContributionChartRecipe::CountryContributions(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            country_contributions(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COUNTRY_CONTRIBUTIONS_FILE),
            )?;
        }
        ContributionChartRecipe::CountryContributionsTimeline(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            country_contributions_gif(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE),
            )?;
        }
        ContributionChartRecipe::CountryLeverage(params)
        | ContributionChartRecipe::CountryLeverageZoom(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            let attendance = require_attendance_tables(CONTRIBUTIONS_CHART_RECIPE, &data, inputs)?;
            let leverage = crate::render::contributions::country_leverage(
                data.as_ref(),
                attendance.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COUNTRY_LEVERAGE_FILE),
            )?;
            let zoom = matches!(chart, ContributionChartRecipe::CountryLeverageZoom(_));
            let (remove_image, remove_sidecar) = if zoom {
                (leverage.image_path, leverage.sidecar_path)
            } else {
                (leverage.zoom_image_path, leverage.zoom_sidecar_path)
            };
            remove_generated_file(&remove_image)?;
            remove_generated_file(&remove_sidecar)?;
        }
        ContributionChartRecipe::CountryOutcomes(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            country_outcomes(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COUNTRY_OUTCOMES_FILE),
            )?;
        }
        ContributionChartRecipe::CompanyOutcomes(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            company_outcomes(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COMPANY_OUTCOMES_FILE),
            )?;
        }
        ContributionChartRecipe::ContributionConcentration(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            let attendance =
                resolve_attendance_tables_optional(CONTRIBUTIONS_CHART_RECIPE, &data, inputs)?;
            concentration_chart(
                data.as_ref(),
                attendance.as_deref(),
                params.to_render(),
                out_dir.join(DEFAULT_CONTRIBUTION_CONCENTRATION_FILE),
            )?;
        }
        ContributionChartRecipe::HostEffect(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            let attendance = require_attendance_tables(CONTRIBUTIONS_CHART_RECIPE, &data, inputs)?;
            host_effect_chart(
                data.as_ref(),
                attendance.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_HOST_EFFECT_FILE),
            )?;
        }
        ContributionChartRecipe::NegativeHostEffect(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            let attendance = require_attendance_tables(CONTRIBUTIONS_CHART_RECIPE, &data, inputs)?;
            negative_host_effect_chart(
                data.as_ref(),
                attendance.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_NEGATIVE_HOST_EFFECT_FILE),
            )?;
        }
        ContributionChartRecipe::NegativeHostEffectAll(params) => {
            if let Some(payload) = inputs.negative_host_all {
                negative_host_effect_all_chart(
                    payload,
                    params.to_render(),
                    out_dir.join(DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE),
                )?;
            } else {
                let db = require_db(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
                let payload = negative_host_effect_all_groups(db, None)?;
                negative_host_effect_all_chart(
                    &payload,
                    params.to_render(),
                    out_dir.join(DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE),
                )?;
            }
        }
        ContributionChartRecipe::NegativeHostEffectAllByYear(_params) => {
            let by_year = if let Some(by_year) = inputs.negative_host_all_by_year {
                Cow::Borrowed(by_year)
            } else {
                let db = require_db(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
                Cow::Owned(negative_host_effect_all_groups_by_year(db)?)
            };
            let paths = negative_host_effect_all_by_year_charts(by_year.as_ref(), out_dir)?;
            if paths.is_empty() {
                return Err(ContributionRenderError::NoData.into());
            }
        }
        ContributionChartRecipe::CompanyEfficiency(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            let attendance = require_attendance_tables(CONTRIBUTIONS_CHART_RECIPE, &data, inputs)?;
            company_efficiency_chart(
                data.as_ref(),
                attendance.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COMPANY_EFFICIENCY_FILE),
            )?;
        }
        ContributionChartRecipe::CountrySpecHeatmap(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            country_spec_heatmap(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COUNTRY_SPEC_HEATMAP_FILE),
            )?;
        }
        ContributionChartRecipe::CompanySpecHeatmap(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            company_spec_heatmap(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COMPANY_SPEC_HEATMAP_FILE),
            )?;
        }
        ContributionChartRecipe::CountryWiHeatmap(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            country_wi_heatmap(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COUNTRY_WI_HEATMAP_FILE),
            )?;
        }
        ContributionChartRecipe::CompanyWiHeatmap(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            company_wi_heatmap(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COMPANY_WI_HEATMAP_FILE),
            )?;
        }
        ContributionChartRecipe::CountryCooperation(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            country_cooperation(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COUNTRY_COOPERATION_FILE),
            )?;
        }
        ContributionChartRecipe::CompanyCooperation(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            company_cooperation(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COMPANY_COOPERATION_FILE),
            )?;
        }
        ContributionChartRecipe::PresenceEffect(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            let attendance = require_attendance_tables(CONTRIBUTIONS_CHART_RECIPE, &data, inputs)?;
            presence_effect_chart(
                data.as_ref(),
                attendance.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_PRESENCE_EFFECT_FILE),
            )?;
        }
        ContributionChartRecipe::ReworkRate(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            rework_chart(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_REWORK_RATE_FILE),
            )?;
        }
        ContributionChartRecipe::CompanyLifecycle(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            lifecycle_chart(
                data.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COMPANY_LIFECYCLE_FILE),
            )?;
        }
        ContributionChartRecipe::CompanyCrossGroup(params) => {
            let data = resolve_contribution_data(CONTRIBUTIONS_CHART_RECIPE, inputs)?;
            let rows = if let Some(rows) = inputs.cross_group {
                Cow::Borrowed(rows)
            } else if let Some(db) = inputs.db {
                Cow::Owned(cross_group_footprint(&data.parts, db)?)
            } else {
                return Err(RecipeError::MissingInput {
                    recipe: CONTRIBUTIONS_CHART_RECIPE.to_owned(),
                    needed: "cross-group rows or database",
                });
            };
            cross_group_chart(
                rows.as_ref(),
                params.to_render(),
                out_dir.join(DEFAULT_COMPANY_CROSS_GROUP_FILE),
            )?;
        }
    }
    Ok(())
}

// --- shared contribution period filtering ----------------------------------

fn filter_contribution_data(data: &ContributionData, start: &str, end: &str) -> ContributionData {
    let kept: std::collections::BTreeSet<&str> = data
        .meetings
        .iter()
        .filter(|meta| {
            meta.date
                .as_deref()
                .is_some_and(|date| date >= start && date <= end)
        })
        .map(|meta| meta.label.as_str())
        .collect();
    let mut filtered = data.clone();
    filtered
        .meetings
        .retain(|meta| kept.contains(meta.label.as_str()));
    filtered
        .parts
        .retain(|part| kept.contains(part.meeting.as_str()));
    filtered
}
