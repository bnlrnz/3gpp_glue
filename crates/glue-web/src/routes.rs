//! Role router composition, public/internal APIs and Hub overview/activity
//! pages.
//!
//! Every role mounts the shared `/internal/v1/...` manifest routes and its own
//! event log endpoint on the internal router only. Hub-only internal routes
//! and public Hub APIs are mounted only for `Role::Hub`; public paths are never
//! mounted on the internal router and `/internal/v1/...` is never mounted on a
//! public router.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::Role;
use glue_core::events::{Event, EventLog};
use glue_core::ops::Operation;
use glue_core::task::{SubmitOutcome, DEFAULT_DB_FILENAME};
use glue_meetings::supervisor::runtime::SupervisorRuntime;
use glue_scas::{ScasCounts, StatusSnapshot};
use glue_specs::{
    CatalogStatus, DocumentsInput, FetchFlagOverrides, FetchStatus, IndexStatus, SpecEntry,
    SpecsOpsError, SpecsRuntime,
};
use glue_stats::StatsRuntime;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Map, Value};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::io::ReaderStream;

use crate::assets::{app_css, app_js, logo};
use crate::auth;
use crate::hub::{
    validate_dummy_resource, AggregatedEvent, DummyOperationRequest, EventQuery, HubError,
    HubRuntime, DEFAULT_EVENT_LIMIT, DEFAULT_INTERNAL_EVENT_LIMIT, DEFAULT_OPERATION_LIMIT,
    MAX_EVENT_LIMIT, MAX_INTERNAL_EVENT_LIMIT, MAX_OPERATION_LIMIT, PULL_BATCH_LIMIT,
};
use crate::hub_actions::{HubActions, HubActionsError};
use crate::hub_activity::{
    build_activity_data, collect_operation_views, date_bounds, encode_query_pairs, events_to_csv,
    normalize_notice_kind, operations_status_response, sanitize_notice_text, EventView,
    FeedFilters, FeedPage, FeedQueryParams, OperationStatusView, DATA_LIMIT_MAX,
};
use crate::hub_pages::{build_health_view, build_home_view};
use crate::security::security_headers;
use crate::state::AppState;
use crate::templates::{
    manifest_name, render_response, role_display_name, ActivityTemplate, EventRow, HealthTemplate,
    HomeTemplate, HubOverview, OperationRow, PageShell, ReleaseOption, SpecsHomeTemplate,
    APP_VERSION,
};

/// Stable health JSON returned by `/healthz`, `/internal/v1/health` and the
/// SA3 `/health` route.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub status: String,
    pub role: String,
    pub version: String,
    /// Session identity for role `session` (`[meetings].session_id` when
    /// configured, otherwise the folder `meeting.id` or state_dir name).
    /// Omitted for all other roles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Session health flag for role `session` (domain/meeting health).
    /// Omitted for all other roles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthy: Option<bool>,
    /// Session process liveness flag for role `session`, used by the
    /// supervisor `UnixSocketHealthProbe`. A reachable session process with
    /// degraded domain health (for example a historical sync warning from
    /// migrated state) stays running instead of entering a restart loop.
    /// Omitted for all other roles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_healthy: Option<bool>,
}

/// Health summary embedded in the status manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestHealth {
    pub ok: bool,
    pub detail: String,
}

/// Data summary embedded in the status manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestData {
    pub updated_at: Option<String>,
    pub counts: BTreeMap<String, u64>,
}

/// Stable relative links embedded in the status manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestLinks {
    pub home: String,
    pub health: String,
    pub status: String,
}

/// Role status manifest returned by `/api/status` and
/// `/internal/v1/status`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusManifest {
    pub name: String,
    pub role: String,
    pub version: String,
    pub health: ManifestHealth,
    pub data: ManifestData,
    pub capabilities: Vec<String>,
    pub links: ManifestLinks,
}

/// Legacy Specs capability descriptor shown to existing `/api/status`
/// consumers when fetching is configured.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyCapability {
    pub id: String,
    pub label: String,
    pub method: String,
    pub path: String,
    pub input: String,
}

/// Links reported by the Specs compatibility `/api/status` manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpecsManifestLinks {
    pub home: String,
    pub search: String,
    pub health: String,
    pub status: String,
}

/// Specs public `/api/status`: legacy index status keys (flattened) plus the
/// shared Glue manifest keys (`name`, `role`, `version`, `health`, `data`,
/// `capabilities`, `links`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpecsPublicStatus {
    #[serde(flatten)]
    pub index: IndexStatus,
    pub name: String,
    pub role: String,
    pub version: String,
    pub health: ManifestHealth,
    pub data: ManifestData,
    pub capabilities: Vec<LegacyCapability>,
    pub links: SpecsManifestLinks,
}

/// Specs `/healthz` response: legacy `status`/`count`/`revision` plus the
/// shared Glue `role`/`version` keys.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpecsHealthResponse {
    pub status: String,
    pub role: String,
    pub version: String,
    pub count: usize,
    pub revision: u64,
}

/// Legacy Specs search response shape used by `/api/search` and `/api/specs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpecsSearchResponse {
    pub query: String,
    pub count: usize,
    pub total: usize,
    pub latest_only: bool,
    pub release: Option<i64>,
    pub specs: Vec<SpecEntry>,
    pub status: IndexStatus,
}

/// Query parameters for public aggregated event feed and SSE handlers.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EventFeedQuery {
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub limit: Option<usize>,
    pub source: Option<String>,
    pub kind: Option<String>,
    pub severity: Option<String>,
    pub search: Option<String>,
    #[serde(default, rename = "from")]
    pub from: Option<String>,
    #[serde(default, rename = "to")]
    pub to: Option<String>,
    #[serde(default)]
    pub offset: Option<usize>,
}

/// JSON body returned by `GET /api/v1/events`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventFeedResponse {
    pub events: Vec<AggregatedEvent>,
    pub count: usize,
    pub next_after: Option<i64>,
}

/// JSON body returned by `GET /internal/v1/events` for every role.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InternalEventsResponse {
    pub events: Vec<Event>,
    pub count: usize,
}

/// JSON body returned by public and internal Hub operation listings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperationsResponse {
    pub operations: Vec<Operation>,
    pub count: usize,
}

#[derive(Debug, Deserialize)]
struct InternalEventsQuery {
    after: Option<i64>,
    limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct OperationsQuery {
    limit: Option<usize>,
}

const SSE_POLL_INTERVAL: Duration = Duration::from_millis(150);
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const SSE_CHANNEL_CAPACITY: usize = 32;

/// Builds the stable health payload for a role.
pub fn health_manifest(role: Role) -> HealthResponse {
    HealthResponse {
        status: "ok".to_owned(),
        role: role.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
        session_id: None,
        healthy: None,
        process_healthy: None,
    }
}

/// Builds the placeholder status manifest for a role.
pub fn status_manifest(role: Role) -> StatusManifest {
    StatusManifest {
        name: manifest_name(role).to_owned(),
        role: role.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
        health: ManifestHealth {
            ok: true,
            detail: "role skeleton is running".to_owned(),
        },
        data: ManifestData {
            updated_at: None,
            counts: BTreeMap::new(),
        },
        capabilities: Vec::new(),
        links: ManifestLinks {
            home: "/".to_owned(),
            health: "/healthz".to_owned(),
            status: "/api/status".to_owned(),
        },
    }
}

pub(crate) fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": code, "message": message.into() })),
    )
        .into_response()
}

/// Legacy-compatible single-`error` JSON error body.
fn simple_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

fn empty_index_status() -> IndexStatus {
    IndexStatus {
        count: 0,
        pdf_count: 0,
        docx_count: 0,
        spec_count: 0,
        scan_count: 0,
        scanning: false,
        scan_interval: glue_specs::DEFAULT_SCAN_INTERVAL,
        last_scan_epoch: None,
        last_scan: None,
        revision: 0,
        last_error: None,
        static_dir: String::new(),
        catalog: CatalogStatus {
            path: String::new(),
            count: 0,
            generated_at: None,
            source: None,
            error: None,
        },
        releases: Vec::new(),
        series: Vec::new(),
    }
}

fn status_counts(status: &IndexStatus) -> BTreeMap<String, u64> {
    let mut counts = BTreeMap::new();
    counts.insert(
        "pdfs".to_owned(),
        u64::try_from(status.pdf_count).unwrap_or(u64::MAX),
    );
    counts.insert(
        "docx".to_owned(),
        u64::try_from(status.docx_count).unwrap_or(u64::MAX),
    );
    counts.insert(
        "specs".to_owned(),
        u64::try_from(status.spec_count).unwrap_or(u64::MAX),
    );
    counts.insert(
        "releases".to_owned(),
        u64::try_from(status.releases.len()).unwrap_or(u64::MAX),
    );
    counts
}

