//! Hub operator UI and JSON API for Mirko session administration.
//!
//! The Hub never reads or writes supervisor registry, folder or mail files
//! directly. Every operation goes through the supervisor's internal Unix HTTP
//! API (`/internal/v1/meetings/...`) over the configured `[hub.peers]
//! supervisor` socket. Requests and responses are bounded, one-time passwords
//! are rendered only on dedicated no-store result pages (never redirected,
//! logged or stored), and errors stay in the typed `{error, message}` shape.
//!
//! # Hub operator pages (`/meetings`)
//!
//! * `GET  /meetings` — supervisor status, session list and create form.
//!   Requires operator login (`303` to `/login?next=/meetings` otherwise).
//! * `POST /meetings/sessions` — create a session; renders the one-time
//!   password once with `Cache-Control: no-store` and `Pragma: no-cache`.
//! * `GET  /meetings/sessions/{id_or_slug}` — status, health, bounded log tail,
//!   settings summary and all session actions.
//! * `POST /meetings/sessions/{id_or_slug}/edit` — settings/lineage/display
//!   name edit; shows the restart result.
//! * `POST /meetings/sessions/{id_or_slug}/reset-credential` — rotates the
//!   credential and renders the new one-time password once with no-store.
//! * `POST /meetings/sessions/{id_or_slug}/start|stop|restart|retry`.
//! * `POST /meetings/sessions/{id_or_slug}/sync|finalize|fetch|export`.
//! * `POST /meetings/sessions/{id_or_slug}/delete` — trash-only delete; the
//!   Hub calls supervisor `DELETE` and never touches central mail.
//! * `POST /meetings/sessions/{id_or_slug}/purge` — permanent purge requiring
//!   the exact session slug; mismatches are rejected with `409` before any
//!   upstream purge request is sent.
//!
//! All mutations require an authenticated operator (`401` JSON) and a valid
//! CSRF token (`403` JSON) supplied as the `_csrf` form field or the
//! `X-CSRF-Token` header.
//!
//! # Hub operator JSON API (`/api/v1/meetings/...`)
//!
//! Mirrors the supervisor internal API:
//!
//! * `GET    /api/v1/meetings/status`
//! * `GET    /api/v1/meetings/sessions?include_trashed=<bool>`
//! * `POST   /api/v1/meetings/sessions`
//! * `GET    /api/v1/meetings/sessions/{id_or_slug}`
//! * `PATCH  /api/v1/meetings/sessions/{id_or_slug}`
//! * `DELETE /api/v1/meetings/sessions/{id_or_slug}`
//! * `GET    /api/v1/meetings/sessions/{id_or_slug}/status`
//! * `GET    /api/v1/meetings/sessions/{id_or_slug}/logs?limit=<n>`
//! * `POST   /api/v1/meetings/sessions/{id_or_slug}/reset-credential`
//! * `POST   /api/v1/meetings/sessions/{id_or_slug}/start|stop|restart|retry`
//! * `POST   /api/v1/meetings/sessions/{id_or_slug}/sync|finalize|fetch|export`
//! * `POST   /api/v1/meetings/sessions/{id_or_slug}/purge` (`{ "confirmation":
//!   "<exact slug>" }`)
//!
//! Every API endpoint requires operator auth (`401` JSON when missing) and
//! mutations require CSRF via the `X-CSRF-Token` header or a JSON body `_csrf`
//! string field (which the Hub removes before forwarding). JSON bodies are
//! capped at 1 MiB (`413`), malformed JSON returns `400`, and supervisor
//! status codes/error codes are preserved (`404`, `409`, `422`, `423`, `503`,
//! `502`, `500`). One-time password responses carry `Cache-Control: no-store`
//! and `Pragma: no-cache`.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::time::Duration;

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, SecondsFormat, Utc};
use glue_meetings::supervisor::api::{
    DeleteSessionResult, EditSessionResult, PurgeSessionResult, SessionLogView,
    SessionOperationResult, SessionStatusView, SupervisorStatusSummary,
};
use glue_meetings::supervisor::models::{
    SessionRecord, SessionState, SessionSummary, MAX_LOG_TAIL_BYTES,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth;
use crate::internal_http;
use crate::meetings_api::SessionListResponse;
use crate::state::AppState;
use crate::templates::{render_response, PageShell};

const SUPERVISOR_PEER: &str = "supervisor";
const SUPERVISOR_BASE: &str = "/internal/v1/meetings";
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(10);
const SUPERVISOR_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum JSON/form request body accepted by the Hub meetings API.
pub const MAX_MIRKO_JSON_BODY_BYTES: usize = 1024 * 1024;
const MAX_ERROR_CODE_CHARS: usize = 64;
const MAX_ERROR_MESSAGE_CHARS: usize = 1000;

// ---------------------------------------------------------------------------
// Bounded text, error and response helpers
// ---------------------------------------------------------------------------

fn bounded_text(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn bounded_code(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        "error".to_owned()
    } else {
        bounded_text(trimmed, MAX_ERROR_CODE_CHARS)
    }
}

fn bounded_message(value: &str) -> String {
    bounded_text(value.trim(), MAX_ERROR_MESSAGE_CHARS)
}

fn json_error(status: StatusCode, code: &str, message: impl AsRef<str>) -> Response {
    (
        status,
        Json(json!({
            "error": bounded_code(code),
            "message": bounded_message(message.as_ref()),
        })),
    )
        .into_response()
}

fn apply_no_store(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
}

fn no_store_response(mut response: Response) -> Response {
    apply_no_store(&mut response);
    response
}

fn redirect_303(location: &str) -> Response {
    let value = HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/"));
    (StatusCode::SEE_OTHER, [(header::LOCATION, value)]).into_response()
}

fn require_operator_json(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    match auth::require_operator_api(state, headers) {
        Ok(()) => Ok(()),
        Err(_) => Err(json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "operator authentication required",
        )),
    }
}

fn require_csrf_json(
    state: &AppState,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(), Response> {
    match auth::require_csrf(state, headers, token) {
        Ok(()) => Ok(()),
        Err(_) => Err(json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "invalid or missing CSRF token",
        )),
    }
}

// ---------------------------------------------------------------------------
// Supervisor peer client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SupervisorReply {
    status: u16,
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct SupervisorError {
    status: StatusCode,
    code: String,
    message: String,
}

#[derive(Debug, Clone)]
enum MirkoFailure {
    Unavailable(String),
    Supervisor(SupervisorError),
}

impl MirkoFailure {
    fn bad_gateway(message: &str) -> Self {
        Self::Supervisor(SupervisorError {
            status: StatusCode::BAD_GATEWAY,
            code: "bad_gateway".to_owned(),
            message: bounded_message(message),
        })
    }

    fn invalid_session_ref() -> Self {
        Self::Supervisor(SupervisorError {
            status: StatusCode::NOT_FOUND,
            code: "not_found".to_owned(),
            message: "session not found".to_owned(),
        })
    }
}

