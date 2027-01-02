//! Hub operator UI and JSON API for shared central mail sources (S7-20).
//!
//! The Hub never reads or writes supervisor mail databases, blobs or source
//! mailboxes directly. Every operation goes through the supervisor internal
//! Unix HTTP API (`/internal/v1/meetings/mail/...`) over the configured
//! `[hub.peers] supervisor` socket (falling back to
//! `HubConfig::supervisor_socket()`). Requests and responses are bounded;
//! errors use the typed `{error, message}` shape and preserve supervisor
//! status codes. Raw MIME/body content is never logged or rendered here.
//!
//! # Hub operator pages (`/mail`)
//!
//! * `GET  /mail` — shared mail health/storage, named source table and forms.
//!   Requires operator login (`303` to `/login?next=/mail` otherwise).
//! * `POST /mail/sources` — add a named source (`name`, `kind`, `path`,
//!   `enabled`).
//! * `POST /mail/sources/{name}/edit` — edit `kind`/`path`/`enabled` (name is
//!   immutable).
//! * `POST /mail/sources/{name}/toggle` — enable or disable a source.
//! * `POST /mail/sources/{name}/delete` — delete source configuration; central
//!   messages, tags, occurrences, blobs and per-file cursors are retained.
//! * `POST /mail/reload` — reload source configuration.
//! * `POST /mail/scan` — scan all enabled sources or one named source.
//! * `POST /mail/verify-storage` — explicit full blob verification result.
//! * `POST /mail/prune` — explicit message prune with RFC 3339 cutoff, dry-run
//!   and required confirmation checkbox; renders the no-store prune report.
//! * `POST /mail/prune/orphans` — explicit orphan blob prune with dry-run and
//!   required confirmation; renders the no-store report.
//! * `POST /mail/worker/start|stop` — start/stop the supervisor scan worker.
//!
//! All mutations require an authenticated operator (`401` JSON) and a valid
//! CSRF token (`403` JSON) supplied as the `_csrf` form field or the
//! `X-CSRF-Token` header. Redirect notices use an allow-listed static token;
//! arbitrary query text is never reflected.
//!
//! # Hub operator JSON API (`/api/v1/mail/...`)
//!
//! Mirrors the supervisor internal mail API:
//!
//! * `GET    /api/v1/mail/health`
//! * `GET    /api/v1/mail/sources`
//! * `POST   /api/v1/mail/sources`
//! * `GET    /api/v1/mail/sources/{name}`
//! * `PATCH  /api/v1/mail/sources/{name}`
//! * `DELETE /api/v1/mail/sources/{name}`
//! * `GET    /api/v1/mail/sources/{name}/files?limit=<n>`
//! * `POST   /api/v1/mail/reload`
//! * `POST   /api/v1/mail/scan` (optional query `source` or JSON body
//!   `{"source": "..."}`)
//! * `GET    /api/v1/mail/messages?after_seq=&limit=&source=&tag=&parse_status=&message_id=`
//! * `GET    /api/v1/mail/messages/{seq}`
//! * `POST   /api/v1/mail/verify-storage`
//! * `POST   /api/v1/mail/prune`
//! * `POST   /api/v1/mail/prune/orphans`
//! * `POST   /api/v1/mail/worker/start|stop`
//!
//! Every API endpoint requires operator auth (`401` JSON when missing) and
//! mutations require CSRF via the `X-CSRF-Token` header, a JSON body `_csrf`
//! string field (removed before forwarding), or a form-encoded `_csrf` field
//! for body-less mutations. JSON bodies are capped at 1 MiB (`413`), malformed
//! JSON and unknown fields return `400`, and supervisor status codes/error
//! codes are preserved (`400`, `404`, `409`, `413`, `422`, `500`, `503`).
//! Prune and orphan prune responses carry `Cache-Control: no-store` and
//! `Pragma: no-cache`.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::time::Duration;

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::DateTime;
use glue_meetings::mail::service::{
    BlobHealthSummary, MailServiceHealth, MailServiceHealthStatus, PruneOrphanBlobsReport,
    PruneReport, SourceReloadOutcome, StorageVerificationReport,
};
use glue_meetings::mail::sources::{validate_source_name, MailSource};
use glue_meetings::mail::store::StorageReport;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth;
use crate::internal_http;
use crate::meetings_mail_api::{
    ScanResponse, SourceListResponse, WorkerControlResponse, MAX_LIST_LIMIT,
};
use crate::state::AppState;
use crate::templates::{render_response, PageShell};

const SUPERVISOR_PEER: &str = "supervisor";
const MAIL_BASE: &str = "/internal/v1/meetings/mail";
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(30);
const SUPERVISOR_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum JSON/form request body accepted by the Hub mail API.
pub const MAX_MAIL_JSON_BODY_BYTES: usize = 1024 * 1024;
const MAX_ERROR_CODE_CHARS: usize = 64;
const MAX_ERROR_MESSAGE_CHARS: usize = 1000;
const MAX_DISPLAY_LIST_ITEMS: usize = 20;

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
enum MailFailure {
    Unavailable(String),
    Supervisor(SupervisorError),
}

impl MailFailure {
    fn bad_gateway(message: &str) -> Self {
        Self::Supervisor(SupervisorError {
            status: StatusCode::BAD_GATEWAY,
            code: "bad_gateway".to_owned(),
            message: bounded_message(message),
        })
    }

    fn local(status: StatusCode, code: &str, message: &str) -> Self {
        Self::Supervisor(SupervisorError {
            status,
            code: code.to_owned(),
            message: bounded_message(message),
        })
    }

    fn invalid_source_name() -> Self {
        Self::local(
            StatusCode::BAD_REQUEST,
            "invalid_source_name",
            "mail source name must match [A-Za-z0-9_.-] and be at most 64 characters",
        )
    }
}

fn resolve_supervisor_socket(state: &AppState) -> Result<PathBuf, MailFailure> {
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
        None => Err(MailFailure::Unavailable(
            "Mirko supervisor peer is not configured (set [hub.peers] supervisor)".to_owned(),
        )),
    }
}

async fn call_supervisor(
    socket: PathBuf,
    method: &'static str,
    path: String,
    body: Option<Vec<u8>>,
) -> Result<SupervisorReply, MailFailure> {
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
        .map_err(MailFailure::Unavailable)?;
        Ok(SupervisorReply {
            status: response.status,
            body: response.body,
        })
    })
    .await
    .map_err(|error| MailFailure::Unavailable(format!("supervisor request task failed: {error}")))?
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
            message: format!("Mail supervisor returned HTTP {}", status.as_u16()),
        },
    }
}

