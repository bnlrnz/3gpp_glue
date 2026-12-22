//! Typed SA3 public `/api/v1` routes, internal `/internal/v1/sa3/...` API and
//! deterministic OpenAPI 3.0.3 document.
//!
//! Public routes are mounted only on the SA3 public router; the internal API
//! is mounted only on the SA3 internal router. All domain work goes through
//! [`Sa3Runtime`] read models and typed operations: this module never opens
//! SA3 state files directly and never contacts the network itself.
//!
//! Public reads and read-only computations (`/status`, `/health`, `/meetings`,
//! `/indexes`, cached `/index`, `/filter_options`, `/filter`, `/tdocs`,
//! `/table` without `save`, `/search`, `/tdocs/{id}`, `/operations`, `/events`
//! and `/openapi.json`) stay open. Public mutations relay a persisted operation
//! (`POST /meetings/refresh`, `GET /meetings?refresh=true`, index load/upload/
//! remove, table `save=true`, document downloads and `GET /meetings/{meeting}/
//! index` deletion) require an authenticated operator session plus CSRF via
//! `X-CSRF-Token`, JSON `_csrf` or query `_csrf` as documented per route.
//!
//! Every error response uses the typed `{ "error": code, "message": ... }`
//! shape with bounded messages and no tracebacks. Internal routes require no
//! auth/CSRF (the Unix socket boundary supplies isolation) and never serve
//! HTML or legacy public routes.

use std::sync::{Arc, OnceLock};

use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset, Utc};
use glue_core::events::Event;
use glue_sa3::downloads::DownloadsError;
use glue_sa3::filter::{FilterOptions, FilterPath};
use glue_sa3::index_cache::IndexCacheError;
use glue_sa3::meetings::MeetingsError;
use glue_sa3::{
    bounded_message, scan_manifests, DocumentDownloadRequest, DownloadPlan, DownloadSummary,
    FetchRequest, IndexLoadOutcome, IndexManifest, IndexOperationOutcome, IndexSource,
    RefreshMeetingsOutcome, Sa3Error, Sa3Meeting, Sa3OpsError, Sa3Runtime, Sa3Tdoc, Sa3TypedStatus,
    SavedTableOutcome, SearchRequest, SortColumn, TableContext, TableError, TableRequest,
    TableSelection,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::routes::OperationsResponse;
use crate::state::AppState;

/// Maximum JSON request body accepted by typed SA3 POST endpoints.
const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
/// Maximum raw workbook upload body accepted by the manual upload route.
const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Default/newest-first meeting list limit for `GET /api/v1/meetings`.
const DEFAULT_MEETINGS_LIMIT: usize = 20;
/// Default and maximum operation list bounds.
const DEFAULT_OPERATION_LIMIT: usize = 50;
const MAX_OPERATION_LIMIT: usize = 200;
/// Default and maximum event list bounds.
const DEFAULT_EVENT_LIMIT: usize = 100;
const MAX_EVENT_LIMIT: usize = 500;

// ---------------------------------------------------------------------------
// Helpers: errors, query parsing, auth, blocking
// ---------------------------------------------------------------------------

fn typed_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let message = message.into();
    crate::routes::json_error(status, code, bounded_message(&message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    typed_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn internal_error(message: impl Into<String>) -> Response {
    typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
}

fn task_failed(error: tokio::task::JoinError) -> Response {
    internal_error(format!("SA3 task failed: {error}"))
}

fn require_operator_typed(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if crate::auth::is_operator(state, headers) {
        Ok(())
    } else {
        Err(typed_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "operator authentication required",
        ))
    }
}

fn require_csrf_typed(
    state: &AppState,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(), Response> {
    if crate::auth::verify_csrf(state, headers, token) {
        Ok(())
    } else {
        Err(typed_error(
            StatusCode::FORBIDDEN,
            "csrf_failed",
            "invalid or missing CSRF token",
        ))
    }
}

fn runtime_for(state: &AppState) -> Result<Arc<Sa3Runtime>, Response> {
    state.sa3_runtime().cloned().ok_or_else(|| {
        typed_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sa3_runtime_unavailable",
            "SA3 runtime is not available",
        )
    })
}

fn payload_too_large(limit: usize) -> Response {
    typed_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("request body exceeds {limit} bytes"),
    )
}

/// Converts the bounded body extractor result into a typed error response.
fn read_body(body: Result<Bytes, BytesRejection>, limit: usize) -> Result<Bytes, Response> {
    match body {
        Ok(bytes) => {
            if bytes.len() > limit {
                Err(payload_too_large(limit))
            } else {
                Ok(bytes)
            }
        }
        Err(rejection) => {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                Err(payload_too_large(limit))
            } else {
                Err(typed_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "failed to read request body",
                ))
            }
        }
    }
}

fn parse_optional_json<T>(body: &[u8]) -> Result<T, Response>
where
    T: Default + DeserializeOwned,
{
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(payload_too_large(MAX_JSON_BODY_BYTES));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice::<T>(body)
        .map_err(|error| invalid_request(format!("invalid JSON body: {error}")))
}

fn parse_required_json<T>(body: &[u8]) -> Result<T, Response>
where
    T: DeserializeOwned,
{
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(payload_too_large(MAX_JSON_BODY_BYTES));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(invalid_request("request body must be a JSON object"));
    }
    serde_json::from_slice::<T>(body)
        .map_err(|error| invalid_request(format!("invalid JSON body: {error}")))
}

fn parse_usize_param(raw: Option<&str>, default: usize, field: &str) -> Result<usize, Response> {
    match raw {
        None => Ok(default),
        Some(value) => value
            .trim()
            .parse::<usize>()
            .map_err(|_| invalid_request(format!("{field} must be a non-negative integer"))),
    }
}

fn parse_optional_usize_param(raw: Option<&str>, field: &str) -> Result<Option<usize>, Response> {
    match raw {
        None => Ok(None),
        Some(value) => value
            .trim()
            .parse::<usize>()
            .map(Some)
            .map_err(|_| invalid_request(format!("{field} must be a non-negative integer"))),
    }
}

fn parse_clamped_usize_param(
    raw: Option<&str>,
    default: usize,
    max: usize,
    field: &str,
) -> Result<usize, Response> {
    Ok(parse_usize_param(raw, default, field)?.clamp(1, max))
}

fn parse_non_negative_i64_param(
    raw: Option<&str>,
    default: i64,
    field: &str,
) -> Result<i64, Response> {
    match raw {
        None => Ok(default),
        Some(value) => {
            let parsed = value
                .trim()
                .parse::<i64>()
                .map_err(|_| invalid_request(format!("{field} must be a non-negative integer")))?;
            if parsed < 0 {
                return Err(invalid_request(format!(
                    "{field} must be a non-negative integer"
                )));
            }
            Ok(parsed)
        }
    }
}

fn parse_bool_param(raw: Option<&str>, default: bool, field: &str) -> Result<bool, Response> {
    match raw.map(str::trim) {
        None | Some("") => Ok(default),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(invalid_request(format!("{field} must be a boolean"))),
        },
    }
}

fn now_fixed_offset() -> DateTime<FixedOffset> {
    crate::hub::now_utc().fixed_offset()
}

async fn spawn_sa3<T, F>(work: F) -> Result<T, Response>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Sa3OpsError> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(sa3_error_response(error)),
        Err(error) => Err(task_failed(error)),
    }
}

fn sa3_error_response(error: Sa3OpsError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        Sa3OpsError::Locked {
            resource,
            existing_operation,
        } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "locked",
                "message": message,
                "resource": resource,
                "existing_operation": existing_operation,
            })),
        )
            .into_response(),
        Sa3OpsError::NoSelectedMeeting => {
            typed_error(StatusCode::BAD_REQUEST, "no_selected_meeting", message)
        }
        Sa3OpsError::TdocNotFound { .. } => {
            typed_error(StatusCode::NOT_FOUND, "tdoc_not_found", message)
        }
        Sa3OpsError::InvalidArgument(_) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_request", message)
        }
        Sa3OpsError::CachedIndexUnavailable { .. } => {
            typed_error(StatusCode::NOT_FOUND, "index_not_cached", message)
        }
        Sa3OpsError::AllDownloadsFailed => typed_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "downloads_failed",
            message,
        ),
        Sa3OpsError::Meetings(error) => match error {
            MeetingsError::Sa3(Sa3Error::InvalidMeeting(_)) => {
                typed_error(StatusCode::BAD_REQUEST, "invalid_meeting", message)
            }
            _ => typed_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "meeting_listing_failed",
                message,
            ),
        },
        Sa3OpsError::IndexCache(error) => index_cache_error_response(error, message),
        Sa3OpsError::Downloads(error) => downloads_error_response(error, message),
        Sa3OpsError::Table(error) => table_error_response(error, message),
        Sa3OpsError::Sa3(Sa3Error::InvalidMeeting(_)) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_meeting", message)
        }
        Sa3OpsError::Sa3(_) => {
            typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
        }
        _ => typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message),
    }
}

fn index_cache_error_response(error: IndexCacheError, message: String) -> Response {
    match error {
        IndexCacheError::Sa3(Sa3Error::InvalidMeeting(_)) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_meeting", message)
        }
        IndexCacheError::Path(_) => typed_error(StatusCode::BAD_REQUEST, "invalid_path", message),
        IndexCacheError::InvalidFilename(_) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_filename", message)
        }
        IndexCacheError::TooLarge { .. } => {
            typed_error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
        }
        IndexCacheError::InvalidLimit => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_request", message)
        }
        IndexCacheError::NoRemoteIndex { .. } => {
            typed_error(StatusCode::NOT_FOUND, "remote_index_not_found", message)
        }
        IndexCacheError::Workbook { .. } => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_workbook", message)
        }
        IndexCacheError::InvalidSelection(_) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_request", message)
        }
        IndexCacheError::Transport { .. } => typed_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "index_fetch_failed",
            message,
        ),
        _ => typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message),
    }
}