fn resolve_supervisor_socket(state: &AppState) -> Result<PathBuf, MirkoFailure> {
    let socket = state
        .hub()
        .and_then(|runtime| runtime.peers().get(SUPERVISOR_PEER).cloned())
        .or_else(|| {
            state
                .config()
                .hub
                .as_ref()
                .and_then(|hub| hub.supervisor_socket().cloned())
        });
    match socket {
        Some(path) => Ok(path),
        None => Err(MirkoFailure::Unavailable(
            "Mirko supervisor peer is not configured (set [hub.peers] supervisor)".to_owned(),
        )),
    }
}

async fn call_supervisor(
    socket: PathBuf,
    method: &'static str,
    path: String,
    body: Option<Vec<u8>>,
) -> Result<SupervisorReply, MirkoFailure> {
    tokio::task::spawn_blocking(move || {
        let content_type = body.as_ref().map(|_| "application/json");
        let response = internal_http::request_unix(
            &socket,
            method,
            &path,
            body.as_deref(),
            content_type,
            SUPERVISOR_TIMEOUT,
            SUPERVISOR_MAX_RESPONSE_BYTES,
        )
        .map_err(MirkoFailure::Unavailable)?;
        Ok(SupervisorReply {
            status: response.status,
            body: response.body,
        })
    })
    .await
    .map_err(|error| {
        MirkoFailure::Unavailable(format!("supervisor request task failed: {error}"))
    })?
}

#[derive(Deserialize)]
struct UpstreamError {
    error: String,
    message: String,
}

fn parse_supervisor_error(status: StatusCode, body: &[u8]) -> SupervisorError {
    match serde_json::from_slice::<UpstreamError>(body) {
        Ok(error) => SupervisorError {
            status,
            code: bounded_code(&error.error),
            message: bounded_message(&error.message),
        },
        Err(_) => SupervisorError {
            status,
            code: "upstream_error".to_owned(),
            message: format!("Mirko supervisor returned HTTP {}", status.as_u16()),
        },
    }
}

fn ensure_success(reply: SupervisorReply) -> Result<Vec<u8>, MirkoFailure> {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::BAD_GATEWAY);
    if status.is_success() {
        Ok(reply.body)
    } else {
        Err(MirkoFailure::Supervisor(parse_supervisor_error(
            status,
            &reply.body,
        )))
    }
}

fn decode_supervisor_json<T: DeserializeOwned>(reply: SupervisorReply) -> Result<T, MirkoFailure> {
    let body = ensure_success(reply)?;
    serde_json::from_slice::<T>(&body).map_err(|_| {
        MirkoFailure::bad_gateway("Mirko supervisor returned an invalid JSON response")
    })
}

fn is_valid_session_ref(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let alnum_ends =
        bytes[0].is_ascii_alphanumeric() && bytes[bytes.len() - 1].is_ascii_alphanumeric();
    alnum_ends
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
}

fn session_base(id_or_slug: &str) -> String {
    format!("{SUPERVISOR_BASE}/sessions/{id_or_slug}")
}

async fn load_status(socket: PathBuf) -> Result<SupervisorStatusSummary, MirkoFailure> {
    let reply = call_supervisor(socket, "GET", format!("{SUPERVISOR_BASE}/status"), None).await?;
    decode_supervisor_json(reply)
}

async fn load_sessions(
    socket: PathBuf,
    include_trashed: bool,
) -> Result<SessionListResponse, MirkoFailure> {
    let path = if include_trashed {
        format!("{SUPERVISOR_BASE}/sessions?include_trashed=true")
    } else {
        format!("{SUPERVISOR_BASE}/sessions")
    };
    let reply = call_supervisor(socket, "GET", path, None).await?;
    decode_supervisor_json(reply)
}

async fn fetch_session_record(
    socket: PathBuf,
    id_or_slug: String,
) -> Result<SessionRecord, MirkoFailure> {
    let reply = call_supervisor(socket, "GET", session_base(&id_or_slug), None).await?;
    decode_supervisor_json(reply)
}

async fn fetch_session_status(
    socket: PathBuf,
    id_or_slug: String,
) -> Result<SessionStatusView, MirkoFailure> {
    let path = format!("{}/status", session_base(&id_or_slug));
    let reply = call_supervisor(socket, "GET", path, None).await?;
    decode_supervisor_json(reply)
}

async fn fetch_session_logs(
    socket: PathBuf,
    id_or_slug: String,
) -> Result<SessionLogView, MirkoFailure> {
    let path = format!(
        "{}/logs?limit={MAX_LOG_TAIL_BYTES}",
        session_base(&id_or_slug)
    );
    let reply = call_supervisor(socket, "GET", path, None).await?;
    decode_supervisor_json(reply)
}

async fn precheck_purge_confirmation(
    socket: PathBuf,
    id_or_slug: String,
    confirmation: &str,
) -> Result<(), MirkoFailure> {
    let record = fetch_session_record(socket, id_or_slug).await?;
    if confirmation != record.slug {
        return Err(MirkoFailure::Supervisor(SupervisorError {
            status: StatusCode::CONFLICT,
            code: "confirmation_mismatch".to_owned(),
            message: "Purge confirmation must exactly match the session slug.".to_owned(),
        }));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// One-time credential response payloads (never logged or serialized)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CreateSessionPayload {
    session: SessionSummary,
    password: String,
    share_path: String,
    share_url: Option<String>,
    #[serde(default)]
    started: bool,
    #[serde(default)]
    start_error: Option<String>,
}

#[derive(Deserialize)]
struct ResetCredentialPayload {
    session: SessionSummary,
    password: String,
    share_path: String,
    share_url: Option<String>,
    #[serde(default)]
    restarted: bool,
    #[serde(default)]
    restart_error: Option<String>,
}

// ---------------------------------------------------------------------------
// Formatting and share-link helpers
// ---------------------------------------------------------------------------

fn format_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn format_optional_timestamp(timestamp: Option<DateTime<Utc>>) -> (String, bool) {
    match timestamp {
        Some(value) => (format_timestamp(value), true),
        None => (String::new(), false),
    }
}

fn is_safe_share_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        || (url.starts_with('/') && !url.starts_with("//"))
}

fn hub_mirko_public_base(state: &AppState) -> Option<String> {
    state
        .config()
        .hub
        .as_ref()
        .and_then(|hub| hub.mirko_public_url.as_deref())
        .map(|url| url.trim().trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty() && is_safe_share_url(url))
}

fn resolve_share_url(state: &AppState, slug: &str, supervisor_url: Option<&str>) -> Option<String> {
    if let Some(url) = supervisor_url
        .map(str::trim)
        .filter(|url| !url.is_empty() && is_safe_share_url(url))
    {
        return Some(url.to_owned());
    }
    hub_mirko_public_base(state).map(|base| format!("{base}/{slug}/"))
}

