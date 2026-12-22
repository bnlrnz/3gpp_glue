//! SA3 legacy-compatible public routes, SSR web UI and template model.
//!
//! The public SA3 surface keeps the legacy SA3 Document Manager API shapes
//! (`/health`, `/api/status`, `/meetings`, `/filter_options`, `/table`,
//! `/webui` and `/`) while delegating all domain logic to [`Sa3Runtime`].
//! GET pages and read-only table computation stay unauthenticated for legacy
//! and MCP consumer compatibility; web UI POST actions mutate runtime
//! selection and require an operator session plus CSRF token.
//!
//! No handler reads SA3 state files directly and no handler panics: filesystem,
//! archive, workbook and transport access go through the runtime, and legacy
//! error envelopes are bounded without tracebacks.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{OriginalUri, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};
use glue_sa3::filter::FilterOptions;
use glue_sa3::{
    bounded_message, IndexOperationOutcome, Sa3OpsError, Sa3Runtime, Sa3Tdoc, TableRequest,
    TableSelection, SA3_VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::auth;
use crate::state::AppState;
use crate::templates::{render_response, PageShell};

/// Maximum body size accepted by SA3 legacy POST endpoints.
const MAX_SA3_BODY_BYTES: usize = 1024 * 1024;
/// Legacy web UI meeting list limit.
const WEBUI_MEETINGS_LIMIT: usize = 50;
/// Legacy `/meetings` default limit.
const MEETINGS_DEFAULT_LIMIT: usize = 20;

// ---------------------------------------------------------------------------
// Response models (declaration order preserves legacy JSON key order)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct Sa3HealthResponse {
    status: &'static str,
    service: &'static str,
    version: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct LegacyErrorResponse {
    success: bool,
    error: String,
}

#[derive(Debug, Clone, Serialize)]
struct MeetingsResponse {
    success: bool,
    meetings: Vec<String>,
    count: usize,
}

#[derive(Debug, Clone, Serialize)]
struct FilterOptionsResponse<'a> {
    success: bool,
    meeting: &'a str,
    filter_options: &'a FilterOptions,
}

// ---------------------------------------------------------------------------
// Query/form models
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct MeetingsQuery {
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FilterOptionsQuery {
    meeting_number: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Sa3WebForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    meeting: Option<String>,
    #[serde(default)]
    filter: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn legacy_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(LegacyErrorResponse {
            success: false,
            error: message.into(),
        }),
    )
        .into_response()
}

fn bounded_error(error: &dyn std::fmt::Display) -> String {
    bounded_message(&error.to_string())
}

fn now_fixed_offset() -> DateTime<FixedOffset> {
    crate::hub::now_utc().fixed_offset()
}

fn parse_meetings_limit(raw: Option<&str>) -> usize {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return MEETINGS_DEFAULT_LIMIT;
    };
    match trimmed.parse::<i64>() {
        Ok(value) if value <= 0 => 0,
        Ok(value) => usize::try_from(value).unwrap_or(usize::MAX),
        Err(_) => MEETINGS_DEFAULT_LIMIT,
    }
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn meeting_identifier_from_json(value: &Value) -> Option<String> {
    if !json_truthy(value) {
        return None;
    }
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(true) => Some("True".to_owned()),
        other => Some(other.to_string()),
    }
}

/// Populates the archive cache best-effort for bare identifiers (legacy
/// `select_meeting` validated against the cached/remote listing first) and then
/// delegates selection/loading to the runtime. Full folder names skip the
/// listing probe because the runtime resolves them directly.
fn select_legacy_meeting(
    runtime: &Sa3Runtime,
    identifier: &str,
    now: DateTime<Utc>,
) -> Result<IndexOperationOutcome, Sa3OpsError> {
    if !identifier.trim().starts_with("TSGS3_") {
        let _ = runtime.list_meetings(true, 0);
    }
    runtime
        .select_meeting(identifier, now)
        .map(|outcome| outcome.outcome)
}

// ---------------------------------------------------------------------------
// Legacy JSON routes
// ---------------------------------------------------------------------------

async fn sa3_health() -> Json<Sa3HealthResponse> {
    Json(Sa3HealthResponse {
        status: "healthy",
        service: "SA3 Document Manager API",
        version: SA3_VERSION,
    })
}

