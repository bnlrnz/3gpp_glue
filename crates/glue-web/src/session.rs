//! Mirko session HTTP router (S6-29).
//!
//! The session role has no public listener: the supervisor gateway or the
//! direct CLI runner serves this router over the session process's internal
//! Unix socket, stripping any public `/<slug>` prefix upstream. Internal
//! routes live at the root (`/`, `/login`, `/logout`, `/api/...`); browser
//! links, forms, assets and redirects emitted by the session UI/auth layer
//! include the configured `[meetings].session_prefix` (`/<slug>`), and the
//! session cookie is scoped to that path. Legacy direct sessions without a
//! prefix keep root-relative paths and `Path=/` cookies.
//!
//! # Auth and CSRF
//!
//! Every `/api/...` route requires an authenticated server-side session
//! (session cookie from `/login`) and returns `401` JSON otherwise. Every
//! mutation requires the session's CSRF token via `X-CSRF-Token`, the `_csrf`
//! query parameter, a JSON `_csrf` field (`POST /api/import/excel` has no JSON
//! body, so use the header or query). CSRF failures return `403` JSON. Generated
//! supervisor configs authenticate against `[meetings].credential_hash`
//! (PBKDF2-SHA256) without `[auth]`; legacy configs may still use `[auth]`.
//! Missing both credentials fails closed when the app is built. A credential
//! reset restarts the session process with a new hash and empty in-memory
//! session store, invalidating old passwords and cookies.
//!
//! # Compatibility
//!
//! The `/api/...` routes mirror legacy Mirko read/write JSON shapes where the
//! typed S6-20..28 models already match (`/api/meeting`, `/api/health`,
//! `/api/tdocs*`, `/api/drafts/{id}`, `/api/lineage`, `/api/lineage-views`,
//! `/api/mail*`, `/api/discovery`, `/api/conflicts`, `/api/log`,
//! `/api/notifications*`, `/api/sync/status`, `/api/export/markdown`,
//! `/api/finalize`, `/api/notes*`, `/api/assertions*`, `/api/status`,
//! `/api/hidden`, `/api/import/excel`). `/api/settings` exposes the redacted
//! `SettingsView` and accepts the nested typed `SettingsPatch` JSON; errors
//! use `{ "detail": ... }` (auth/CSRF helpers keep their `{ "error": ... }`
//! shape). Additive typed `/api/v1` models and OpenAPI are owned by S6-30.
//!
//! SSE `GET /api/events` streams live session control events from
//! `<folder>/operations.db`: an initial `event: ready` frame, then every
//! appended event as `id: <event id>\nevent: change\ndata: <Event JSON>\n\n`,
//! a `: keepalive` comment every 10s, and clean termination on client
//! disconnect. `?after=<id>` and `Last-Event-ID` resume after a cursor.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use glue_meetings::artifacts::{
    ArtifactError, ArtifactOpenRequest, ArtifactOpenService, ArtifactReadOptions, ArtifactService,
    ArtifactStream, DEFAULT_MAX_UPLOAD_BYTES,
};
use glue_meetings::config::MeetingConfig;
use glue_meetings::export::{render_markdown, ExportOptions, FinalizeOptions, FinalizeResult};
use glue_meetings::folder::{MeetingFolder, MeetingFolderError};
use glue_meetings::repository::assertions::{
    add_assertion, list_conflicts, resolve_conflict, set_assertion_state, Assertion,
    AssertionError, AssertionStatePatch, Conflict, NewAssertion, ResolveConflictRequest,
};
use glue_meetings::repository::collab::{
    discovery, log, notifications, sync_status, DiscoveryItem, DiscoveryQuery, NotificationItem,
    NotificationQuery, SyncStatus, SyncStatusQuery, UserAction, UserActionQuery,
};
use glue_meetings::repository::lineage::{lineage_in_db, LineageQuery, LineageResponse};
use glue_meetings::repository::mutations::{
    add_note, delete_note, mark_notifications_seen, set_node_hidden, set_node_status, set_tracked,
    update_note, MutationError, NodeStatus, DEFAULT_NOTE_SOURCE,
};
use glue_meetings::repository::tdocs::{
    find_tdoc, get_draft, get_mail_in_folder, list_mail, list_tdocs, timeline, DraftDetail,
    MailDetail, MailListQuery, MailSummary, NoteSummary, TdocDetail, TdocListQuery, TdocReadError,
    TimelineEvent, DEFAULT_MAIL_LIMIT, MAX_MAIL_LIMIT,
};
use glue_meetings::runtime::{bounded_message, MeetingOpsError, SessionRuntime};
use glue_meetings::scheduler::{
    current_interval_with_mode, meeting_is_active, meeting_is_active_local, LocalDateTime,
    SchedulerError,
};
use glue_meetings::settings::{
    list_lineage_views, replace_lineage_views, update_settings_view, LineageViewsUpdate,
    SettingsError, SettingsPatch, SettingsView,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio_stream::wrappers::ReceiverStream;

use crate::auth;
use crate::state::AppState;
use crate::templates::APP_VERSION;

const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
const MAX_EXPORT_BYTES: usize = 32 * 1024 * 1024;
const MAX_NOTIFICATION_REFS: usize = 500;
const SSE_POLL_INTERVAL: Duration = Duration::from_millis(150);
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const SSE_CHANNEL_CAPACITY: usize = 32;
const SSE_EVENT_BATCH_LIMIT: usize = 100;
const ARTIFACT_STREAM_CHANNEL_CAPACITY: usize = 8;

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Root-level router mounted on the session role's internal listener.
pub(crate) fn session_routes() -> Router<AppState> {
    Router::new()
        .merge(crate::session_ui::session_ui_routes())
        .route("/login", get(auth::login_page).post(auth::login_submit))
        .route("/logout", post(auth::logout))
        .route("/internal/v1/supervisor/sync", post(supervisor_sync))
        .route(
            "/internal/v1/supervisor/finalize",
            post(supervisor_finalize),
        )
        .route("/internal/v1/supervisor/fetch", post(supervisor_fetch))
        .route("/internal/v1/supervisor/export", post(supervisor_export))
        .merge(crate::routes::static_routes())
        .route("/api/session", get(api_session))
        .route("/api/meeting", get(api_meeting))
        .route("/api/health", get(api_health))
        .route("/api/tdocs", get(api_tdocs))
        .route("/api/tdocs/{tdoc_number}", get(api_tdoc))
        .route("/api/tdocs/{tdoc_number}/timeline", get(api_timeline))
        .route("/api/tdocs/{tdoc_number}/fetch", post(api_fetch_tdoc))
        .route(
            "/api/tdocs/{tdoc_number}/track",
            post(api_track_tdoc).delete(api_untrack_tdoc),
        )
        .route("/api/drafts/{artifact_id}", get(api_draft))
        .route("/api/lineage", get(api_lineage))
        .route(
            "/api/lineage-views",
            get(api_lineage_views).put(api_put_lineage_views),
        )
        .route("/api/mail", get(api_mail))
        .route("/api/mail/{email_id}", get(api_mail_detail))
        .route("/api/discovery", get(api_discovery))
        .route("/api/conflicts", get(api_conflicts))
        .route(
            "/api/conflicts/{conflict_id}/resolve",
            post(api_resolve_conflict),
        )
        .route("/api/log", get(api_log))
        .route("/api/notifications", get(api_notifications))
        .route("/api/notifications/seen", post(api_notifications_seen))
        .route("/api/assertions", post(api_add_assertion))
        .route("/api/assertions/{assertion_id}", patch(api_patch_assertion))
        .route("/api/notes", post(api_add_note))
        .route(
            "/api/notes/{note_id}",
            patch(api_patch_note).delete(api_delete_note),
        )
        // Legacy GET /api/status must stay absent on the internal session
        // socket (status manifest is on /internal/v1/status); only the node
        // status mutation lives here.
        .route("/api/status", get(api_status_not_found).put(api_put_status))
        .route("/api/hidden", put(api_put_hidden))
        .route("/api/sync", post(api_sync))
        .route("/api/sync/status", get(api_sync_status))
        .route("/api/settings", get(api_get_settings).put(api_put_settings))
        .route("/api/import/excel", post(api_import_excel))
        .route("/api/export/markdown", get(api_export_markdown))
        .route("/api/finalize", post(api_finalize))
        .route("/api/artifacts/{artifact_id}", get(api_artifact_stream))
        .route("/api/artifacts/{artifact_id}/open", get(api_artifact_open))
        .route("/api/events", get(api_events))
        .merge(crate::session_api::session_api_routes())
        .layer(DefaultBodyLimit::max(DEFAULT_MAX_UPLOAD_BYTES as usize))
}

async fn api_status_not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

async fn supervisor_sync(State(state): State<AppState>) -> Response {
    supervisor_session_operation(state, "sync").await
}

async fn supervisor_finalize(State(state): State<AppState>) -> Response {
    supervisor_session_operation(state, "finalize").await
}

async fn supervisor_fetch(State(state): State<AppState>) -> Response {
    supervisor_session_operation(state, "fetch").await
}

async fn supervisor_export(State(state): State<AppState>) -> Response {
    supervisor_session_operation(state, "export").await
}

async fn supervisor_session_operation(state: AppState, operation: &'static str) -> Response {
    let Some(runtime) = state.session_runtime().cloned() else {
        return detail_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "session runtime is not available",
        );
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, MeetingOpsError> {
        match operation {
            "sync" | "fetch" => {
                let outcome = runtime.sync_now()?;
                Ok(json!({
                    "operation_id": outcome.operation_id,
                    "outcome": outcome.outcome,
                }))
            }
            "finalize" => {
                let outcome = runtime.finalize(&FinalizeOptions::default(), None)?;
                Ok(json!({
                    "operation_id": outcome.operation_id,
                    "outcome": outcome.outcome,
                }))
            }
            "export" => {
                let outcome = runtime.export_markdown(&ExportOptions::default(), None)?;
                Ok(json!({
                    "operation_id": outcome.operation_id,
                    "outcome": {
                        "relative_path": outcome.outcome.relative_path,
                        "bytes": outcome.outcome.markdown.len(),
                    },
                }))
            }
            _ => Err(MeetingOpsError::InvalidInput(
                "unknown supervisor operation".to_owned(),
            )),
        }
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => ops_error(error),
        Err(error) => detail_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Errors, auth, query and body helpers
// ---------------------------------------------------------------------------

fn detail_error(status: StatusCode, message: impl AsRef<str>) -> Response {
    let message: String = message.as_ref().chars().take(2048).collect();
    (status, Json(json!({ "detail": message }))).into_response()
}

fn tdoc_read_error(error: TdocReadError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        TdocReadError::NotFound { .. } => detail_error(StatusCode::NOT_FOUND, message),
        _ => detail_error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

fn folder_error(error: MeetingFolderError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MeetingFolderError::Config(_) => detail_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        _ => detail_error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

fn db_error(error: glue_meetings::db::MirkoDbError) -> Response {
    folder_error(error.into())
}

fn settings_error(error: SettingsError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        SettingsError::Folder(_) => detail_error(StatusCode::INTERNAL_SERVER_ERROR, message),
        _ => detail_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    }
}

fn mutation_error(error: MutationError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MutationError::NotFound { .. } => detail_error(StatusCode::NOT_FOUND, message),
        MutationError::EmptyNoteBody
        | MutationError::InvalidStatus { .. }
        | MutationError::InvalidTargetKind { .. }
        | MutationError::InvalidTargetRef { .. } => {
            detail_error(StatusCode::UNPROCESSABLE_ENTITY, message)
        }
        MutationError::Sqlite(_) => {
            detail_error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

fn assertion_error(error: AssertionError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        AssertionError::NotFound { .. } => detail_error(StatusCode::NOT_FOUND, message),
        AssertionError::ConflictNotOpen { .. } => detail_error(StatusCode::CONFLICT, message),
        AssertionError::Mutation(error) => mutation_error(error),
        AssertionError::Sqlite(_) | AssertionError::Agenda(_) => {
            detail_error(StatusCode::INTERNAL_SERVER_ERROR, message)
        }
        AssertionError::InvalidSubjectKind { .. }
        | AssertionError::InvalidPredicate { .. }
        | AssertionError::InvalidObjectKind { .. }
        | AssertionError::InvalidConfidence { .. }
        | AssertionError::EmptyField { .. }
        | AssertionError::SelfLink { .. }
        | AssertionError::MissingDecisionValue
        | AssertionError::DecisionObjectNotAllowed
        | AssertionError::UnknownResolution { .. }
        | AssertionError::InvalidRepair { .. }
        | AssertionError::InvalidTransition { .. }
        | AssertionError::UnsupportedDiscoveryKind { .. }
        | AssertionError::InvalidPromotion { .. } => {
            detail_error(StatusCode::UNPROCESSABLE_ENTITY, message)
        }
    }
}

fn ops_error(error: MeetingOpsError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MeetingOpsError::Locked {
            resource,
            existing_operation,
        } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "locked",
                "detail": message,
                "resource": resource,
                "existing_operation": existing_operation,
            })),
        )
            .into_response(),
        MeetingOpsError::InvalidConfig(_) | MeetingOpsError::InvalidInput(_) => {
            detail_error(StatusCode::BAD_REQUEST, message)
        }
        MeetingOpsError::Agenda(_) => detail_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        _ => detail_error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

fn artifact_error(error: ArtifactError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        ArtifactError::NotFound { .. } => detail_error(StatusCode::NOT_FOUND, message),
        ArtifactError::MissingBlob { .. } => {
            detail_error(StatusCode::NOT_FOUND, "artifact blob is not cached")
        }
        ArtifactError::TooLarge { .. } => detail_error(StatusCode::PAYLOAD_TOO_LARGE, message),
        ArtifactError::OpenDenied { .. } | ArtifactError::UnsafePath { .. } => {
            detail_error(StatusCode::FORBIDDEN, message)
        }
        ArtifactError::InvalidRequest(_) => detail_error(StatusCode::BAD_REQUEST, message),
        ArtifactError::AlreadyExists { .. } => detail_error(StatusCode::CONFLICT, message),
        ArtifactError::CorruptBlob { .. } => detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "artifact blob is corrupt",
        ),
        ArtifactError::Io { .. } => {
            detail_error(StatusCode::INTERNAL_SERVER_ERROR, "artifact storage error")
        }
        ArtifactError::Folder(_)
        | ArtifactError::Db(_)
        | ArtifactError::Sqlite(_)
        | ArtifactError::Blob(_)
        | ArtifactError::Containment(_)
        | ArtifactError::Json(_) => detail_error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

fn session_runtime(state: &AppState) -> Result<Arc<SessionRuntime>, Response> {
    state.session_runtime().cloned().ok_or_else(|| {
        detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "session runtime is not available",
        )
    })
}

fn current_config(folder: &MeetingFolder) -> Result<MeetingConfig, Response> {
    folder
        .load_config()
        .map(|loaded| loaded.config)
        .map_err(folder_error)
}

async fn blocking_response<F>(work: F) -> Response
where
    F: FnOnce() -> Result<Response, Response> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(response)) => response,
        Ok(Err(response)) => response,
        Err(error) => detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("session task failed: {error}"),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
