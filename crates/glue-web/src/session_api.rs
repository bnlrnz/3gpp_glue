//! Typed Mirko session `/api/v1` routes and deterministic OpenAPI document
//! (S6-30).
//!
//! Mounted on the session role's internal router only (`Role::Session` has no
//! public listener); the legacy `/api/...` routes in [`crate::session`] stay
//! unchanged. Every `/api/v1` route requires the authenticated session cookie
//! (including `/api/v1/openapi.json`). Mutations additionally require the
//! session CSRF token via `X-CSRF-Token`, query `_csrf`, or a JSON body `_csrf`
//! field (the raw Excel upload has no JSON body and uses the header/query).
//!
//! All errors use [`glue_meetings::api::ErrorResponse`]:
//! `{ "error": "<code>", "message": "<bounded message>" }`.
//!
//! SSE `GET /api/v1/events` emits the initial `event: ready` frame, then typed
//! [`glue_meetings::api::SessionEventEnvelope`] frames on `event: change`,
//! supports `?after=`/`Last-Event-ID`, and keeps connections alive with a
//! `: keepalive` comment every 10 seconds.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use glue_meetings::api::{
    ErrorResponse, ExcelImportResponse, FetchResponse, FinalizeResponse, LineageViewsResponse,
    MeetingInfoResponse, MeetingResponse, NodeHiddenRequest, NodeHiddenResponse, NodeStatusRequest,
    NodeStatusResponse, NotePatch, NoteRequest, NotificationSeenRequest, NotificationSeenResponse,
    SessionEventEnvelope, SessionInfo, SessionStatusResponse, SettingsResponse, SyncResponse,
};
use glue_meetings::artifacts::{
    ArtifactError, ArtifactListQuery, ArtifactMetadata, ArtifactOpenRequest, ArtifactOpenService,
    ArtifactReadOptions, ArtifactService, ArtifactStream, DEFAULT_MAX_UPLOAD_BYTES,
};
use glue_meetings::config::MeetingConfig;
use glue_meetings::db::MirkoDbError;
use glue_meetings::export::{
    render_markdown, ExportError, ExportOptions, FinalizeOptions, FinalizeResult,
};
use glue_meetings::folder::{MeetingFolder, MeetingFolderError};
use glue_meetings::lineage::filter::{visible_lineage, LineageFilters as LineageFilterControls};
use glue_meetings::lineage::layout::{
    layout_lineage, layout_lineage_with_options, LayoutOptions, LineageLayout,
};
use glue_meetings::mail::consumer::{
    load_central_mail_state, CentralMailClientError, CentralMailConsumerError,
    CentralMailCursorState,
};
use glue_meetings::mail::sources::{validate_source_name, MailSource};
use glue_meetings::repository::assertions::{
    add_assertion, list_conflicts, resolve_conflict, set_assertion_state, AddAssertionResult,
    Assertion, AssertionError, AssertionStatePatch, Conflict, NewAssertion, ResolveConflictRequest,
};
use glue_meetings::repository::collab::{
    discovery, log, notifications, sync_status, DiscoveryAction, DiscoveryItem, DiscoveryKind,
    DiscoveryQuery, NotificationItem, NotificationQuery, SyncStatus, SyncStatusQuery, UserAction,
    UserActionOrder, UserActionQuery,
};
use glue_meetings::repository::lineage::{lineage_in_db, LineageQuery};
use glue_meetings::repository::mutations::{
    add_note, delete_note, mark_notifications_seen, set_node_hidden, set_node_status, set_tracked,
    update_note, MutationError, NodeStatus, DEFAULT_NOTE_SOURCE,
};
use glue_meetings::repository::tdocs::{
    find_tdoc, get_draft, get_mail_in_folder, list_mail, list_tdocs, timeline, DraftDetail,
    MailDetail, MailListQuery, MailSummary, TdocDetail, TdocListQuery, TdocReadError,
    TimelineEvent, DEFAULT_MAIL_LIMIT, MAX_MAIL_LIMIT,
};
use glue_meetings::runtime::{bounded_message, MeetingOpsError, SessionRuntime};
use glue_meetings::scheduler::{
    current_interval_with_mode, meeting_is_active, meeting_is_active_local, LocalDateTime,
    SchedulerError,
};
use glue_meetings::settings::{
    list_lineage_views, replace_lineage_views, update_mail_sources, update_settings_view,
    LineageViewsUpdate, SettingsError, SettingsPatch, SettingsView,
};
use glue_meetings::sync::FetchOptions;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio_stream::wrappers::ReceiverStream;

use crate::auth;
use crate::openapi;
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
const DEFAULT_TDOC_LIMIT: i64 = 100;
const MAX_TDOC_LIMIT: i64 = 500;
const MAX_DISCOVERY_LIMIT: usize = 1000;

// ---------------------------------------------------------------------------
// Errors, auth, CSRF, body and query helpers
// ---------------------------------------------------------------------------

fn typed_error(status: StatusCode, code: &str, message: impl AsRef<str>) -> Response {
    let message: String = bounded_message(message.as_ref());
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

fn payload_too_large(limit: usize) -> Response {
    typed_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("request body exceeds {limit} bytes"),
    )
}

fn not_found(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::NOT_FOUND, "not_found", message)
}

fn internal_error(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
}

fn conflict(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::CONFLICT, "conflict", message)
}

fn require_auth(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if auth::is_operator(state, headers) {
        Ok(())
    } else {
        Err(typed_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "operator authentication required",
        ))
    }
}

fn require_csrf_token(
    state: &AppState,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(), Response> {
    if auth::verify_csrf(state, headers, token) {
        Ok(())
    } else {
        Err(typed_error(
            StatusCode::FORBIDDEN,
            "csrf_failed",
            "invalid or missing CSRF token",
        ))
    }
}

fn session_runtime(state: &AppState) -> Result<Arc<SessionRuntime>, Response> {
    state.session_runtime().cloned().ok_or_else(|| {
        typed_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "session_runtime_unavailable",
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

fn meeting_response(config: &MeetingConfig) -> MeetingResponse {
    MeetingResponse {
        schema_version: config.schema_version,
        id: config.meeting.id.clone(),
        title: config.meeting.title.clone(),
        timezone: config.meeting.timezone.clone(),
        days: config.meeting.days.clone(),
        hours: glue_meetings::api::HoursResponse {
            start: config.meeting.hours.start.clone(),
            end: config.meeting.hours.end.clone(),
        },
        tdoc_series_prefix: config.meeting.tdoc_series_prefix.clone(),
        source_kind: config.source.kind.clone(),
        endpoint: config.source.endpoint_id(),
        bar_color: config.ui.bar_color.clone(),
    }
}

fn tdoc_read_error(error: TdocReadError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        TdocReadError::NotFound { .. } => not_found(message),
        _ => internal_error(message),
    }
}

fn folder_error(error: MeetingFolderError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MeetingFolderError::Config(_) => validation_failed(message),
        _ => internal_error(message),
    }
}

fn db_error(error: MirkoDbError) -> Response {
    folder_error(error.into())
}

fn settings_error(error: SettingsError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        SettingsError::Folder(_) => internal_error(message),
        _ => validation_failed(message),
    }
}

fn mutation_error(error: MutationError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MutationError::NotFound { .. } => not_found(message),
        MutationError::EmptyNoteBody
        | MutationError::InvalidStatus { .. }
        | MutationError::InvalidTargetKind { .. }
        | MutationError::InvalidTargetRef { .. } => validation_failed(message),
        MutationError::Sqlite(_) => internal_error("database error"),
    }
}

fn assertion_error(error: AssertionError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        AssertionError::NotFound { .. } => not_found(message),
        AssertionError::ConflictNotOpen { .. } => conflict(message),
        AssertionError::Mutation(error) => mutation_error(error),
        AssertionError::Sqlite(_) | AssertionError::Agenda(_) => internal_error(message),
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
        | AssertionError::InvalidPromotion { .. } => validation_failed(message),
    }
}

fn ops_error(error: MeetingOpsError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MeetingOpsError::Locked {
            resource,
            existing_operation,
        } => conflict(format!(
            "meeting resource `{resource}` is locked{}",
            existing_operation
                .map(|id| format!(" by operation {id}"))
                .unwrap_or_default()
        )),
        MeetingOpsError::Lock(_) => conflict(message),
        MeetingOpsError::InvalidConfig(_) | MeetingOpsError::InvalidInput(_) => {
            invalid_request(message)
        }
        MeetingOpsError::Agenda(_) => validation_failed(message),
        MeetingOpsError::Folder(error) => folder_error(error),
        MeetingOpsError::Config(_) => validation_failed(message),
        MeetingOpsError::Db(error) => db_error(error),
        MeetingOpsError::CentralMail(error) => central_mail_error(error),
        _ => internal_error(message),
    }
}

fn central_mail_error(error: CentralMailConsumerError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        CentralMailConsumerError::InvalidSelectionName { .. }
        | CentralMailConsumerError::UnknownSource { .. }
        | CentralMailConsumerError::DisabledSource { .. }
        | CentralMailConsumerError::DuplicateSource { .. } => validation_failed(message),
        CentralMailConsumerError::Client(client) => match client {
            CentralMailClientError::InvalidSocket
            | CentralMailClientError::Connect(_)
            | CentralMailClientError::Timeout
            | CentralMailClientError::Transport(_) => {
                typed_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
            }
            CentralMailClientError::Http { status, .. } if status >= 500 => {
                typed_error(StatusCode::BAD_GATEWAY, "upstream_error", message)
            }
            _ => internal_error(message),
        },
        CentralMailConsumerError::Folder(_)
        | CentralMailConsumerError::Config(_)
        | CentralMailConsumerError::Db(_)
        | CentralMailConsumerError::Sqlite(_)
        | CentralMailConsumerError::Json(_)
        | CentralMailConsumerError::Ingest(_) => internal_error(message),
    }
}

fn artifact_error(error: ArtifactError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        ArtifactError::NotFound { .. } => not_found(message),
        ArtifactError::MissingBlob { .. } => not_found("artifact blob is not cached"),
        ArtifactError::TooLarge { .. } => {
            typed_error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
        }
        ArtifactError::OpenDenied { .. } | ArtifactError::UnsafePath { .. } => {
            typed_error(StatusCode::FORBIDDEN, "forbidden", message)
        }
        ArtifactError::InvalidRequest(_) => invalid_request(message),
        ArtifactError::AlreadyExists { .. } => conflict(message),
        ArtifactError::CorruptBlob { .. } => internal_error("artifact blob is corrupt"),
        ArtifactError::Io { .. } => internal_error("artifact storage error"),
        ArtifactError::Folder(_)
        | ArtifactError::Db(_)
        | ArtifactError::Sqlite(_)
        | ArtifactError::Blob(_)
        | ArtifactError::Containment(_)
        | ArtifactError::Json(_) => internal_error(message),
    }
}

fn export_error(error: ExportError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        ExportError::Folder(error) => folder_error(error),
        ExportError::Config(_) => validation_failed(message),
        _ => internal_error(message),
    }
}

fn lineage_error(error: glue_meetings::repository::lineage::LineageError) -> Response {
    let message = bounded_message(&error.to_string());
    internal_error(message)
}

async fn blocking_response<F>(work: F) -> Response
where
    F: FnOnce() -> Result<Response, Response> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(response)) => response,
        Ok(Err(response)) => response,
        Err(error) => internal_error(format!("session task failed: {error}")),
    }
}

#[derive(Debug, Default, Deserialize)]
struct CsrfQuery {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn read_body(body: Result<Bytes, BytesRejection>, limit: usize) -> Result<Bytes, Response> {
    match body {
        Ok(bytes) if bytes.len() > limit => Err(payload_too_large(limit)),
        Ok(bytes) => Ok(bytes),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            Err(payload_too_large(limit))
        }
        Err(_) => Err(invalid_request("failed to read request body")),
    }
}

async fn read_json_object(
    body: Result<Bytes, BytesRejection>,
    limit: usize,
) -> Result<Map<String, Value>, Response> {
    let bytes = read_body(body, limit).await?;
    parse_json_object(&bytes)
}

fn parse_json_object(bytes: &[u8]) -> Result<Map<String, Value>, Response> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(invalid_request("request body must be a JSON object"));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| invalid_request(format!("invalid JSON body: {error}")))?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(invalid_request("request body must be a JSON object")),
    }
}

fn take_csrf(object: &mut Map<String, Value>) -> Result<Option<String>, Response> {
    match object.remove("_csrf") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(token)) if !token.is_empty() => Ok(Some(token)),
        Some(_) => Err(validation_failed("_csrf must be a non-empty string")),
    }
}

fn require_json<T: DeserializeOwned>(object: Map<String, Value>) -> Result<T, Response> {
    serde_json::from_value(Value::Object(object))
        .map_err(|error| validation_failed(format!("invalid request body: {error}")))
}