async fn sa3_api_status(State(state): State<AppState>) -> Response {
    let Some(runtime) = state.sa3_runtime() else {
        return legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SA3 runtime is not available",
        );
    };
    Json(runtime.status(None)).into_response()
}

async fn sa3_meetings(
    State(state): State<AppState>,
    Query(params): Query<MeetingsQuery>,
) -> Response {
    let Some(runtime) = state.sa3_runtime().cloned() else {
        return legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SA3 runtime is not available",
        );
    };
    let limit = parse_meetings_limit(params.limit.as_deref());
    let result = tokio::task::spawn_blocking(move || runtime.list_meetings(true, limit)).await;
    match result {
        Ok(Ok(meetings)) => {
            let meetings: Vec<String> = meetings.into_iter().map(|meeting| meeting.name).collect();
            let count = meetings.len();
            Json(MeetingsResponse {
                success: true,
                meetings,
                count,
            })
            .into_response()
        }
        Ok(Err(error)) => legacy_error(StatusCode::INTERNAL_SERVER_ERROR, bounded_error(&error)),
        Err(error) => legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            bounded_message(&format!("SA3 task failed: {error}")),
        ),
    }
}

async fn sa3_filter_options(
    State(state): State<AppState>,
    Query(params): Query<FilterOptionsQuery>,
) -> Response {
    let Some(runtime) = state.sa3_runtime().cloned() else {
        return legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SA3 runtime is not available",
        );
    };
    let meeting_parameter = params.meeting_number.filter(|value| !value.is_empty());
    let result =
        tokio::task::spawn_blocking(move || -> Result<(String, FilterOptions), Sa3OpsError> {
            if let Some(meeting) = meeting_parameter {
                select_legacy_meeting(&runtime, &meeting, crate::hub::now_utc())?;
            }
            let options = runtime.filter_options(None)?;
            let meeting = runtime
                .selected_meeting()
                .map(|selected| selected.meeting.name)
                .ok_or(Sa3OpsError::NoSelectedMeeting)?;
            Ok((meeting, options))
        })
        .await;
    match result {
        Ok(Ok((meeting, options))) => Json(FilterOptionsResponse {
            success: true,
            meeting: &meeting,
            filter_options: &options,
        })
        .into_response(),
        Ok(Err(Sa3OpsError::NoSelectedMeeting)) => legacy_error(
            StatusCode::BAD_REQUEST,
            "No meeting selected. Provide meeting_number parameter.",
        ),
        Ok(Err(error)) => legacy_error(StatusCode::INTERNAL_SERVER_ERROR, bounded_error(&error)),
        Err(error) => legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            bounded_message(&format!("SA3 task failed: {error}")),
        ),
    }
}

fn parse_table_payload(body: &[u8]) -> Result<Map<String, Value>, Response> {
    if body.len() > MAX_SA3_BODY_BYTES {
        return Err(legacy_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds {MAX_SA3_BODY_BYTES} bytes"),
        ));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(legacy_error(
            StatusCode::BAD_REQUEST,
            "No JSON body provided",
        ));
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => {
            return Err(legacy_error(
                StatusCode::BAD_REQUEST,
                "No JSON body provided",
            ))
        }
    };
    match value {
        Value::Object(map) if !map.is_empty() => Ok(map),
        _ => Err(legacy_error(
            StatusCode::BAD_REQUEST,
            "No JSON body provided",
        )),
    }
}

fn parse_table_filter(map: &Map<String, Value>) -> Result<Option<String>, Response> {
    match map.get("filter") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.is_empty() {
                Ok(None)
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(value) if !json_truthy(value) => Ok(None),
        Some(_) => Err(legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "filter must be a string",
        )),
    }
}

