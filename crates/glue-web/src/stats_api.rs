//! Stats internal API: status, recipes, immutable runs/artifacts, visible
//! bundle ZIPs and typed Stats operations.
//!
//! These routes are mounted only on the Stats role's internal router. The Hub
//! reads status/manifests and streams artifacts or bundles through this API
//! over the peer Unix socket; it never touches Stats files directly. Stats has
//! no public router.
//!
//! Artifact streaming resolves the manifest path through the `RunStore` API
//! and `resolve_contained_path` (no traversal, no symlink escapes) and streams
//! the file with `ReaderStream` so large artifacts are not buffered in memory.
//! The streaming endpoint serves any existing artifact of a run (including
//! artifacts marked `visible = false`); visibility only controls what is
//! included in visible bundles and gallery listings.

use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use glue_core::events::Event;
use glue_core::paths::ensure_under;
use glue_stats::fetch::{
    FetchError, MeetingsFetchOptions, ParticipantsFetchOptions, PortalClient, PortalCredentials,
};
use glue_stats::ingest::{IngestOptions, DEFAULT_RESULTS_PER_PAGE};
use glue_stats::operations::{ResolveApplyOptions, ResolveExportOptions, StatsOpsError};
use glue_stats::recipes::{
    ContributionChartKey, Recipe, RecipeError, RecipeExecutionContext, RECIPE_NAMES,
};
use glue_stats::render::contribution_chart_description;
use glue_stats::runs::{ImportSource, RunError, RunManifest, RunOrigin, RunRecord, RunStatus};
use glue_stats::sa3::{description_for, ANIMATION_CHART_KEYS, STATIC_CHART_KEYS};
use glue_stats::{
    resolve_contained_path, ArtifactRecord, BundleRequest, ResolveError, StatsRuntime,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio_util::io::ReaderStream;

use crate::routes::{json_error, OperationsResponse};
use crate::state::AppState;

/// Maximum JSON request body accepted by Stats internal POST endpoints.
const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
/// Maximum runs in one multi-run bundle request.
const MAX_BUNDLE_RUNS: usize = 64;
/// Maximum explicit artifact names requested per run in one bundle.
const MAX_BUNDLE_ARTIFACTS_PER_RUN: usize = 512;
const DEFAULT_RUN_LIMIT: usize = 50;
const MAX_RUN_LIMIT: usize = 200;
const DEFAULT_OPERATION_LIMIT: usize = 50;
const MAX_OPERATION_LIMIT: usize = 200;
const DEFAULT_EVENT_LIMIT: usize = 100;
const MAX_EVENT_LIMIT: usize = 500;
const REQUESTED_BY: &str = "stats-internal-api";

// --- response/request models ------------------------------------------------

/// Paginated run summary returned by `GET /internal/v1/stats/runs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: String,
    pub run_key: String,
    pub recipe: String,
    pub params: Value,
    pub status: RunStatus,
    pub origin: RunOrigin,
    pub source: Option<ImportSource>,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub error: Option<String>,
    pub artifact_count: usize,
    pub visible_artifact_count: usize,
}

impl RunSummary {
    fn from_record(run: RunRecord, artifact_count: usize, visible_artifact_count: usize) -> Self {
        Self {
            run_id: run.run_id,
            run_key: run.run_key,
            recipe: run.recipe,
            params: run.params,
            status: run.status,
            origin: run.origin,
            source: run.source,
            created_at: run.created_at,
            finished_at: run.finished_at,
            error: run.error,
            artifact_count,
            visible_artifact_count,
        }
    }
}

/// Response body for `GET /internal/v1/stats/runs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunsResponse {
    pub runs: Vec<RunSummary>,
    pub count: usize,
    pub total: u64,
    pub limit: usize,
    pub offset: usize,
    pub next_offset: Option<usize>,
}

/// Response body for `GET /internal/v1/stats/runs/{run_id}/artifacts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactsResponse {
    pub run_id: String,
    pub artifacts: Vec<ArtifactRecord>,
    pub count: usize,
}

/// Chart key plus legacy description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartInfo {
    pub key: String,
    pub description: Option<String>,
}

/// Response body for `GET /internal/v1/stats/recipes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeCatalogResponse {
    pub recipe_names: Vec<String>,
    pub contribution_charts: Vec<ChartInfo>,
    pub static_charts: Vec<ChartInfo>,
    pub animation_charts: Vec<ChartInfo>,
}