struct CsrfQuery {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn read_body(body: Result<Bytes, BytesRejection>, limit: usize) -> Result<Bytes, Response> {
    match body {
        Ok(bytes) if bytes.len() > limit => Err(detail_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds {limit} bytes"),
        )),
        Ok(bytes) => Ok(bytes),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(detail_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds {limit} bytes"),
        )),
        Err(_) => Err(detail_error(
            StatusCode::BAD_REQUEST,
            "failed to read request body",
        )),
    }
}

async fn read_json_object(
    body: Result<Bytes, BytesRejection>,
    limit: usize,
) -> Result<Map<String, Value>, Response> {
    let bytes = read_body(body, limit).await?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "request body must be a JSON object",
        ));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
        detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid JSON body: {error}"),
        )
    })?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "request body must be a JSON object",
        )),
    }
}

fn take_csrf(object: &mut Map<String, Value>) -> Result<Option<String>, Response> {
    match object.remove("_csrf") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(token)) if !token.is_empty() => Ok(Some(token)),
        Some(_) => Err(detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "_csrf must be a non-empty string",
        )),
    }
}

fn parse_bool_param(value: Option<&str>, default: bool, field: &str) -> Result<bool, Response> {
    let Some(raw) = value else {
        return Ok(default);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{field} must be a boolean"),
        )),
    }
}