fn ensure_success(reply: SupervisorReply) -> Result<Vec<u8>, MailFailure> {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::BAD_GATEWAY);
    if status.is_success() {
        Ok(reply.body)
    } else {
        Err(MailFailure::Supervisor(parse_supervisor_error(
            status,
            &reply.body,
        )))
    }
}

fn decode_supervisor_json<T: DeserializeOwned>(reply: SupervisorReply) -> Result<T, MailFailure> {
    let body = ensure_success(reply)?;
    serde_json::from_slice::<T>(&body)
        .map_err(|_| MailFailure::bad_gateway("Mail supervisor returned an invalid JSON response"))
}

// ---------------------------------------------------------------------------
// UI formatting and view models
// ---------------------------------------------------------------------------

fn format_timestamp(timestamp: Option<&str>) -> (String, bool) {
    match timestamp {
        Some(value) if !value.trim().is_empty() => (value.to_owned(), true),
        _ => (String::new(), false),
    }
}

fn list_preview(items: &[String]) -> (Vec<String>, usize, bool) {
    let total = items.len();
    let preview = items
        .iter()
        .take(MAX_DISPLAY_LIST_ITEMS)
        .cloned()
        .collect::<Vec<_>>();
    let truncated = total > preview.len();
    (preview, total, truncated)
}

#[derive(Default)]
struct StorageView {
    messages: u64,
    tags: u64,
    occurrences: u64,
    raw_blobs: u64,
    body_blobs: u64,
    raw_bytes: u64,
    body_bytes: u64,
    total_blob_bytes: u64,
    sources: u64,
    source_files: u64,
}

impl From<&StorageReport> for StorageView {
    fn from(report: &StorageReport) -> Self {
        Self {
            messages: report.messages,
            tags: report.tags,
            occurrences: report.occurrences,
            raw_blobs: report.raw_blobs,
            body_blobs: report.body_blobs,
            raw_bytes: report.raw_bytes,
            body_bytes: report.body_bytes,
            total_blob_bytes: report.total_blob_bytes,
            sources: report.sources,
            source_files: report.source_files,
        }
    }
}

struct BlobHealthView {
    contents_verified: bool,
    referenced_raw: u64,
    referenced_body: u64,
    missing: u64,
    has_corrupt: bool,
    corrupt: u64,
    unreferenced: u64,
    unreferenced_bytes: u64,
    stored_files: u64,
    stored_bytes: u64,
}

impl From<&BlobHealthSummary> for BlobHealthView {
    fn from(health: &BlobHealthSummary) -> Self {
        Self {
            contents_verified: health.contents_verified,
            referenced_raw: health.referenced_raw,
            referenced_body: health.referenced_body,
            missing: health.missing,
            has_corrupt: health.corrupt.is_some(),
            corrupt: health.corrupt.unwrap_or(0),
            unreferenced: health.unreferenced,
            unreferenced_bytes: health.unreferenced_bytes,
            stored_files: health.stored_files,
            stored_bytes: health.stored_bytes,
        }
    }
}

struct LastVerificationView {
    verified_at: String,
    healthy: bool,
    referenced_raw: u64,
    referenced_body: u64,
    missing: u64,
    corrupt: u64,
    unreferenced: u64,
    stored_files: u64,
    stored_bytes: u64,
}

impl From<&glue_meetings::mail::service::StorageVerificationSnapshot> for LastVerificationView {
    fn from(snapshot: &glue_meetings::mail::service::StorageVerificationSnapshot) -> Self {
        Self {
            verified_at: snapshot.verified_at.clone(),
            healthy: snapshot.healthy,
            referenced_raw: snapshot.referenced_raw,
            referenced_body: snapshot.referenced_body,
            missing: snapshot.missing,
            corrupt: snapshot.corrupt,
            unreferenced: snapshot.unreferenced,
            stored_files: snapshot.stored_files,
            stored_bytes: snapshot.stored_bytes,
        }
    }
}

struct MailHealthView {
    status_text: String,
    healthy: bool,
    has_degraded_reasons: bool,
    degraded_reasons: Vec<String>,
    has_warnings: bool,
    warnings: Vec<String>,
    has_health_errors: bool,
    health_errors: Vec<String>,
    store_dir: String,
    scan_interval_secs: u64,
    worker_running: bool,
    has_config_revision: bool,
    config_revision: String,
    sources_total: usize,
    sources_enabled: usize,
    has_failing_sources: bool,
    failing_sources: String,
    has_storage: bool,
    storage: StorageView,
    has_blob_health: bool,
    blob_health: BlobHealthView,
    has_last_verification: bool,
    last_verification: LastVerificationView,
    has_last_verification_error: bool,
    last_verification_error: String,
    has_last_reload_at: bool,
    last_reload_at: String,
    has_last_reload_changed: bool,
    last_reload_changed: bool,
    has_last_reload_error: bool,
    last_reload_error: String,
    has_last_cycle_at: bool,
    last_cycle_at: String,
    has_last_cycle_finished_at: bool,
    last_cycle_finished_at: String,
    has_last_cycle_success: bool,
    last_cycle_success: bool,
    has_last_cycle_error: bool,
    last_cycle_error: String,
    checked_at: String,
}