fn parse_bool_param(value: Option<&str>, default: bool, field: &str) -> Result<bool, Response> {
    let Some(raw) = value else {
        return Ok(default);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(invalid_query(format!("{field} must be a boolean"))),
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
    let parsed = raw
        .trim()
        .parse::<i64>()
        .map_err(|_| invalid_query(format!("{field} must be an integer")))?;
    if parsed < min || parsed > max {
        return Err(invalid_query(format!(
            "{field} must be between {min} and {max}"
        )));
    }
    Ok(parsed)
}

fn parse_path_id(raw: &str, field: &str) -> Result<i64, Response> {
    raw.trim()
        .parse::<i64>()
        .map_err(|_| invalid_request(format!("{field} must be an integer")))
}

fn parse_query_list(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

// ---------------------------------------------------------------------------
// Shared central mail settings and backfill helpers
// ---------------------------------------------------------------------------

/// Best-effort sync of cached mail-filter tags to the supervisor after the
/// session process persisted a new `meeting_tags` list. Legacy standalone
/// sessions without a supervisor socket simply skip this.
pub(crate) fn sync_supervisor_mail_tags(state: &AppState, tags: &[String]) -> Result<(), String> {
    let Some(meetings) = state.config().meetings.as_ref() else {
        return Ok(());
    };
    let Some(session_id) = meetings.session_id.as_deref() else {
        return Ok(());
    };
    let Some(socket) = meetings
        .supervisor_socket
        .as_ref()
        .or(meetings.supervisor_mail_socket.as_ref())
    else {
        return Ok(());
    };
    let body = serde_json::to_vec(&json!({ "meeting_tags": tags }))
        .map_err(|error| format!("cannot encode mail tags update: {error}"))?;
    let path = format!("/internal/v1/meetings/sessions/{session_id}/mail-tags");
    let response = crate::internal_http::request_unix(
        socket,
        "POST",
        &path,
        Some(&body),
        Some("application/json"),
        Duration::from_secs(5),
        1024 * 1024,
    )?;
    if response.status != 200 {
        return Err(format!(
            "supervisor mail-tags update returned HTTP {}",
            response.status
        ));
    }
    Ok(())
}

/// Outcome of applying a session settings patch, including any tag-change
/// side effects.
pub(crate) struct SettingsUpdateOutcome {
    pub view: SettingsView,
    pub mail_tags_changed: bool,
    pub backfill_new_messages: Option<usize>,
    pub mail_backfill_error: Option<String>,
    pub supervisor_sync_error: Option<String>,
}

/// Applies a settings patch and, when `meeting_tags` changed, syncs the
/// supervisor's cached metadata and immediately consumes central mail (which
/// backfills newly accepted tags and prunes removed ones).
pub(crate) fn apply_settings_update(
    state: &AppState,
    runtime: &SessionRuntime,
    patch: &SettingsPatch,
) -> Result<SettingsUpdateOutcome, SettingsError> {
    let before = runtime
        .folder()
        .load_config()
        .map(|loaded| loaded.config.meeting_tags)
        .unwrap_or_default();
    let view = update_settings_view(runtime.folder(), patch)?;
    let mail_tags_changed = view.meeting_tags != before;
    let mut backfill_new_messages = None;
    let mut mail_backfill_error = None;
    let mut supervisor_sync_error = None;
    if mail_tags_changed {
        if let Err(error) = sync_supervisor_mail_tags(state, &view.meeting_tags) {
            supervisor_sync_error = Some(error);
        }
        if runtime.central_mail_client().is_some() {
            match runtime.ingest_central_mail() {
                Ok(outcome) => backfill_new_messages = Some(outcome.outcome.new_messages),
                Err(error) => mail_backfill_error = Some(error.to_string()),
            }
        }
    }
    Ok(SettingsUpdateOutcome {
        view,
        mail_tags_changed,
        backfill_new_messages,
        mail_backfill_error,
        supervisor_sync_error,
    })
}

/// Validates a session mail-source selection against the supervisor's global
/// source list: lexical source-name grammar, no duplicates, every name must
/// exist and be enabled. Empty selection is valid ("all enabled sources") and
/// returns an empty list.
pub(crate) fn validate_mail_source_selection(
    selection: &[String],
    sources: &[MailSource],
) -> Result<Vec<String>, String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut validated = Vec::with_capacity(selection.len());
    for name in selection {
        if name.is_empty() {
            return Err("mail source name must not be empty".to_owned());
        }
        validate_source_name(name)
            .map_err(|error| format!("invalid mail source name {name:?}: {error}"))?;
        if !seen.insert(name.clone()) {
            return Err(format!("duplicate mail source in selection: {name:?}"));
        }
        let Some(source) = sources.iter().find(|source| source.name == *name) else {
            return Err(format!("unknown mail source: {name:?}"));
        };
        if !source.enabled {
            return Err(format!("mail source is disabled: {name:?}"));
        }
        validated.push(name.clone());
    }
    Ok(validated)
}

/// Effective source names for a session selection: explicit names as
/// configured, or every enabled source for the default-all selection.
pub(crate) fn effective_mail_source_names(
    selection: &[String],
    sources: &[MailSource],
) -> Vec<String> {
    if selection.is_empty() {
        sources
            .iter()
            .filter(|source| source.enabled)
            .map(|source| source.name.clone())
            .collect()
    } else {
        selection.to_vec()
    }
}

fn mail_source_json(source: &MailSource) -> Value {
    json!({
        "name": source.name,
        "kind": source.kind.as_str(),
        "path": source.path,
        "enabled": source.enabled,
        "healthy": source.is_healthy(),
        "created_at": source.created_at,
        "updated_at": source.updated_at,
        "last_scan_at": source.last_scan_at,
        "last_success_at": source.last_success_at,
        "last_error": source.last_error,
        "config_revision": source.config_revision,
    })
}

fn load_cursor_for_response(
    folder: &MeetingFolder,
    warnings: &mut Vec<String>,
) -> Result<Option<CentralMailCursorState>, Response> {
    match load_central_mail_state(folder) {
        Ok(state) => Ok(state),
        Err(CentralMailConsumerError::Json(_)) => {
            warnings.push(
                "stored central mail cursor state is malformed; the next run resets and backfills"
                    .to_owned(),
            );
            Ok(None)
        }
        Err(error) => Err(internal_error(bounded_message(&error.to_string()))),
    }
}

fn mail_settings_response(runtime: &SessionRuntime) -> Result<Value, Response> {
    let loaded = runtime.folder().load_config().map_err(folder_error)?;
    let selection = loaded.config.mail_sources.clone();
    let mut warnings: Vec<String> = Vec::new();
    let (client_available, sources, client_error) = match runtime.central_mail_client() {
        None => (
            false,
            Vec::new(),
            Some("central shared mail client is not configured for this session".to_owned()),
        ),
        Some(client) => match client.list_sources() {
            Ok(mut list) => {
                list.sort_by(|left, right| left.name.cmp(&right.name));
                (true, list, None)
            }
            Err(error) => (false, Vec::new(), Some(bounded_message(&error.to_string()))),
        },
    };
    if let Some(error) = &client_error {
        warnings.push(format!("central shared mail unavailable: {error}"));
    }
    if client_available {
        for name in &selection {
            match sources.iter().find(|source| source.name == *name) {
                None => warnings.push(format!(
                    "configured mail source {name:?} is unknown to the supervisor"
                )),
                Some(source) if !source.enabled => warnings.push(format!(
                    "configured mail source {name:?} is disabled at the supervisor"
                )),
                Some(_) => {}
            }
        }
    }
    let selected_sources = if client_available {
        effective_mail_source_names(&selection, &sources)
    } else {
        selection.clone()
    };
    let cursor_state = load_cursor_for_response(runtime.folder(), &mut warnings)?;
    let cursor_json = match cursor_state {
        Some(state) => serde_json::to_value(&state)
            .map_err(|error| internal_error(format!("cannot encode cursor state: {error}")))?,
        None => Value::Null,
    };
    Ok(json!({
        "sources": sources.iter().map(mail_source_json).collect::<Vec<_>>(),
        "count": sources.len(),
        "mail_sources": selection,
        "default_all": selection.is_empty(),
        "selected_sources": selected_sources,
        "client_available": client_available,
        "client_error": client_error,
        "cursor_state": cursor_json,
        "warnings": warnings,
    }))
}

// ---------------------------------------------------------------------------
// Status / meeting / settings / lineage views
// ---------------------------------------------------------------------------

async fn api_status_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    let meeting = meeting_response(&config);
    Json(SessionStatusResponse::new(
        config.meeting.id.clone(),
        meeting,
        status,
    ))
    .into_response()
}

async fn api_meeting_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    let settings = SettingsResponse::from(&SettingsView::from_config(&config));
    let status = runtime.status();
    let meeting = meeting_response(&config);
    Json(MeetingInfoResponse {
        meeting,
        settings,
        session: SessionInfo {
            session_id: config.meeting.id.clone(),
            role: "session".to_owned(),
            version: APP_VERSION.to_owned(),
        },
        finalized: status.finalized,
        finalized_at: status.finalized_at,
        export_path: status.export_path,
    })
    .into_response()
}

async fn api_settings_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let loaded = runtime.folder().load_config().map_err(folder_error)?;
        let view = SettingsView::from_loaded(&loaded);
        Ok(Json(SettingsResponse::from(&view)).into_response())
    })
    .await
}

async fn api_settings_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let patch = match SettingsPatch::from_json_value(&Value::Object(object)) {
        Ok(patch) => patch,
        Err(error) => return settings_error(error),
    };
    blocking_response(move || {
        let outcome = apply_settings_update(&state, &runtime, &patch).map_err(settings_error)?;
        Ok(Json(SettingsResponse::from(&outcome.view)).into_response())
    })
    .await
}

async fn api_mail_settings_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let payload = mail_settings_response(&runtime)?;
        Ok(Json(payload).into_response())
    })
    .await
}

async fn api_mail_settings_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    for key in object.keys() {
        if key != "mail_sources" {
            return validation_failed(format!("unknown field: {key}"));
        }
    }
    let Some(value) = object.remove("mail_sources") else {
        return validation_failed("mail_sources is required");
    };
    let items = match value {
        Value::Array(items) => items,
        _ => return validation_failed("mail_sources must be an array of strings"),
    };
    let mut selection = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        match item {
            Value::String(name) => selection.push(name),
            _ => return validation_failed(format!("mail_sources[{index}] must be a string")),
        }
    }
    blocking_response(move || {
        let client = runtime.central_mail_client().cloned().ok_or_else(|| {
            typed_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "central shared mail client is not configured for this session",
            )
        })?;
        let mut sources = client.list_sources().map_err(|error| {
            typed_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                format!(
                    "central shared mail is unavailable: {}",
                    bounded_message(&error.to_string())
                ),
            )
        })?;
        sources.sort_by(|left, right| left.name.cmp(&right.name));
        let validated =
            validate_mail_source_selection(&selection, &sources).map_err(validation_failed)?;
        update_mail_sources(runtime.folder(), &validated).map_err(settings_error)?;
        let payload = mail_settings_response(&runtime)?;
        Ok(Json(payload).into_response())
    })
    .await
}

async fn api_mail_backfill_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let bytes = match read_body(body, MAX_JSON_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let mut body_token = None;
    if !bytes.iter().all(u8::is_ascii_whitespace) {
        let mut object = match parse_json_object(&bytes) {
            Ok(object) => object,
            Err(response) => return response,
        };
        body_token = match take_csrf(&mut object) {
            Ok(token) => token,
            Err(response) => return response,
        };
        if let Some(key) = object.keys().next() {
            return validation_failed(format!("unknown field: {key}"));
        }
    }
    let token = body_token.or(query.csrf);
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    if runtime.central_mail_client().is_none() {
        return typed_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "central shared mail client is not configured for this session",
        );
    }
    blocking_response(move || {
        let outcome = runtime.ingest_central_mail().map_err(ops_error)?;
        let report = serde_json::to_value(&outcome.outcome)
            .map_err(|error| internal_error(format!("cannot encode backfill report: {error}")))?;
        Ok(Json(json!({
            "operation_id": outcome.operation_id,
            "report": report,
        }))
        .into_response())
    })
    .await
}

async fn api_lineage_views_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let views = list_lineage_views(runtime.folder()).map_err(settings_error)?;
        Ok(Json(LineageViewsResponse::from(&views)).into_response())
    })
    .await
}

async fn api_lineage_views_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let update = match LineageViewsUpdate::from_json_value(&Value::Object(object)) {
        Ok(update) => update,
        Err(error) => return settings_error(error),
    };
    blocking_response(move || {
        let views = replace_lineage_views(runtime.folder(), &update).map_err(settings_error)?;
        Ok(Json(LineageViewsResponse::from(&views)).into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// TDoc, draft, timeline reads
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct TdocsQueryRaw {
    agenda: Option<String>,
    #[serde(rename = "type")]
    tdoc_type: Option<String>,
    release: Option<String>,
    wi: Option<String>,
    source: Option<String>,
    state: Option<String>,
    tracked: Option<String>,
}

async fn api_tdocs_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TdocsQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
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
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let rows = list_tdocs(&connection, &list_query).map_err(tdoc_read_error)?;
        Ok(Json(rows).into_response())
    })
    .await
}

async fn api_tdoc_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
            .ok_or_else(|| not_found("tdoc not found"))?;
        Ok(Json(detail).into_response())
    })
    .await
}

async fn api_draft_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(artifact_id): AxumPath<String>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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

async fn api_timeline_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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

// ---------------------------------------------------------------------------
// Lineage / lineage layout
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct LineageQueryRaw {
    tracked: Option<String>,
    include_inactive: Option<String>,
    include_drafts: Option<String>,
    agenda: Option<String>,
    #[serde(rename = "type")]
    tdoc_type: Option<String>,
    state: Option<String>,
    source: Option<String>,
    include_ephemeral: Option<String>,
    hide_withdrawn: Option<String>,
    hide_not_treated: Option<String>,
    hide_unknown: Option<String>,
    show_hidden: Option<String>,
    label_scale: Option<String>,
}

struct ParsedLineageQuery {
    lineage: LineageQuery,
    filters: LineageFilterControls,
    label_scale: Option<f64>,
}

fn parse_lineage_query(raw: &LineageQueryRaw) -> Result<ParsedLineageQuery, Response> {
    let tracked = parse_bool_param(raw.tracked.as_deref(), false, "tracked")?;
    let include_inactive =
        parse_bool_param(raw.include_inactive.as_deref(), false, "include_inactive")?;
    let include_drafts = parse_bool_param(raw.include_drafts.as_deref(), false, "include_drafts")?;
    let include_ephemeral =
        parse_bool_param(raw.include_ephemeral.as_deref(), true, "include_ephemeral")?;
    let hide_withdrawn = parse_bool_param(raw.hide_withdrawn.as_deref(), false, "hide_withdrawn")?;
    let hide_not_treated =
        parse_bool_param(raw.hide_not_treated.as_deref(), false, "hide_not_treated")?;
    let hide_unknown = parse_bool_param(raw.hide_unknown.as_deref(), false, "hide_unknown")?;
    let show_hidden = parse_bool_param(raw.show_hidden.as_deref(), false, "show_hidden")?;
    let label_scale = match raw.label_scale.as_deref() {
        None => None,
        Some(text) => {
            let parsed = text
                .trim()
                .parse::<f64>()
                .map_err(|_| invalid_query("label_scale must be a number"))?;
            if !parsed.is_finite() || parsed <= 0.0 {
                return Err(invalid_query(
                    "label_scale must be a positive finite number",
                ));
            }
            Some(parsed)
        }
    };
    let filters = LineageFilterControls {
        agenda: parse_query_list(raw.agenda.as_deref()),
        r#type: parse_query_list(raw.tdoc_type.as_deref()),
        state: parse_query_list(raw.state.as_deref()),
        source: parse_query_list(raw.source.as_deref()),
        tracked,
        include_ephemeral,
        hide_withdrawn,
        hide_not_treated,
        hide_unknown,
        show_hidden,
    };
    Ok(ParsedLineageQuery {
        lineage: LineageQuery {
            tracked_only: tracked,
            include_inactive,
            include_drafts,
        },
        filters,
        label_scale,
    })
}

async fn api_lineage_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(raw): Query<LineageQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let parsed = match parse_lineage_query(&raw) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let raw_lineage = lineage_in_db(&runtime.db(), &parsed.lineage).map_err(lineage_error)?;
        let visible = visible_lineage(&raw_lineage, &parsed.filters);
        Ok(Json(visible).into_response())
    })
    .await
}

async fn api_lineage_layout_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(raw): Query<LineageQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let parsed = match parse_lineage_query(&raw) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let raw_lineage = lineage_in_db(&runtime.db(), &parsed.lineage).map_err(lineage_error)?;
        let visible = visible_lineage(&raw_lineage, &parsed.filters);
        let layout: LineageLayout = match parsed.label_scale {
            Some(label_scale) => {
                let options = LayoutOptions {
                    label_scale,
                    ..LayoutOptions::default()
                };
                layout_lineage_with_options(&visible, &options)
            }
            None => layout_lineage(&visible),
        };
        Ok(Json(layout).into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// Mail, discovery, conflicts, log, notifications, sync status
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct MailQueryRaw {
    tdoc: Option<String>,
    agenda: Option<String>,
    q: Option<String>,
    limit: Option<String>,
}

async fn api_mail_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MailQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    let list_query = MailListQuery {
        tdoc: query.tdoc,
        agenda: query.agenda,
        q: query.q,
        limit,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.folder().open_db_read_only().map_err(folder_error)?;
        let rows: Vec<MailSummary> =
            list_mail(&connection, &list_query).map_err(tdoc_read_error)?;
        Ok(Json(rows).into_response())
    })
    .await
}

async fn api_mail_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(email_id): AxumPath<String>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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

#[derive(Debug, Default, Deserialize)]
struct DiscoveryQueryRaw {
    kind: Option<String>,
    action: Option<String>,
    tdoc: Option<String>,
    agenda_item: Option<String>,
    limit: Option<String>,
}

fn parse_discovery_query(raw: &DiscoveryQueryRaw) -> Result<DiscoveryQuery, Response> {
    let kind = match raw.kind.as_deref() {
        None => None,
        Some("provisional_tdoc") => Some(DiscoveryKind::ProvisionalTdoc),
        Some("filename_hint") => Some(DiscoveryKind::FilenameHint),
        Some("agenda_mail") => Some(DiscoveryKind::AgendaMail),
        Some(other) => {
            return Err(invalid_query(format!(
                "kind must be one of provisional_tdoc, filename_hint, agenda_mail (got {other})"
            )))
        }
    };
    let action = match raw.action.as_deref() {
        None => None,
        Some("track") => Some(DiscoveryAction::Track),
        Some("promote") => Some(DiscoveryAction::Promote),
        Some(other) => {
            return Err(invalid_query(format!(
                "action must be track or promote (got {other})"
            )))
        }
    };
    let limit = match raw.limit.as_deref() {
        None => None,
        Some(value) => {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| invalid_query("limit must be a non-negative integer"))?;
            if parsed > MAX_DISCOVERY_LIMIT {
                return Err(invalid_query(format!(
                    "limit must be between 0 and {MAX_DISCOVERY_LIMIT}"
                )));
            }
            Some(parsed)
        }
    };
    Ok(DiscoveryQuery {
        kind,
        action,
        tdoc: raw.tdoc.clone(),
        agenda_item: raw.agenda_item.clone(),
        limit,
    })
}