fn tags_display(tags: &[String]) -> String {
    if tags.is_empty() {
        "—".to_owned()
    } else {
        tags.join(", ")
    }
}

fn is_truthy(value: Option<&str>) -> bool {
    matches!(
        value
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn parse_tags(raw: &str) -> Vec<String> {
    raw.split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_config_json(raw: Option<&str>) -> Result<Option<Value>, String> {
    let Some(text) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let value: Value = serde_json::from_str(text)
        .map_err(|error| bounded_message(&format!("config must be valid JSON: {error}")))?;
    if !value.is_object() {
        return Err("config must be a JSON object".to_owned());
    }
    Ok(Some(value))
}

// ---------------------------------------------------------------------------
// Template models and views
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "hub_mirko.html")]
struct MeetingsPageTemplate {
    shell: PageShell,
    has_notice: bool,
    notice: String,
    status_healthy: bool,
    status_detail: String,
    counts_total: usize,
    counts_active: usize,
    counts_trashed: usize,
    counts_running: usize,
    counts_starting: usize,
    counts_stopped: usize,
    counts_failed: usize,
    slots_available: usize,
    max_sessions: usize,
    sessions: Vec<SessionRowView>,
    has_sessions: bool,
}

struct SessionRowView {
    id: String,
    slug: String,
    has_display_name: bool,
    display_name: String,
    tags_display: String,
    state: String,
    desired_state: String,
    has_pid: bool,
    pid: String,
    restart_count: i64,
    health: String,
    health_ok: bool,
    has_last_error: bool,
    last_error: String,
    trashed: bool,
    has_trashed_at: bool,
    trashed_at: String,
    routing: String,
    has_share_url: bool,
    share_url: String,
    share_path: String,
    detail_href: String,
}

impl SessionRowView {
    fn from_summary(state: &AppState, summary: &SessionSummary) -> Self {
        let (trashed_at, has_trashed_at) = format_optional_timestamp(summary.trashed_at);
        let share_path = format!("/{}/", summary.slug);
        let share_url = resolve_share_url(state, &summary.slug, None);
        let routing = if summary.trashed {
            "trashed".to_owned()
        } else if summary.state.is_routable() {
            "routable".to_owned()
        } else {
            "not routable".to_owned()
        };
        let (health, health_ok) = if summary.trashed {
            ("trashed".to_owned(), false)
        } else if summary.state == SessionState::Failed {
            ("failed".to_owned(), false)
        } else if summary.last_error.is_some() {
            ("degraded".to_owned(), false)
        } else if summary.state == SessionState::Running {
            ("ok".to_owned(), true)
        } else {
            (summary.state.as_str().to_owned(), false)
        };
        Self {
            id: summary.id.clone(),
            slug: summary.slug.clone(),
            has_display_name: summary.display_name.is_some(),
            display_name: summary.display_name.clone().unwrap_or_default(),
            tags_display: tags_display(&summary.meeting_tags),
            state: summary.state.as_str().to_owned(),
            desired_state: summary.desired_state.as_str().to_owned(),
            has_pid: summary.pid.is_some(),
            pid: summary.pid.map(|pid| pid.to_string()).unwrap_or_default(),
            restart_count: summary.restart_count,
            health,
            health_ok,
            has_last_error: summary.last_error.is_some(),
            last_error: summary.last_error.clone().unwrap_or_default(),
            trashed: summary.trashed,
            has_trashed_at,
            trashed_at,
            routing,
            has_share_url: share_url.is_some(),
            share_url: share_url.unwrap_or_default(),
            share_path,
            detail_href: format!("/meetings/sessions/{}", summary.slug),
        }
    }
}

#[derive(Template)]
#[template(path = "hub_mirko_session.html")]
struct SessionPageTemplate {
    shell: PageShell,
    has_notice: bool,
    notice: String,
    has_action_result: bool,
    action_result: String,
    session_id: String,
    slug: String,
    has_display_name: bool,
    display_name: String,
    tags_display: String,
    state: String,
    desired_state: String,
    has_pid: bool,
    pid: String,
    restart_count: i64,
    has_last_error: bool,
    last_error: String,
    trashed: bool,
    has_trashed_at: bool,
    trashed_at: String,
    created_at: String,
    updated_at: String,
    routable: bool,
    credential_configured: bool,
    has_started_at: bool,
    started_at: String,
    has_last_health_at: bool,
    last_health_at: String,
    has_next_restart_at: bool,
    next_restart_at: String,
    health_ok: bool,
    health_detail: String,
    has_degraded_reasons: bool,
    degraded_reasons: Vec<String>,
    finalized: bool,
    has_finalized_at: bool,
    finalized_at: String,
    has_export_path: bool,
    export_path: String,
    has_share_url: bool,
    share_url: String,
    share_path: String,
    has_settings: bool,
    settings_pretty: String,
    log_tail: String,
    log_truncated: bool,
    has_log_note: bool,
    log_note: String,
    counts_tdocs: u64,
    counts_tracked: u64,
    counts_artifacts: u64,
    counts_emails: u64,
    counts_open_conflicts: u64,
    counts_notes: u64,
    counts_operations: u64,
    counts_events: u64,
    action_base: String,
    purge_slug: String,
}

#[derive(Template)]
#[template(path = "hub_mirko_result.html")]
struct ResultPageTemplate {
    shell: PageShell,
    heading: String,
    is_reset: bool,
    session_id: String,
    slug: String,
    has_display_name: bool,
    display_name: String,
    tags_display: String,
    state: String,
    password: String,
    share_path: String,
    has_share_url: bool,
    share_url: String,
    started: bool,
    restarted: bool,
    has_start_error: bool,
    start_error: String,
    has_restart_error: bool,
    restart_error: String,
    detail_href: String,
}

#[derive(Template)]
#[template(path = "hub_mirko_error.html")]
struct ErrorPageTemplate {
    shell: PageShell,
    heading: String,
    message: String,
    back_href: String,
    back_label: String,
}

fn error_heading(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 => "Invalid request",
        404 => "Not found",
        409 => "Conflict",
        422 => "Validation failed",
        423 => "Session busy",
        502 => "Session operation failed",
        503 => "Supervisor unavailable",
        _ => "Supervisor error",
    }
}