impl MailHealthView {
    fn from_health(health: &MailServiceHealth) -> Self {
        let status_text = match health.status {
            MailServiceHealthStatus::Healthy => "healthy",
            MailServiceHealthStatus::Degraded => "degraded",
        };
        let (config_revision, has_config_revision) =
            format_timestamp(health.config_revision.as_deref());
        let (last_verification_error, has_last_verification_error) =
            format_timestamp(health.last_verification_error.as_deref());
        let (last_reload_at, has_last_reload_at) =
            format_timestamp(health.last_reload_at.as_deref());
        let (last_reload_error, has_last_reload_error) =
            format_timestamp(health.last_reload_error.as_deref());
        let (last_cycle_at, has_last_cycle_at) = format_timestamp(health.last_cycle_at.as_deref());
        let (last_cycle_finished_at, has_last_cycle_finished_at) =
            format_timestamp(health.last_cycle_finished_at.as_deref());
        let (last_cycle_error, has_last_cycle_error) =
            format_timestamp(health.last_cycle_error.as_deref());
        let (has_last_verification, last_verification) = match &health.last_verification {
            Some(snapshot) => (true, LastVerificationView::from(snapshot)),
            None => (
                false,
                LastVerificationView {
                    verified_at: String::new(),
                    healthy: false,
                    referenced_raw: 0,
                    referenced_body: 0,
                    missing: 0,
                    corrupt: 0,
                    unreferenced: 0,
                    stored_files: 0,
                    stored_bytes: 0,
                },
            ),
        };
        let (has_storage, storage) = match &health.storage {
            Some(report) => (true, StorageView::from(report)),
            None => (false, StorageView::default()),
        };
        let (has_blob_health, blob_health) = match &health.blob_health {
            Some(blob) => (true, BlobHealthView::from(blob)),
            None => (
                false,
                BlobHealthView {
                    contents_verified: false,
                    referenced_raw: 0,
                    referenced_body: 0,
                    missing: 0,
                    has_corrupt: false,
                    corrupt: 0,
                    unreferenced: 0,
                    unreferenced_bytes: 0,
                    stored_files: 0,
                    stored_bytes: 0,
                },
            ),
        };
        Self {
            status_text: status_text.to_owned(),
            healthy: health.healthy,
            has_degraded_reasons: !health.degraded_reasons.is_empty(),
            degraded_reasons: health.degraded_reasons.clone(),
            has_warnings: !health.warnings.is_empty(),
            warnings: health.warnings.clone(),
            has_health_errors: !health.health_errors.is_empty(),
            health_errors: health.health_errors.clone(),
            store_dir: health.store_dir.clone(),
            scan_interval_secs: health.scan_interval_secs,
            worker_running: health.worker_running,
            has_config_revision,
            config_revision,
            sources_total: health.sources_total,
            sources_enabled: health.sources_enabled,
            has_failing_sources: !health.failing_sources.is_empty(),
            failing_sources: health.failing_sources.join(", "),
            has_storage,
            storage,
            has_blob_health,
            blob_health,
            has_last_verification,
            last_verification,
            has_last_verification_error,
            last_verification_error,
            has_last_reload_at,
            last_reload_at,
            has_last_reload_changed: health.last_reload_changed.is_some(),
            last_reload_changed: health.last_reload_changed.unwrap_or(false),
            has_last_reload_error,
            last_reload_error,
            has_last_cycle_at,
            last_cycle_at,
            has_last_cycle_finished_at,
            last_cycle_finished_at,
            has_last_cycle_success: health.last_cycle_success.is_some(),
            last_cycle_success: health.last_cycle_success.unwrap_or(false),
            has_last_cycle_error,
            last_cycle_error,
            checked_at: health.checked_at.clone(),
        }
    }
}

struct MailSourceRowView {
    name: String,
    kind: String,
    path: String,
    enabled: bool,
    healthy: bool,
    has_last_scan_at: bool,
    last_scan_at: String,
    has_last_success_at: bool,
    last_success_at: String,
    has_last_error: bool,
    last_error: String,
    config_revision: i64,
    is_mbox: bool,
    is_eml: bool,
    is_thunderbird: bool,
    toggle_label: &'static str,
    scan_action: String,
    edit_action: String,
    toggle_action: String,
    delete_action: String,
}

impl MailSourceRowView {
    fn from_source(source: &MailSource) -> Self {
        let (last_scan_at, has_last_scan_at) = format_timestamp(source.last_scan_at.as_deref());
        let (last_success_at, has_last_success_at) =
            format_timestamp(source.last_success_at.as_deref());
        let (last_error, has_last_error) = format_timestamp(source.last_error.as_deref());
        let kind = source.kind.as_str();
        Self {
            name: source.name.clone(),
            kind: kind.to_owned(),
            path: source.path.clone(),
            enabled: source.enabled,
            healthy: source.is_healthy(),
            has_last_scan_at,
            last_scan_at,
            has_last_success_at,
            last_success_at,
            has_last_error,
            last_error,
            config_revision: source.config_revision,
            is_mbox: kind == "mbox",
            is_eml: kind == "eml",
            is_thunderbird: kind == "thunderbird",
            toggle_label: if source.enabled { "Disable" } else { "Enable" },
            scan_action: "/mail/scan".to_owned(),
            edit_action: format!("/mail/sources/{}/edit", source.name),
            toggle_action: format!("/mail/sources/{}/toggle", source.name),
            delete_action: format!("/mail/sources/{}/delete", source.name),
        }
    }
}

struct MailSourcesView {
    has_sources: bool,
    sources: Vec<MailSourceRowView>,
    has_config_revision: bool,
    config_revision: String,
    has_reloaded_at: bool,
    reloaded_at: String,
}

impl MailSourcesView {
    fn from_list(list: &SourceListResponse) -> Self {
        let sources = list
            .sources
            .iter()
            .map(MailSourceRowView::from_source)
            .collect::<Vec<_>>();
        let (config_revision, has_config_revision) =
            format_timestamp(list.config_revision.as_deref());
        let (reloaded_at, has_reloaded_at) = format_timestamp(list.reloaded_at.as_deref());
        Self {
            has_sources: !sources.is_empty(),
            sources,
            has_config_revision,
            config_revision,
            has_reloaded_at,
            reloaded_at,
        }
    }
}

#[derive(Template)]
#[template(path = "hub_mail.html")]
struct MailPageTemplate {
    shell: PageShell,
    has_notice: bool,
    notice: String,
    health: MailHealthView,
    mail_sources: MailSourcesView,
}

#[derive(Template)]
#[template(path = "hub_mail_prune.html")]
struct MailPruneTemplate {
    shell: PageShell,
    heading: String,
    dry_run: bool,
    cutoff: String,
    messages_deleted: u64,
    tags_deleted: u64,
    occurrences_deleted: u64,
    blobs_deleted: u64,
    bytes_freed: u64,
    invalid_timestamps_retained: u64,
    has_blob_errors: bool,
    blob_errors: Vec<String>,
    blob_errors_total: usize,
    blob_errors_truncated: bool,
    has_storage_error: bool,
    storage_error: String,
    has_storage: bool,
    storage: StorageView,
    completed_at: String,
}

#[derive(Template)]
#[template(path = "hub_mail_orphans.html")]
struct MailOrphansTemplate {
    shell: PageShell,
    heading: String,
    dry_run: bool,
    blobs_deleted: u64,
    bytes_freed: u64,
    has_blob_errors: bool,
    blob_errors: Vec<String>,
    blob_errors_total: usize,
    blob_errors_truncated: bool,
    has_storage_error: bool,
    storage_error: String,
    has_storage: bool,
    storage: StorageView,
    completed_at: String,
}

