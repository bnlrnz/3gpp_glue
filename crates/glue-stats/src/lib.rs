#![forbid(unsafe_code)]
//! Stats role: portal ingest, resolution, analytics and chart/GIF rendering.
//!
//! The rendering foundation lives in [`render`]; Phase 4 adds the legacy chart
//! classes, recipes and analytics on top of it. The canonical SQLite schema,
//! atomic rebuild helpers, immutable snapshot/fetch-log storage and settings
//! path resolution live in [`schema`], [`db`], [`snapshots`] and [`settings`].

pub mod analytics;
pub mod artifacts;
pub mod control;
pub mod db;
pub mod fetch;
pub mod ingest;
pub mod migrate;
pub mod operations;
pub mod recipes;
pub mod render;
pub mod resolve;
pub mod runs;
pub mod runtime;
pub mod sa3;
pub mod schema;
pub mod settings;
pub mod snapshots;
pub mod status;

pub use artifacts::{
    artifact_media_type, classify_artifact_kind, encode_bundle_zip, resolve_contained_path,
    sidecar_image_candidates, validate_artifact_name, validate_relative_path, validate_run_id,
    ArtifactAddOutcome, ArtifactKind, ArtifactOptions, ArtifactRecord, BundleContent, BundleEntry,
    BundleRequest, BundleSummary, BUNDLE_ENTRY_TIMESTAMP, FILES_DIRNAME, MANIFEST_FILENAME,
    MANIFEST_SCHEMA_VERSION, RUNS_DIRNAME, STAGING_DIRNAME,
};
pub use control::{
    open_task_runner, stats_control_migrations, ControlError, StatsControlStore,
    STATS_CONTROL_MIGRATIONS, STATS_CONTROL_SCHEMA_SQL, STATS_SOURCE,
};
pub use db::{
    backup_path, rebuild_stats_database, restore_stats_backup, validate_stats_database,
    StatsDatabaseValidation, StatsDb, StatsDbError, StatsRebuildOutcome,
};
pub use operations::{
    ResolveApplyOptions, ResolveApplySummary, ResolveExportOptions, ResolveExportSummary,
    StatsOperationOutcome, StatsOpsError, DEFAULT_RESOLVE_VERSION, DEFAULT_REVIEW_MIN_ATTENDANCE,
    MAX_OPERATION_ERROR_CHARS, OP_FETCH_MEETINGS, OP_FETCH_PARTICIPANTS, OP_INGEST,
    OP_LEGACY_IMPORT, OP_PRUNE, OP_RECIPE, OP_RESOLVE_APPLY, OP_RESOLVE_EXPORT,
    RESOLVE_OVERRIDES_FILENAME, RESOLVE_REVIEW_FILENAME,
};
pub use recipes::{
    execute_recipe, execute_recipe_at, execute_recipe_with_db, execute_run_spec,
    execute_run_spec_at, AnimatedPieParams, AnimationScaleOption, AnimationVariant,
    AttendanceCountriesParams, AttendanceRunParams, BasisOption, CompanyEfficiencyParams,
    ConcentrationChartParams, ContributionChartKey, ContributionChartRecipe,
    ContributionsAllParams, CooperationHeatmapParams, CountriesParams, CountryContributionsParams,
    CountryContributionsTimelineParams, CountryLeverageParams, CountryPieParams,
    CountryTimelineParams, CrossGroupChartParams, GrainOption, GroupBridgesParams,
    HostEffectChartParams, LegacyImportParams, LifecycleChartParams, NegativeHostEffectParams,
    OrgLiftParams, OutcomeChartParams, PlotVariant, PortfolioHeatmapParams, PresenceEffectParams,
    PresenceOption, Recipe, RecipeError, RecipeExecutionContext, RecipeInputs, RecipeOutcome,
    ReworkChartParams, RolesPieParams, Sa3AllParams, Sa3AnimateParams, Sa3PlotParams,
    Sa3SingleParams, ATTENDANCE_ANIMATED_PIE_RECIPE, ATTENDANCE_COUNTRIES_RECIPE,
    ATTENDANCE_COUNTRY_PIE_RECIPE, ATTENDANCE_COUNTRY_TIMELINE_RECIPE,
    ATTENDANCE_GROUP_BRIDGES_RECIPE, ATTENDANCE_ORG_LIFT_RECIPE, ATTENDANCE_ROLES_PIE_RECIPE,
    ATTENDANCE_RUN_RECIPE, CONTRIBUTIONS_CHART_RECIPE, CONTRIBUTIONS_RENDER_ALL_RECIPE,
    RECIPE_NAMES, SA3_ALL_RECIPE, SA3_ANIMATE_RECIPE, SA3_PLOT_RECIPE, SA3_SINGLE_RECIPE,
};
pub use render::{
    chart_sidecar_path, load_bundled_font, render_bar_gif, render_static_bar_png, AnimationFrame,
    AnimationOptions, ChartSidecar, ChartSpec, Dimensions, RenderError, RgbColor,
    ANIMATION_DATA_FORMAT, ANIMATION_TIMELINE_KIND, BUNDLED_FONT_BOLD, BUNDLED_FONT_REGULAR,
    DEFAULT_DPI, DEFAULT_FIGSIZE_IN, FONT_FAMILY, STATIC_CHART_KIND, STATIC_DPI,
};
pub use resolve::{
    apply_review, export_review, read_merge_overrides, read_review_decisions, ResolveError,
    Resolver,
};
pub use runs::{
    canonical_json, canonical_json_pretty, ArtifactStreamSummary, ImportSource, LegacyImportReport,
    PruneReport, PrunedRun, RunError, RunHandle, RunManifest, RunOrigin, RunRecord, RunSpec,
    RunStatus, RunStore, SkippedLegacyFile, LEGACY_IMPORT_RECIPE, MAX_ERROR_CHARS,
    MAX_EVENT_TEXT_CHARS, MAX_LEGACY_DEPTH,
};
pub use runtime::{
    bounded_message, StatsRuntime, STATS_DB_RESOURCE, STATS_FETCH_RESOURCE, STATS_RESOLVE_RESOURCE,
    STATS_RUNS_RESOURCE,
};
pub use schema::{
    ensure_stats_schema, has_required_tables, missing_required_tables, stats_migrations,
    table_names, REQUIRED_TABLES, STATS_DB_MIGRATIONS, STATS_SCHEMA_SQL,
};
pub use settings::{
    EnvMap, StatsPaths, StatsSettings, DEFAULT_PERIOD_START, ENV_DATA_DIR, ENV_DB, ENV_RAW_DIR,
};
pub use snapshots::{
    count_fetch_log, count_fetch_log_for_key, fetch_log_for_key, get_latest_snapshot,
    latest_fetch_log, list_fetch_log, list_snapshot_keys, list_snapshot_kinds, record_fetch_log,
    sha256_hex, snapshot_by_sha, snapshot_size_bytes, snapshots_with_sha, store_snapshot,
    FetchLogRecord, SnapshotError, SnapshotRecord, SnapshotStore,
};
pub use status::{
    collect_status, StatsData, StatsHealth, StatsLastFetch, StatsLatestRun, StatsLinks,
    StatsManifest, StatsStatus, STATS_CAPABILITIES, STATS_ROLE, STATS_STATUS_NAME,
};