fn parse_optional_bool_param(value: Option<&str>, field: &str) -> Result<Option<bool>, Response> {
    match value {
        None => Ok(None),
        Some(raw) => parse_bool_param(Some(raw), false, field).map(Some),
    }
}

fn parse_limit_param(
    value: Option<&str>,
    default: i64,
    min: i64,
    max: i64,
    field: &str,
) -> Result<i64, Response> {
    let Some(raw) = value else {
        return Ok(default);
    };
    let parsed = raw.trim().parse::<i64>().map_err(|_| {
        detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{field} must be an integer"),
        )
    })?;
    if parsed < min || parsed > max {
        return Err(detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{field} must be between {min} and {max}"),
        ));
    }
    Ok(parsed)
}

fn parse_path_id(raw: &str, field: &str) -> Result<i64, Response> {
    raw.trim().parse::<i64>().map_err(|_| {
        detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{field} must be an integer"),
        )
    })
}

fn require_json<T: serde::de::DeserializeOwned>(object: Map<String, Value>) -> Result<T, Response> {
    serde_json::from_value(Value::Object(object)).map_err(|error| {
        detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid request body: {error}"),
        )
    })
}

// ---------------------------------------------------------------------------
// Session / meeting / health
// ---------------------------------------------------------------------------

async fn api_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let config = match current_config(runtime.folder()) {
        Ok(config) => config,
        Err(response) => return response,
    };
    let status = runtime.status();
    let csrf = auth::csrf_token(&state, &headers).unwrap_or_default();
    Json(json!({
        "authenticated": true,
        "csrf_token": csrf,
        "role": "session",
        "version": APP_VERSION,
        "meeting_id": config.meeting.id,
        "title": config.meeting.title,
        "finalized": status.finalized,
        "finalized_at": status.finalized_at,
        "export_path": status.export_path,
        "health": status.health,
        "sync": status.sync,
    }))
    .into_response()
}

