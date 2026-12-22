//! Stats typed operations, outcomes and errors (P4-17a).
//!
//! Each operation is implemented on [`StatsRuntime`] and persisted as a Stats
//! operation row plus a `"stats"` event (operation kind on success,
//! `<kind>.failed` on failure with a bounded error message). Mutations are
//! serialized through cross-process [`ResourceLock`](glue_core::lock::ResourceLock)
//! resources exposed in [`crate::runtime`].
//!
//! Portal fetch operations take an explicit [`PortalTransport`] so tests and
//! callers inject local fakes; no runtime operation resolves credentials or
//! touches the network unless the caller passes a transport and invokes it.
//! Recipe executions accept a caller-supplied [`RecipeExecutionContext`]
//! timestamp; no clock is read by the runtime for run creation.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::lock::LockError;
use glue_core::ops::OpsError;
use glue_core::paths::ensure_under;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::control::ControlError;
use crate::db::StatsDbError;
use crate::fetch::{
    fetch_meetings_with_connection, fetch_participants_with_connection, FetchError,
    MeetingsFetchOptions, MeetingsFetchReport, ParticipantsFetchOptions, ParticipantsFetchReport,
    PortalTransport,
};
use crate::ingest::{ingest_raw_dir, IngestError, IngestOptions, IngestOutcome};
use crate::recipes::{
    execute_recipe as execute_recipe_impl, ContributionChartRecipe, Recipe, RecipeError,
    RecipeExecutionContext, RecipeInputs, RecipeOutcome,
};
use crate::resolve::{apply_review, export_review, ResolveError, Resolver};
use crate::runs::{LegacyImportReport, PruneReport};
use crate::runtime::{
    StatsRuntime, STATS_DB_RESOURCE, STATS_FETCH_RESOURCE, STATS_RESOLVE_RESOURCE,
    STATS_RUNS_RESOURCE,
};
use crate::sa3::{load_meetings, read_registry, MeetingEntry, Sa3Error, TdocWorkbook};
use crate::schema::missing_required_tables;
use crate::snapshots::{SnapshotError, SnapshotStore};

/// Operation/event kind for portal meeting fetches.
pub const OP_FETCH_MEETINGS: &str = "stats.fetch.meetings";
/// Operation/event kind for portal participant fetches.
pub const OP_FETCH_PARTICIPANTS: &str = "stats.fetch.participants";
/// Operation/event kind for raw snapshot ingestion.
pub const OP_INGEST: &str = "stats.ingest";
/// Operation/event kind for resolution review CSV export.
pub const OP_RESOLVE_EXPORT: &str = "stats.resolve.export";
/// Operation/event kind for resolution review CSV apply.
pub const OP_RESOLVE_APPLY: &str = "stats.resolve.apply";
/// Operation/event kind for recipe executions.
pub const OP_RECIPE: &str = "stats.recipe";
/// Operation/event kind for legacy output imports.
pub const OP_LEGACY_IMPORT: &str = "stats.legacy_import";
/// Operation/event kind for run pruning.
pub const OP_PRUNE: &str = "stats.prune";

/// Default review workflow ownership version.
pub const DEFAULT_RESOLVE_VERSION: i64 = 1;
/// Default minimum attendance for exported review rows.
pub const DEFAULT_REVIEW_MIN_ATTENDANCE: i64 = 1;
/// Review CSV filename under `<state_dir>/resolution`.
pub const RESOLVE_REVIEW_FILENAME: &str = "review.csv";
/// Review overrides CSV filename under `<state_dir>/resolution`.
pub const RESOLVE_OVERRIDES_FILENAME: &str = "overrides.csv";
/// Maximum characters retained in operation error rows/events.
pub const MAX_OPERATION_ERROR_CHARS: usize = 2048;

/// Typed errors from Stats runtime operations.
#[derive(Debug, Error)]
pub enum StatsOpsError {
    #[error("Stats runtime configuration error: {0}")]
    Config(String),