async fn sa3_table(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_table_payload(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let Some(meeting_identifier) = map
        .get("meeting_number")
        .and_then(meeting_identifier_from_json)
    else {
        return legacy_error(StatusCode::BAD_REQUEST, "meeting_number is required");
    };
    let filter = match parse_table_filter(&map) {
        Ok(filter) => filter,
        Err(response) => return response,
    };
    let Some(runtime) = state.sa3_runtime().cloned() else {
        return legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SA3 runtime is not available",
        );
    };

    let selection = tokio::task::spawn_blocking({
        let runtime = runtime.clone();
        let meeting_identifier = meeting_identifier.clone();
        move || select_legacy_meeting(&runtime, &meeting_identifier, crate::hub::now_utc())
    })
    .await;
    let selected = match selection {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => {
            return legacy_error(StatusCode::INTERNAL_SERVER_ERROR, bounded_error(&error))
        }
        Err(error) => {
            return legacy_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                bounded_message(&format!("SA3 task failed: {error}")),
            )
        }
    };

    let table_result =
        tokio::task::spawn_blocking(move || -> Result<Option<String>, Sa3OpsError> {
            let meeting = selected.meeting.name;
            let rows =
                runtime.filter_rows(Some(&meeting), filter.as_deref().unwrap_or_default())?;
            if rows.rows.is_empty() {
                return Ok(None);
            }
            let mut request = TableRequest::for_meeting(meeting);
            request.filter = filter;
            request.selection = TableSelection::All;
            request.title = Some("Filtered Contributions".to_owned());
            let generated_at = now_fixed_offset();
            let markdown = runtime.render_table_markdown(&request, generated_at)?;
            Ok(Some(markdown))
        })
        .await;
    match table_result {
        Ok(Ok(Some(markdown))) => {
            let mut response = Response::new(axum::body::Body::from(markdown));
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            response
        }
        Ok(Ok(None)) => legacy_error(
            StatusCode::NOT_FOUND,
            "No documents found matching criteria",
        ),
        Ok(Err(error)) => legacy_error(StatusCode::INTERNAL_SERVER_ERROR, bounded_error(&error)),
        Err(error) => legacy_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            bounded_message(&format!("SA3 task failed: {error}")),
        ),
    }
}

// ---------------------------------------------------------------------------
// Web UI template and handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3MeetingOption {
    pub name: String,
    pub selected: bool,
}

#[derive(Template)]
#[template(path = "sa3.html")]
pub struct Sa3WebTemplate {
    pub shell: PageShell,
    pub meetings: Vec<Sa3MeetingOption>,
    pub has_meetings: bool,
    pub has_selected_meeting: bool,
    pub selected_meeting: String,
    pub total_docs: usize,
    pub has_filter_options_text: bool,
    pub filter_options_text: String,
    pub current_filter: String,
    pub has_filtered_count: bool,
    pub filtered_count: usize,
    pub has_result_table: bool,
    pub result_table: String,
    pub has_error: bool,
    pub error: String,
    pub has_success: bool,
    pub success: String,
    pub has_index_updated_at: bool,
    pub index_updated_at: String,
    pub index_updated_at_display: String,
}

#[derive(Debug, Default)]
struct WebuiContext {
    error: Option<String>,
    success: Option<String>,
    current_filter: String,
    filtered_count: Option<usize>,
    result_table: Option<String>,
}

fn format_filter_options_text(options: &FilterOptions, rows: &[Sa3Tdoc]) -> String {
    let mut lines: Vec<String> = Vec::new();

    if !options.agenda.is_empty() {
        lines.push("agenda:\tagenda_desc:".to_owned());
        for agenda_item in &options.agenda {
            if let Some(row) = rows.iter().find(|row| row.agenda_item == *agenda_item) {
                lines.push(format!("{agenda_item} \t {}", row.agenda_description));
            }
        }
    }

    let sections: [(&str, &[String], bool); 7] = [
        ("source", &options.source, true),
        ("type", &options.doc_type, false),
        ("release", &options.release, false),
        ("spec", &options.spec, false),
        ("status", &options.status, false),
        ("wi", &options.wi, false),
        ("title", &options.title, false),
    ];
    for (key, values, split_commas) in sections {
        lines.push(format!("\n{key}:"));
        let mut display: Vec<String> = if split_commas && !values.is_empty() {
            values
                .iter()
                .flat_map(|value| value.split(','))
                .map(|part| part.trim().to_owned())
                .filter(|part| !part.is_empty())
                .collect()
        } else {
            values
                .iter()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .collect()
        };
        display.sort();
        display.dedup();
        if display.is_empty() {
            lines.push("  (none)".to_owned());
        } else {
            lines.push(format!("  {}", display.join(", ")));
        }
    }

    lines.join("\n")
}