fn failure_response(
    state: &AppState,
    headers: &HeaderMap,
    failure: MirkoFailure,
    next_path: &str,
    back_href: &str,
    back_label: &str,
) -> Response {
    let session = auth::session_for_request(state, headers);
    let shell = PageShell::new(state, session.as_ref(), "meetings", next_path);
    let (status, heading, message) = match failure {
        MirkoFailure::Unavailable(detail) => {
            if detail.contains("not configured") {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Meetings supervisor not configured".to_owned(),
                    "The Hub has no Mirko supervisor peer configured. Configure [hub.peers] supervisor to the supervisor internal Unix socket.".to_owned(),
                )
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Meetings supervisor unavailable".to_owned(),
                    format!(
                        "The Mirko supervisor is unavailable. Check that the supervisor role is running and its internal socket is reachable. Detail: {}",
                        bounded_message(&detail)
                    ),
                )
            }
        }
        MirkoFailure::Supervisor(error) => {
            let status = if error.status.is_client_error() || error.status.is_server_error() {
                error.status
            } else {
                StatusCode::BAD_GATEWAY
            };
            (status, error_heading(status).to_owned(), error.message)
        }
    };
    let template = ErrorPageTemplate {
        shell,
        heading,
        message,
        back_href: back_href.to_owned(),
        back_label: back_label.to_owned(),
    };
    render_response(&template, status)
}

fn api_failure_response(failure: MirkoFailure, no_store: bool) -> Response {
    let mut response = match failure {
        MirkoFailure::Unavailable(detail) => {
            let message = if detail.contains("not configured") {
                "Mirko supervisor peer is not configured".to_owned()
            } else {
                format!(
                    "Mirko supervisor is unavailable: {}",
                    bounded_message(&detail)
                )
            };
            json_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
        }
        MirkoFailure::Supervisor(error) => {
            let status = if error.status.is_client_error() || error.status.is_server_error() {
                error.status
            } else {
                StatusCode::BAD_GATEWAY
            };
            json_error(status, &error.code, &error.message)
        }
    };
    if no_store {
        apply_no_store(&mut response);
    }
    response
}

fn notice_message(token: Option<&str>) -> Option<&'static str> {
    Some(match token?.trim() {
        "session_edited" => "Session settings updated.",
        "edit_restarted" => "Session settings updated and the session was restarted.",
        "edit_restart_failed" => {
            "Session settings updated, but the restart failed. See the session error and logs."
        }
        "session_started" => "Session start requested.",
        "session_stopped" => "Session stop requested.",
        "session_restarted" => "Session restarted.",
        "session_retried" => "Session retry requested.",
        "session_deleted" => {
            "Session moved to trash. Its folder is in the trash area; shared central mail was not touched."
        }
        "session_purged" => "Session permanently purged. Shared central mail was not touched.",
        "sync_triggered" => "Sync triggered for the session.",
        "finalize_triggered" => "Finalize triggered for the session.",
        "fetch_triggered" => "Fetch triggered for the session.",
        "export_triggered" => "Export triggered for the session.",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// SSR page handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(crate) struct HubMirkoQuery {
    #[serde(default)]
    notice: Option<String>,
}

/// `GET /meetings`: supervisor status, session list and create form.
pub(crate) async fn meetings_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HubMirkoQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/meetings") {
        return response;
    }
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "meetings", "/meetings");
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                "/meetings",
                "/",
                "Back to overview",
            )
        }
    };
    let (summary, list) =
        match tokio::try_join!(load_status(socket.clone()), load_sessions(socket, true)) {
            Ok(result) => result,
            Err(failure) => {
                return failure_response(
                    &state,
                    &headers,
                    failure,
                    "/meetings",
                    "/",
                    "Back to overview",
                )
            }
        };
    let sessions: Vec<SessionRowView> = list
        .sessions
        .iter()
        .map(|entry| SessionRowView::from_summary(&state, entry))
        .collect();
    let has_sessions = !sessions.is_empty();
    let notice = notice_message(query.notice.as_deref()).unwrap_or_default();
    let template = MeetingsPageTemplate {
        shell,
        has_notice: !notice.is_empty(),
        notice: notice.to_owned(),
        status_healthy: summary.healthy,
        status_detail: summary.detail,
        counts_total: summary.counts.total,
        counts_active: summary.counts.active,
        counts_trashed: summary.counts.trashed,
        counts_running: summary.counts.running,
        counts_starting: summary.counts.starting,
        counts_stopped: summary.counts.stopped,
        counts_failed: summary.counts.failed,
        slots_available: summary.available_slots,
        max_sessions: summary.max_sessions,
        sessions,
        has_sessions,
    };
    render_response(&template, StatusCode::OK)
}

/// `GET /meetings/sessions/{id_or_slug}`: session status, logs and actions.
pub(crate) async fn meetings_session_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    Query(query): Query<HubMirkoQuery>,
) -> Response {
    let next_path = if is_valid_session_ref(&id_or_slug) {
        format!("/meetings/sessions/{id_or_slug}")
    } else {
        "/meetings".to_owned()
    };
    if let Err(response) = auth::require_operator_page(&state, &headers, &next_path) {
        return response;
    }
    if !is_valid_session_ref(&id_or_slug) {
        return failure_response(
            &state,
            &headers,
            MirkoFailure::invalid_session_ref(),
            &next_path,
            "/meetings",
            "Back to meetings",
        );
    }
    render_detail(&state, &headers, &id_or_slug, query.notice.as_deref(), None).await
}

