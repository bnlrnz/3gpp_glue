//! Meetings supervisor internal session-admin HTTP API (S7-09).
//!
//! These routes are mounted **only** on the internal router for
//! `Role::MeetingsSupervisor`. The internal Unix listener socket supplies the
//! access boundary; there is no service token or operator-auth/CSRF layer on
//! these endpoints. The public supervisor router intentionally stays a shell
//! until the public gateway lands in S7-13.
//!
//! # Routes (`/internal/v1/meetings`)
//!
//! * `GET    /status` — [`SupervisorStatusSummary`].
//! * `GET    /sessions?include_trashed=<bool>` — `{ "sessions": [...], "count": n }`.
//! * `POST   /sessions` — body [`CreateSessionRequest`]; `201 Created` with
//!   `{ session, password, share_path, share_url, started, start_error }`.
//!   This is one of only two responses that ever contains the plaintext
//!   one-time password, with `Cache-Control: no-store` and `Pragma: no-cache`.
//! * `GET    /sessions/{id_or_slug}` — [`glue_meetings::supervisor::models::SessionRecord`].
//! * `GET    /sessions/{id_or_slug}/status` — [`SessionStatusView`].
//! * `GET    /sessions/{id_or_slug}/logs?limit=<n>` — [`SessionLogView`];
//!   `limit` defaults to and is bounded by
//!   [`glue_meetings::supervisor::models::MAX_LOG_TAIL_BYTES`].
//! * `PATCH  /sessions/{id_or_slug}` — body [`EditSessionRequest`];
//!   [`EditSessionResult`] (redacted settings view).
//! * `POST   /sessions/{id_or_slug}/reset-credential` — `200 OK` with
//!   `{ session, password, share_path, share_url, restarted, restart_error }`.
//!   The new one-time password is shown only here, with no-store headers.
//! * `POST   /sessions/{id_or_slug}/start|stop|restart|retry` — [`SessionRecord`].
//! * `DELETE /sessions/{id_or_slug}` — [`DeleteSessionResult`] (trash only;
//!   central mail is never touched).
//! * `POST   /sessions/{id_or_slug}/purge` — body
//!   `{ "confirmation": "<exact slug>" }` (unknown fields rejected);
//!   [`PurgeSessionResult`]. Missing or wrong confirmation and active
//!   sessions map to `409 Conflict`; central mail is never deleted.
//! * `POST   /sessions/{id_or_slug}/sync|finalize|fetch|export` —
//!   [`SessionOperationResult`].
//!
//! # Errors, bodies and secrets
//!
//! Every error response is the typed
//! [`glue_meetings::api::ErrorResponse`] shape
//! `{ "error": "<code>", "message": "<bounded message>" }`. Messages are
//! bounded and never include one-time passwords, credential hashes or other
//! secrets. JSON request bodies are limited to 1 MiB (`413` when exceeded);
//! malformed JSON and unknown fields return `400`; invalid query values return
//! `400`. Blocking [`SupervisorRuntime`] calls run on
//! `tokio::task::spawn_blocking`.
//!
//! Status mapping: `NotFound` -> `404`; `Locked` -> `423`; `Conflict`,
//! credential errors and trash confirmation/state conflicts -> `409`;
//! `Invalid`, configuration and folder validation errors -> `422`;
//! `Unavailable` -> `503`; `OperationFailed`/lifecycle spawn failures -> `502`;
//! `Internal` -> `500`.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use glue_meetings::api::ErrorResponse;
use glue_meetings::runtime::bounded_message;
use glue_meetings::supervisor::api::{
    CreateSessionRequest, CreateSessionResult, EditSessionRequest, ResetCredentialResult,
    SessionOperationResult, SupervisorApiError,
};
use glue_meetings::supervisor::lifecycle::LifecycleError;
use glue_meetings::supervisor::models::{SessionSummary, MAX_LOG_TAIL_BYTES};
use glue_meetings::supervisor::runtime::SupervisorRuntime;
use glue_meetings::supervisor::trash::TrashError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