async fn webui_select_meeting(runtime: &Sa3Runtime, meeting_raw: &str, ctx: &mut WebuiContext) {
    if meeting_raw.is_empty() {
        if runtime.selected_meeting().is_none() {
            ctx.error = Some("Please select a meeting".to_owned());
            ctx.success = None;
        }
        return;
    }
    let runtime = runtime.clone();
    let meeting_owned = meeting_raw.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        select_legacy_meeting(&runtime, &meeting_owned, crate::hub::now_utc())
    })
    .await;
    match result {
        Ok(Ok(_outcome)) => {
            ctx.success = Some(format!("Meeting {meeting_raw} selected and index loaded"));
            ctx.error = None;
        }
        Ok(Err(error)) => {
            ctx.error = Some(format!(
                "Failed to load index for meeting {meeting_raw}: {}",
                bounded_error(&error)
            ));
            ctx.success = None;
        }
        Err(error) => {
            ctx.error = Some(format!(
                "Failed to select meeting: {}",
                bounded_message(&format!("SA3 task failed: {error}"))
            ));
            ctx.success = None;
        }
    }
}

async fn webui_apply_filter(
    runtime: &Sa3Runtime,
    meeting_raw: &str,
    filter_raw: &str,
    ctx: &mut WebuiContext,
) {
    let current_meeting = runtime
        .selected_meeting()
        .map(|selected| selected.meeting.name);
    if !meeting_raw.is_empty() && current_meeting.as_deref() != Some(meeting_raw) {
        webui_select_meeting(runtime, meeting_raw, ctx).await;
        if ctx.error.is_some() {
            ctx.current_filter = filter_raw.trim().to_owned();
            return;
        }
    }

    let filter_text = filter_raw.trim().to_owned();
    ctx.current_filter = filter_text.clone();
    if filter_text.is_empty() {
        ctx.filtered_count = None;
        ctx.result_table = None;
        ctx.error = Some("Please enter a filter expression".to_owned());
        return;
    }

    let runtime_task = runtime.clone();
    let filter_task = filter_text.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<(usize, Option<String>), Sa3OpsError> {
            let filtered = runtime_task.filter_rows(None, &filter_task)?;
            let count = filtered.rows.len();
            if count == 0 {
                return Ok((0, None));
            }
            let request = TableRequest {
                filter: Some(filter_task),
                selection: TableSelection::All,
                title: Some("Filtered Contributions".to_owned()),
                ..TableRequest::default()
            };
            let generated_at = now_fixed_offset();
            let markdown = runtime_task.render_table_markdown(&request, generated_at)?;
            Ok((count, Some(markdown)))
        })
        .await;
    match result {
        Ok(Ok((count, Some(markdown)))) => {
            ctx.filtered_count = Some(count);
            ctx.result_table = Some(markdown);
            ctx.success = Some(format!("Filter applied: {count} documents found"));
            ctx.error = None;
        }
        Ok(Ok((count, None))) => {
            ctx.filtered_count = Some(count);
            ctx.result_table = None;
            ctx.error = Some("No documents match the filter criteria".to_owned());
            ctx.success = None;
        }
        Ok(Err(error)) => {
            ctx.filtered_count = None;
            ctx.result_table = None;
            ctx.error = Some(format!("Filter error: {}", bounded_error(&error)));
            ctx.success = None;
        }
        Err(error) => {
            ctx.result_table = None;
            ctx.error = Some(format!(
                "Filter error: {}",
                bounded_message(&format!("SA3 task failed: {error}"))
            ));
            ctx.success = None;
        }
    }
}