fn downloads_error_response(error: DownloadsError, message: String) -> Response {
    match error {
        DownloadsError::NoDocuments => typed_error(StatusCode::NOT_FOUND, "no_matches", message),
        DownloadsError::InvalidTdoc { .. } => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_tdoc", message)
        }
        DownloadsError::UnsafePath { .. } => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_path", message)
        }
        DownloadsError::Transport(_) => typed_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "downloads_failed",
            message,
        ),
        DownloadsError::Sa3(Sa3Error::InvalidMeeting(_)) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_meeting", message)
        }
        _ => typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message),
    }
}

fn table_error_response(error: TableError, message: String) -> Response {
    match error {
        TableError::NoDocumentData
        | TableError::NoDocumentsForCompany { .. }
        | TableError::NoDocumentsExcluding { .. }
        | TableError::NoDocumentsInDataset => {
            typed_error(StatusCode::NOT_FOUND, "no_matches", message)
        }
        TableError::MissingSourceColumn => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_table", message)
        }
        TableError::InvalidMeeting(_) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_meeting", message)
        }
        TableError::MissingMeeting | TableError::InvalidOptions(_) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_request", message)
        }
        TableError::UnknownSortColumn(_) => {
            typed_error(StatusCode::BAD_REQUEST, "unknown_sort_column", message)
        }
        TableError::InvalidGroupColumn(_) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_group_column", message)
        }
        TableError::InvalidPath(_) | TableError::Path(_) => {
            typed_error(StatusCode::BAD_REQUEST, "invalid_path", message)
        }
        TableError::Fs(_) => {
            typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
        }
    }
}

// ---------------------------------------------------------------------------
// Request/response models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct Sa3ApiHealth {
    status: &'static str,
    role: &'static str,
    version: &'static str,
    ok: bool,
    detail: String,
}