/// Maximum JSON request body accepted by the supervisor admin API.
const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
/// Default log tail byte limit.
const DEFAULT_LOG_LIMIT: usize = MAX_LOG_TAIL_BYTES;
/// Maximum accepted log tail byte limit.
const MAX_LOG_LIMIT: usize = MAX_LOG_TAIL_BYTES;

// ---------------------------------------------------------------------------
// Response and request models
// ---------------------------------------------------------------------------

/// Response body for `GET /internal/v1/meetings/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionSummary>,
    pub count: usize,
}

/// Response body for `POST /internal/v1/meetings/sessions`.
///
/// `password` is the one-time session credential and is returned exactly once
/// by this handler. The manual `Debug` implementation redacts it so it cannot
/// be logged accidentally.
#[derive(Serialize)]
pub struct CreateSessionResponse {
    pub session: SessionSummary,
    pub password: String,
    pub share_path: String,
    pub share_url: Option<String>,
    pub started: bool,
    pub start_error: Option<String>,
}

impl CreateSessionResponse {
    fn from_result(result: CreateSessionResult) -> Self {
        let CreateSessionResult {
            session,
            password,
            share_path,
            share_url,
            started,
            start_error,
        } = result;
        Self {
            session,
            password: password.expose_secret().to_owned(),
            share_path,
            share_url,
            started,
            start_error,
        }
    }
}

impl fmt::Debug for CreateSessionResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreateSessionResponse")
            .field("session", &self.session)
            .field("password", &"<redacted>")
            .field("share_path", &self.share_path)
            .field("share_url", &self.share_url)
            .field("started", &self.started)
            .field("start_error", &self.start_error)
            .finish()
    }
}

/// Response body for `POST /internal/v1/meetings/sessions/{id_or_slug}/reset-credential`.
///
/// `password` is the new one-time session credential and is returned exactly
/// once by this handler. The manual `Debug` implementation redacts it.
#[derive(Serialize)]
pub struct ResetCredentialResponse {
    pub session: SessionSummary,
    pub password: String,
    pub share_path: String,
    pub share_url: Option<String>,
    pub restarted: bool,
    pub restart_error: Option<String>,
}

impl ResetCredentialResponse {
    fn from_result(result: ResetCredentialResult) -> Self {
        let ResetCredentialResult {
            session,
            password,
            share_path,
            share_url,
            restarted,
            restart_error,
        } = result;
        Self {
            session,
            password: password.expose_secret().to_owned(),
            share_path,
            share_url,
            restarted,
            restart_error,
        }
    }
}

impl fmt::Debug for ResetCredentialResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResetCredentialResponse")
            .field("session", &self.session)
            .field("password", &"<redacted>")
            .field("share_path", &self.share_path)
            .field("share_url", &self.share_url)
            .field("restarted", &self.restarted)
            .field("restart_error", &self.restart_error)
            .finish()
    }
}

/// Request body for `POST /internal/v1/meetings/sessions/{id_or_slug}/purge`.
///
/// `confirmation` must exactly equal the session's public slug. A missing
/// field defaults to an empty string so it is rejected by the domain
/// confirmation check as a `409 Conflict`; unknown fields are rejected as
/// malformed input (`400 Bad Request`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PurgeRequest {
    pub confirmation: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SessionListQuery {
    include_trashed: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LogsQuery {
    limit: Option<String>,
}

// ---------------------------------------------------------------------------
// Error, body, query and response helpers
// ---------------------------------------------------------------------------

fn typed_error(status: StatusCode, code: &str, message: impl AsRef<str>) -> Response {
    let message = bounded_message(message.as_ref());
    (
        status,
        Json(ErrorResponse {
            error: code.to_owned(),
            message,
        }),
    )
        .into_response()
}

fn invalid_request(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn invalid_query(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::BAD_REQUEST, "invalid_query", message)
}

fn validation_failed(message: impl AsRef<str>) -> Response {
    typed_error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
        message,
    )
}