async fn render_detail(
    state: &AppState,
    headers: &HeaderMap,
    id_or_slug: &str,
    notice_token: Option<&str>,
    action_result: Option<String>,
) -> Response {
    let next_path = format!("/meetings/sessions/{id_or_slug}");
    let back_href = "/meetings";
    let back_label = "Back to meetings";
    let socket = match resolve_supervisor_socket(state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(state, headers, failure, &next_path, back_href, back_label)
        }
    };
    let status = match fetch_session_status(socket.clone(), id_or_slug.to_owned()).await {
        Ok(status) => status,
        Err(failure) => {
            return failure_response(state, headers, failure, &next_path, back_href, back_label)
        }
    };
    let (log_tail, log_truncated, log_note) =
        match fetch_session_logs(socket, id_or_slug.to_owned()).await {
            Ok(logs) => (logs.tail, logs.truncated, None),
            Err(MirkoFailure::Supervisor(error)) if error.status == StatusCode::NOT_FOUND => {
                return failure_response(
                    state,
                    headers,
                    MirkoFailure::Supervisor(error),
                    &next_path,
                    back_href,
                    back_label,
                )
            }
            Err(failure) => {
                let note = match failure {
                    MirkoFailure::Unavailable(_) => {
                        "Log tail unavailable: supervisor unavailable.".to_owned()
                    }
                    MirkoFailure::Supervisor(error) => {
                        format!("Log tail unavailable: {}", error.message)
                    }
                };
                (
                    status.log_tail.clone().unwrap_or_default(),
                    false,
                    Some(note),
                )
            }
        };

    let session = auth::session_for_request(state, headers);
    let shell = PageShell::new(state, session.as_ref(), "meetings", &next_path);
    let summary = &status.session;
    let slug = summary.slug.clone();
    let (trashed_at, has_trashed_at) = format_optional_timestamp(summary.trashed_at);
    let (started_at, has_started_at) = format_optional_timestamp(status.started_at);
    let (last_health_at, has_last_health_at) = format_optional_timestamp(status.last_health_at);
    let (next_restart_at, has_next_restart_at) = format_optional_timestamp(status.next_restart_at);
    let share_path = format!("/{slug}/");
    let share_url = resolve_share_url(state, &slug, None);
    let settings_pretty = status.settings.as_ref().map(|settings| {
        serde_json::to_string_pretty(settings).unwrap_or_else(|_| settings.to_string())
    });
    let notice = notice_message(notice_token).unwrap_or_default();
    let action_result = action_result.unwrap_or_default();
    let log_note = log_note.unwrap_or_default();
    let template = SessionPageTemplate {
        shell,
        has_notice: !notice.is_empty(),
        notice: notice.to_owned(),
        has_action_result: !action_result.is_empty(),
        action_result,
        session_id: summary.id.clone(),
        slug: slug.clone(),
        has_display_name: summary.display_name.is_some(),
        display_name: summary.display_name.clone().unwrap_or_default(),
        tags_display: tags_display(&summary.meeting_tags),
        state: summary.state.as_str().to_owned(),
        desired_state: summary.desired_state.as_str().to_owned(),
        has_pid: summary.pid.is_some(),
        pid: summary.pid.map(|pid| pid.to_string()).unwrap_or_default(),
        restart_count: summary.restart_count,
        has_last_error: summary.last_error.is_some(),
        last_error: summary.last_error.clone().unwrap_or_default(),
        trashed: summary.trashed,
        has_trashed_at,
        trashed_at,
        created_at: format_timestamp(summary.created_at),
        updated_at: format_timestamp(summary.updated_at),
        routable: status.routable,
        credential_configured: status.credential_configured,
        has_started_at,
        started_at,
        has_last_health_at,
        last_health_at,
        has_next_restart_at,
        next_restart_at,
        health_ok: status.health.ok,
        health_detail: status.health.detail.clone(),
        has_degraded_reasons: !status.health.degraded_reasons.is_empty(),
        degraded_reasons: status.health.degraded_reasons.clone(),
        finalized: status.finalized,
        has_finalized_at: status.finalized_at.is_some(),
        finalized_at: status.finalized_at.clone().unwrap_or_default(),
        has_export_path: status.export_path.is_some(),
        export_path: status.export_path.clone().unwrap_or_default(),
        has_share_url: share_url.is_some(),
        share_url: share_url.unwrap_or_default(),
        share_path,
        has_settings: settings_pretty.is_some(),
        settings_pretty: settings_pretty.unwrap_or_default(),
        log_tail,
        log_truncated,
        has_log_note: !log_note.is_empty(),
        log_note,
        counts_tdocs: status.counts.tdocs,
        counts_tracked: status.counts.tracked,
        counts_artifacts: status.counts.artifacts,
        counts_emails: status.counts.emails,
        counts_open_conflicts: status.counts.open_conflicts,
        counts_notes: status.counts.notes,
        counts_operations: status.counts.operations,
        counts_events: status.counts.events,
        action_base: format!("/meetings/sessions/{slug}"),
        purge_slug: slug,
    };
    render_response(&template, StatusCode::OK)
}

// ---------------------------------------------------------------------------
// SSR mutation forms
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct FormBase {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CreateForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    meeting_tags: Option<String>,
    #[serde(default)]
    config: Option<String>,
    #[serde(default)]
    auto_start: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct EditForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    clear_display_name: Option<String>,
    #[serde(default)]
    settings: Option<String>,
    #[serde(default)]
    lineage_views: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PurgeForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    confirmation: Option<String>,
}

fn parse_form_body<T: DeserializeOwned + Default>(body: &[u8], label: &str) -> Result<T, Response> {
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_urlencoded::from_bytes::<T>(body).map_err(|_| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid {label} form"),
        )
    })
}

fn build_create_payload(form: &CreateForm) -> Result<Vec<u8>, String> {
    let id = form.id.as_deref().unwrap_or("").trim().to_owned();
    let mut map = Map::new();
    map.insert("id".to_owned(), json!(id));
    if let Some(slug) = form
        .slug
        .as_deref()
        .map(str::trim)
        .filter(|slug| !slug.is_empty())
    {
        map.insert("slug".to_owned(), json!(slug));
    }
    if let Some(display_name) = form
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        map.insert("display_name".to_owned(), json!(display_name));
    }
    let tags = parse_tags(form.meeting_tags.as_deref().unwrap_or(""));
    if !tags.is_empty() {
        map.insert("meeting_tags".to_owned(), json!(tags));
    }
    if let Some(config) = parse_config_json(form.config.as_deref())? {
        map.insert("config".to_owned(), config);
    }
    map.insert(
        "auto_start".to_owned(),
        json!(is_truthy(form.auto_start.as_deref())),
    );
    serde_json::to_vec(&Value::Object(map))
        .map_err(|error| format!("could not encode create request: {error}"))
}

fn build_edit_payload(form: &EditForm) -> Result<Vec<u8>, String> {
    let settings_text = form
        .settings
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let lineage_text = form
        .lineage_views
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if settings_text.is_some() && lineage_text.is_some() {
        return Err("provide either settings JSON or lineage views JSON, not both".to_owned());
    }
    let mut map = Map::new();
    if let Some(text) = settings_text {
        let value: Value = serde_json::from_str(text)
            .map_err(|error| bounded_message(&format!("settings must be valid JSON: {error}")))?;
        if !value.is_object() {
            return Err("settings must be a JSON object".to_owned());
        }
        map.insert("settings".to_owned(), value);
    }
    if let Some(text) = lineage_text {
        let value: Value = serde_json::from_str(text).map_err(|error| {
            bounded_message(&format!("lineage views must be valid JSON: {error}"))
        })?;
        if !value.is_object() {
            return Err("lineage views must be a JSON object".to_owned());
        }
        map.insert("lineage_views".to_owned(), value);
    }
    if is_truthy(form.clear_display_name.as_deref()) {
        map.insert("display_name".to_owned(), Value::Null);
    } else if let Some(name) = form
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        map.insert("display_name".to_owned(), json!(name));
    }
    if map.is_empty() {
        return Err("provide settings JSON, lineage views JSON or a display name".to_owned());
    }
    serde_json::to_vec(&Value::Object(map))
        .map_err(|error| format!("could not encode edit request: {error}"))
}

struct ResultDetails {
    heading: &'static str,
    is_reset: bool,
    password: String,
    share_path: String,
    share_url: Option<String>,
    started: bool,
    start_error: Option<String>,
    restarted: bool,
    restart_error: Option<String>,
}