fn index_health(status: &IndexStatus) -> ManifestHealth {
    ManifestHealth {
        ok: status.last_error.is_none(),
        detail: status
            .last_error
            .clone()
            .unwrap_or_else(|| "Index is healthy".to_owned()),
    }
}

fn specs_status_manifest(runtime: Option<&SpecsRuntime>) -> StatusManifest {
    let status = runtime
        .map(|runtime| runtime.status())
        .unwrap_or_else(empty_index_status);
    let fetch_configured = runtime.is_some_and(SpecsRuntime::fetch_configured);
    StatusManifest {
        name: manifest_name(Role::Specs).to_owned(),
        role: Role::Specs.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
        health: index_health(&status),
        data: ManifestData {
            updated_at: status.last_scan.clone(),
            counts: status_counts(&status),
        },
        capabilities: if fetch_configured {
            vec!["fetch_documents".to_owned()]
        } else {
            Vec::new()
        },
        links: ManifestLinks {
            home: "/".to_owned(),
            health: "/healthz".to_owned(),
            status: "/api/status".to_owned(),
        },
    }
}

fn specs_public_status(runtime: Option<&SpecsRuntime>) -> SpecsPublicStatus {
    let status = runtime
        .map(|runtime| runtime.status())
        .unwrap_or_else(empty_index_status);
    let fetch_configured = runtime.is_some_and(SpecsRuntime::fetch_configured);
    let health = index_health(&status);
    let data = ManifestData {
        updated_at: status.last_scan.clone(),
        counts: status_counts(&status),
    };
    let capabilities = if fetch_configured {
        vec![LegacyCapability {
            id: "fetch_documents".to_owned(),
            label: "Fetch documents".to_owned(),
            method: "POST".to_owned(),
            path: "/api/fetch".to_owned(),
            input: "documents".to_owned(),
        }]
    } else {
        Vec::new()
    };
    SpecsPublicStatus {
        index: status,
        name: manifest_name(Role::Specs).to_owned(),
        role: Role::Specs.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
        health,
        data,
        capabilities,
        links: SpecsManifestLinks {
            home: "/".to_owned(),
            search: "/api/search".to_owned(),
            health: "/healthz".to_owned(),
            status: "/api/status".to_owned(),
        },
    }
}

fn is_truthy_token(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn as_bool_str(value: Option<&str>) -> bool {
    value.is_some_and(is_truthy_token)
}

fn as_bool_json(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => is_truthy_token(value),
        Some(Value::Number(value)) => is_truthy_token(&value.to_string()),
        Some(_) => false,
    }
}

/// Parse an optional tri-state fetch flag from `/api/fetch` JSON: absent or
/// `null` keeps the configured default (`None`); booleans, strings and numbers
/// map through the legacy truthy token rules; other JSON types are rejected.
fn as_optional_bool_json(value: Option<&Value>) -> Result<Option<bool>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(Value::String(value)) => Ok(Some(is_truthy_token(value))),
        Some(Value::Number(value)) => Ok(Some(is_truthy_token(&value.to_string()))),
        Some(_) => Err(()),
    }
}

fn as_release_str(value: Option<&str>) -> Option<i64> {
    let raw = value?;
    if raw.is_empty() || raw.eq_ignore_ascii_case("all") {
        return None;
    }
    raw.trim().parse::<i64>().ok()
}

fn as_release_json(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Null => None,
        Value::String(raw) => {
            if raw.is_empty() || raw.eq_ignore_ascii_case("all") {
                None
            } else {
                raw.trim().parse::<i64>().ok()
            }
        }
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(value)
            } else if let Some(value) = number.as_u64() {
                i64::try_from(value).ok()
            } else {
                number.as_f64().and_then(|value| {
                    if value.is_finite() {
                        Some(value.trunc() as i64)
                    } else {
                        None
                    }
                })
            }
        }
        Value::Bool(value) => Some(i64::from(*value)),
        _ => None,
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn query_value_to_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) if items.is_empty() => String::new(),
        Some(Value::Object(map)) if map.is_empty() => String::new(),
        Some(other) => python_str(other),
    }
}

fn normalize_query(raw: &str) -> String {
    raw.trim().chars().take(200).collect()
}

fn parse_json_value(body: &[u8]) -> Option<Value> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    serde_json::from_slice(body).ok()
}