async fn api_discovery_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(raw): Query<DiscoveryQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let query = match parse_discovery_query(&raw) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let items: Vec<DiscoveryItem> = discovery(&runtime.db(), &query)
            .map_err(|error| internal_error(bounded_message(&error.to_string())))?;
        Ok(Json(items).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct ConflictsQueryRaw {
    status: Option<String>,
}

async fn api_conflicts_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ConflictsQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
struct LogQueryRaw {
    limit: Option<String>,
    action: Option<String>,
    target_kind: Option<String>,
    target_ref: Option<String>,
    order: Option<String>,
}

async fn api_log_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(raw): Query<LogQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let limit = match parse_limit_param(
        raw.limit.as_deref(),
        DEFAULT_TDOC_LIMIT,
        1,
        MAX_TDOC_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let order = match raw.order.as_deref() {
        None | Some("newest_first") | Some("newest") => UserActionOrder::NewestFirst,
        Some("oldest_first") | Some("oldest") => UserActionOrder::OldestFirst,
        Some(_) => {
            return invalid_query("order must be newest_first or oldest_first");
        }
    };
    let action_query = UserActionQuery {
        action: raw.action,
        target_kind: raw.target_kind,
        target_ref: raw.target_ref,
        order,
        limit: usize::try_from(limit).unwrap_or(100),
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let rows: Vec<UserAction> = log(&runtime.db(), &action_query)
            .map_err(|error| internal_error(bounded_message(&error.to_string())))?;
        Ok(Json(rows).into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct NotificationsQueryRaw {
    limit: Option<String>,
    only_unseen: Option<String>,
}

async fn api_notifications_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(raw): Query<NotificationsQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let limit = match parse_limit_param(
        raw.limit.as_deref(),
        DEFAULT_TDOC_LIMIT,
        1,
        MAX_TDOC_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let only_unseen = match parse_bool_param(raw.only_unseen.as_deref(), false, "only_unseen") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let query = NotificationQuery {
        limit: usize::try_from(limit).unwrap_or(100),
        only_unseen,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let items: Vec<NotificationItem> = notifications(&runtime.db(), &query)
            .map_err(|error| internal_error(bounded_message(&error.to_string())))?;
        Ok(Json(items).into_response())
    })
    .await
}

async fn api_sync_status_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let config = current_config(runtime.folder())?;
        let now = runtime.now();
        let active = match meeting_is_active(&config.meeting, now) {
            Ok(active) => active,
            Err(SchedulerError::UnresolvedTimezone { .. }) => {
                meeting_is_active_local(&config.meeting, LocalDateTime::from_naive(now.naive_utc()))
                    .unwrap_or(false)
            }
            Err(_) => false,
        };
        let (interval_s, mode) = current_interval_with_mode(&config.poll, active);
        let query = SyncStatusQuery::new(config.source.endpoint_id(), interval_s, mode.as_str())
            .with_source_kind(config.source.kind.clone())
            .with_now(now);
        let status: SyncStatus = sync_status(&runtime.db(), &query)
            .map_err(|error| internal_error(bounded_message(&error.to_string())))?;
        Ok(Json(status).into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// Artifacts
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ArtifactsQueryRaw {
    tdoc_number: Option<String>,
    draft: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    logical_path: Option<String>,
    logical_path_prefix: Option<String>,
    is_ephemeral: Option<String>,
}

async fn api_artifacts_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(raw): Query<ArtifactsQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let draft = match parse_optional_bool_param(raw.draft.as_deref(), "draft") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let is_ephemeral = match parse_optional_bool_param(raw.is_ephemeral.as_deref(), "is_ephemeral")
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let query = ArtifactListQuery {
        tdoc_number: raw.tdoc_number,
        draft,
        kind: raw.kind,
        status: raw.status,
        logical_path: raw.logical_path,
        logical_path_prefix: raw.logical_path_prefix,
        is_ephemeral,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let items: Vec<ArtifactMetadata> = ArtifactService::new(runtime.folder())
            .list(&query)
            .map_err(artifact_error)?;
        Ok(Json(items).into_response())
    })
    .await
}

async fn api_artifact_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(artifact_id): AxumPath<String>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
        let metadata = ArtifactService::new(runtime.folder())
            .get(artifact_id)
            .map_err(artifact_error)?;
        Ok(Json(metadata).into_response())
    })
    .await
}

async fn api_artifact_content(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(artifact_id): AxumPath<String>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
                return internal_error(format!("session task failed: {error}"));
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
        Err(error) => Err(internal_error(format!("session task failed: {error}"))),
    }
}

async fn api_artifact_open(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(artifact_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let artifact_id = match parse_path_id(&artifact_id, "artifact_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_token(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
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
    let mut response = typed_error(
        StatusCode::RANGE_NOT_SATISFIABLE,
        "range_not_satisfiable",
        "invalid artifact byte range",
    );
    if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    response
}

// ---------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------

async fn api_sync_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    if let Err(response) = require_csrf_token(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let outcome = runtime.sync_now().map_err(ops_error)?;
        Ok(Json(SyncResponse {
            operation_id: outcome.operation_id,
            outcome: outcome.outcome,
        })
        .into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct FetchQueryRaw {
    lineage: Option<String>,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn api_fetch_tdoc_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
    Query(query): Query<FetchQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let lineage = match parse_bool_param(query.lineage.as_deref(), true, "lineage") {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_token(&state, &headers, query.csrf.as_deref()) {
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
                return Err(not_found("tdoc not found"));
            }
        }
        let options = FetchOptions::default().with_include_lineage(lineage);
        let outcome = runtime
            .fetch_tdoc(&tdoc_number, &options)
            .map_err(ops_error)?;
        let operation_id = outcome.operation_id;
        let outcome = outcome.outcome;
        Ok(Json(FetchResponse {
            operation_id,
            tdoc_number,
            outcome,
        })
        .into_response())
    })
    .await
}

async fn set_tracked_typed(
    state: AppState,
    headers: HeaderMap,
    query: CsrfQuery,
    tdoc_number: String,
    tracked: bool,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    if let Err(response) = require_csrf_token(&state, &headers, query.csrf.as_deref()) {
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
        Ok(Json(result).into_response())
    })
    .await
}

async fn api_track_tdoc_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
) -> Response {
    set_tracked_typed(state, headers, query, tdoc_number, true).await
}

async fn api_untrack_tdoc_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tdoc_number): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
) -> Response {
    set_tracked_typed(state, headers, query, tdoc_number, false).await
}

async fn api_assertion_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let input: NewAssertion = match require_json(object) {
        Ok(input) => input,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let result: AddAssertionResult =
            add_assertion(&connection, &input, now).map_err(assertion_error)?;
        Ok((StatusCode::CREATED, Json(result)).into_response())
    })
    .await
}

async fn api_assertion_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(assertion_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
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

async fn api_conflict_resolve_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conflict_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: ResolveConflictRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let resolved: Conflict =
            resolve_conflict(&connection, conflict_id, &request, now).map_err(assertion_error)?;
        Ok(Json(resolved).into_response())
    })
    .await
}

async fn api_note_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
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

async fn api_note_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(note_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let patch: NotePatch = match require_json(object) {
        Ok(patch) => patch,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let note = update_note(&connection, note_id, patch.body.as_deref(), now)
            .map_err(mutation_error)?;
        Ok(Json(note).into_response())
    })
    .await
}

async fn api_note_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(note_id): AxumPath<String>,
    Query(query): Query<CsrfQuery>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let note_id = match parse_path_id(&note_id, "note_id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Err(response) = require_csrf_token(&state, &headers, query.csrf.as_deref()) {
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

async fn api_node_status_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: NodeStatusRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let status: Option<NodeStatus> = set_node_status(
            &connection,
            &request.target_kind,
            &request.target_ref,
            request.status,
            now,
        )
        .map_err(mutation_error)?;
        Ok(Json(NodeStatusResponse {
            target_kind: request.target_kind,
            target_ref: request.target_ref,
            status: status.map(|value| value.as_str().to_owned()),
        })
        .into_response())
    })
    .await
}

async fn api_node_hidden_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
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
        Ok(Json(NodeHiddenResponse {
            target_kind: request.target_kind,
            target_ref: request.target_ref,
            hidden,
        })
        .into_response())
    })
    .await
}