#[derive(Debug, serde::Serialize)]
struct HoursResponse {
    start: String,
    end: String,
}

#[derive(Debug, serde::Serialize)]
struct MeetingResponse {
    schema_version: i64,
    id: String,
    title: String,
    timezone: String,
    days: Vec<String>,
    hours: HoursResponse,
    tdoc_series_prefix: String,
    source_kind: String,
    endpoint: String,
    bar_color: String,
}

async fn api_meeting(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let config = match current_config(runtime.folder()) {
        Ok(config) => config,
        Err(response) => return response,
    };
    let endpoint = config.source.endpoint_id();
    let bar_color = config.ui.bar_color.clone();
    Json(MeetingResponse {
        schema_version: config.schema_version,
        id: config.meeting.id,
        title: config.meeting.title,
        timezone: config.meeting.timezone,
        days: config.meeting.days,
        hours: HoursResponse {
            start: config.meeting.hours.start,
            end: config.meeting.hours.end,
        },
        tdoc_series_prefix: config.meeting.tdoc_series_prefix,
        source_kind: config.source.kind,
        endpoint,
        bar_color,
    })
    .into_response()
}

async fn api_health(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let config = match current_config(runtime.folder()) {
        Ok(config) => config,
        Err(response) => return response,
    };
    let database_ok = match runtime.folder().open_db_read_only() {
        Ok(connection) => connection.query_row("SELECT 1", [], |_| Ok(())).is_ok(),
        Err(_) => false,
    };
    if !database_ok {
        return detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "meeting database unavailable",
        );
    }
    let healthy = runtime.status().health.ok;
    Json(json!({
        "status": if healthy { "ok" } else { "degraded" },
        "meeting_id": config.meeting.id,
        "schema_version": config.schema_version,
        "database": "ok",
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Read models
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct TdocsQuery {
    agenda: Option<String>,
    #[serde(rename = "type")]
    tdoc_type: Option<String>,
    release: Option<String>,
    wi: Option<String>,
    source: Option<String>,
    state: Option<String>,
    tracked: Option<String>,
}

async fn api_tdocs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TdocsQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let tracked = match parse_optional_bool_param(query.tracked.as_deref(), "tracked") {
        Ok(tracked) => tracked,
        Err(response) => return response,
    };
    let list_query = TdocListQuery {
        agenda: query.agenda,
        tdoc_type: query.tdoc_type,
        release: query.release,
        wi: query.wi,
        source: query.source,
        state: query.state,
        tracked,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let rows = list_tdocs(&connection, &list_query).map_err(tdoc_read_error)?;
        Ok(Json(rows).into_response())
    })
    .await
}

async fn api_tdoc(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let detail: TdocDetail = find_tdoc(&connection, &tdoc_number)
            .map_err(tdoc_read_error)?
            .ok_or_else(|| detail_error(StatusCode::NOT_FOUND, "tdoc not found"))?;
        Ok(Json(detail).into_response())
    })
    .await
}

async fn api_timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let events: Vec<TimelineEvent> =
            timeline(&connection, &tdoc_number).map_err(tdoc_read_error)?;
        Ok(Json(events).into_response())
    })
    .await
}

async fn api_draft(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(artifact_id): AxumPath<String>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let artifact_id = match parse_path_id(&artifact_id, "artifact_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let detail: DraftDetail = get_draft(&connection, artifact_id).map_err(tdoc_read_error)?;
        Ok(Json(detail).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct LineageQueryParams {
    tracked: Option<String>,
    include_inactive: Option<String>,
    include_drafts: Option<String>,
}

async fn api_lineage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<LineageQueryParams>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let tracked = match parse_bool_param(params.tracked.as_deref(), false, "tracked") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let include_inactive = match parse_bool_param(
        params.include_inactive.as_deref(),
        false,
        "include_inactive",
    ) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let include_drafts =
        match parse_bool_param(params.include_drafts.as_deref(), false, "include_drafts") {
            Ok(value) => value,
            Err(response) => return response,
        };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let query = LineageQuery {
        tracked_only: tracked,
        include_inactive,
        include_drafts,
    };
    blocking_response(move || {
        let response: LineageResponse = lineage_in_db(&runtime.db(), &query).map_err(|error| {
            detail_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                bounded_message(&error.to_string()),
            )
        })?;
        Ok(Json(response).into_response())
    })
    .await
}

async fn api_lineage_views(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let views = list_lineage_views(runtime.folder()).map_err(settings_error)?;
        Ok(Json(views.to_json_value()).into_response())
    })
    .await
}

