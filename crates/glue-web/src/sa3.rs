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

use std::fs;
use std::path::{Component, Path};

use askama::Template;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, OriginalUri, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};
use glue_core::fs::{read_to_string_limited, FsError};
use glue_sa3::filter::{
    parse_filter_keywords, BoolOp, Condition, Field, FilterBuilder, FilterOptions,
};
use glue_sa3::{
    bounded_message, normalize_meeting_identifier, scan_manifests, DocumentDownloadRequest,
    DownloadSummary, IndexOperationOutcome, IndexSource, Sa3OpsError, Sa3Runtime, Sa3Tdoc,
    SortColumn, TableContext, TableRequest, TableSelection, CONTRIBUTION_COLUMNS, SA3_VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::auth;
use crate::state::AppState;
use crate::templates::{render_response, PageShell};

/// Maximum body size accepted by SA3 legacy POST endpoints.
const MAX_SA3_BODY_BYTES: usize = 1024 * 1024;
/// Maximum accepted workbook upload size (64 MiB), matching the SA3 runtime
/// index-cache limit.
const MAX_SA3_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Allowance for multipart boundaries, headers and small text fields.
const MAX_SA3_MULTIPART_OVERHEAD_BYTES: usize = 512 * 1024;
/// Route body limit for the multipart upload endpoint.
const MAX_SA3_UPLOAD_BODY_BYTES: usize = MAX_SA3_UPLOAD_BYTES + MAX_SA3_MULTIPART_OVERHEAD_BYTES;
/// Maximum number of multipart parts accepted.
const MAX_MULTIPART_PARTS: usize = 64;
/// Maximum size of one multipart part's headers.
const MAX_MULTIPART_HEADER_BYTES: usize = 16 * 1024;
/// Maximum size of one non-file multipart text field.
const MAX_MULTIPART_TEXT_FIELD_BYTES: usize = 64 * 1024;
/// Maximum table Markdown file served by the web UI download route.
const MAX_TABLE_DOWNLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Legacy web UI meeting list limit.
const WEBUI_MEETINGS_LIMIT: usize = 50;
/// Number of structured filter condition rows rendered in the web UI.
const WEBUI_INITIAL_FILTER_ROWS: usize = 3;
const WEBUI_MAX_FILTER_ROWS: usize = 8;
/// Number of recent operations shown in the web UI status section.
const WEBUI_OPERATIONS_LIMIT: usize = 10;
/// Number of recent events shown in the web UI status section.
const WEBUI_EVENTS_LIMIT: usize = 10;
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3FilterFieldOption {
    pub key: &'static str,
    pub label: &'static str,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3FilterRowModel {
    pub number: usize,
    pub field_id: String,
    pub field_name: String,
    pub value_id: String,
    pub value_name: String,
    pub negate_id: String,
    pub negate_name: String,
    pub op_id: String,
    pub op_name: String,
    pub show_op: bool,
    pub selected_field: String,
    pub value: String,
    pub negate: bool,
    pub op_and: bool,
    pub op_or: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3ResultRowModel {
    pub checkbox_id: String,
    pub tdoc: String,
    pub has_tdoc: bool,
    pub agenda_item: String,
    pub spec: String,
    pub title: String,
    pub source: String,
    pub doc_type: String,
    pub release: String,
    pub tdoc_status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3DownloadItemRowModel {
    pub tdoc: String,
    pub status: String,
    pub status_class: &'static str,
    pub has_filename: bool,
    pub filename: String,
    pub has_bytes: bool,
    pub bytes: String,
    pub has_error: bool,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3DownloadSummaryModel {
    pub total: usize,
    pub downloaded: usize,
    pub skipped: usize,
    pub missing: usize,
    pub failed: usize,
    pub items: Vec<Sa3DownloadItemRowModel>,
    pub has_items: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3CachedIndexRowModel {
    pub meeting: String,
    pub source: String,
    pub updated_at: String,
    pub updated_at_display: String,
    pub row_count: String,
    pub size_bytes: u64,
    pub has_original_filename: bool,
    pub original_filename: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3OperationRowModel {
    pub id: i64,
    pub kind: String,
    pub resource: String,
    pub status: String,
    pub created_at: String,
    pub created_at_display: String,
    pub has_error: bool,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3EventRowModel {
    pub id: i64,
    pub kind: String,
    pub severity: String,
    pub severity_class: &'static str,
    pub key: String,
    pub operation_id: String,
    pub created_at: String,
    pub created_at_display: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3TableColumnOption {
    pub name: String,
    pub group_selected: bool,
    pub sort_selected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3TableFormModel {
    pub selection: String,
    pub company: String,
    pub title: String,
    pub group_by: String,
    pub sort_column: String,
    pub sort_dir: String,
    pub selection_all: bool,
    pub selection_own: bool,
    pub selection_others: bool,
    pub selection_company: bool,
    pub sort_asc: bool,
    pub sort_desc: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sa3SavedTableModel {
    pub filename: String,
    pub href: String,
    pub title: String,
    pub count: usize,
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
    pub has_selected_index_details: bool,
    pub selected_index_source: String,
    pub selected_index_filename: String,
    pub has_selected_warnings: bool,
    pub selected_warnings: Vec<String>,
    pub has_filter_options_text: bool,
    pub filter_options_text: String,
    pub current_filter: String,
    pub has_generated_filter_text: bool,
    pub generated_filter_text: String,
    pub filter_field_options: Vec<Sa3FilterFieldOption>,
    pub filter_rows: Vec<Sa3FilterRowModel>,
    pub filter_mode_auto: bool,
    pub filter_mode_structured: bool,
    pub filter_mode_advanced: bool,
    pub has_filtered_count: bool,
    pub filtered_count: usize,
    pub has_result_table: bool,
    pub result_table: String,
    pub has_result_rows: bool,
    pub result_rows: Vec<Sa3ResultRowModel>,
    pub has_download_summary: bool,
    pub download_summary: Sa3DownloadSummaryModel,
    pub my_company: String,
    pub table_columns: Vec<Sa3TableColumnOption>,
    pub table_form: Sa3TableFormModel,
    pub has_table_preview: bool,
    pub table_preview: String,
    pub has_saved_table: bool,
    pub saved_table: Sa3SavedTableModel,
    pub health_ok: bool,
    pub health_label: String,
    pub health_detail: String,
    pub degraded_reasons: Vec<String>,
    pub has_degraded_reasons: bool,
    pub has_status_updated_at: bool,
    pub status_updated_at: String,
    pub status_updated_at_display: String,
    pub status_index_count: u64,
    pub status_manifest_count: u64,
    pub status_operation_count: u64,
    pub status_event_count: u64,
    pub has_status_notes: bool,
    pub status_notes: Vec<String>,
    pub has_cached_indexes: bool,
    pub cached_indexes: Vec<Sa3CachedIndexRowModel>,
    pub has_operations: bool,
    pub operations: Vec<Sa3OperationRowModel>,
    pub has_events: bool,
    pub events: Vec<Sa3EventRowModel>,
    pub has_error: bool,
    pub error: String,
    pub has_success: bool,
    pub success: String,
    pub has_index_updated_at: bool,
    pub index_updated_at: String,
    pub index_updated_at_display: String,
}

#[derive(Debug, Clone)]
struct FilterRowInput {
    field: String,
    value: String,
    negate: bool,
    op_after: String,
}

impl Default for FilterRowInput {
    fn default() -> Self {
        Self {
            field: String::new(),
            value: String::new(),
            negate: false,
            op_after: "&".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct TableFormInput {
    selection: String,
    company: String,
    title: String,
    group_by: String,
    sort_column: String,
    sort_dir: String,
}

impl Default for TableFormInput {
    fn default() -> Self {
        Self {
            selection: "all".to_owned(),
            company: String::new(),
            title: String::new(),
            group_by: String::new(),
            sort_column: String::new(),
            sort_dir: "asc".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct SavedTableDisplay {
    filename: String,
    href: String,
    title: String,
    count: usize,
}

#[derive(Debug)]
struct WebuiContext {
    error: Option<String>,
    success: Option<String>,
    current_filter: String,
    generated_filter_text: Option<String>,
    filter_mode: String,
    filter_rows: Vec<FilterRowInput>,
    filtered_count: Option<usize>,
    result_table: Option<String>,
    result_rows: Vec<Sa3Tdoc>,
    table_form: TableFormInput,
    table_preview: Option<String>,
    saved_table: Option<SavedTableDisplay>,
    download_summary: Option<DownloadSummary>,
}

impl Default for WebuiContext {
    fn default() -> Self {
        Self {
            error: None,
            success: None,
            current_filter: String::new(),
            generated_filter_text: None,
            filter_mode: "auto".to_owned(),
            filter_rows: vec![FilterRowInput::default(); WEBUI_INITIAL_FILTER_ROWS],
            filtered_count: None,
            result_table: None,
            result_rows: Vec::new(),
            table_form: TableFormInput::default(),
            table_preview: None,
            saved_table: None,
            download_summary: None,
        }
    }
}

#[derive(Debug, Default)]
struct FilteredTableOutcome {
    count: usize,
    rows: Vec<Sa3Tdoc>,
    markdown: Option<String>,
}

#[derive(Debug, Default)]
struct StatusData {
    health_ok: bool,
    health_label: String,
    health_detail: String,
    degraded_reasons: Vec<String>,
    status_updated_at: String,
    status_updated_at_display: String,
    has_status_updated_at: bool,
    status_index_count: u64,
    status_manifest_count: u64,
    status_operation_count: u64,
    status_event_count: u64,
    status_notes: Vec<String>,
    cached_indexes: Vec<Sa3CachedIndexRowModel>,
    operations: Vec<Sa3OperationRowModel>,
    events: Vec<Sa3EventRowModel>,
}

// ---------------------------------------------------------------------------
// Form and multipart parsing helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct FormFields {
    pairs: Vec<(String, String)>,
}

impl FormFields {
    fn push(&mut self, name: String, value: String) {
        self.pairs.push((name, value));
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn get_all(&self, name: &str) -> Vec<&str> {
        self.pairs
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    fn truthy(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
    }
}

#[derive(Debug)]
struct UploadedFile {
    filename: Option<String>,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct MultipartForm {
    fields: FormFields,
    file: Option<UploadedFile>,
}

#[derive(Debug)]
enum UploadParseError {
    BadRequest(String),
    TooLarge(String),
}

impl UploadParseError {
    fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        }
    }
}

impl std::fmt::Display for UploadParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(message) | Self::TooLarge(message) => formatter.write_str(message),
        }
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str, plus_as_space: bool) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' if plus_as_space => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_digit(bytes[index + 1])?;
                let low = hex_digit(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn parse_urlencoded_fields(body: &[u8]) -> Result<FormFields, ()> {
    if body.is_empty() {
        return Ok(FormFields::default());
    }
    let text = std::str::from_utf8(body).map_err(|_| ())?;
    let mut fields = FormFields::default();
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key, true).ok_or(())?;
        let value = percent_decode(value, true).ok_or(())?;
        fields.push(key, value);
    }
    Ok(fields)
}

fn find_bytes(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() || needle.len() > haystack.len() - start {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    let mut offset = start;
    while offset <= last_start {
        let candidate = &haystack[offset..=last_start];
        let relative = candidate.iter().position(|&byte| byte == first)?;
        let index = offset + relative;
        if haystack[index..index + needle.len()] == *needle {
            return Some(index);
        }
        offset = index + 1;
    }
    None
}

fn split_semicolon_params(input: &str) -> Result<Vec<String>, UploadParseError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for character in input.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if in_quotes => {
                current.push(character);
                escaped = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                current.push(character);
            }
            ';' if !in_quotes => {
                parts.push(current.trim().to_owned());
                current.clear();
            }
            other => current.push(other),
        }
    }
    if in_quotes {
        return Err(UploadParseError::BadRequest(
            "malformed header parameter: unclosed quote".to_owned(),
        ));
    }
    if escaped {
        return Err(UploadParseError::BadRequest(
            "malformed header parameter: trailing escape".to_owned(),
        ));
    }
    parts.push(current.trim().to_owned());
    Ok(parts)
}

fn unquote_header_param(raw: &str) -> Result<String, UploadParseError> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(character) = chars.next() {
            match character {
                '\\' => {
                    let next = chars.next().ok_or_else(|| {
                        UploadParseError::BadRequest(
                            "malformed header parameter: trailing escape".to_owned(),
                        )
                    })?;
                    out.push(next);
                }
                '"' => {
                    closed = true;
                    break;
                }
                other => out.push(other),
            }
        }
        if !closed {
            return Err(UploadParseError::BadRequest(
                "malformed header parameter: unclosed quote".to_owned(),
            ));
        }
        let remainder: String = chars.collect();
        if !remainder.trim().is_empty() {
            return Err(UploadParseError::BadRequest(
                "malformed header parameter after closing quote".to_owned(),
            ));
        }
        Ok(out)
    } else {
        if trimmed.contains('"') {
            return Err(UploadParseError::BadRequest(
                "malformed header parameter".to_owned(),
            ));
        }
        Ok(trimmed.to_owned())
    }
}

fn multipart_boundary(content_type: &str) -> Result<String, UploadParseError> {
    let mut parts = split_semicolon_params(content_type)?.into_iter();
    let media_type = parts.next().unwrap_or_default();
    if !media_type
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return Err(UploadParseError::BadRequest(
            "Content-Type must be multipart/form-data".to_owned(),
        ));
    }
    let mut boundary = None;
    for param in parts {
        if param.is_empty() {
            continue;
        }
        let Some((key, raw_value)) = param.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("boundary") {
            boundary = Some(unquote_header_param(raw_value.trim())?);
            break;
        }
    }
    let boundary = boundary.ok_or_else(|| {
        UploadParseError::BadRequest("multipart Content-Type is missing a boundary".to_owned())
    })?;
    if boundary.is_empty()
        || boundary.len() > 200
        || boundary
            .bytes()
            .any(|byte| byte <= 0x20 || byte >= 0x7f || byte == b';' || byte == b'"')
    {
        return Err(UploadParseError::BadRequest(
            "multipart boundary is invalid".to_owned(),
        ));
    }
    Ok(boundary)
}

fn parse_content_disposition(value: &str) -> Result<(String, Option<String>), UploadParseError> {
    let mut parts = split_semicolon_params(value)?.into_iter();
    let disposition = parts.next().unwrap_or_default();
    if !disposition.trim().eq_ignore_ascii_case("form-data") {
        return Err(UploadParseError::BadRequest(
            "unsupported multipart Content-Disposition".to_owned(),
        ));
    }
    let mut name = None;
    let mut filename = None;
    for param in parts {
        if param.is_empty() {
            continue;
        }
        let (key, raw_value) = param.split_once('=').ok_or_else(|| {
            UploadParseError::BadRequest("malformed Content-Disposition parameter".to_owned())
        })?;
        let parsed = unquote_header_param(raw_value.trim())?;
        if key.trim().eq_ignore_ascii_case("name") {
            name = Some(parsed);
        } else if key.trim().eq_ignore_ascii_case("filename") {
            filename = Some(parsed);
        }
    }
    let name = name.ok_or_else(|| {
        UploadParseError::BadRequest("multipart part is missing a form field name".to_owned())
    })?;
    if name.is_empty() {
        return Err(UploadParseError::BadRequest(
            "multipart part has an empty field name".to_owned(),
        ));
    }
    Ok((name, filename))
}

fn parse_part_headers(text: &str) -> Result<String, UploadParseError> {
    let mut disposition = None;
    for line in text.split("\r\n") {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            UploadParseError::BadRequest("malformed multipart part header".to_owned())
        })?;
        let name = name.trim();
        if name.is_empty() {
            return Err(UploadParseError::BadRequest(
                "malformed multipart part header".to_owned(),
            ));
        }
        if name.eq_ignore_ascii_case("content-disposition") {
            if disposition.is_some() {
                return Err(UploadParseError::BadRequest(
                    "duplicate Content-Disposition in multipart part".to_owned(),
                ));
            }
            disposition = Some(value.trim().to_owned());
        }
    }
    disposition.ok_or_else(|| {
        UploadParseError::BadRequest("multipart part is missing Content-Disposition".to_owned())
    })
}

fn parse_multipart_form(
    content_type: Option<&str>,
    body: &[u8],
    max_file_bytes: usize,
) -> Result<MultipartForm, UploadParseError> {
    let content_type = content_type.ok_or_else(|| {
        UploadParseError::BadRequest(
            "missing Content-Type header; expected multipart/form-data".to_owned(),
        )
    })?;
    let boundary = multipart_boundary(content_type)?;
    let delimiter = format!("--{boundary}").into_bytes();
    if !body.starts_with(&delimiter) {
        return Err(UploadParseError::BadRequest(
            "malformed multipart body: missing initial boundary".to_owned(),
        ));
    }
    let closing_needle = format!("\r\n--{boundary}").into_bytes();
    let mut fields = FormFields::default();
    let mut file: Option<UploadedFile> = None;
    let mut pos = delimiter.len();
    let mut part_count = 0usize;

    loop {
        if pos > body.len() {
            return Err(UploadParseError::BadRequest(
                "malformed multipart body".to_owned(),
            ));
        }
        if body[pos..].starts_with(b"--") {
            break;
        }
        if !body[pos..].starts_with(b"\r\n") {
            return Err(UploadParseError::BadRequest(
                "malformed multipart body: expected CRLF after boundary".to_owned(),
            ));
        }
        pos += 2;
        part_count += 1;
        if part_count > MAX_MULTIPART_PARTS {
            return Err(UploadParseError::BadRequest(
                "multipart body has too many parts".to_owned(),
            ));
        }
        let header_end = find_bytes(body, b"\r\n\r\n", pos).ok_or_else(|| {
            UploadParseError::BadRequest(
                "malformed multipart part: missing header terminator".to_owned(),
            )
        })?;
        if header_end - pos > MAX_MULTIPART_HEADER_BYTES {
            return Err(UploadParseError::BadRequest(
                "multipart part headers are too large".to_owned(),
            ));
        }
        let headers_text = std::str::from_utf8(&body[pos..header_end]).map_err(|_| {
            UploadParseError::BadRequest("multipart part headers are not UTF-8".to_owned())
        })?;
        let disposition = parse_part_headers(headers_text)?;
        let (part_name, filename) = parse_content_disposition(&disposition)?;
        let content_start = header_end + 4;
        let boundary_pos = find_bytes(body, &closing_needle, content_start).ok_or_else(|| {
            UploadParseError::BadRequest(
                "malformed multipart body: missing closing boundary".to_owned(),
            )
        })?;
        let content = &body[content_start..boundary_pos];
        if let Some(filename) = filename {
            if part_name != "file" {
                return Err(UploadParseError::BadRequest(format!(
                    "unexpected file field {part_name:?}"
                )));
            }
            if file.is_some() {
                return Err(UploadParseError::BadRequest(
                    "multiple workbook files are not supported".to_owned(),
                ));
            }
            if content.len() > max_file_bytes {
                return Err(UploadParseError::TooLarge(format!(
                    "uploaded workbook exceeds the {} MiB limit",
                    max_file_bytes / (1024 * 1024)
                )));
            }
            file = Some(UploadedFile {
                filename: Some(filename),
                bytes: content.to_vec(),
            });
        } else {
            if content.len() > MAX_MULTIPART_TEXT_FIELD_BYTES {
                return Err(UploadParseError::BadRequest(format!(
                    "multipart field {part_name:?} is too large"
                )));
            }
            let value = std::str::from_utf8(content)
                .map_err(|_| {
                    UploadParseError::BadRequest(format!(
                        "multipart field {part_name:?} is not UTF-8"
                    ))
                })?
                .to_owned();
            fields.push(part_name, value);
        }
        pos = boundary_pos + 2 + delimiter.len();
    }
    Ok(MultipartForm { fields, file })
}

fn validate_upload_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Please choose a workbook file to upload".to_owned());
    }
    if trimmed.len() > 255 {
        return Err("Workbook filename is too long".to_owned());
    }
    if trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed
            .chars()
            .any(|character| character == '\0' || character.is_control())
    {
        return Err(format!("Invalid workbook filename {trimmed:?}"));
    }
    if !trimmed.to_ascii_lowercase().ends_with(".xlsx") {
        return Err(format!(
            "Invalid workbook filename {trimmed:?}: expected a .xlsx file"
        ));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// Structured filter builder helpers
// ---------------------------------------------------------------------------

fn filter_field_options() -> Vec<Sa3FilterFieldOption> {
    vec![
        Sa3FilterFieldOption {
            key: "title",
            label: "title (Title)",
        },
        Sa3FilterFieldOption {
            key: "agenda_desc",
            label: "agenda_desc (Agenda item description)",
        },
        Sa3FilterFieldOption {
            key: "source",
            label: "source (Source)",
        },
        Sa3FilterFieldOption {
            key: "agenda",
            label: "agenda (Agenda item)",
        },
        Sa3FilterFieldOption {
            key: "spec",
            label: "spec (Spec)",
        },
        Sa3FilterFieldOption {
            key: "type",
            label: "type (Type)",
        },
        Sa3FilterFieldOption {
            key: "release",
            label: "release (Release)",
        },
        Sa3FilterFieldOption {
            key: "wi",
            label: "wi (Related WIs)",
        },
        Sa3FilterFieldOption {
            key: "status",
            label: "status (TDoc Status)",
        },
    ]
}

fn field_from_key(key: &str) -> Option<Field> {
    match key {
        "title" => Some(Field::Title),
        "agenda_desc" => Some(Field::AgendaDesc),
        "source" => Some(Field::Source),
        "agenda" => Some(Field::Agenda),
        "spec" => Some(Field::Spec),
        "type" => Some(Field::Type),
        "release" => Some(Field::Release),
        "wi" => Some(Field::Wi),
        "status" => Some(Field::Status),
        _ => None,
    }
}

fn extract_filter_inputs(fields: &FormFields, ctx: &mut WebuiContext) {
    let mode = fields.get("mode").unwrap_or("").trim().to_ascii_lowercase();
    ctx.filter_mode = if mode.is_empty() {
        "auto".to_owned()
    } else {
        mode
    };
    ctx.current_filter = fields.get("filter").unwrap_or("").trim().to_owned();
    ctx.generated_filter_text = None;
    let mut rows = Vec::with_capacity(WEBUI_MAX_FILTER_ROWS);
    for index in 0..WEBUI_MAX_FILTER_ROWS {
        let field = fields
            .get(&format!("field_{index}"))
            .unwrap_or("")
            .trim()
            .to_owned();
        let value = fields
            .get(&format!("value_{index}"))
            .unwrap_or("")
            .trim()
            .to_owned();
        let negate = fields.truthy(&format!("negate_{index}"));
        let op_after = if index + 1 < WEBUI_MAX_FILTER_ROWS {
            let raw = fields
                .get(&format!("op_{index}"))
                .unwrap_or("")
                .trim()
                .to_owned();
            if raw.is_empty() {
                "&".to_owned()
            } else {
                raw
            }
        } else {
            String::new()
        };
        rows.push(FilterRowInput {
            field,
            value,
            negate,
            op_after,
        });
    }
    ctx.filter_rows = rows;
}

fn effective_filter_mode(
    fields: &FormFields,
    rows: &[FilterRowInput],
) -> Result<&'static str, String> {
    let mode = fields.get("mode").unwrap_or("").trim().to_ascii_lowercase();
    match mode.as_str() {
        "" | "auto" => {
            let advanced = fields.get("filter").unwrap_or("").trim();
            if !advanced.is_empty() {
                Ok("advanced")
            } else if rows.iter().any(|row| {
                !row.field.trim().is_empty() || !row.value.trim().is_empty() || row.negate
            }) {
                Ok("structured")
            } else {
                Ok("advanced")
            }
        }
        "structured" => Ok("structured"),
        "advanced" => Ok("advanced"),
        other => Err(format!("Invalid filter mode {other:?}")),
    }
}

fn build_structured_filter(rows: &[FilterRowInput]) -> Result<String, String> {
    let mut operators: Vec<Option<BoolOp>> = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if index + 1 < rows.len() {
            let operator = match row.op_after.trim() {
                "" | "&" => BoolOp::And,
                "|" => BoolOp::Or,
                other => {
                    return Err(format!(
                        "Operator after condition {} must be '&' or '|', got {other:?}",
                        index + 1
                    ))
                }
            };
            operators.push(Some(operator));
        } else {
            operators.push(None);
        }
    }

    let mut builder = FilterBuilder::new();
    let mut any = false;
    for (index, row) in rows.iter().enumerate() {
        let field_key = row.field.trim();
        let value_raw = row.value.trim();
        let present = !field_key.is_empty() || !value_raw.is_empty() || row.negate;
        if !present {
            continue;
        }
        if field_key.is_empty() {
            return Err(format!("Condition {}: select a field", index + 1));
        }
        let field = field_from_key(field_key)
            .ok_or_else(|| format!("Condition {}: unknown field {field_key:?}", index + 1))?;
        let values = parse_filter_keywords(value_raw);
        if values.is_empty() {
            return Err(format!("Condition {}: enter at least one value", index + 1));
        }
        let condition = Condition::new(field, values).with_negated(row.negate);
        if !any {
            builder = builder.and(condition);
            any = true;
        } else {
            let operator = if index > 0 {
                operators[index - 1].unwrap_or(BoolOp::And)
            } else {
                BoolOp::And
            };
            builder = match operator {
                BoolOp::And => builder.and(condition),
                BoolOp::Or => builder.or(condition),
            };
        }
    }
    if !any {
        return Err("Please enter at least one structured filter condition".to_owned());
    }
    Ok(builder.build().to_legacy_text())
}

// ---------------------------------------------------------------------------
// Template display helpers
// ---------------------------------------------------------------------------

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

fn time_parts_utc(timestamp: DateTime<Utc>) -> (String, String) {
    (
        timestamp.to_rfc3339_opts(SecondsFormat::Secs, true),
        timestamp.format("%Y-%m-%d %H:%M").to_string(),
    )
}

fn time_parts_from_iso(raw: &str) -> (String, String) {
    match DateTime::parse_from_rfc3339(raw) {
        Ok(parsed) => (
            raw.to_owned(),
            parsed
                .with_timezone(&Utc)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
        ),
        Err(_) => (raw.to_owned(), raw.to_owned()),
    }
}

fn result_row_models(rows: &[Sa3Tdoc]) -> Vec<Sa3ResultRowModel> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| Sa3ResultRowModel {
            checkbox_id: format!("tdoc-select-{index}"),
            tdoc: row.tdoc.clone(),
            has_tdoc: !row.tdoc.trim().is_empty(),
            agenda_item: row.agenda_item.clone(),
            spec: row.spec.clone(),
            title: row.title.clone(),
            source: row.source.clone(),
            doc_type: row.doc_type.clone(),
            release: row.release.clone(),
            tdoc_status: row.tdoc_status.clone(),
        })
        .collect()
}

fn download_summary_model(summary: DownloadSummary) -> Sa3DownloadSummaryModel {
    let items = summary
        .items
        .iter()
        .map(|item| {
            let (status, status_class) = match item.status {
                glue_sa3::downloads::DownloadItemStatus::Downloaded => ("downloaded", "pill-ok"),
                glue_sa3::downloads::DownloadItemStatus::Skipped => ("skipped", "pill-ok"),
                glue_sa3::downloads::DownloadItemStatus::Missing => ("missing", "pill-warn"),
                glue_sa3::downloads::DownloadItemStatus::Failed => ("failed", "pill-danger"),
            };
            let filename = item
                .local_path
                .as_ref()
                .and_then(|path| path.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_owned();
            let error = item
                .error
                .as_deref()
                .map(bounded_message)
                .unwrap_or_default();
            Sa3DownloadItemRowModel {
                tdoc: item.tdoc.clone(),
                status: status.to_owned(),
                status_class,
                has_filename: !filename.is_empty(),
                filename,
                has_bytes: item.bytes.is_some(),
                bytes: item
                    .bytes
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
                has_error: !error.is_empty(),
                error,
            }
        })
        .collect::<Vec<_>>();
    let has_items = !items.is_empty();
    Sa3DownloadSummaryModel {
        total: summary.total,
        downloaded: summary.downloaded,
        skipped: summary.skipped,
        missing: summary.missing,
        failed: summary.failed,
        items,
        has_items,
    }
}

fn collect_status_data(
    runtime: &Sa3Runtime,
    now: DateTime<Utc>,
    selected_meeting: Option<&str>,
) -> StatusData {
    let typed = runtime.typed_status(Some(now));
    let mut notes = Vec::new();

    let manifests = scan_manifests(runtime.paths());
    let mut cached_indexes = Vec::with_capacity(manifests.len());
    for manifest in &manifests {
        let row_count = match runtime.load_cached_index(&manifest.meeting) {
            Ok(outcome) => outcome.index.rows.len().to_string(),
            Err(error) => {
                notes.push(format!(
                    "Cached index {} unreadable: {}",
                    manifest.meeting,
                    bounded_error(&error)
                ));
                "unavailable".to_owned()
            }
        };
        let (updated_at, updated_at_display) = time_parts_utc(manifest.updated_at);
        let source = match manifest.source {
            IndexSource::Remote => "remote",
            IndexSource::Manual => "manual",
            IndexSource::Fallback => "fallback",
        };
        cached_indexes.push(Sa3CachedIndexRowModel {
            meeting: manifest.meeting.clone(),
            source: source.to_owned(),
            updated_at,
            updated_at_display,
            row_count,
            size_bytes: manifest.size_bytes,
            has_original_filename: manifest
                .original_filename
                .as_deref()
                .is_some_and(|value| !value.is_empty()),
            original_filename: manifest.original_filename.clone().unwrap_or_default(),
            selected: selected_meeting == Some(manifest.meeting.as_str()),
        });
    }

    let operations = match runtime.list_operations(WEBUI_OPERATIONS_LIMIT) {
        Ok(operations) => operations
            .into_iter()
            .map(|operation| {
                let (created_at, created_at_display) = time_parts_utc(operation.created_at);
                Sa3OperationRowModel {
                    id: operation.id,
                    kind: operation.kind,
                    resource: operation.resource.unwrap_or_default(),
                    status: operation.status.as_str().to_owned(),
                    created_at,
                    created_at_display,
                    has_error: operation.error.is_some(),
                    error: operation.error.unwrap_or_default(),
                }
            })
            .collect(),
        Err(error) => {
            notes.push(format!("Operations unavailable: {}", bounded_error(&error)));
            Vec::new()
        }
    };

    let events = match runtime.control_store().event_log() {
        Ok(log) => match log.latest(WEBUI_EVENTS_LIMIT) {
            Ok(events) => events
                .into_iter()
                .map(|event| {
                    let (created_at, created_at_display) = time_parts_utc(event.created_at);
                    let severity_class = match event.severity {
                        glue_core::events::Severity::Info => "pill-info",
                        glue_core::events::Severity::Warning => "pill-warn",
                        glue_core::events::Severity::Error => "pill-danger",
                    };
                    Sa3EventRowModel {
                        id: event.id,
                        kind: event.kind,
                        severity: event.severity.as_str().to_owned(),
                        severity_class,
                        key: event.key.unwrap_or_default(),
                        operation_id: event
                            .operation_id
                            .map(|id| id.to_string())
                            .unwrap_or_default(),
                        created_at,
                        created_at_display,
                    }
                })
                .collect(),
            Err(error) => {
                notes.push(format!(
                    "Events unavailable: {}",
                    bounded_message(&error.to_string())
                ));
                Vec::new()
            }
        },
        Err(error) => {
            notes.push(format!(
                "Events unavailable: {}",
                bounded_message(&error.to_string())
            ));
            Vec::new()
        }
    };

    let counts = &typed.data.counts;
    let count = |key: &str| counts.get(key).copied().unwrap_or(0);
    let (status_updated_at, status_updated_at_display, has_status_updated_at) =
        match typed.data.updated_at.as_deref() {
            Some(raw) => {
                let (timestamp, display) = time_parts_from_iso(raw);
                (timestamp, display, true)
            }
            None => (String::new(), String::new(), false),
        };

    StatusData {
        health_ok: typed.health.ok,
        health_label: if typed.health.ok {
            "healthy".to_owned()
        } else {
            "degraded".to_owned()
        },
        health_detail: typed.health.detail,
        degraded_reasons: typed.health.degraded_reasons,
        status_updated_at,
        status_updated_at_display,
        has_status_updated_at,
        status_index_count: count("indexes"),
        status_manifest_count: count("manifests"),
        status_operation_count: count("operations"),
        status_event_count: count("events"),
        status_notes: notes,
        cached_indexes,
        operations,
        events,
    }
}

fn encode_table_href(filename: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut href = String::from("/webui/tables/");
    for (segment_index, segment) in filename.split('/').enumerate() {
        if segment_index > 0 {
            href.push('/');
        }
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                href.push(char::from(byte));
            } else {
                href.push('%');
                href.push(char::from(HEX[usize::from(byte >> 4)]));
                href.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    href
}

// ---------------------------------------------------------------------------
// Web UI actions
// ---------------------------------------------------------------------------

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

async fn webui_apply_filter(runtime: &Sa3Runtime, fields: &FormFields, ctx: &mut WebuiContext) {
    extract_filter_inputs(fields, ctx);
    let meeting_raw = fields.get("meeting").unwrap_or("").trim().to_owned();
    let current_meeting = runtime
        .selected_meeting()
        .map(|selected| selected.meeting.name);
    if !meeting_raw.is_empty() && current_meeting.as_deref() != Some(meeting_raw.as_str()) {
        webui_select_meeting(runtime, &meeting_raw, ctx).await;
        if ctx.error.is_some() {
            return;
        }
    }

    let effective_mode = match effective_filter_mode(fields, &ctx.filter_rows) {
        Ok(mode) => mode,
        Err(message) => {
            ctx.filtered_count = None;
            ctx.result_table = None;
            ctx.result_rows.clear();
            ctx.error = Some(format!("Filter error: {message}"));
            ctx.success = None;
            return;
        }
    };
    let filter_text = match effective_mode {
        "structured" => match build_structured_filter(&ctx.filter_rows) {
            Ok(text) => {
                ctx.generated_filter_text = Some(text.clone());
                ctx.current_filter = text.clone();
                text
            }
            Err(message) => {
                ctx.filtered_count = None;
                ctx.result_table = None;
                ctx.result_rows.clear();
                ctx.error = Some(format!("Filter error: {message}"));
                ctx.success = None;
                return;
            }
        },
        _ => {
            let text = fields.get("filter").unwrap_or("").trim().to_owned();
            ctx.current_filter = text.clone();
            ctx.generated_filter_text = if text.is_empty() {
                None
            } else {
                Some(text.clone())
            };
            if text.is_empty() {
                ctx.filtered_count = None;
                ctx.result_table = None;
                ctx.result_rows.clear();
                ctx.error = Some("Please enter a filter expression".to_owned());
                ctx.success = None;
                return;
            }
            text
        }
    };

    let runtime_task = runtime.clone();
    let filter_task = filter_text.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<FilteredTableOutcome, Sa3OpsError> {
            let filtered = runtime_task.filter_rows(None, &filter_task)?;
            let count = filtered.rows.len();
            if count == 0 {
                return Ok(FilteredTableOutcome::default());
            }
            let request = TableRequest {
                filter: Some(filter_task),
                selection: TableSelection::All,
                title: Some("Filtered Contributions".to_owned()),
                ..TableRequest::default()
            };
            let generated_at = now_fixed_offset();
            let table = runtime_task.build_table(&request, generated_at)?;
            let markdown = table.render_markdown();
            Ok(FilteredTableOutcome {
                count: table.total_contributions,
                rows: table.rows,
                markdown: Some(markdown),
            })
        })
        .await;
    match result {
        Ok(Ok(outcome)) => {
            ctx.filtered_count = Some(outcome.count);
            ctx.result_rows = outcome.rows;
            ctx.result_table = outcome.markdown;
            if ctx.result_table.is_some() {
                ctx.success = Some(format!("Filter applied: {} documents found", outcome.count));
                ctx.error = None;
            } else {
                ctx.error = Some("No documents match the filter criteria".to_owned());
                ctx.success = None;
            }
        }
        Ok(Err(error)) => {
            ctx.filtered_count = None;
            ctx.result_rows.clear();
            ctx.result_table = None;
            ctx.error = Some(format!("Filter error: {}", bounded_error(&error)));
            ctx.success = None;
        }
        Err(error) => {
            ctx.filtered_count = None;
            ctx.result_rows.clear();
            ctx.result_table = None;
            ctx.error = Some(format!(
                "Filter error: {}",
                bounded_message(&format!("SA3 task failed: {error}"))
            ));
            ctx.success = None;
        }
    }
}

async fn webui_table_action(
    runtime: &Sa3Runtime,
    action: &str,
    fields: &FormFields,
    ctx: &mut WebuiContext,
) {
    ctx.table_form = TableFormInput {
        selection: fields
            .get("table_selection")
            .unwrap_or("all")
            .trim()
            .to_ascii_lowercase(),
        company: fields.get("table_company").unwrap_or("").trim().to_owned(),
        title: fields.get("table_title").unwrap_or("").trim().to_owned(),
        group_by: fields.get("table_group_by").unwrap_or("").trim().to_owned(),
        sort_column: fields
            .get("table_sort_column")
            .unwrap_or("")
            .trim()
            .to_owned(),
        sort_dir: {
            let raw = fields
                .get("table_sort_dir")
                .unwrap_or("asc")
                .trim()
                .to_ascii_lowercase();
            if raw.is_empty() {
                "asc".to_owned()
            } else {
                raw
            }
        },
    };
    if let Some(filter) = fields.get("filter") {
        let trimmed = filter.trim().to_owned();
        ctx.current_filter = trimmed.clone();
        ctx.generated_filter_text = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
    }
    let meeting_raw = fields.get("meeting").unwrap_or("").trim().to_owned();
    let current_meeting = runtime
        .selected_meeting()
        .map(|selected| selected.meeting.name);
    if !meeting_raw.is_empty() && current_meeting.as_deref() != Some(meeting_raw.as_str()) {
        webui_select_meeting(runtime, &meeting_raw, ctx).await;
        if ctx.error.is_some() {
            return;
        }
    }
    let Some(selected_meeting) = runtime
        .selected_meeting()
        .map(|selected| selected.meeting.name)
    else {
        ctx.error = Some("Table error: Please select a meeting before creating a table".to_owned());
        ctx.success = None;
        ctx.table_preview = None;
        ctx.saved_table = None;
        return;
    };
    let selection = match ctx.table_form.selection.as_str() {
        "" | "all" => TableSelection::All,
        "own" => TableSelection::Own,
        "others" => TableSelection::Others,
        "company" => {
            let company = ctx.table_form.company.trim().to_owned();
            if company.is_empty() {
                ctx.error = Some(
                    "Table error: Please enter a company name for the company selection".to_owned(),
                );
                ctx.success = None;
                ctx.table_preview = None;
                ctx.saved_table = None;
                return;
            }
            TableSelection::Company(company)
        }
        other => {
            ctx.error = Some(format!("Table error: Invalid table selection {other:?}"));
            ctx.success = None;
            ctx.table_preview = None;
            ctx.saved_table = None;
            return;
        }
    };
    if !matches!(ctx.table_form.sort_dir.as_str(), "asc" | "desc") {
        ctx.error = Some(format!(
            "Table error: Invalid sort direction {:?}",
            ctx.table_form.sort_dir
        ));
        ctx.success = None;
        ctx.table_preview = None;
        ctx.saved_table = None;
        return;
    }
    let sort = if ctx.table_form.sort_column.trim().is_empty() {
        None
    } else {
        Some(vec![SortColumn {
            column: ctx.table_form.sort_column.clone(),
            descending: ctx.table_form.sort_dir == "desc",
        }])
    };
    let group_by = if ctx.table_form.group_by.trim().is_empty() {
        None
    } else {
        Some(ctx.table_form.group_by.clone())
    };
    let title = if ctx.table_form.title.trim().is_empty() {
        None
    } else {
        Some(ctx.table_form.title.clone())
    };
    let filter = if ctx.current_filter.trim().is_empty() {
        None
    } else {
        Some(ctx.current_filter.trim().to_owned())
    };
    let my_company = match &selection {
        TableSelection::Own | TableSelection::Others => {
            let company = ctx.table_form.company.trim();
            if company.is_empty() {
                None
            } else {
                Some(company.to_owned())
            }
        }
        _ => None,
    };
    let context = if filter.is_some() {
        Some(TableContext::Filtered)
    } else {
        Some(TableContext::AllDocuments)
    };
    let request = TableRequest {
        meeting: Some(selected_meeting),
        filter,
        selection,
        title,
        context,
        sort,
        group_by,
        my_company,
        filename: None,
    };
    let generated_at = now_fixed_offset();
    let now = crate::hub::now_utc();
    let runtime_task = runtime.clone();
    let request_task = request.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(String, usize), Sa3OpsError> {
        let table = runtime_task.build_table(&request_task, generated_at)?;
        let markdown = table.render_markdown();
        Ok((markdown, table.total_contributions))
    })
    .await;
    let (markdown, count) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            ctx.error = Some(format!("Table error: {}", bounded_error(&error)));
            ctx.success = None;
            ctx.table_preview = None;
            ctx.saved_table = None;
            return;
        }
        Err(error) => {
            ctx.error = Some(format!(
                "Table error: {}",
                bounded_message(&format!("SA3 task failed: {error}"))
            ));
            ctx.success = None;
            ctx.table_preview = None;
            ctx.saved_table = None;
            return;
        }
    };
    ctx.table_preview = Some(markdown);
    if action == "save_table" {
        let runtime_task = runtime.clone();
        let request_task = request;
        let saved = tokio::task::spawn_blocking(move || {
            runtime_task.save_table(&request_task, generated_at, now)
        })
        .await;
        match saved {
            Ok(Ok(outcome)) => {
                let filename = outcome.outcome.filename;
                let href = encode_table_href(&filename);
                ctx.saved_table = Some(SavedTableDisplay {
                    filename: filename.clone(),
                    href,
                    title: outcome.outcome.title,
                    count: outcome.outcome.total_contributions,
                });
                ctx.success = Some(format!(
                    "Table saved: {filename} ({} contributions)",
                    outcome.outcome.total_contributions
                ));
                ctx.error = None;
            }
            Ok(Err(error)) => {
                ctx.error = Some(format!("Table error: {}", bounded_error(&error)));
                ctx.success = None;
                ctx.saved_table = None;
            }
            Err(error) => {
                ctx.error = Some(format!(
                    "Table error: {}",
                    bounded_message(&format!("SA3 task failed: {error}"))
                ));
                ctx.success = None;
                ctx.saved_table = None;
            }
        }
    } else {
        ctx.saved_table = None;
        ctx.success = Some(format!("Table preview generated: {count} contributions"));
        ctx.error = None;
    }
}