async fn sa3_webui(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let runtime = state.sa3_runtime().cloned();
    let mut ctx = WebuiContext::default();

    if method == Method::POST {
        if let Err(response) = auth::require_operator_api(&state, &headers) {
            return response;
        }
        if body.len() > MAX_SA3_BODY_BYTES {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("request body exceeds {MAX_SA3_BODY_BYTES} bytes"),
            )
                .into_response();
        }
        let form = match serde_urlencoded::from_bytes::<Sa3WebForm>(&body) {
            Ok(form) => form,
            Err(_) => {
                return (StatusCode::BAD_REQUEST, "invalid web UI form").into_response();
            }
        };
        if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
            return response;
        }
        if let Some(runtime) = runtime.as_ref() {
            match form.action.as_deref() {
                Some("select_meeting") => {
                    webui_select_meeting(runtime, form.meeting.as_deref().unwrap_or(""), &mut ctx)
                        .await;
                }
                Some("apply_filter") => {
                    webui_apply_filter(
                        runtime,
                        form.meeting.as_deref().unwrap_or(""),
                        form.filter.as_deref().unwrap_or(""),
                        &mut ctx,
                    )
                    .await;
                }
                _ => {}
            }
        }
    }

    let mut meeting_names: Vec<String> = Vec::new();
    if let Some(runtime) = runtime.as_ref() {
        let runtime_task = runtime.clone();
        let listed = tokio::task::spawn_blocking(move || {
            runtime_task.list_meetings(true, WEBUI_MEETINGS_LIMIT)
        })
        .await;
        match listed {
            Ok(Ok(meetings)) => {
                meeting_names = meetings.into_iter().map(|meeting| meeting.name).collect();
            }
            Ok(Err(error)) => {
                if ctx.error.is_none() {
                    ctx.error = Some(format!("Application error: {}", bounded_error(&error)));
                }
            }
            Err(error) => {
                if ctx.error.is_none() {
                    ctx.error = Some(format!(
                        "Application error: {}",
                        bounded_message(&format!("SA3 task failed: {error}"))
                    ));
                }
            }
        }
    } else if ctx.error.is_none() {
        ctx.error = Some("Application error: SA3 runtime is not available".to_owned());
    }

    let selected_state = runtime
        .as_ref()
        .and_then(|runtime| runtime.selected_state());
    let selected_meeting = selected_state
        .as_ref()
        .map(|selected| selected.selection.meeting.name.clone());
    let total_docs = selected_state
        .as_ref()
        .map(|selected| selected.index.rows.len())
        .unwrap_or(0);
    let (filter_options_text, index_updated_at) = match selected_state.as_ref() {
        Some(selected) => {
            let options = FilterOptions::from_index(&selected.index);
            (
                format_filter_options_text(&options, &selected.index.rows),
                Some(selected.manifest.updated_at),
            )
        }
        None => (String::new(), None),
    };
    let meetings = meeting_names
        .into_iter()
        .map(|name| {
            let selected = selected_meeting.as_deref() == Some(name.as_str());
            Sa3MeetingOption { name, selected }
        })
        .collect::<Vec<_>>();
    let has_meetings = !meetings.is_empty();
    let has_selected_meeting = selected_meeting.is_some();
    let selected_meeting = selected_meeting.unwrap_or_default();
    let has_filter_options_text = !filter_options_text.is_empty();
    let filtered_count = ctx.filtered_count.unwrap_or(0);
    let has_filtered_count = ctx.filtered_count.is_some();
    let result_table = ctx.result_table.unwrap_or_default();
    let has_result_table = !result_table.is_empty();
    let error = ctx.error.unwrap_or_default();
    let has_error = !error.is_empty();
    let success = ctx.success.unwrap_or_default();
    let has_success = !success.is_empty();
    let (index_updated_at, index_updated_at_display, has_index_updated_at) = match index_updated_at
    {
        Some(timestamp) => (
            timestamp.to_rfc3339_opts(SecondsFormat::Secs, true),
            timestamp.format("%Y-%m-%d %H:%M").to_string(),
            true,
        ),
        None => (String::new(), String::new(), false),
    };

    let next_path = if uri.path() == "/" { "/" } else { "/webui" };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", next_path);
    let template = Sa3WebTemplate {
        shell,
        meetings,
        has_meetings,
        has_selected_meeting,
        selected_meeting,
        total_docs,
        has_filter_options_text,
        filter_options_text,
        current_filter: ctx.current_filter,
        has_filtered_count,
        filtered_count,
        has_result_table,
        result_table,
        has_error,
        error,
        has_success,
        success,
        has_index_updated_at,
        index_updated_at,
        index_updated_at_display,
    };
    render_response(&template, StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Public SA3 legacy routes; `/healthz`, auth and shared static assets are
/// mounted by the role router.
pub(crate) fn sa3_routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(sa3_health))
        .route("/api/status", get(sa3_api_status))
        .route("/meetings", get(sa3_meetings))
        .route("/filter_options", get(sa3_filter_options))
        .route("/table", post(sa3_table))
        .route("/webui", get(sa3_webui).post(sa3_webui))
        .route("/", get(sa3_webui).post(sa3_webui))
}