fn payload_too_large() -> Response {
    typed_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("request body exceeds {MAX_JSON_BODY_BYTES} bytes"),
    )
}

fn not_found(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::NOT_FOUND, "not_found", message)
}

fn conflict(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::CONFLICT, "conflict", message)
}

fn locked(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::LOCKED, "locked", message)
}

fn unavailable(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
}

fn operation_failed(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::BAD_GATEWAY, "operation_failed", message)
}

fn internal_error(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
}

fn task_error(error: tokio::task::JoinError) -> Response {
    internal_error(format!("supervisor task failed: {error}"))
}

fn now_utc() -> DateTime<Utc> {
    DateTime::<Utc>::from(SystemTime::now())
}

fn api_error(error: SupervisorApiError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        SupervisorApiError::NotFound(_) => not_found(message),
        SupervisorApiError::Conflict(_) => conflict(message),
        SupervisorApiError::Invalid(_) => validation_failed(message),
        SupervisorApiError::Locked(_) => locked(message),
        SupervisorApiError::Trash(error) => trash_error(error),
        SupervisorApiError::Credential(error) => {
            typed_error(StatusCode::CONFLICT, "conflict", error.to_string())
        }
        SupervisorApiError::Lifecycle(error) => lifecycle_error(error),
        SupervisorApiError::Config(error) => validation_failed(error.to_string()),
        SupervisorApiError::Folder(error) => validation_failed(error.to_string()),
        SupervisorApiError::Unavailable(_) => unavailable(message),
        SupervisorApiError::OperationFailed(_) => operation_failed(message),
        SupervisorApiError::Internal(_) => internal_error(message),
    }
}

fn trash_error(error: TrashError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        TrashError::SessionNotFound(_) => not_found(message),
        TrashError::Registry(inner) => api_error(SupervisorApiError::from(inner)),
        TrashError::ConfirmationMismatch { .. } => {
            typed_error(StatusCode::CONFLICT, "confirmation_mismatch", message)
        }
        TrashError::AlreadyTrashed { .. }
        | TrashError::NotTrashed { .. }
        | TrashError::MissingTrashPath { .. } => conflict(message),
        TrashError::InvalidPath { .. } => validation_failed(message),
        TrashError::StopHookFailed { .. } => operation_failed(message),
        _ => internal_error(message),
    }
}

fn lifecycle_error(error: LifecycleError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        LifecycleError::Registry(inner) => api_error(SupervisorApiError::from(inner)),
        LifecycleError::SessionNotFound { .. } => not_found(message),
        LifecycleError::SessionTrashed { .. }
        | LifecycleError::DesiredStopped { .. }
        | LifecycleError::AlreadyActive { .. }
        | LifecycleError::UnexpectedState { .. } => conflict(message),
        LifecycleError::Busy { .. } | LifecycleError::Lock(_) => locked(message),
        LifecycleError::Model(_) | LifecycleError::ConfigError { .. } => validation_failed(message),
        _ => operation_failed(message),
    }
}

fn runtime_for(state: &AppState) -> Result<Arc<SupervisorRuntime>, Response> {
    state.supervisor_runtime().cloned().ok_or_else(|| {
        typed_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "supervisor_runtime_unavailable",
            "supervisor runtime is not available",
        )
    })
}

async fn read_body(body: Result<Bytes, BytesRejection>) -> Result<Bytes, Response> {
    match body {
        Ok(bytes) if bytes.len() > MAX_JSON_BODY_BYTES => Err(payload_too_large()),
        Ok(bytes) => Ok(bytes),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            Err(payload_too_large())
        }
        Err(_) => Err(invalid_request("failed to read request body")),
    }
}

fn parse_required_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Response> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(invalid_request("request body must be a JSON object"));
    }
    serde_json::from_slice::<T>(bytes)
        .map_err(|error| invalid_request(format!("invalid JSON body: {error}")))
}