async fn webui_download_selected(
    runtime: &Sa3Runtime,
    fields: &FormFields,
    ctx: &mut WebuiContext,
) {
    if let Some(filter) = fields.get("filter") {
        let trimmed = filter.trim().to_owned();
        ctx.current_filter = trimmed.clone();
        ctx.generated_filter_text = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
    }
    let meeting_raw = fields.get("meeting").unwrap_or("").trim().to_owned();
    let current_meeting = runtime
        .selected_meeting()
        .map(|selected| selected.meeting.name);
    if !meeting_raw.is_empty() && current_meeting.as_deref() != Some(meeting_raw.as_str()) {
        webui_select_meeting(runtime, &meeting_raw, ctx).await;
        if ctx.error.is_some() {
            return;
        }
    }
    let Some(selected_meeting) = runtime
        .selected_meeting()
        .map(|selected| selected.meeting.name)
    else {
        ctx.error =
            Some("Download error: Please select a meeting before downloading documents".to_owned());
        ctx.success = None;
        ctx.download_summary = None;
        return;
    };
    let selected_tdocs = fields
        .get_all("tdoc")
        .into_iter()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if selected_tdocs.is_empty() {
        ctx.error =
            Some("Download error: Please select at least one document to download".to_owned());
        ctx.success = None;
        ctx.download_summary = None;
        return;
    }
    let Some(index) = runtime.selected_index() else {
        ctx.error = Some("Download error: No selected meeting index is available".to_owned());
        ctx.success = None;
        ctx.download_summary = None;
        return;
    };
    let mut docs = Vec::with_capacity(selected_tdocs.len());
    for tdoc in selected_tdocs {
        match index.rows.iter().find(|row| row.tdoc.trim() == tdoc) {
            Some(row) => docs.push(row.clone()),
            None => {
                ctx.error = Some(format!(
                    "Download error: TDoc {tdoc:?} is not in the current meeting index"
                ));
                ctx.success = None;
                ctx.download_summary = None;
                return;
            }
        }
    }
    let force = fields.truthy("force");
    let skip_unchanged = match fields.get("skip_unchanged").map(str::trim) {
        None | Some("") => true,
        Some(raw)
            if matches!(
                raw.to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            ) =>
        {
            true
        }
        Some(raw)
            if matches!(
                raw.to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            ) =>
        {
            false
        }
        Some(raw) => {
            ctx.error = Some(format!(
                "Download error: invalid skip_unchanged value {raw:?}"
            ));
            ctx.success = None;
            ctx.download_summary = None;
            return;
        }
    };
    let request = DocumentDownloadRequest {
        meeting: Some(selected_meeting),
        docs: Some(docs),
        filter: None,
        force,
        skip_unchanged,
        max_bytes: None,
    };
    let runtime_task = runtime.clone();
    let result =
        tokio::task::spawn_blocking(move || runtime_task.download_documents(&request)).await;
    match result {
        Ok(Ok(outcome)) => {
            let summary = outcome.outcome;
            ctx.success = Some(format!(
                "Download complete: {} downloaded, {} skipped, {} missing, {} failed",
                summary.downloaded, summary.skipped, summary.missing, summary.failed
            ));
            ctx.download_summary = Some(summary);
            ctx.error = None;
        }
        Ok(Err(error)) => {
            ctx.error = Some(format!("Download error: {}", bounded_error(&error)));
            ctx.success = None;
            ctx.download_summary = None;
        }
        Err(error) => {
            ctx.error = Some(format!(
                "Download error: {}",
                bounded_message(&format!("SA3 task failed: {error}"))
            ));
            ctx.success = None;
            ctx.download_summary = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Web UI rendering and routes
// ---------------------------------------------------------------------------

async fn render_sa3_webui(
    state: &AppState,
    headers: &HeaderMap,
    next_path: &str,
    mut ctx: WebuiContext,
    status: StatusCode,
) -> Response {
    let runtime = state.sa3_runtime().cloned();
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
    let selected_index_source = selected_state
        .as_ref()
        .map(|selected| match selected.manifest.source {
            IndexSource::Remote => "remote",
            IndexSource::Manual => "manual",
            IndexSource::Fallback => "fallback",
        })
        .unwrap_or("")
        .to_owned();
    let selected_index_filename = selected_state
        .as_ref()
        .map(|selected| selected.selection.index_filename.clone())
        .unwrap_or_default();
    let selected_warnings = selected_state
        .as_ref()
        .map(|selected| selected.warnings.clone())
        .unwrap_or_default();
    let has_selected_index_details = selected_state.is_some();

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

    let filter_row_count = ctx.filter_rows.len();
    let filter_rows = ctx
        .filter_rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let op_or = row.op_after == "|";
            Sa3FilterRowModel {
                number: index + 1,
                field_id: format!("field_{index}"),
                field_name: format!("field_{index}"),
                value_id: format!("value_{index}"),
                value_name: format!("value_{index}"),
                negate_id: format!("negate_{index}"),
                negate_name: format!("negate_{index}"),
                op_id: format!("op_{index}"),
                op_name: format!("op_{index}"),
                show_op: index + 1 < filter_row_count,
                selected_field: row.field.clone(),
                value: row.value.clone(),
                negate: row.negate,
                op_and: !op_or,
                op_or,
            }
        })
        .collect::<Vec<_>>();
    let (filter_mode_auto, filter_mode_structured, filter_mode_advanced) =
        match ctx.filter_mode.as_str() {
            "structured" => (false, true, false),
            "advanced" => (false, false, true),
            _ => (true, false, false),
        };
    let generated_filter_text = ctx.generated_filter_text.clone().unwrap_or_default();
    let has_generated_filter_text = !generated_filter_text.is_empty();

    let filtered_count = ctx.filtered_count.unwrap_or(0);
    let has_filtered_count = ctx.filtered_count.is_some();
    let result_table = ctx.result_table.unwrap_or_default();
    let has_result_table = !result_table.is_empty();
    let result_rows = result_row_models(&ctx.result_rows);
    let has_result_rows = !result_rows.is_empty();
    let (download_summary, has_download_summary) = match ctx.download_summary {
        Some(summary) => (download_summary_model(summary), true),
        None => (Sa3DownloadSummaryModel::default(), false),
    };

    let my_company = runtime
        .as_ref()
        .map(|runtime| runtime.settings().my_company.clone())
        .unwrap_or_else(|| glue_sa3::DEFAULT_MY_COMPANY.to_owned());
    let table_columns = CONTRIBUTION_COLUMNS
        .iter()
        .map(|column| Sa3TableColumnOption {
            name: (*column).to_owned(),
            group_selected: ctx.table_form.group_by == *column,
            sort_selected: ctx.table_form.sort_column == *column,
        })
        .collect::<Vec<_>>();
    let selection = ctx.table_form.selection.as_str();
    let table_form = Sa3TableFormModel {
        selection: ctx.table_form.selection.clone(),
        company: ctx.table_form.company.clone(),
        title: ctx.table_form.title.clone(),
        group_by: ctx.table_form.group_by.clone(),
        sort_column: ctx.table_form.sort_column.clone(),
        sort_dir: ctx.table_form.sort_dir.clone(),
        selection_all: matches!(selection, "" | "all"),
        selection_own: selection == "own",
        selection_others: selection == "others",
        selection_company: selection == "company",
        sort_asc: ctx.table_form.sort_dir != "desc",
        sort_desc: ctx.table_form.sort_dir == "desc",
    };
    let table_preview = ctx.table_preview.unwrap_or_default();
    let has_table_preview = !table_preview.is_empty();
    let (has_saved_table, saved_table) = match ctx.saved_table {
        Some(saved) => (
            true,
            Sa3SavedTableModel {
                filename: saved.filename,
                href: saved.href,
                title: saved.title,
                count: saved.count,
            },
        ),
        None => (false, Sa3SavedTableModel::default()),
    };

    let now = crate::hub::now_utc();
    let status_data = runtime
        .as_ref()
        .map(|runtime| {
            collect_status_data(runtime, now, selected_meeting_option(&selected_meeting))
        })
        .unwrap_or_else(|| StatusData {
            health_label: "degraded".to_owned(),
            health_detail: "SA3 runtime is not available".to_owned(),
            ..StatusData::default()
        });

    let error = ctx.error.unwrap_or_default();
    let has_error = !error.is_empty();
    let success = ctx.success.unwrap_or_default();
    let has_success = !success.is_empty();
    let (index_updated_at, index_updated_at_display, has_index_updated_at) = match index_updated_at
    {
        Some(timestamp) => {
            let (timestamp, display) = time_parts_utc(timestamp);
            (timestamp, display, true)
        }
        None => (String::new(), String::new(), false),
    };

    let session = auth::session_for_request(state, headers);
    let shell = PageShell::new(state, session.as_ref(), "home", next_path);
    let template = Sa3WebTemplate {
        shell,
        meetings,
        has_meetings,
        has_selected_meeting,
        selected_meeting,
        total_docs,
        has_selected_index_details,
        selected_index_source,
        selected_index_filename,
        has_selected_warnings: !selected_warnings.is_empty(),
        selected_warnings,
        has_filter_options_text,
        filter_options_text,
        current_filter: ctx.current_filter,
        has_generated_filter_text,
        generated_filter_text,
        filter_field_options: filter_field_options(),
        filter_rows,
        filter_mode_auto,
        filter_mode_structured,
        filter_mode_advanced,
        has_filtered_count,
        filtered_count,
        has_result_table,
        result_table,
        has_result_rows,
        result_rows,
        has_download_summary,
        download_summary,
        my_company,
        table_columns,
        table_form,
        has_table_preview,
        table_preview,
        has_saved_table,
        saved_table,
        health_ok: status_data.health_ok,
        health_label: status_data.health_label,
        health_detail: status_data.health_detail,
        has_degraded_reasons: !status_data.degraded_reasons.is_empty(),
        degraded_reasons: status_data.degraded_reasons,
        has_status_updated_at: status_data.has_status_updated_at,
        status_updated_at: status_data.status_updated_at,
        status_updated_at_display: status_data.status_updated_at_display,
        status_index_count: status_data.status_index_count,
        status_manifest_count: status_data.status_manifest_count,
        status_operation_count: status_data.status_operation_count,
        status_event_count: status_data.status_event_count,
        has_status_notes: !status_data.status_notes.is_empty(),
        status_notes: status_data.status_notes,
        has_cached_indexes: !status_data.cached_indexes.is_empty(),
        cached_indexes: status_data.cached_indexes,
        has_operations: !status_data.operations.is_empty(),
        operations: status_data.operations,
        has_events: !status_data.events.is_empty(),
        events: status_data.events,
        has_error,
        error,
        has_success,
        success,
        has_index_updated_at,
        index_updated_at,
        index_updated_at_display,
    };
    render_response(&template, status)
}

fn selected_meeting_option(selected_meeting: &str) -> Option<&str> {
    if selected_meeting.is_empty() {
        None
    } else {
        Some(selected_meeting)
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
        let fields = match parse_urlencoded_fields(&body) {
            Ok(fields) => fields,
            Err(_) => return (StatusCode::BAD_REQUEST, "invalid web UI form").into_response(),
        };
        if let Err(response) = auth::require_csrf(&state, &headers, fields.get("_csrf")) {
            return response;
        }
        if let Some(runtime) = runtime.as_ref() {
            let action = fields.get("action").map(str::trim).unwrap_or("");
            match action {
                "select_meeting" => {
                    webui_select_meeting(runtime, fields.get("meeting").unwrap_or(""), &mut ctx)
                        .await;
                }
                "apply_filter" => {
                    webui_apply_filter(runtime, &fields, &mut ctx).await;
                }
                "build_table" | "save_table" => {
                    webui_table_action(runtime, action, &fields, &mut ctx).await;
                }
                "download_selected" => {
                    webui_download_selected(runtime, &fields, &mut ctx).await;
                }
                "upload_index" => {
                    ctx.error = Some(
                        "Upload error: manual upload requires a multipart/form-data form"
                            .to_owned(),
                    );
                }
                _ => {}
            }
        }
    }

    let next_path = if uri.path() == "/" { "/" } else { "/webui" };
    render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::OK).await
}