    #[error(
        "Stats resource `{resource}` is locked by another operation{}",
        .existing_operation.map(|id| format!(" (operation {id})")).unwrap_or_default()
    )]
    Locked {
        resource: String,
        existing_operation: Option<i64>,
    },

    #[error(transparent)]
    Lock(#[from] LockError),

    #[error(transparent)]
    Control(#[from] ControlError),

    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error(transparent)]
    Events(#[from] glue_core::events::EventsError),

    #[error(transparent)]
    Db(#[from] StatsDbError),

    #[error(transparent)]
    CoreDb(#[from] glue_core::db::DbError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Run(#[from] crate::runs::RunError),

    #[error(transparent)]
    Recipe(Box<RecipeError>),

    #[error(transparent)]
    Ingest(#[from] IngestError),

    #[error(transparent)]
    Fetch(#[from] FetchError),

    #[error(transparent)]
    Snapshot(#[from] SnapshotError),

    #[error(transparent)]
    Resolve(#[from] ResolveError),

    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("missing input for Stats operation: {0}")]
    MissingInput(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("Stats operation panicked: {0}")]
    Panicked(String),
}

impl From<RecipeError> for StatsOpsError {
    fn from(error: RecipeError) -> Self {
        Self::Recipe(Box::new(error))
    }
}

/// Result of a typed Stats operation together with its persisted operation id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsOperationOutcome<T> {
    /// Control-database operation row id.
    pub operation_id: i64,
    /// Typed operation outcome.
    pub outcome: T,
}

/// Options for resolution review CSV export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveExportOptions {
    /// Ownership version to export (`default 1`).
    pub version: i64,
    /// Minimum attendance filter (`default 1`).
    pub min_attendance: i64,
    /// Output CSV path, default `<state_dir>/resolution/review.csv`.
    /// Relative paths are resolved under `state_dir`; all paths must stay
    /// inside the Stats state directory.
    pub out_path: Option<PathBuf>,
}

impl Default for ResolveExportOptions {
    fn default() -> Self {
        Self {
            version: DEFAULT_RESOLVE_VERSION,
            min_attendance: DEFAULT_REVIEW_MIN_ATTENDANCE,
            out_path: None,
        }
    }
}

/// Options for applying resolution review decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveApplyOptions {
    /// Ownership version to update (`default 1`).
    pub version: i64,
    /// Input review CSV path, default `<state_dir>/resolution/review.csv`.
    pub input_path: Option<PathBuf>,
    /// Overrides CSV path, default `<state_dir>/resolution/overrides.csv`.
    pub overrides_path: Option<PathBuf>,
    /// Injected decision timestamp (`None` uses the workflow's current time).
    pub now: Option<DateTime<Utc>>,
}

impl Default for ResolveApplyOptions {
    fn default() -> Self {
        Self {
            version: DEFAULT_RESOLVE_VERSION,
            input_path: None,
            overrides_path: None,
            now: None,
        }
    }
}

/// Summary of a resolution review export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveExportSummary {
    pub path: PathBuf,
    pub version: i64,
    pub min_attendance: i64,
    pub rows: usize,
}

/// Summary of a resolution review apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveApplySummary {
    pub input_path: PathBuf,
    pub overrides_path: PathBuf,
    pub version: i64,
    pub decisions: usize,
}

struct DynTransport<'a>(&'a mut dyn PortalTransport);

impl PortalTransport for DynTransport<'_> {
    fn login(&mut self) -> Result<(), FetchError> {
        self.0.login()
    }

    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, FetchError> {
        self.0.post_json(url, body)
    }
}