fn build_result_template(
    state: &AppState,
    shell: PageShell,
    session: &SessionSummary,
    details: ResultDetails,
) -> ResultPageTemplate {
    let ResultDetails {
        heading,
        is_reset,
        password,
        share_path,
        share_url,
        started,
        start_error,
        restarted,
        restart_error,
    } = details;
    let slug = session.slug.clone();
    let resolved_share_url = resolve_share_url(state, &slug, share_url.as_deref());
    let share_path = if share_path.trim().is_empty() {
        format!("/{slug}/")
    } else {
        share_path
    };
    let start_error = start_error.unwrap_or_default();
    let restart_error = restart_error.unwrap_or_default();
    ResultPageTemplate {
        shell,
        heading: heading.to_owned(),
        is_reset,
        session_id: session.id.clone(),
        slug: slug.clone(),
        has_display_name: session.display_name.is_some(),
        display_name: session.display_name.clone().unwrap_or_default(),
        tags_display: tags_display(&session.meeting_tags),
        state: session.state.as_str().to_owned(),
        password,
        share_path,
        has_share_url: resolved_share_url.is_some(),
        share_url: resolved_share_url.unwrap_or_default(),
        started,
        restarted,
        has_start_error: !start_error.is_empty(),
        start_error,
        has_restart_error: !restart_error.is_empty(),
        restart_error,
        detail_href: format!("/meetings/sessions/{slug}"),
    }
}

/// `POST /meetings/sessions`: create a session and show the one-time password.
pub(crate) async fn meetings_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: CreateForm = match parse_form_body(&body, "create session") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let payload = match build_create_payload(&form) {
        Ok(payload) => payload,
        Err(message) => {
            return failure_response(
                &state,
                &headers,
                MirkoFailure::Supervisor(SupervisorError {
                    status: StatusCode::BAD_REQUEST,
                    code: "invalid_request".to_owned(),
                    message: bounded_message(&message),
                }),
                "/meetings",
                "/meetings",
                "Back to meetings",
            )
        }
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                "/meetings",
                "/meetings",
                "Back to meetings",
            )
        }
    };
    let reply = match call_supervisor(
        socket,
        "POST",
        format!("{SUPERVISOR_BASE}/sessions"),
        Some(payload),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                "/meetings",
                "/meetings",
                "Back to meetings",
            )
        }
    };
    let created: CreateSessionPayload = match decode_supervisor_json(reply) {
        Ok(created) => created,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                "/meetings",
                "/meetings",
                "Back to meetings",
            )
        }
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "meetings", "/meetings");
    let template = build_result_template(
        &state,
        shell,
        &created.session,
        ResultDetails {
            heading: "Session created",
            is_reset: false,
            password: created.password,
            share_path: created.share_path,
            share_url: created.share_url,
            started: created.started,
            start_error: created.start_error,
            restarted: false,
            restart_error: None,
        },
    );
    no_store_response(render_response(&template, StatusCode::OK))
}

/// `POST /meetings/sessions/{id_or_slug}/reset-credential`: rotate the
/// credential and show the new one-time password once.
pub(crate) async fn meetings_reset_credential(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "reset credential") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_valid_session_ref(&id_or_slug) {
        return failure_response(
            &state,
            &headers,
            MirkoFailure::invalid_session_ref(),
            "/meetings",
            "/meetings",
            "Back to meetings",
        );
    }
    let next_path = format!("/meetings/sessions/{id_or_slug}");
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let path = format!("{}/reset-credential", session_base(&id_or_slug));
    let reply = match call_supervisor(socket, "POST", path, Some(Vec::new())).await {
        Ok(reply) => reply,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let reset: ResetCredentialPayload = match decode_supervisor_json(reply) {
        Ok(reset) => reset,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "meetings", &next_path);
    let template = build_result_template(
        &state,
        shell,
        &reset.session,
        ResultDetails {
            heading: "Credential reset",
            is_reset: true,
            password: reset.password,
            share_path: reset.share_path,
            share_url: reset.share_url,
            started: false,
            start_error: None,
            restarted: reset.restarted,
            restart_error: reset.restart_error,
        },
    );
    no_store_response(render_response(&template, StatusCode::OK))
}

/// `POST /meetings/sessions/{id_or_slug}/edit`: edit settings/lineage/display
/// name and show the restart result.
pub(crate) async fn meetings_edit(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: EditForm = match parse_form_body(&body, "edit session") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_valid_session_ref(&id_or_slug) {
        return failure_response(
            &state,
            &headers,
            MirkoFailure::invalid_session_ref(),
            "/meetings",
            "/meetings",
            "Back to meetings",
        );
    }
    let next_path = format!("/meetings/sessions/{id_or_slug}");
    let payload = match build_edit_payload(&form) {
        Ok(payload) => payload,
        Err(message) => {
            return failure_response(
                &state,
                &headers,
                MirkoFailure::Supervisor(SupervisorError {
                    status: StatusCode::BAD_REQUEST,
                    code: "invalid_request".to_owned(),
                    message: bounded_message(&message),
                }),
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let reply =
        match call_supervisor(socket, "PATCH", session_base(&id_or_slug), Some(payload)).await {
            Ok(reply) => reply,
            Err(failure) => {
                return failure_response(
                    &state,
                    &headers,
                    failure,
                    &next_path,
                    &next_path,
                    "Back to session",
                )
            }
        };
    let result: EditSessionResult = match decode_supervisor_json(reply) {
        Ok(result) => result,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let result_message = if let Some(error) = &result.restart_error {
        format!("Session updated, but the restart failed: {error}")
    } else if result.restarted {
        "Session updated and restarted.".to_owned()
    } else {
        "Session updated.".to_owned()
    };
    render_detail(
        &state,
        &headers,
        &result.session.slug,
        None,
        Some(result_message),
    )
    .await
}

#[derive(Clone, Copy)]
enum LifecycleAction {
    Start,
    Stop,
    Restart,
    Retry,
}

impl LifecycleAction {
    fn suffix(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Retry => "retry",
        }
    }

    fn notice(self) -> &'static str {
        match self {
            Self::Start => "session_started",
            Self::Stop => "session_stopped",
            Self::Restart => "session_restarted",
            Self::Retry => "session_retried",
        }
    }
}

async fn handle_lifecycle(
    state: AppState,
    headers: HeaderMap,
    id_or_slug: String,
    body: Bytes,
    action: LifecycleAction,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "session action") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_valid_session_ref(&id_or_slug) {
        return failure_response(
            &state,
            &headers,
            MirkoFailure::invalid_session_ref(),
            "/meetings",
            "/meetings",
            "Back to meetings",
        );
    }
    let next_path = format!("/meetings/sessions/{id_or_slug}");
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let path = format!("{}/{}", session_base(&id_or_slug), action.suffix());
    let reply = match call_supervisor(socket, "POST", path, Some(Vec::new())).await {
        Ok(reply) => reply,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let record: SessionRecord = match decode_supervisor_json(reply) {
        Ok(record) => record,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    redirect_303(&format!(
        "/meetings/sessions/{}?notice={}",
        record.slug,
        action.notice()
    ))
}

pub(crate) async fn meetings_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_lifecycle(state, headers, id_or_slug, body, LifecycleAction::Start).await
}

pub(crate) async fn meetings_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_lifecycle(state, headers, id_or_slug, body, LifecycleAction::Stop).await
}

pub(crate) async fn meetings_restart(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_lifecycle(state, headers, id_or_slug, body, LifecycleAction::Restart).await
}

pub(crate) async fn meetings_retry(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_lifecycle(state, headers, id_or_slug, body, LifecycleAction::Retry).await
}

#[derive(Clone, Copy)]
enum TriggerAction {
    Sync,
    Finalize,
    Fetch,
    Export,
}

impl TriggerAction {
    fn suffix(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Finalize => "finalize",
            Self::Fetch => "fetch",
            Self::Export => "export",
        }
    }

    fn notice(self) -> &'static str {
        match self {
            Self::Sync => "sync_triggered",
            Self::Finalize => "finalize_triggered",
            Self::Fetch => "fetch_triggered",
            Self::Export => "export_triggered",
        }
    }
}