async fn api_notifications_seen_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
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
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let request: NotificationSeenRequest = match require_json(object) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.refs.len() > MAX_NOTIFICATION_REFS {
        return validation_failed(format!(
            "refs must contain at most {MAX_NOTIFICATION_REFS} entries"
        ));
    }
    blocking_response(move || {
        let connection = runtime.db().connect().map_err(db_error)?;
        let now = runtime.now();
        let marked =
            mark_notifications_seen(&connection, &request.refs, now).map_err(mutation_error)?;
        Ok(Json(NotificationSeenResponse { marked }).into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// Excel import / finalize / export
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ExcelImportQuery {
    filename: Option<String>,
    force: Option<String>,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn api_import_excel_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ExcelImportQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    if let Err(response) = require_csrf_token(&state, &headers, query.csrf.as_deref()) {
        return response;
    }
    let filename = match query.filename {
        Some(name) if !name.is_empty() => name,
        _ => return invalid_request("filename query parameter is required"),
    };
    let basename = filename.rsplit('/').next().unwrap_or("");
    let lowercase = filename.to_ascii_lowercase();
    if basename != filename
        || filename.contains('\\')
        || filename.chars().any(char::is_control)
        || !(lowercase.ends_with(".xlsx") || lowercase.ends_with(".xls"))
    {
        return invalid_request("filename must be a plain .xlsx or .xls name");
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
        return invalid_request("empty workbook");
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let outcome = runtime
            .upload_excel(&filename, &bytes, force)
            .map_err(ops_error)?;
        let operation_id = outcome.operation_id;
        let result = outcome.outcome;
        let loaded = runtime.folder().load_config().map_err(folder_error)?;
        let mut config = loaded.config;
        config.paths.excel = filename.clone();
        runtime
            .folder()
            .update_config(&config)
            .map_err(folder_error)?;
        Ok(Json(ExcelImportResponse {
            operation_id,
            status: result.status.as_str().to_owned(),
            path: filename,
            row_count: result.row_count,
            edge_count: result.edge_count,
            issue_count: result.issue_count,
            ingest_run_id: result.ingest_run_id,
            content_hash: result.content_hash,
        })
        .into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct FinalizeQuery {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

async fn api_finalize_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FinalizeQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let bytes = match read_body(body, MAX_JSON_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let (options, body_token): (FinalizeOptions, Option<String>) =
        if bytes.iter().all(u8::is_ascii_whitespace) {
            (FinalizeOptions::default(), None)
        } else {
            let mut object = match parse_json_object(&bytes) {
                Ok(object) => object,
                Err(response) => return response,
            };
            let token = match take_csrf(&mut object) {
                Ok(token) => token,
                Err(response) => return response,
            };
            let options: FinalizeOptions = match require_json(object) {
                Ok(options) => options,
                Err(response) => return response,
            };
            (options, token)
        };
    let token = body_token.or(query.csrf);
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || {
        let outcome = runtime.finalize(&options, None).map_err(ops_error)?;
        let result: FinalizeResult = outcome.outcome;
        Ok(Json(FinalizeResponse {
            operation_id: outcome.operation_id,
            outcome: result,
        })
        .into_response())
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct ExportQueryRaw {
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

fn parse_export_query(raw: &ExportQueryRaw) -> Result<ExportOptions, Response> {
    Ok(ExportOptions {
        tracked_only: parse_bool_param(raw.tracked_only.as_deref(), true, "tracked_only")?,
        agenda_item: raw.agenda_item.clone().filter(|value| !value.is_empty()),
        include_lineage: parse_bool_param(raw.include_lineage.as_deref(), true, "include_lineage")?,
        include_timeline: parse_bool_param(
            raw.include_timeline.as_deref(),
            true,
            "include_timeline",
        )?,
        include_artifacts: parse_bool_param(
            raw.include_artifacts.as_deref(),
            true,
            "include_artifacts",
        )?,
        include_notes: parse_bool_param(raw.include_notes.as_deref(), true, "include_notes")?,
        include_meeting_notes: parse_bool_param(
            raw.include_meeting_notes.as_deref(),
            true,
            "include_meeting_notes",
        )?,
        include_state: parse_bool_param(raw.include_state.as_deref(), true, "include_state")?,
        include_mail: parse_bool_param(raw.include_mail.as_deref(), false, "include_mail")?,
    })
}

fn markdown_render_response(
    runtime: Arc<SessionRuntime>,
    options: ExportOptions,
) -> Result<Response, Response> {
    let folder = MeetingFolder::open(runtime.folder().root()).map_err(folder_error)?;
    let markdown = render_markdown(&folder, &options, runtime.now()).map_err(export_error)?;
    if markdown.len() > MAX_EXPORT_BYTES {
        return Err(typed_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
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
}

async fn api_export_markdown_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(raw): Query<ExportQueryRaw>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let options = match parse_export_query(&raw) {
        Ok(options) => options,
        Err(response) => return response,
    };
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || markdown_render_response(runtime, options)).await
}

async fn api_export_markdown_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CsrfQuery>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let bytes = match read_body(body, MAX_JSON_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let (options, body_token): (ExportOptions, Option<String>) =
        if bytes.iter().all(u8::is_ascii_whitespace) {
            (ExportOptions::default(), None)
        } else {
            let mut object = match parse_json_object(&bytes) {
                Ok(object) => object,
                Err(response) => return response,
            };
            let token = match take_csrf(&mut object) {
                Ok(token) => token,
                Err(response) => return response,
            };
            let options: ExportOptions = match require_json(object) {
                Ok(options) => options,
                Err(response) => return response,
            };
            (options, token)
        };
    let token = body_token.or(query.csrf);
    if let Err(response) = require_csrf_token(&state, &headers, token.as_deref()) {
        return response;
    }
    let runtime = match session_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_response(move || markdown_render_response(runtime, options)).await
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct EventsQuery {
    after: Option<String>,
}

async fn api_events_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let after = match query.after.as_deref() {
        None => 0,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) => value.max(0),
            Err(_) => {
                return invalid_query("after must be a non-negative integer");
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
                    let envelope = SessionEventEnvelope::from(&event);
                    let Ok(data) = serde_json::to_string(&envelope) else {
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

// ---------------------------------------------------------------------------
// OpenAPI document (filled in below; deterministic key ordering via serde_json)
// ---------------------------------------------------------------------------

fn schema_ref(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn json_response(description: &str, schema: Value) -> Value {
    json!({
        "description": description,
        "content": {
            "application/json": {
                "schema": schema
            }
        }
    })
}

fn mutation_security() -> Value {
    json!([{ "sessionCookie": [], "csrf": [] }])
}

fn query_param(name: &str, description: &str, schema: Value) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": false,
        "description": description,
        "schema": schema
    })
}

fn required_query_param(name: &str, description: &str, schema: Value) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": true,
        "description": description,
        "schema": schema
    })
}

fn path_param(name: &str, description: &str, schema: Value) -> Value {
    json!({
        "name": name,
        "in": "path",
        "required": true,
        "description": description,
        "schema": schema
    })
}

fn body_json(schema: Value, required: bool) -> Value {
    json!({
        "required": required,
        "content": {
            "application/json": {
                "schema": schema
            }
        }
    })
}

fn body_binary(required: bool) -> Value {
    json!({
        "required": required,
        "content": {
            "application/octet-stream": {
                "schema": { "type": "string", "format": "binary" }
            }
        }
    })
}

fn operation(
    operation_id: &str,
    summary: &str,
    description: &str,
    parameters: Vec<Value>,
    request_body: Option<Value>,
    responses: Value,
    security: Option<Value>,
) -> Value {
    let mut object = Map::new();
    object.insert("operationId".to_owned(), json!(operation_id));
    object.insert("summary".to_owned(), json!(summary));
    object.insert("description".to_owned(), json!(description));
    if !parameters.is_empty() {
        object.insert("parameters".to_owned(), Value::Array(parameters));
    }
    if let Some(body) = request_body {
        object.insert("requestBody".to_owned(), body);
    }
    if let Some(security) = security {
        object.insert("security".to_owned(), security);
    }
    object.insert("responses".to_owned(), responses);
    Value::Object(object)
}

fn path_item(operations: Vec<(&str, Value)>) -> Value {
    let mut object = Map::new();
    for (method, operation) in operations {
        object.insert(method.to_owned(), operation);
    }
    Value::Object(object)
}

fn error_response(description: &str) -> Value {
    json_response(description, schema_ref("ErrorResponse"))
}

fn read_responses(description: &str, schema: Value) -> Value {
    json!({
        "200": json_response(description, schema),
        "400": error_response("Invalid query or request"),
        "401": error_response("Authentication required"),
        "500": error_response("Internal error")
    })
}

fn read_responses_404(description: &str, schema: Value) -> Value {
    json!({
        "200": json_response(description, schema),
        "400": error_response("Invalid query or request"),
        "401": error_response("Authentication required"),
        "404": error_response("Resource not found"),
        "500": error_response("Internal error")
    })
}

fn mutation_responses(ok_status: &str, description: &str, schema: Option<Value>) -> Value {
    let mut responses = Map::new();
    match schema {
        Some(schema) => {
            responses.insert(ok_status.to_owned(), json_response(description, schema));
        }
        None => {
            responses.insert(ok_status.to_owned(), json!({ "description": description }));
        }
    }
    for (code, text) in [
        ("400", "Invalid request or query"),
        ("401", "Authentication required"),
        ("403", "Invalid or missing CSRF token"),
        ("404", "Resource not found"),
        ("409", "Conflict or resource lock held"),
        ("413", "Request body too large"),
        ("422", "Validation failed"),
        ("500", "Internal error"),
    ] {
        responses.insert(code.to_owned(), error_response(text));
    }
    Value::Object(responses)
}

fn lineage_params(include_layout: bool) -> Vec<Value> {
    let mut params = vec![
        query_param(
            "tracked",
            "Select tracked TDocs and connected edges (legacy /api/lineage tracked).",
            json!({ "type": "boolean", "default": false }),
        ),
        query_param(
            "include_inactive",
            "Include inactive/muted assertion edges (legacy).",
            json!({ "type": "boolean", "default": false }),
        ),
        query_param(
            "include_drafts",
            "Include working-draft nodes (legacy).",
            json!({ "type": "boolean", "default": false }),
        ),
        query_param(
            "agenda",
            "Legacy LineageFilters agenda list, comma-separated.",
            json!({ "type": "string" }),
        ),
        query_param(
            "type",
            "Legacy LineageFilters TDoc type list, comma-separated.",
            json!({ "type": "string" }),
        ),
        query_param(
            "state",
            "Legacy LineageFilters decision state list, comma-separated.",
            json!({ "type": "string" }),
        ),
        query_param(
            "source",
            "Legacy LineageFilters source/company list, comma-separated.",
            json!({ "type": "string" }),
        ),
        query_param(
            "include_ephemeral",
            "Keep/chained draft nodes when true; drop drafts and has_draft edges when false.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "hide_withdrawn",
            "Hide withdrawn/rejected nodes.",
            json!({ "type": "boolean", "default": false }),
        ),
        query_param(
            "hide_not_treated",
            "Hide not-treated/reserved nodes.",
            json!({ "type": "boolean", "default": false }),
        ),
        query_param(
            "hide_unknown",
            "Hide nodes outside the HTML-connected set.",
            json!({ "type": "boolean", "default": false }),
        ),
        query_param(
            "show_hidden",
            "Show nodes explicitly hidden by users.",
            json!({ "type": "boolean", "default": false }),
        ),
    ];
    if include_layout {
        params.push(query_param(
            "label_scale",
            "Agenda label scale used for canvas width reservation (positive finite number, default 1.0).",
            json!({ "type": "number", "exclusiveMinimum": 0 }),
        ));
    }
    params
}

fn export_query_params() -> Vec<Value> {
    vec![
        query_param(
            "tracked_only",
            "Include tracked TDocs only.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "agenda_item",
            "Restrict to one agenda item.",
            json!({ "type": "string" }),
        ),
        query_param(
            "include_lineage",
            "Include lineage section.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "include_timeline",
            "Include timeline section.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "include_artifacts",
            "Include artifacts section.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "include_notes",
            "Include TDoc notes.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "include_meeting_notes",
            "Include meeting-level notes.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "include_state",
            "Include meeting state section.",
            json!({ "type": "boolean", "default": true }),
        ),
        query_param(
            "include_mail",
            "Include mail section.",
            json!({ "type": "boolean", "default": false }),
        ),
    ]
}

fn session_openapi_base_document() -> Value {
    let mut paths: Map<String, Value> = Map::new();

    paths.insert(
        "/api/v1/status".to_owned(),
        path_item(vec![
            (
                "get",
                operation(
                    "getSessionStatus",
                    "Typed session status manifest",
                    "Read-only MeetingStatus fields plus stable session id and public meeting summary; never exposes secrets or absolute paths.",
                    vec![],
                    None,
                    read_responses("Session status manifest", schema_ref("SessionStatusResponse")),
                    None,
                ),
            ),
            (
                "put",
                operation(
                    "putNodeStatus",
                    "Set or clear a node Support/Object/Clarify status",
                    "Updates node status for an existing tdoc/draft target and records a user action. Requires CSRF.",
                    vec![],
                    Some(body_json(schema_ref("NodeStatusRequest"), true)),
                    mutation_responses(
                        "200",
                        "Updated node status",
                        Some(schema_ref("NodeStatusResponse")),
                    ),
                    Some(mutation_security()),
                ),
            ),
        ]),
    );

    paths.insert(
        "/api/v1/meeting".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getMeeting",
                "Public meeting configuration and session metadata",
                "Redacted public meeting summary, redacted settings view and finalized/session info. Never returns credentials or `password_env` names.",
                vec![],
                None,
                read_responses("Meeting info", schema_ref("MeetingInfoResponse")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/tdocs".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "listTdocs",
                "List TDocs with legacy filters",
                "Typed list of TDoc summaries matching the legacy `/api/tdocs` filters.",
                vec![
                    query_param(
                        "agenda",
                        "Filter by agenda item.",
                        json!({ "type": "string" }),
                    ),
                    query_param("type", "Filter by TDoc type.", json!({ "type": "string" })),
                    query_param("release", "Filter by release.", json!({ "type": "string" })),
                    query_param("wi", "Filter by work item.", json!({ "type": "string" })),
                    query_param(
                        "source",
                        "Filter by source/company.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "state",
                        "Filter by decision state.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "tracked",
                        "Filter by tracked state.",
                        json!({ "type": "boolean" }),
                    ),
                ],
                None,
                read_responses(
                    "TDoc summaries",
                    json!({ "type": "array", "items": schema_ref("TdocSummary") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/tdocs/{tdoc}".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getTdoc",
                "Get one TDoc detail",
                "Full typed TDoc detail including artifacts, notes, emails, assertions and merge sources.",
                vec![path_param("tdoc", "TDoc number.", json!({ "type": "string" }))],
                None,
                read_responses_404("TDoc detail", schema_ref("TdocDetail")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/tdocs/{tdoc}/timeline".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getTdocTimeline",
                "Get deterministic TDoc timeline",
                "Deterministic timeline events for an existing TDoc; 404 when the TDoc does not exist.",
                vec![path_param("tdoc", "TDoc number.", json!({ "type": "string" }))],
                None,
                read_responses_404(
                    "Timeline events",
                    json!({ "type": "array", "items": schema_ref("TimelineEvent") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/tdocs/{tdoc}/fetch".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "fetchTdoc",
                "Fetch pending/failed artifacts for a TDoc",
                "Runs the persisted fetch operation. Requires CSRF via header or query `_csrf`.",
                vec![
                    path_param("tdoc", "TDoc number.", json!({ "type": "string" })),
                    query_param(
                        "lineage",
                        "Expand to the lineage component.",
                        json!({ "type": "boolean", "default": true }),
                    ),
                ],
                None,
                mutation_responses(
                    "200",
                    "Fetch operation outcome",
                    Some(schema_ref("FetchResponse")),
                ),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/tdocs/{tdoc}/track".to_owned(),
        path_item(vec![
            (
                "post",
                operation(
                    "trackTdoc",
                    "Track a TDoc and its active lineage component",
                    "Sets the selected TDoc (and active lineage component) tracked and records the legacy track action. Requires CSRF.",
                    vec![path_param("tdoc", "TDoc number.", json!({ "type": "string" }))],
                    None,
                    mutation_responses("200", "Track result", Some(schema_ref("TrackResult"))),
                    Some(mutation_security()),
                ),
            ),
            (
                "delete",
                operation(
                    "untrackTdoc",
                    "Untrack a TDoc",
                    "Clears the tracked flag for the selected TDoc and records the legacy untrack action. Requires CSRF via header or query `_csrf`.",
                    vec![path_param("tdoc", "TDoc number.", json!({ "type": "string" }))],
                    None,
                    mutation_responses("200", "Track result", Some(schema_ref("TrackResult"))),
                    Some(mutation_security()),
                ),
            ),
        ]),
    );

    paths.insert(
        "/api/v1/drafts/{id}".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getDraft",
                "Get one working-draft detail",
                "Typed draft detail or 404 when the artifact is not a known draft.",
                vec![path_param(
                    "id",
                    "Artifact id of the working draft.",
                    json!({ "type": "integer", "format": "int64" }),
                )],
                None,
                read_responses_404("Draft detail", schema_ref("DraftDetail")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/lineage".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getLineage",
                "Get filtered lineage graph",
                "Returns LineageResponse after legacy LineageQuery options and S6-31 LineageFilters/visible_lineage filtering and draft chaining. Each lineage tab should call `/api/v1/lineage/layout` with its own filters.",
                lineage_params(false),
                None,
                read_responses("Lineage graph", schema_ref("LineageResponse")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/lineage/layout".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getLineageLayout",
                "Get Rust-computed lineage layout for a tab",
                "Applies S6-31 filtering and draft chaining, then computes the S6-32 LineageLayout (node/edge geometry, agenda bands, canvas bounds) in Rust for one tab's filter set.",
                lineage_params(true),
                None,
                read_responses("Lineage layout", schema_ref("LineageLayout")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/lineage-views".to_owned(),
        path_item(vec![
            (
                "get",
                operation(
                    "getLineageViews",
                    "List lineage tabs/views",
                    "Returns configured lineage views and the active view id.",
                    vec![],
                    None,
                    read_responses("Lineage views", schema_ref("LineageViewsResponse")),
                    None,
                ),
            ),
            (
                "put",
                operation(
                    "putLineageViews",
                    "Replace lineage tabs/views",
                    "Replaces views and optional active_id in meeting.json atomically. Requires CSRF.",
                    vec![],
                    Some(body_json(schema_ref("LineageViewsUpdate"), true)),
                    mutation_responses(
                        "200",
                        "Persisted lineage views",
                        Some(schema_ref("LineageViewsResponse")),
                    ),
                    Some(mutation_security()),
                ),
            ),
        ]),
    );

    paths.insert(
        "/api/v1/mail/settings".to_owned(),
        path_item(vec![
            (
                "get",
                operation(
                    "getMailSettings",
                    "Read shared mail source selection and central cursor status",
                    "Returns the read-only supervisor-managed global mail sources (name, kind, path, enabled/healthy flags and scan metadata), the session's explicit `mail_sources` selection (empty means default all enabled), resolved `selected_sources`, durable central cursor state and warnings. Degrades to 200 with `client_available=false` and a warning when the supervisor mail client is unavailable; session owners cannot edit global sources here. Requires the session cookie.",
                    vec![],
                    None,
                    json!({
                        "200": json_response("Session mail selection and read-only shared sources", schema_ref("MailSettingsResponse")),
                        "401": error_response("Authentication required"),
                        "500": error_response("Internal error")
                    }),
                    None,
                ),
            ),
            (
                "put",
                operation(
                    "putMailSettings",
                    "Update the session's shared mail source selection",
                    "Atomically validates and persists root `mail_sources` in the portable `meeting.json` (mode 0600). Names must match `[A-Za-z0-9_.-]{1,64}`, be unique and refer to existing enabled supervisor-managed sources; an empty array clears the explicit selection (default all enabled sources). Global sources remain read-only. Requires CSRF via `X-CSRF-Token`, query `_csrf` or JSON body `_csrf`; unknown fields or invalid/unknown/disabled/duplicate names return 422 `validation_failed`; an unavailable supervisor mail client returns 503 `unavailable` without modifying `meeting.json`.",
                    vec![],
                    Some(body_json(schema_ref("MailSettingsUpdateRequest"), true)),
                    json!({
                        "200": json_response("Persisted session mail selection and read-only sources", schema_ref("MailSettingsResponse")),
                        "400": error_response("Invalid request body"),
                        "401": error_response("Authentication required"),
                        "403": error_response("Invalid or missing CSRF token"),
                        "413": error_response("Request body exceeds 1 MiB"),
                        "422": error_response("Validation failed: unknown field, invalid `_csrf`, or invalid/unknown/disabled/duplicate source name"),
                        "500": error_response("Internal error"),
                        "503": error_response("Central shared mail unavailable")
                    }),
                    Some(mutation_security()),
                ),
            ),
        ]),
    );

    paths.insert(
        "/api/v1/mail/backfill".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "backfillMail",
                "Run central shared mail backfill for this session",
                "Runs the persisted central shared-mail consume operation for the session's accepted meeting tags and explicit/default selection, ingests new matching mail into the portable folder and returns the persisted operation id plus the deterministic consume report (cursor state, counts, fetched/messages processed, errors/warnings). Initial runs and selection/mode changes backfill from the start; repeated runs resume durable cursors idempotently. The optional JSON body may be empty or contain only `_csrf`; CSRF is also accepted via `X-CSRF-Token` or query `_csrf`. Returns 503 `unavailable` when the supervisor mail client is missing or unreachable, 502 `upstream_error` for supervisor 5xx responses, 409 `conflict` when the session resource lock is held, and 422 for unknown fields.",
                vec![],
                Some(body_json(schema_ref("MailBackfillRequest"), false)),
                json!({
                    "200": json_response("Triggered backfill operation and consume report", schema_ref("MailBackfillResponse")),
                    "400": error_response("Invalid request body"),
                    "401": error_response("Authentication required"),
                    "403": error_response("Invalid or missing CSRF token"),
                    "409": error_response("Session resource lock held"),
                    "413": error_response("Request body exceeds 1 MiB"),
                    "422": error_response("Validation failed: unknown field or invalid `_csrf`"),
                    "500": error_response("Internal error"),
                    "502": error_response("Supervisor central mail upstream error"),
                    "503": error_response("Central shared mail unavailable")
                }),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/mail".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "listMail",
                "List or search ingested mail",
                "Typed mail summaries filtered by TDoc, agenda or full-text query; limit is bounded to 1..=1000.",
                vec![
                    query_param("tdoc", "Filter by mentioned/associated TDoc.", json!({ "type": "string" })),
                    query_param("agenda", "Filter by agenda item.", json!({ "type": "string" })),
                    query_param("q", "Search query.", json!({ "type": "string" })),
                    query_param(
                        "limit",
                        "Maximum rows (1..=1000, default 100).",
                        json!({ "type": "integer", "minimum": 1, "maximum": 1000, "default": 100 }),
                    ),
                ],
                None,
                read_responses(
                    "Mail summaries",
                    json!({ "type": "array", "items": schema_ref("MailSummary") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/mail/{id}".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getMail",
                "Get one mail detail with body text",
                "Mail summary plus body text from the blob store; 404 when unknown.",
                vec![path_param(
                    "id",
                    "Email id.",
                    json!({ "type": "integer", "format": "int64" }),
                )],
                None,
                read_responses_404("Mail detail", schema_ref("MailDetail")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/discovery".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getDiscovery",
                "List discovery items",
                "Typed discovery items (provisional TDocs, filename hints, agenda mail) with optional filters.",
                vec![
                    query_param(
                        "kind",
                        "Discovery kind filter.",
                        json!({ "type": "string", "enum": ["provisional_tdoc", "filename_hint", "agenda_mail"] }),
                    ),
                    query_param(
                        "action",
                        "Suggested action filter.",
                        json!({ "type": "string", "enum": ["track", "promote"] }),
                    ),
                    query_param("tdoc", "Filter to items referencing this TDoc.", json!({ "type": "string" })),
                    query_param("agenda_item", "Filter by agenda item.", json!({ "type": "string" })),
                    query_param(
                        "limit",
                        "Maximum items (0..=1000).",
                        json!({ "type": "integer", "minimum": 0, "maximum": 1000 }),
                    ),
                ],
                None,
                read_responses(
                    "Discovery items",
                    json!({ "type": "array", "items": schema_ref("DiscoveryItem") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/conflicts".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "listConflicts",
                "List assertion conflicts",
                "Defaults to open conflicts; `status=all` or an empty value returns all rows.",
                vec![query_param(
                    "status",
                    "Conflict status filter (`open`, `resolved`, `all`, omitted = open).",
                    json!({ "type": "string", "default": "open" }),
                )],
                None,
                read_responses(
                    "Conflicts",
                    json!({ "type": "array", "items": schema_ref("Conflict") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/conflicts/{id}/resolve".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "resolveConflict",
                "Resolve an open conflict",
                "Accepts accept_html, keep_mine or repair with optional note/repair overrides. Requires CSRF.",
                vec![path_param("id", "Conflict id.", json!({ "type": "integer", "format": "int64" }))],
                Some(body_json(schema_ref("ResolveConflictRequest"), true)),
                mutation_responses("200", "Resolved conflict", Some(schema_ref("Conflict"))),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/log".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getLog",
                "List user action audit log",
                "Newest-first user_action rows by default with optional filters.",
                vec![
                    query_param(
                        "limit",
                        "Maximum rows (1..=500, default 100).",
                        json!({ "type": "integer", "minimum": 1, "maximum": 500, "default": 100 }),
                    ),
                    query_param("action", "Filter by action name.", json!({ "type": "string" })),
                    query_param("target_kind", "Filter by target kind.", json!({ "type": "string" })),
                    query_param("target_ref", "Filter by target ref.", json!({ "type": "string" })),
                    query_param(
                        "order",
                        "Ordering.",
                        json!({ "type": "string", "enum": ["newest_first", "oldest_first"], "default": "newest_first" }),
                    ),
                ],
                None,
                read_responses(
                    "User actions",
                    json!({ "type": "array", "items": schema_ref("UserAction") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/notifications".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "listNotifications",
                "List collaboration notifications",
                "Newest-first notifications with optional only_unseen filter.",
                vec![
                    query_param(
                        "limit",
                        "Maximum rows (1..=500, default 100).",
                        json!({ "type": "integer", "minimum": 1, "maximum": 500, "default": 100 }),
                    ),
                    query_param(
                        "only_unseen",
                        "Return only notifications without a notification_seen row.",
                        json!({ "type": "boolean", "default": false }),
                    ),
                ],
                None,
                read_responses(
                    "Notifications",
                    json!({ "type": "array", "items": schema_ref("NotificationItem") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/notifications/seen".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "markNotificationsSeen",
                "Mark notification refs as seen",
                "Accepts up to 500 refs; returns the number of unique non-blank refs newly recorded. Requires CSRF.",
                vec![],
                Some(body_json(schema_ref("NotificationSeenRequest"), true)),
                mutation_responses(
                    "200",
                    "Marked count",
                    Some(schema_ref("NotificationSeenResponse")),
                ),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/sync/status".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getSyncStatus",
                "Typed sync and poll status",
                "Current interval/mode, sync_state rows, artifact/remote/mail counts and refresh timestamps.",
                vec![],
                None,
                read_responses("Sync status", schema_ref("SyncStatus")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/sync".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "postSync",
                "Run a full sync/ingest cycle now",
                "Runs the persisted sync operation and returns its operation id and CycleReport. Requires CSRF via header or query `_csrf`; 409 when the session resource lock is held.",
                vec![],
                None,
                mutation_responses("200", "Sync operation outcome", Some(schema_ref("SyncResponse"))),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/settings".to_owned(),
        path_item(vec![
            (
                "get",
                operation(
                    "getSettings",
                    "Get redacted session settings",
                    "Secret-free settings view; only configured flags are returned, never passwords or password_env names.",
                    vec![],
                    None,
                    read_responses("Redacted settings", schema_ref("SettingsResponse")),
                    None,
                ),
            ),
            (
                "put",
                operation(
                    "putSettings",
                    "Patch session settings",
                    "Validated partial patch for meeting/source/mail/poll/sync/ui. Write-only password updates accept keep/clear or set/set_env and are never echoed. Requires CSRF.",
                    vec![],
                    Some(body_json(schema_ref("SettingsPatch"), true)),
                    mutation_responses(
                        "200",
                        "Updated redacted settings",
                        Some(schema_ref("SettingsResponse")),
                    ),
                    Some(mutation_security()),
                ),
            ),
        ]),
    );

    paths.insert(
        "/api/v1/assertions".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "addAssertion",
                "Add a manual assertion and reconcile HTML conflicts",
                "Appends a user assertion and opens/merges any conflict against active HTML assertions. Returns the assertion, conflict and created flag. Requires CSRF.",
                vec![],
                Some(body_json(schema_ref("NewAssertion"), true)),
                mutation_responses(
                    "201",
                    "Assertion outcome",
                    Some(schema_ref("AddAssertionResult")),
                ),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/assertions/{id}".to_owned(),
        path_item(vec![(
            "patch",
            operation(
                "patchAssertion",
                "Patch assertion state fields",
                "Updates active/muted/verified/superseded_by state with transition validation. Requires CSRF.",
                vec![path_param("id", "Assertion id.", json!({ "type": "integer", "format": "int64" }))],
                Some(body_json(schema_ref("AssertionStatePatch"), true)),
                mutation_responses("200", "Updated assertion", Some(schema_ref("Assertion"))),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/notes".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "addNote",
                "Add a note to a TDoc or draft",
                "Creates a user note and records note_created. Requires CSRF.",
                vec![],
                Some(body_json(schema_ref("NoteRequest"), true)),
                mutation_responses("201", "Created note", Some(schema_ref("NoteSummary"))),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/notes/{id}".to_owned(),
        path_item(vec![
            (
                "patch",
                operation(
                    "patchNote",
                    "Edit a note body",
                    "Updates note body and records note_updated. Requires CSRF.",
                    vec![path_param("id", "Note id.", json!({ "type": "integer", "format": "int64" }))],
                    Some(body_json(schema_ref("NotePatch"), true)),
                    mutation_responses("200", "Updated note", Some(schema_ref("NoteSummary"))),
                    Some(mutation_security()),
                ),
            ),
            (
                "delete",
                operation(
                    "deleteNote",
                    "Delete a note",
                    "Deletes a note and records note_deleted. Requires CSRF via header or query `_csrf`.",
                    vec![path_param("id", "Note id.", json!({ "type": "integer", "format": "int64" }))],
                    None,
                    mutation_responses("204", "Note deleted", None),
                    Some(mutation_security()),
                ),
            ),
        ]),
    );

    paths.insert(
        "/api/v1/hidden".to_owned(),
        path_item(vec![(
            "put",
            operation(
                "putHidden",
                "Hide or show a node",
                "Sets/clears hidden_node for an existing tdoc/draft target. Requires CSRF.",
                vec![],
                Some(body_json(schema_ref("NodeHiddenRequest"), true)),
                mutation_responses("200", "Hidden flag", Some(schema_ref("NodeHiddenResponse"))),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/import/excel".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "importExcel",
                "Upload and ingest an allocation Excel workbook",
                "Bounded raw `.xlsx`/`.xls` bytes with plain `filename` and optional `force`; saves under imports/, ingests through the persisted operation and updates paths.excel. Requires CSRF via header or query `_csrf`.",
                vec![
                    required_query_param(
                        "filename",
                        "Plain .xlsx/.xls basename.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "force",
                        "Force ingest even when the latest content hash is unchanged.",
                        json!({ "type": "boolean", "default": true }),
                    ),
                ],
                Some(body_binary(true)),
                mutation_responses(
                    "200",
                    "Excel import outcome",
                    Some(schema_ref("ExcelImportResponse")),
                ),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/finalize".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "finalize",
                "Finalize the meeting session",
                "Reingests latest agenda, exports all TDocs, optionally mirrors and persists finalized metadata. Optional JSON body defaults to FinalizeOptions; requires CSRF.",
                vec![],
                Some(body_json(schema_ref("FinalizeOptions"), false)),
                mutation_responses(
                    "200",
                    "Finalize operation outcome",
                    Some(schema_ref("FinalizeResponse")),
                ),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/artifacts".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "listArtifacts",
                "List artifact metadata",
                "Typed artifact metadata list with deterministic filters; no blobs are read.",
                vec![
                    query_param(
                        "tdoc_number",
                        "Filter by TDoc number.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "draft",
                        "Select working drafts (true) or exclude them (false).",
                        json!({ "type": "boolean" }),
                    ),
                    query_param(
                        "kind",
                        "Filter by artifact kind.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "status",
                        "Filter by artifact status.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "logical_path",
                        "Exact logical path filter.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "logical_path_prefix",
                        "Logical path prefix filter.",
                        json!({ "type": "string" }),
                    ),
                    query_param(
                        "is_ephemeral",
                        "Filter by ephemeral flag.",
                        json!({ "type": "boolean" }),
                    ),
                ],
                None,
                read_responses(
                    "Artifact metadata",
                    json!({ "type": "array", "items": schema_ref("ArtifactMetadata") }),
                ),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/artifacts/{id}".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getArtifact",
                "Get artifact metadata",
                "Typed artifact metadata including availability, inferred media type and blob verification state.",
                vec![path_param("id", "Artifact id.", json!({ "type": "integer", "format": "int64" }))],
                None,
                read_responses_404("Artifact metadata", schema_ref("ArtifactMetadata")),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/artifacts/{id}/content".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getArtifactContent",
                "Stream artifact content with byte ranges",
                "Streams verified artifact bytes with Content-Type, Content-Disposition and Accept-Ranges: bytes. Single `Range: bytes=start-end` requests return 206 with Content-Range; invalid ranges return 416.",
                vec![path_param("id", "Artifact id.", json!({ "type": "integer", "format": "int64" }))],
                None,
                json!({
                    "200": {
                        "description": "Full artifact stream",
                        "headers": {
                            "Content-Type": { "schema": { "type": "string" } },
                            "Content-Disposition": { "schema": { "type": "string" } },
                            "Content-Length": { "schema": { "type": "integer" } },
                            "Accept-Ranges": { "schema": { "type": "string", "enum": ["bytes"] } }
                        },
                        "content": {
                            "application/octet-stream": {
                                "schema": { "type": "string", "format": "binary" }
                            }
                        }
                    },
                    "206": {
                        "description": "Partial artifact range",
                        "headers": {
                            "Content-Type": { "schema": { "type": "string" } },
                            "Content-Disposition": { "schema": { "type": "string" } },
                            "Content-Range": { "schema": { "type": "string" } },
                            "Content-Length": { "schema": { "type": "integer" } },
                            "Accept-Ranges": { "schema": { "type": "string", "enum": ["bytes"] } }
                        },
                        "content": {
                            "application/octet-stream": {
                                "schema": { "type": "string", "format": "binary" }
                            }
                        }
                    },
                    "400": error_response("Invalid request"),
                    "401": error_response("Authentication required"),
                    "404": error_response("Artifact or cached blob not found"),
                    "416": error_response("Range not satisfiable (includes Content-Range: bytes */size)"),
                    "500": error_response("Internal error")
                }),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/artifacts/{id}/open".to_owned(),
        path_item(vec![(
            "post",
            operation(
                "openArtifact",
                "Request allow-listed artifact open",
                "Evaluates the artifact open allow-list and returns an Allowed/Unavailable outcome (headless sessions report `unavailable` with reason `headless`). Requires CSRF.",
                vec![path_param("id", "Artifact id.", json!({ "type": "integer", "format": "int64" }))],
                None,
                mutation_responses(
                    "200",
                    "Allow-list outcome",
                    Some(schema_ref("ArtifactOpenOutcome")),
                ),
                Some(mutation_security()),
            ),
        )]),
    );

    paths.insert(
        "/api/v1/export/markdown".to_owned(),
        path_item(vec![
            (
                "get",
                operation(
                    "exportMarkdownGet",
                    "Render Markdown export via query options",
                    "Deterministic Markdown export with `text/markdown; charset=utf-8` and attachment disposition. Bounded to 32 MiB.",
                    export_query_params(),
                    None,
                    json!({
                        "200": {
                            "description": "Rendered Markdown",
                            "headers": {
                                "Content-Disposition": { "schema": { "type": "string" } }
                            },
                            "content": {
                                "text/markdown": {
                                    "schema": { "type": "string" }
                                }
                            }
                        },
                        "400": error_response("Invalid query or request"),
                        "401": error_response("Authentication required"),
                        "413": error_response("Rendered export exceeds limit"),
                        "500": error_response("Internal error")
                    }),
                    None,
                ),
            ),
            (
                "post",
                operation(
                    "exportMarkdownPost",
                    "Render Markdown export via typed JSON options",
                    "Same deterministic Markdown export using ExportOptions in the JSON body (empty body uses defaults). Requires CSRF.",
                    vec![],
                    Some(body_json(schema_ref("ExportOptions"), false)),
                    json!({
                        "200": {
                            "description": "Rendered Markdown",
                            "content": {
                                "text/markdown": {
                                    "schema": { "type": "string" }
                                }
                            }
                        },
                        "400": error_response("Invalid request"),
                        "401": error_response("Authentication required"),
                        "403": error_response("Invalid or missing CSRF token"),
                        "413": error_response("Rendered export exceeds limit"),
                        "422": error_response("Validation failed"),
                        "500": error_response("Internal error")
                    }),
                    Some(mutation_security()),
                ),
            ),
        ]),
    );

    paths.insert(
        "/api/v1/events".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "sessionEvents",
                "Live session events via SSE",
                "Streams `text/event-stream`: an initial `event: ready` with `{}` data, then `id: <event id>`, `event: change`, and `data: <SessionEventEnvelope JSON>` for each new event, with `: keepalive` every 10s. Supports `?after=<id>` and `Last-Event-ID` resume cursor.",
                vec![query_param(
                    "after",
                    "Resume after this event id (non-negative integer).",
                    json!({ "type": "integer", "format": "int64", "minimum": 0, "default": 0 }),
                )],
                None,
                json!({
                    "200": {
                        "description": "Server-sent event stream",
                        "x-event-data-schema": schema_ref("SessionEventEnvelope"),
                        "content": {
                            "text/event-stream": {
                                "schema": { "type": "string" }
                            }
                        }
                    },
                    "400": error_response("Invalid after cursor"),
                    "401": error_response("Authentication required"),
                    "500": error_response("Internal error")
                }),
                None,
            ),
        )]),
    );

    paths.insert(
        "/api/v1/openapi.json".to_owned(),
        path_item(vec![(
            "get",
            operation(
                "getOpenApi",
                "OpenAPI 3.0.3 document for the Mirko session /api/v1 API",
                "Deterministic JSON document cached in-process; repeated calls return identical bytes. Requires the authenticated session cookie like every other /api/v1 route.",
                vec![],
                None,
                json!({
                    "200": json_response("OpenAPI 3.0.3 document", json!({ "type": "object" })),
                    "401": error_response("Authentication required")
                }),
                None,
            ),
        )]),
    );

    let schemas = json!({
        "ErrorResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["error", "message"],
            "properties": {
                "error": { "type": "string" },
                "message": { "type": "string" }
            }
        },
        "HoursResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["start", "end"],
            "properties": {
                "start": { "type": "string" },
                "end": { "type": "string" }
            }
        },
        "MeetingResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["schema_version", "id", "title", "timezone", "days", "hours", "tdoc_series_prefix", "source_kind", "endpoint", "bar_color"],
            "properties": {
                "schema_version": { "type": "integer", "format": "int64" },
                "id": { "type": "string" },
                "title": { "type": "string" },
                "timezone": { "type": "string" },
                "days": { "type": "array", "items": { "type": "string" } },
                "hours": schema_ref("HoursResponse"),
                "tdoc_series_prefix": { "type": "string" },
                "source_kind": { "type": "string" },
                "endpoint": { "type": "string" },
                "bar_color": { "type": "string" }
            }
        },
        "SessionInfo": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id", "role", "version"],
            "properties": {
                "session_id": { "type": "string" },
                "role": { "type": "string", "enum": ["session"] },
                "version": { "type": "string" }
            }
        },
        "SessionStatusResponse": {
            "type": "object",
            "required": ["session_id", "meeting", "name", "role", "version", "meeting_id", "status", "health", "sync", "finalized", "counts", "capabilities", "server_time"],
            "properties": {
                "session_id": { "type": "string" },
                "meeting": schema_ref("MeetingResponse"),
                "name": { "type": "string" },
                "role": { "type": "string" },
                "version": { "type": "string" },
                "meeting_id": { "type": "string" },
                "status": { "type": "string", "enum": ["ok", "degraded"] },
                "health": {
                    "type": "object",
                    "required": ["ok", "detail", "degraded_reasons"],
                    "properties": {
                        "ok": { "type": "boolean" },
                        "detail": { "type": "string" },
                        "degraded_reasons": { "type": "array", "items": { "type": "string" } }
                    }
                },
                "sync": {
                    "type": "object",
                    "required": ["endpoint_id", "health"],
                    "properties": {
                        "source_kind": { "type": "string", "nullable": true },
                        "endpoint_id": { "type": "string" },
                        "health": { "type": "string" },
                        "last_attempt_at": { "type": "string", "nullable": true },
                        "last_success_at": { "type": "string", "nullable": true },
                        "next_due_at": { "type": "string", "nullable": true },
                        "last_error": { "type": "string", "nullable": true }
                    }
                },
                "finalized": { "type": "boolean" },
                "finalized_at": { "type": "string", "nullable": true },
                "export_path": { "type": "string", "nullable": true },
                "counts": {
                    "type": "object",
                    "properties": {
                        "tdocs": { "type": "integer", "format": "int64", "minimum": 0 },
                        "tracked": { "type": "integer", "format": "int64", "minimum": 0 },
                        "artifacts": { "type": "integer", "format": "int64", "minimum": 0 },
                        "emails": { "type": "integer", "format": "int64", "minimum": 0 },
                        "open_conflicts": { "type": "integer", "format": "int64", "minimum": 0 },
                        "notes": { "type": "integer", "format": "int64", "minimum": 0 },
                        "operations": { "type": "integer", "format": "int64", "minimum": 0 },
                        "events": { "type": "integer", "format": "int64", "minimum": 0 }
                    }
                },
                "capabilities": { "type": "array", "items": { "type": "string" } },
                "server_time": { "type": "string", "format": "date-time" }
            }
        },
        "MeetingInfoResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meeting", "settings", "session", "finalized", "finalized_at", "export_path"],
            "properties": {
                "meeting": schema_ref("MeetingResponse"),
                "settings": schema_ref("SettingsResponse"),
                "session": schema_ref("SessionInfo"),
                "finalized": { "type": "boolean" },
                "finalized_at": { "type": "string", "nullable": true },
                "export_path": { "type": "string", "nullable": true }
            }
        },
        "SettingsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["meeting", "meeting_tags", "source", "mail", "paths", "poll", "sync", "ui"],
            "properties": {
                "meeting": schema_ref("SettingsMeeting"),
                "meeting_tags": { "type": "array", "items": { "type": "string" } },
                "source": schema_ref("SettingsSource"),
                "mail": { "allOf": [{ "$ref": "#/components/schemas/SettingsMail" }], "nullable": true },
                "paths": schema_ref("SettingsPaths"),
                "poll": schema_ref("SettingsPoll"),
                "sync": schema_ref("SettingsSync"),
                "ui": schema_ref("SettingsUi")
            }
        },
        "SettingsMeeting": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "title", "timezone", "days", "hours"],
            "properties": {
                "id": { "type": "string" },
                "title": { "type": "string" },
                "timezone": { "type": "string" },
                "days": { "type": "array", "items": { "type": "string" } },
                "hours": schema_ref("HoursResponse")
            }
        },
        "SettingsSource": {
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "protocol", "host", "port", "base_path", "username", "tls", "credential_configured", "password_configured", "password_env_configured"],
            "properties": {
                "kind": { "type": "string" },
                "protocol": { "type": "string" },
                "host": { "type": "string" },
                "port": { "type": "integer", "nullable": true },
                "base_path": { "type": "string" },
                "username": { "type": "string", "nullable": true },
                "tls": { "type": "string" },
                "credential_configured": { "type": "boolean" },
                "password_configured": { "type": "boolean" },
                "password_env_configured": { "type": "boolean" }
            }
        },
        "SettingsMail": {
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "path", "eml_dir"],
            "properties": {
                "kind": { "type": "string" },
                "path": { "type": "string", "nullable": true },
                "eml_dir": { "type": "string", "nullable": true }
            }
        },
        "SettingsPaths": {
            "type": "object",
            "additionalProperties": false,
            "required": ["drafts", "inbox", "agenda_glob", "excel"],
            "properties": {
                "drafts": { "type": "string" },
                "inbox": { "type": "string" },
                "agenda_glob": { "type": "string" },
                "excel": { "type": "string" }
            }
        },
        "SettingsPoll": {
            "type": "object",
            "additionalProperties": false,
            "required": ["auto_sync", "meeting_interval_s", "idle_interval_s", "mail_interval_s", "backoff_max_s", "jitter"],
            "properties": {
                "auto_sync": { "type": "boolean" },
                "meeting_interval_s": { "type": "integer", "format": "int64" },
                "idle_interval_s": { "type": "integer", "format": "int64" },
                "mail_interval_s": { "type": "integer", "format": "int64" },
                "backoff_max_s": { "type": "integer", "format": "int64" },
                "jitter": { "type": "number" }
            }
        },
        "SettingsSync": {
            "type": "object",
            "additionalProperties": false,
            "required": ["lazy_drafts"],
            "properties": {
                "lazy_drafts": { "type": "boolean" }
            }
        },
        "SettingsUi": {
            "type": "object",
            "additionalProperties": false,
            "required": ["default_mode", "bar_color", "lineage_views", "active_lineage_view"],
            "properties": {
                "default_mode": { "type": "string" },
                "bar_color": { "type": "string" },
                "lineage_views": { "type": "array", "items": schema_ref("LineageView") },
                "active_lineage_view": { "type": "string", "nullable": true }
            }
        },
        "LineageFilters": {
            "type": "object",
            "required": ["agenda", "type", "state", "source", "tracked", "include_ephemeral", "hide_withdrawn", "hide_not_treated", "hide_unknown", "show_hidden"],
            "properties": {
                "agenda": { "type": "array", "items": { "type": "string" } },
                "type": { "type": "array", "items": { "type": "string" } },
                "state": { "type": "array", "items": { "type": "string" } },
                "source": { "type": "array", "items": { "type": "string" } },
                "tracked": { "type": "boolean" },
                "include_ephemeral": { "type": "boolean" },
                "hide_withdrawn": { "type": "boolean" },
                "hide_not_treated": { "type": "boolean" },
                "hide_unknown": { "type": "boolean" },
                "show_hidden": { "type": "boolean" }
            }
        },
        "LineageView": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "label", "filters"],
            "properties": {
                "id": { "type": "string" },
                "label": { "type": "string" },
                "filters": schema_ref("LineageFilters")
            }
        },
        "LineageViewsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["views", "active_id"],
            "properties": {
                "views": { "type": "array", "items": schema_ref("LineageView") },
                "active_id": { "type": "string", "nullable": true }
            }
        },
        "LineageViewsUpdate": {
            "type": "object",
            "additionalProperties": false,
            "required": ["views"],
            "properties": {
                "views": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["id", "label"],
                        "properties": {
                            "id": { "type": "string" },
                            "label": { "type": "string" },
                            "filters": {
                                "type": "object",
                                "description": "Partial legacy filter fields; omitted fields use defaults.",
                                "additionalProperties": true
                            }
                        }
                    }
                },
                "active_id": { "type": "string", "nullable": true }
            }
        },
        "TdocSummary": {
            "type": "object",
            "additionalProperties": false,
            "required": ["tdoc_number", "first_seen_at", "last_seen_at", "is_tracked", "is_provisional", "notes_count", "artifact_count", "mention_count", "has_conflict"],
            "properties": {
                "tdoc_number": { "type": "string" },
                "agenda_item": { "type": "string", "nullable": true },
                "topic": { "type": "string", "nullable": true },
                "title": { "type": "string", "nullable": true },
                "source": { "type": "string", "nullable": true },
                "type": { "type": "string", "nullable": true },
                "for_action": { "type": "string", "nullable": true },
                "release": { "type": "string", "nullable": true },
                "wi_code": { "type": "string", "nullable": true },
                "avail": { "type": "boolean", "nullable": true },
                "treated": { "type": "boolean", "nullable": true },
                "treated_note": { "type": "string", "nullable": true },
                "decision": { "type": "string", "nullable": true },
                "state_source": { "type": "string", "nullable": true },
                "first_seen_at": { "type": "string" },
                "last_seen_at": { "type": "string" },
                "is_tracked": { "type": "boolean" },
                "is_provisional": { "type": "boolean" },
                "notes_count": { "type": "integer", "minimum": 0 },
                "artifact_count": { "type": "integer", "minimum": 0 },
                "mention_count": { "type": "integer", "minimum": 0 },
                "has_conflict": { "type": "boolean" }
            }
        },
        "ArtifactSummary": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "kind", "logical_path", "filename", "status", "is_ephemeral", "first_seen_at", "last_seen_at"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "kind": { "type": "string" },
                "logical_path": { "type": "string" },
                "filename": { "type": "string" },
                "status": { "type": "string" },
                "is_ephemeral": { "type": "boolean" },
                "blob_hash": { "type": "string", "nullable": true },
                "remote_size": { "type": "integer", "format": "int64", "nullable": true },
                "remote_mtime": { "type": "string", "nullable": true },
                "first_seen_at": { "type": "string" },
                "last_seen_at": { "type": "string" }
            }
        },
        "NoteSummary": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "target_kind", "target_ref", "body", "author", "source", "created_at", "updated_at"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "target_kind": { "type": "string" },
                "target_ref": { "type": "string" },
                "body": { "type": "string" },
                "author": { "type": "string", "nullable": true },
                "source": { "type": "string" },
                "created_at": { "type": "string" },
                "updated_at": { "type": "string" }
            }
        },
        "MailSummary": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "message_id", "ingested_at"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "message_id": { "type": "string" },
                "thread_id": { "type": "integer", "format": "int64", "nullable": true },
                "subject": { "type": "string", "nullable": true },
                "from_addr": { "type": "string", "nullable": true },
                "to_addrs": { "type": "string", "nullable": true },
                "cc_addrs": { "type": "string", "nullable": true },
                "date_utc": { "type": "string", "nullable": true },
                "agenda_item": { "type": "string", "nullable": true },
                "meeting_id": { "type": "string", "nullable": true },
                "ingested_at": { "type": "string" },
                "inference": { "nullable": true }
            }
        },
        "MailDetail": {
            "allOf": [
                { "$ref": "#/components/schemas/MailSummary" },
                {
                    "type": "object",
                    "required": ["body"],
                    "properties": {
                        "body": { "type": "string" }
                    }
                }
            ]
        },
        "MailSourceSummary": {
            "type": "object",
            "additionalProperties": false,
            "description": "Read-only supervisor-managed global central mail source snapshot; session colleagues cannot edit global sources through this API.",
            "required": ["name", "kind", "path", "enabled", "healthy", "created_at", "updated_at", "last_scan_at", "last_success_at", "last_error", "config_revision"],
            "properties": {
                "name": { "type": "string", "description": "Stable operator-assigned source name." },
                "kind": { "type": "string", "enum": ["mbox", "eml", "thunderbird"] },
                "path": { "type": "string", "description": "Lexically normalized operator-configured local mailbox path; metadata only, no filesystem access is implied by this session API." },
                "enabled": { "type": "boolean" },
                "healthy": { "type": "boolean", "description": "True when the last recorded scan did not fail (`last_error` is null)." },
                "created_at": { "type": "string", "format": "date-time" },
                "updated_at": { "type": "string", "format": "date-time" },
                "last_scan_at": { "type": "string", "format": "date-time", "nullable": true },
                "last_success_at": { "type": "string", "format": "date-time", "nullable": true },
                "last_error": { "type": "string", "nullable": true },
                "config_revision": { "type": "integer", "format": "int64", "minimum": 1 }
            }
        },
        "CentralMailCursorState": {
            "type": "object",
            "additionalProperties": false,
            "description": "Durable session-side central mail cursor document stored in the portable folder after a consume/backfill run.",
            "required": ["version", "fingerprint", "mode", "explicit_selection", "selection_sources", "selected_sources", "cursors", "last_run_at"],
            "properties": {
                "version": { "type": "integer", "minimum": 1 },
                "fingerprint": { "type": "string", "description": "Deterministic fingerprint of mode plus explicit source selection." },
                "mode": { "type": "string", "enum": ["first_detected", "any_detected"], "description": "Tag match mode used for the cursors; `first_detected` preserves legacy first-subject-tag behavior." },
                "explicit_selection": { "type": "boolean", "description": "True when explicit `mail_sources` names were configured (not default all-enabled)." },
                "selection_sources": { "type": "array", "items": { "type": "string" }, "description": "Explicit configured source names; empty for all-enabled selection." },
                "selected_sources": { "type": "array", "items": { "type": "string" }, "description": "Resolved selected source names for the last run." },
                "cursors": {
                    "type": "object",
                    "description": "Last processed central occurrence sequence per canonical accepted meeting tag.",
                    "additionalProperties": { "type": "integer", "format": "int64", "minimum": 0 }
                },
                "last_run_at": { "type": "string", "format": "date-time", "nullable": true }
            }
        },
        "MailSettingsResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["sources", "count", "mail_sources", "default_all", "selected_sources", "client_available", "client_error", "cursor_state", "warnings"],
            "properties": {
                "sources": { "type": "array", "items": schema_ref("MailSourceSummary"), "description": "Read-only global sources sorted by name (empty when unavailable)." },
                "count": { "type": "integer", "minimum": 0 },
                "mail_sources": { "type": "array", "items": { "type": "string" }, "description": "Explicit session source selection persisted in `meeting.json`; empty means default all enabled sources." },
                "default_all": { "type": "boolean", "description": "True when no explicit selection is configured." },
                "selected_sources": { "type": "array", "items": { "type": "string" }, "description": "Effective selected source names; with an unavailable client this echoes the configured selection." },
                "client_available": { "type": "boolean", "description": "False when the supervisor central mail client is not configured or failed; GET still returns 200 with warnings." },
                "client_error": { "type": "string", "nullable": true },
                "cursor_state": { "allOf": [{ "$ref": "#/components/schemas/CentralMailCursorState" }], "nullable": true },
                "warnings": { "type": "array", "items": { "type": "string" } }
            }
        },
        "MailSettingsUpdateRequest": {
            "type": "object",
            "additionalProperties": false,
            "required": ["mail_sources"],
            "properties": {
                "mail_sources": {
                    "type": "array",
                    "uniqueItems": true,
                    "items": { "type": "string" },
                    "description": "Explicit ordered list of existing enabled supervisor source names (`[A-Za-z0-9_.-]{1,64}`); an empty array clears the selection to default all enabled sources."
                },
                "_csrf": { "type": "string", "description": "Optional CSRF token alternative to the `X-CSRF-Token` header or `_csrf` query parameter." }
            }
        },
        "MailPruneSummary": {
            "type": "object",
            "additionalProperties": false,
            "required": ["emails", "mentions", "fts_rows", "threads", "tdocs"],
            "properties": {
                "emails": { "type": "integer", "minimum": 0 },
                "mentions": { "type": "integer", "minimum": 0 },
                "fts_rows": { "type": "integer", "minimum": 0 },
                "threads": { "type": "integer", "minimum": 0 },
                "tdocs": { "type": "integer", "minimum": 0 }
            }
        },
        "CentralMailConsumeReport": {
            "type": "object",
            "additionalProperties": false,
            "required": ["mode", "explicit_selection", "selected_sources", "accepted_tags", "examined", "new_messages", "skipped", "occurrences_processed", "occurrences_skipped_source", "occurrences_deduplicated", "messages_fetched", "messages_skipped", "mentions", "threads_created", "provisional", "pages_fetched", "tags_processed", "pruned", "cursor_state", "backfill", "reset_reason", "errors", "warnings", "started_at", "finished_at"],
            "properties": {
                "mode": { "type": "string", "enum": ["first_detected", "any_detected"] },
                "explicit_selection": { "type": "boolean" },
                "selected_sources": { "type": "array", "items": { "type": "string" } },
                "accepted_tags": { "type": "array", "items": { "type": "string" } },
                "examined": { "type": "integer", "minimum": 0 },
                "new_messages": { "type": "integer", "minimum": 0 },
                "skipped": { "type": "integer", "minimum": 0 },
                "occurrences_processed": { "type": "integer", "minimum": 0 },
                "occurrences_skipped_source": { "type": "integer", "minimum": 0 },
                "occurrences_deduplicated": { "type": "integer", "minimum": 0 },
                "messages_fetched": { "type": "integer", "minimum": 0 },
                "messages_skipped": { "type": "integer", "minimum": 0 },
                "mentions": { "type": "integer", "minimum": 0 },
                "threads_created": { "type": "integer", "minimum": 0 },
                "provisional": { "type": "array", "items": { "type": "string" } },
                "pages_fetched": { "type": "integer", "minimum": 0 },
                "tags_processed": { "type": "integer", "minimum": 0 },
                "pruned": schema_ref("MailPruneSummary"),
                "cursor_state": schema_ref("CentralMailCursorState"),
                "backfill": { "type": "boolean", "description": "True when the run started from occurrence 0 (initial run, mode/selection change or malformed-state reset)." },
                "reset_reason": { "type": "string", "nullable": true },
                "errors": { "type": "array", "items": { "type": "string" } },
                "warnings": { "type": "array", "items": { "type": "string" } },
                "started_at": { "type": "string", "format": "date-time" },
                "finished_at": { "type": "string", "format": "date-time" }
            }
        },
        "MailBackfillRequest": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "_csrf": { "type": "string", "description": "Optional CSRF token alternative to the `X-CSRF-Token` header or `_csrf` query parameter; no other body fields are accepted." }
            }
        },
        "MailBackfillResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "report"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64", "description": "Persisted central mail ingest operation id." },
                "report": schema_ref("CentralMailConsumeReport")
            }
        },
        "AssertionSummary": {
            "type": "object",
            "required": ["id", "predicate", "source", "confidence", "verified", "active", "muted", "observed_at"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "predicate": { "type": "string" },
                "object_kind": { "type": "string", "nullable": true },
                "object_ref": { "type": "string", "nullable": true },
                "value": { "type": "string", "nullable": true },
                "source": { "type": "string" },
                "confidence": { "type": "number" },
                "verified": { "type": "boolean" },
                "active": { "type": "boolean" },
                "muted": { "type": "boolean" },
                "superseded_by": { "type": "integer", "format": "int64", "nullable": true },
                "observed_at": { "type": "string" },
                "detail": { "nullable": true }
            }
        },
        "MergeSource": {
            "type": "object",
            "additionalProperties": false,
            "required": ["tdoc_number", "title"],
            "properties": {
                "tdoc_number": { "type": "string" },
                "title": { "type": "string", "nullable": true }
            }
        },
        "TdocDetail": {
            "allOf": [
                { "$ref": "#/components/schemas/TdocSummary" },
                {
                    "type": "object",
                    "required": ["raw_meta", "node_status", "is_hidden", "artifacts", "notes", "emails", "assertions", "merged_from"],
                    "properties": {
                        "raw_meta": { "nullable": true },
                        "node_status": { "type": "string", "nullable": true },
                        "is_hidden": { "type": "boolean" },
                        "artifacts": { "type": "array", "items": schema_ref("ArtifactSummary") },
                        "notes": { "type": "array", "items": schema_ref("NoteSummary") },
                        "emails": { "type": "array", "items": schema_ref("MailSummary") },
                        "assertions": { "type": "array", "items": schema_ref("AssertionSummary") },
                        "merged_from": { "type": "array", "items": schema_ref("MergeSource") }
                    }
                }
            ]
        },
        "DraftDetail": {
            "allOf": [
                { "$ref": "#/components/schemas/ArtifactSummary" },
                {
                    "type": "object",
                    "required": ["tdoc_number", "title", "parent_title", "agenda_item", "node_status", "is_hidden", "notes"],
                    "properties": {
                        "tdoc_number": { "type": "string" },
                        "title": { "type": "string" },
                        "parent_title": { "type": "string", "nullable": true },
                        "agenda_item": { "type": "string", "nullable": true },
                        "node_status": { "type": "string", "nullable": true },
                        "is_hidden": { "type": "boolean" },
                        "notes": { "type": "array", "items": schema_ref("NoteSummary") }
                    }
                }
            ]
        },
        "TimelineEvent": {
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "ephemeral", "sequence"],
            "properties": {
                "kind": { "type": "string" },
                "occurred_at": { "type": "string", "nullable": true },
                "title": { "type": "string", "nullable": true },
                "detail": { "type": "string", "nullable": true },
                "source": { "type": "string", "nullable": true },
                "artifact_id": { "type": "integer", "format": "int64", "nullable": true },
                "email_id": { "type": "integer", "format": "int64", "nullable": true },
                "ephemeral": { "type": "boolean" },
                "sequence": { "type": "integer", "minimum": 0 }
            }
        },
        "LineageNode": {
            "type": "object",
            "required": ["tdoc_number", "is_tracked", "is_provisional", "notes_count", "is_hidden", "node_kind"],
            "properties": {
                "tdoc_number": { "type": "string" },
                "title": { "type": "string", "nullable": true },
                "decision": { "type": "string", "nullable": true },
                "state_source": { "type": "string", "nullable": true },
                "agenda_item": { "type": "string", "nullable": true },
                "topic": { "type": "string", "nullable": true },
                "type": { "type": "string", "nullable": true },
                "source": { "type": "string", "nullable": true },
                "is_tracked": { "type": "boolean" },
                "is_provisional": { "type": "boolean" },
                "first_seen_at": { "type": "string", "nullable": true },
                "notes_count": { "type": "integer", "minimum": 0 },
                "node_status": { "type": "string", "nullable": true },
                "is_hidden": { "type": "boolean" },
                "node_kind": { "type": "string" },
                "attached_to": { "type": "string", "nullable": true },
                "artifact_id": { "type": "integer", "format": "int64", "nullable": true },
                "logical_path": { "type": "string", "nullable": true },
                "status": { "type": "string", "nullable": true },
                "remote_mtime": { "type": "string", "nullable": true },
                "filename": { "type": "string", "nullable": true },
                "kind": { "type": "string", "nullable": true },
                "blob_hash": { "type": "string", "nullable": true },
                "remote_size": { "type": "integer", "format": "int64", "nullable": true },
                "is_ephemeral": { "type": "boolean", "nullable": true },
                "merged_from": { "type": "array", "items": schema_ref("MergeSource") }
            }
        },
        "LineageEdge": {
            "type": "object",
            "required": ["source", "target", "kind", "confidence", "verified", "active", "muted"],
            "properties": {
                "source": { "type": "string" },
                "target": { "type": "string" },
                "kind": { "type": "string" },
                "confidence": { "type": "number" },
                "verified": { "type": "boolean" },
                "source_ref": { "type": "string", "nullable": true },
                "active": { "type": "boolean" },
                "muted": { "type": "boolean" },
                "emails": { "type": "array", "items": schema_ref("MailSummary") },
                "assertion_id": { "type": "integer", "format": "int64", "nullable": true },
                "assertion_source": { "type": "string", "nullable": true },
                "observed_at": { "type": "string", "nullable": true },
                "detail": { "nullable": true }
            }
        },
        "LineageResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["nodes", "edges"],
            "properties": {
                "nodes": { "type": "array", "items": schema_ref("LineageNode") },
                "edges": { "type": "array", "items": schema_ref("LineageEdge") }
            }
        },
        "LineageLayout": {
            "type": "object",
            "required": ["nodes", "edges", "agenda_groups", "bands", "width", "height", "base_width"],
            "properties": {
                "nodes": {
                    "type": "array",
                    "description": "Positioned nodes in band order and (depth, id) order; each item carries the LineageNode payload, geometry, depth, lane, band, flags and CSS style tokens.",
                    "items": { "type": "object" }
                },
                "edges": {
                    "type": "array",
                    "description": "Positioned edges with structured line/Bézier geometry, SVG path string, midpoint, mail markers and style tokens.",
                    "items": { "type": "object" }
                },
                "agenda_groups": {
                    "type": "array",
                    "description": "Agenda group boxes in band order.",
                    "items": { "type": "object" }
                },
                "bands": {
                    "type": "array",
                    "description": "Agenda lanes/bands in layout order.",
                    "items": { "type": "object" }
                },
                "width": { "type": "number" },
                "height": { "type": "number" },
                "base_width": { "type": "number" }
            }
        },
        "DiscoveryItem": {
            "type": "object",
            "required": ["kind", "ref", "title", "tdocs", "confidence", "artifact_count", "artifacts"],
            "properties": {
                "kind": { "type": "string", "enum": ["provisional_tdoc", "filename_hint", "agenda_mail"] },
                "ref": { "type": "string" },
                "title": { "type": "string" },
                "detail": { "type": "string", "nullable": true },
                "tdocs": { "type": "array", "items": { "type": "string" } },
                "agenda_item": { "type": "string", "nullable": true },
                "confidence": { "type": "number" },
                "created_at": { "type": "string", "nullable": true },
                "action": { "type": "string", "nullable": true, "enum": ["track", "promote"] },
                "assertion_id": { "type": "integer", "format": "int64", "nullable": true },
                "artifact_count": { "type": "integer", "minimum": 0 },
                "artifacts": { "type": "array", "items": { "type": "object" } },
                "assertion": { "type": "object", "nullable": true },
                "email": { "type": "object", "nullable": true }
            }
        },
        "UserAction": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "action"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "action": { "type": "string" },
                "target_kind": { "type": "string", "nullable": true },
                "target_ref": { "type": "string", "nullable": true },
                "detail": { "type": "string", "nullable": true },
                "created_at": { "type": "string", "nullable": true }
            }
        },
        "NotificationItem": {
            "type": "object",
            "required": ["kind", "ref", "title", "tdocs", "tdoc_titles", "seen"],
            "properties": {
                "kind": { "type": "string" },
                "ref": { "type": "string" },
                "title": { "type": "string" },
                "detail": { "type": "string", "nullable": true },
                "tdocs": { "type": "array", "items": { "type": "string" } },
                "tdoc_titles": { "type": "object", "additionalProperties": { "type": "string" } },
                "agenda_item": { "type": "string", "nullable": true },
                "created_at": { "type": "string", "nullable": true },
                "action": { "type": "string", "nullable": true, "enum": ["track"] },
                "action_ref": { "type": "string", "nullable": true },
                "seen": { "type": "boolean" }
            }
        },
        "SyncStatus": {
            "type": "object",
            "required": ["source_kind", "endpoint", "endpoint_id", "health", "last_attempt_at", "last_success_at", "next_due_at", "last_error", "interval_s", "mode", "stale", "refresh", "counts", "artifacts", "remote_entries", "mail", "states", "server_time"],
            "properties": {
                "source_kind": { "type": "string", "nullable": true },
                "endpoint": { "type": "string" },
                "endpoint_id": { "type": "string" },
                "health": { "type": "string" },
                "last_attempt_at": { "type": "string", "nullable": true },
                "last_success_at": { "type": "string", "nullable": true },
                "next_due_at": { "type": "string", "nullable": true },
                "last_error": { "type": "string", "nullable": true },
                "interval_s": { "type": "integer", "format": "int64" },
                "mode": { "type": "string" },
                "stale": { "type": "boolean" },
                "refresh": { "type": "object" },
                "counts": { "type": "object" },
                "artifacts": { "type": "object" },
                "remote_entries": { "type": "object" },
                "mail": { "type": "object" },
                "states": { "type": "array", "items": { "type": "object" } },
                "server_time": { "type": "string" }
            }
        },
        "Assertion": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "subject_kind", "subject_ref", "predicate", "object_kind", "object_ref", "value", "source", "source_ref", "confidence", "verified", "active", "muted", "superseded_by", "observed_at", "detail"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "subject_kind": { "type": "string" },
                "subject_ref": { "type": "string" },
                "predicate": { "type": "string" },
                "object_kind": { "type": "string", "nullable": true },
                "object_ref": { "type": "string", "nullable": true },
                "value": { "type": "string", "nullable": true },
                "source": { "type": "string" },
                "source_ref": { "type": "string", "nullable": true },
                "confidence": { "type": "number" },
                "verified": { "type": "boolean" },
                "active": { "type": "boolean" },
                "muted": { "type": "boolean" },
                "superseded_by": { "type": "integer", "format": "int64", "nullable": true },
                "observed_at": { "type": "string" },
                "detail": { "nullable": true }
            }
        },
        "Conflict": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "predicate", "subject_ref", "status", "resolution", "created_at", "resolved_at", "assertions"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "predicate": { "type": "string" },
                "subject_ref": { "type": "string" },
                "status": { "type": "string" },
                "resolution": { "type": "string", "nullable": true },
                "created_at": { "type": "string" },
                "resolved_at": { "type": "string", "nullable": true },
                "assertions": { "type": "array", "items": schema_ref("Assertion") }
            }
        },
        "AddAssertionResult": {
            "type": "object",
            "additionalProperties": false,
            "required": ["assertion", "conflict", "created"],
            "properties": {
                "assertion": schema_ref("Assertion"),
                "conflict": { "allOf": [{ "$ref": "#/components/schemas/Conflict" }], "nullable": true },
                "created": { "type": "boolean" }
            }
        },
        "TrackResult": {
            "type": "object",
            "additionalProperties": false,
            "required": ["tdoc_number", "is_tracked", "affected_tdocs", "changed_tdocs"],
            "properties": {
                "tdoc_number": { "type": "string" },
                "is_tracked": { "type": "boolean" },
                "affected_tdocs": { "type": "array", "items": { "type": "string" } },
                "changed_tdocs": { "type": "array", "items": { "type": "string" } }
            }
        },
        "ArtifactMetadata": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "kind", "logical_path", "filename", "tdoc_number", "blob_hash", "remote_size", "remote_mtime", "first_seen_at", "last_seen_at", "source_kind", "endpoint_id", "is_ephemeral", "status", "raw_meta", "size", "blob_size", "blob_verified", "availability", "media_type", "content_type"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "kind": { "type": "string" },
                "logical_path": { "type": "string" },
                "filename": { "type": "string" },
                "tdoc_number": { "type": "string", "nullable": true },
                "blob_hash": { "type": "string", "nullable": true },
                "remote_size": { "type": "integer", "format": "int64", "nullable": true },
                "remote_mtime": { "type": "string", "nullable": true },
                "first_seen_at": { "type": "string" },
                "last_seen_at": { "type": "string" },
                "source_kind": { "type": "string" },
                "endpoint_id": { "type": "string", "nullable": true },
                "is_ephemeral": { "type": "boolean" },
                "status": { "type": "string" },
                "raw_meta": { "nullable": true },
                "size": { "type": "integer", "format": "int64", "minimum": 0, "nullable": true },
                "blob_size": { "type": "integer", "format": "int64", "minimum": 0, "nullable": true },
                "blob_verified": { "type": "boolean" },
                "availability": { "type": "string", "enum": ["available", "remote", "failed", "missing_blob", "corrupt_blob", "unsafe", "unavailable"] },
                "media_type": { "type": "string" },
                "content_type": { "type": "string" }
            }
        },
        "ArtifactOpenAllowed": {
            "type": "object",
            "required": ["status", "artifact_id", "relative_path", "content_type", "filename", "size", "blob_hash"],
            "properties": {
                "status": { "type": "string", "enum": ["allowed"] },
                "artifact_id": { "type": "integer", "format": "int64", "nullable": true },
                "relative_path": { "type": "string" },
                "content_type": { "type": "string" },
                "filename": { "type": "string", "nullable": true },
                "size": { "type": "integer", "format": "int64", "nullable": true },
                "blob_hash": { "type": "string", "nullable": true }
            }
        },
        "ArtifactOpenUnavailable": {
            "type": "object",
            "required": ["status", "artifact_id", "relative_path", "reason"],
            "properties": {
                "status": { "type": "string", "enum": ["unavailable"] },
                "artifact_id": { "type": "integer", "format": "int64", "nullable": true },
                "relative_path": { "type": "string", "nullable": true },
                "reason": { "type": "string" }
            }
        },
        "ArtifactOpenOutcome": {
            "oneOf": [
                { "$ref": "#/components/schemas/ArtifactOpenAllowed" },
                { "$ref": "#/components/schemas/ArtifactOpenUnavailable" }
            ]
        },
        "SyncResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "outcome"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64" },
                "outcome": schema_ref("CycleReport")
            }
        },
        "CycleReport": {
            "type": "object",
            "required": ["status", "fetched", "deferred", "health", "attempted_at"],
            "properties": {
                "status": { "type": "string", "enum": ["ok", "degraded", "error"] },
                "fetched": { "type": "integer", "minimum": 0 },
                "deferred": { "type": "integer", "minimum": 0 },
                "sync": { "type": "object", "nullable": true },
                "excel": { "type": "string", "nullable": true },
                "agenda": { "type": "string", "nullable": true },
                "excel_ingest": { "type": "object", "nullable": true },
                "agenda_ingest": { "type": "object", "nullable": true },
                "drafts": { "type": "object", "nullable": true },
                "mail": { "type": "object", "nullable": true },
                "errors": { "type": "array", "items": { "type": "string" } },
                "health": { "type": "string" },
                "last_error": { "type": "string", "nullable": true },
                "attempted_at": { "type": "string" },
                "next_due_at": { "type": "string", "nullable": true }
            }
        },
        "FetchCounts": {
            "type": "object",
            "required": ["fetched", "skipped", "failed", "attempts"],
            "properties": {
                "fetched": { "type": "integer", "minimum": 0 },
                "skipped": { "type": "integer", "minimum": 0 },
                "failed": { "type": "integer", "minimum": 0 },
                "attempts": { "type": "integer", "minimum": 0 }
            }
        },
        "FetchResult": {
            "type": "object",
            "required": ["fetched", "skipped", "failures", "results", "counts"],
            "properties": {
                "fetched": { "type": "array", "items": { "type": "string" } },
                "skipped": { "type": "array", "items": { "type": "string" } },
                "failures": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["path", "error"],
                        "properties": {
                            "path": { "type": "string" },
                            "error": { "type": "string" }
                        }
                    }
                },
                "results": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["artifact_id", "logical_path", "status", "attempts"],
                        "properties": {
                            "artifact_id": { "type": "integer", "format": "int64" },
                            "logical_path": { "type": "string" },
                            "blob_hash": { "type": "string", "nullable": true },
                            "status": { "type": "string", "enum": ["fetched", "skipped", "failed"] },
                            "attempts": { "type": "integer", "minimum": 0 },
                            "attempt_errors": { "type": "array", "items": { "type": "string" } },
                            "error": { "type": "string", "nullable": true }
                        }
                    }
                },
                "counts": schema_ref("FetchCounts")
            }
        },
        "FetchResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "tdoc_number", "outcome"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64" },
                "tdoc_number": { "type": "string" },
                "outcome": schema_ref("FetchResult")
            }
        },
        "ExcelImportResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "status", "path", "row_count", "edge_count", "issue_count", "ingest_run_id", "content_hash"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64" },
                "status": { "type": "string", "enum": ["ingested", "unchanged"] },
                "path": { "type": "string" },
                "row_count": { "type": "integer", "minimum": 0 },
                "edge_count": { "type": "integer", "minimum": 0 },
                "issue_count": { "type": "integer", "minimum": 0 },
                "ingest_run_id": { "type": "integer", "format": "int64" },
                "content_hash": { "type": "string" }
            }
        },
        "FinalizeResult": {
            "type": "object",
            "additionalProperties": false,
            "required": ["status", "export_path", "mirror_links", "finalized_at"],
            "properties": {
                "status": { "type": "string", "enum": ["finalized"] },
                "export_path": { "type": "string" },
                "mirror_links": { "type": "integer", "minimum": 0 },
                "finalized_at": { "type": "string" }
            }
        },
        "FinalizeResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "outcome"],
            "properties": {
                "operation_id": { "type": "integer", "format": "int64" },
                "outcome": schema_ref("FinalizeResult")
            }
        },
        "FinalizeOptions": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "include_mail": { "type": "boolean", "default": false },
                "mirror": { "type": "boolean", "default": true }
            }
        },
        "ExportOptions": {
            "type": "object",
            "properties": {
                "tracked_only": { "type": "boolean", "default": true },
                "agenda_item": { "type": "string", "nullable": true },
                "include_lineage": { "type": "boolean", "default": true },
                "include_timeline": { "type": "boolean", "default": true },
                "include_artifacts": { "type": "boolean", "default": true },
                "include_notes": { "type": "boolean", "default": true },
                "include_meeting_notes": { "type": "boolean", "default": true },
                "include_state": { "type": "boolean", "default": true },
                "include_mail": { "type": "boolean", "default": false }
            }
        },
        "NoteRequest": {
            "type": "object",
            "additionalProperties": false,
            "required": ["target_kind", "target_ref", "body"],
            "properties": {
                "target_kind": { "type": "string", "enum": ["tdoc", "draft"] },
                "target_ref": { "type": "string" },
                "body": { "type": "string" }
            }
        },
        "NotePatch": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "body": { "type": "string", "nullable": true }
            }
        },
        "NodeStatusRequest": {
            "type": "object",
            "additionalProperties": false,
            "required": ["target_kind", "target_ref"],
            "properties": {
                "target_kind": { "type": "string", "enum": ["tdoc", "draft"] },
                "target_ref": { "type": "string" },
                "status": { "type": "string", "nullable": true, "enum": ["Support", "Object", "Clarify", null] }
            }
        },
        "NodeStatusResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["target_kind", "target_ref", "status"],
            "properties": {
                "target_kind": { "type": "string" },
                "target_ref": { "type": "string" },
                "status": { "type": "string", "nullable": true, "enum": ["Support", "Object", "Clarify", null] }
            }
        },
        "NodeHiddenRequest": {
            "type": "object",
            "additionalProperties": false,
            "required": ["target_kind", "target_ref", "hidden"],
            "properties": {
                "target_kind": { "type": "string", "enum": ["tdoc", "draft"] },
                "target_ref": { "type": "string" },
                "hidden": { "type": "boolean" }
            }
        },
        "NodeHiddenResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["target_kind", "target_ref", "hidden"],
            "properties": {
                "target_kind": { "type": "string" },
                "target_ref": { "type": "string" },
                "hidden": { "type": "boolean" }
            }
        },
        "NotificationSeenRequest": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "refs": { "type": "array", "maxItems": 500, "items": { "type": "string" } }
            }
        },
        "NotificationSeenResponse": {
            "type": "object",
            "additionalProperties": false,
            "required": ["marked"],
            "properties": {
                "marked": { "type": "integer", "minimum": 0 }
            }
        },
        "NewAssertion": {
            "type": "object",
            "additionalProperties": false,
            "required": ["subject_ref", "predicate"],
            "properties": {
                "subject_kind": { "type": "string", "default": "tdoc" },
                "subject_ref": { "type": "string" },
                "predicate": { "type": "string", "enum": ["revision_of", "merged_into", "based_on", "decision"] },
                "object_kind": { "type": "string", "nullable": true },
                "object_ref": { "type": "string", "nullable": true },
                "value": { "type": "string", "nullable": true },
                "confidence": { "type": "number", "minimum": 0, "maximum": 1, "default": 0.5 },
                "detail": { "type": "string", "nullable": true }
            }
        },
        "AssertionStatePatch": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "active": { "type": "boolean" },
                "muted": { "type": "boolean" },
                "verified": { "type": "boolean" },
                "superseded_by": { "type": "integer", "format": "int64" },
                "clear_superseded_by": { "type": "boolean", "default": false }
            }
        },
        "ResolveConflictRequest": {
            "type": "object",
            "additionalProperties": false,
            "required": ["resolution"],
            "properties": {
                "resolution": { "type": "string", "enum": ["accept_html", "keep_mine", "repair"] },
                "note": { "type": "string", "nullable": true },
                "value": { "type": "string", "nullable": true },
                "object_kind": { "type": "string", "nullable": true },
                "object_ref": { "type": "string", "nullable": true },
                "predicate": { "type": "string", "nullable": true },
                "detail": { "type": "string", "nullable": true }
            }
        },
        "SettingsPatch": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "meeting": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "title": { "type": "string" },
                        "timezone": { "type": "string" },
                        "days": { "type": "array", "items": { "type": "string" } },
                        "hours": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "start": { "type": "string" },
                                "end": { "type": "string" }
                            }
                        }
                    }
                },
                "source": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "kind": { "type": "string" },
                        "protocol": { "type": "string" },
                        "host": { "type": "string" },
                        "port": { "type": "integer", "nullable": true },
                        "base_path": { "type": "string" },
                        "username": { "type": "string", "nullable": true },
                        "tls": { "type": "string" },
                        "password": {
                            "nullable": true,
                            "oneOf": [
                                { "type": "string", "enum": ["keep", "clear"] },
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "set": { "type": "string" },
                                        "set_env": { "type": "string" }
                                    }
                                }
                            ]
                        }
                    }
                },
                "mail": {
                    "type": "object",
                    "nullable": true,
                    "additionalProperties": false,
                    "properties": {
                        "kind": { "type": "string" },
                        "path": { "type": "string", "nullable": true },
                        "eml_dir": { "type": "string", "nullable": true }
                    }
                },
                "poll": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "auto_sync": { "type": "boolean" },
                        "meeting_interval_s": { "type": "integer", "format": "int64" },
                        "idle_interval_s": { "type": "integer", "format": "int64" },
                        "mail_interval_s": { "type": "integer", "format": "int64" },
                        "backoff_max_s": { "type": "integer", "format": "int64" },
                        "jitter": { "type": "number" }
                    }
                },
                "sync": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "lazy_drafts": { "type": "boolean" }
                    }
                },
                "ui": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "default_mode": { "type": "string" },
                        "bar_color": { "type": "string" },
                        "lineage_views": { "type": "array", "items": { "type": "object" } },
                        "active_lineage_view": { "type": "string", "nullable": true }
                    }
                }
            }
        },
        "SessionEventEnvelope": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "kind", "payload", "created_at", "operation_id"],
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "kind": { "type": "string" },
                "payload": { "description": "Event payload JSON object/value." },
                "created_at": { "type": "string", "format": "date-time" },
                "operation_id": { "type": "integer", "format": "int64", "nullable": true }
            }
        }
    });

    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Glue Mirko Session API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Typed `/api/v1` programmatic contract for one Mirko meeting session process. OpenAPI path keys are root-relative (`/api/v1/...`) and resolve against `servers[0].url`: through the shared public gateway a session is mounted at `/<slug>/` so a client resolves public URLs such as `/<slug>/api/v1/mail/settings`, `/<slug>/api/v1/mail/backfill` and `/<slug>/api/v1/openapi.json`; legacy direct sessions without `session_prefix` resolve the same keys at `/api/v1/...`. Every route requires the per-session HttpOnly cookie issued by `/login` (name from `[auth].cookie_name`, default `glue_session`; cookie Path is `/<slug>` under the gateway or `/` for legacy direct sessions), and every route is path-scoped so sibling sessions do not share authentication. Mutations also require CSRF via `X-CSRF-Token`, query `_csrf` or JSON body `_csrf`. Shared central mail sources are supervisor-managed and read-only here; the session selection/status routes are `GET`/`PUT /api/v1/mail/settings` and the central backfill trigger is `POST /api/v1/mail/backfill`. Errors use `{error, message}` with bounded messages. Legacy `/api/...` routes remain mounted unchanged and are intentionally omitted here."
        },
        "servers": [{ "url": "/" }],
        "security": [{ "sessionCookie": [] }],
        "paths": Value::Object(paths),
        "components": {
            "schemas": schemas,
            "securitySchemes": {
                "sessionCookie": {
                    "type": "apiKey",
                    "in": "cookie",
                    "name": "glue_session",
                    "description": "HttpOnly per-session authentication cookie issued by `/login`; name and cookie Path are filled from the active session configuration."
                },
                "csrf": {
                    "type": "apiKey",
                    "in": "header",
                    "name": "X-CSRF-Token",
                    "description": "Per-session CSRF token. Mutations also accept `_csrf` in the query string or JSON request body (raw Excel upload uses header/query)."
                }
            }
        },
        "x-legacy-api": {
            "basePath": "/api",
            "note": "Legacy read/write routes remain mounted unchanged on the session internal router for compatibility and are not duplicated in this document."
        }
    })
}