fn parse_json_object(body: &[u8]) -> Option<Map<String, Value>> {
    match parse_json_value(body) {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn search_index_entries(
    runtime: &SpecsRuntime,
    query: &str,
    latest_only: bool,
    release: Option<i64>,
) -> Vec<SpecEntry> {
    match release {
        Some(value) => match u32::try_from(value) {
            Ok(release) => runtime.index().search(query, latest_only, Some(release)),
            Err(_) => Vec::new(),
        },
        None => runtime.index().search(query, latest_only, None),
    }
}

fn specs_search_response(
    runtime: Option<&SpecsRuntime>,
    query: String,
    latest_only: bool,
    release: Option<i64>,
) -> SpecsSearchResponse {
    let status = runtime
        .map(|runtime| runtime.status())
        .unwrap_or_else(empty_index_status);
    let specs = runtime
        .map(|runtime| search_index_entries(runtime, &query, latest_only, release))
        .unwrap_or_default();
    SpecsSearchResponse {
        query,
        count: specs.len(),
        total: status.count,
        latest_only,
        release,
        specs,
        status,
    }
}

#[derive(Debug, Default, Deserialize)]
struct SearchQuery {
    q: Option<String>,
    search_input: Option<String>,
    latest: Option<String>,
    release: Option<String>,
}

async fn api_search(
    State(state): State<AppState>,
    method: Method,
    Query(params): Query<SearchQuery>,
    body: Bytes,
) -> Response {
    let runtime = state.specs_runtime().map(|runtime| runtime.as_ref());
    let (raw_query, latest_only, release) = if method == Method::POST {
        let payload = parse_json_object(&body).unwrap_or_default();
        let query_value = payload.get("query").or_else(|| payload.get("search_term"));
        let query = query_value_to_string(query_value);
        let latest_value = payload.get("latest_only").or_else(|| payload.get("latest"));
        let latest_only = as_bool_json(latest_value);
        let release = as_release_json(payload.get("release"));
        (query, latest_only, release)
    } else {
        let query = params
            .q
            .clone()
            .or_else(|| params.search_input.clone())
            .unwrap_or_default();
        let latest_only = as_bool_str(params.latest.as_deref());
        let release = as_release_str(params.release.as_deref());
        (query, latest_only, release)
    };
    let query = normalize_query(&raw_query);
    Json(specs_search_response(runtime, query, latest_only, release)).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct FilterQuery {
    search_input: Option<String>,
}

struct OrderedMap(Vec<(String, String)>);

impl Serialize for OrderedMap {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

async fn legacy_filter(
    State(state): State<AppState>,
    method: Method,
    Query(params): Query<FilterQuery>,
    body: Bytes,
) -> Response {
    let payload = if method == Method::POST {
        parse_json_object(&body).unwrap_or_default()
    } else {
        Map::new()
    };
    let raw_query = match payload.get("search_term") {
        Some(value) => query_value_to_string(Some(value)),
        None => params.search_input.clone().unwrap_or_default(),
    };
    let query = raw_query.trim();
    let entries = match state.specs_runtime() {
        Some(runtime) => runtime.index().search(query, false, None),
        None => Vec::new(),
    };
    let mapping = entries
        .into_iter()
        .map(|entry| {
            let value = if entry.title.is_empty() {
                entry.doc_number
            } else {
                entry.title
            };
            (entry.filename, value)
        })
        .collect();
    Json(OrderedMap(mapping)).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct SpecsHomeQuery {
    q: Option<String>,
    search_input: Option<String>,
    latest: Option<String>,
    release: Option<String>,
}

async fn specs_home(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<SpecsHomeQuery>,
) -> Response {
    let runtime = state.specs_runtime().map(|runtime| runtime.as_ref());
    let raw_query = params.q.or(params.search_input).unwrap_or_default();
    let query = normalize_query(&raw_query);
    let latest_only = as_bool_str(params.latest.as_deref());
    let release = as_release_str(params.release.as_deref());
    let status = runtime
        .map(|runtime| runtime.status())
        .unwrap_or_else(empty_index_status);
    let results = runtime
        .map(|runtime| search_index_entries(runtime, &query, latest_only, release))
        .unwrap_or_default();
    let health = index_health(&status);
    let releases = status
        .releases
        .iter()
        .map(|release_number| ReleaseOption {
            value: *release_number,
            label: format!("Rel-{release_number}"),
            selected: release == Some(i64::from(*release_number)),
        })
        .collect();
    let counts_summary = format!(
        "{} documents · {} PDF · {} fallback · {} specs · {} releases",
        status.count,
        status.pdf_count,
        status.docx_count,
        status.spec_count,
        status.releases.len(),
    );
    let catalog_summary = format!(
        "Title catalog: {} titles{}",
        status.catalog.count,
        status
            .last_scan
            .as_deref()
            .map(|scan| format!(" · last scan {scan}"))
            .unwrap_or_default()
    );
    let no_results_message = if query.is_empty() {
        "No specifications are indexed yet.".to_owned()
    } else {
        format!("No specifications match “{query}”.")
    };
    let fetch_note = if runtime.is_some_and(SpecsRuntime::fetch_configured) {
        "Document fetching is configured; operators can trigger it via POST /api/fetch after logging in."
            .to_owned()
    } else {
        "Document fetching is not configured.".to_owned()
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", "/");
    let template = SpecsHomeTemplate {
        shell,
        query,
        latest_only,
        release_selected_all: release.is_none(),
        releases,
        result_count: results.len(),
        total: status.count,
        results,
        health_label: if health.ok {
            "operational".to_owned()
        } else {
            "degraded".to_owned()
        },
        health_detail: health.detail,
        health_ok: health.ok,
        counts_summary,
        catalog_summary,
        catalog_error: status.catalog.error.unwrap_or_default(),
        no_results_message,
        fetch_note,
    };
    render_response(&template, StatusCode::OK)
}

async fn current_fetch_status(runtime: &SpecsRuntime) -> FetchStatus {
    let operations = runtime.operations();
    tokio::task::spawn_blocking(move || operations.fetch_status())
        .await
        .unwrap_or_else(|_| FetchStatus::idle())
}

async fn api_fetch_status(State(state): State<AppState>) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return Json(FetchStatus::idle()).into_response();
    };
    Json(current_fetch_status(&runtime).await).into_response()
}

async fn api_fetch(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let parsed = parse_json_value(&body);
    // CSRF is accepted from the shared header or a JSON `_csrf` field. Invalid
    // JSON is tolerated here and handled as an empty payload below so the
    // legacy `documents must be a list...` validation still applies.
    let form_token = parsed
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|map| map.get("_csrf"))
        .and_then(Value::as_str);
    if let Err(response) = auth::require_csrf(&state, &headers, form_token) {
        return response;
    }
    let Some(runtime) = state.specs_runtime().cloned() else {
        return simple_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no downloader configured (set SPEC_DOWNLOADER)",
        );
    };
    if !runtime.fetch_configured() {
        return simple_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no downloader configured (set SPEC_DOWNLOADER)",
        );
    }
    let payload = parsed
        .as_ref()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let raw = payload.get("documents").or_else(|| payload.get("document"));
    let documents = match raw {
        Some(Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        Some(Value::Array(items)) => items
            .iter()
            .map(python_str)
            .map(|part| part.trim().to_owned())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>(),
        _ => {
            return simple_error(
                StatusCode::BAD_REQUEST,
                "documents must be a list or comma-separated string",
            )
        }
    };

    let purge = match as_optional_bool_json(payload.get("purge")) {
        Ok(value) => value,
        Err(()) => return simple_error(StatusCode::BAD_REQUEST, "invalid flag purge"),
    };
    let prefer_pdf = match as_optional_bool_json(payload.get("prefer_pdf")) {
        Ok(value) => value,
        Err(()) => return simple_error(StatusCode::BAD_REQUEST, "invalid flag prefer_pdf"),
    };
    let force = match as_optional_bool_json(payload.get("force")) {
        Ok(value) => value,
        Err(()) => return simple_error(StatusCode::BAD_REQUEST, "invalid flag force"),
    };
    let dry_run = match as_optional_bool_json(payload.get("dry_run")) {
        Ok(value) => value,
        Err(()) => return simple_error(StatusCode::BAD_REQUEST, "invalid flag dry_run"),
    };
    let overrides = FetchFlagOverrides {
        purge,
        prefer_pdf,
        force,
        dry_run,
    };

    let operations = runtime.operations();
    let outcome = tokio::task::spawn_blocking(move || {
        operations.start_fetch_with_flags(DocumentsInput::List(documents), overrides)
    })
    .await;
    match outcome {
        Ok(Ok(_operation)) => {
            let status = current_fetch_status(&runtime).await;
            (StatusCode::ACCEPTED, Json(status)).into_response()
        }
        Ok(Err(SpecsOpsError::NoDownloaderConfigured)) => simple_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no downloader configured (set SPEC_DOWNLOADER)",
        ),
        Ok(Err(SpecsOpsError::InvalidInput(message))) => {
            simple_error(StatusCode::BAD_REQUEST, message)
        }
        Ok(Err(SpecsOpsError::Busy { .. })) => {
            // Legacy quirk preserved from `{"error": str(error), **fetch.status()}`:
            // the fetch status dict is spread after `error`, so `status.error`
            // (normally null while running) overwrites the busy message.
            let status = current_fetch_status(&runtime).await;
            (StatusCode::CONFLICT, Json(status)).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

fn percent_decode_path(input: &str) -> Option<String> {
    fn hex_digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_digit(bytes[index + 1])?;
            let low = hex_digit(bytes[index + 2])?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn archive_content_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".docx") {
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    } else if lower.ends_with(".doc") {
        "application/msword"
    } else {
        "application/octet-stream"
    }
}

async fn specs_static(State(state): State<AppState>, OriginalUri(uri): OriginalUri) -> Response {
    let request_path = uri.path();
    if request_path == "/static/app.css" {
        return app_css().await.into_response();
    }
    if request_path == "/static/app.js" {
        return app_js().await.into_response();
    }
    if let Some(name) = request_path.strip_prefix("/static/logos/") {
        if !name.is_empty() && !name.contains('/') {
            return crate::assets::logo_response(name);
        }
        return not_found();
    }
    let Some(encoded) = request_path.strip_prefix("/static/") else {
        return not_found();
    };
    let Some(decoded) = percent_decode_path(encoded) else {
        return not_found();
    };
    if decoded.is_empty() || decoded.contains('\0') {
        return not_found();
    }
    let Some(runtime) = state.specs_runtime() else {
        return not_found();
    };
    let archive_root = runtime.settings().archive_dir.clone();
    let joined = match glue_core::paths::contained_join(&archive_root, Path::new(&decoded)) {
        Ok(path) => path,
        Err(_) => return not_found(),
    };
    let canonical_root = match tokio::fs::canonicalize(&archive_root).await {
        Ok(path) => path,
        Err(_) => return not_found(),
    };
    let canonical_target = match tokio::fs::canonicalize(&joined).await {
        Ok(path) => path,
        Err(_) => return not_found(),
    };
    if glue_core::paths::ensure_under(&canonical_root, &canonical_target).is_err() {
        return not_found();
    }
    let file = match tokio::fs::File::open(&canonical_target).await {
        Ok(file) => file,
        Err(_) => return not_found(),
    };
    let metadata = match file.metadata().await {
        Ok(metadata) => metadata,
        Err(_) => return not_found(),
    };
    if !metadata.is_file() {
        return not_found();
    }
    let mut response = Response::new(Body::from_stream(ReaderStream::new(file)));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(archive_content_type(&decoded)),
    );
    if let Ok(value) = HeaderValue::from_str(&metadata.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    response
}

async fn internal_health(State(state): State<AppState>) -> Json<HealthResponse> {
    if state.role() == Role::Session {
        return Json(session_health_response(&state));
    }
    Json(health_manifest(state.role()))
}

fn session_health_response(state: &AppState) -> HealthResponse {
    let runtime = state.session_runtime();
    let healthy = runtime
        .map(|runtime| runtime.status().health.ok)
        .unwrap_or(true);
    let configured_session_id = state
        .config()
        .meetings
        .as_ref()
        .and_then(|meetings| meetings.session_id.clone());
    let session_id = configured_session_id
        .filter(|id| !id.is_empty())
        .or_else(|| {
            runtime
                .map(|runtime| runtime.config().meeting.id.clone())
                .filter(|id| !id.is_empty())
        })
        .or_else(|| {
            state
                .config()
                .state_dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "session".to_owned());
    HealthResponse {
        status: if healthy { "ok" } else { "degraded" }.to_owned(),
        role: Role::Session.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
        session_id: Some(session_id),
        healthy: Some(healthy),
        process_healthy: Some(true),
    }
}

fn scas_status_snapshot(state: &AppState) -> StatusSnapshot {
    match state.scas_paths() {
        Some(paths) => glue_scas::status_snapshot(&paths.database_path, &paths.update_log_path),
        None => StatusSnapshot {
            health_ok: false,
            health_detail: "SCAS database paths unavailable".to_owned(),
            counts: ScasCounts::default(),
            updated_at: None,
            database_exists: false,
        },
    }
}

async fn healthz(State(state): State<AppState>) -> Response {
    if state.role() == Role::Specs {
        let status = state
            .specs_runtime()
            .map(|runtime| runtime.status())
            .unwrap_or_else(empty_index_status);
        return Json(SpecsHealthResponse {
            status: if status.last_error.is_none() {
                "ok".to_owned()
            } else {
                "degraded".to_owned()
            },
            role: Role::Specs.as_str().to_owned(),
            version: APP_VERSION.to_owned(),
            count: status.count,
            revision: status.revision,
        })
        .into_response();
    }
    if state.role() == Role::Scas {
        return Json(glue_scas::scas_health(scas_status_snapshot(&state))).into_response();
    }
    Json(health_manifest(state.role())).into_response()
}

async fn api_status(State(state): State<AppState>) -> Response {
    if state.role() == Role::Specs {
        return Json(specs_public_status(
            state.specs_runtime().map(|runtime| runtime.as_ref()),
        ))
        .into_response();
    }
    if state.role() == Role::Scas {
        return Json(glue_scas::scas_manifest(scas_status_snapshot(&state))).into_response();
    }
    if state.role() == Role::Hub {
        return Json(crate::hub_health::hub_status_manifest(
            state.config(),
            state.hub().map(|runtime| runtime.as_ref()),
        ))
        .into_response();
    }
    Json(status_manifest(state.role())).into_response()
}

async fn internal_api_status(State(state): State<AppState>) -> Response {
    if state.role() == Role::Specs {
        return Json(specs_status_manifest(
            state.specs_runtime().map(|runtime| runtime.as_ref()),
        ))
        .into_response();
    }
    if state.role() == Role::Scas {
        return Json(glue_scas::scas_manifest(scas_status_snapshot(&state))).into_response();
    }
    if state.role() == Role::Session {
        return Json(session_status_manifest(&state)).into_response();
    }
    if state.role() == Role::Hub {
        return Json(crate::hub_health::hub_status_manifest(
            state.config(),
            state.hub().map(|runtime| runtime.as_ref()),
        ))
        .into_response();
    }
    Json(status_manifest(state.role())).into_response()
}

fn session_status_manifest(state: &AppState) -> StatusManifest {
    let Some(runtime) = state.session_runtime() else {
        return status_manifest(Role::Session);
    };
    let status = runtime.status();
    let mut counts = BTreeMap::new();
    counts.insert("tdocs".to_owned(), status.counts.tdocs);
    counts.insert("tracked".to_owned(), status.counts.tracked);
    counts.insert("artifacts".to_owned(), status.counts.artifacts);
    counts.insert("emails".to_owned(), status.counts.emails);
    counts.insert("open_conflicts".to_owned(), status.counts.open_conflicts);
    counts.insert("notes".to_owned(), status.counts.notes);
    counts.insert("operations".to_owned(), status.counts.operations);
    counts.insert("events".to_owned(), status.counts.events);
    StatusManifest {
        name: status.name,
        role: Role::Session.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
        health: ManifestHealth {
            ok: status.health.ok,
            detail: status.health.detail,
        },
        data: ManifestData {
            updated_at: status.sync.last_success_at,
            counts,
        },
        capabilities: status.capabilities,
        links: ManifestLinks {
            home: "/".to_owned(),
            health: "/healthz".to_owned(),
            status: "/api/status".to_owned(),
        },
    }
}

async fn internal_events(
    State(state): State<AppState>,
    Query(query): Query<InternalEventsQuery>,
) -> Response {
    let db_path = state.config().state_dir.join(DEFAULT_DB_FILENAME);
    let after = query.after.unwrap_or(0).max(0);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_INTERNAL_EVENT_LIMIT)
        .clamp(1, MAX_INTERNAL_EVENT_LIMIT);
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<Event>, String> {
        let log = EventLog::open(&db_path).map_err(|error| error.to_string())?;
        log.list_after(after, limit)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(Ok(events)) => {
            let count = events.len();
            Json(InternalEventsResponse { events, count }).into_response()
        }
        Ok(Err(message)) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
        }
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

async fn hub_internal_operations(
    State(state): State<AppState>,
    Query(query): Query<OperationsQuery>,
) -> Response {
    hub_operations_list(state, query).await
}

async fn hub_public_operations(
    State(state): State<AppState>,
    Query(query): Query<OperationsQuery>,
) -> Response {
    hub_operations_list(state, query).await
}

async fn hub_operations_list(state: AppState, query: OperationsQuery) -> Response {
    let Some(runtime) = state.hub().cloned() else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Hub runtime is not available",
        );
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_OPERATION_LIMIT)
        .clamp(1, MAX_OPERATION_LIMIT);
    let result = tokio::task::spawn_blocking(move || runtime.list_operations(limit)).await;
    match result {
        Ok(Ok(operations)) => {
            let count = operations.len();
            Json(OperationsResponse { operations, count }).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

async fn hub_internal_dummy(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(runtime) = state.hub().cloned() else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Hub runtime is not available",
        );
    };
    let request = if body.iter().all(u8::is_ascii_whitespace) {
        DummyOperationRequest::default()
    } else {
        match serde_json::from_slice::<DummyOperationRequest>(&body) {
            Ok(request) => request,
            Err(error) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("invalid JSON body: {error}"),
                );
            }
        }
    };
    if let Err(message) = validate_dummy_resource(&request.resource) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_resource", message);
    }
    let result = tokio::task::spawn_blocking(move || runtime.submit_dummy(&request)).await;
    match result {
        Ok(Ok(SubmitOutcome::Accepted(operation))) => {
            (StatusCode::ACCEPTED, Json(operation)).into_response()
        }
        Ok(Ok(SubmitOutcome::Busy { resource, existing })) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "busy",
                "resource": resource,
                "operation_id": existing.map(|operation| operation.id),
            })),
        )
            .into_response(),
        Ok(Err(HubError::InvalidInput(message))) => {
            json_error(StatusCode::BAD_REQUEST, "invalid_resource", message)
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

async fn hub_internal_events_pull(State(state): State<AppState>) -> Response {
    let Some(runtime) = state.hub().cloned() else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Hub runtime is not available",
        );
    };
    match tokio::task::spawn_blocking(move || runtime.pull_all()).await {
        Ok(summary) => Json(summary).into_response(),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

fn build_event_query(params: &EventFeedQuery) -> EventQuery {
    let (date_from, date_to) = date_bounds(params.from.as_deref(), params.to.as_deref());
    EventQuery {
        after_id: params.after.map(|value| value.max(0)),
        before_id: params.before,
        source: params.source.clone(),
        kind: params.kind.clone(),
        severity: params.severity.clone(),
        search: params.search.clone(),
        date_from,
        date_to,
        limit: params
            .limit
            .unwrap_or(DEFAULT_EVENT_LIMIT)
            .clamp(1, MAX_EVENT_LIMIT),
        offset: params.offset.unwrap_or(0),
    }
}

fn build_sse_query(params: &EventFeedQuery, after: i64) -> EventQuery {
    let (date_from, date_to) = date_bounds(params.from.as_deref(), params.to.as_deref());
    EventQuery {
        after_id: Some(after),
        before_id: None,
        source: params.source.clone(),
        kind: params.kind.clone(),
        severity: params.severity.clone(),
        search: params.search.clone(),
        date_from,
        date_to,
        limit: PULL_BATCH_LIMIT,
        offset: 0,
    }
}

async fn query_hub_events(
    runtime: std::sync::Arc<HubRuntime>,
    query: EventQuery,
) -> Result<Vec<AggregatedEvent>, String> {
    tokio::task::spawn_blocking(move || {
        runtime
            .query_events(&query)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

fn wants_sse(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.to_ascii_lowercase().contains("text/event-stream"))
}

async fn hub_events_feed(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<EventFeedQuery>,
) -> Response {
    if wants_sse(&headers) {
        return hub_events_stream(State(state), Query(params)).await;
    }
    let Some(runtime) = state.hub().cloned() else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Hub runtime is not available",
        );
    };
    let query = build_event_query(&params);
    match query_hub_events(runtime, query).await {
        Ok(events) => {
            let next_after = events.iter().map(|event| event.id).max();
            let count = events.len();
            Json(EventFeedResponse {
                events,
                count,
                next_after,
            })
            .into_response()
        }
        Err(message) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message),
    }
}