async fn handle_trigger(
    state: AppState,
    headers: HeaderMap,
    id_or_slug: String,
    body: Bytes,
    action: TriggerAction,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "session action") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_valid_session_ref(&id_or_slug) {
        return failure_response(
            &state,
            &headers,
            MirkoFailure::invalid_session_ref(),
            "/meetings",
            "/meetings",
            "Back to meetings",
        );
    }
    let next_path = format!("/meetings/sessions/{id_or_slug}");
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let path = format!("{}/{}", session_base(&id_or_slug), action.suffix());
    let reply = match call_supervisor(socket, "POST", path, Some(Vec::new())).await {
        Ok(reply) => reply,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let result: SessionOperationResult = match decode_supervisor_json(reply) {
        Ok(result) => result,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    redirect_303(&format!(
        "/meetings/sessions/{}?notice={}",
        result.slug,
        action.notice()
    ))
}

pub(crate) async fn meetings_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_trigger(state, headers, id_or_slug, body, TriggerAction::Sync).await
}

pub(crate) async fn meetings_finalize(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_trigger(state, headers, id_or_slug, body, TriggerAction::Finalize).await
}

pub(crate) async fn meetings_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_trigger(state, headers, id_or_slug, body, TriggerAction::Fetch).await
}

pub(crate) async fn meetings_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    handle_trigger(state, headers, id_or_slug, body, TriggerAction::Export).await
}

/// `POST /meetings/sessions/{id_or_slug}/delete`: trash-only delete.
pub(crate) async fn meetings_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "delete session") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_valid_session_ref(&id_or_slug) {
        return failure_response(
            &state,
            &headers,
            MirkoFailure::invalid_session_ref(),
            "/meetings",
            "/meetings",
            "Back to meetings",
        );
    }
    let next_path = format!("/meetings/sessions/{id_or_slug}");
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let reply = match call_supervisor(socket, "DELETE", session_base(&id_or_slug), None).await {
        Ok(reply) => reply,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let _deleted: DeleteSessionResult = match decode_supervisor_json(reply) {
        Ok(deleted) => deleted,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    redirect_303("/meetings?notice=session_deleted")
}

/// `POST /meetings/sessions/{id_or_slug}/purge`: permanent purge requiring
/// the exact session slug. Mismatches never reach the supervisor purge route.
pub(crate) async fn meetings_purge(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: PurgeForm = match parse_form_body(&body, "purge session") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_valid_session_ref(&id_or_slug) {
        return failure_response(
            &state,
            &headers,
            MirkoFailure::invalid_session_ref(),
            "/meetings",
            "/meetings",
            "Back to meetings",
        );
    }
    let next_path = format!("/meetings/sessions/{id_or_slug}");
    let confirmation = form.confirmation.unwrap_or_default();
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    if let Err(failure) =
        precheck_purge_confirmation(socket.clone(), id_or_slug.clone(), &confirmation).await
    {
        return failure_response(
            &state,
            &headers,
            failure,
            &next_path,
            &next_path,
            "Back to session",
        );
    }
    let payload = match serde_json::to_vec(&json!({ "confirmation": confirmation })) {
        Ok(payload) => payload,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "could not encode purge request",
            )
        }
    };
    let path = format!("{}/purge", session_base(&id_or_slug));
    let reply = match call_supervisor(socket, "POST", path, Some(payload)).await {
        Ok(reply) => reply,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    let _purged: PurgeSessionResult = match decode_supervisor_json(reply) {
        Ok(purged) => purged,
        Err(failure) => {
            return failure_response(
                &state,
                &headers,
                failure,
                &next_path,
                &next_path,
                "Back to session",
            )
        }
    };
    redirect_303("/meetings?notice=session_purged")
}

// ---------------------------------------------------------------------------
// Hub operator JSON API
// ---------------------------------------------------------------------------

fn extract_json_object(
    body: &[u8],
    allow_empty: bool,
) -> Result<(Option<String>, Vec<u8>), Response> {
    if body.len() > MAX_MIRKO_JSON_BODY_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("request body exceeds {MAX_MIRKO_JSON_BODY_BYTES} bytes"),
        ));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        if allow_empty {
            return Ok((None, b"{}".to_vec()));
        }
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        ));
    }
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid JSON body: {}", bounded_message(&error.to_string())),
        )
    })?;
    let Value::Object(mut map) = value else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        ));
    };
    let csrf = match map.remove("_csrf") {
        Some(Value::String(token)) => Some(token),
        Some(_) => None,
        None => None,
    };
    let encoded = serde_json::to_vec(&Value::Object(map)).map_err(|_| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "could not encode request body",
        )
    })?;
    Ok((csrf, encoded))
}

fn extract_optional_csrf(headers: &HeaderMap, body: &[u8]) -> Result<Option<String>, Response> {
    if body.len() > MAX_MIRKO_JSON_BODY_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("request body exceeds {MAX_MIRKO_JSON_BODY_BYTES} bytes"),
        ));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("application/x-www-form-urlencoded") {
        let form: FormBase = serde_urlencoded::from_bytes(body).map_err(|_| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid form body",
            )
        })?;
        return Ok(form.csrf);
    }
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid JSON body: {}", bounded_message(&error.to_string())),
        )
    })?;
    Ok(value
        .as_object()
        .and_then(|map| map.get("_csrf"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn parse_query<T: DeserializeOwned + Default>(raw: Option<&str>) -> Result<T, Response> {
    match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
        None => Ok(T::default()),
        Some(raw) => serde_urlencoded::from_str::<T>(raw).map_err(|error| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                format!(
                    "invalid query string: {}",
                    bounded_message(&error.to_string())
                ),
            )
        }),
    }
}