/// Response body for `GET /internal/v1/stats/events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsEventsResponse {
    pub events: Vec<Event>,
    pub count: usize,
    pub next_after: Option<i64>,
}

/// Response body for `POST /internal/v1/stats/recipes/run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecipeRunResponse {
    pub operation_id: i64,
    pub run_id: String,
    pub run_key: String,
    pub recipe: String,
    pub status: String,
    pub origin: String,
    pub reused: bool,
    pub artifact_count: usize,
    pub artifact_names: Vec<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub manifest: RunManifest,
}

/// Response body for operations returning a typed outcome plus operation id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct FlattenedOutcome<T> {
    operation_id: i64,
    #[serde(flatten)]
    outcome: T,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeRunRequest {
    pub recipe: String,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundlePostRequest {
    pub runs: Vec<BundleRunSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleRunSpec {
    pub run_id: String,
    #[serde(default)]
    pub artifacts: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    pub source_dir: PathBuf,
    #[serde(default, alias = "source_label")]
    pub label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PruneRequest {
    pub keep_latest: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestRequest {
    #[serde(default)]
    pub raw_dir: Option<PathBuf>,
    #[serde(default)]
    pub db_path: Option<PathBuf>,
    #[serde(default)]
    pub results_per_page: Option<usize>,
    #[serde(default)]
    pub decided_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveExportRequest {
    #[serde(default)]
    pub version: Option<i64>,
    #[serde(default)]
    pub min_attendance: Option<i64>,
    #[serde(default)]
    pub out_path: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveApplyRequest {
    #[serde(default)]
    pub version: Option<i64>,
    #[serde(default)]
    pub input_path: Option<PathBuf>,
    #[serde(default)]
    pub overrides_path: Option<PathBuf>,
    #[serde(default)]
    pub now: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchMeetingsRequest {
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchParticipantsRequest {
    #[serde(default)]
    pub include_all: bool,
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RunsQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct LimitQuery {
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct EventsQuery {
    after: Option<i64>,
    limit: Option<usize>,
}

// --- helpers ----------------------------------------------------------------

fn runtime_for(state: &AppState) -> Result<std::sync::Arc<StatsRuntime>, Response> {
    state.stats_runtime().cloned().ok_or_else(|| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_runtime_unavailable",
            "Stats runtime is not available",
        )
    })
}

fn payload_too_large() -> Response {
    json_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("request body exceeds {MAX_JSON_BODY_BYTES} bytes"),
    )
}

fn parse_json_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, Response> {
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(payload_too_large());
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        ));
    }
    serde_json::from_slice::<T>(body).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid JSON body: {error}"),
        )
    })
}

fn parse_optional_json<T>(body: &Bytes) -> Result<T, Response>
where
    T: Default + DeserializeOwned,
{
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(payload_too_large());
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice::<T>(body).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid JSON body: {error}"),
        )
    })
}

fn spawn_error(error: tokio::task::JoinError) -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "stats_task_failed",
        error.to_string(),
    )
}

/// Keeps blocking-task results small: `StatsOpsError` is large, so box it at
/// the `spawn_blocking` boundary.
fn boxed_stats<T>(result: Result<T, StatsOpsError>) -> Result<T, Box<StatsOpsError>> {
    result.map_err(Box::new)
}

fn run_read_error_response(error: RunError) -> Response {
    let message = error.to_string();
    match error {
        RunError::RunNotFound { .. }
        | RunError::ArtifactNotFound { .. }
        | RunError::ArtifactFileMissing { .. }
        | RunError::ManifestMissing { .. }
        | RunError::PathMissing { .. }
        | RunError::InvalidRunId { .. }
        | RunError::InvalidArtifactName { .. }
        | RunError::InvalidPath { .. }
        | RunError::PathEscape { .. }
        | RunError::NotRegularFile { .. } => {
            json_error(StatusCode::NOT_FOUND, "not_found", message)
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_run_query_failed",
            message,
        ),
    }
}