async fn hub_events_stream(
    State(state): State<AppState>,
    Query(params): Query<EventFeedQuery>,
) -> Response {
    let Some(runtime) = state.hub().cloned() else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Hub runtime is not available",
        );
    };
    let initial_after = params.after.unwrap_or(0).max(0);
    let (sender, receiver) =
        tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let mut cursor = initial_after;
        let mut poll = tokio::time::interval(SSE_POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_sent = tokio::time::Instant::now();
        loop {
            loop {
                let query = build_sse_query(&params, cursor);
                let events = match query_hub_events(std::sync::Arc::clone(&runtime), query).await {
                    Ok(events) => events,
                    Err(_) => {
                        let _ = sender
                            .send(Err(std::io::Error::other("event query failed")))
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
                if batch_len < PULL_BATCH_LIMIT {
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

fn format_view_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn format_elapsed(start: DateTime<Utc>, end: DateTime<Utc>) -> String {
    let millis = (end - start).num_milliseconds().max(0);
    if millis < 1000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", millis as f64 / 1000.0)
    }
}

fn operation_row(operation: &Operation) -> OperationRow {
    let start = operation.started_at.unwrap_or(operation.created_at);
    let end = operation.finished_at.unwrap_or_else(crate::hub::now_utc);
    let detail = if let Some(error) = &operation.error {
        format!("error: {error}")
    } else if let Some(result) = &operation.result {
        result.clone()
    } else if operation.status.is_active() {
        "in progress".to_owned()
    } else {
        String::new()
    };
    OperationRow {
        id: operation.id,
        status: operation.status.as_str().to_owned(),
        kind: operation.kind.clone(),
        resource: operation.resource.clone().unwrap_or_else(|| "-".to_owned()),
        created_at: format_view_timestamp(operation.created_at),
        finished_at: operation
            .finished_at
            .map(format_view_timestamp)
            .unwrap_or_default(),
        elapsed: format_elapsed(start, end),
        detail,
    }
}

fn event_row(event: &AggregatedEvent) -> EventRow {
    EventRow {
        id: event.id,
        created_at: format_view_timestamp(event.created_at),
        source: event.source.clone(),
        severity: event.severity.as_str().to_owned(),
        kind: event.kind.clone(),
        key: event.key.clone().unwrap_or_else(|| "-".to_owned()),
        operation_id: event
            .operation_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "-".to_owned()),
    }
}

async fn hub_snapshot(
    runtime: std::sync::Arc<HubRuntime>,
    operation_limit: usize,
    event_limit: usize,
) -> Result<(Vec<OperationRow>, Vec<EventRow>), String> {
    tokio::task::spawn_blocking(move || {
        let operations = runtime
            .list_operations(operation_limit)
            .map_err(|error| error.to_string())?;
        let events = runtime
            .query_events(&EventQuery {
                limit: event_limit,
                ..EventQuery::default()
            })
            .map_err(|error| error.to_string())?;
        Ok::<_, String>((
            operations.iter().map(operation_row).collect(),
            events.iter().map(event_row).collect(),
        ))
    })
    .await
    .map_err(|error| error.to_string())?
}

async fn pull_hub(runtime: std::sync::Arc<HubRuntime>) -> Vec<String> {
    match tokio::task::spawn_blocking(move || runtime.pull_all()).await {
        Ok(summary) => summary.errors,
        Err(error) => vec![format!("event pull failed: {error}")],
    }
}

/// Internal router mounted on the separate internal listener for every role.
pub fn internal_router(state: &AppState) -> Router {
    let mut router = Router::new()
        .route("/internal/v1/health", get(internal_health))
        .route("/internal/v1/status", get(internal_api_status))
        .route("/internal/v1/events", get(internal_events));
    if state.role() == Role::Hub {
        router = router
            .route("/internal/v1/operations", get(hub_internal_operations))
            .route("/internal/v1/operations/dummy", post(hub_internal_dummy))
            .route("/internal/v1/events/pull", post(hub_internal_events_pull));
    }
    if state.role() == Role::Scas {
        router = router.merge(crate::scas_api::scas_internal_routes());
    }
    if state.role() == Role::Specs {
        router = router.merge(crate::specs_api::specs_internal_routes());
    }
    if state.role() == Role::Stats {
        router = router.merge(crate::stats_api::stats_internal_routes());
    }
    if state.role() == Role::Sa3 {
        router = router.merge(crate::sa3_api::sa3_internal_routes());
    }
    if state.role() == Role::Session {
        router = router.merge(crate::session::session_routes());
    }
    if state.role() == Role::MeetingsSupervisor {
        router = router
            .merge(crate::meetings_api::supervisor_internal_routes())
            .merge(crate::meetings_mail_api::mail_internal_routes());
    }
    router
        .with_state(state.clone())
        .layer(middleware::from_fn(security_headers))
}

fn home_summary(role: Role) -> &'static str {
    match role {
        Role::Hub => {
            "Glue overview of roles, services, daily state, operations and recent changes."
        }
        Role::Specs => "Archive index, title catalog, search and fetching.",
        Role::Scas => "SCAS viewer, ingestion, updates and reports.",
        Role::Stats => "Analytics datasets, recipes and chart generation.",
        Role::Sa3 => "Meeting indexes, filters, contribution tables and downloads.",
        Role::MeetingsSupervisor => "Mirko session supervisor and public gateway.",
        Role::Session => "Mirko meeting session.",
    }
}

fn home_message(role: Role) -> &'static str {
    match role {
        Role::Hub => {
            "The Hub shell is running. Operations and the aggregated change feed refresh on the activity page."
        }
        Role::Specs => "The Specs role shell is running. Archive and catalog features arrive in later tasks.",
        Role::Scas => "The SCAS role shell is running. Ingestion and viewer features arrive in later tasks.",
        Role::Stats => "The Stats role shell is running. It is served over the internal listener only.",
        Role::Sa3 => "The SA3 role shell is running. Meeting index and table features arrive in later tasks.",
        Role::MeetingsSupervisor => {
            "The supervisor shell is running. Gateway routing and session lifecycle arrive in later tasks."
        }
        Role::Session => "The Mirko meeting session service is running.",
    }
}

pub(crate) async fn role_home(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let role = state.role();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", "/");
    let (hub, hub_home) = if role == Role::Hub {
        let config = state.config().clone();
        let runtime = state.hub().cloned();
        let now = crate::hub::now_utc();
        let home_config = config.clone();
        let home_runtime = runtime.clone();
        let home_task = async move {
            tokio::task::spawn_blocking(move || {
                build_home_view(&home_config, home_runtime.as_deref(), now)
            })
            .await
            .ok()
        };
        let snapshot_task = async move {
            match runtime {
                Some(runtime) => match hub_snapshot(runtime, 5, 5).await {
                    Ok((operations, events)) => HubOverview {
                        operations,
                        events,
                        pull_errors: Vec::new(),
                    },
                    Err(message) => HubOverview {
                        operations: Vec::new(),
                        events: Vec::new(),
                        pull_errors: vec![message],
                    },
                },
                None => HubOverview {
                    operations: Vec::new(),
                    events: Vec::new(),
                    pull_errors: vec!["Hub runtime is not available".to_owned()],
                },
            }
        };
        let (overview, home_view) = tokio::join!(snapshot_task, home_task);
        (Some(overview), home_view)
    } else {
        (None, None)
    };
    let template = HomeTemplate {
        shell,
        heading: role_display_name(role).to_owned(),
        summary: home_summary(role).to_owned(),
        status_label: "operational".to_owned(),
        message: home_message(role).to_owned(),
        hub,
        hub_home,
    };
    render_response(&template, StatusCode::OK)
}

async fn hub_health_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "health", "/health");
    let config = state.config().clone();
    let runtime = state.hub().cloned();
    let now = crate::hub::now_utc();
    let health_view =
        tokio::task::spawn_blocking(move || build_health_view(&config, runtime.as_deref(), now))
            .await
            .ok();
    let template = HealthTemplate {
        shell,
        message: "Role health, module manifests and operation freshness.".to_owned(),
        health_view,
    };
    render_response(&template, StatusCode::OK)
}