fn openapi_document(prefix: &str, cookie_name: &str) -> Value {
    let mut document = session_openapi_base_document();
    openapi::apply_session_gateway_metadata(&mut document, prefix, cookie_name)
        .expect("validated session prefix and cookie name");
    document
}

type OpenApiCacheKey = (String, String);
type OpenApiCache = Mutex<BTreeMap<OpenApiCacheKey, Arc<Vec<u8>>>>;

fn openapi_bytes(prefix: &str, cookie_name: &str) -> Arc<Vec<u8>> {
    static CACHE: OnceLock<OpenApiCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    let key = (prefix.to_owned(), cookie_name.to_owned());
    if let Some(bytes) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
    {
        return Arc::clone(bytes);
    }
    let bytes = Arc::new(
        serde_json::to_vec(&openapi_document(prefix, cookie_name))
            .expect("session OpenAPI document serializes"),
    );
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, Arc::clone(&bytes));
    bytes
}

fn session_openapi_context(state: &AppState) -> (String, String) {
    let prefix = state.public_prefix().to_owned();
    let cookie_name = state
        .auth_config()
        .map(|auth| auth.cookie_name.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| openapi::DEFAULT_SESSION_COOKIE_NAME.to_owned());
    (prefix, cookie_name)
}

async fn api_openapi_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_auth(&state, &headers) {
        return response;
    }
    let (prefix, cookie_name) = session_openapi_context(&state);
    let body = openapi_bytes(&prefix, &cookie_name);
    let mut response = Response::new(Body::from((*body).clone()));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Session `/api/v1` routes; merged into [`crate::session::session_routes`] on