#[derive(Template)]
#[template(path = "hub_mail_verify.html")]
struct MailVerifyTemplate {
    shell: PageShell,
    heading: String,
    verified_at: String,
    healthy: bool,
    has_storage: bool,
    storage: StorageView,
    referenced_raw: u64,
    referenced_body: u64,
    missing_total: usize,
    has_missing: bool,
    missing: Vec<String>,
    missing_truncated: bool,
    corrupt_total: usize,
    has_corrupt: bool,
    corrupt: Vec<String>,
    corrupt_truncated: bool,
    unreferenced_total: usize,
    has_unreferenced: bool,
    unreferenced: Vec<String>,
    unreferenced_truncated: bool,
    stored_files: u64,
    stored_bytes: u64,
}

#[derive(Template)]
#[template(path = "hub_mail_error.html")]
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
        413 => "Too large",
        422 => "Validation failed",
        502 => "Mail operation failed",
        503 => "Supervisor unavailable",
        _ => "Mail supervisor error",
    }
}

fn failure_response(
    state: &AppState,
    headers: &HeaderMap,
    failure: MailFailure,
    next_path: &str,
    back_href: &str,
    back_label: &str,
) -> Response {
    let session = auth::session_for_request(state, headers);
    let shell = PageShell::new(state, session.as_ref(), "mail", next_path);
    let (status, heading, message) = match failure {
        MailFailure::Unavailable(detail) => {
            if detail.contains("not configured") {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Mail supervisor not configured".to_owned(),
                    "The Hub has no Mirko supervisor peer configured. Configure [hub.peers] supervisor to the supervisor internal Unix socket.".to_owned(),
                )
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Mail supervisor unavailable".to_owned(),
                    format!(
                        "The shared mail supervisor is unavailable. Check that the supervisor role is running and its internal socket is reachable. Detail: {}",
                        bounded_message(&detail)
                    ),
                )
            }
        }
        MailFailure::Supervisor(error) => {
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

fn ui_action_failure(state: &AppState, headers: &HeaderMap, failure: MailFailure) -> Response {
    failure_response(state, headers, failure, "/mail", "/mail", "Back to mail")
}

fn api_failure_response(failure: MailFailure, no_store: bool) -> Response {
    let mut response = match failure {
        MailFailure::Unavailable(detail) => {
            let message = if detail.contains("not configured") {
                "Mail supervisor peer is not configured".to_owned()
            } else {
                format!(
                    "Mail supervisor is unavailable: {}",
                    bounded_message(&detail)
                )
            };
            json_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
        }
        MailFailure::Supervisor(error) => {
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
        "source_added" => {
            "Mail source added. It is available to Mirko sessions using the default all-sources selection; reload or scan to ingest existing mail."
        }
        "source_updated" => "Mail source updated.",
        "source_deleted" => {
            "Mail source deleted. Central messages, tags, occurrences, blobs and per-file cursors are retained."
        }
        "source_enabled" => "Mail source enabled.",
        "source_disabled" => "Mail source disabled.",
        "sources_reloaded" => "Mail source configuration reloaded.",
        "scan_completed" => "Mail scan completed for all enabled sources.",
        "source_scanned" => "Mail source scan completed.",
        "worker_started" => "Mail scan worker started.",
        "worker_stopped" => "Mail scan worker stopped.",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// SSR page handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(crate) struct HubMailQuery {
    #[serde(default)]
    notice: Option<String>,
}

async fn load_health(socket: PathBuf) -> Result<MailServiceHealth, MailFailure> {
    let reply = call_supervisor(socket, "GET", format!("{MAIL_BASE}/health"), None).await?;
    decode_supervisor_json(reply)
}

async fn load_sources(socket: PathBuf) -> Result<SourceListResponse, MailFailure> {
    let reply = call_supervisor(socket, "GET", format!("{MAIL_BASE}/sources"), None).await?;
    decode_supervisor_json(reply)
}

/// `GET /mail`: shared mail health/storage, named source table and forms.
pub(crate) async fn mail_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HubMailQuery>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/mail") {
        return response;
    }
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "mail", "/mail");
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => {
            return failure_response(&state, &headers, failure, "/mail", "/", "Back to overview")
        }
    };
    let (health, sources) =
        match tokio::try_join!(load_health(socket.clone()), load_sources(socket)) {
            Ok(result) => result,
            Err(failure) => {
                return failure_response(
                    &state,
                    &headers,
                    failure,
                    "/mail",
                    "/",
                    "Back to overview",
                )
            }
        };
    let notice = notice_message(query.notice.as_deref()).unwrap_or_default();
    let template = MailPageTemplate {
        shell,
        has_notice: !notice.is_empty(),
        notice: notice.to_owned(),
        health: MailHealthView::from_health(&health),
        mail_sources: MailSourcesView::from_list(&sources),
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
struct AddSourceForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    enabled: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct EditSourceForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    enabled: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ScanForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PruneForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    cutoff: Option<String>,
    #[serde(default)]
    dry_run: Option<String>,
    #[serde(default)]
    confirm: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PruneOrphansForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    dry_run: Option<String>,
    #[serde(default)]
    confirm: Option<String>,
}

fn parse_form_body<T: DeserializeOwned + Default>(body: &[u8], label: &str) -> Result<T, Response> {
    if body.len() > MAX_MAIL_JSON_BODY_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("request body exceeds {MAX_MAIL_JSON_BODY_BYTES} bytes"),
        ));
    }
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

fn encode_json(value: &Value) -> Result<Vec<u8>, MailFailure> {
    serde_json::to_vec(value)
        .map_err(|_| MailFailure::bad_gateway("could not encode supervisor request"))
}