async fn hub_health_data(State(state): State<AppState>) -> Response {
    let config = state.config().clone();
    let runtime = state.hub().cloned();
    let now = crate::hub::now_utc();
    match tokio::task::spawn_blocking(move || {
        crate::hub_health::collect_snapshot(&config, runtime.as_deref(), now)
    })
    .await
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ActivityForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    confirmed: Option<String>,
}

fn parse_activity_form(body: &[u8]) -> ActivityForm {
    if body.is_empty() {
        ActivityForm::default()
    } else {
        serde_urlencoded::from_bytes::<ActivityForm>(body).unwrap_or_default()
    }
}

fn safe_activity_next(raw: Option<&str>, fallback: &str) -> String {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    let safe = auth::safe_next_path(trimmed);
    if safe == "/" && trimmed != "/" {
        fallback.to_owned()
    } else {
        safe
    }
}

fn redirect_303_location(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(value) => (StatusCode::SEE_OTHER, [(header::LOCATION, value)]).into_response(),
        Err(_) => (
            StatusCode::SEE_OTHER,
            [(header::LOCATION, HeaderValue::from_static("/activity"))],
        )
            .into_response(),
    }
}

fn redirect_with_notice(location: &str, notice: &str, kind: &str) -> Response {
    let clean = sanitize_notice_text(notice);
    let kind = normalize_notice_kind(Some(kind));
    let query = encode_query_pairs(&[("notice", clean.as_str()), ("notice_kind", kind.as_str())]);
    let separator = if location.contains('?') { '&' } else { '?' };
    redirect_303_location(&format!("{location}{separator}{query}"))
}