fn run_operation_error_response(error: RunError) -> Response {
    let message = error.to_string();
    match error {
        RunError::RunNotFound { .. }
        | RunError::ArtifactNotFound { .. }
        | RunError::ArtifactFileMissing { .. }
        | RunError::ManifestMissing { .. }
        | RunError::PathMissing { .. }
        | RunError::SourceNotFound { .. } => {
            json_error(StatusCode::NOT_FOUND, "not_found", message)
        }
        RunError::ArtifactNotVisible { .. } => {
            json_error(StatusCode::BAD_REQUEST, "artifact_not_visible", message)
        }
        RunError::InvalidBundleRequest { .. } => {
            json_error(StatusCode::BAD_REQUEST, "invalid_bundle_request", message)
        }
        RunError::InvalidRunId { .. }
        | RunError::InvalidArtifactName { .. }
        | RunError::InvalidPath { .. }
        | RunError::PathEscape { .. }
        | RunError::InvalidRunSpec { .. }
        | RunError::InvalidSidecarFor { .. }
        | RunError::SourceNotDirectory { .. }
        | RunError::NoImportableFiles { .. }
        | RunError::NotRegularFile { .. }
        | RunError::NotDirectory { .. } => {
            json_error(StatusCode::BAD_REQUEST, "invalid_request", message)
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_run_failed",
            message,
        ),
    }
}

fn recipe_error_response(error: RecipeError) -> Response {
    let message = error.to_string();
    match error {
        RecipeError::UnknownRecipe(_) => {
            json_error(StatusCode::BAD_REQUEST, "unknown_recipe", message)
        }
        RecipeError::UnknownChart(_) => {
            json_error(StatusCode::BAD_REQUEST, "unknown_chart", message)
        }
        RecipeError::InvalidOption { .. }
        | RecipeError::InvalidParams(_)
        | RecipeError::Json(_) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_recipe_params", message)
        }
        RecipeError::MissingInput { .. } => {
            json_error(StatusCode::BAD_REQUEST, "missing_input", message)
        }
        RecipeError::Run(error) => run_operation_error_response(error),
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_recipe_failed",
            message,
        ),
    }
}

fn fetch_error_response(error: FetchError) -> Response {
    let message = error.to_string();
    match error {
        FetchError::Credentials(_) => {
            json_error(StatusCode::BAD_REQUEST, "missing_credentials", message)
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_fetch_failed",
            message,
        ),
    }
}

fn resolve_error_response(error: ResolveError) -> Response {
    let message = error.to_string();
    match error {
        ResolveError::UnsupportedVersion { .. }
        | ResolveError::Schema(_)
        | ResolveError::Csv { .. }
        | ResolveError::CsvColumn { .. } => {
            json_error(StatusCode::BAD_REQUEST, "invalid_resolve_request", message)
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_resolve_failed",
            message,
        ),
    }
}

fn stats_error_response(error: StatsOpsError) -> Response {
    let message = error.to_string();
    match error {
        StatsOpsError::Locked {
            resource,
            existing_operation,
        } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "locked",
                "resource": resource,
                "existing_operation": existing_operation,
                "message": message,
            })),
        )
            .into_response(),
        StatsOpsError::InvalidArgument(_) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_argument", message)
        }
        StatsOpsError::MissingInput(_) => {
            json_error(StatusCode::BAD_REQUEST, "missing_input", message)
        }
        StatsOpsError::Recipe(error) => recipe_error_response(*error),
        StatsOpsError::Fetch(error) => fetch_error_response(error),
        StatsOpsError::Run(error) => run_operation_error_response(error),
        StatsOpsError::Resolve(error) => resolve_error_response(error),
        StatsOpsError::Ingest(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_ingest_failed",
            message,
        ),
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stats_operation_failed",
            message,
        ),
    }
}

fn zip_response(bytes: Vec<u8>, filename: &str) -> Response {
    let len = bytes.len();
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    if let Ok(value) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

fn resolve_state_override(
    state_dir: &Path,
    configured: &Path,
    candidate: Option<&Path>,
    field: &str,
) -> Result<PathBuf, Response> {
    let Some(candidate) = candidate else {
        return Ok(configured.to_path_buf());
    };
    if candidate.as_os_str().is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("{field} must not be empty"),
        ));
    }
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        state_dir.join(candidate)
    };
    if resolved == configured {
        return Ok(resolved);
    }
    ensure_under(state_dir, &resolved).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            format!(
                "{field} must stay inside the Stats state directory {}: {error}",
                state_dir.display()
            ),
        )
    })?;
    Ok(resolved)
}

// --- status/recipes ---------------------------------------------------------