fn validate_cutoff(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.contains('\0')
        || DateTime::parse_from_rfc3339(trimmed).is_err()
    {
        return Err("cutoff is required and must be an RFC 3339 timestamp".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn validate_source_name_ui(name: &str) -> Result<(), MailFailure> {
    validate_source_name(name)
        .map_err(|_| MailFailure::invalid_source_name())
        .map(|_| ())
}

/// `POST /mail/sources`: add a named source.
pub(crate) async fn mail_add_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: AddSourceForm = match parse_form_body(&body, "add source") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let payload = json!({
        "name": form.name.unwrap_or_default().trim(),
        "kind": form.kind.unwrap_or_default().trim(),
        "path": form.path.unwrap_or_default().trim(),
        "enabled": is_truthy(form.enabled.as_deref()),
    });
    let payload = match encode_json(&payload) {
        Ok(payload) => payload,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "POST",
        format!("{MAIL_BASE}/sources"),
        Some(payload),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    if let Err(failure) = decode_supervisor_json::<MailSource>(reply) {
        return ui_action_failure(&state, &headers, failure);
    }
    redirect_303("/mail?notice=source_added")
}

/// `POST /mail/sources/{name}/edit`: edit kind/path/enabled (name immutable).
pub(crate) async fn mail_edit_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: EditSourceForm = match parse_form_body(&body, "edit source") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if let Err(failure) = validate_source_name_ui(&name) {
        return ui_action_failure(&state, &headers, failure);
    }
    let payload = json!({
        "kind": form.kind.unwrap_or_default().trim(),
        "path": form.path.unwrap_or_default().trim(),
        "enabled": is_truthy(form.enabled.as_deref()),
    });
    let payload = match encode_json(&payload) {
        Ok(payload) => payload,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "PATCH",
        format!("{MAIL_BASE}/sources/{name}"),
        Some(payload),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    if let Err(failure) = decode_supervisor_json::<MailSource>(reply) {
        return ui_action_failure(&state, &headers, failure);
    }
    redirect_303("/mail?notice=source_updated")
}

/// `POST /mail/sources/{name}/toggle`: flip a source's enabled flag.
pub(crate) async fn mail_toggle_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "toggle source") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if let Err(failure) = validate_source_name_ui(&name) {
        return ui_action_failure(&state, &headers, failure);
    }
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let current = match call_supervisor(
        socket.clone(),
        "GET",
        format!("{MAIL_BASE}/sources/{name}"),
        None,
    )
    .await
    {
        Ok(reply) => match decode_supervisor_json::<MailSource>(reply) {
            Ok(source) => source,
            Err(failure) => return ui_action_failure(&state, &headers, failure),
        },
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let payload = json!({ "enabled": !current.enabled });
    let payload = match encode_json(&payload) {
        Ok(payload) => payload,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "PATCH",
        format!("{MAIL_BASE}/sources/{name}"),
        Some(payload),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let updated = match decode_supervisor_json::<MailSource>(reply) {
        Ok(source) => source,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let notice = if updated.enabled {
        "source_enabled"
    } else {
        "source_disabled"
    };
    redirect_303(&format!("/mail?notice={notice}"))
}

/// `POST /mail/sources/{name}/delete`: remove source configuration only.
pub(crate) async fn mail_delete_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "delete source") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if let Err(failure) = validate_source_name_ui(&name) {
        return ui_action_failure(&state, &headers, failure);
    }
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "DELETE",
        format!("{MAIL_BASE}/sources/{name}"),
        None,
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    if let Err(failure) = decode_supervisor_json::<MailSource>(reply) {
        return ui_action_failure(&state, &headers, failure);
    }
    redirect_303("/mail?notice=source_deleted")
}

/// `POST /mail/reload`: reload source configuration.
pub(crate) async fn mail_reload(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "reload sources") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "POST",
        format!("{MAIL_BASE}/reload"),
        Some(Vec::new()),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    if let Err(failure) = decode_supervisor_json::<SourceReloadOutcome>(reply) {
        return ui_action_failure(&state, &headers, failure);
    }
    redirect_303("/mail?notice=sources_reloaded")
}

/// `POST /mail/scan`: scan all enabled sources or one named source.
pub(crate) async fn mail_scan(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: ScanForm = match parse_form_body(&body, "scan") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let target = form
        .source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(name) = target {
        if let Err(failure) = validate_source_name_ui(name) {
            return ui_action_failure(&state, &headers, failure);
        }
    }
    let payload = match target {
        Some(name) => json!({ "source": name }),
        None => json!({}),
    };
    let payload = match encode_json(&payload) {
        Ok(payload) => payload,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply =
        match call_supervisor(socket, "POST", format!("{MAIL_BASE}/scan"), Some(payload)).await {
            Ok(reply) => reply,
            Err(failure) => return ui_action_failure(&state, &headers, failure),
        };
    if let Err(failure) = decode_supervisor_json::<ScanResponse>(reply) {
        return ui_action_failure(&state, &headers, failure);
    }
    let notice = if target.is_some() {
        "source_scanned"
    } else {
        "scan_completed"
    };
    redirect_303(&format!("/mail?notice={notice}"))
}

/// `POST /mail/verify-storage`: explicit full blob verification result.
pub(crate) async fn mail_verify_storage(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "verify storage") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "POST",
        format!("{MAIL_BASE}/verify-storage"),
        Some(Vec::new()),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let report: StorageVerificationReport = match decode_supervisor_json(reply) {
        Ok(report) => report,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "mail", "/mail");
    let (missing, missing_total, missing_truncated) = list_preview(&report.verification.missing);
    let (corrupt, corrupt_total, corrupt_truncated) = list_preview(&report.verification.corrupt);
    let (unreferenced, unreferenced_total, unreferenced_truncated) =
        list_preview(&report.verification.unreferenced);
    let template = MailVerifyTemplate {
        shell,
        heading: "Storage verification".to_owned(),
        verified_at: report.verified_at,
        healthy: report.healthy,
        has_storage: true,
        storage: StorageView::from(&report.storage),
        referenced_raw: report.verification.referenced_raw,
        referenced_body: report.verification.referenced_body,
        missing_total,
        has_missing: missing_total > 0,
        missing,
        missing_truncated,
        corrupt_total,
        has_corrupt: corrupt_total > 0,
        corrupt,
        corrupt_truncated,
        unreferenced_total,
        has_unreferenced: unreferenced_total > 0,
        unreferenced,
        unreferenced_truncated,
        stored_files: report.verification.stored_files,
        stored_bytes: report.verification.stored_bytes,
    };
    no_store_response(render_response(&template, StatusCode::OK))
}

/// `POST /mail/prune`: explicit message prune with required confirmation.
pub(crate) async fn mail_prune(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: PruneForm = match parse_form_body(&body, "prune") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_truthy(form.confirm.as_deref()) {
        return ui_action_failure(
            &state,
            &headers,
            MailFailure::local(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_failed",
                "Prune requires the explicit confirmation checkbox.",
            ),
        );
    }
    let cutoff = match validate_cutoff(form.cutoff.as_deref().unwrap_or("")) {
        Ok(cutoff) => cutoff,
        Err(message) => {
            return ui_action_failure(
                &state,
                &headers,
                MailFailure::local(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation_failed",
                    &message,
                ),
            )
        }
    };
    let dry_run = is_truthy(form.dry_run.as_deref());
    let payload = json!({
        "cutoff": cutoff,
        "dry_run": dry_run,
        "confirm": true,
    });
    let payload = match encode_json(&payload) {
        Ok(payload) => payload,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply =
        match call_supervisor(socket, "POST", format!("{MAIL_BASE}/prune"), Some(payload)).await {
            Ok(reply) => reply,
            Err(failure) => return ui_action_failure(&state, &headers, failure),
        };
    let report: PruneReport = match decode_supervisor_json(reply) {
        Ok(report) => report,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "mail", "/mail");
    let (blob_errors, blob_errors_total, blob_errors_truncated) = list_preview(&report.blob_errors);
    let (has_storage, storage) = match &report.remaining_storage {
        Some(report) => (true, StorageView::from(report)),
        None => (false, StorageView::default()),
    };
    let storage_error = report.storage_error.unwrap_or_default();
    let template = MailPruneTemplate {
        shell,
        heading: if report.dry_run {
            "Mail prune dry run".to_owned()
        } else {
            "Mail prune result".to_owned()
        },
        dry_run: report.dry_run,
        cutoff: report.cutoff,
        messages_deleted: report.messages_deleted,
        tags_deleted: report.tags_deleted,
        occurrences_deleted: report.occurrences_deleted,
        blobs_deleted: report.blobs_deleted,
        bytes_freed: report.bytes_freed,
        invalid_timestamps_retained: report.invalid_timestamps_retained,
        has_blob_errors: !blob_errors.is_empty(),
        blob_errors,
        blob_errors_total,
        blob_errors_truncated,
        has_storage_error: !storage_error.is_empty(),
        storage_error,
        has_storage,
        storage,
        completed_at: report.completed_at,
    };
    no_store_response(render_response(&template, StatusCode::OK))
}

/// `POST /mail/prune/orphans`: explicit orphan blob prune.
pub(crate) async fn mail_prune_orphans(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: PruneOrphansForm = match parse_form_body(&body, "prune orphan blobs") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if !is_truthy(form.confirm.as_deref()) {
        return ui_action_failure(
            &state,
            &headers,
            MailFailure::local(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_failed",
                "Orphan blob prune requires the explicit confirmation checkbox.",
            ),
        );
    }
    let dry_run = is_truthy(form.dry_run.as_deref());
    let payload = json!({ "dry_run": dry_run, "confirm": true });
    let payload = match encode_json(&payload) {
        Ok(payload) => payload,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "POST",
        format!("{MAIL_BASE}/prune/orphans"),
        Some(payload),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let report: PruneOrphanBlobsReport = match decode_supervisor_json(reply) {
        Ok(report) => report,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "mail", "/mail");
    let (blob_errors, blob_errors_total, blob_errors_truncated) = list_preview(&report.blob_errors);
    let (has_storage, storage) = match &report.remaining_storage {
        Some(report) => (true, StorageView::from(report)),
        None => (false, StorageView::default()),
    };
    let storage_error = report.storage_error.unwrap_or_default();
    let template = MailOrphansTemplate {
        shell,
        heading: if report.dry_run {
            "Orphan blob prune dry run".to_owned()
        } else {
            "Orphan blob prune result".to_owned()
        },
        dry_run: report.dry_run,
        blobs_deleted: report.blobs_deleted,
        bytes_freed: report.bytes_freed,
        has_blob_errors: !blob_errors.is_empty(),
        blob_errors,
        blob_errors_total,
        blob_errors_truncated,
        has_storage_error: !storage_error.is_empty(),
        storage_error,
        has_storage,
        storage,
        completed_at: report.completed_at,
    };
    no_store_response(render_response(&template, StatusCode::OK))
}

async fn worker_control(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
    suffix: &'static str,
    notice: &'static str,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let form: FormBase = match parse_form_body(&body, "worker control") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let socket = match resolve_supervisor_socket(&state) {
        Ok(socket) => socket,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    let reply = match call_supervisor(
        socket,
        "POST",
        format!("{MAIL_BASE}/worker/{suffix}"),
        Some(Vec::new()),
    )
    .await
    {
        Ok(reply) => reply,
        Err(failure) => return ui_action_failure(&state, &headers, failure),
    };
    if let Err(failure) = decode_supervisor_json::<WorkerControlResponse>(reply) {
        return ui_action_failure(&state, &headers, failure);
    }
    redirect_303(&format!("/mail?notice={notice}"))
}

pub(crate) async fn mail_worker_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    worker_control(state, headers, body, "start", "worker_started").await
}

pub(crate) async fn mail_worker_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    worker_control(state, headers, body, "stop", "worker_stopped").await
}

// ---------------------------------------------------------------------------
// Hub operator JSON API
// ---------------------------------------------------------------------------

struct ParsedJsonObject {
    csrf: Option<String>,
    value: Map<String, Value>,
    encoded: Vec<u8>,
}

fn parse_json_object_body(body: &[u8], allow_empty: bool) -> Result<ParsedJsonObject, Response> {
    if body.len() > MAX_MAIL_JSON_BODY_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("request body exceeds {MAX_MAIL_JSON_BODY_BYTES} bytes"),
        ));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        if allow_empty {
            return Ok(ParsedJsonObject {
                csrf: None,
                value: Map::new(),
                encoded: b"{}".to_vec(),
            });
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
        Some(_) => {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "_csrf must be a string",
            ))
        }
        None => None,
    };
    let encoded = serde_json::to_vec(&Value::Object(map.clone())).map_err(|_| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "could not encode request body",
        )
    })?;
    Ok(ParsedJsonObject {
        csrf,
        value: map,
        encoded,
    })
}