fn request_target(uri: &axum::http::Uri, fallback: &str) -> String {
    let raw = uri
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str())
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback);
    raw.chars().take(2000).collect()
}

async fn hub_activity_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<FeedQueryParams>,
) -> Response {
    let session = auth::session_for_request(&state, &headers);
    let path = "/activity";
    let refresh_next = request_target(&uri, path);
    let shell = PageShell::new(&state, session.as_ref(), "activity", &refresh_next);
    let notice = params
        .notice
        .as_deref()
        .map(sanitize_notice_text)
        .filter(|text| !text.is_empty());
    let notice_kind = normalize_notice_kind(params.notice_kind.as_deref());
    let filters = FeedFilters::from_params(&params);

    let runtime = state.hub().cloned();
    let mut pull_errors = Vec::new();
    let mut configured_operations: Vec<OperationStatusView> = Vec::new();
    let mut operations: Vec<OperationRow> = Vec::new();
    let mut feed: Option<FeedPage> = None;

    if let Some(runtime) = runtime {
        pull_errors = pull_hub(std::sync::Arc::clone(&runtime)).await;
        let config = state.config().clone();
        let filters_for_task = filters.clone();
        let refresh_for_task = refresh_next.clone();
        let result = tokio::task::spawn_blocking(move || {
            let recent_operations = runtime
                .list_operations(50)
                .map_err(|error| error.to_string())?
                .iter()
                .map(operation_row)
                .collect::<Vec<_>>();
            let data = build_activity_data(
                &runtime,
                &config,
                &filters_for_task,
                path,
                &refresh_for_task,
            )?;
            Ok::<_, String>((recent_operations, data))
        })
        .await;
        match result {
            Ok(Ok((recent_operations, data))) => {
                operations = recent_operations;
                configured_operations = data.operations;
                feed = Some(data.feed);
            }
            Ok(Err(message)) => pull_errors.push(message),
            Err(error) => pull_errors.push(format!("activity query failed: {error}")),
        }
    } else {
        pull_errors.push("Hub runtime is not available".to_owned());
    }
    let feed = feed.unwrap_or_else(|| FeedPage::empty(&filters, path, &refresh_next));

    let template = ActivityTemplate {
        shell,
        pull_errors,
        notice,
        notice_kind,
        configured_operations,
        operations,
        feed,
    };
    render_response(&template, StatusCode::OK)
}

async fn fetch_export_events(
    state: &AppState,
    params: &FeedQueryParams,
) -> Result<Vec<EventView>, Response> {
    let Some(runtime) = state.hub().cloned() else {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Hub runtime is not available",
        ));
    };
    let filters = FeedFilters::from_params(params);
    let query = filters.export_query();
    match tokio::task::spawn_blocking(move || runtime.query_events(&query)).await {
        Ok(Ok(events)) => Ok(events.iter().map(EventView::from_aggregated).collect()),
        Ok(Err(error)) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        )),
        Err(error) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        )),
    }
}

async fn hub_activity_export_csv(
    State(state): State<AppState>,
    Query(params): Query<FeedQueryParams>,
) -> Response {
    match fetch_export_events(&state, &params).await {
        Ok(events) => {
            let body = events_to_csv(&events);
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            );
            headers.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"feed.csv\""),
            );
            response
        }
        Err(response) => response,
    }
}

async fn hub_activity_export_json(
    State(state): State<AppState>,
    Query(params): Query<FeedQueryParams>,
) -> Response {
    match fetch_export_events(&state, &params).await {
        Ok(events) => {
            let body = serde_json::to_string_pretty(&events).unwrap_or_else(|_| "[]".to_owned());
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            headers.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"feed.json\""),
            );
            response
        }
        Err(response) => response,
    }
}

async fn hub_changes_data(
    State(state): State<AppState>,
    Query(params): Query<FeedQueryParams>,
) -> Response {
    let Some(runtime) = state.hub().cloned() else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Hub runtime is not available",
        );
    };
    let filters = FeedFilters::from_params_with_max(&params, DATA_LIMIT_MAX);
    let query = filters.event_query(filters.limit, filters.offset);
    match tokio::task::spawn_blocking(move || runtime.query_events(&query)).await {
        Ok(Ok(events)) => {
            let views: Vec<EventView> = events.iter().map(EventView::from_aggregated).collect();
            Json(views).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

async fn hub_activity_refresh(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/activity") {
        return response;
    }
    let form = parse_activity_form(&body);
    if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let target = safe_activity_next(form.next.as_deref(), "/activity");
    if let Some(runtime) = state.hub().cloned() {
        let _ = tokio::task::spawn_blocking(move || runtime.pull_all()).await;
    }
    redirect_303_location(&target)
}

fn finish_hub_run_result(
    result: Result<Result<Operation, HubActionsError>, tokio::task::JoinError>,
    target: &str,
) -> Response {
    match result {
        Ok(Ok(_operation)) => redirect_303_location(target),
        Ok(Err(HubActionsError::UnknownJob(_)))
        | Ok(Err(HubActionsError::UnknownAction(_)))
        | Ok(Err(HubActionsError::MissingHubConfig)) => not_found(),
        Ok(Err(error @ HubActionsError::ConfirmationRequired)) => {
            redirect_with_notice(target, &error.to_string(), "error")
        }
        Ok(Err(error @ HubActionsError::Busy { .. })) => {
            redirect_with_notice(target, &error.to_string(), "error")
        }
        Ok(Err(error @ HubActionsError::InvalidConfig(_))) => {
            redirect_with_notice(target, &error.to_string(), "error")
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

async fn hub_run_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/activity") {
        return response;
    }
    let form = parse_activity_form(&body);
    if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let target = safe_activity_next(form.next.as_deref(), "/activity");
    let Some(runtime) = state.hub().cloned() else {
        return not_found();
    };
    let config = state.config().clone();
    if config
        .hub
        .as_ref()
        .is_none_or(|hub| !hub.jobs.contains_key(&name))
    {
        return not_found();
    }
    let actions = match HubActions::new(&config, runtime) {
        Ok(actions) => actions,
        Err(error) => return finish_hub_run_result(Ok(Err(error)), &target),
    };
    let result = tokio::task::spawn_blocking(move || actions.submit_job(&name, "operator")).await;
    finish_hub_run_result(result, &target)
}

async fn hub_run_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/activity") {
        return response;
    }
    let form = parse_activity_form(&body);
    if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let target = safe_activity_next(form.next.as_deref(), "/activity");
    let confirmed = form.confirmed.as_deref().is_some_and(is_truthy_token);
    let Some(runtime) = state.hub().cloned() else {
        return not_found();
    };
    let config = state.config().clone();
    if config
        .hub
        .as_ref()
        .is_none_or(|hub| !hub.actions.contains_key(&name))
    {
        return not_found();
    }
    let actions = match HubActions::new(&config, runtime) {
        Ok(actions) => actions,
        Err(error) => return finish_hub_run_result(Ok(Err(error)), &target),
    };
    let result =
        tokio::task::spawn_blocking(move || actions.submit_action(&name, "operator", confirmed))
            .await;
    finish_hub_run_result(result, &target)
}