async fn api_put_lineage_views(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let update = match LineageViewsUpdate::from_json_value(&Value::Object(object)) {
        Ok(update) => update,
        Err(error) => return settings_error(error),
    };
    blocking_response(move || {
        let views = replace_lineage_views(runtime.folder(), &update).map_err(settings_error)?;
        Ok(Json(views.to_json_value()).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct MailQuery {
    tdoc: Option<String>,
    agenda: Option<String>,
    q: Option<String>,
    limit: Option<String>,
}

async fn api_mail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MailQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let limit = match parse_limit_param(
        query.limit.as_deref(),
        DEFAULT_MAIL_LIMIT,
        1,
        MAX_MAIL_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let list_query = MailListQuery {
        tdoc: query.tdoc,
        agenda: query.agenda,
        q: query.q,
        limit,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let rows: Vec<MailSummary> =
            list_mail(&connection, &list_query).map_err(tdoc_read_error)?;
        Ok(Json(rows).into_response())
    })
    .await
}

async fn api_mail_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(email_id): AxumPath<String>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let email_id = match parse_path_id(&email_id, "email_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let detail: MailDetail =
            get_mail_in_folder(runtime.folder(), email_id).map_err(tdoc_read_error)?;
        Ok(Json(detail).into_response())
    })
    .await
}

async fn api_discovery(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let items: Vec<DiscoveryItem> = discovery(&runtime.db(), &DiscoveryQuery::legacy())
            .map_err(|error| {
                detail_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    bounded_message(&error.to_string()),
                )
            })?;
        Ok(Json(items).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct ConflictsQuery {
    status: Option<String>,
}

async fn api_conflicts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ConflictsQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let status_filter: Option<String> = match query.status.as_deref() {
        None => Some("open".to_owned()),
        Some("") | Some("all") => None,
        Some(value) => Some(value.to_owned()),
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let conflicts: Vec<Conflict> =
            list_conflicts(&connection, status_filter.as_deref()).map_err(assertion_error)?;
        Ok(Json(conflicts).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct LimitQuery {
    limit: Option<String>,
}

async fn api_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LimitQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let limit = match parse_limit_param(query.limit.as_deref(), 100, 1, 500, "limit") {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let action_query = UserActionQuery {
        limit: usize::try_from(limit).unwrap_or(100),
        ..UserActionQuery::default()
    };
    blocking_response(move || {
        let rows: Vec<UserAction> = log(&runtime.db(), &action_query).map_err(|error| {
            detail_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                bounded_message(&error.to_string()),
            )
        })?;
        Ok(Json(rows).into_response())
    })
    .await
}

async fn api_notifications(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LimitQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let limit = match parse_limit_param(query.limit.as_deref(), 100, 1, 500, "limit") {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let notification_query = NotificationQuery {
        limit: usize::try_from(limit).unwrap_or(100),
        only_unseen: false,
    };
    blocking_response(move || {
        let items: Vec<NotificationItem> = notifications(&runtime.db(), &notification_query)
            .map_err(|error| {
                detail_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    bounded_message(&error.to_string()),
                )
            })?;
        Ok(Json(items).into_response())
    })
    .await
}

async fn api_sync_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let config = current_config(runtime.folder())?;
        let now = runtime.now();
        let active = meeting_active(&config, now);
        let (interval_s, mode) = current_interval_with_mode(&config.poll, active);
        let query = SyncStatusQuery::new(config.source.endpoint_id(), interval_s, mode.as_str())
            .with_source_kind(config.source.kind.clone())
            .with_now(now);
        let status: SyncStatus = sync_status(&runtime.db(), &query).map_err(|error| {
            detail_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                bounded_message(&error.to_string()),
            )
        })?;
        Ok(Json(status).into_response())
    })
    .await
}

fn meeting_active(config: &MeetingConfig, now: DateTime<Utc>) -> bool {
    match meeting_is_active(&config.meeting, now) {
        Ok(active) => active,
        Err(SchedulerError::UnresolvedTimezone { .. }) => {
            meeting_is_active_local(&config.meeting, LocalDateTime::from_naive(now.naive_utc()))
                .unwrap_or(false)
        }
        Err(_) => false,
    }
}

async fn api_get_settings(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let loaded = runtime.folder().load_config().map_err(folder_error)?;
        let view = SettingsView::from_loaded(&loaded);
        Ok(Json(view.to_json_value()).into_response())
    })
    .await
}

