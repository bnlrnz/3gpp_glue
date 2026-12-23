//! Specs internal API: locked title-catalog, fetch/sync operations and
//! fetch-status/history/operation reads.
//!
//! These routes are mounted only on the Specs role's internal router. Each
//! request is a bounded JSON object with optional legacy selector/flag fields;
//! catalog responses are the compact update/check summary also emitted by
//! `glue specs catalog --json`, and fetch/sync responses wrap the submitted
//! operation plus the current fetch status. Network fetches use the shared
//! native title-page source and happen only when the selection requests a
//! refresh; check-only requests never fetch or rewrite the catalog.

use std::path::{Component, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use glue_3gpp::{CatalogUpdateSelection, NativeTitleSource, UpdateOutcome};
use glue_core::ops::Operation;
use glue_specs::{
    DocumentsInput, FetchFlagOverrides, FetchHistoryEntry, FetchStatus, SpecsCatalogError,
    SpecsOpsError,
};
use serde::{Deserialize, Serialize};

use crate::routes::{json_error, OperationsResponse};
use crate::state::AppState;

/// Maximum JSON request body accepted by Specs internal POST endpoints.
const MAX_JSON_BODY_BYTES: usize = 64 * 1024;
/// Default history/operation listing limit for internal read endpoints.
const DEFAULT_LIST_LIMIT: usize = 20;
/// Maximum history/operation listing limit for internal read endpoints.
const MAX_LIST_LIMIT: usize = 200;

/// Request body for `POST /internal/v1/specs/catalog/{update,check}`.
///
/// All fields are optional; selectors follow the legacy comma-separated
/// `--series`/`--documents` syntax. The check endpoint always forces
/// `check = true`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogRequest {
    #[serde(default)]
    pub series: Option<String>,
    #[serde(default)]
    pub documents: Option<String>,
    #[serde(default)]
    pub all_series: bool,
    #[serde(default)]
    pub check: bool,
    /// Optional absolute static directory (must not contain `..`). Defaults to
    /// the runtime's configured archive directory.
    #[serde(default)]
    pub static_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct CatalogSummary {
    fetched_series: Vec<String>,
    failed_series: Vec<String>,
    warnings: Vec<String>,
    missing_requested: Vec<String>,
    check_missing: Vec<String>,
    wrote_catalog: bool,
    exit_code: i32,
    error: Option<String>,
    catalog_count: usize,
    catalog_generated_at: Option<String>,
}

impl CatalogSummary {
    fn from_outcome(outcome: &UpdateOutcome) -> Self {
        Self {
            fetched_series: outcome.fetched_series.clone(),
            failed_series: outcome.failed_series.clone(),
            warnings: outcome.warnings.clone(),
            missing_requested: outcome.missing_requested.clone(),
            check_missing: outcome.check_missing.clone(),
            wrote_catalog: outcome.wrote_catalog,
            exit_code: outcome.exit_code,
            error: outcome.error.clone(),
            catalog_count: outcome.catalog.count(),
            catalog_generated_at: outcome.catalog.generated_at.clone(),
        }
    }
}

fn payload_too_large() -> Response {
    json_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("request body exceeds {MAX_JSON_BODY_BYTES} bytes"),
    )
}

fn parse_request<T>(body: &Bytes) -> Result<T, Response>
where
    T: Default + for<'de> Deserialize<'de>,
{
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(payload_too_large());
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(body).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid JSON body: {error}"),
        )
    })
}

fn validate_static_dir(raw: &str) -> Result<PathBuf, Response> {
    if raw.trim().is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "static_dir must not be empty",
        ));
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("static_dir must be an absolute path: {raw}"),
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "static_dir must not contain `..`",
        ));
    }
    Ok(path)
}

fn catalog_result_response(result: Result<UpdateOutcome, SpecsCatalogError>) -> Response {
    match result {
        Ok(outcome) if outcome.exit_code == 2 => {
            let message = outcome.error.clone().unwrap_or_else(|| {
                if outcome.warnings.is_empty() {
                    "invalid catalog selection".to_owned()
                } else {
                    outcome.warnings.join("; ")
                }
            });
            json_error(StatusCode::BAD_REQUEST, "invalid_selection", message)
        }
        Ok(outcome) => Json(CatalogSummary::from_outcome(&outcome)).into_response(),
        Err(SpecsCatalogError::Busy) => json_error(
            StatusCode::CONFLICT,
            "busy",
            SpecsCatalogError::Busy.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_catalog_failed",
            error.to_string(),
        ),
    }
}