async fn hub_operations_status(State(state): State<AppState>) -> Response {
    let config = state.config().clone();
    let runtime = state.hub().cloned();
    match tokio::task::spawn_blocking(move || collect_operation_views(&config, runtime.as_ref()))
        .await
    {
        Ok(Ok(views)) => Json(operations_status_response(&views)).into_response(),
        Ok(Err(message)) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
        }
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            error.to_string(),
        ),
    }
}

async fn redirect_to_activity() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, HeaderValue::from_static("/activity"))],
    )
        .into_response()
}

pub(crate) fn static_routes() -> Router<AppState> {
    Router::new()
        .route("/static/app.css", get(app_css))
        .route("/static/app.js", get(app_js))
        .route("/static/logos/{name}", get(logo))
}

fn health_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/status", get(api_status))
}

fn hub_routes() -> Router<AppState> {
    health_routes()
        .route("/", get(role_home))
        .route("/health", get(hub_health_page))
        .route("/health/data", get(hub_health_data))
        .route("/activity", get(hub_activity_page))
        .route("/activity/export.csv", get(hub_activity_export_csv))
        .route("/activity/export.json", get(hub_activity_export_json))
        .route("/activity/refresh", post(hub_activity_refresh))
        .route("/activity/jobs/{name}/run", post(hub_run_job))
        .route("/activity/actions/{name}/run", post(hub_run_action))
        .route("/operations/status", get(hub_operations_status))
        .route("/analytics", get(crate::analytics::analytics_page))
        .route("/analytics/status", get(crate::analytics::analytics_status))
        .route("/analytics/run", post(crate::analytics::analytics_run))
        .route(
            "/analytics/import",
            post(crate::analytics::analytics_import),
        )
        .route("/analytics/prune", post(crate::analytics::analytics_prune))
        .route(
            "/analytics/runs/{run_id}",
            get(crate::analytics::analytics_run_page),
        )
        .route(
            "/analytics/runs/{run_id}/manifest.json",
            get(crate::analytics::analytics_manifest),
        )
        .route(
            "/analytics/runs/{run_id}/artifacts/{*name}",
            get(crate::analytics::analytics_artifact),
        )
        .route(
            "/analytics/runs/{run_id}/bundle.zip",
            get(crate::analytics::analytics_run_bundle),
        )
        .route(
            "/analytics/bundle.zip",
            get(crate::analytics::analytics_bundle_get),
        )
        .route(
            "/analytics/bundle",
            post(crate::analytics::analytics_bundle_post),
        )
        .route("/ais-report", get(crate::aisreport::ais_report_page))
        .route(
            "/ais-report/report.md",
            get(crate::aisreport::ais_report_markdown),
        )
        .route(
            "/ais-report/refinements.csv",
            get(crate::aisreport::ais_report_csv),
        )
        .route("/ais-report/run", post(crate::aisreport::ais_report_run))
        .route("/meetings", get(crate::hub_mirko::meetings_page))
        .route(
            "/meetings/sessions",
            post(crate::hub_mirko::meetings_create),
        )
        .route(
            "/meetings/sessions/{id_or_slug}",
            get(crate::hub_mirko::meetings_session_page),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/edit",
            post(crate::hub_mirko::meetings_edit),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/reset-credential",
            post(crate::hub_mirko::meetings_reset_credential),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/start",
            post(crate::hub_mirko::meetings_start),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/stop",
            post(crate::hub_mirko::meetings_stop),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/restart",
            post(crate::hub_mirko::meetings_restart),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/retry",
            post(crate::hub_mirko::meetings_retry),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/delete",
            post(crate::hub_mirko::meetings_delete),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/purge",
            post(crate::hub_mirko::meetings_purge),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/sync",
            post(crate::hub_mirko::meetings_sync),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/finalize",
            post(crate::hub_mirko::meetings_finalize),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/fetch",
            post(crate::hub_mirko::meetings_fetch),
        )
        .route(
            "/meetings/sessions/{id_or_slug}/export",
            post(crate::hub_mirko::meetings_export),
        )
        .route("/mail", get(crate::hub_mail::mail_page))
        .route("/mail/sources", post(crate::hub_mail::mail_add_source))
        .route(
            "/mail/sources/{name}/edit",
            post(crate::hub_mail::mail_edit_source),
        )
        .route(
            "/mail/sources/{name}/toggle",
            post(crate::hub_mail::mail_toggle_source),
        )
        .route(
            "/mail/sources/{name}/delete",
            post(crate::hub_mail::mail_delete_source),
        )
        .route("/mail/reload", post(crate::hub_mail::mail_reload))
        .route("/mail/scan", post(crate::hub_mail::mail_scan))
        .route(
            "/mail/verify-storage",
            post(crate::hub_mail::mail_verify_storage),
        )
        .route("/mail/prune", post(crate::hub_mail::mail_prune))
        .route(
            "/mail/prune/orphans",
            post(crate::hub_mail::mail_prune_orphans),
        )
        .route(
            "/mail/worker/start",
            post(crate::hub_mail::mail_worker_start),
        )
        .route("/mail/worker/stop", post(crate::hub_mail::mail_worker_stop))
        .route(
            "/api/v1/meetings/status",
            get(crate::hub_mirko::api_meetings_status),
        )
        .route(
            "/api/v1/meetings/sessions",
            get(crate::hub_mirko::api_meetings_list_sessions)
                .post(crate::hub_mirko::api_meetings_create_session),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}",
            get(crate::hub_mirko::api_meetings_get_session)
                .patch(crate::hub_mirko::api_meetings_edit_session)
                .delete(crate::hub_mirko::api_meetings_delete_session),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/status",
            get(crate::hub_mirko::api_meetings_session_status),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/logs",
            get(crate::hub_mirko::api_meetings_session_logs),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/reset-credential",
            post(crate::hub_mirko::api_meetings_reset_credential),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/start",
            post(crate::hub_mirko::api_meetings_start),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/stop",
            post(crate::hub_mirko::api_meetings_stop),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/restart",
            post(crate::hub_mirko::api_meetings_restart),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/retry",
            post(crate::hub_mirko::api_meetings_retry),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/purge",
            post(crate::hub_mirko::api_meetings_purge),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/sync",
            post(crate::hub_mirko::api_meetings_sync),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/finalize",
            post(crate::hub_mirko::api_meetings_finalize),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/fetch",
            post(crate::hub_mirko::api_meetings_fetch),
        )
        .route(
            "/api/v1/meetings/sessions/{id_or_slug}/export",
            post(crate::hub_mirko::api_meetings_export),
        )
        .route("/api/v1/mail/health", get(crate::hub_mail::api_mail_health))
        .route(
            "/api/v1/mail/sources",
            get(crate::hub_mail::api_mail_list_sources).post(crate::hub_mail::api_mail_add_source),
        )
        .route(
            "/api/v1/mail/sources/{name}",
            get(crate::hub_mail::api_mail_get_source)
                .patch(crate::hub_mail::api_mail_update_source)
                .delete(crate::hub_mail::api_mail_delete_source),
        )
        .route(
            "/api/v1/mail/sources/{name}/files",
            get(crate::hub_mail::api_mail_source_files),
        )
        .route(
            "/api/v1/mail/reload",
            post(crate::hub_mail::api_mail_reload),
        )
        .route("/api/v1/mail/scan", post(crate::hub_mail::api_mail_scan))
        .route(
            "/api/v1/mail/messages",
            get(crate::hub_mail::api_mail_list_messages),
        )
        .route(
            "/api/v1/mail/messages/{seq}",
            get(crate::hub_mail::api_mail_get_message),
        )
        .route(
            "/api/v1/mail/verify-storage",
            post(crate::hub_mail::api_mail_verify_storage),
        )
        .route("/api/v1/mail/prune", post(crate::hub_mail::api_mail_prune))
        .route(
            "/api/v1/mail/prune/orphans",
            post(crate::hub_mail::api_mail_prune_orphans),
        )
        .route(
            "/api/v1/mail/worker/start",
            post(crate::hub_mail::api_mail_worker_start),
        )
        .route(
            "/api/v1/mail/worker/stop",
            post(crate::hub_mail::api_mail_worker_stop),
        )
        .route("/api/v1/events", get(hub_events_feed))
        .route("/api/v1/events/stream", get(hub_events_stream))
        .route("/api/v1/operations", get(hub_public_operations))
        .route("/changes", get(redirect_to_activity))
        .route("/changes/export.csv", get(hub_activity_export_csv))
        .route("/changes/export.json", get(hub_activity_export_json))
        .route("/changes/data", get(hub_changes_data))
        .route("/changes/refresh", post(hub_activity_refresh))
        .route("/actions", get(redirect_to_activity))
        .route("/actions/{name}/run", post(hub_run_action))
        .route("/jobs/{name}/run", post(hub_run_job))
}