async fn api_put_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let patch = match SettingsPatch::from_json_value(&Value::Object(object)) {
        Ok(patch) => patch,
        Err(error) => return settings_error(error),
    };
    blocking_response(move || {
        let view = update_settings_view(runtime.folder(), &patch).map_err(settings_error)?;
        Ok(Json(view.to_json_value()).into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------

async fn api_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    if let Err(response) = auth::require_csrf(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let outcome = runtime.sync_now().map_err(ops_error)?;
        Ok(Json(outcome.outcome).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct FetchQuery {
    lineage: Option<String>,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn api_fetch_tdoc(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
    Query(query): Query<FetchQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let lineage = match parse_bool_param(query.lineage.as_deref(), true, "lineage") {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = auth::require_csrf(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        {
            let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
            if find_tdoc(&connection, &tdoc_number)
                .map_err(tdoc_read_error)?
                .is_none()
            {
                return Err(detail_error(StatusCode::NOT_FOUND, "tdoc not found"));
            }
        }
        let options = glue_meetings::sync::FetchOptions::default().with_include_lineage(lineage);
        let outcome = runtime
            .fetch_tdoc(&tdoc_number, &options)
            .map_err(ops_error)?;
        let result = outcome.outcome;
        Ok(Json(json!({
            "tdoc_number": tdoc_number,
            "fetched": result.fetched.len(),
            "artifacts": result.fetched,
            "failures": result
                .failures
                .iter()
                .map(|failure| format!("{}: {}", failure.path, failure.error))
                .collect::<Vec<_>>(),
        }))
        .into_response())
    })
    .await
}

async fn set_tracked_response(
    state: AppState,
    headers: HeaderMap,
    query: CsrfQuery,
    tdoc_number: String,
    tracked: bool,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    if let Err(response) = auth::require_csrf(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let result =
            set_tracked(&connection, &tdoc_number, tracked, now).map_err(mutation_error)?;
        Ok(Json(json!({
            "tdoc_number": result.tdoc_number,
            "is_tracked": result.is_tracked,
        }))
        .into_response())
    })
    .await
}

async fn api_track_tdoc(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
) -> Response {
    set_tracked_response(state, headers, query, tdoc_number, true).await
}

async fn api_untrack_tdoc(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
) -> Response {
    set_tracked_response(state, headers, query, tdoc_number, false).await
}

#[derive(Debug, Deserialize)]
struct NodeStatusRequest {
    target_kind: String,
    target_ref: String,
    #[serde(default)]
    status: Option<NodeStatus>,
}

async fn api_put_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: NodeStatusRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let status = set_node_status(
            &connection,
            &request.target_kind,
            &request.target_ref,
            request.status,
            now,
        )
        .map_err(mutation_error)?;
        Ok(Json(json!({
            "target_kind": request.target_kind,
            "target_ref": request.target_ref,
            "status": status.map(NodeStatus::as_str),
        }))
        .into_response())
    })
    .await
}

#[derive(Debug, Deserialize)]
struct NodeHiddenRequest {
    target_kind: String,
    target_ref: String,
    hidden: bool,
}

async fn api_put_hidden(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: NodeHiddenRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let hidden = set_node_hidden(
            &connection,
            &request.target_kind,
            &request.target_ref,
            request.hidden,
            now,
        )
        .map_err(mutation_error)?;
        Ok(Json(json!({
            "target_kind": request.target_kind,
            "target_ref": request.target_ref,
            "hidden": hidden,
        }))
        .into_response())
    })
    .await
}

async fn api_add_assertion(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let input: NewAssertion = match require_json(object) {
        Ok(input) => input,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let result = add_assertion(&connection, &input, now).map_err(assertion_error)?;
        Ok((StatusCode::CREATED, Json(result.assertion)).into_response())
    })
    .await
}

async fn api_patch_assertion(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(assertion_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let assertion_id = match parse_path_id(&assertion_id, "assertion_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let patch: AssertionStatePatch = match require_json(object) {
        Ok(patch) => patch,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let updated: Assertion =
            set_assertion_state(&connection, assertion_id, &patch, now).map_err(assertion_error)?;
        Ok(Json(updated).into_response())
    })
    .await
}

async fn api_resolve_conflict(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conflict_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let conflict_id = match parse_path_id(&conflict_id, "conflict_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: ResolveConflictRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let conflict =
            resolve_conflict(&connection, conflict_id, &request, now).map_err(assertion_error)?;
        Ok(Json(conflict).into_response())
    })
    .await
}

#[derive(Debug, Deserialize)]
struct NoteRequest {
    target_kind: String,
    target_ref: String,
    body: String,
}

async fn api_add_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: NoteRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let note = add_note(
            &connection,
            &request.target_kind,
            &request.target_ref,
            &request.body,
            None,
            DEFAULT_NOTE_SOURCE,
            now,
        )
        .map_err(mutation_error)?;
        Ok((StatusCode::CREATED, Json(note)).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct NotePatch {
    #[serde(default)]
    body: Option<String>,
}

async fn api_patch_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(note_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let note_id = match parse_path_id(&note_id, "note_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let patch: NotePatch = match require_json(object) {
        Ok(patch) => patch,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let note: NoteSummary = update_note(&connection, note_id, patch.body.as_deref(), now)
            .map_err(mutation_error)?;
        Ok(Json(note).into_response())
    })
    .await
}