async fn catalog_operation(state: AppState, body: Bytes, force_check: bool) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_runtime_unavailable",
            "Specs runtime is not available",
        );
    };
    let request: CatalogRequest = match parse_request(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let static_dir = match request.static_dir.as_deref() {
        Some(raw) => match validate_static_dir(raw) {
            Ok(path) => path,
            Err(response) => return response,
        },
        None => runtime.settings().archive_dir.clone(),
    };
    let check = force_check || request.check;
    let selection = match CatalogUpdateSelection::from_cli(
        request.series.as_deref(),
        request.documents.as_deref(),
        request.all_series,
        check,
        Some(static_dir),
    ) {
        Ok(selection) => selection,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_selection",
                error.to_string(),
            );
        }
    };
    let result = tokio::task::spawn_blocking(move || {
        runtime.update_catalog_with_source(&selection, &NativeTitleSource::new())
    })
    .await;
    match result {
        Ok(result) => catalog_result_response(result),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_task_failed",
            error.to_string(),
        ),
    }
}

/// Documents field for internal fetch/sync requests: comma-separated string
/// or a JSON array of document strings.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum DocumentsValue {
    Text(String),
    List(Vec<String>),
}

impl DocumentsValue {
    fn into_fetch_input(self) -> DocumentsInput {
        match self {
            Self::Text(text) => DocumentsInput::Text(text),
            Self::List(list) => DocumentsInput::List(list),
        }
    }

    fn into_sync_list(self) -> Vec<String> {
        match self {
            Self::Text(text) => text.split(',').map(str::to_owned).collect(),
            Self::List(list) => list,
        }
    }
}

/// Request body for `POST /internal/v1/specs/{fetch,sync}`.
///
/// All fields are optional at the JSON level; fetch requires non-empty
/// `documents`, while sync auto-discovers the archive when omitted. Flag fields
/// are tri-state (`None` keeps the configured default).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloadRequest {
    #[serde(default)]
    pub documents: Option<DocumentsValue>,
    #[serde(default)]
    pub purge: Option<bool>,
    #[serde(default)]
    pub prefer_pdf: Option<bool>,
    #[serde(default)]
    pub force: Option<bool>,
    #[serde(default)]
    pub dry_run: Option<bool>,
}

impl DownloadRequest {
    fn overrides(&self) -> FetchFlagOverrides {
        FetchFlagOverrides {
            purge: self.purge,
            prefer_pdf: self.prefer_pdf,
            force: self.force,
            dry_run: self.dry_run,
        }
    }
}

#[derive(Debug, Serialize)]
struct DownloadResponse {
    operation: Operation,
    status: FetchStatus,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct HistoryResponse {
    history: Vec<FetchHistoryEntry>,
    count: usize,
}

fn list_limit(query: &ListQuery) -> usize {
    query
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT)
}

fn ops_error_response(error: SpecsOpsError, operation_kind: &str) -> Response {
    match error {
        SpecsOpsError::NoDownloaderConfigured => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_downloader",
            error.to_string(),
        ),
        SpecsOpsError::Busy { .. } => json_error(StatusCode::CONFLICT, "busy", error.to_string()),
        SpecsOpsError::InvalidInput(message) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_request", message)
        }
        other => {
            let code = format!("specs_{operation_kind}_failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, &code, other.to_string())
        }
    }
}

async fn specs_download(state: AppState, body: Bytes, sync: bool) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_runtime_unavailable",
            "Specs runtime is not available",
        );
    };
    let request: DownloadRequest = match parse_request(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let overrides = request.overrides();
    let documents = request.documents;
    let operations = runtime.operations();
    let result = if sync {
        let documents = documents.map(DocumentsValue::into_sync_list);
        tokio::task::spawn_blocking(move || {
            let operation = operations.start_sync_with_flags(documents, overrides)?;
            let status = operations.fetch_status();
            Ok::<_, SpecsOpsError>((operation, status))
        })
        .await
    } else {
        let input = match documents {
            Some(documents) => documents.into_fetch_input(),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "documents are required",
                )
            }
        };
        tokio::task::spawn_blocking(move || {
            let operation = operations.start_fetch_with_flags(input, overrides)?;
            let status = operations.fetch_status();
            Ok::<_, SpecsOpsError>((operation, status))
        })
        .await
    };
    match result {
        Ok(Ok((operation, status))) => (
            StatusCode::ACCEPTED,
            Json(DownloadResponse { operation, status }),
        )
            .into_response(),
        Ok(Err(error)) => ops_error_response(error, if sync { "sync" } else { "fetch" }),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_task_failed",
            error.to_string(),
        ),
    }
}