fn specs_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/status", get(api_status))
        .route("/", get(specs_home))
        .route("/api/search", get(api_search).post(api_search))
        .route("/api/specs", get(api_search).post(api_search))
        .route("/api/fetch", post(api_fetch))
        .route("/api/fetch/status", get(api_fetch_status))
        .route("/filter", get(legacy_filter).post(legacy_filter))
        .route("/static/{*path}", get(specs_static))
}

fn scas_routes() -> Router<AppState> {
    health_routes().merge(crate::scas::scas_page_routes())
}

fn sa3_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .merge(crate::sa3::sa3_routes())
        .merge(crate::sa3_api::sa3_public_routes())
}

fn supervisor_public_routes() -> Router<AppState> {
    health_routes().merge(crate::supervisor::gateway_routes())
}

fn build_public_router(state: &AppState) -> Option<Router> {
    let role = state.role();
    if matches!(role, Role::Stats | Role::Session) {
        return None;
    }
    if role == Role::MeetingsSupervisor && state.config().public_listener.is_none() {
        return None;
    }

    let mut router = match role {
        Role::Hub => hub_routes(),
        Role::Specs => specs_routes(),
        Role::Scas => scas_routes(),
        Role::Sa3 => sa3_routes(),
        Role::MeetingsSupervisor => supervisor_public_routes(),
        Role::Stats | Role::Session => return None,
    };
    if role != Role::Specs {
        router = router.merge(static_routes());
    }
    if state.auth_enabled() {
        router = router
            .route("/login", get(auth::login_page).post(auth::login_submit))
            .route("/logout", post(auth::logout));
    }
    Some(
        router
            .with_state(state.clone())
            .layer(middleware::from_fn(security_headers)),
    )
}

/// A role's routers plus shared state.
#[derive(Clone)]
pub struct RoleApp {
    pub public: Option<Router>,
    pub internal: Router,
    pub state: AppState,
}

/// Builds the public (when applicable) and internal routers for a config's
/// role. Fails closed when auth is required but cannot be resolved.
pub fn build_role_app(
    config: glue_core::config::Config,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_specs(config, None)
}

/// Like [`build_role_app`], with an optional pre-built Specs runtime injected
/// for embedding or tests. `None` assembles the Specs runtime from config and
/// the process environment as usual.
pub fn build_role_app_with_specs(
    config: glue_core::config::Config,
    specs: Option<SpecsRuntime>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes(config, specs, None, None, None, None, None, None)
}

/// Like [`build_role_app`], with optional pre-resolved SCAS paths injected for
/// embedding or tests. `None` resolves canonical paths from config and the
/// process environment (`SCAS_DB`, `SCAS_UPDATE_LOG`).
pub fn build_role_app_with_scas(
    config: glue_core::config::Config,
    scas_paths: impl Into<Option<glue_scas::ScasPaths>>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes(
        config,
        None,
        scas_paths.into(),
        None,
        None,
        None,
        None,
        None,
    )
}

/// Like [`build_role_app`], with an optional pre-built Stats runtime injected
/// for embedding or tests. `None` assembles the Stats runtime from config and
/// the process environment as usual; supplying a runtime for a non-Stats role
/// is rejected.
pub fn build_role_app_with_stats(
    config: glue_core::config::Config,
    stats: Option<StatsRuntime>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes(config, None, None, stats, None, None, None, None)
}

/// Like [`build_role_app`], with an optional pre-built SA3 runtime injected
/// for embedding or tests. `None` assembles the SA3 runtime from config;
/// supplying a runtime for a non-SA3 role is rejected.
pub fn build_role_app_with_sa3(
    config: glue_core::config::Config,
    sa3: Option<glue_sa3::Sa3Runtime>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes(config, None, None, None, sa3, None, None, None)
}

/// Like [`build_role_app`], with an optional pre-built Session runtime
/// injected for embedding or tests. `None` opens the portable meeting folder
/// at `config.state_dir` and builds the runtime for role `session`; supplying
/// a runtime for a non-session role is rejected. Role `session` requires
/// `[meetings].credential_hash` or legacy `[auth]` and fails closed when it
/// or its resolved credential is missing.
pub fn build_role_app_with_session(
    config: glue_core::config::Config,
    session: Option<glue_meetings::runtime::SessionRuntime>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes(config, None, None, None, None, session, None, None)
}

/// Like [`build_role_app`], with an optional pre-built Supervisor runtime
/// injected for embedding or tests. `None` assembles the runtime from config
/// for role `meetings-supervisor`; supplying a runtime for any other role is
/// rejected. No session process is spawned during router construction;
/// startup reconciliation and periodic supervision are invoked by the service
/// entry point (S7-26/S7-27).
pub fn build_role_app_with_supervisor(
    config: glue_core::config::Config,
    supervisor: Option<SupervisorRuntime>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_supervisor_and_mail(config, supervisor, None)
}

/// Like [`build_role_app`], with optional pre-built Supervisor runtime and
/// central mail service injected for embedding or tests. `None` assembles the
/// supervisor runtime and/or central mail service from config for role
/// `meetings-supervisor`; supplying either for any other role is rejected.
/// Router construction never spawns sessions or starts the mail scan worker.
pub fn build_role_app_with_supervisor_and_mail(
    config: glue_core::config::Config,
    supervisor: Option<SupervisorRuntime>,
    mail: Option<glue_meetings::mail::service::CentralMailService>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes(config, None, None, None, None, None, supervisor, mail)
}

/// Like [`build_role_app_with_supervisor_and_mail`], with an optional injected
/// public gateway proxy for tests/embedding. `None` builds the shared proxy
/// from `[meetings].gateway_max_request_bytes` and the default limits.
pub fn build_role_app_with_supervisor_proxy(
    config: glue_core::config::Config,
    supervisor: Option<SupervisorRuntime>,
    gateway_proxy: Option<crate::gateway::GatewayProxy>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes_and_gateway(
        config,
        None,
        None,
        None,
        None,
        None,
        supervisor,
        None,
        gateway_proxy,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_role_app_with_runtimes(
    config: glue_core::config::Config,
    specs: Option<SpecsRuntime>,
    scas_paths: Option<glue_scas::ScasPaths>,
    stats: Option<StatsRuntime>,
    sa3: Option<glue_sa3::Sa3Runtime>,
    session: Option<glue_meetings::runtime::SessionRuntime>,
    supervisor: Option<SupervisorRuntime>,
    mail: Option<glue_meetings::mail::service::CentralMailService>,
) -> Result<RoleApp, crate::error::WebError> {
    build_role_app_with_runtimes_and_gateway(
        config, specs, scas_paths, stats, sa3, session, supervisor, mail, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_role_app_with_runtimes_and_gateway(
    config: glue_core::config::Config,
    specs: Option<SpecsRuntime>,
    scas_paths: Option<glue_scas::ScasPaths>,
    stats: Option<StatsRuntime>,
    sa3: Option<glue_sa3::Sa3Runtime>,
    session: Option<glue_meetings::runtime::SessionRuntime>,
    supervisor: Option<SupervisorRuntime>,
    mail: Option<glue_meetings::mail::service::CentralMailService>,
    gateway_proxy: Option<crate::gateway::GatewayProxy>,
) -> Result<RoleApp, crate::error::WebError> {
    config
        .validate()
        .map_err(|error| crate::error::WebError::InvalidConfig(error.to_string()))?;
    let state = AppState::from_config_with_runtimes_and_gateway(
        config,
        specs,
        scas_paths,
        stats,
        sa3,
        session,
        supervisor,
        mail,
        gateway_proxy,
    )?;
    let public = build_public_router(&state);
    let internal = internal_router(&state);
    Ok(RoleApp {
        public,
        internal,
        state,
    })
}