async fn api_delete_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(note_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let note_id = match parse_path_id(&note_id, "note_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Err(response) = auth::require_csrf(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        delete_note(&connection, note_id, now).map_err(mutation_error)?;
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

#[derive(Debug, Deserialize)]
struct NotificationSeenRequest {
    #[serde(default)]
    refs: Vec<String>,
}

async fn api_notifications_seen(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let mut object = match read_json_object(body, MAX_JSON_BODY_BYTES).await {
        Ok(object) => object,
        Err(response) => return response,
    };
    let body_token = match take_csrf(&mut object) {
        Ok(token) => token,
        Err(response) => return response,
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: NotificationSeenRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.refs.len() > MAX_NOTIFICATION_REFS {
        return detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("refs must contain at most {MAX_NOTIFICATION_REFS} entries"),
        );
    }
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let marked =
            mark_notifications_seen(&connection, &request.refs, now).map_err(mutation_error)?;
        Ok(Json(json!({ "marked": marked })).into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// Export / finalize / upload
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ExportQuery {
    tracked_only: Option<String>,
    agenda_item: Option<String>,
    include_lineage: Option<String>,
    include_timeline: Option<String>,
    include_artifacts: Option<String>,
    include_notes: Option<String>,
    include_meeting_notes: Option<String>,
    include_state: Option<String>,
    include_mail: Option<String>,
}

async fn api_export_markdown(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    macro_rules! bool_param {
        ($field:ident, $default:expr) => {
            match parse_bool_param(query.$field.as_deref(), $default, stringify!($field)) {
                Ok(value) => value,
                Err(response) => return response,
            }
        };
    }
    let options = ExportOptions {
        tracked_only: bool_param!(tracked_only, true),
        agenda_item: query.agenda_item.filter(|value| !value.is_empty()),
        include_lineage: bool_param!(include_lineage, true),
        include_timeline: bool_param!(include_timeline, true),
        include_artifacts: bool_param!(include_artifacts, true),
        include_notes: bool_param!(include_notes, true),
        include_meeting_notes: bool_param!(include_meeting_notes, true),
        include_state: bool_param!(include_state, true),
        include_mail: bool_param!(include_mail, false),
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let folder = MeetingFolder::open(runtime.folder().root()).map_err(folder_error)?;
        let markdown = render_markdown(&folder, &options, runtime.now()).map_err(|error| {
            detail_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                bounded_message(&error.to_string()),
            )
        })?;
        if markdown.len() > MAX_EXPORT_BYTES {
            return Err(detail_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "rendered markdown exceeds export limit",
            ));
        }
        let mut response = markdown.into_response();
        *response.status_mut() = StatusCode::OK;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        );
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"mirko-export.md\""),
        );
        Ok(response)
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct FinalizeQuery {
    include_mail: Option<String>,
    mirror: Option<String>,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn api_finalize(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FinalizeQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let bytes = match read_body(body, MAX_JSON_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let (options, body_token) = if bytes.iter().all(u8::is_ascii_whitespace) {
        let include_mail =
            match parse_bool_param(query.include_mail.as_deref(), false, "include_mail") {
                Ok(value) => value,
                Err(response) => return response,
            };
        let mirror = match parse_bool_param(query.mirror.as_deref(), true, "mirror") {
            Ok(value) => value,
            Err(response) => return response,
        };
        (
            FinalizeOptions {
                include_mail,
                mirror,
            },
            None,
        )
    } else {
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                return detail_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("invalid JSON body: {error}"),
                )
            }
        };
        let Value::Object(mut object) = value else {
            return detail_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "request body must be a JSON object",
            );
        };
        let body_token = match take_csrf(&mut object) {
            Ok(token) => token,
            Err(response) => return response,
        };
        let options: FinalizeOptions = match require_json(object) {
            Ok(options) => options,
            Err(response) => return response,
        };
        (options, body_token)
    };
    let token = body_token.or(query.csrf);
    if let Err(response) = auth::require_csrf(&state, &headers, token.as_deref()) {
        return response;
    }
    blocking_response(move || {
        let outcome = runtime.finalize(&options, None).map_err(ops_error)?;
        let result: FinalizeResult = outcome.outcome;
        Ok(Json(result).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct ExcelImportQuery {
    filename: Option<String>,
    force: Option<String>,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn api_import_excel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ExcelImportQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    if let Err(response) = auth::require_csrf(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let filename = match query.filename {
        Some(name) if !name.is_empty() => name,
        _ => {
            return detail_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "filename query parameter is required",
            )
        }
    };
    let basename = filename.rsplit('/').next().unwrap_or("");
    let lowercase = filename.to_ascii_lowercase();
    if basename != filename
        || filename.contains('\\')
        || filename.chars().any(char::is_control)
        || !(lowercase.ends_with(".xlsx") || lowercase.ends_with(".xls"))
    {
        return detail_error(
            StatusCode::BAD_REQUEST,
            "filename must be a plain .xlsx or .xls name",
        );
    }
    let force = match parse_bool_param(query.force.as_deref(), true, "force") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let bytes = match read_body(body, DEFAULT_MAX_UPLOAD_BYTES as usize).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    if bytes.is_empty() {
        return detail_error(StatusCode::BAD_REQUEST, "empty workbook");
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let outcome = runtime
            .upload_excel(&filename, &bytes, force)
            .map_err(ops_error)?;
        let result = outcome.outcome;
        let loaded = runtime.folder().load_config().map_err(folder_error)?;
        let mut config = loaded.config;
        config.paths.excel = filename.clone();
        runtime
            .folder()
            .update_config(&config)
            .map_err(folder_error)?;
        Ok(Json(json!({
            "status": result.status.as_str(),
            "path": filename,
            "row_count": result.row_count,
            "edge_count": result.edge_count,
            "issue_count": result.issue_count,
        }))
        .into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// Artifacts
// ---------------------------------------------------------------------------

fn content_disposition(filename: &str) -> String {
    let mut safe: String = filename
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(150)
        .collect();
    if safe.is_empty() {
        safe.push_str("artifact");
    }
    format!("attachment; filename=\"{safe}\"")
}

fn header_from_text(value: &str) -> HeaderValue {
    HeaderValue::from_str(value)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    start: u64,
    end: u64,
}

fn parse_byte_range(raw: &str, total: u64) -> Result<ByteRange, ()> {
    let raw = raw.trim();
    let Some(spec) = raw.strip_prefix("bytes=") else {
        return Err(());
    };
    if spec.contains(',') {
        return Err(());
    }
    let Some((start_part, end_part)) = spec.split_once('-') else {
        return Err(());
    };
    if total == 0 {
        return Err(());
    }
    let start_text = start_part.trim();
    let end_text = end_part.trim();
    if start_text.is_empty() {
        let suffix = end_text.parse::<u64>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let length = suffix.min(total);
        return Ok(ByteRange {
            start: total - length,
            end: total - 1,
        });
    }
    let start = start_text.parse::<u64>().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if end_text.is_empty() {
        total - 1
    } else {
        let parsed = end_text.parse::<u64>().map_err(|_| ())?;
        if parsed < start {
            return Err(());
        }
        parsed.min(total - 1)
    };
    Ok(ByteRange { start, end })
}

fn range_not_satisfiable(total: u64) -> Response {
    let mut response = detail_error(
        StatusCode::RANGE_NOT_SATISFIABLE,
        "invalid artifact byte range",
    );
    if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    response
}

async fn api_artifact_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(artifact_id): AxumPath<String>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let artifact_id = match parse_path_id(&artifact_id, "artifact_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let options = ArtifactReadOptions::default();
    let opened = match blocking_stream_open(runtime.clone(), artifact_id, options.clone()).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    let info = opened.info().clone();
    if let Some(raw_range) = range_header {
        let total = info.size;
        let parsed = match parse_byte_range(&raw_range, total) {
            Ok(range) => range,
            Err(()) => return range_not_satisfiable(total),
        };
        let length = parsed.end - parsed.start + 1;
        drop(opened);
        let runtime_for_read = runtime.clone();
        let range_result = match tokio::task::spawn_blocking(move || {
            let service = ArtifactService::new(runtime_for_read.folder());
            service
                .read_range(artifact_id, parsed.start, length, &options)
                .map(|range| range.bytes)
                .map_err(artifact_error)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                return detail_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("session task failed: {error}"),
                )
            }
        };
        let bytes = match range_result {
            Ok(bytes) => bytes,
            Err(response) => return response,
        };
        let mut response = Response::new(Body::from(bytes));
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        let out_headers = response.headers_mut();
        out_headers.insert(header::CONTENT_TYPE, header_from_text(&info.content_type));
        out_headers.insert(
            header::CONTENT_DISPOSITION,
            header_from_text(&content_disposition(&info.filename)),
        );
        out_headers.insert(
            header::CONTENT_RANGE,
            header_from_text(&format!("bytes {}-{}/{}", parsed.start, parsed.end, total)),
        );
        out_headers.insert(
            header::CONTENT_LENGTH,
            header_from_text(&length.to_string()),
        );
        out_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return response;
    }

    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(
        ARTIFACT_STREAM_CHANNEL_CAPACITY,
    );
    let mut stream: ArtifactStream = opened;
    tokio::task::spawn_blocking(move || loop {
        match stream.read_chunk() {
            Ok(Some(chunk)) => {
                if sender.blocking_send(Ok(Bytes::from(chunk.data))).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => {
                let _ = sender.blocking_send(Err(std::io::Error::other("artifact stream failed")));
                break;
            }
        }
    });
    let stream = ReceiverStream::new(receiver);
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    let out_headers = response.headers_mut();
    out_headers.insert(header::CONTENT_TYPE, header_from_text(&info.content_type));
    out_headers.insert(
        header::CONTENT_DISPOSITION,
        header_from_text(&content_disposition(&info.filename)),
    );
    out_headers.insert(
        header::CONTENT_LENGTH,
        header_from_text(&info.size.to_string()),
    );
    out_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

async fn blocking_stream_open(
    runtime: Arc<SessionRuntime>,
    artifact_id: i64,
    options: ArtifactReadOptions,
) -> Result<ArtifactStream, Response> {
    match tokio::task::spawn_blocking(move || {
        let service = ArtifactService::new(runtime.folder());
        service
            .open_stream(artifact_id, &options)
            .map_err(artifact_error)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("session task failed: {error}"),
        )),
    }
}

async fn api_artifact_open(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(artifact_id): AxumPath<String>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let artifact_id = match parse_path_id(&artifact_id, "artifact_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let service = ArtifactOpenService::new(runtime.folder());
        let request = ArtifactOpenRequest::by_id(artifact_id);
        let outcome = service.open(&request).map_err(artifact_error)?;
        Ok(Json(outcome).into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// SSE live session events
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct EventsQuery {
    after: Option<String>,
}

async fn api_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let after = match query.after.as_deref() {
        None => 0,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) => value.max(0),
            Err(_) => {
                return detail_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "after must be a non-negative integer",
                )
            }
        },
    };
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    let cursor = after.max(last_event_id);
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let (sender, receiver) =
        tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        if sender
            .send(Ok(Bytes::from_static(b"event: ready\ndata: {}\n\n")))
            .await
            .is_err()
        {
            return;
        }
        let mut cursor = cursor;
        let mut poll = tokio::time::interval(SSE_POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_sent = tokio::time::Instant::now();
        loop {
            loop {
                let runtime_for_poll = Arc::clone(&runtime);
                let result = tokio::task::spawn_blocking(move || {
                    runtime_for_poll.list_events_after(cursor, SSE_EVENT_BATCH_LIMIT)
                })
                .await;
                let events = match result {
                    Ok(Ok(events)) => events,
                    _ => {
                        let _ = sender
                            .send(Err(std::io::Error::other("session event query failed")))
                            .await;
                        return;
                    }
                };
                let batch_len = events.len();
                if batch_len == 0 {
                    break;
                }
                for event in events {
                    if event.id <= cursor {
                        continue;
                    }
                    cursor = event.id;
                    let Ok(data) = serde_json::to_string(&event) else {
                        return;
                    };
                    let frame = format!("id: {}\nevent: change\ndata: {}\n\n", event.id, data);
                    if sender.send(Ok(Bytes::from(frame))).await.is_err() {
                        return;
                    }
                    last_sent = tokio::time::Instant::now();
                }
                if batch_len < SSE_EVENT_BATCH_LIMIT {
                    break;
                }
            }
            tokio::select! {
                _ = poll.tick() => {}
                _ = sender.closed() => return,
            }
            if last_sent.elapsed() >= SSE_KEEPALIVE_INTERVAL {
                if sender
                    .send(Ok(Bytes::from_static(b": keepalive\n\n")))
                    .await
                    .is_err()
                {
                    return;
                }
                last_sent = tokio::time::Instant::now();
            }
        }
    });
    let stream = ReceiverStream::new(receiver);
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}
