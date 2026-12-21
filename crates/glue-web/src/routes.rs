//! Role router composition, public/internal APIs and Hub overview/activity
//! pages.
//!
//! Every role mounts the shared `/internal/v1/...` manifest routes and its own
//! event log endpoint on the internal router only. Hub-only internal routes
//! and public Hub APIs are mounted only for `Role::Hub`; public paths are never
//! mounted on the internal router and `/internal/v1/...` is never mounted on a
//! public router.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::Role;
use glue_core::events::{Event, EventLog};
use glue_core::ops::Operation;
use glue_core::task::{SubmitOutcome, DEFAULT_DB_FILENAME};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_stream::wrappers::ReceiverStream;

use crate::assets::{app_css, app_js};
use crate::auth;
use crate::hub::{
    validate_dummy_resource, AggregatedEvent, DummyOperationRequest, EventQuery, HubError,
    HubRuntime, DEFAULT_EVENT_LIMIT, DEFAULT_INTERNAL_EVENT_LIMIT, DEFAULT_OPERATION_LIMIT,
    MAX_EVENT_LIMIT, MAX_INTERNAL_EVENT_LIMIT, MAX_OPERATION_LIMIT, PULL_BATCH_LIMIT,
};
use crate::security::security_headers;
use crate::state::AppState;
use crate::templates::{
    manifest_name, render_response, role_display_name, ActivityTemplate, EventRow, HealthTemplate,
    HomeTemplate, HubOverview, OperationRow, PageShell, APP_VERSION,
};

/// Stable health JSON returned by `/healthz`, `/internal/v1/health` and the
/// SA3 `/health` route.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub status: String,
    pub role: String,
    pub version: String,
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

fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": code, "message": message.into() })),
    )
        .into_response()
}

async fn healthz(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(health_manifest(state.role()))
}

async fn api_status(State(state): State<AppState>) -> Json<StatusManifest> {
    Json(status_manifest(state.role()))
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
    EventQuery {
        after_id: params.after.map(|value| value.max(0)),
        before_id: params.before,
        source: params.source.clone(),
        kind: params.kind.clone(),
        severity: params.severity.clone(),
        search: params.search.clone(),
        limit: params
            .limit
            .unwrap_or(DEFAULT_EVENT_LIMIT)
            .clamp(1, MAX_EVENT_LIMIT),
        offset: 0,
    }
}

fn build_sse_query(params: &EventFeedQuery, after: i64) -> EventQuery {
    EventQuery {
        after_id: Some(after),
        before_id: None,
        source: params.source.clone(),
        kind: params.kind.clone(),
        severity: params.severity.clone(),
        search: params.search.clone(),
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
        .route("/internal/v1/health", get(healthz))
        .route("/internal/v1/status", get(api_status))
        .route("/internal/v1/events", get(internal_events));
    if state.role() == Role::Hub {
        router = router
            .route("/internal/v1/operations", get(hub_internal_operations))
            .route("/internal/v1/operations/dummy", post(hub_internal_dummy))
            .route("/internal/v1/events/pull", post(hub_internal_events_pull));
    }
    router
        .with_state(state.clone())
        .layer(middleware::from_fn(security_headers))
}

fn home_summary(role: Role) -> &'static str {
    match role {
        Role::Hub => "Overview of Glue roles, operations and recent changes.",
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
        Role::Session => "The Mirko session shell is running. Session features arrive in later tasks.",
    }
}

async fn role_home(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let role = state.role();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", "/");
    let hub = if role == Role::Hub {
        match state.hub().cloned() {
            Some(runtime) => match hub_snapshot(runtime, 5, 5).await {
                Ok((operations, events)) => Some(HubOverview {
                    operations,
                    events,
                    pull_errors: Vec::new(),
                }),
                Err(message) => Some(HubOverview {
                    operations: Vec::new(),
                    events: Vec::new(),
                    pull_errors: vec![message],
                }),
            },
            None => Some(HubOverview {
                operations: Vec::new(),
                events: Vec::new(),
                pull_errors: vec!["Hub runtime is not available".to_owned()],
            }),
        }
    } else {
        None
    };
    let template = HomeTemplate {
        shell,
        heading: role_display_name(role).to_owned(),
        summary: home_summary(role).to_owned(),
        status_label: "operational".to_owned(),
        message: home_message(role).to_owned(),
        hub,
    };
    render_response(&template, StatusCode::OK)
}

async fn hub_health_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "health", "/health");
    let template = HealthTemplate {
        shell,
        message: "Module health manifests, operation freshness and inventory will appear here."
            .to_owned(),
    };
    render_response(&template, StatusCode::OK)
}

async fn hub_activity_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "activity", "/activity");
    let mut pull_errors = Vec::new();
    let (operations, events) = match state.hub().cloned() {
        Some(runtime) => {
            pull_errors = pull_hub(std::sync::Arc::clone(&runtime)).await;
            match hub_snapshot(runtime, 50, 50).await {
                Ok((operations, events)) => (operations, events),
                Err(message) => {
                    pull_errors.push(message);
                    (Vec::new(), Vec::new())
                }
            }
        }
        None => {
            pull_errors.push("Hub runtime is not available".to_owned());
            (Vec::new(), Vec::new())
        }
    };
    let template = ActivityTemplate {
        shell,
        pull_errors,
        operations,
        events,
    };
    render_response(&template, StatusCode::OK)
}

async fn redirect_to_activity() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, HeaderValue::from_static("/activity"))],
    )
        .into_response()
}

fn static_routes() -> Router<AppState> {
    Router::new()
        .route("/static/app.css", get(app_css))
        .route("/static/app.js", get(app_js))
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
        .route("/activity", get(hub_activity_page))
        .route("/api/v1/events", get(hub_events_feed))
        .route("/api/v1/events/stream", get(hub_events_stream))
        .route("/api/v1/operations", get(hub_public_operations))
        .route("/changes", get(redirect_to_activity))
        .route("/actions", get(redirect_to_activity))
}

fn simple_role_routes() -> Router<AppState> {
    health_routes().route("/", get(role_home))
}

fn sa3_routes() -> Router<AppState> {
    health_routes()
        .route("/", get(role_home))
        .route("/health", get(healthz))
}

fn supervisor_public_routes() -> Router<AppState> {
    Router::new().route("/healthz", get(healthz))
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
        Role::Specs | Role::Scas => simple_role_routes(),
        Role::Sa3 => sa3_routes(),
        Role::MeetingsSupervisor => supervisor_public_routes(),
        Role::Stats | Role::Session => return None,
    };
    router = router.merge(static_routes());
    if state.auth_config().is_some() {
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
    config
        .validate()
        .map_err(|error| crate::error::WebError::InvalidConfig(error.to_string()))?;
    let state = AppState::from_config(config)?;
    let public = build_public_router(&state);
    let internal = internal_router(&state);
    Ok(RoleApp {
        public,
        internal,
        state,
    })
}