fn reject_unknown_fields(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), Response> {
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("unknown field {}", bounded_text(key, 64)),
        ));
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CsrfOnlyForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

fn extract_optional_csrf(headers: &HeaderMap, body: &[u8]) -> Result<Option<String>, Response> {
    if body.len() > MAX_MAIL_JSON_BODY_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("request body exceeds {MAX_MAIL_JSON_BODY_BYTES} bytes"),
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
        let form: CsrfOnlyForm = serde_urlencoded::from_bytes(body).map_err(|_| {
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
    let Some(map) = value.as_object() else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        ));
    };
    reject_unknown_fields(map, &["_csrf"])?;
    match map.get("_csrf") {
        Some(Value::String(token)) => Ok(Some(token.clone())),
        Some(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "_csrf must be a string",
        )),
        None => Ok(None),
    }
}

fn parse_query<T: Default + DeserializeOwned>(raw: Option<&str>) -> Result<T, Response> {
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

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoQuery {}

fn require_no_query(raw: Option<String>) -> Result<(), Response> {
    let _: NoQuery = parse_query(raw.as_deref())?;
    Ok(())
}

fn validate_source_name_api(raw: &str) -> Result<String, Response> {
    validate_source_name(raw).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_source_name",
            format!(
                "invalid mail source name: {}",
                bounded_message(&error.to_string())
            ),
        )
    })?;
    Ok(raw.to_owned())
}