fn validate_api_session_ref(id_or_slug: &str) -> Result<(), Response> {
    if is_valid_session_ref(id_or_slug) {
        Ok(())
    } else {
        Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "session id or slug must use ASCII letters, digits, '-' or '_' and be at most 64 characters",
        ))
    }
}

fn api_query_path(base: String, key: &str, value: &str) -> String {
    match serde_urlencoded::to_string([(key, value)]) {
        Ok(encoded) if !encoded.is_empty() => format!("{base}?{encoded}"),
        _ => base,
    }
}

async fn proxy_supervisor_json(
    state: &AppState,
    method: &'static str,
    path: String,
    body: Option<Vec<u8>>,
    no_store: bool,
) -> Response {
    let socket = match resolve_supervisor_socket(state) {
        Ok(socket) => socket,
        Err(failure) => return api_failure_response(failure, no_store),
    };
    let body = match (method, body) {
        ("POST" | "PATCH", None) => Some(Vec::new()),
        (_, body) => body,
    };
    let reply = match call_supervisor(socket, method, path, body).await {
        Ok(reply) => reply,
        Err(failure) => return api_failure_response(failure, no_store),
    };
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = match serde_json::from_slice::<Value>(&reply.body) {
        Ok(value) if status.is_success() => (status, Json(value)).into_response(),
        Ok(value) if status.is_client_error() || status.is_server_error() => {
            let code = value
                .get("error")
                .and_then(Value::as_str)
                .map(bounded_code)
                .unwrap_or_else(|| "upstream_error".to_owned());
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .map(bounded_message)
                .unwrap_or_else(|| format!("Mirko supervisor returned HTTP {}", status.as_u16()));
            json_error(status, &code, &message)
        }
        Ok(value) => (status, Json(value)).into_response(),
        Err(_) if status.is_success() => json_error(
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
            "Mirko supervisor returned an invalid JSON response",
        ),
        Err(_) => json_error(
            status,
            "upstream_error",
            format!("Mirko supervisor returned HTTP {}", status.as_u16()),
        ),
    };
    if no_store {
        apply_no_store(&mut response);
    }
    response
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiListQuery {
    #[serde(default)]
    include_trashed: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiLogsQuery {
    #[serde(default)]
    limit: Option<String>,
}

/// `GET /api/v1/meetings/status`.
pub(crate) async fn api_meetings_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "GET",
        format!("{SUPERVISOR_BASE}/status"),
        None,
        false,
    )
    .await
}

/// `GET /api/v1/meetings/sessions?include_trashed=<bool>`.
pub(crate) async fn api_meetings_list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let query: ApiListQuery = match parse_query(raw_query.as_deref()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let path = match query.include_trashed {
        Some(value) => api_query_path(
            format!("{SUPERVISOR_BASE}/sessions"),
            "include_trashed",
            &value,
        ),
        None => format!("{SUPERVISOR_BASE}/sessions"),
    };
    proxy_supervisor_json(&state, "GET", path, None, false).await
}

/// `POST /api/v1/meetings/sessions`.
pub(crate) async fn api_meetings_create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let (csrf, forward) = match extract_json_object(&body, false) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "POST",
        format!("{SUPERVISOR_BASE}/sessions"),
        Some(forward),
        true,
    )
    .await
}

/// `GET /api/v1/meetings/sessions/{id_or_slug}`.
pub(crate) async fn api_meetings_get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    proxy_supervisor_json(&state, "GET", session_base(&id_or_slug), None, false).await
}

/// `PATCH /api/v1/meetings/sessions/{id_or_slug}`.
pub(crate) async fn api_meetings_edit_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    let (csrf, forward) = match extract_json_object(&body, false) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "PATCH",
        session_base(&id_or_slug),
        Some(forward),
        false,
    )
    .await
}

/// `DELETE /api/v1/meetings/sessions/{id_or_slug}`.
pub(crate) async fn api_meetings_delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    let csrf = match extract_optional_csrf(&headers, &body) {
        Ok(csrf) => csrf,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(&state, "DELETE", session_base(&id_or_slug), None, false).await
}

/// `GET /api/v1/meetings/sessions/{id_or_slug}/status`.
pub(crate) async fn api_meetings_session_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "GET",
        format!("{}/status", session_base(&id_or_slug)),
        None,
        false,
    )
    .await
}

/// `GET /api/v1/meetings/sessions/{id_or_slug}/logs?limit=<n>`.
pub(crate) async fn api_meetings_session_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    let query: ApiLogsQuery = match parse_query(raw_query.as_deref()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let base = format!("{}/logs", session_base(&id_or_slug));
    let path = match query.limit {
        Some(limit) => api_query_path(base, "limit", &limit),
        None => base,
    };
    proxy_supervisor_json(&state, "GET", path, None, false).await
}

/// `POST /api/v1/meetings/sessions/{id_or_slug}/reset-credential`.
pub(crate) async fn api_meetings_reset_credential(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    let csrf = match extract_optional_csrf(&headers, &body) {
        Ok(csrf) => csrf,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "POST",
        format!("{}/reset-credential", session_base(&id_or_slug)),
        None,
        true,
    )
    .await
}

async fn api_post_no_body(
    state: AppState,
    headers: HeaderMap,
    id_or_slug: String,
    body: Bytes,
    suffix: &'static str,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    let csrf = match extract_optional_csrf(&headers, &body) {
        Ok(csrf) => csrf,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "POST",
        format!("{}/{}", session_base(&id_or_slug), suffix),
        None,
        false,
    )
    .await
}

pub(crate) async fn api_meetings_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "start").await
}

pub(crate) async fn api_meetings_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "stop").await
}

pub(crate) async fn api_meetings_restart(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "restart").await
}

pub(crate) async fn api_meetings_retry(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "retry").await
}

pub(crate) async fn api_meetings_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "sync").await
}

pub(crate) async fn api_meetings_finalize(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "finalize").await
}

pub(crate) async fn api_meetings_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "fetch").await
}

pub(crate) async fn api_meetings_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, id_or_slug, body, "export").await
}

/// `POST /api/v1/meetings/sessions/{id_or_slug}/purge` (`{ "confirmation":
/// "<exact slug>" }`).
pub(crate) async fn api_meetings_purge(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = validate_api_session_ref(&id_or_slug) {
        return response;
    }
    let (csrf, forward) = match extract_json_object(&body, true) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    let parsed: Value = match serde_json::from_slice(&forward) {
        Ok(value) => value,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "request body must be a JSON object",
            )
        }
    };
    let confirmation = match parsed.get("confirmation") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "confirmation must be a string",
            )
        }
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return api_failure_response(failure, false),
    };
    if let Err(failure) =
        precheck_purge_confirmation(socket.clone(), id_or_slug.clone(), &confirmation).await
    {
        return api_failure_response(failure, false);
    }
    proxy_supervisor_json(
        &state,
        "POST",
        format!("{}/purge", session_base(&id_or_slug)),
        Some(forward),
        false,
    )
    .await
}