#[derive(Debug, Default, Deserialize)]
struct MeetingsQuery {
    limit: Option<String>,
    refresh: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct LimitQuery {
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct EventsQuery {
    after: Option<String>,
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CsrfBody {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshBody {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CsrfQuery {
    #[serde(rename = "_csrf")]
    csrf: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct UploadQuery {
    filename: Option<String>,
    #[serde(rename = "_csrf")]
    csrf: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MeetingQuery {
    meeting: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TdocsQuery {
    filter: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilterRequest {
    filter: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TableRequestBody {
    #[serde(default)]
    meeting: Option<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    selection: Option<TableSelection>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    context: Option<TableContext>,
    #[serde(default)]
    sort: Option<Vec<SortColumn>>,
    #[serde(default)]
    group_by: Option<String>,
    #[serde(default)]
    save: bool,
    #[serde(default)]
    filename: Option<String>,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum DownloadTdocInput {
    Id(String),
    Row(Box<Sa3Tdoc>),
}

impl DownloadTdocInput {
    fn into_tdoc(self) -> Sa3Tdoc {
        match self {
            Self::Id(tdoc) => Sa3Tdoc {
                tdoc,
                ..Sa3Tdoc::default()
            },
            Self::Row(row) => *row,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadBody {
    #[serde(default)]
    meeting: Option<String>,
    #[serde(default)]
    tdocs: Option<Vec<DownloadTdocInput>>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default = "default_true")]
    skip_unchanged: bool,
    #[serde(default)]
    max_bytes: Option<u64>,
    #[serde(default)]
    dry_run: bool,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SearchQueryParams {
    q: Option<String>,
    meeting: Option<String>,
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FetchQueryParams {
    meeting: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MeetingsResponse {
    meetings: Vec<Sa3Meeting>,
    count: usize,
    cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refreshed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RefreshOperationResponse {
    operation_id: i64,
    #[serde(flatten)]
    outcome: RefreshMeetingsOutcome,
}

#[derive(Debug, Clone, Serialize)]
struct Sa3IndexSummary {
    meeting: String,
    local_filename: String,
    remote_filename: Option<String>,
    remote_mtime: Option<DateTime<Utc>>,
    size_bytes: u64,
    sha256: String,
    updated_at: DateTime<Utc>,
    source: IndexSource,
    original_filename: Option<String>,
}

impl Sa3IndexSummary {
    fn from_manifest(manifest: IndexManifest) -> Self {
        let IndexManifest {
            meeting,
            local_filename,
            remote_filename,
            remote_mtime,
            size_bytes,
            sha256,
            updated_at,
            source,
            original_filename,
            ..
        } = manifest;
        Self {
            meeting,
            local_filename,
            remote_filename,
            remote_mtime,
            size_bytes,
            sha256,
            updated_at,
            source,
            original_filename,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct IndexesResponse {
    indexes: Vec<Sa3IndexSummary>,
    count: usize,
}

#[derive(Debug, Clone, Serialize)]
struct CachedIndexResponse {
    meeting: Sa3Meeting,
    index_filename: String,
    manifest: IndexManifest,
    headers: Vec<String>,
    row_count: usize,
    filter_options: FilterOptions,
}

#[derive(Debug, Clone, Serialize)]
struct IndexOperationResponse {
    operation_id: i64,
    meeting: Sa3Meeting,
    index_filename: String,
    manifest: IndexManifest,
    headers: Vec<String>,
    row_count: usize,
    cached: bool,
    downloaded: bool,
    fallback: bool,
    manual_upload: bool,
    remote_filename: Option<String>,
    remote_mtime: Option<DateTime<Utc>>,
    warnings: Vec<String>,
    last_error: Option<String>,
}

impl IndexOperationResponse {
    fn from_outcome(outcome: glue_sa3::Sa3OperationOutcome<IndexOperationOutcome>) -> Self {
        let IndexOperationOutcome {
            meeting,
            index_filename,
            workbook_path: _,
            manifest,
            headers,
            row_count,
            cached,
            downloaded,
            fallback,
            manual_upload,
            remote_filename,
            remote_mtime,
            warnings,
            last_error,
        } = outcome.outcome;
        Self {
            operation_id: outcome.operation_id,
            meeting,
            index_filename,
            manifest,
            headers,
            row_count,
            cached,
            downloaded,
            fallback,
            manual_upload,
            remote_filename,
            remote_mtime,
            warnings,
            last_error,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RemoveIndexResponse {
    operation_id: i64,
    meeting: String,
    removed: bool,
    cleared_selection: bool,
}

#[derive(Debug, Clone, Serialize)]
struct FilterOptionsResponse {
    meeting: String,
    filter_options: FilterOptions,
}

#[derive(Debug, Clone, Serialize)]
struct FilterRowsResponse {
    meeting: String,
    filter: String,
    path: FilterPath,
    count: usize,
    rows: Vec<Sa3Tdoc>,
}

#[derive(Debug, Clone, Serialize)]
struct TableResponse {
    meeting: String,
    title: String,
    count: usize,
    markdown: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
struct DownloadPlanResponse {
    dry_run: bool,
    meeting: String,
    #[serde(flatten)]
    plan: DownloadPlan,
}

#[derive(Debug, Clone, Serialize)]
struct DownloadExecutionResponse {
    dry_run: bool,
    operation_id: i64,
    #[serde(flatten)]
    summary: DownloadSummary,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum DownloadResponse {
    Plan(DownloadPlanResponse),
    Execution(DownloadExecutionResponse),
}

#[derive(Debug, Clone, Serialize)]
struct EventsResponse {
    events: Vec<Event>,
    count: usize,
    next_after: Option<i64>,
}

// ---------------------------------------------------------------------------
// Status / health
// ---------------------------------------------------------------------------

async fn load_typed_status(runtime: Arc<Sa3Runtime>) -> Result<Sa3TypedStatus, Response> {
    let now = crate::hub::now_utc();
    tokio::task::spawn_blocking(move || runtime.typed_status(Some(now)))
        .await
        .map_err(task_failed)
}

async fn sa3_status_response(state: AppState) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match load_typed_status(runtime).await {
        Ok(status) => Json(status).into_response(),
        Err(response) => response,
    }
}

async fn sa3_health_response(state: AppState) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match load_typed_status(runtime).await {
        Ok(status) => Json(Sa3ApiHealth {
            status: if status.health.ok { "ok" } else { "degraded" },
            role: "sa3",
            version: env!("CARGO_PKG_VERSION"),
            ok: status.health.ok,
            detail: status.health.detail,
        })
        .into_response(),
        Err(response) => response,
    }
}

async fn api_v1_status(State(state): State<AppState>) -> Response {
    sa3_status_response(state).await
}

async fn api_v1_health(State(state): State<AppState>) -> Response {
    sa3_health_response(state).await
}

// ---------------------------------------------------------------------------
// Meetings
// ---------------------------------------------------------------------------

async fn handle_meetings(
    state: AppState,
    headers: HeaderMap,
    query: MeetingsQuery,
    enforce_public_mutation: bool,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let limit = match parse_usize_param(query.limit.as_deref(), DEFAULT_MEETINGS_LIMIT, "limit") {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let refresh = match parse_bool_param(query.refresh.as_deref(), false, "refresh") {
        Ok(refresh) => refresh,
        Err(response) => return response,
    };
    if refresh && enforce_public_mutation {
        if let Err(response) = require_operator_typed(&state, &headers) {
            return response;
        }
        if let Err(response) = require_csrf_typed(&state, &headers, None) {
            return response;
        }
    }
    let now = crate::hub::now_utc();
    match spawn_sa3(move || -> Result<MeetingsResponse, Sa3OpsError> {
        if refresh {
            let outcome = runtime.refresh_meetings(limit, now)?;
            let RefreshMeetingsOutcome {
                meetings,
                count,
                limit,
                refreshed_at,
                fallback,
                last_error,
            } = outcome.outcome;
            Ok(MeetingsResponse {
                meetings,
                count,
                cached: false,
                operation_id: Some(outcome.operation_id),
                limit: Some(limit),
                refreshed_at: Some(refreshed_at),
                fallback: Some(fallback),
                last_error,
            })
        } else {
            let cached = !runtime.cached_meetings().is_empty();
            let meetings = runtime.list_meetings(true, limit)?;
            let count = meetings.len();
            Ok(MeetingsResponse {
                meetings,
                count,
                cached,
                operation_id: None,
                limit: None,
                refreshed_at: None,
                fallback: None,
                last_error: None,
            })
        }
    })
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_meetings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MeetingsQuery>,
) -> Response {
    handle_meetings(state, headers, query, true).await
}

async fn internal_sa3_meetings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MeetingsQuery>,
) -> Response {
    handle_meetings(state, headers, query, false).await
}

async fn api_v1_meetings_refresh(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LimitQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_operator_typed(&state, &headers) {
        return response;
    }
    let body = match read_body(body, MAX_JSON_BODY_BYTES) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let request: RefreshBody = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_typed(&state, &headers, request.csrf.as_deref()) {
        return response;
    }
    let query_limit =
        match parse_usize_param(query.limit.as_deref(), DEFAULT_MEETINGS_LIMIT, "limit") {
            Ok(limit) => limit,
            Err(response) => return response,
        };
    let limit = request.limit.unwrap_or(query_limit);
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let now = crate::hub::now_utc();
    match spawn_sa3(move || runtime.refresh_meetings(limit, now)).await {
        Ok(outcome) => Json(RefreshOperationResponse {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response(),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// Index cache listing / cached index / load / upload / remove
// ---------------------------------------------------------------------------

async fn api_v1_indexes(State(state): State<AppState>) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        scan_manifests(runtime.paths())
            .into_iter()
            .map(Sa3IndexSummary::from_manifest)
            .collect::<Vec<_>>()
    })
    .await;
    match result {
        Ok(indexes) => {
            let count = indexes.len();
            Json(IndexesResponse { indexes, count }).into_response()
        }
        Err(error) => task_failed(error),
    }
}

async fn cached_index_response(state: AppState, meeting: String) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match spawn_sa3(move || -> Result<CachedIndexResponse, Sa3OpsError> {
        let selected = runtime.archive().select_meeting(&meeting)?;
        let loaded = runtime.load_cached_index(&selected.meeting.name)?;
        let IndexLoadOutcome {
            index,
            manifest,
            workbook_path: _,
            cached: _,
            downloaded: _,
            fallback: _,
            manual_upload: _,
            remote_filename: _,
            remote_mtime: _,
            warnings: _,
            last_error: _,
        } = loaded;
        let row_count = index.rows.len();
        let filter_options = FilterOptions::from_index(&index);
        Ok(CachedIndexResponse {
            meeting: selected.meeting,
            index_filename: selected.index_filename,
            manifest,
            headers: index.headers,
            row_count,
            filter_options,
        })
    })
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_index_get(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
) -> Response {
    cached_index_response(state, meeting).await
}

async fn api_v1_index_load(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_operator_typed(&state, &headers) {
        return response;
    }
    let body = match read_body(body, MAX_JSON_BODY_BYTES) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let csrf: CsrfBody = match parse_optional_json(&body) {
        Ok(csrf) => csrf,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_typed(&state, &headers, csrf.csrf.as_deref()) {
        return response;
    }
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let now = crate::hub::now_utc();
    match spawn_sa3(move || runtime.load_index(&meeting, now)).await {
        Ok(outcome) => Json(IndexOperationResponse::from_outcome(outcome)).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_index_upload(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_operator_typed(&state, &headers) {
        return response;
    }
    if let Err(response) = require_csrf_typed(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let body = match read_body(body, MAX_UPLOAD_BYTES) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.is_empty() {
        return invalid_request("request body must contain workbook bytes");
    }
    let header_filename = headers
        .get("x-filename")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let filename = query
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or(header_filename);
    let Some(filename) = filename else {
        return typed_error(
            StatusCode::BAD_REQUEST,
            "invalid_filename",
            "filename is required (filename query parameter or X-Filename header)",
        );
    };
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let now = crate::hub::now_utc();
    match spawn_sa3(move || {
        runtime.save_manual_upload(&meeting, body.as_ref(), Some(&filename), now)
    })
    .await
    {
        Ok(outcome) => Json(IndexOperationResponse::from_outcome(outcome)).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_index_delete(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_operator_typed(&state, &headers) {
        return response;
    }
    if let Err(response) = require_csrf_typed(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match spawn_sa3(move || runtime.remove_cached_index(&meeting)).await {
        Ok(outcome) => Json(RemoveIndexResponse {
            operation_id: outcome.operation_id,
            meeting: outcome.outcome.meeting,
            removed: outcome.outcome.removed,
            cleared_selection: outcome.outcome.cleared_selection,
        })
        .into_response(),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// Filter options / filter rows / tdocs
// ---------------------------------------------------------------------------

async fn filter_options_response(state: AppState, meeting: Option<String>) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let requested = meeting
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    match spawn_sa3(move || -> Result<FilterOptionsResponse, Sa3OpsError> {
        let resolved = match requested.as_deref() {
            Some(raw) => runtime.archive().select_meeting(raw)?.meeting.name,
            None => runtime
                .selected_meeting()
                .map(|selected| selected.meeting.name)
                .ok_or(Sa3OpsError::NoSelectedMeeting)?,
        };
        let options = runtime.filter_options(Some(&resolved))?;
        Ok(FilterOptionsResponse {
            meeting: resolved,
            filter_options: options,
        })
    })
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_filter_options(
    State(state): State<AppState>,
    Query(query): Query<MeetingQuery>,
) -> Response {
    filter_options_response(state, query.meeting).await
}

async fn api_v1_meeting_filter_options(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
) -> Response {
    filter_options_response(state, Some(meeting)).await
}

async fn filter_rows_response(state: AppState, meeting: String, filter: String) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match spawn_sa3(move || -> Result<FilterRowsResponse, Sa3OpsError> {
        let selected = runtime.archive().select_meeting(&meeting)?;
        let name = selected.meeting.name;
        let outcome = runtime.filter_rows(Some(&name), &filter)?;
        Ok(FilterRowsResponse {
            meeting: name,
            filter,
            path: outcome.path,
            count: outcome.rows.len(),
            rows: outcome.rows,
        })
    })
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_meeting_filter(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match read_body(body, MAX_JSON_BODY_BYTES) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let request: FilterRequest = match parse_required_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    filter_rows_response(state, meeting, request.filter).await
}

async fn api_v1_meeting_tdocs(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
    Query(query): Query<TdocsQuery>,
) -> Response {
    filter_rows_response(state, meeting, query.filter.unwrap_or_default()).await
}

// ---------------------------------------------------------------------------
// Table
// ---------------------------------------------------------------------------

async fn table_response(
    state: AppState,
    headers: HeaderMap,
    path_meeting: Option<String>,
    body: Result<Bytes, BytesRejection>,
    enforce_public_mutation: bool,
) -> Response {
    let body = match read_body(body, MAX_JSON_BODY_BYTES) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let request: TableRequestBody = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.save && enforce_public_mutation {
        if let Err(response) = require_operator_typed(&state, &headers) {
            return response;
        }
        if let Err(response) = require_csrf_typed(&state, &headers, request.csrf.as_deref()) {
            return response;
        }
    }
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let meeting_raw = path_meeting.or(request.meeting);
    let TableRequestBody {
        meeting: _,
        filter,
        selection,
        title,
        context,
        sort,
        group_by,
        save,
        filename,
        csrf: _,
    } = request;
    let generated_at = now_fixed_offset();
    let now = crate::hub::now_utc();
    match spawn_sa3(move || -> Result<TableResponse, Sa3OpsError> {
        let resolved = match meeting_raw
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(raw) => runtime.archive().select_meeting(raw)?.meeting.name,
            None => runtime
                .selected_meeting()
                .map(|selected| selected.meeting.name)
                .ok_or(Sa3OpsError::NoSelectedMeeting)?,
        };
        let table_request = TableRequest {
            meeting: Some(resolved),
            filter,
            selection: selection.unwrap_or_default(),
            title,
            context,
            sort,
            group_by,
            my_company: None,
            filename,
        };
        let table = runtime.build_table(&table_request, generated_at)?;
        if table.total_contributions == 0 {
            return Err(Sa3OpsError::Table(TableError::NoDocumentsInDataset));
        }
        let markdown = table.render_markdown();
        if save {
            let saved = runtime.save_table(&table_request, generated_at, now)?;
            let SavedTableOutcome {
                meeting,
                title,
                total_contributions,
                filename,
                ..
            } = saved.outcome;
            Ok(TableResponse {
                meeting,
                title,
                count: total_contributions,
                markdown,
                saved_path: Some(filename),
                operation_id: Some(saved.operation_id),
            })
        } else {
            Ok(TableResponse {
                meeting: table.meeting,
                title: table.title,
                count: table.total_contributions,
                markdown,
                saved_path: None,
                operation_id: None,
            })
        }
    })
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_meeting_table(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    table_response(state, headers, Some(meeting), body, true).await
}

async fn internal_sa3_table(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    table_response(state, headers, None, body, false).await
}

// ---------------------------------------------------------------------------
// Search / fetch
// ---------------------------------------------------------------------------

async fn api_v1_search(
    State(state): State<AppState>,
    Query(query): Query<SearchQueryParams>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let limit = match parse_optional_usize_param(query.limit.as_deref(), "limit") {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let meeting = query
        .meeting
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let request = SearchRequest {
        query: query.q.unwrap_or_default(),
        meeting,
        limit,
    };
    match spawn_sa3(move || runtime.search_tdocs(&request)).await {
        Ok(outcome) => Json(outcome).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_tdoc(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<FetchQueryParams>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let meeting = query
        .meeting
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let request = FetchRequest { id, meeting };
    match spawn_sa3(move || runtime.fetch_tdoc(&request)).await {
        Ok(outcome) => Json(outcome).into_response(),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// Downloads
// ---------------------------------------------------------------------------

async fn downloads_response(
    state: AppState,
    headers: HeaderMap,
    path_meeting: Option<String>,
    body: Result<Bytes, BytesRejection>,
    enforce_public_mutation: bool,
) -> Response {
    if enforce_public_mutation {
        if let Err(response) = require_operator_typed(&state, &headers) {
            return response;
        }
    }
    let body = match read_body(body, MAX_JSON_BODY_BYTES) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let request: DownloadBody = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if enforce_public_mutation {
        if let Err(response) = require_csrf_typed(&state, &headers, request.csrf.as_deref()) {
            return response;
        }
    }
    if request.tdocs.is_some() && request.filter.is_some() {
        return invalid_request("provide either tdocs or filter, not both");
    }
    if request.tdocs.as_ref().is_some_and(|tdocs| tdocs.is_empty()) {
        return invalid_request("tdocs must not be empty");
    }
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let meeting_raw = path_meeting
        .or(request.meeting.clone())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let DownloadBody {
        meeting: _,
        tdocs,
        filter,
        force,
        skip_unchanged,
        max_bytes,
        dry_run,
        csrf: _,
    } = request;
    match spawn_sa3(move || -> Result<DownloadResponse, Sa3OpsError> {
        let resolved = match meeting_raw.as_deref() {
            Some(raw) => runtime.archive().select_meeting(raw)?.meeting.name,
            None => runtime
                .selected_meeting()
                .map(|selected| selected.meeting.name)
                .ok_or(Sa3OpsError::NoSelectedMeeting)?,
        };
        let docs: Vec<Sa3Tdoc> = if let Some(tdocs) = tdocs {
            tdocs
                .into_iter()
                .map(DownloadTdocInput::into_tdoc)
                .collect()
        } else {
            let filter_text = filter.clone().unwrap_or_default();
            let rows = runtime.filter_rows(Some(&resolved), &filter_text)?;
            if rows.rows.is_empty() {
                return Err(Sa3OpsError::Downloads(DownloadsError::NoDocuments));
            }
            rows.rows
        };
        if docs.is_empty() {
            return Err(Sa3OpsError::Downloads(DownloadsError::NoDocuments));
        }
        if dry_run {
            let plan = DownloadPlan::from_listing(
                runtime.transport().as_ref(),
                runtime.settings(),
                &resolved,
                &docs,
            )
            .map_err(Sa3OpsError::Downloads)?;
            Ok(DownloadResponse::Plan(DownloadPlanResponse {
                dry_run: true,
                meeting: resolved,
                plan,
            }))
        } else {
            let download_request = DocumentDownloadRequest {
                meeting: Some(resolved),
                docs: Some(docs),
                filter,
                force,
                skip_unchanged,
                max_bytes,
            };
            let outcome = runtime.download_documents(&download_request)?;
            Ok(DownloadResponse::Execution(DownloadExecutionResponse {
                dry_run: false,
                operation_id: outcome.operation_id,
                summary: outcome.outcome,
            }))
        }
    })
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

async fn api_v1_meeting_downloads(
    State(state): State<AppState>,
    AxumPath(meeting): AxumPath<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    downloads_response(state, headers, Some(meeting), body, true).await
}

async fn internal_sa3_downloads(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    downloads_response(state, headers, None, body, false).await
}

// ---------------------------------------------------------------------------
// Operations / events
// ---------------------------------------------------------------------------

async fn operations_response(state: AppState, query: LimitQuery) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let limit = match parse_clamped_usize_param(
        query.limit.as_deref(),
        DEFAULT_OPERATION_LIMIT,
        MAX_OPERATION_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    match spawn_sa3(move || runtime.list_operations(limit)).await {
        Ok(operations) => {
            let count = operations.len();
            Json(OperationsResponse { operations, count }).into_response()
        }
        Err(response) => response,
    }
}

async fn api_v1_operations(
    State(state): State<AppState>,
    Query(query): Query<LimitQuery>,
) -> Response {
    operations_response(state, query).await
}

async fn operation_response(state: AppState, raw_id: String) -> Response {
    let id = match raw_id.trim().parse::<i64>() {
        Ok(id) if id > 0 => id,
        _ => {
            return typed_error(
                StatusCode::BAD_REQUEST,
                "invalid_operation_id",
                "operation id must be a positive integer",
            )
        }
    };
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match spawn_sa3(move || runtime.operation(id)).await {
        Ok(Some(operation)) => Json(operation).into_response(),
        Ok(None) => typed_error(
            StatusCode::NOT_FOUND,
            "operation_not_found",
            format!("operation {id} not found"),
        ),
        Err(response) => response,
    }
}

async fn api_v1_operation(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    operation_response(state, id).await
}

async fn api_v1_events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let after = match parse_non_negative_i64_param(query.after.as_deref(), 0, "after") {
        Ok(after) => after,
        Err(response) => return response,
    };
    let limit = match parse_clamped_usize_param(
        query.limit.as_deref(),
        DEFAULT_EVENT_LIMIT,
        MAX_EVENT_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    match spawn_sa3(move || runtime.list_events_after(after, limit)).await {
        Ok(events) => {
            let count = events.len();
            let next_after = events.last().map(|event| event.id);
            Json(EventsResponse {
                events,
                count,
                next_after,
            })
            .into_response()
        }
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// OpenAPI 3.0.3 public contract
// ---------------------------------------------------------------------------

fn schema_ref(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn json_response(description: &str, schema: Value) -> Value {
    json!({
        "description": description,
        "content": {
            "application/json": {
                "schema": schema,
            }
        }
    })
}

fn error_ref() -> Value {
    schema_ref("ErrorResponse")
}

fn mutation_security() -> Value {
    json!([{ "operatorSession": [], "csrfHeader": [] }])
}

/// MCP tool metadata derived from the actual `tools/list` definitions.
///
/// Input schemas and descriptions come directly from
/// [`glue_sa3::mcp::sa3_tool_definitions`] so the public OpenAPI document and
/// the stdio/HTTP MCP server cannot drift; only the related HTTP operation
/// mapping and result schema are attached here.
fn mcp_tools_metadata() -> Value {
    let mut tools = Map::new();
    for definition in glue_sa3::mcp::sa3_tool_definitions() {
        let (related, result_schema, request_mapping) = match definition.name.as_str() {
            "meetings" => (
                json!(["GET /api/v1/meetings", "POST /api/v1/meetings/refresh"]),
                "McpMeetingsResponse",
                "Without `refresh` uses the read-only `GET /api/v1/meetings` listing path; with `refresh=true` runs the persisted `POST /api/v1/meetings/refresh` operation. `limit` and `refresh` map directly.",
            ),
            "table" => (
                json!(["POST /api/v1/meetings/{meeting}/table"]),
                "McpTableResponse",
                "`meeting_number` (integer or folder name) maps to the `{meeting}` path parameter; optional `filter` maps to request body `filter`. The tool fixes selection `all`, context `filtered` and title `Filtered Contributions`, returning a markdown table string.",
            ),
            "search" => (
                json!(["GET /api/v1/search"]),
                "McpSearchResponse",
                "`query` maps to query parameter `q`; optional `meeting` and `limit` (1..=100, default 20) map directly.",
            ),
            "fetch" => (
                json!(["GET /api/v1/tdocs/{id}"]),
                "FetchOutcome",
                "`id` maps to path parameter `{id}`; optional `meeting` maps to query parameter `meeting`.",
            ),
            _ => continue,
        };
        tools.insert(
            definition.name,
            json!({
                "description": definition.description,
                "relatedOperations": related,
                "requestMapping": request_mapping,
                "inputSchema": definition.input_schema,
                "resultSchema": schema_ref(result_schema)
            }),
        );
    }
    Value::Object(tools)
}

fn path_meeting_parameter() -> Value {
    json!({
        "name": "meeting",
        "in": "path",
        "required": true,
        "description": "SA3 meeting folder or bare identifier resolved by the runtime.",
        "schema": { "type": "string" }
    })
}

fn path_id_parameter() -> Value {
    json!({
        "name": "id",
        "in": "path",
        "required": true,
        "description": "TDoc id (case-insensitive, trimmed).",
        "schema": { "type": "string" }
    })
}

fn openapi_document() -> Value {
    let mut paths: Map<String, Value> = Map::new();

    paths.insert(
        "/api/v1/status".to_owned(),
        json!({
            "get": {
                "operationId": "sa3Status",
                "summary": "Typed SA3 role status",
                "description": "Read-only, degraded-safe SA3 typed status. Never contacts the archive network or mutates state.",
                "responses": {
                    "200": json_response("SA3 typed status", schema_ref("Sa3TypedStatus")),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/health".to_owned(),
        json!({
            "get": {
                "operationId": "sa3Health",
                "summary": "SA3 health summary",
                "description": "Compact health derived from the typed status (ok or degraded). Never contacts the network.",
                "responses": {
                    "200": json_response("SA3 health summary", schema_ref("Sa3Health")),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings".to_owned(),
        json!({
            "get": {
                "operationId": "sa3Meetings",
                "summary": "List SA3 meetings",
                "description": "Read-only meeting listing using the runtime listing cache. `limit=0` returns all meetings; the default is 20. When `refresh=true` an operator+CSRF mutation is required, the persisted `sa3.meetings.refresh` operation runs, and operation metadata is added to the response.",
                "parameters": [
                    {
                        "name": "limit",
                        "in": "query",
                        "required": false,
                        "description": "Maximum meetings to return; 0 means all.",
                        "schema": { "type": "integer", "minimum": 0, "default": 20 }
                    },
                    {
                        "name": "refresh",
                        "in": "query",
                        "required": false,
                        "description": "When true, refresh from the archive instead of serving cache only. Requires operator auth and CSRF.",
                        "schema": { "type": "boolean", "default": false }
                    }
                ],
                "responses": {
                    "200": json_response("Meetings list", schema_ref("MeetingsResponse")),
                    "400": json_response("Invalid query", error_ref()),
                    "401": json_response("Operator authentication required for refresh", error_ref()),
                    "403": json_response("Invalid or missing CSRF token for refresh", error_ref()),
                    "409": json_response("SA3 resource locked", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/refresh".to_owned(),
        json!({
            "post": {
                "operationId": "sa3MeetingsRefresh",
                "summary": "Refresh SA3 meetings from the archive",
                "description": "Runs the persisted `sa3.meetings.refresh` operation under the `sa3.workbooks` lock and returns the operation id plus outcome.",
                "security": mutation_security(),
                "parameters": [
                    {
                        "name": "limit",
                        "in": "query",
                        "required": false,
                        "description": "Maximum meetings to return; 0 means all. Body `limit` takes precedence when supplied.",
                        "schema": { "type": "integer", "minimum": 0, "default": 20 }
                    }
                ],
                "requestBody": {
                    "required": false,
                    "content": {
                        "application/json": {
                            "schema": schema_ref("RefreshRequest")
                        }
                    }
                },
                "responses": {
                    "200": json_response("Refresh operation outcome", schema_ref("RefreshOperationResponse")),
                    "400": json_response("Invalid request", error_ref()),
                    "401": json_response("Operator authentication required", error_ref()),
                    "403": json_response("Invalid or missing CSRF token", error_ref()),
                    "409": json_response("SA3 resource locked", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/indexes".to_owned(),
        json!({
            "get": {
                "operationId": "sa3Indexes",
                "summary": "List cached meeting index manifests",
                "responses": {
                    "200": json_response("Cached index summaries", schema_ref("IndexesResponse")),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/{meeting}/index".to_owned(),
        json!({
            "get": {
                "operationId": "sa3GetCachedIndex",
                "summary": "Read a cached meeting index",
                "description": "Returns cached manifest metadata, headers, row count and filter options without network access. Returns 404 when no valid cached index exists.",
                "parameters": [path_meeting_parameter()],
                "responses": {
                    "200": json_response("Cached index metadata", schema_ref("CachedIndexResponse")),
                    "400": json_response("Invalid meeting identifier", error_ref()),
                    "404": json_response("Index not cached", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            },
            "post": {
                "operationId": "sa3LoadIndex",
                "summary": "Load or download a meeting index",
                "description": "Selects the meeting and loads/downloads the cached workbook as the persisted `sa3.index.load` operation under the `sa3.workbooks` lock.",
                "security": mutation_security(),
                "parameters": [path_meeting_parameter()],
                "requestBody": {
                    "required": false,
                    "content": {
                        "application/json": {
                            "schema": schema_ref("CsrfBody")
                        }
                    }
                },
                "responses": {
                    "200": json_response("Index load operation outcome", schema_ref("IndexOperationResponse")),
                    "400": json_response("Invalid request or meeting", error_ref()),
                    "401": json_response("Operator authentication required", error_ref()),
                    "403": json_response("Invalid or missing CSRF token", error_ref()),
                    "404": json_response("Remote index not found", error_ref()),
                    "409": json_response("SA3 resource locked", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            },
            "delete": {
                "operationId": "sa3DeleteCachedIndex",
                "summary": "Remove a cached meeting index",
                "description": "Removes the cached workbook and manifest as the persisted `sa3.index.remove` operation. CSRF may be supplied via `X-CSRF-Token` or the `_csrf` query parameter.",
                "security": mutation_security(),
                "parameters": [
                    path_meeting_parameter(),
                    {
                        "name": "_csrf",
                        "in": "query",
                        "required": false,
                        "schema": { "type": "string" }
                    }
                ],
                "responses": {
                    "200": json_response("Index removal operation outcome", schema_ref("RemoveIndexResponse")),
                    "400": json_response("Invalid meeting identifier", error_ref()),
                    "401": json_response("Operator authentication required", error_ref()),
                    "403": json_response("Invalid or missing CSRF token", error_ref()),
                    "409": json_response("SA3 resource locked", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/{meeting}/index/upload".to_owned(),
        json!({
            "post": {
                "operationId": "sa3UploadIndex",
                "summary": "Upload a manual meeting-index workbook",
                "description": "Accepts raw `.xlsx` workbook bytes (maximum 64 MiB) as `application/octet-stream`. The filename comes from the `filename` query parameter or the `X-Filename` header; query wins. CSRF may be supplied via `X-CSRF-Token` or the `_csrf` query parameter. Saves the persisted `sa3.index.upload` operation under the `sa3.workbooks` lock.",
                "security": mutation_security(),
                "parameters": [
                    path_meeting_parameter(),
                    {
                        "name": "filename",
                        "in": "query",
                        "required": false,
                        "description": "Original workbook filename (safe single path component).",
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "X-Filename",
                        "in": "header",
                        "required": false,
                        "description": "Original workbook filename when the query parameter is absent.",
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "_csrf",
                        "in": "query",
                        "required": false,
                        "schema": { "type": "string" }
                    }
                ],
                "requestBody": {
                    "required": true,
                    "content": {
                        "application/octet-stream": {
                            "schema": { "type": "string", "format": "binary" }
                        }
                    }
                },
                "responses": {
                    "200": json_response("Manual upload operation outcome", schema_ref("IndexOperationResponse")),
                    "400": json_response("Invalid filename, body or workbook", error_ref()),
                    "401": json_response("Operator authentication required", error_ref()),
                    "403": json_response("Invalid or missing CSRF token", error_ref()),
                    "409": json_response("SA3 resource locked", error_ref()),
                    "413": json_response("Upload exceeds 64 MiB", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/filter_options".to_owned(),
        json!({
            "get": {
                "operationId": "sa3FilterOptions",
                "summary": "Filter options for the selected or explicit meeting",
                "parameters": [
                    {
                        "name": "meeting",
                        "in": "query",
                        "required": false,
                        "description": "Explicit meeting; defaults to the currently selected meeting.",
                        "schema": { "type": "string" }
                    }
                ],
                "responses": {
                    "200": json_response("Filter options", schema_ref("FilterOptionsResponse")),
                    "400": json_response("No selected meeting or invalid meeting", error_ref()),
                    "404": json_response("Index not cached", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/{meeting}/filter_options".to_owned(),
        json!({
            "get": {
                "operationId": "sa3MeetingFilterOptions",
                "summary": "Filter options for a meeting",
                "parameters": [path_meeting_parameter()],
                "responses": {
                    "200": json_response("Filter options", schema_ref("FilterOptionsResponse")),
                    "400": json_response("Invalid meeting", error_ref()),
                    "404": json_response("Index not cached", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/{meeting}/filter".to_owned(),
        json!({
            "post": {
                "operationId": "sa3FilterRows",
                "summary": "Evaluate the legacy filter language over meeting rows",
                "description": "Read-only computation using the shared filter AST/evaluator; no operation row or lock is created.",
                "parameters": [path_meeting_parameter()],
                "requestBody": {
                    "required": true,
                    "content": {
                        "application/json": {
                            "schema": schema_ref("FilterRequest")
                        }
                    }
                },
                "responses": {
                    "200": json_response("Matching rows", schema_ref("FilterRowsResponse")),
                    "400": json_response("Invalid request or meeting", error_ref()),
                    "404": json_response("Index not cached", error_ref()),
                    "413": json_response("Body exceeds 1 MiB", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/{meeting}/tdocs".to_owned(),
        json!({
            "get": {
                "operationId": "sa3MeetingTdocs",
                "summary": "List filtered TDocs for a meeting",
                "parameters": [
                    path_meeting_parameter(),
                    {
                        "name": "filter",
                        "in": "query",
                        "required": false,
                        "description": "Legacy filter expression; empty or absent returns all rows.",
                        "schema": { "type": "string" }
                    }
                ],
                "responses": {
                    "200": json_response("Matching rows", schema_ref("FilterRowsResponse")),
                    "400": json_response("Invalid meeting", error_ref()),
                    "404": json_response("Index not cached", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/{meeting}/table".to_owned(),
        json!({
            "post": {
                "operationId": "sa3MeetingTable",
                "summary": "Render a contribution table",
                "description": "Read-only computation unless `save=true`. When `save=true`, operator authentication and CSRF are required and the table is saved under the downloads directory as the persisted `sa3.table.save` operation under the `sa3.downloads` lock. No matching rows yields 404 `no_matches`.",
                "parameters": [path_meeting_parameter()],
                "requestBody": {
                    "required": false,
                    "content": {
                        "application/json": {
                            "schema": schema_ref("TableRequest")
                        }
                    }
                },
                "responses": {
                    "200": json_response("Rendered table", schema_ref("TableResponse")),
                    "400": json_response("Invalid request/table options", error_ref()),
                    "401": json_response("Operator authentication required when save=true", error_ref()),
                    "403": json_response("Invalid or missing CSRF token when save=true", error_ref()),
                    "404": json_response("No matches or cached index missing", error_ref()),
                    "409": json_response("SA3 resource locked during save", error_ref()),
                    "413": json_response("Body exceeds 1 MiB", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/search".to_owned(),
        json!({
            "get": {
                "operationId": "sa3SearchTdocs",
                "summary": "Search TDocs in the selected or explicit meeting index",
                "description": "Deterministic metadata search over the selected or cached meeting index. No network access.",
                "parameters": [
                    {
                        "name": "q",
                        "in": "query",
                        "required": false,
                        "description": "Case-insensitive query text; empty returns no results.",
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "meeting",
                        "in": "query",
                        "required": false,
                        "description": "Explicit meeting; defaults to the selected meeting.",
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "limit",
                        "in": "query",
                        "required": false,
                        "description": "Maximum results (default 20, clamped to 100).",
                        "schema": { "type": "integer", "minimum": 0, "maximum": 100, "default": 20 }
                    }
                ],
                "responses": {
                    "200": json_response("Search outcome", schema_ref("SearchResponse")),
                    "400": json_response("Invalid query or no selected meeting", error_ref()),
                    "404": json_response("Index not cached", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/tdocs/{id}".to_owned(),
        json!({
            "get": {
                "operationId": "sa3FetchTdoc",
                "summary": "Fetch one TDoc metadata record",
                "description": "Looks up one TDoc in the selected or cached meeting index and reports local artifact availability. No network access.",
                "parameters": [
                    path_id_parameter(),
                    {
                        "name": "meeting",
                        "in": "query",
                        "required": false,
                        "description": "Explicit meeting; defaults to the selected meeting.",
                        "schema": { "type": "string" }
                    }
                ],
                "responses": {
                    "200": json_response("TDoc record", schema_ref("FetchOutcome")),
                    "400": json_response("Invalid request or no selected meeting", error_ref()),
                    "404": json_response("TDoc or cached index not found", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/meetings/{meeting}/downloads".to_owned(),
        json!({
            "post": {
                "operationId": "sa3Downloads",
                "summary": "Plan or download meeting documents",
                "description": "Operator+CSRF mutation. `dry_run=true` lists the archive and returns a deterministic download plan without creating an operation or writing files. Otherwise executes the persisted `sa3.downloads` operation under the `sa3.downloads` lock. Provide `tdocs` or `filter` (defaults to all rows in the cached index).",
                "security": mutation_security(),
                "parameters": [path_meeting_parameter()],
                "requestBody": {
                    "required": false,
                    "content": {
                        "application/json": {
                            "schema": schema_ref("DownloadRequest")
                        }
                    }
                },
                "responses": {
                    "200": json_response("Download plan or execution summary", schema_ref("DownloadResponse")),
                    "400": json_response("Invalid request, TDoc or path", error_ref()),
                    "401": json_response("Operator authentication required", error_ref()),
                    "403": json_response("Invalid or missing CSRF token", error_ref()),
                    "404": json_response("No matches or index not cached", error_ref()),
                    "409": json_response("SA3 resource locked", error_ref()),
                    "413": json_response("Body exceeds 1 MiB", error_ref()),
                    "500": json_response("Internal error or all downloads failed", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/operations".to_owned(),
        json!({
            "get": {
                "operationId": "sa3Operations",
                "summary": "List SA3 persisted operations",
                "parameters": [
                    {
                        "name": "limit",
                        "in": "query",
                        "required": false,
                        "description": "Maximum operations newest-first (default 50, clamped 1..200).",
                        "schema": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 }
                    }
                ],
                "responses": {
                    "200": json_response("Operations list", schema_ref("OperationsResponse")),
                    "400": json_response("Invalid limit", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/operations/{id}".to_owned(),
        json!({
            "get": {
                "operationId": "sa3Operation",
                "summary": "Read one SA3 persisted operation",
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": { "type": "integer", "format": "int64", "minimum": 1 }
                    }
                ],
                "responses": {
                    "200": json_response("Operation row", schema_ref("Operation")),
                    "400": json_response("Invalid operation id", error_ref()),
                    "404": json_response("Operation not found", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/events".to_owned(),
        json!({
            "get": {
                "operationId": "sa3Events",
                "summary": "List SA3 control-database events",
                "parameters": [
                    {
                        "name": "after",
                        "in": "query",
                        "required": false,
                        "description": "Return events with id greater than this value (default 0).",
                        "schema": { "type": "integer", "format": "int64", "minimum": 0, "default": 0 }
                    },
                    {
                        "name": "limit",
                        "in": "query",
                        "required": false,
                        "description": "Maximum events oldest-first (default 100, clamped 1..500).",
                        "schema": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 }
                    }
                ],
                "responses": {
                    "200": json_response("Events list", schema_ref("EventsResponse")),
                    "400": json_response("Invalid after/limit", error_ref()),
                    "500": json_response("Internal error", error_ref())
                }
            }
        }),
    );

    paths.insert(
        "/api/v1/openapi.json".to_owned(),
        json!({
            "get": {
                "operationId": "sa3OpenApi",
                "summary": "OpenAPI 3.0.3 document for the public SA3 API",
                "description": "Deterministic JSON document; repeated calls return identical bytes. Internal `/internal/v1/sa3/...` routes are intentionally not included.",
                "responses": {
                    "200": {
                        "description": "OpenAPI 3.0.3 document",
                        "content": {
                            "application/json": {
                                "schema": { "type": "object" }
                            }
                        }
                    }
                }
            }
        }),
    );

    let schemas = json!({
        "Sa3Health": {
            "type": "object",
            "additionalProperties": false,
            "required": ["status", "role", "version", "ok", "detail"],
            "properties": {
                "status": { "type": "string", "enum": ["ok", "degraded"] },
                "role": { "type": "string", "enum": ["sa3"] },
                "version": { "type": "string" },
                "ok": { "type": "boolean" },
                "detail": { "type": "string" }
            }
        },
        "Sa3TypedStatus": {
            "type": "object",
            "additionalProperties": false,
            "required": ["role", "name", "version", "health", "data", "selected_meeting", "capabilities", "links", "latest_operation"],
            "properties": {
                "role": { "type": "string", "enum": ["sa3"] },
                "name": { "type": "string" },
                "version": { "type": "string" },
                "health": {
                    "type": "object",
                    "required": ["ok", "detail", "degraded_reasons"],
                    "properties": {
                        "ok": { "type": "boolean" },
                        "detail": { "type": "string" },
                        "degraded_reasons": { "type": "array", "items": { "type": "string" } }
                    }
                },
                "data": {
                    "type": "object",
                    "required": ["updated_at", "counts"],
                    "properties": {
                        "updated_at": { "type": "string", "nullable": true },
                        "counts": {
                            "type": "object",
                            "additionalProperties": { "type": "integer", "format": "int64", "minimum": 0 }
                        }
                    }
                },
                "selected_meeting": {
                    "type": "object",
                    "nullable": true,
                    "properties": {
                        "meeting": { "$ref": "#/components/schemas/Sa3Meeting" },
                        "index_filename": { "type": "string" },
                        "rows": { "type": "integer", "minimum": 0 },
                        "columns": { "type": "integer", "minimum": 0 },
                        "source": { "$ref": "#/components/schemas/IndexSource" },
                        "cached": { "type": "boolean" },
                        "downloaded": { "type": "boolean" },
                        "fallback": { "type": "boolean" },
                        "manual_upload": { "type": "boolean" },
                        "warnings": { "type": "array", "items": { "type": "string" } },
                        "last_error": { "type": "string", "nullable": true }
                    }
                },
                "capabilities": { "type": "array", "items": { "type": "string" } },
                "links": {
                    "type": "object",
                    "properties": {
                        "home": { "type": "string" },
                        "meetings": { "type": "string" },
                        "filter_options": { "type": "string" },
                        "table": { "type": "string" },
                        "health": { "type": "string" },
                        "api_status": { "type": "string" },
                        "api_v1": { "type": "string" },
                        "internal": { "type": "string" },
                        "operations": { "type": "string" },
                        "events": { "type": "string" }
                    }
                },
                "latest_operation": {
                    "type": "object",
                    "nullable": true,
                    "properties": {
                        "id": { "type": "integer", "format": "int64" },
                        "kind": { "type": "string" },
                        "resource": { "type": "string", "nullable": true },
                        "status": { "type": "string" },
                        "created_at": { "type": "string" },
                        "started_at": { "type": "string", "nullable": true },
                        "finished_at": { "type": "string", "nullable": true },
                        "error": { "type": "string", "nullable": true }
                    }
                }
            }
        },
        "ErrorResponse": {
            "type": "object",
            "additionalProperties": true,
            "required": ["error", "message"],
            "properties": {
                "error": { "type": "string", "description": "Stable machine-readable error code." },
                "message": { "type": "string", "description": "Bounded human-readable message without tracebacks." },
                "resource": { "type": "string", "description": "Present on 409 locked errors." },
                "existing_operation": { "type": "integer", "format": "int64", "nullable": true }
            }
        },
        "Sa3Meeting": {
            "type": "object",
            "additionalProperties": false,
            "required": ["name", "number", "docs_ftp_path", "docs_https_url"],
            "properties": {
                "name": { "type": "string" },
                "number": { "type": "integer", "format": "int32", "nullable": true },
                "docs_ftp_path": { "type": "string" },
                "docs_https_url": { "type": "string" }
            }
        },
        "Sa3Tdoc": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "TDoc": { "type": "string" },
                "Agenda item": { "type": "string" },
                "Spec": { "type": "string" },
                "Title": { "type": "string" },
                "Source": { "type": "string" },
                "Type": { "type": "string" },
                "Agenda item description": { "type": "string" },
                "Release": { "type": "string" },
                "Current Version": { "type": "string" },
                "Related WIs": { "type": "string" },
                "TDoc Status": { "type": "string" },
                "Comment": { "type": "string" },
                "Status": { "type": "string" }
            }
        },
        "FilterOptions": {
            "type": "object",
            "additionalProperties": false,
            "required": ["agenda", "agenda_desc", "source", "type", "release", "spec", "status", "wi", "title"],
            "properties": {
                "agenda": { "type": "array", "items": { "type": "string" } },
                "agenda_desc": { "type": "array", "items": { "type": "string" } },
                "source": { "type": "array", "items": { "type": "string" } },
                "type": { "type": "array", "items": { "type": "string" } },
                "release": { "type": "array", "items": { "type": "string" } },
                "spec": { "type": "array", "items": { "type": "string" } },
                "status": { "type": "array", "items": { "type": "string" } },
                "wi": { "type": "array", "items": { "type": "string" } },
                "title": { "type": "array", "items": { "type": "string" } }
            }
        },
        "IndexSource": {
            "type": "string",
            "enum": ["remote", "manual", "fallback"]
        },
        "IndexManifest": {
            "type": "object",
            "additionalProperties": false,
            "required": ["schema_version", "meeting", "local_filename", "remote_filename", "remote_mtime", "size_bytes", "sha256", "updated_at", "source", "original_filename"],
            "properties": {
                "schema_version": { "type": "integer", "minimum": 1 },
                "meeting": { "type": "string" },
                "local_filename": { "type": "string" },
                "remote_filename": { "type": "string", "nullable": true },
                "remote_mtime": { "type": "string", "format": "date-time", "nullable": true },
                "size_bytes": { "type": "integer", "format": "int64", "minimum": 0 },
                "sha256": { "type": "string" },
                "updated_at": { "type": "string", "format": "date-time" },
                "source": { "$ref": "#/components/schemas/IndexSource" },
                "original_filename": { "type": "string", "nullable": true }
            }
        },
        "IndexSummary": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meeting", "local_filename", "remote_filename", "remote_mtime", "size_bytes", "sha256", "updated_at", "source", "original_filename"],
            "properties": {
                "meeting": { "type": "string" },
                "local_filename": { "type": "string" },
                "remote_filename": { "type": "string", "nullable": true },
                "remote_mtime": { "type": "string", "format": "date-time", "nullable": true },
                "size_bytes": { "type": "integer", "format": "int64", "minimum": 0 },
                "sha256": { "type": "string" },
                "updated_at": { "type": "string", "format": "date-time" },
                "source": { "$ref": "#/components/schemas/IndexSource" },
                "original_filename": { "type": "string", "nullable": true }
            }
        },
        "IndexesResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["indexes", "count"],
            "properties": {
                "indexes": { "type": "array", "items": schema_ref("IndexSummary") },
                "count": { "type": "integer", "minimum": 0 }
            }
        },
        "CachedIndexResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meeting", "index_filename", "manifest", "headers", "row_count", "filter_options"],
            "properties": {
                "meeting": schema_ref("Sa3Meeting"),
                "index_filename": { "type": "string" },
                "manifest": schema_ref("IndexManifest"),
                "headers": { "type": "array", "items": { "type": "string" } },
                "row_count": { "type": "integer", "minimum": 0 },
                "filter_options": schema_ref("FilterOptions")
            }
        },
        "IndexOperationResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "meeting", "index_filename", "manifest", "headers", "row_count", "cached", "downloaded", "fallback", "manual_upload", "remote_filename", "remote_mtime", "warnings", "last_error"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64" },
                "meeting": schema_ref("Sa3Meeting"),
                "index_filename": { "type": "string" },
                "manifest": schema_ref("IndexManifest"),
                "headers": { "type": "array", "items": { "type": "string" } },
                "row_count": { "type": "integer", "minimum": 0 },
                "cached": { "type": "boolean" },
                "downloaded": { "type": "boolean" },
                "fallback": { "type": "boolean" },
                "manual_upload": { "type": "boolean" },
                "remote_filename": { "type": "string", "nullable": true },
                "remote_mtime": { "type": "string", "format": "date-time", "nullable": true },
                "warnings": { "type": "array", "items": { "type": "string" } },
                "last_error": { "type": "string", "nullable": true }
            }
        },
        "RemoveIndexResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "meeting", "removed", "cleared_selection"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64" },
                "meeting": { "type": "string" },
                "removed": { "type": "boolean" },
                "cleared_selection": { "type": "boolean" }
            }
        },
        "MeetingsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meetings", "count", "cached"],
            "properties": {
                "meetings": { "type": "array", "items": schema_ref("Sa3Meeting") },
                "count": { "type": "integer", "minimum": 0 },
                "cached": { "type": "boolean" },
                "operation_id": { "type": "integer", "format": "int64", "nullable": true },
                "limit": { "type": "integer", "minimum": 0, "nullable": true },
                "refreshed_at": { "type": "string", "format": "date-time", "nullable": true },
                "fallback": { "type": "boolean", "nullable": true },
                "last_error": { "type": "string", "nullable": true }
            }
        },
        "RefreshRequest": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "limit": { "type": "integer", "minimum": 0 },
                "_csrf": { "type": "string" }
            }
        },
        "RefreshOperationResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "meetings", "count", "limit", "refreshed_at", "fallback", "last_error"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64" },
                "meetings": { "type": "array", "items": schema_ref("Sa3Meeting") },
                "count": { "type": "integer", "minimum": 0 },
                "limit": { "type": "integer", "minimum": 0 },
                "refreshed_at": { "type": "string", "format": "date-time" },
                "fallback": { "type": "boolean" },
                "last_error": { "type": "string", "nullable": true }
            }
        },
        "CsrfBody": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "_csrf": { "type": "string" }
            }
        },
        "FilterOptionsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meeting", "filter_options"],
            "properties": {
                "meeting": { "type": "string" },
                "filter_options": schema_ref("FilterOptions")
            }
        },
        "FilterRequest": {
            "type": "object",
            "additionalProperties": false,
            "required": ["filter"],
            "properties": {
                "filter": { "type": "string" }
            }
        },
        "FilterRowsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meeting", "filter", "path", "count", "rows"],
            "properties": {
                "meeting": { "type": "string" },
                "filter": { "type": "string" },
                "path": { "type": "string", "enum": ["identity", "boolean", "simple_or", "simple_and_fallback"] },
                "count": { "type": "integer", "minimum": 0 },
                "rows": { "type": "array", "items": schema_ref("Sa3Tdoc") }
            }
        },
        "TableSelection": {
            "oneOf": [
                { "type": "string", "enum": ["all", "own", "others"] },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["company"],
                    "properties": { "company": { "type": "string" } }
                }
            ]
        },
        "SortColumn": {
            "type": "object",
            "additionalProperties": false,
            "required": ["column"],
            "properties": {
                "column": { "type": "string" },
                "descending": { "type": "boolean", "default": false }
            }
        },
        "TableContext": {
            "type": "string",
            "enum": ["all_documents", "filtered"]
        },
        "TableRequest": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "meeting": { "type": "string", "description": "Internal API only; the public path parameter takes precedence." },
                "filter": { "type": "string", "nullable": true },
                "selection": schema_ref("TableSelection"),
                "title": { "type": "string", "nullable": true },
                "context": schema_ref("TableContext"),
                "sort": { "type": "array", "items": schema_ref("SortColumn"), "nullable": true },
                "group_by": { "type": "string", "nullable": true },
                "save": { "type": "boolean", "default": false },
                "filename": { "type": "string", "nullable": true, "description": "Safe relative filename below the downloads directory." },
                "_csrf": { "type": "string" }
            }
        },
        "TableResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meeting", "title", "count", "markdown"],
            "properties": {
                "meeting": { "type": "string" },
                "title": { "type": "string" },
                "count": { "type": "integer", "minimum": 0 },
                "markdown": { "type": "string" },
                "saved_path": { "type": "string", "nullable": true, "description": "Relative path below the downloads directory when save=true." },
                "operation_id": { "type": "integer", "format": "int64", "nullable": true }
            }
        },
        "SearchResult": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "title", "text", "url", "meeting", "tdoc", "source", "spec", "agenda_item", "type", "release", "current_version", "related_wis", "tdoc_status"],
            "properties": {
                "id": { "type": "string" },
                "title": { "type": "string" },
                "text": { "type": "string" },
                "url": { "type": "string" },
                "meeting": { "type": "string" },
                "tdoc": { "type": "string" },
                "source": { "type": "string" },
                "spec": { "type": "string" },
                "agenda_item": { "type": "string" },
                "type": { "type": "string" },
                "release": { "type": "string" },
                "current_version": { "type": "string" },
                "related_wis": { "type": "string" },
                "tdoc_status": { "type": "string" }
            }
        },
        "SearchResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["query", "meeting", "limit", "total_matches", "truncated", "results"],
            "properties": {
                "query": { "type": "string" },
                "meeting": { "type": "string" },
                "limit": { "type": "integer", "minimum": 0 },
                "total_matches": { "type": "integer", "minimum": 0 },
                "truncated": { "type": "boolean" },
                "results": { "type": "array", "items": schema_ref("SearchResult") }
            }
        },
        "McpMeetingsResponse": {
            "type": "object",
            "additionalProperties": false,
            "description": "MCP `meetings` tool result: deterministic meeting folder names.",
            "required": ["meetings"],
            "properties": {
                "meetings": { "type": "array", "items": { "type": "string" } }
            }
        },
        "McpTableResponse": {
            "type": "object",
            "additionalProperties": false,
            "description": "MCP `table` tool result: rendered markdown in JSON (errors use `Error: <message>` with `isError: true`).",
            "required": ["table"],
            "properties": {
                "table": { "type": "string" }
            }
        },
        "McpSearchResponse": {
            "type": "object",
            "additionalProperties": false,
            "description": "MCP `search` tool result (errors add an `error` field with `isError: true`).",
            "required": ["results"],
            "properties": {
                "results": { "type": "array", "items": schema_ref("SearchResult") }
            }
        },
        "FetchOutcome": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "title", "text", "url", "meeting", "tdoc", "source", "spec", "agenda_item", "type", "agenda_description", "release", "current_version", "related_wis", "tdoc_status", "artifact_available", "artifact_filename", "artifact_path"],
            "properties": {
                "id": { "type": "string" },
                "title": { "type": "string" },
                "text": { "type": "string" },
                "url": { "type": "string" },
                "meeting": { "type": "string" },
                "tdoc": { "type": "string" },
                "source": { "type": "string" },
                "spec": { "type": "string" },
                "agenda_item": { "type": "string" },
                "type": { "type": "string" },
                "agenda_description": { "type": "string" },
                "release": { "type": "string" },
                "current_version": { "type": "string" },
                "related_wis": { "type": "string" },
                "tdoc_status": { "type": "string" },
                "artifact_available": { "type": "boolean" },
                "artifact_filename": { "type": "string", "nullable": true },
                "artifact_path": { "type": "string", "nullable": true }
            }
        },
        "DownloadRequest": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "meeting": { "type": "string", "description": "Internal API only; the public path parameter takes precedence." },
                "tdocs": {
                    "type": "array",
                    "nullable": true,
                    "items": {
                        "oneOf": [
                            { "type": "string", "description": "TDoc id." },
                            schema_ref("Sa3Tdoc")
                        ]
                    }
                },
                "filter": { "type": "string", "nullable": true },
                "force": { "type": "boolean", "default": false },
                "skip_unchanged": { "type": "boolean", "default": true },
                "max_bytes": { "type": "integer", "format": "int64", "minimum": 1, "nullable": true },
                "dry_run": { "type": "boolean", "default": false },
                "_csrf": { "type": "string" }
            }
        },
        "DownloadPlanItem": {
            "type": "object",
            "additionalProperties": false,
            "required": ["tdoc", "selected_extension", "remote_filename", "destination_filename", "present", "candidates", "available_candidates"],
            "properties": {
                "tdoc": { "type": "string" },
                "selected_extension": { "type": "string", "nullable": true },
                "remote_filename": { "type": "string", "nullable": true },
                "destination_filename": { "type": "string", "nullable": true },
                "present": { "type": "boolean" },
                "candidates": { "type": "array", "items": { "type": "string" } },
                "available_candidates": { "type": "array", "items": { "type": "string" } }
            }
        },
        "DownloadPlanCounts": {
            "type": "object",
            "additionalProperties": false,
            "required": ["total", "present", "missing", "duplicates"],
            "properties": {
                "total": { "type": "integer", "minimum": 0 },
                "present": { "type": "integer", "minimum": 0 },
                "missing": { "type": "integer", "minimum": 0 },
                "duplicates": { "type": "integer", "minimum": 0 }
            }
        },
        "DownloadPlanResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["dry_run", "meeting", "items", "duplicates", "counts"],
            "properties": {
                "dry_run": { "type": "boolean", "enum": [true] },
                "meeting": { "type": "string" },
                "items": { "type": "array", "items": schema_ref("DownloadPlanItem") },
                "duplicates": { "type": "array", "items": { "type": "string" } },
                "counts": schema_ref("DownloadPlanCounts")
            }
        },
        "DownloadItemResult": {
            "type": "object",
            "additionalProperties": false,
            "required": ["tdoc", "extension", "remote_filename", "local_path", "bytes", "sha256", "status", "error"],
            "properties": {
                "tdoc": { "type": "string" },
                "extension": { "type": "string", "nullable": true },
                "remote_filename": { "type": "string", "nullable": true },
                "local_path": { "type": "string", "nullable": true },
                "bytes": { "type": "integer", "format": "int64", "minimum": 0, "nullable": true },
                "sha256": { "type": "string", "nullable": true },
                "status": { "type": "string", "enum": ["downloaded", "skipped", "missing", "failed"] },
                "error": { "type": "string", "nullable": true }
            }
        },
        "DownloadExecutionResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["dry_run", "operation_id", "destination_dir", "total", "downloaded", "skipped", "missing", "failed", "all_failed", "items"],
            "properties": {
                "dry_run": { "type": "boolean", "enum": [false] },
                "operation_id": { "type": "integer", "format": "int64" },
                "destination_dir": { "type": "string" },
                "total": { "type": "integer", "minimum": 0 },
                "downloaded": { "type": "integer", "minimum": 0 },
                "skipped": { "type": "integer", "minimum": 0 },
                "missing": { "type": "integer", "minimum": 0 },
                "failed": { "type": "integer", "minimum": 0 },
                "all_failed": { "type": "boolean" },
                "items": { "type": "array", "items": schema_ref("DownloadItemResult") }
            }
        },
        "DownloadResponse": {
            "oneOf": [
                schema_ref("DownloadPlanResponse"),
                schema_ref("DownloadExecutionResponse")
            ]
        },
        "Operation": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "kind", "resource", "status", "params_json", "result", "error", "requested_by", "owner_pid", "created_at", "started_at", "finished_at"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "kind": { "type": "string" },
                "resource": { "type": "string", "nullable": true },
                "status": { "type": "string", "enum": ["queued", "running", "succeeded", "failed", "interrupted", "cancelled"] },
                "params_json": { "type": "string", "nullable": true },
                "result": { "type": "string", "nullable": true },
                "error": { "type": "string", "nullable": true },
                "requested_by": { "type": "string", "nullable": true },
                "owner_pid": { "type": "integer", "format": "int64", "nullable": true },
                "created_at": { "type": "string", "format": "date-time" },
                "started_at": { "type": "string", "format": "date-time", "nullable": true },
                "finished_at": { "type": "string", "format": "date-time", "nullable": true }
            }
        },
        "OperationsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operations", "count"],
            "properties": {
                "operations": { "type": "array", "items": schema_ref("Operation") },
                "count": { "type": "integer", "minimum": 0 }
            }
        },
        "Event": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "kind", "source", "severity", "key", "payload", "operation_id", "created_at"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "kind": { "type": "string" },
                "source": { "type": "string" },
                "severity": { "type": "string", "enum": ["info", "warning", "error"] },
                "key": { "type": "string", "nullable": true },
                "payload": { "type": "object", "additionalProperties": true },
                "operation_id": { "type": "integer", "format": "int64", "nullable": true },
                "created_at": { "type": "string", "format": "date-time" }
            }
        },
        "EventsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["events", "count", "next_after"],
            "properties": {
                "events": { "type": "array", "items": schema_ref("Event") },
                "count": { "type": "integer", "minimum": 0 },
                "next_after": { "type": "integer", "format": "int64", "nullable": true }
            }
        }
    });

    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Glue SA3 API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Typed public SA3 Document Manager programmatic API under `/api/v1`. Read endpoints remain open; mutating operations require the operator session cookie and CSRF token. Errors use `{error, message}` with bounded messages. The separate `/internal/v1/sa3/...` API is mounted only on the internal Unix socket and is intentionally not documented here."
        },
        "servers": [{ "url": "/" }],
        "paths": Value::Object(paths),
        "components": {
            "schemas": schemas,
            "securitySchemes": {
                "operatorSession": {
                    "type": "apiKey",
                    "in": "cookie",
                    "name": "glue_session",
                    "description": "Operator session cookie; the cookie name is configurable via `[auth] cookie_name`."
                },
                "csrfHeader": {
                    "type": "apiKey",
                    "in": "header",
                    "name": "X-CSRF-Token",
                    "description": "Per-session CSRF token. JSON endpoints also accept `_csrf` in the request body; DELETE/upload accept `_csrf` query."
                }
            }
        },
        "x-mcp-tools": mcp_tools_metadata(),
        "x-internal-api": {
            "basePath": "/internal/v1/sa3",
            "mountedOn": "internal-listener-only",
            "documentedInPublicOpenApi": false
        }
    })
}

fn openapi_bytes() -> &'static Vec<u8> {
    static DOC: OnceLock<Vec<u8>> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::to_vec(&openapi_document()).expect("SA3 OpenAPI document serializes")
    })
}

async fn api_v1_openapi() -> Response {
    let mut response = Response::new(Body::from(openapi_bytes().clone()));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

// ---------------------------------------------------------------------------
// Routers
// ---------------------------------------------------------------------------

/// Public SA3 `/api/v1` routes; mounted only on the public SA3 router.
pub(crate) fn sa3_public_routes() -> Router<AppState> {
    let upload = Router::new()
        .route(
            "/api/v1/meetings/{meeting}/index/upload",
            post(api_v1_index_upload),
        )
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES));
    let json_routes = Router::new()
        .route("/api/v1/status", get(api_v1_status))
        .route("/api/v1/health", get(api_v1_health))
        .route("/api/v1/meetings", get(api_v1_meetings))
        .route("/api/v1/meetings/refresh", post(api_v1_meetings_refresh))
        .route("/api/v1/indexes", get(api_v1_indexes))
        .route(
            "/api/v1/meetings/{meeting}/index",
            get(api_v1_index_get)
                .post(api_v1_index_load)
                .delete(api_v1_index_delete),
        )
        .route("/api/v1/filter_options", get(api_v1_filter_options))
        .route(
            "/api/v1/meetings/{meeting}/filter_options",
            get(api_v1_meeting_filter_options),
        )
        .route(
            "/api/v1/meetings/{meeting}/filter",
            post(api_v1_meeting_filter),
        )
        .route(
            "/api/v1/meetings/{meeting}/tdocs",
            get(api_v1_meeting_tdocs),
        )
        .route(
            "/api/v1/meetings/{meeting}/table",
            post(api_v1_meeting_table),
        )
        .route("/api/v1/search", get(api_v1_search))
        .route("/api/v1/tdocs/{id}", get(api_v1_tdoc))
        .route(
            "/api/v1/meetings/{meeting}/downloads",
            post(api_v1_meeting_downloads),
        )
        .route("/api/v1/operations", get(api_v1_operations))
        .route("/api/v1/operations/{id}", get(api_v1_operation))
        .route("/api/v1/events", get(api_v1_events))
        .route("/api/v1/openapi.json", get(api_v1_openapi))
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES));
    json_routes.merge(upload)
}

/// Internal SA3 API routes; mounted only on the internal router.
pub(crate) fn sa3_internal_routes() -> Router<AppState> {
    Router::new()
        .route("/internal/v1/sa3/status", get(api_v1_status))
        .route("/internal/v1/sa3/health", get(api_v1_health))
        .route("/internal/v1/sa3/meetings", get(internal_sa3_meetings))
        .route(
            "/internal/v1/sa3/meetings/{meeting}/index",
            get(api_v1_index_get),
        )
        .route(
            "/internal/v1/sa3/filter_options",
            get(api_v1_filter_options),
        )
        .route("/internal/v1/sa3/table", post(internal_sa3_table))
        .route("/internal/v1/sa3/search", get(api_v1_search))
        .route("/internal/v1/sa3/tdocs/{id}", get(api_v1_tdoc))
        .route("/internal/v1/sa3/downloads", post(internal_sa3_downloads))
        .route("/internal/v1/sa3/operations", get(api_v1_operations))
        .route("/internal/v1/sa3/operations/{id}", get(api_v1_operation))
        .route("/internal/v1/sa3/events", get(api_v1_events))
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES))
}