fn validate_source_value(value: &str, code: &str) -> Result<String, Response> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            code,
            "source must not be empty",
        ));
    }
    validate_source_name(trimmed).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            code,
            format!(
                "invalid mail source name: {}",
                bounded_message(&error.to_string())
            ),
        )
    })?;
    Ok(trimmed.to_owned())
}

fn validate_seq(raw: &str) -> Result<i64, Response> {
    match raw.trim().parse::<i64>() {
        Ok(seq) if seq > 0 => Ok(seq),
        _ => Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_seq",
            "message seq must be a positive integer",
        )),
    }
}

fn parse_bounded_limit(raw: &str) -> Result<usize, Response> {
    let parsed = raw.trim().parse::<usize>().map_err(|_| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "limit must be a non-negative integer",
        )
    })?;
    if parsed == 0 || parsed > MAX_LIST_LIMIT {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            format!("limit must be between 1 and {MAX_LIST_LIMIT}"),
        ));
    }
    Ok(parsed)
}

fn encode_query_pairs(pairs: &[(&str, String)]) -> Result<String, Response> {
    let mut parts = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        let encoded = serde_urlencoded::to_string([(*key, value.as_str())]).map_err(|_| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "could not encode query string",
            )
        })?;
        if !encoded.is_empty() {
            parts.push(encoded);
        }
    }
    Ok(parts.join("&"))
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
                .unwrap_or_else(|| format!("Mail supervisor returned HTTP {}", status.as_u16()));
            json_error(status, &code, &message)
        }
        Ok(value) => (status, Json(value)).into_response(),
        Err(_) if status.is_success() => json_error(
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
            "Mail supervisor returned an invalid JSON response",
        ),
        Err(_) => json_error(
            status,
            "upstream_error",
            format!("Mail supervisor returned HTTP {}", status.as_u16()),
        ),
    };
    if no_store {
        apply_no_store(&mut response);
    }
    response
}

/// `GET /api/v1/mail/health`.
pub(crate) async fn api_mail_health(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    proxy_supervisor_json(&state, "GET", format!("{MAIL_BASE}/health"), None, false).await
}

/// `GET /api/v1/mail/sources`.
pub(crate) async fn api_mail_list_sources(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    proxy_supervisor_json(&state, "GET", format!("{MAIL_BASE}/sources"), None, false).await
}

/// `POST /api/v1/mail/sources`.
pub(crate) async fn api_mail_add_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let parsed = match parse_json_object_body(&body, false) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(response) =
        reject_unknown_fields(&parsed.value, &["name", "kind", "path", "enabled"])
    {
        return response;
    }
    if let Err(response) = require_csrf_json(&state, &headers, parsed.csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "POST",
        format!("{MAIL_BASE}/sources"),
        Some(parsed.encoded),
        false,
    )
    .await
}

/// `GET /api/v1/mail/sources/{name}`.
pub(crate) async fn api_mail_get_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let name = match validate_source_name_api(&name) {
        Ok(name) => name,
        Err(response) => return response,
    };
    proxy_supervisor_json(
        &state,
        "GET",
        format!("{MAIL_BASE}/sources/{name}"),
        None,
        false,
    )
    .await
}

/// `PATCH /api/v1/mail/sources/{name}`.
pub(crate) async fn api_mail_update_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let name = match validate_source_name_api(&name) {
        Ok(name) => name,
        Err(response) => return response,
    };
    let parsed = match parse_json_object_body(&body, false) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(response) = reject_unknown_fields(&parsed.value, &["kind", "path", "enabled"]) {
        return response;
    }
    if let Err(response) = require_csrf_json(&state, &headers, parsed.csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "PATCH",
        format!("{MAIL_BASE}/sources/{name}"),
        Some(parsed.encoded),
        false,
    )
    .await
}