async fn sa3_webui_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let next_path = if uri.path() == "/" { "/" } else { "/webui" };
    let mut ctx = WebuiContext::default();
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let body = match body {
        Ok(body) => body,
        Err(_) => {
            ctx.error = Some(format!(
                "Upload error: request body exceeds the {} MiB upload limit",
                MAX_SA3_UPLOAD_BYTES / (1024 * 1024)
            ));
            return render_sa3_webui(
                &state,
                &headers,
                next_path,
                ctx,
                StatusCode::PAYLOAD_TOO_LARGE,
            )
            .await;
        }
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let multipart = match parse_multipart_form(content_type, body.as_ref(), MAX_SA3_UPLOAD_BYTES) {
        Ok(form) => form,
        Err(error) => {
            let status = error.status();
            ctx.error = Some(format!("Upload error: {error}"));
            return render_sa3_webui(&state, &headers, next_path, ctx, status).await;
        }
    };
    let MultipartForm { fields, file } = multipart;
    if let Err(response) = auth::require_csrf(&state, &headers, fields.get("_csrf")) {
        return response;
    }
    if let Some(action) = fields
        .get("action")
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if action != "upload_index" {
            ctx.error = Some(format!("Upload error: invalid upload action {action:?}"));
            return render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::BAD_REQUEST)
                .await;
        }
    }
    let Some(runtime) = state.sa3_runtime().cloned() else {
        ctx.error = Some("Upload error: SA3 runtime is not available".to_owned());
        return render_sa3_webui(
            &state,
            &headers,
            next_path,
            ctx,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await;
    };
    let meeting_raw = fields.get("meeting").unwrap_or("").trim().to_owned();
    let meeting = if meeting_raw.is_empty() {
        match runtime
            .selected_meeting()
            .map(|selected| selected.meeting.name)
        {
            Some(selected) => selected,
            None => {
                ctx.error = Some("Upload error: Please select a meeting for the upload".to_owned());
                return render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::BAD_REQUEST)
                    .await;
            }
        }
    } else {
        match normalize_meeting_identifier(&meeting_raw) {
            Ok(normalized) => normalized,
            Err(_) => {
                ctx.error = Some(format!(
                    "Upload error: invalid meeting identifier {meeting_raw:?}"
                ));
                return render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::BAD_REQUEST)
                    .await;
            }
        }
    };
    let Some(file) = file else {
        ctx.error = Some("Upload error: Please choose a workbook file to upload".to_owned());
        return render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::BAD_REQUEST).await;
    };
    let filename = match validate_upload_filename(file.filename.as_deref().unwrap_or("")) {
        Ok(filename) => filename,
        Err(message) => {
            ctx.error = Some(format!("Upload error: {message}"));
            return render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::BAD_REQUEST)
                .await;
        }
    };
    if file.bytes.is_empty() {
        ctx.error = Some("Upload error: uploaded workbook is empty".to_owned());
        return render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::BAD_REQUEST).await;
    }
    let bytes = file.bytes;
    let now = crate::hub::now_utc();
    let task_runtime = runtime.clone();
    let task_meeting = meeting.clone();
    let task_filename = filename.clone();
    let result = tokio::task::spawn_blocking(move || {
        task_runtime.save_manual_upload(&task_meeting, &bytes, Some(&task_filename), now)
    })
    .await;
    match result {
        Ok(Ok(outcome)) => {
            ctx.success = Some(format!(
                "Uploaded workbook {filename} for meeting {meeting}: {} documents loaded (manual index)",
                outcome.outcome.row_count
            ));
            ctx.error = None;
        }
        Ok(Err(error)) => {
            ctx.error = Some(format!("Upload failed: {}", bounded_error(&error)));
            ctx.success = None;
        }
        Err(error) => {
            ctx.error = Some(format!(
                "Upload failed: {}",
                bounded_message(&format!("SA3 task failed: {error}"))
            ));
            ctx.success = None;
        }
    }
    render_sa3_webui(&state, &headers, next_path, ctx, StatusCode::OK).await
}