fn parse_optional_json<T: Default + DeserializeOwned>(bytes: &[u8]) -> Result<T, Response> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice::<T>(bytes)
        .map_err(|error| invalid_request(format!("invalid JSON body: {error}")))
}

fn parse_query<T: Default + DeserializeOwned>(raw: Option<String>) -> Result<T, Response> {
    match raw {
        None => Ok(T::default()),
        Some(raw) if raw.trim().is_empty() => Ok(T::default()),
        Some(raw) => serde_urlencoded::from_str::<T>(&raw)
            .map_err(|error| invalid_query(format!("invalid query string: {error}"))),
    }
}

fn parse_bool(raw: Option<&str>, default: bool, field: &str) -> Result<bool, Response> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(invalid_query(format!("{field} must be a boolean"))),
    }
}

fn parse_bounded_limit(
    raw: Option<&str>,
    default: usize,
    min: usize,
    max: usize,
    field: &str,
) -> Result<usize, Response> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let parsed = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| invalid_query(format!("{field} must be a non-negative integer")))?;
    if parsed < min || parsed > max {
        return Err(invalid_query(format!(
            "{field} must be between {min} and {max}"
        )));
    }
    Ok(parsed)
}

fn no_store_response<T: Serialize>(status: StatusCode, body: T) -> Response {
    let mut response = (status, Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /internal/v1/meetings/status`.
pub(crate) async fn supervisor_status(State(state): State<AppState>) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.status_summary()).await {
        Ok(Ok(summary)) => Json(summary).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `GET /internal/v1/meetings/sessions?include_trashed=<bool>`.
pub(crate) async fn supervisor_list_sessions(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let query: SessionListQuery = match parse_query(raw_query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let include_trashed =
        match parse_bool(query.include_trashed.as_deref(), false, "include_trashed") {
            Ok(value) => value,
            Err(response) => return response,
        };
    match tokio::task::spawn_blocking(move || runtime.list_sessions(include_trashed)).await {
        Ok(Ok(sessions)) => {
            let count = sessions.len();
            Json(SessionListResponse { sessions, count }).into_response()
        }
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions`.
pub(crate) async fn supervisor_create_session(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: CreateSessionRequest = match parse_required_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result =
        tokio::task::spawn_blocking(move || runtime.create_session(&request, now_utc())).await;
    match result {
        Ok(Ok(result)) => no_store_response(
            StatusCode::CREATED,
            CreateSessionResponse::from_result(result),
        ),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `GET /internal/v1/meetings/sessions/{id_or_slug}`.
pub(crate) async fn supervisor_get_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.get_session(&id_or_slug)).await {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `GET /internal/v1/meetings/sessions/{id_or_slug}/status`.
pub(crate) async fn supervisor_session_status(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.session_status(&id_or_slug)).await {
        Ok(Ok(status)) => Json(status).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `GET /internal/v1/meetings/sessions/{id_or_slug}/logs?limit=<n>`.
pub(crate) async fn supervisor_session_logs(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let query: LogsQuery = match parse_query(raw_query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let limit = match parse_bounded_limit(
        query.limit.as_deref(),
        DEFAULT_LOG_LIMIT,
        1,
        MAX_LOG_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.session_logs(&id_or_slug, limit)).await {
        Ok(Ok(logs)) => Json(logs).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `PATCH /internal/v1/meetings/sessions/{id_or_slug}`.
pub(crate) async fn supervisor_edit_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: EditSessionRequest = match parse_required_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || {
        runtime.edit_session(&id_or_slug, &request, now_utc())
    })
    .await
    {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// Body for `POST /internal/v1/meetings/sessions/{id_or_slug}/mail-tags`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionMailTagsRequest {
    meeting_tags: Vec<String>,
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/mail-tags`: update the
/// cached mail-filter tags after the session process saved them.
pub(crate) async fn supervisor_update_mail_tags(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: SessionMailTagsRequest = match parse_required_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || {
        runtime.update_session_mail_tags(&id_or_slug, &request.meeting_tags, now_utc())
    })
    .await
    {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/reset-credential`.
pub(crate) async fn supervisor_reset_credential(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.reset_credential(&id_or_slug, now_utc()))
        .await
    {
        Ok(Ok(result)) => {
            no_store_response(StatusCode::OK, ResetCredentialResponse::from_result(result))
        }
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/start`.
pub(crate) async fn supervisor_start_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.start_session(&id_or_slug, now_utc())).await {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/stop`.
pub(crate) async fn supervisor_stop_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.stop_session(&id_or_slug)).await {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/restart`.
pub(crate) async fn supervisor_restart_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.restart_session(&id_or_slug)).await {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/retry`.
pub(crate) async fn supervisor_retry_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.retry_session(&id_or_slug, now_utc())).await {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `DELETE /internal/v1/meetings/sessions/{id_or_slug}`.
pub(crate) async fn supervisor_delete_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || runtime.delete_session(&id_or_slug, now_utc())).await
    {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/purge`.
pub(crate) async fn supervisor_purge_session(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: PurgeRequest = match parse_optional_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let confirmation = request.confirmation;
    match tokio::task::spawn_blocking(move || {
        runtime.purge_session(&id_or_slug, &confirmation, now_utc())
    })
    .await
    {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

async fn trigger_operation<F>(state: AppState, id_or_slug: String, operation: F) -> Response
where
    F: FnOnce(&SupervisorRuntime, &str) -> Result<SessionOperationResult, SupervisorApiError>
        + Send
        + 'static,
{
    let runtime = match runtime_for(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || operation(&runtime, &id_or_slug)).await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => api_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/sync`.
pub(crate) async fn supervisor_trigger_sync(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    trigger_operation(state, id_or_slug, |runtime, id| runtime.trigger_sync(id)).await
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/finalize`.
pub(crate) async fn supervisor_trigger_finalize(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    trigger_operation(state, id_or_slug, |runtime, id| {
        runtime.trigger_finalize(id)
    })
    .await
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/fetch`.
pub(crate) async fn supervisor_trigger_fetch(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    trigger_operation(state, id_or_slug, |runtime, id| runtime.trigger_fetch(id)).await
}

/// `POST /internal/v1/meetings/sessions/{id_or_slug}/export`.
pub(crate) async fn supervisor_trigger_export(
    State(state): State<AppState>,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    trigger_operation(state, id_or_slug, |runtime, id| runtime.trigger_export(id)).await
}

/// Internal supervisor session-admin routes, mounted only on the internal
/// router for `Role::MeetingsSupervisor`.
pub(crate) fn supervisor_internal_routes() -> Router<AppState> {
    Router::new()
        .route("/internal/v1/meetings/status", get(supervisor_status))
        .route(
            "/internal/v1/meetings/sessions",
            get(supervisor_list_sessions).post(supervisor_create_session),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}",
            get(supervisor_get_session)
                .patch(supervisor_edit_session)
                .delete(supervisor_delete_session),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/mail-tags",
            post(supervisor_update_mail_tags),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/status",
            get(supervisor_session_status),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/logs",
            get(supervisor_session_logs),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/reset-credential",
            post(supervisor_reset_credential),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/start",
            post(supervisor_start_session),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/stop",
            post(supervisor_stop_session),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/restart",
            post(supervisor_restart_session),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/retry",
            post(supervisor_retry_session),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/purge",
            post(supervisor_purge_session),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/sync",
            post(supervisor_trigger_sync),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/finalize",
            post(supervisor_trigger_finalize),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/fetch",
            post(supervisor_trigger_fetch),
        )
        .route(
            "/internal/v1/meetings/sessions/{id_or_slug}/export",
            post(supervisor_trigger_export),
        )
}