/// `DELETE /api/v1/mail/sources/{name}`.
pub(crate) async fn api_mail_delete_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let name = match validate_source_name_api(&name) {
        Ok(name) => name,
        Err(response) => return response,
    };
    let csrf = match extract_optional_csrf(&headers, &body) {
        Ok(csrf) => csrf,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "DELETE",
        format!("{MAIL_BASE}/sources/{name}"),
        None,
        false,
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiSourceFilesQuery {
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiScanQuery {
    source: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiScanForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

/// `GET /api/v1/mail/sources/{name}/files?limit=<n>`.
pub(crate) async fn api_mail_source_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let name = match validate_source_name_api(&name) {
        Ok(name) => name,
        Err(response) => return response,
    };
    let query: ApiSourceFilesQuery = match parse_query(raw_query.as_deref()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let base = format!("{MAIL_BASE}/sources/{name}/files");
    let path = match query.limit {
        Some(raw) => {
            let limit = match parse_bounded_limit(&raw) {
                Ok(limit) => limit,
                Err(response) => return response,
            };
            let encoded = match encode_query_pairs(&[("limit", limit.to_string())]) {
                Ok(encoded) => encoded,
                Err(response) => return response,
            };
            format!("{base}?{encoded}")
        }
        None => base,
    };
    proxy_supervisor_json(&state, "GET", path, None, false).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiMessagesQuery {
    after_seq: Option<String>,
    limit: Option<String>,
    source: Option<String>,
    tag: Option<String>,
    parse_status: Option<String>,
    message_id: Option<String>,
}

fn non_empty_query_value(value: Option<String>, field: &str) -> Result<Option<String>, Response> {
    match value {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_query",
                    format!("{field} must not be empty"),
                ))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
    }
}

/// `GET /api/v1/mail/messages?...`.
pub(crate) async fn api_mail_list_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let query: ApiMessagesQuery = match parse_query(raw_query.as_deref()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let mut pairs: Vec<(&str, String)> = Vec::new();
    if let Some(raw) = query.after_seq {
        let trimmed = raw.trim();
        let parsed = match trimmed.parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_query",
                    "after_seq must be a non-negative integer",
                )
            }
        };
        pairs.push(("after_seq", parsed.to_string()));
    }
    if let Some(raw) = query.limit {
        let limit = match parse_bounded_limit(&raw) {
            Ok(limit) => limit,
            Err(response) => return response,
        };
        pairs.push(("limit", limit.to_string()));
    }
    if let Some(raw) = query.source {
        let source = match validate_source_value(&raw, "invalid_query") {
            Ok(source) => source,
            Err(response) => return response,
        };
        pairs.push(("source", source));
    }
    let tag = match non_empty_query_value(query.tag, "tag") {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Some(value) = tag {
        pairs.push(("tag", value));
    }
    let parse_status = match non_empty_query_value(query.parse_status, "parse_status") {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Some(value) = parse_status {
        pairs.push(("parse_status", value));
    }
    let message_id = match non_empty_query_value(query.message_id, "message_id") {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Some(value) = message_id {
        pairs.push(("message_id", value));
    }
    let base = format!("{MAIL_BASE}/messages");
    let path = if pairs.is_empty() {
        base
    } else {
        let encoded = match encode_query_pairs(&pairs) {
            Ok(encoded) => encoded,
            Err(response) => return response,
        };
        format!("{base}?{encoded}")
    };
    proxy_supervisor_json(&state, "GET", path, None, false).await
}

/// `GET /api/v1/mail/messages/{seq}`.
pub(crate) async fn api_mail_get_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(seq): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let seq = match validate_seq(&seq) {
        Ok(seq) => seq,
        Err(response) => return response,
    };
    proxy_supervisor_json(
        &state,
        "GET",
        format!("{MAIL_BASE}/messages/{seq}"),
        None,
        false,
    )
    .await
}

/// `POST /api/v1/mail/scan` (optional query/body `source`).
pub(crate) async fn api_mail_scan(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    let query: ApiScanQuery = match parse_query(raw_query.as_deref()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let query_source = match query.source {
        Some(raw) => match validate_source_value(&raw, "invalid_query") {
            Ok(source) => Some(source),
            Err(response) => return response,
        },
        None => None,
    };
    if body.len() > MAX_MAIL_JSON_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("request body exceeds {MAX_MAIL_JSON_BODY_BYTES} bytes"),
        );
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (csrf, body_source) = if body.iter().all(u8::is_ascii_whitespace) {
        (None, None)
    } else if content_type.contains("application/x-www-form-urlencoded") {
        let form: ApiScanForm = match serde_urlencoded::from_bytes(&body) {
            Ok(form) => form,
            Err(_) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "invalid form body",
                )
            }
        };
        let source = match form.source {
            Some(raw) => match validate_source_value(&raw, "invalid_request") {
                Ok(source) => Some(source),
                Err(response) => return response,
            },
            None => None,
        };
        (form.csrf, source)
    } else {
        let parsed = match parse_json_object_body(&body, true) {
            Ok(parsed) => parsed,
            Err(response) => return response,
        };
        if let Err(response) = reject_unknown_fields(&parsed.value, &["source"]) {
            return response;
        }
        let source = match parsed.value.get("source") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => match validate_source_value(raw, "invalid_request") {
                Ok(source) => Some(source),
                Err(response) => return response,
            },
            Some(_) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "source must be a string",
                )
            }
        };
        (parsed.csrf, source)
    };
    if let Err(response) = require_csrf_json(&state, &headers, csrf.as_deref()) {
        return response;
    }
    if query_source.is_some() && body_source.is_some() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "source must be supplied either as query or JSON body, not both",
        );
    }
    let (path, forward) = if let Some(source) = query_source {
        let encoded = match encode_query_pairs(&[("source", source)]) {
            Ok(encoded) => encoded,
            Err(response) => return response,
        };
        (format!("{MAIL_BASE}/scan?{encoded}"), b"{}".to_vec())
    } else if let Some(source) = body_source {
        let encoded = match encode_json(&json!({ "source": source })) {
            Ok(encoded) => encoded,
            Err(failure) => return api_failure_response(failure, false),
        };
        (format!("{MAIL_BASE}/scan"), encoded)
    } else {
        (format!("{MAIL_BASE}/scan"), b"{}".to_vec())
    };
    proxy_supervisor_json(&state, "POST", path, Some(forward), false).await
}

async fn api_post_no_body(
    state: AppState,
    headers: HeaderMap,
    raw_query: Option<String>,
    body: Bytes,
    suffix: &'static str,
    no_store: bool,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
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
        format!("{MAIL_BASE}/{suffix}"),
        None,
        no_store,
    )
    .await
}

/// `POST /api/v1/mail/reload`.
pub(crate) async fn api_mail_reload(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, raw_query, body, "reload", false).await
}

/// `POST /api/v1/mail/verify-storage`.
pub(crate) async fn api_mail_verify_storage(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, raw_query, body, "verify-storage", true).await
}

/// `POST /api/v1/mail/worker/start`.
pub(crate) async fn api_mail_worker_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, raw_query, body, "worker/start", false).await
}

/// `POST /api/v1/mail/worker/stop`.
pub(crate) async fn api_mail_worker_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    api_post_no_body(state, headers, raw_query, body, "worker/stop", false).await
}

/// `POST /api/v1/mail/prune`.
pub(crate) async fn api_mail_prune(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let parsed = match parse_json_object_body(&body, false) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(response) = reject_unknown_fields(&parsed.value, &["cutoff", "dry_run", "confirm"]) {
        return response;
    }
    if let Err(response) = require_csrf_json(&state, &headers, parsed.csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "POST",
        format!("{MAIL_BASE}/prune"),
        Some(parsed.encoded),
        true,
    )
    .await
}

/// `POST /api/v1/mail/prune/orphans`.
pub(crate) async fn api_mail_prune_orphans(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = require_operator_json(&state, &headers) {
        return response;
    }
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let parsed = match parse_json_object_body(&body, false) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(response) = reject_unknown_fields(&parsed.value, &["dry_run", "confirm"]) {
        return response;
    }
    if let Err(response) = require_csrf_json(&state, &headers, parsed.csrf.as_deref()) {
        return response;
    }
    proxy_supervisor_json(
        &state,
        "POST",
        format!("{MAIL_BASE}/prune/orphans"),
        Some(parsed.encoded),
        true,
    )
    .await
}