async fn stats_status_response(state: AppState) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.status(None)).await {
        Ok(status) => Json(status).into_response(),
        Err(error) => spawn_error(error),
    }
}

/// `GET /internal/v1/stats/status`.
pub(crate) async fn stats_status(State(state): State<AppState>) -> Response {
    stats_status_response(state).await
}

/// `GET /internal/v1/stats/health`.
pub(crate) async fn stats_health(State(state): State<AppState>) -> Response {
    stats_status_response(state).await
}

/// `GET /internal/v1/stats/recipes`.
pub(crate) async fn stats_recipes() -> Json<RecipeCatalogResponse> {
    let contribution_charts = ContributionChartKey::ALL
        .iter()
        .map(|key| ChartInfo {
            key: key.as_str().to_owned(),
            description: contribution_chart_description(key.as_str()).map(str::to_owned),
        })
        .collect();
    let static_charts = STATIC_CHART_KEYS
        .iter()
        .map(|key| ChartInfo {
            key: (*key).to_owned(),
            description: description_for(key).map(str::to_owned),
        })
        .collect();
    let animation_charts = ANIMATION_CHART_KEYS
        .iter()
        .map(|key| ChartInfo {
            key: (*key).to_owned(),
            description: description_for(&format!("{key}_timeline")).map(str::to_owned),
        })
        .collect();
    Json(RecipeCatalogResponse {
        recipe_names: RECIPE_NAMES.iter().map(|name| (*name).to_owned()).collect(),
        contribution_charts,
        static_charts,
        animation_charts,
    })
}

// --- runs/artifacts ---------------------------------------------------------

/// `GET /internal/v1/stats/runs?limit=&offset=`.
pub(crate) async fn stats_runs(
    State(state): State<AppState>,
    Query(query): Query<RunsQuery>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_RUN_LIMIT)
        .clamp(1, MAX_RUN_LIMIT);
    let offset = query.offset.unwrap_or(0);
    let result =
        tokio::task::spawn_blocking(move || -> Result<(Vec<RunSummary>, u64), RunError> {
            let store = runtime.run_store();
            let runs = store.list_runs_page(limit, offset)?;
            let total = store.count_runs()?;
            let mut summaries = Vec::with_capacity(runs.len());
            for run in runs {
                let artifacts = store.list_artifacts(&run.run_id)?;
                let visible = artifacts.iter().filter(|artifact| artifact.visible).count();
                summaries.push(RunSummary::from_record(run, artifacts.len(), visible));
            }
            Ok((summaries, total))
        })
        .await;
    match result {
        Ok(Ok((runs, total))) => {
            let count = runs.len();
            let next_offset = offset
                .checked_add(count)
                .filter(|next| u64::try_from(*next).is_ok_and(|next| next < total));
            Json(RunsResponse {
                runs,
                count,
                total,
                limit,
                offset,
                next_offset,
            })
            .into_response()
        }
        Ok(Err(error)) => run_read_error_response(error),
        Err(error) => spawn_error(error),
    }
}

/// `GET /internal/v1/stats/runs/{run_id}`.
pub(crate) async fn stats_run_manifest(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let result =
        tokio::task::spawn_blocking(move || runtime.run_store().get_manifest(&run_id)).await;
    match result {
        Ok(Ok(manifest)) => Json(manifest).into_response(),
        Ok(Err(error)) => run_read_error_response(error),
        Err(error) => spawn_error(error),
    }
}

/// `GET /internal/v1/stats/runs/{run_id}/artifacts`.
pub(crate) async fn stats_run_artifacts(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let requested_run_id = run_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        runtime
            .run_store()
            .list_artifacts(&requested_run_id)
            .map(|artifacts| (requested_run_id, artifacts))
    })
    .await;
    match result {
        Ok(Ok((run_id, artifacts))) => {
            let count = artifacts.len();
            Json(ArtifactsResponse {
                run_id,
                artifacts,
                count,
            })
            .into_response()
        }
        Ok(Err(error)) => run_read_error_response(error),
        Err(error) => spawn_error(error),
    }
}