/// the internal session router only.
pub(crate) fn session_api_routes() -> Router<AppState> {
    let upload = Router::new()
        .route("/api/v1/import/excel", post(api_import_excel_post))
        .layer(DefaultBodyLimit::max(DEFAULT_MAX_UPLOAD_BYTES as usize));
    let routes = Router::new()
        .route(
            "/api/v1/status",
            get(api_status_get).put(api_node_status_put),
        )
        .route("/api/v1/meeting", get(api_meeting_get))
        .route("/api/v1/tdocs", get(api_tdocs_list))
        .route("/api/v1/tdocs/{tdoc}", get(api_tdoc_get))
        .route("/api/v1/tdocs/{tdoc}/timeline", get(api_timeline_get))
        .route("/api/v1/tdocs/{tdoc}/fetch", post(api_fetch_tdoc_post))
        .route(
            "/api/v1/tdocs/{tdoc}/track",
            post(api_track_tdoc_post).delete(api_untrack_tdoc_delete),
        )
        .route("/api/v1/drafts/{id}", get(api_draft_get))
        .route("/api/v1/lineage", get(api_lineage_get))
        .route("/api/v1/lineage/layout", get(api_lineage_layout_get))
        .route(
            "/api/v1/lineage-views",
            get(api_lineage_views_get).put(api_lineage_views_put),
        )
        .route(
            "/api/v1/mail/settings",
            get(api_mail_settings_get).put(api_mail_settings_put),
        )
        .route("/api/v1/mail/backfill", post(api_mail_backfill_post))
        .route("/api/v1/mail", get(api_mail_list))
        .route("/api/v1/mail/{id}", get(api_mail_get))
        .route("/api/v1/discovery", get(api_discovery_get))
        .route("/api/v1/conflicts", get(api_conflicts_list))
        .route(
            "/api/v1/conflicts/{id}/resolve",
            post(api_conflict_resolve_post),
        )
        .route("/api/v1/log", get(api_log_get))
        .route("/api/v1/notifications", get(api_notifications_list))
        .route(
            "/api/v1/notifications/seen",
            post(api_notifications_seen_post),
        )
        .route("/api/v1/sync/status", get(api_sync_status_get))
        .route("/api/v1/sync", post(api_sync_post))
        .route(
            "/api/v1/settings",
            get(api_settings_get).put(api_settings_put),
        )
        .route("/api/v1/assertions", post(api_assertion_post))
        .route("/api/v1/assertions/{id}", patch(api_assertion_patch))
        .route("/api/v1/notes", post(api_note_post))
        .route(
            "/api/v1/notes/{id}",
            patch(api_note_patch).delete(api_note_delete),
        )
        .route("/api/v1/hidden", put(api_node_hidden_put))
        .route("/api/v1/finalize", post(api_finalize_post))
        .route("/api/v1/artifacts", get(api_artifacts_list))
        .route("/api/v1/artifacts/{id}", get(api_artifact_get))
        .route("/api/v1/artifacts/{id}/content", get(api_artifact_content))
        .route("/api/v1/artifacts/{id}/open", post(api_artifact_open))
        .route(
            "/api/v1/export/markdown",
            get(api_export_markdown_get).post(api_export_markdown_post),
        )
        .route("/api/v1/events", get(api_events_get))
        .route("/api/v1/openapi.json", get(api_openapi_get))
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES));
    routes.merge(upload)
}