/// `POST /internal/v1/specs/fetch`.
pub(crate) async fn specs_fetch(State(state): State<AppState>, body: Bytes) -> Response {
    specs_download(state, body, false).await
}

/// `POST /internal/v1/specs/sync`.
pub(crate) async fn specs_sync(State(state): State<AppState>, body: Bytes) -> Response {
    specs_download(state, body, true).await
}

/// `GET /internal/v1/specs/fetch/status`.
pub(crate) async fn specs_fetch_status(State(state): State<AppState>) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_runtime_unavailable",
            "Specs runtime is not available",
        );
    };
    let operations = runtime.operations();
    let result = tokio::task::spawn_blocking(move || operations.try_fetch_status()).await;
    match result {
        Ok(Ok(status)) => Json(status).into_response(),
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_fetch_status_failed",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_task_failed",
            error.to_string(),
        ),
    }
}

/// `GET /internal/v1/specs/history?limit=N`.
pub(crate) async fn specs_history(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_runtime_unavailable",
            "Specs runtime is not available",
        );
    };
    let limit = list_limit(&query);
    let operations = runtime.operations();
    let result = tokio::task::spawn_blocking(move || operations.history(limit)).await;
    match result {
        Ok(Ok(history)) => {
            let count = history.len();
            Json(HistoryResponse { history, count }).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_history_failed",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_task_failed",
            error.to_string(),
        ),
    }
}

/// `GET /internal/v1/specs/operations?limit=N`.
pub(crate) async fn specs_operations(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_runtime_unavailable",
            "Specs runtime is not available",
        );
    };
    let limit = list_limit(&query);
    let operations = runtime.operations();
    let result = tokio::task::spawn_blocking(move || operations.list_operations(limit)).await;
    match result {
        Ok(Ok(operations)) => {
            let count = operations.len();
            Json(OperationsResponse { operations, count }).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_operation_query_failed",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_task_failed",
            error.to_string(),
        ),
    }
}

/// `GET /internal/v1/specs/operations/{id}`.
pub(crate) async fn specs_operation_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_runtime_unavailable",
            "Specs runtime is not available",
        );
    };
    let Ok(id) = id.parse::<i64>() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_operation_id",
            "operation id must be an integer",
        );
    };
    let operations = runtime.operations();
    let result = tokio::task::spawn_blocking(move || operations.operation(id)).await;
    match result {
        Ok(Ok(Some(operation))) => Json(operation).into_response(),
        Ok(Ok(None)) => json_error(
            StatusCode::NOT_FOUND,
            "operation_not_found",
            format!("operation {id} not found"),
        ),
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_operation_query_failed",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_task_failed",
            error.to_string(),
        ),
    }
}

/// `POST /internal/v1/specs/catalog/update`.
pub(crate) async fn specs_catalog_update(State(state): State<AppState>, body: Bytes) -> Response {
    catalog_operation(state, body, false).await
}

/// `POST /internal/v1/specs/catalog/check`.
pub(crate) async fn specs_catalog_check(State(state): State<AppState>, body: Bytes) -> Response {
    catalog_operation(state, body, true).await
}

/// Internal Specs catalog/fetch/sync routes, mounted only on the internal
/// router for role `specs`.
pub(crate) fn specs_internal_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/internal/v1/specs/catalog/update",
            post(specs_catalog_update),
        )
        .route(
            "/internal/v1/specs/catalog/check",
            post(specs_catalog_check),
        )
        .route("/internal/v1/specs/fetch", post(specs_fetch))
        .route("/internal/v1/specs/sync", post(specs_sync))
        .route("/internal/v1/specs/fetch/status", get(specs_fetch_status))
        .route("/internal/v1/specs/history", get(specs_history))
        .route("/internal/v1/specs/operations", get(specs_operations))
        .route(
            "/internal/v1/specs/operations/{id}",
            get(specs_operation_by_id),
        )
}