/// `GET /internal/v1/stats/runs/{run_id}/artifacts/{*name}`.
///
/// Streams any existing artifact of the run (including non-visible artifacts)
/// without buffering it in memory.
pub(crate) async fn stats_artifact(
    State(state): State<AppState>,
    AxumPath((run_id, name)): AxumPath<(String, String)>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let store = runtime.run_store().clone();
    let run_for_open = run_id.clone();
    let name_for_open = name.clone();
    let opened = tokio::task::spawn_blocking(
        move || -> Result<(std::fs::File, ArtifactRecord), RunError> {
            let run = store.require_run(&run_for_open)?;
            let artifact = store
                .get_artifact(&run_for_open, &name_for_open)?
                .ok_or_else(|| RunError::ArtifactNotFound {
                    run_id: run_for_open.clone(),
                    name: name_for_open.clone(),
                })?;
            let directory = if run.status.is_active() {
                store.staging_dir(&run_for_open)?
            } else {
                store.run_dir(&run_for_open)?
            };
            let path = resolve_contained_path(&directory, &artifact.relative_path, false).map_err(
                |error| match error {
                    RunError::PathMissing { path } => RunError::ArtifactFileMissing {
                        run_id: run_for_open.clone(),
                        name: name_for_open.clone(),
                        path,
                    },
                    other => other,
                },
            )?;
            let file = std::fs::File::open(&path).map_err(|source| {
                if source.kind() == std::io::ErrorKind::NotFound {
                    RunError::ArtifactFileMissing {
                        run_id: run_for_open.clone(),
                        name: name_for_open.clone(),
                        path: path.clone(),
                    }
                } else {
                    RunError::IoAt {
                        path: path.clone(),
                        source,
                    }
                }
            })?;
            let metadata = file.metadata().map_err(|source| RunError::IoAt {
                path: path.clone(),
                source,
            })?;
            if !metadata.is_file() {
                return Err(RunError::NotRegularFile { path });
            }
            Ok((file, artifact))
        },
    )
    .await;
    match opened {
        Ok(Ok((file, artifact))) => {
            let file = tokio::fs::File::from_std(file);
            let stream = ReaderStream::new(file);
            let mut response = Response::new(Body::from_stream(stream));
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            let media_type = HeaderValue::from_str(&artifact.media_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            headers.insert(header::CONTENT_TYPE, media_type);
            if let Ok(value) = HeaderValue::from_str(&artifact.size_bytes.to_string()) {
                headers.insert(header::CONTENT_LENGTH, value);
            }
            response
        }
        Ok(Err(error)) => run_read_error_response(error),
        Err(error) => spawn_error(error),
    }
}

/// `GET /internal/v1/stats/runs/{run_id}/bundle.zip`.
pub(crate) async fn stats_run_bundle(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let run_for_bundle = run_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        runtime
            .run_store()
            .build_visible_bundle_content(&[BundleRequest::run(run_for_bundle)])
    })
    .await;
    match result {
        Ok(Ok(content)) => zip_response(content.bytes, &format!("stats-{run_id}.zip")),
        Ok(Err(error)) => run_operation_error_response(error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/bundle`.
pub(crate) async fn stats_bundle(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: BundlePostRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.runs.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_bundle_request",
            "at least one run is required",
        );
    }
    if request.runs.len() > MAX_BUNDLE_RUNS {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_bundle_request",
            format!("bundle request exceeds {MAX_BUNDLE_RUNS} runs"),
        );
    }
    let mut requests = Vec::with_capacity(request.runs.len());
    for run in request.runs {
        if run
            .artifacts
            .as_ref()
            .is_some_and(|names| names.len() > MAX_BUNDLE_ARTIFACTS_PER_RUN)
        {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_bundle_request",
                format!(
                    "bundle request for run {} exceeds {MAX_BUNDLE_ARTIFACTS_PER_RUN} artifacts",
                    run.run_id
                ),
            );
        }
        requests.push(BundleRequest {
            run_id: run.run_id,
            artifacts: run.artifacts,
        });
    }
    let result = tokio::task::spawn_blocking(move || {
        runtime.run_store().build_visible_bundle_content(&requests)
    })
    .await;
    match result {
        Ok(Ok(content)) => zip_response(content.bytes, "stats-bundle.zip"),
        Ok(Err(error)) => run_operation_error_response(error),
        Err(error) => spawn_error(error),
    }
}

// --- typed operations -------------------------------------------------------

/// `POST /internal/v1/stats/recipes/run`.
pub(crate) async fn stats_recipe_run(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: RecipeRunRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let force = request.force;
    let params = request.params.unwrap_or_else(|| Value::Object(Map::new()));
    let recipe = match Recipe::from_recipe_params(&request.recipe, &params) {
        Ok(recipe) => recipe,
        Err(error) => return recipe_error_response(error),
    };
    let result = tokio::task::spawn_blocking(move || {
        let context =
            RecipeExecutionContext::new(crate::hub::now_utc()).with_force(force);
        boxed_stats(runtime.run_recipe(&recipe, &context, Some(REQUESTED_BY)))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => {
            let operation_id = outcome.operation_id;
            let outcome = outcome.outcome;
            let response = RecipeRunResponse {
                operation_id,
                run_id: outcome.run.run_id.clone(),
                run_key: outcome.run.run_key.clone(),
                recipe: outcome.run.recipe.clone(),
                status: outcome.run.status.as_str().to_owned(),
                origin: outcome.run.origin.as_str().to_owned(),
                reused: outcome.reused,
                artifact_count: outcome.artifacts.len(),
                artifact_names: outcome
                    .artifact_names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                created_at: outcome.run.created_at.clone(),
                finished_at: outcome.run.finished_at.clone(),
                manifest: outcome.manifest,
            };
            Json(response).into_response()
        }
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/import`.
pub(crate) async fn stats_import(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: ImportRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        boxed_stats(runtime.import_legacy(
            &request.source_dir,
            request.label.as_deref(),
            crate::hub::now_utc(),
            Some(REQUESTED_BY),
        ))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Json(FlattenedOutcome {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/prune`.
pub(crate) async fn stats_prune(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: PruneRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        boxed_stats(runtime.prune_runs(request.keep_latest, Some(REQUESTED_BY)))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Json(FlattenedOutcome {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/ingest`.
pub(crate) async fn stats_ingest(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: IngestRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.results_per_page == Some(0) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "results_per_page must be greater than zero",
        );
    }
    let paths = runtime.paths().clone();
    let snapshots_dir = match resolve_state_override(
        &paths.state_dir,
        &paths.snapshots_dir,
        request.raw_dir.as_deref(),
        "raw_dir",
    ) {
        Ok(path) => path,
        Err(response) => return response,
    };
    let database_path = match resolve_state_override(
        &paths.state_dir,
        &paths.database_path,
        request.db_path.as_deref(),
        "db_path",
    ) {
        Ok(path) => path,
        Err(response) => return response,
    };
    let options = IngestOptions {
        results_per_page: request.results_per_page.unwrap_or(DEFAULT_RESULTS_PER_PAGE),
        decided_at: request.decided_at,
    };
    let result = tokio::task::spawn_blocking(move || {
        let runtime =
            if snapshots_dir != paths.snapshots_dir || database_path != paths.database_path {
                let mut overridden = paths.clone();
                overridden.snapshots_dir = snapshots_dir;
                overridden.database_path = database_path;
                boxed_stats(StatsRuntime::from_paths(overridden))?
            } else {
                runtime.as_ref().clone()
            };
        boxed_stats(runtime.ingest(&options, Some(REQUESTED_BY)))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Json(FlattenedOutcome {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/resolve/export`.
pub(crate) async fn stats_resolve_export(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: ResolveExportRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let defaults = ResolveExportOptions::default();
    let options = ResolveExportOptions {
        version: request.version.unwrap_or(defaults.version),
        min_attendance: request.min_attendance.unwrap_or(defaults.min_attendance),
        out_path: request.out_path.or(defaults.out_path),
    };
    let result = tokio::task::spawn_blocking(move || {
        boxed_stats(runtime.export_review(&options, Some(REQUESTED_BY)))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Json(FlattenedOutcome {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/resolve/apply`.
pub(crate) async fn stats_resolve_apply(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: ResolveApplyRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let defaults = ResolveApplyOptions::default();
    let options = ResolveApplyOptions {
        version: request.version.unwrap_or(defaults.version),
        input_path: request.input_path.or(defaults.input_path),
        overrides_path: request.overrides_path.or(defaults.overrides_path),
        now: request.now.or(defaults.now),
    };
    let result = tokio::task::spawn_blocking(move || {
        boxed_stats(runtime.apply_review(&options, Some(REQUESTED_BY)))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Json(FlattenedOutcome {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/fetch/meetings`.
pub(crate) async fn stats_fetch_meetings(State(state): State<AppState>, body: Bytes) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: FetchMeetingsRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let credentials = match PortalCredentials::from_process_env() {
        Ok(credentials) => credentials,
        Err(error) => return fetch_error_response(error),
    };
    let defaults = MeetingsFetchOptions::default();
    let options = MeetingsFetchOptions {
        start: request.start.unwrap_or(defaults.start),
        end: request.end.unwrap_or(defaults.end),
        refresh: request.refresh,
    };
    let result = tokio::task::spawn_blocking(move || {
        let mut client = PortalClient::new(credentials);
        boxed_stats(runtime.fetch_meetings(&mut client, &options, Some(REQUESTED_BY)))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Json(FlattenedOutcome {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `POST /internal/v1/stats/fetch/participants`.
pub(crate) async fn stats_fetch_participants(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let request: FetchParticipantsRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let credentials = match PortalCredentials::from_process_env() {
        Ok(credentials) => credentials,
        Err(error) => return fetch_error_response(error),
    };
    let options = ParticipantsFetchOptions {
        include_all: request.include_all,
        refresh: request.refresh,
    };
    let result = tokio::task::spawn_blocking(move || {
        let mut client = PortalClient::new(credentials);
        boxed_stats(runtime.fetch_participants(&mut client, &options, Some(REQUESTED_BY)))
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Json(FlattenedOutcome {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `GET /internal/v1/stats/operations?limit=`.
pub(crate) async fn stats_operations(
    State(state): State<AppState>,
    Query(query): Query<LimitQuery>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_OPERATION_LIMIT)
        .clamp(1, MAX_OPERATION_LIMIT);
    let result =
        tokio::task::spawn_blocking(move || boxed_stats(runtime.list_operations(limit))).await;
    match result {
        Ok(Ok(operations)) => {
            let count = operations.len();
            Json(OperationsResponse { operations, count }).into_response()
        }
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// `GET /internal/v1/stats/events?after=&limit=`.
pub(crate) async fn stats_events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let after = query.after.unwrap_or(0).max(0);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_EVENT_LIMIT)
        .clamp(1, MAX_EVENT_LIMIT);
    let result =
        tokio::task::spawn_blocking(move || boxed_stats(runtime.list_events_after(after, limit)))
            .await;
    match result {
        Ok(Ok(events)) => {
            let count = events.len();
            let next_after = events.last().map(|event| event.id);
            Json(StatsEventsResponse {
                events,
                count,
                next_after,
            })
            .into_response()
        }
        Ok(Err(error)) => stats_error_response(*error),
        Err(error) => spawn_error(error),
    }
}

/// Internal Stats routes, mounted only on the internal router for role `stats`.
pub(crate) fn stats_internal_routes() -> Router<AppState> {
    Router::new()
        .route("/internal/v1/stats/status", get(stats_status))
        .route("/internal/v1/stats/health", get(stats_health))
        .route("/internal/v1/stats/recipes", get(stats_recipes))
        .route("/internal/v1/stats/recipes/run", post(stats_recipe_run))
        .route("/internal/v1/stats/runs", get(stats_runs))
        .route("/internal/v1/stats/runs/{run_id}", get(stats_run_manifest))
        .route(
            "/internal/v1/stats/runs/{run_id}/artifacts",
            get(stats_run_artifacts),
        )
        .route(
            "/internal/v1/stats/runs/{run_id}/artifacts/{*name}",
            get(stats_artifact),
        )
        .route(
            "/internal/v1/stats/runs/{run_id}/bundle.zip",
            get(stats_run_bundle),
        )
        .route("/internal/v1/stats/bundle", post(stats_bundle))
        .route("/internal/v1/stats/import", post(stats_import))
        .route("/internal/v1/stats/prune", post(stats_prune))
        .route("/internal/v1/stats/ingest", post(stats_ingest))
        .route(
            "/internal/v1/stats/resolve/export",
            post(stats_resolve_export),
        )
        .route(
            "/internal/v1/stats/resolve/apply",
            post(stats_resolve_apply),
        )
        .route(
            "/internal/v1/stats/fetch/meetings",
            post(stats_fetch_meetings),
        )
        .route(
            "/internal/v1/stats/fetch/participants",
            post(stats_fetch_participants),
        )
        .route("/internal/v1/stats/operations", get(stats_operations))
        .route("/internal/v1/stats/events", get(stats_events))
}