impl StatsRuntime {
    /// Fetches and merges the portal meeting list into immutable raw snapshots.
    ///
    /// The caller supplies the transport; the runtime logs it in once before
    /// fetching and persists snapshots/fetch-log rows through the canonical
    /// database. No credentials are read or recorded.
    pub fn fetch_meetings(
        &self,
        transport: &mut dyn PortalTransport,
        options: &MeetingsFetchOptions,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<MeetingsFetchReport>, StatsOpsError> {
        let params = json!({ "options": options });
        self.run_operation(
            OP_FETCH_MEETINGS,
            STATS_FETCH_RESOURCE,
            &[STATS_DB_RESOURCE, STATS_FETCH_RESOURCE],
            &params,
            requested_by,
            || {
                let paths = self.paths();
                let store = SnapshotStore::open(&paths.database_path)?;
                let conn = store.connect_writable()?;
                let mut adapter = DynTransport(transport);
                adapter.login()?;
                let report = fetch_meetings_with_connection(
                    &mut adapter,
                    &conn,
                    &paths.snapshots_dir,
                    options,
                )?;
                let summary = json!({
                    "path": report.path,
                    "pages": report.pages,
                    "fetched": report.fetched,
                    "existing": report.existing,
                    "entries": report.entries,
                    "merged": report.merged,
                    "skipped": report.skipped,
                    "truncated": report.truncated,
                    "snapshot_id": report.snapshot_id,
                    "snapshot_deduplicated": report.snapshot_deduplicated,
                    "fetch_log_id": report.fetch_log_id,
                });
                Ok((report, summary))
            },
        )
    }

    /// Fetches participant lists for wanted meetings and persists immutable
    /// snapshots/fetch-log rows. Existing `part_<id>.json` files are skipped
    /// unless `options.refresh` is true.
    pub fn fetch_participants(
        &self,
        transport: &mut dyn PortalTransport,
        options: &ParticipantsFetchOptions,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<ParticipantsFetchReport>, StatsOpsError> {
        let params = json!({ "options": options });
        self.run_operation(
            OP_FETCH_PARTICIPANTS,
            STATS_FETCH_RESOURCE,
            &[STATS_DB_RESOURCE, STATS_FETCH_RESOURCE],
            &params,
            requested_by,
            || {
                let paths = self.paths();
                let store = SnapshotStore::open(&paths.database_path)?;
                let conn = store.connect_writable()?;
                let mut adapter = DynTransport(transport);
                adapter.login()?;
                let report = fetch_participants_with_connection(
                    &mut adapter,
                    &conn,
                    &paths.snapshots_dir,
                    options,
                )?;
                let summary = json!({
                    "written": report.written,
                    "skipped": report.skipped,
                    "truncated": report.truncated,
                    "pages": report.pages,
                    "snapshots_written": report.snapshots_written,
                    "snapshots_deduplicated": report.snapshots_deduplicated,
                    "fetch_log_entries": report.fetch_log_entries,
                });
                Ok((report, summary))
            },
        )
    }

    /// Ingests raw portal snapshots into the canonical Stats database using the
    /// atomic rebuild/validate helpers.
    pub fn ingest(
        &self,
        options: &IngestOptions,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<IngestOutcome>, StatsOpsError> {
        let params = json!({ "options": options });
        self.run_operation(
            OP_INGEST,
            STATS_DB_RESOURCE,
            &[STATS_DB_RESOURCE],
            &params,
            requested_by,
            || {
                let paths = self.paths();
                let overrides = paths.resolution_dir.join(RESOLVE_OVERRIDES_FILENAME);
                let resolver = Resolver::new(Some(&overrides))?;
                let outcome = ingest_raw_dir(
                    &paths.database_path,
                    &paths.snapshots_dir,
                    &resolver,
                    options,
                )?;
                let summary = json!({
                    "database_path": paths.database_path,
                    "meetings": outcome.meetings,
                    "persons": outcome.persons,
                    "orgs": outcome.orgs,
                    "aliases": outcome.aliases,
                    "ownership_rows": outcome.ownership_rows,
                    "attendance": outcome.attendance,
                    "cancelled": outcome.cancelled,
                    "truncated": outcome.truncated,
                    "skipped_parts": outcome.skipped_parts,
                    "skipped_meetings": outcome.skipped_meetings,
                    "resolved": outcome.resolved,
                    "unresolved": outcome.unresolved,
                    "warning_count": outcome.warnings.len(),
                });
                Ok((outcome, summary))
            },
        )
    }

    /// Exports unresolved organisations to a review CSV under the Stats state
    /// directory.
    pub fn export_review(
        &self,
        options: &ResolveExportOptions,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<ResolveExportSummary>, StatsOpsError> {
        let params = json!({
            "version": options.version,
            "min_attendance": options.min_attendance,
            "out_path": options.out_path,
        });
        self.run_operation(
            OP_RESOLVE_EXPORT,
            STATS_RESOLVE_RESOURCE,
            &[STATS_DB_RESOURCE, STATS_RESOLVE_RESOURCE],
            &params,
            requested_by,
            || {
                let paths = self.paths();
                let default_path = paths.resolution_dir.join(RESOLVE_REVIEW_FILENAME);
                let out_path = resolve_state_path(
                    &paths.state_dir,
                    options.out_path.as_deref(),
                    &default_path,
                )?;
                let conn = open_database_read_only(&paths.database_path)?;
                let rows =
                    export_review(&conn, &out_path, options.version, options.min_attendance)?;
                let summary = json!({
                    "path": out_path,
                    "version": options.version,
                    "min_attendance": options.min_attendance,
                    "rows": rows,
                });
                Ok((
                    ResolveExportSummary {
                        path: out_path,
                        version: options.version,
                        min_attendance: options.min_attendance,
                        rows,
                    },
                    summary,
                ))
            },
        )
    }

    /// Applies review decisions from a CSV into overrides and re-resolves
    /// ownership rows in the canonical database.
    pub fn apply_review(
        &self,
        options: &ResolveApplyOptions,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<ResolveApplySummary>, StatsOpsError> {
        let params = json!({
            "version": options.version,
            "input_path": options.input_path,
            "overrides_path": options.overrides_path,
            "now": options.now,
        });
        self.run_operation(
            OP_RESOLVE_APPLY,
            STATS_RESOLVE_RESOURCE,
            &[STATS_DB_RESOURCE, STATS_RESOLVE_RESOURCE],
            &params,
            requested_by,
            || {
                let paths = self.paths();
                let default_input = paths.resolution_dir.join(RESOLVE_REVIEW_FILENAME);
                let default_overrides = paths.resolution_dir.join(RESOLVE_OVERRIDES_FILENAME);
                let input_path = resolve_state_path(
                    &paths.state_dir,
                    options.input_path.as_deref(),
                    &default_input,
                )?;
                let overrides_path = resolve_state_path(
                    &paths.state_dir,
                    options.overrides_path.as_deref(),
                    &default_overrides,
                )?;
                let conn = open_database_writable(&paths.database_path)?;
                let decisions = apply_review(
                    &conn,
                    &input_path,
                    &overrides_path,
                    options.version,
                    options.now,
                )?;
                let summary = json!({
                    "input_path": input_path,
                    "overrides_path": overrides_path,
                    "version": options.version,
                    "decisions": decisions,
                });
                Ok((
                    ResolveApplySummary {
                        input_path,
                        overrides_path,
                        version: options.version,
                        decisions,
                    },
                    summary,
                ))
            },
        )
    }

    /// Executes a typed recipe against the runtime's database, SA3
    /// registry/workbooks and run store, using the caller-supplied execution
    /// context timestamp.
    pub fn run_recipe(
        &self,
        recipe: &Recipe,
        context: &RecipeExecutionContext,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<RecipeOutcome>, StatsOpsError> {
        let params = serde_json::to_value(recipe)?;
        self.run_operation(
            OP_RECIPE,
            STATS_RUNS_RESOURCE,
            &[STATS_RUNS_RESOURCE],
            &params,
            requested_by,
            || {
                let normalized = recipe.normalized()?;
                let loaded = self.load_recipe_inputs(&normalized)?;
                let inputs = loaded.inputs();
                let outcome = execute_recipe_impl(&normalized, &inputs, self.run_store(), context)?;
                let manifest_path = self.run_store().manifest_path(&outcome.run.run_id)?;
                let summary = json!({
                    "run_id": outcome.run.run_id,
                    "run_key": outcome.run.run_key,
                    "recipe": outcome.run.recipe,
                    "status": outcome.run.status.as_str(),
                    "origin": outcome.run.origin.as_str(),
                    "reused": outcome.reused,
                    "artifact_count": outcome.artifacts.len(),
                    "artifact_names": outcome.artifact_names(),
                    "created_at": outcome.run.created_at,
                    "finished_at": outcome.run.finished_at,
                    "manifest_path": manifest_path,
                    "skipped_count": outcome.skipped.len(),
                });
                Ok((outcome, summary))
            },
        )
    }

    /// Convenience wrapper around [`StatsRuntime::run_recipe`] with a single
    /// injected timestamp.
    pub fn run_recipe_at(
        &self,
        recipe: &Recipe,
        created_at: DateTime<Utc>,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<RecipeOutcome>, StatsOpsError> {
        self.run_recipe(
            recipe,
            &RecipeExecutionContext::new(created_at),
            requested_by,
        )
    }

    /// Imports an existing legacy output directory as an immutable run.
    pub fn import_legacy(
        &self,
        source_dir: impl AsRef<Path>,
        source_label: Option<&str>,
        created_at: DateTime<Utc>,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<LegacyImportReport>, StatsOpsError> {
        let source = source_dir.as_ref().to_path_buf();
        let params = json!({
            "source_dir": source,
            "source_label": source_label,
            "created_at": created_at,
        });
        self.run_operation(
            OP_LEGACY_IMPORT,
            STATS_RUNS_RESOURCE,
            &[STATS_RUNS_RESOURCE],
            &params,
            requested_by,
            || {
                let report =
                    self.run_store()
                        .import_legacy_outputs(&source, source_label, created_at)?;
                let summary = json!({
                    "run_id": report.run.run_id,
                    "run_key": report.run.run_key,
                    "recipe": report.run.recipe,
                    "status": report.run.status.as_str(),
                    "created": report.created,
                    "source_label": report.source_label,
                    "source_dir": report.source_dir,
                    "content_sha256": report.content_sha256,
                    "artifact_count": report.artifacts.len(),
                    "artifact_bytes": report.artifact_bytes,
                    "skipped_count": report.skipped.len(),
                });
                Ok((report, summary))
            },
        )
    }

    /// Prunes terminal runs beyond the newest `keep_latest` entries.
    pub fn prune_runs(
        &self,
        keep_latest: usize,
        requested_by: Option<&str>,
    ) -> Result<StatsOperationOutcome<PruneReport>, StatsOpsError> {
        let params = json!({ "keep_latest": keep_latest });
        self.run_operation(
            OP_PRUNE,
            STATS_RUNS_RESOURCE,
            &[STATS_RUNS_RESOURCE],
            &params,
            requested_by,
            || {
                let report = self.run_store().prune_runs(keep_latest)?;
                let removed_ids: Vec<&str> = report
                    .removed
                    .iter()
                    .map(|run| run.run_id.as_str())
                    .collect();
                let summary = json!({
                    "keep_latest": report.keep_latest,
                    "removed_count": report.removed.len(),
                    "removed_ids": removed_ids,
                    "kept": report.kept,
                    "skipped_running": report.skipped_running,
                });
                Ok((report, summary))
            },
        )
    }

    fn load_recipe_inputs(&self, recipe: &Recipe) -> Result<RecipeRuntimeInputs, StatsOpsError> {
        let (needs_sa3, db_need) = recipe_data_needs(recipe);
        let paths = self.paths();

        let (entries, workbooks) = if needs_sa3 {
            let entries = read_registry(&paths.workbooks_dir, Some(&paths.registry_path))?;
            if entries.is_empty() {
                return Err(StatsOpsError::MissingInput(format!(
                    "recipe `{}` requires SA3 meeting entries from {} or {}",
                    recipe.recipe_name(),
                    paths.registry_path.display(),
                    paths.workbooks_dir.display()
                )));
            }
            let loaded = load_meetings(&entries, &paths.workbooks_dir)?;
            let workbooks: Vec<TdocWorkbook> =
                loaded.into_iter().map(|meeting| meeting.workbook).collect();
            (Some(entries), Some(workbooks))
        } else {
            (None, None)
        };

        let db = match db_need {
            DbNeed::None => None,
            DbNeed::Required => {
                if !paths.database_path.exists() {
                    return Err(StatsOpsError::MissingInput(format!(
                        "recipe `{}` requires canonical Stats database {}",
                        recipe.recipe_name(),
                        paths.database_path.display()
                    )));
                }
                Some(open_recipe_database(
                    &paths.database_path,
                    recipe.recipe_name(),
                )?)
            }
            DbNeed::Optional => {
                if paths.database_path.exists() {
                    Some(open_recipe_database(
                        &paths.database_path,
                        recipe.recipe_name(),
                    )?)
                } else {
                    None
                }
            }
        };

        Ok(RecipeRuntimeInputs {
            entries,
            workbooks,
            db,
        })
    }
}

struct RecipeRuntimeInputs {
    entries: Option<Vec<MeetingEntry>>,
    workbooks: Option<Vec<TdocWorkbook>>,
    db: Option<Connection>,
}

impl RecipeRuntimeInputs {
    fn inputs(&self) -> RecipeInputs<'_> {
        let mut inputs = RecipeInputs::new();
        if let (Some(entries), Some(workbooks)) = (&self.entries, &self.workbooks) {
            inputs = inputs.with_sa3(entries, workbooks);
        }
        if let Some(db) = &self.db {
            inputs = inputs.with_db(db);
        }
        inputs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DbNeed {
    None,
    Optional,
    Required,
}

fn recipe_data_needs(recipe: &Recipe) -> (bool, DbNeed) {
    match recipe {
        Recipe::Sa3Plot(_) | Recipe::Sa3Animate(_) | Recipe::Sa3Single(_) => (true, DbNeed::None),
        Recipe::Sa3All(params) => (
            true,
            if params.skip_countries {
                DbNeed::None
            } else {
                DbNeed::Required
            },
        ),
        Recipe::CountryPie(_)
        | Recipe::RolesPie(_)
        | Recipe::CountryTimeline(_)
        | Recipe::AnimatedPie(_)
        | Recipe::GroupBridges(_)
        | Recipe::OrgLift(_)
        | Recipe::AttendanceRun(_) => (false, DbNeed::Required),
        Recipe::Countries(_) => (true, DbNeed::Required),
        Recipe::ContributionChart(chart) => match chart {
            ContributionChartRecipe::NegativeHostEffectAll(_)
            | ContributionChartRecipe::NegativeHostEffectAllByYear(_) => (false, DbNeed::Required),
            ContributionChartRecipe::CountryLeverage(_)
            | ContributionChartRecipe::CountryLeverageZoom(_)
            | ContributionChartRecipe::HostEffect(_)
            | ContributionChartRecipe::NegativeHostEffect(_)
            | ContributionChartRecipe::CompanyEfficiency(_)
            | ContributionChartRecipe::PresenceEffect(_)
            | ContributionChartRecipe::CompanyCrossGroup(_) => (true, DbNeed::Required),
            ContributionChartRecipe::ContributionConcentration(_) => (true, DbNeed::Optional),
            _ => (true, DbNeed::None),
        },
        Recipe::ContributionsAll(_) => (true, DbNeed::Optional),
        Recipe::LegacyImport(_) => (false, DbNeed::None),
    }
}

fn resolve_state_path(
    state_dir: &Path,
    candidate: Option<&Path>,
    default_path: &Path,
) -> Result<PathBuf, StatsOpsError> {
    let path = match candidate {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => state_dir.join(path),
        None => default_path.to_path_buf(),
    };
    ensure_under(state_dir, &path).map_err(|error| {
        StatsOpsError::InvalidArgument(format!(
            "path {} must be inside Stats state directory {}: {error}",
            path.display(),
            state_dir.display()
        ))
    })
}

fn open_database_read_only(path: &Path) -> Result<Connection, StatsOpsError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(StatsOpsError::Db(StatsDbError::NotRegularFile {
                path: path.to_path_buf(),
            }));
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(StatsOpsError::Db(StatsDbError::MissingDatabase {
                path: path.to_path_buf(),
            }));
        }
        Err(source) => {
            return Err(StatsOpsError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    glue_core::db::open_read_only(path).map_err(|error| {
        StatsOpsError::Db(StatsDbError::Unreadable {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
    })
}

fn open_database_writable(path: &Path) -> Result<Connection, StatsOpsError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(StatsOpsError::Db(StatsDbError::NotRegularFile {
                path: path.to_path_buf(),
            }));
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(StatsOpsError::Db(StatsDbError::MissingDatabase {
                path: path.to_path_buf(),
            }));
        }
        Err(source) => {
            return Err(StatsOpsError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    Ok(glue_core::db::open(path)?)
}

fn open_recipe_database(path: &Path, recipe: &str) -> Result<Connection, StatsOpsError> {
    let conn = open_database_read_only(path)?;
    let missing = missing_required_tables(&conn)?;
    if !missing.is_empty() {
        return Err(StatsOpsError::MissingInput(format!(
            "recipe `{recipe}` requires canonical Stats tables; missing: {}",
            missing.join(", ")
        )));
    }
    Ok(conn)
}