fn plain_error(status: StatusCode, message: &'static str) -> Response {
    (status, message).into_response()
}

async fn sa3_webui_table_download(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let Some(runtime) = state.sa3_runtime().cloned() else {
        return plain_error(StatusCode::NOT_FOUND, "table not found");
    };
    let Some(encoded) = uri.path().strip_prefix("/webui/tables/") else {
        return plain_error(StatusCode::NOT_FOUND, "table not found");
    };
    let Some(decoded) = percent_decode(encoded, false) else {
        return plain_error(StatusCode::BAD_REQUEST, "invalid table path");
    };
    if decoded.is_empty()
        || decoded.contains('\0')
        || decoded.contains('\\')
        || decoded.chars().any(char::is_control)
    {
        return plain_error(StatusCode::BAD_REQUEST, "invalid table path");
    }
    let relative = Path::new(&decoded);
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return plain_error(StatusCode::BAD_REQUEST, "invalid table path"),
        }
    }
    if parts.is_empty() {
        return plain_error(StatusCode::BAD_REQUEST, "invalid table path");
    }
    let root = runtime.downloads_dir();
    let canonical_root = match fs::canonicalize(root) {
        Ok(path) if path.is_dir() => path,
        _ => return plain_error(StatusCode::NOT_FOUND, "table not found"),
    };
    let mut current = root.to_path_buf();
    let last_index = parts.len() - 1;
    for (index, part) in parts.iter().copied().enumerate() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return plain_error(StatusCode::BAD_REQUEST, "invalid table path");
            }
            Ok(metadata) if index == last_index && !metadata.is_file() => {
                return plain_error(StatusCode::NOT_FOUND, "table not found");
            }
            Ok(metadata) if index < last_index && !metadata.is_dir() => {
                return plain_error(StatusCode::NOT_FOUND, "table not found");
            }
            Ok(_) => {}
            Err(_) => return plain_error(StatusCode::NOT_FOUND, "table not found"),
        }
    }
    let canonical_target = match fs::canonicalize(&current) {
        Ok(path) => path,
        Err(_) => return plain_error(StatusCode::NOT_FOUND, "table not found"),
    };
    if glue_core::paths::ensure_under(&canonical_root, &canonical_target).is_err() {
        return plain_error(StatusCode::BAD_REQUEST, "invalid table path");
    }
    let content = match read_to_string_limited(&canonical_target, MAX_TABLE_DOWNLOAD_BYTES) {
        Ok(content) => content,
        Err(FsError::TooLarge { .. }) => {
            return plain_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "table file exceeds the download limit",
            )
        }
        Err(FsError::InvalidUtf8 { .. }) => {
            return plain_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "table file is not valid UTF-8",
            )
        }
        Err(_) => return plain_error(StatusCode::NOT_FOUND, "table not found"),
    };
    let mut response = Response::new(axum::body::Body::from(content.into_bytes()));
    *response.status_mut() = StatusCode::OK;
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    if let Some(filename) = canonical_target
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            name.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
    {
        if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
            response_headers.insert(header::CONTENT_DISPOSITION, value);
        }
    }
    response
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Public SA3 legacy routes; `/healthz`, auth and shared static assets are
/// mounted by the role router.
pub(crate) fn sa3_routes() -> Router<AppState> {
    let upload = Router::new()
        .route("/webui/upload", post(sa3_webui_upload))
        .layer(DefaultBodyLimit::max(MAX_SA3_UPLOAD_BODY_BYTES));
    Router::new()
        .route("/health", get(sa3_health))
        .route("/api/status", get(sa3_api_status))
        .route("/meetings", get(sa3_meetings))
        .route("/filter_options", get(sa3_filter_options))
        .route("/table", post(sa3_table))
        .route("/webui", get(sa3_webui).post(sa3_webui))
        .route("/", get(sa3_webui).post(sa3_webui))
        .route("/webui/tables/{*path}", get(sa3_webui_table_download))
        .merge(upload)
}
