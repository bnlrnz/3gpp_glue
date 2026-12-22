//! Offline integration tests for the Hub operator Mirko session-management UI
//! and JSON API (`hub_mirko`).
//!
//! A fake supervisor Unix-socket server records every upstream request and
//! returns deterministic supervisor JSON/errors. No real process, network,
//! supervisor registry, folder or mail store is touched.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, Path as AxumPath, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get as route_get, post as route_post};
use axum::{Json, Router};
use glue_core::config::Config;
use glue_web::hub_mirko::MAX_MIRKO_JSON_BODY_BYTES;
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-hub-mirko-test-token";
const BASE_TIME: &str = "2026-12-22T10:00:00Z";

// ---------------------------------------------------------------------------
// Fake supervisor peer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    body: String,
}

#[derive(Clone)]
struct FakeSession {
    id: String,
    slug: String,
    display_name: Option<String>,
    meeting_tags: Vec<String>,
    state: String,
    desired_state: String,
    pid: Option<i64>,
    restart_count: i64,
    last_error: Option<String>,
    trashed: bool,
    trashed_at: Option<String>,
    created_at: String,
    updated_at: String,
    health_ok: bool,
    health_detail: String,
    degraded_reasons: Vec<String>,
    log_tail: String,
    settings: Value,
    finalized: bool,
    finalized_at: Option<String>,
    export_path: Option<String>,
    credential_configured: bool,
}

impl FakeSession {
    fn new(id: &str, slug: &str) -> Self {
        Self {
            id: id.to_owned(),
            slug: slug.to_owned(),
            display_name: None,
            meeting_tags: vec![id.to_owned()],
            state: "stopped".to_owned(),
            desired_state: "running".to_owned(),
            pid: None,
            restart_count: 0,
            last_error: None,
            trashed: false,
            trashed_at: None,
            created_at: BASE_TIME.to_owned(),
            updated_at: BASE_TIME.to_owned(),
            health_ok: true,
            health_detail: "Session state is healthy".to_owned(),
            degraded_reasons: Vec::new(),
            log_tail: "session log line\n".to_owned(),
            settings: json!({
                "meeting": {"id": id, "title": id},
                "ui": {"lineage_views": []}
            }),
            finalized: false,
            finalized_at: None,
            export_path: None,
            credential_configured: true,
        }
    }

    fn summary_json(&self) -> Value {
        json!({
            "id": self.id,
            "slug": self.slug,
            "display_name": self.display_name,
            "meeting_tags": self.meeting_tags,
            "state": self.state,
            "desired_state": self.desired_state,
            "pid": self.pid,
            "restart_count": self.restart_count,
            "last_error": self.last_error,
            "trashed": self.trashed,
            "trashed_at": self.trashed_at,
            "trash_path": if self.trashed { Some(format!("/trash/{}", self.id)) } else { None },
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }

    fn record_json(&self) -> Value {
        let mut value = self.summary_json();
        let object = value.as_object_mut().expect("summary object");
        object.insert(
            "folder_path".to_owned(),
            json!(format!("/sessions/{}", self.id)),
        );
        object.insert(
            "socket_path".to_owned(),
            json!(format!("/run/meetings/{}.sock", self.slug)),
        );
        object.insert(
            "process_start_id".to_owned(),
            json!(self.pid.map(|pid| format!("start-{pid}"))),
        );
        object.insert(
            "started_at".to_owned(),
            json!(self.pid.map(|_| self.created_at.clone())),
        );
        object.insert("last_health_at".to_owned(), json!(self.created_at));
        object.insert("last_exit_code".to_owned(), Value::Null);
        object.insert("log_tail".to_owned(), json!(self.log_tail));
        object.insert("next_restart_at".to_owned(), Value::Null);
        value
    }

    fn status_json(&self) -> Value {
        json!({
            "session": self.summary_json(),
            "routable": !self.trashed && matches!(self.state.as_str(), "starting" | "running"),
            "credential_configured": self.credential_configured,
            "started_at": self.pid.map(|_| self.created_at.clone()),
            "last_health_at": self.created_at,
            "next_restart_at": null,
            "health": {
                "ok": self.health_ok,
                "detail": self.health_detail,
                "degraded_reasons": self.degraded_reasons,
            },
            "log_tail": self.log_tail,
            "settings": if self.trashed { Value::Null } else { self.settings.clone() },
            "counts": {
                "tdocs": 3,
                "tracked": 1,
                "artifacts": 2,
                "emails": 4,
                "open_conflicts": 0,
                "notes": 1,
                "operations": 2,
                "events": 5,
            },
            "finalized": self.finalized,
            "finalized_at": self.finalized_at,
            "export_path": self.export_path,
        })
    }

    fn logs_json(&self, limit: usize) -> Value {
        let tail: String = self.log_tail.chars().take(limit).collect();
        let truncated = tail.chars().count() < self.log_tail.chars().count();
        json!({
            "session_id": self.id,
            "slug": self.slug,
            "tail": tail,
            "truncated": truncated,
            "limit": limit,
        })
    }
}

struct FakeInner {
    sessions: Vec<FakeSession>,
    requests: Vec<RecordedRequest>,
    password_counter: u32,
    next_pid: i64,
}

impl FakeInner {
    fn find(&self, id_or_slug: &str) -> Option<usize> {
        self.sessions
            .iter()
            .position(|session| session.id == id_or_slug || session.slug == id_or_slug)
    }
}

#[derive(Clone)]
struct FakeSupervisor {
    inner: Arc<Mutex<FakeInner>>,
}

impl FakeSupervisor {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeInner {
                sessions: Vec::new(),
                requests: Vec::new(),
                password_counter: 0,
                next_pid: 4_000,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, FakeInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, method: &Method, uri: &axum::http::Uri, body: &[u8]) {
        let path = uri
            .path_and_query()
            .map(|value| value.as_str().to_owned())
            .unwrap_or_default();
        self.lock().requests.push(RecordedRequest {
            method: method.as_str().to_owned(),
            path,
            body: String::from_utf8_lossy(body).into_owned(),
        });
    }

    fn seed(&self, session: FakeSession) {
        self.lock().sessions.push(session);
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.lock().requests.clone()
    }

    fn session_exists(&self, id_or_slug: &str) -> bool {
        self.lock().find(id_or_slug).is_some()
    }
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": code, "message": message }))).into_response()
}

fn no_store_json(status: StatusCode, body: Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

fn not_found_response(id_or_slug: &str) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        "not_found",
        &format!("session not found: {id_or_slug}"),
    )
}

fn parse_bool_query(raw: Option<&str>, key: &str) -> Result<Option<bool>, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let mut found = None;
    for pair in raw.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name != key {
            return Err(format!("unknown query field {name}"));
        }
        let parsed = match value.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => return Err(format!("{key} must be a boolean")),
        };
        found = Some(parsed);
    }
    Ok(found)
}

fn parse_limit_query(raw: Option<&str>) -> Result<usize, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(8192);
    };
    let mut found = None;
    for pair in raw.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name != "limit" {
            return Err(format!("unknown query field {name}"));
        }
        let parsed = value
            .parse::<usize>()
            .map_err(|_| "limit must be a non-negative integer".to_owned())?;
        if !(1..=8192).contains(&parsed) {
            return Err("limit must be between 1 and 8192".to_owned());
        }
        found = Some(parsed);
    }
    Ok(found.unwrap_or(8192))
}

async fn fake_status(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    let inner = fake.lock();
    let sessions = &inner.sessions;
    let total = sessions.len();
    let trashed = sessions.iter().filter(|session| session.trashed).count();
    let active = total - trashed;
    let running = sessions
        .iter()
        .filter(|session| !session.trashed && session.state == "running")
        .count();
    let starting = sessions
        .iter()
        .filter(|session| !session.trashed && session.state == "starting")
        .count();
    let stopped = sessions
        .iter()
        .filter(|session| !session.trashed && session.state == "stopped")
        .count();
    let failed = sessions
        .iter()
        .filter(|session| !session.trashed && session.state == "failed")
        .count();
    let max_sessions = 8_usize;
    Json(json!({
        "counts": {
            "total": total,
            "active": active,
            "trashed": trashed,
            "running": running,
            "starting": starting,
            "stopped": stopped,
            "failed": failed,
        },
        "max_sessions": max_sessions,
        "available_slots": max_sessions.saturating_sub(active),
        "healthy": true,
        "detail": "Supervisor is healthy",
    }))
    .into_response()
}

async fn fake_list(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw_query): RawQuery,
) -> Response {
    fake.record(&method, &uri, &[]);
    let include_trashed = match parse_bool_query(raw_query.as_deref(), "include_trashed") {
        Ok(value) => value.unwrap_or(false),
        Err(message) => return error_response(StatusCode::BAD_REQUEST, "invalid_query", &message),
    };
    let inner = fake.lock();
    let sessions: Vec<Value> = inner
        .sessions
        .iter()
        .filter(|session| include_trashed || !session.trashed)
        .map(FakeSession::summary_json)
        .collect();
    let count = sessions.len();
    Json(json!({ "sessions": sessions, "count": count })).into_response()
}

async fn fake_create(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    fake.record(&method, &uri, &body);
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid JSON body",
            )
        }
    };
    let Some(object) = payload.as_object() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        );
    };
    let allowed = [
        "id",
        "slug",
        "display_name",
        "meeting_tags",
        "folder_path",
        "config",
        "desired_state",
        "auto_start",
    ];
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("unknown field {key}"),
        );
    }
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let valid_id = !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        })
        && id
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric())
        && id
            .chars()
            .last()
            .is_some_and(|character| character.is_ascii_alphanumeric());
    if !valid_id {
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "invalid session id",
        );
    }
    let mut inner = fake.lock();
    if inner.sessions.iter().any(|session| session.id == id) {
        return error_response(StatusCode::CONFLICT, "conflict", "duplicate session id");
    }
    let slug = object
        .get("slug")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| id.to_ascii_lowercase().replace('_', "-"));
    if inner.sessions.iter().any(|session| session.slug == slug) {
        return error_response(StatusCode::CONFLICT, "conflict", "duplicate session slug");
    }
    let display_name = object
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let tags = object
        .get("meeting_tags")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|tags| !tags.is_empty())
        .unwrap_or_else(|| vec![id.clone()]);
    let auto_start = object
        .get("auto_start")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    inner.password_counter += 1;
    let password = format!("otp-secret-{}", inner.password_counter);
    inner.next_pid += 1;
    let pid = if auto_start {
        Some(inner.next_pid)
    } else {
        None
    };
    let mut session = FakeSession::new(&id, &slug);
    session.display_name = display_name;
    session.meeting_tags = tags;
    session.state = if auto_start { "running" } else { "stopped" }.to_owned();
    session.desired_state = "running".to_owned();
    session.pid = pid;
    if let Some(config) = object.get("config").and_then(Value::as_object) {
        if let Some(meeting) = config.get("meeting").and_then(Value::as_object) {
            if let Some(title) = meeting.get("title").and_then(Value::as_str) {
                session.settings["meeting"]["title"] = json!(title);
            }
        }
    }
    let summary = session.summary_json();
    let share_path = format!("/{slug}/");
    let share_url = format!("https://mirko.example.test/{slug}/");
    inner.sessions.push(session);
    no_store_json(
        StatusCode::CREATED,
        json!({
            "session": summary,
            "password": password,
            "share_path": share_path,
            "share_url": share_url,
            "started": auto_start,
            "start_error": null,
        }),
    )
}

async fn fake_get(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake.record(&method, &uri, &[]);
    let inner = fake.lock();
    match inner.find(&id_or_slug) {
        Some(index) => Json(inner.sessions[index].record_json()).into_response(),
        None => not_found_response(&id_or_slug),
    }
}

async fn fake_patch(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    fake.record(&method, &uri, &body);
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid JSON body",
            )
        }
    };
    let Some(object) = payload.as_object() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        );
    };
    for key in ["id", "slug", "meeting_tags", "folder_path"] {
        if object.contains_key(key) {
            return error_response(
                StatusCode::CONFLICT,
                "conflict",
                &format!("session field {key} is immutable after creation"),
            );
        }
    }
    for key in object.keys() {
        if !matches!(key.as_str(), "settings" | "lineage_views" | "display_name") {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("unknown field {key}"),
            );
        }
    }
    let mut inner = fake.lock();
    let Some(index) = inner.find(&id_or_slug) else {
        return not_found_response(&id_or_slug);
    };
    if inner.sessions[index].id == "invalid-session" {
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "invalid settings patch",
        );
    }
    if let Some(settings) = object.get("settings").and_then(Value::as_object) {
        for key in ["id", "slug", "meeting_tags", "folder_path"] {
            if settings.contains_key(key) {
                return error_response(
                    StatusCode::CONFLICT,
                    "conflict",
                    &format!("immutable settings field: {key}"),
                );
            }
        }
        if let Some(meeting) = settings.get("meeting").and_then(Value::as_object) {
            for (key, value) in meeting {
                inner.sessions[index].settings["meeting"][key] = value.clone();
            }
        }
    }
    if let Some(display_name) = object.get("display_name") {
        inner.sessions[index].display_name = match display_name {
            Value::String(value) => Some(value.clone()),
            Value::Null => None,
            _ => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "display_name must be a string or null",
                )
            }
        };
    }
    if let Some(lineage_views) = object.get("lineage_views") {
        inner.sessions[index].settings["ui"]["lineage_views"] = lineage_views.clone();
    }
    let session = inner.sessions[index].clone();
    let restarted = session.id != "restart-fail";
    let restart_error = if restarted {
        None
    } else {
        Some("spawn failed: fake".to_owned())
    };
    Json(json!({
        "session": session.summary_json(),
        "settings": session.settings,
        "restarted": restarted,
        "restart_error": restart_error,
    }))
    .into_response()
}

async fn fake_session_status(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake.record(&method, &uri, &[]);
    let inner = fake.lock();
    match inner.find(&id_or_slug) {
        Some(index) => Json(inner.sessions[index].status_json()).into_response(),
        None => not_found_response(&id_or_slug),
    }
}

async fn fake_logs(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    fake.record(&method, &uri, &[]);
    let limit = match parse_limit_query(raw_query.as_deref()) {
        Ok(limit) => limit,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, "invalid_query", &message),
    };
    let inner = fake.lock();
    match inner.find(&id_or_slug) {
        Some(index) => Json(inner.sessions[index].logs_json(limit)).into_response(),
        None => not_found_response(&id_or_slug),
    }
}

async fn fake_reset(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake.record(&method, &uri, &[]);
    let mut inner = fake.lock();
    let Some(index) = inner.find(&id_or_slug) else {
        return not_found_response(&id_or_slug);
    };
    if inner.sessions[index].id == "reset-fail" {
        return error_response(
            StatusCode::CONFLICT,
            "conflict",
            "credential reset conflict",
        );
    }
    inner.password_counter += 1;
    let password = format!("otp-secret-{}", inner.password_counter);
    let session = inner.sessions[index].summary_json();
    let slug = inner.sessions[index].slug.clone();
    no_store_json(
        StatusCode::OK,
        json!({
            "session": session,
            "password": password,
            "share_path": format!("/{slug}/"),
            "share_url": format!("https://mirko.example.test/{slug}/"),
            "restarted": true,
            "restart_error": null,
        }),
    )
}

async fn fake_lifecycle(
    fake: FakeSupervisor,
    method: Method,
    uri: axum::http::Uri,
    id_or_slug: String,
    action: &'static str,
) -> Response {
    fake.record(&method, &uri, &[]);
    let mut inner = fake.lock();
    let Some(index) = inner.find(&id_or_slug) else {
        return not_found_response(&id_or_slug);
    };
    if inner.sessions[index].id == "busy" {
        return error_response(StatusCode::LOCKED, "locked", "session busy");
    }
    if inner.sessions[index].trashed {
        return error_response(StatusCode::CONFLICT, "conflict", "session is trashed");
    }
    inner.next_pid += 1;
    let pid = inner.next_pid;
    match action {
        "start" => {
            inner.sessions[index].state = "running".to_owned();
            inner.sessions[index].desired_state = "running".to_owned();
            inner.sessions[index].pid = Some(pid);
        }
        "stop" => {
            inner.sessions[index].state = "stopped".to_owned();
            inner.sessions[index].desired_state = "stopped".to_owned();
            inner.sessions[index].pid = None;
        }
        "restart" => {
            inner.sessions[index].state = "running".to_owned();
            inner.sessions[index].desired_state = "running".to_owned();
            inner.sessions[index].restart_count += 1;
            inner.sessions[index].pid = Some(pid);
        }
        "retry" => {
            inner.sessions[index].state = "starting".to_owned();
            inner.sessions[index].desired_state = "running".to_owned();
        }
        _ => {}
    }
    Json(inner.sessions[index].record_json()).into_response()
}

async fn fake_start(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_lifecycle(fake, method, uri, id_or_slug, "start").await
}

async fn fake_stop(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_lifecycle(fake, method, uri, id_or_slug, "stop").await
}

async fn fake_restart(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_lifecycle(fake, method, uri, id_or_slug, "restart").await
}

async fn fake_retry(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_lifecycle(fake, method, uri, id_or_slug, "retry").await
}

async fn fake_delete(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake.record(&method, &uri, &[]);
    let mut inner = fake.lock();
    let Some(index) = inner.find(&id_or_slug) else {
        return not_found_response(&id_or_slug);
    };
    if inner.sessions[index].trashed {
        return error_response(
            StatusCode::CONFLICT,
            "conflict",
            "session is already trashed",
        );
    }
    let id = inner.sessions[index].id.clone();
    inner.sessions[index].trashed = true;
    inner.sessions[index].state = "trashed".to_owned();
    inner.sessions[index].desired_state = "stopped".to_owned();
    inner.sessions[index].pid = None;
    inner.sessions[index].trashed_at = Some("2026-12-22T11:00:00Z".to_owned());
    let summary = inner.sessions[index].summary_json();
    Json(json!({
        "session": summary,
        "original_path": format!("/sessions/{id}"),
        "trash_path": format!("/trash/{id}"),
        "trashed_at": "2026-12-22T11:00:00Z",
        "stop_hook_called": false,
    }))
    .into_response()
}

async fn fake_purge(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
    body: Bytes,
) -> Response {
    fake.record(&method, &uri, &body);
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid JSON body",
            )
        }
    };
    let Some(object) = payload.as_object() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        );
    };
    if let Some(key) = object.keys().find(|key| key.as_str() != "confirmation") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("unknown field {key}"),
        );
    }
    let confirmation = object
        .get("confirmation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut inner = fake.lock();
    let Some(index) = inner.find(&id_or_slug) else {
        return not_found_response(&id_or_slug);
    };
    let session = inner.sessions[index].clone();
    if confirmation != session.slug {
        return error_response(
            StatusCode::CONFLICT,
            "confirmation_mismatch",
            "confirmation does not match session slug",
        );
    }
    if !session.trashed {
        return error_response(
            StatusCode::CONFLICT,
            "conflict",
            "session must be trashed before purge",
        );
    }
    inner.sessions.remove(index);
    Json(json!({
        "session_id": session.id,
        "slug": session.slug,
        "purged_at": "2026-12-22T12:00:00Z",
        "trash_path": format!("/trash/{}", session.id),
        "folder_removed": true,
        "counts": {"files": 2, "directories": 1, "symlinks": 0},
        "warnings": [],
    }))
    .into_response()
}

async fn fake_trigger(
    fake: FakeSupervisor,
    method: Method,
    uri: axum::http::Uri,
    id_or_slug: String,
    operation: &'static str,
) -> Response {
    fake.record(&method, &uri, &[]);
    let inner = fake.lock();
    let Some(index) = inner.find(&id_or_slug) else {
        return not_found_response(&id_or_slug);
    };
    let session = &inner.sessions[index];
    if session.id == "operation-fail" {
        return error_response(
            StatusCode::BAD_GATEWAY,
            "operation_failed",
            "session operation failed: admin transport",
        );
    }
    if session.id == "internal-error" {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal supervisor error: fake",
        );
    }
    if session.id == "unavailable-session" {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "session operation unavailable: fake",
        );
    }
    if session.trashed {
        return error_response(StatusCode::CONFLICT, "conflict", "session is trashed");
    }
    Json(json!({
        "session_id": session.id,
        "slug": session.slug,
        "operation": operation,
        "result": {"queued": true},
    }))
    .into_response()
}

async fn fake_sync(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_trigger(fake, method, uri, id_or_slug, "sync").await
}

async fn fake_finalize(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_trigger(fake, method, uri, id_or_slug, "finalize").await
}

async fn fake_fetch(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_trigger(fake, method, uri, id_or_slug, "fetch").await
}

async fn fake_export(
    State(fake): State<FakeSupervisor>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(id_or_slug): AxumPath<String>,
) -> Response {
    fake_trigger(fake, method, uri, id_or_slug, "export").await
}

fn fake_router(fake: FakeSupervisor) -> Router {
    Router::new()
        .route("/internal/v1/meetings/status", route_get(fake_status))
        .route(
            "/internal/v1/meetings/sessions",
            route_get(fake_list).post(fake_create),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}",
            route_get(fake_get).patch(fake_patch).delete(fake_delete),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/status",
            route_get(fake_session_status),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/logs",
            route_get(fake_logs),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/reset-credential",
            route_post(fake_reset),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/start",
            route_post(fake_start),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/stop",
            route_post(fake_stop),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/restart",
            route_post(fake_restart),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/retry",
            route_post(fake_retry),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/purge",
            route_post(fake_purge),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/sync",
            route_post(fake_sync),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/finalize",
            route_post(fake_finalize),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/fetch",
            route_post(fake_fetch),
        )
        .route(
            "/internal/v1/meetings/sessions/{id}/export",
            route_post(fake_export),
        )
        .with_state(fake)
}

struct FakePeer {
    shutdown: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl FakePeer {
    async fn stop(mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for FakePeer {
    fn drop(&mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

struct TestEnv {
    _dir: TempDir,
    peer: FakePeer,
    fake: FakeSupervisor,
    _hub: RoleApp,
    router: Router,
    hub_state: PathBuf,
}

impl TestEnv {
    async fn shutdown(self) {
        let TestEnv { peer, .. } = self;
        peer.stop().await;
    }
}

fn write_secret(root: &Path) -> PathBuf {
    let path = root.join("operator.token");
    fs::write(&path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
    path
}

fn hub_config(root: &Path, supervisor_socket: Option<&Path>, with_public_url: bool) -> Config {
    let secret = write_secret(root);
    let state_dir = root.join("hub-state");
    let run_dir = root.join("hub-run");
    fs::create_dir_all(&state_dir).expect("hub state dir");
    fs::create_dir_all(&run_dir).expect("hub run dir");
    let mut toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state_dir.display(),
        run_dir.join("public.sock").display(),
        run_dir.join("internal.sock").display(),
        secret.display()
    );
    if with_public_url {
        toml.push_str("\n[hub]\nmirko_public_url = \"https://mirko.example.test\"\n");
    }
    if let Some(socket) = supervisor_socket {
        toml.push_str(&format!(
            "\n[hub.peers]\nsupervisor = \"{}\"\n",
            socket.display()
        ));
    }
    Config::from_toml_str(&toml).expect("valid hub config")
}

async fn setup_env() -> TestEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let socket = root.join("supervisor.sock");
    let fake = FakeSupervisor::new();
    let listener = UnixListener::bind(&socket).expect("bind supervisor socket");
    let (sender, receiver) = oneshot::channel::<()>();
    let router = fake_router(fake.clone());
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = receiver.await;
            })
            .await;
    });
    let peer = FakePeer {
        shutdown: Some(sender),
        join: Some(join),
    };
    let config = hub_config(root, Some(&socket), true);
    let hub_state = config.state_dir.clone();
    let hub = build_role_app(config).expect("build hub app");
    let router = hub.public.clone().expect("hub public router");
    TestEnv {
        _dir: dir,
        peer,
        fake,
        _hub: hub,
        router,
        hub_state,
    }
}

fn seed_basic(fake: &FakeSupervisor) {
    let mut alpha = FakeSession::new("SA3_130", "sa3-130");
    alpha.display_name = Some("SA3 #130".to_owned());
    alpha.meeting_tags = vec!["SA3_130".to_owned(), "SA3".to_owned()];
    alpha.state = "running".to_owned();
    alpha.desired_state = "running".to_owned();
    alpha.pid = Some(4100);
    alpha.settings = json!({
        "meeting": {"id": "SA3_130", "title": "SA3 #130"},
        "ui": {"lineage_views": []}
    });
    alpha.log_tail = "session started\nhealth ok\n".to_owned();
    fake.seed(alpha);

    let mut trashed = FakeSession::new("SA3_131", "sa3-131");
    trashed.trashed = true;
    trashed.state = "trashed".to_owned();
    trashed.desired_state = "stopped".to_owned();
    trashed.trashed_at = Some("2026-12-22T09:00:00Z".to_owned());
    fake.seed(trashed);
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .expect("GET")
}

fn post_form(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .expect("POST form")
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router request");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

async fn get_text(router: &Router, path: &str) -> (StatusCode, HeaderMap, String) {
    let (status, headers, body) = send(router, get(path)).await;
    (
        status,
        headers,
        String::from_utf8(body).expect("utf-8 body"),
    )
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    serde_urlencoded::to_string(pairs).expect("encode form")
}

#[derive(Default)]
struct CookieJar {
    values: HashMap<String, String>,
}

impl CookieJar {
    fn absorb(&mut self, headers: &HeaderMap) {
        for value in headers.get_all(header::SET_COOKIE) {
            let text = value.to_str().expect("ascii set-cookie");
            let pair = text.split(';').next().expect("cookie pair").trim();
            let (name, value) = pair.split_once('=').expect("cookie name=value");
            let cleared = text
                .to_ascii_lowercase()
                .split(';')
                .any(|part| part.trim() == "max-age=0");
            if value.is_empty() || cleared {
                self.values.remove(name);
            } else {
                self.values.insert(name.to_owned(), value.to_owned());
            }
        }
    }

    fn header_value(&self) -> Option<String> {
        if self.values.is_empty() {
            return None;
        }
        Some(
            self.values
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn request_with_jar(method: &str, uri: &str, body: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("form request")
}

fn get_with_jar(uri: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).expect("GET")
}

fn api_request(
    method: &str,
    uri: &str,
    jar: &CookieJar,
    csrf_header: Option<&str>,
    body: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(token) = csrf_header {
        builder = builder.header("x-csrf-token", token);
    }
    builder
        .body(Body::from(body.unwrap_or("").to_owned()))
        .expect("API request")
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("csrf hidden field") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

fn extract_otp(html: &str) -> String {
    let marker = "id=\"mirko-otp\">";
    let start = html.find(marker).expect("otp marker") + marker.len();
    let end = start + html[start..].find("</code>").expect("otp end");
    html[start..end].to_owned()
}

fn extract_location(headers: &HeaderMap) -> String {
    headers
        .get(header::LOCATION)
        .expect("Location header")
        .to_str()
        .expect("ascii location")
        .to_owned()
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("valid JSON body")
}

fn assert_error_body(body: &[u8], expected_code: &str) -> Value {
    let value = json_body(body);
    assert_eq!(value["error"], expected_code);
    assert!(value["message"].is_string(), "message field required");
    let message = value["message"].as_str().expect("message string");
    assert!(message.chars().count() <= 1000, "message must be bounded");
    value
}

async fn login_operator(router: &Router, jar: &mut CookieJar) -> String {
    let (status, headers, body) = get_text(router, "/login?next=/meetings").await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    let csrf = extract_csrf(&body);
    let request = request_with_jar(
        "POST",
        "/login",
        &encode_form(&[
            ("token", OPERATOR_TOKEN),
            ("_csrf", &csrf),
            ("next", "/meetings"),
        ]),
        jar,
    );
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);
    let (status, headers, body) = send(router, get_with_jar("/login?next=/meetings", jar)).await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    extract_csrf(&String::from_utf8(body).expect("login html"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hub_mirko_requires_operator_and_renders_status_sessions_detail_and_nav() {
    let env = setup_env().await;
    seed_basic(&env.fake);

    // Unauthenticated pages redirect to login with next.
    let (status, headers, _) = send(&env.router, get("/meetings")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/login?next=%2Fmeetings");
    let (status, headers, _) = send(&env.router, get("/meetings/sessions/sa3-130")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        extract_location(&headers),
        "/login?next=%2Fmeetings%2Fsessions%2Fsa3-130"
    );
    // Unauthenticated API returns 401 JSON.
    let anonymous = CookieJar::default();
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/meetings/status", &anonymous, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_body(&body, "unauthorized");

    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    let (status, _, body) = send(&env.router, get_with_jar("/meetings", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("meetings html");
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("main id=\"main\""));
    assert!(html.contains("<a href=\"/meetings\" aria-current=\"page\">Meetings</a>"));
    assert!(html.contains("href=\"/activity\""));
    assert!(!html.contains("<script>"));
    assert!(!html.contains(" style="));
    assert!(!html.contains("onclick="));
    assert!(!html.contains("onload="));

    // Supervisor status summary.
    assert!(html.contains("Supervisor status"));
    assert!(html.contains(">healthy</span>"));
    assert!(html.contains("Supervisor is healthy"));
    assert!(html.contains("Total sessions"));
    assert!(html.contains("Slots"));
    assert!(html.contains("7 available of 8"));

    // Sessions table with all expected columns and links.
    assert!(html.contains("<caption>Mirko sessions"));
    assert!(html.contains("<th scope=\"col\">State</th>"));
    assert!(html.contains("SA3_130"));
    assert!(html.contains("sa3-130"));
    assert!(html.contains("SA3 #130"));
    assert!(html.contains("SA3_130, SA3"));
    assert!(html.contains(">running</span>"));
    assert!(html.contains("<td>running</td>"));
    assert!(html.contains("<td>4100</td>"));
    assert!(html.contains("https://mirko.example.test/sa3-130/"));
    assert!(html.contains("href=\"/meetings/sessions/sa3-130\""));
    assert!(html.contains(">routable</td>"));
    assert!(html.contains("sa3-131"));
    assert!(html.contains(">trashed</span>"));
    assert!(html.contains("href=\"/meetings/sessions/sa3-131\""));

    // Create form with labels, csrf, fields and checkbox.
    assert!(html.contains("action=\"/meetings/sessions\""));
    assert!(html.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));
    assert!(html.contains("name=\"id\""));
    assert!(html.contains("name=\"slug\""));
    assert!(html.contains("name=\"display_name\""));
    assert!(html.contains("name=\"meeting_tags\""));
    assert!(html.contains("name=\"config\""));
    assert!(html.contains("name=\"auto_start\""));
    assert!(html.contains(">Create session</button>"));

    // Detail page: status/health/logs/settings and all action forms.
    let (status, _, body) = send(
        &env.router,
        get_with_jar("/meetings/sessions/SA3_130", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail = String::from_utf8(body).expect("detail html");
    assert!(detail.contains("Session <code>SA3_130</code>"));
    assert!(detail.contains("Status and health"));
    assert!(detail.contains("Session state is healthy"));
    assert!(detail.contains("session started"));
    assert!(detail.contains("health ok"));
    assert!(detail.contains("Settings summary"));
    assert!(detail.contains("SA3 #130"));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/start\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/stop\""));
    assert!(detail.contains("data-confirm=\"Stop this session?\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/restart\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/retry\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/sync\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/finalize\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/fetch\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/export\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/edit\""));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/reset-credential\""));
    assert!(detail.contains("data-confirm=\"Reset this session's credential?"));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/delete\""));
    assert!(detail.contains("Move this session to trash?"));
    assert!(detail.contains("central mail is not touched"));
    assert!(detail.contains("action=\"/meetings/sessions/sa3-130/purge\""));
    assert!(detail.contains("Permanently purge this session?"));
    assert!(detail.contains("Type the exact session slug <code>sa3-130</code>"));
    assert!(detail.contains("Shared central mail is retained"));
    assert!(detail.contains("name=\"confirmation\""));
    assert!(detail.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));

    // Unknown and invalid sessions are 404 pages; invalid API ids are 400.
    let (status, _, missing) = send(
        &env.router,
        get_with_jar("/meetings/sessions/unknown-one", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let missing = String::from_utf8(missing).expect("404 html");
    assert!(missing.contains("Not found"));
    assert!(missing.contains("session not found"));
    let (status, _, _) = send(
        &env.router,
        get_with_jar("/meetings/sessions/bad..id", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/meetings/sessions/bad..id", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_session_id");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions/unknown-one",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_body(&body, "not_found");

    // Hub never touched files outside the supervisor API.
    let requests = env.fake.requests();
    assert!(!requests.is_empty());
    assert!(requests
        .iter()
        .all(|request| request.path.starts_with("/internal/v1/meetings")));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mirko_unavailable_without_or_with_unreachable_supervisor_peer() {
    // No supervisor peer configured.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let config = hub_config(root, None, true);
    let hub = build_role_app(config).expect("hub app");
    let router = hub.public.clone().expect("hub router");
    let mut jar = CookieJar::default();
    let _csrf = login_operator(&router, &mut jar).await;
    let (status, _, body) = send(&router, get_with_jar("/meetings", &jar)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Meetings supervisor not configured"));
    assert!(html.contains("[hub.peers] supervisor"));
    let (status, _, body) = send(
        &router,
        api_request("GET", "/api/v1/meetings/status", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");

    // Configured socket missing.
    let dir2 = tempfile::tempdir().expect("tempdir");
    let root2 = dir2.path();
    let missing_socket = root2.join("missing-supervisor.sock");
    let config = hub_config(root2, Some(&missing_socket), true);
    let hub = build_role_app(config).expect("hub app");
    let router = hub.public.clone().expect("hub router");
    let mut jar = CookieJar::default();
    let _csrf = login_operator(&router, &mut jar).await;
    let (status, _, body) = send(&router, get_with_jar("/meetings", &jar)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Meetings supervisor unavailable"));
    assert!(html.contains("internal socket is reachable"));
    let (status, _, body) = send(
        &router,
        api_request("GET", "/api/v1/meetings/sessions", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");
    let (status, _, body) = send(
        &router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions/sa3-130/status",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");
}

#[tokio::test]
async fn hub_mirko_create_shows_otp_once_and_never_leaks_it() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    let form = encode_form(&[
        ("_csrf", &csrf),
        ("id", "SA3_132"),
        ("slug", "sa3-132"),
        ("display_name", "SA3 <132> & \"extra\""),
        ("meeting_tags", "SA3_132, SA3"),
        (
            "config",
            r#"{"meeting":{"id":"SA3_132","title":"Created title"}}"#,
        ),
        ("auto_start", "true"),
    ]);
    let (status, headers, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    assert_eq!(headers.get(header::PRAGMA).expect("pragma"), "no-cache");
    assert!(headers.get(header::LOCATION).is_none());
    let html = String::from_utf8(body).expect("result html");
    let otp = extract_otp(&html);
    assert!(otp.starts_with("otp-secret-"));
    assert_eq!(html.matches(&otp).count(), 1, "OTP must be shown once");
    assert!(html.contains("Session created"));
    assert!(html.contains("shown only once and cannot be recovered"));
    assert!(html.contains("SA3 &lt;132&gt; &amp; &quot;extra&quot;"));
    assert!(!html.contains("SA3 <132>"));
    assert!(html.contains("https://mirko.example.test/sa3-132/"));
    assert!(html.contains("<dt>Started</dt><dd>yes</dd>"));
    assert!(html.contains("href=\"/meetings/sessions/sa3-132\""));
    assert!(!html.contains("<script>alert"));

    // The upstream request carries the exact fields and no CSRF token.
    let create_request = env
        .fake
        .requests()
        .into_iter()
        .find(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/sessions"
        })
        .expect("create request recorded");
    assert!(!create_request.body.contains("_csrf"));
    let sent: Value = serde_json::from_str(&create_request.body).expect("create JSON");
    assert_eq!(sent["id"], "SA3_132");
    assert_eq!(sent["slug"], "sa3-132");
    assert_eq!(sent["auto_start"], true);
    assert_eq!(sent["meeting_tags"], json!(["SA3_132", "SA3"]));
    assert_eq!(sent["config"]["meeting"]["title"], "Created title");

    // OTP never appears in list, detail, API responses, events or URLs.
    let (_, _, list) = send(&env.router, get_with_jar("/meetings", &jar)).await;
    let list = String::from_utf8(list).expect("list html");
    assert!(list.contains("SA3_132"));
    assert!(!list.contains(&otp));
    let (_, _, detail) = send(
        &env.router,
        get_with_jar("/meetings/sessions/sa3-132", &jar),
    )
    .await;
    let detail = String::from_utf8(detail).expect("detail html");
    assert!(detail.contains("Created title"));
    assert!(!detail.contains(&otp));
    for path in [
        "/api/v1/meetings/sessions",
        "/api/v1/meetings/sessions?include_trashed=true",
        "/api/v1/meetings/sessions/sa3-132",
        "/api/v1/meetings/sessions/sa3-132/status",
        "/api/v1/meetings/sessions/sa3-132/logs",
        "/api/v1/meetings/status",
    ] {
        let (status, _, body) = send(&env.router, api_request("GET", path, &jar, None, None)).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(
            !String::from_utf8_lossy(&body).contains(&otp),
            "OTP leaked in {path}"
        );
    }
    let hub_runtime = env._hub.state.hub().expect("hub runtime").clone();
    let events = tokio::task::spawn_blocking(move || {
        hub_runtime
            .query_events(&glue_web::EventQuery::default())
            .expect("query events")
    })
    .await
    .expect("event task");
    for event in events {
        assert!(!event.payload.to_string().contains(&otp));
    }
    assert!(!env.hub_state.to_string_lossy().contains(&otp));

    // Malformed config JSON is rejected without an upstream create request.
    let before = env.fake.requests().len();
    let bad_form = encode_form(&[("_csrf", &csrf), ("id", "SA3_133"), ("config", "{not json")]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions", &bad_form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let html = String::from_utf8(body).expect("error html");
    assert!(html.contains("Invalid request"));
    assert!(html.contains("config must be valid JSON"));
    assert_eq!(env.fake.requests().len(), before);

    // Duplicate create returns the supervisor conflict in the page.
    let duplicate = encode_form(&[("_csrf", &csrf), ("id", "SA3_132")]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions", &duplicate, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let html = String::from_utf8(body).expect("conflict html");
    assert!(html.contains("Conflict"));
    assert!(html.contains("duplicate session id"));

    // XSS in create result display name is escaped.
    let xss = encode_form(&[
        ("_csrf", &csrf),
        ("id", "XSS_CREATE"),
        ("slug", "xss-create"),
        ("display_name", "<script>alert(4)</script>"),
    ]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions", &xss, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("result html");
    assert!(html.contains("&lt;script&gt;alert(4)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(4)"));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mirko_edit_lifecycle_triggers_reset_delete_and_purge_flow() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    // Decoy central mail file must never be touched by the Hub.
    let central_mail = env._dir.path().join("central-mail.mbox");
    fs::write(
        &central_mail,
        b"From: colleague@example.test\nSubject: [SA3_130] hello\n",
    )
    .expect("write mail decoy");

    // Create a session to exercise edit/reset/delete/purge.
    let create = encode_form(&[
        ("_csrf", &csrf),
        ("id", "SA3_132"),
        ("slug", "sa3-132"),
        ("display_name", "Original"),
    ]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions", &create, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_otp = extract_otp(&String::from_utf8(body).expect("create html"));

    // Edit: settings + display name, restart result shown on the detail page.
    let edit = encode_form(&[
        ("_csrf", &csrf),
        ("display_name", "Renamed"),
        ("settings", r#"{"meeting":{"title":"Updated title"}}"#),
    ]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_132/edit", &edit, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail = String::from_utf8(body).expect("edit detail html");
    assert!(detail.contains("Session updated and restarted."));
    assert!(detail.contains("Renamed"));
    assert!(detail.contains("Updated title"));
    let patch = env
        .fake
        .requests()
        .into_iter()
        .find(|request| request.method == "PATCH")
        .expect("patch recorded");
    assert!(!patch.body.contains("_csrf"));
    let patch_json: Value = serde_json::from_str(&patch.body).expect("patch JSON");
    assert_eq!(patch_json["display_name"], "Renamed");
    assert_eq!(patch_json["settings"]["meeting"]["title"], "Updated title");

    // Lineage views edit also succeeds.
    let lineage = encode_form(&[
        ("_csrf", &csrf),
        (
            "lineage_views",
            r#"{"views":[{"id":"v1","label":"Main"}],"active_id":"v1"}"#,
        ),
    ]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_132/edit", &lineage, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(body)
        .expect("lineage detail")
        .contains("Session updated and restarted."));

    // Both settings and lineage views are rejected locally.
    let both = encode_form(&[
        ("_csrf", &csrf),
        ("settings", "{}"),
        ("lineage_views", "{}"),
    ]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_132/edit", &both, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8(body)
        .expect("both error")
        .contains("either settings JSON or lineage views JSON"));

    // Immutable fields rejected by supervisor are shown as a conflict.
    let immutable = encode_form(&[("_csrf", &csrf), ("settings", r#"{"id":"other"}"#)]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_132/edit", &immutable, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let html = String::from_utf8(body).expect("immutable error");
    assert!(html.contains("Conflict"));
    assert!(html.contains("immutable"));

    // Restart failure is visible in the edit result banner.
    let mut restart_fail = FakeSession::new("restart-fail", "restart-fail");
    restart_fail.state = "running".to_owned();
    restart_fail.pid = Some(4200);
    env.fake.seed(restart_fail);
    let edit_fail = encode_form(&[("_csrf", &csrf), ("display_name", "Still renamed")]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/meetings/sessions/restart-fail/edit",
            &edit_fail,
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("restart fail detail");
    assert!(html.contains("restart failed: spawn failed: fake"));

    // Lifecycle actions redirect with allow-listed notices.
    for (action, notice, expected_path) in [
        (
            "start",
            "session_started",
            "/internal/v1/meetings/sessions/SA3_130/start",
        ),
        (
            "stop",
            "session_stopped",
            "/internal/v1/meetings/sessions/SA3_130/stop",
        ),
        (
            "restart",
            "session_restarted",
            "/internal/v1/meetings/sessions/SA3_130/restart",
        ),
        (
            "retry",
            "session_retried",
            "/internal/v1/meetings/sessions/SA3_130/retry",
        ),
    ] {
        let body = encode_form(&[("_csrf", &csrf)]);
        let (status, headers, _) = send(
            &env.router,
            request_with_jar(
                "POST",
                &format!("/meetings/sessions/SA3_130/{action}"),
                &body,
                &jar,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{action}");
        assert_eq!(
            extract_location(&headers),
            format!("/meetings/sessions/sa3-130?notice={notice}")
        );
        let (status, _, page) = send(
            &env.router,
            get_with_jar(&format!("/meetings/sessions/sa3-130?notice={notice}"), &jar),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let page = String::from_utf8(page).expect("detail notice");
        assert!(page.contains("notice"), "{action}");
        assert!(env
            .fake
            .requests()
            .iter()
            .any(|request| request.method == "POST" && request.path == expected_path));
    }

    // Trashed session lifecycle is rejected with a conflict page.
    let body = encode_form(&[("_csrf", &csrf)]);
    let (status, _, page) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/sa3-131/start", &body, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(String::from_utf8(page)
        .expect("conflict")
        .contains("session is trashed"));

    // Triggers redirect with notices and record the operation suffix.
    for (action, notice) in [
        ("sync", "sync_triggered"),
        ("finalize", "finalize_triggered"),
        ("fetch", "fetch_triggered"),
        ("export", "export_triggered"),
    ] {
        let body = encode_form(&[("_csrf", &csrf)]);
        let (status, headers, _) = send(
            &env.router,
            request_with_jar(
                "POST",
                &format!("/meetings/sessions/SA3_130/{action}"),
                &body,
                &jar,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{action}");
        assert_eq!(
            extract_location(&headers),
            format!("/meetings/sessions/sa3-130?notice={notice}")
        );
        assert!(env.fake.requests().iter().any(|request| {
            request.method == "POST"
                && request.path == format!("/internal/v1/meetings/sessions/SA3_130/{action}")
        }));
    }

    // Trigger failure maps to a 502 page.
    let mut op_fail = FakeSession::new("operation-fail", "operation-fail");
    op_fail.state = "running".to_owned();
    env.fake.seed(op_fail);
    let body = encode_form(&[("_csrf", &csrf)]);
    let (status, _, page) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/meetings/sessions/operation-fail/sync",
            &body,
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let page = String::from_utf8(page).expect("operation fail page");
    assert!(page.contains("Session operation failed"));
    assert!(page.contains("session operation failed: admin transport"));

    // Reset credential: new OTP shown once with no-store; old password gone.
    let reset_body = encode_form(&[("_csrf", &csrf)]);
    let (status, headers, body) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/meetings/sessions/sa3-132/reset-credential",
            &reset_body,
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    assert_eq!(headers.get(header::PRAGMA).expect("pragma"), "no-cache");
    assert!(headers.get(header::LOCATION).is_none());
    let html = String::from_utf8(body).expect("reset html");
    let new_otp = extract_otp(&html);
    assert_ne!(new_otp, first_otp);
    assert_eq!(html.matches(&new_otp).count(), 1);
    assert!(html.contains("Credential reset"));
    assert!(html.contains("previous password has been invalidated"));
    assert!(html.contains("shown only once and cannot be recovered"));
    assert!(html.contains("https://mirko.example.test/sa3-132/"));
    let (_, _, list) = send(&env.router, get_with_jar("/meetings", &jar)).await;
    assert!(!String::from_utf8(list).expect("list").contains(&new_otp));
    let (_, _, detail) = send(
        &env.router,
        get_with_jar("/meetings/sessions/sa3-132", &jar),
    )
    .await;
    assert!(!String::from_utf8(detail)
        .expect("detail")
        .contains(&new_otp));

    // Delete moves the session to trash.
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/meetings/sessions/SA3_132/delete",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        extract_location(&headers),
        "/meetings?notice=session_deleted"
    );
    assert!(env.fake.requests().iter().any(|request| {
        request.method == "DELETE" && request.path == "/internal/v1/meetings/sessions/SA3_132"
    }));
    assert!(env.fake.session_exists("SA3_132"));
    let (status, _, list) = send(
        &env.router,
        get_with_jar("/meetings?notice=session_deleted", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = String::from_utf8(list).expect("list after delete");
    assert!(list.contains("moved to trash"));
    assert!(list.contains("shared central mail was not touched"));

    // Purge double confirmation: wrong or missing confirmation never reaches
    // the supervisor purge route.
    let purge_posts = |fake: &FakeSupervisor| {
        fake.requests()
            .into_iter()
            .filter(|request| request.method == "POST" && request.path.ends_with("/purge"))
            .collect::<Vec<_>>()
    };
    let wrong = encode_form(&[("_csrf", &csrf), ("confirmation", "wrong-slug")]);
    let (status, _, page) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_132/purge", &wrong, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let page = String::from_utf8(page).expect("mismatch page");
    assert!(page.contains("Conflict"));
    assert!(page.contains("exactly match the session slug"));
    assert!(purge_posts(&env.fake).is_empty());
    assert!(env.fake.session_exists("SA3_132"));

    let missing = encode_form(&[("_csrf", &csrf)]);
    let (status, _, _) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_132/purge", &missing, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(purge_posts(&env.fake).is_empty());
    assert!(env.fake.session_exists("SA3_132"));

    // Active session with exact slug is rejected by the supervisor and stays.
    let active = encode_form(&[("_csrf", &csrf), ("confirmation", "sa3-130")]);
    let (status, _, page) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_130/purge", &active, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(String::from_utf8(page)
        .expect("active purge page")
        .contains("must be trashed before purge"));
    assert!(env.fake.session_exists("SA3_130"));
    assert_eq!(
        purge_posts(&env.fake).len(),
        1,
        "active purge attempt forwarded"
    );

    // Exact slug on a trashed session forwards the exact confirmation.
    let exact = encode_form(&[("_csrf", &csrf), ("confirmation", "sa3-132")]);
    let (status, headers, _) = send(
        &env.router,
        request_with_jar("POST", "/meetings/sessions/SA3_132/purge", &exact, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        extract_location(&headers),
        "/meetings?notice=session_purged"
    );
    let posts = purge_posts(&env.fake);
    assert_eq!(posts.len(), 2);
    let purge_json: Value = serde_json::from_str(&posts[1].body).expect("purge JSON");
    assert_eq!(purge_json["confirmation"], "sa3-132");
    assert!(!env.fake.session_exists("SA3_132"));
    let (status, _, list) = send(
        &env.router,
        get_with_jar("/meetings?notice=session_purged", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(list)
        .expect("list after purge")
        .contains("Shared central mail was not touched"));

    // Central mail decoy is unchanged and every upstream path stayed internal.
    assert_eq!(
        fs::read(&central_mail).expect("read mail decoy"),
        b"From: colleague@example.test\nSubject: [SA3_130] hello\n"
    );
    assert!(env
        .fake
        .requests()
        .iter()
        .all(|request| request.path.starts_with("/internal/v1/meetings")));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mirko_csrf_auth_rejections_for_forms_and_api() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let anonymous = CookieJar::default();

    // Anonymous form mutation -> 401 and no upstream call.
    let (status, _, body) = send(
        &env.router,
        post_form("/meetings/sessions", "id=SA3_200&_csrf=whatever"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_body(&body, "unauthorized");
    assert!(env.fake.requests().is_empty());

    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    // Logged-in form mutations with missing or wrong CSRF -> 403, no upstream.
    for (path, form) in [
        ("/meetings/sessions", "id=SA3_200".to_owned()),
        ("/meetings/sessions", "_csrf=wrong&id=SA3_200".to_owned()),
        ("/meetings/sessions/sa3-130/start", "".to_owned()),
        ("/meetings/sessions/sa3-130/start", "_csrf=wrong".to_owned()),
        (
            "/meetings/sessions/sa3-130/reset-credential",
            "_csrf=wrong".to_owned(),
        ),
        (
            "/meetings/sessions/sa3-130/delete",
            "_csrf=wrong".to_owned(),
        ),
        (
            "/meetings/sessions/sa3-130/purge",
            "_csrf=wrong&confirmation=sa3-130".to_owned(),
        ),
        (
            "/meetings/sessions/sa3-130/edit",
            "_csrf=wrong&display_name=x".to_owned(),
        ),
    ] {
        let (status, _, body) =
            send(&env.router, request_with_jar("POST", path, &form, &jar)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert_error_body(&body, "forbidden");
    }
    assert!(env.fake.requests().is_empty());

    // API reads and mutations without auth -> 401.
    for (method, path, body) in [
        ("GET", "/api/v1/meetings/status", None),
        ("GET", "/api/v1/meetings/sessions", None),
        (
            "POST",
            "/api/v1/meetings/sessions",
            Some(r#"{"id":"API_X"}"#),
        ),
        ("PATCH", "/api/v1/meetings/sessions/sa3-130", Some("{}")),
        ("DELETE", "/api/v1/meetings/sessions/sa3-130", None),
        ("POST", "/api/v1/meetings/sessions/sa3-130/start", None),
    ] {
        let (status, _, body) = send(
            &env.router,
            api_request(method, path, &anonymous, Some("whatever"), body),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_error_body(&body, "unauthorized");
    }
    assert!(env.fake.requests().is_empty());

    // API mutations with missing/wrong CSRF -> 403, no upstream.
    for (method, path, header, body) in [
        (
            "POST",
            "/api/v1/meetings/sessions",
            None,
            Some(r#"{"id":"API_X"}"#),
        ),
        (
            "POST",
            "/api/v1/meetings/sessions",
            Some("wrong"),
            Some(r#"{"id":"API_X"}"#),
        ),
        (
            "POST",
            "/api/v1/meetings/sessions",
            None,
            Some(r#"{"id":"API_X","_csrf":"wrong"}"#),
        ),
        (
            "PATCH",
            "/api/v1/meetings/sessions/sa3-130",
            None,
            Some("{}"),
        ),
        ("DELETE", "/api/v1/meetings/sessions/sa3-130", None, None),
        (
            "POST",
            "/api/v1/meetings/sessions/sa3-130/reset-credential",
            Some("wrong"),
            None,
        ),
        (
            "POST",
            "/api/v1/meetings/sessions/sa3-130/purge",
            Some("wrong"),
            Some(r#"{"confirmation":"sa3-130"}"#),
        ),
    ] {
        let (status, _, body) =
            send(&env.router, api_request(method, path, &jar, header, body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_error_body(&body, "forbidden");
    }
    assert!(env.fake.requests().is_empty());

    // Header CSRF works for API create and JSON `_csrf` is accepted and stripped.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            Some(&csrf),
            Some(r#"{"id":"API_HEADER","slug":"api-header"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(json_body(&body)["password"].is_string());
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            None,
            Some(&format!(
                r#"{{"_csrf":"{csrf}","id":"API_BODY","slug":"api-body"}}"#
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(json_body(&body)["password"].is_string());
    let create_bodies: Vec<String> = env
        .fake
        .requests()
        .into_iter()
        .filter(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/sessions"
        })
        .map(|request| request.body)
        .collect();
    assert_eq!(create_bodies.len(), 2);
    for body in create_bodies {
        assert!(!body.contains("_csrf"));
    }

    // JSON `_csrf` works for body-less API mutations too.
    let (status, _, _) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/api-header/start",
            &jar,
            None,
            Some(&format!(r#"{{"_csrf":"{csrf}"}}"#)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        &env.router,
        api_request(
            "DELETE",
            "/api/v1/meetings/sessions/api-header",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mirko_json_api_mirrors_supervisor_and_maps_errors() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    // Status and list.
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/meetings/status", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload = json_body(&body);
    assert_eq!(payload["healthy"], true);
    assert_eq!(payload["counts"]["total"], 2);
    assert_eq!(payload["counts"]["trashed"], 1);
    assert_eq!(payload["available_slots"], 7);

    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/meetings/sessions", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload = json_body(&body);
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["sessions"][0]["id"], "SA3_130");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions?include_trashed=true",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 2);
    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions?include_trashed=maybe",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_query");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions?unknown=1",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_query");

    // Create: success with no-store OTP, validation errors, malformed and oversize.
    let (status, headers, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            Some(&csrf),
            Some(r#"{"id":"API_1","slug":"api-1","display_name":"API one","meeting_tags":["API_1"],"auto_start":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    assert_eq!(headers.get(header::PRAGMA).expect("pragma"), "no-cache");
    assert!(headers.get(header::LOCATION).is_none());
    let created = json_body(&body);
    let otp = created["password"].as_str().expect("password").to_owned();
    assert!(otp.starts_with("otp-secret-"));
    assert_eq!(created["session"]["id"], "API_1");
    assert_eq!(created["share_path"], "/api-1/");
    assert_eq!(created["share_url"], "https://mirko.example.test/api-1/");
    assert_eq!(created["started"], true);

    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            Some(&csrf),
            Some(r#"{"id":"API_1"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "conflict");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            Some(&csrf),
            Some(r#"{"id":"bad id!"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_body(&body, "validation_failed");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            Some(&csrf),
            Some("{not json"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            Some(&csrf),
            Some("[1,2,3]"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    let oversize = format!(
        r#"{{"id":"BIG","padding":"{}"}}"#,
        "x".repeat(MAX_MIRKO_JSON_BODY_BYTES)
    );
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions",
            &jar,
            Some(&csrf),
            Some(&oversize),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_error_body(&body, "payload_too_large");

    // Get/edit/status/logs.
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/meetings/sessions/api-1", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["slug"], "api-1");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/meetings/sessions/api-1",
            &jar,
            Some(&csrf),
            Some(r#"{"display_name":"API renamed"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let edited = json_body(&body);
    assert_eq!(edited["session"]["display_name"], "API renamed");
    assert_eq!(edited["restarted"], true);
    let patch = env
        .fake
        .requests()
        .into_iter()
        .find(|request| request.method == "PATCH")
        .expect("patch recorded");
    assert!(!patch.body.contains("_csrf"));
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/meetings/sessions/api-1",
            &jar,
            Some(&csrf),
            Some(r#"{"id":"other"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "conflict");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/meetings/sessions/unknown-one",
            &jar,
            Some(&csrf),
            Some("{}"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_body(&body, "not_found");
    let mut invalid = FakeSession::new("invalid-session", "invalid-session");
    invalid.state = "running".to_owned();
    env.fake.seed(invalid);
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/meetings/sessions/invalid-session",
            &jar,
            Some(&csrf),
            Some(r#"{"display_name":"x"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_body(&body, "validation_failed");

    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions/api-1/status",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_json = json_body(&body);
    assert_eq!(status_json["health"]["ok"], true);
    assert_eq!(status_json["counts"]["tdocs"], 3);
    assert!(!body
        .windows(otp.len())
        .any(|window| window == otp.as_bytes()));

    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions/api-1/logs?limit=5",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let logs = json_body(&body);
    assert_eq!(logs["limit"], 5);
    assert!(logs["tail"].as_str().expect("tail").chars().count() <= 5);
    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions/api-1/logs?limit=0",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_query");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions/api-1/logs?limit=bad",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_query");

    // Reset credential: no-store OTP, not leaked afterwards.
    let (status, headers, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/api-1/reset-credential",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    let reset = json_body(&body);
    let reset_otp = reset["password"].as_str().expect("password").to_owned();
    assert_ne!(reset_otp, otp);
    assert_eq!(reset["restarted"], true);
    let (_, _, list) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/meetings/sessions?include_trashed=true",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert!(!String::from_utf8_lossy(&list).contains(&reset_otp));
    assert!(!String::from_utf8_lossy(&list).contains(&otp));

    // Lifecycle and triggers.
    for action in ["start", "stop", "restart", "retry"] {
        let (status, _, body) = send(
            &env.router,
            api_request(
                "POST",
                &format!("/api/v1/meetings/sessions/api-1/{action}"),
                &jar,
                Some(&csrf),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{action}");
        assert_eq!(json_body(&body)["slug"], "api-1");
    }
    let mut busy = FakeSession::new("busy", "busy");
    busy.state = "running".to_owned();
    env.fake.seed(busy);
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/busy/start",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_error_body(&body, "locked");
    for operation in ["sync", "finalize", "fetch", "export"] {
        let (status, _, body) = send(
            &env.router,
            api_request(
                "POST",
                &format!("/api/v1/meetings/sessions/api-1/{operation}"),
                &jar,
                Some(&csrf),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{operation}");
        assert_eq!(json_body(&body)["operation"], operation);
    }
    let mut op_fail = FakeSession::new("operation-fail", "operation-fail");
    op_fail.state = "running".to_owned();
    env.fake.seed(op_fail);
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/operation-fail/sync",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_error_body(&body, "operation_failed");
    for (id, expected_status, expected_code) in [
        (
            "internal-error",
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
        ),
        (
            "unavailable-session",
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        ),
    ] {
        let mut session = FakeSession::new(id, id);
        session.state = "running".to_owned();
        env.fake.seed(session);
        let (status, _, body) = send(
            &env.router,
            api_request(
                "POST",
                &format!("/api/v1/meetings/sessions/{id}/sync"),
                &jar,
                Some(&csrf),
                None,
            ),
        )
        .await;
        assert_eq!(status, expected_status, "{id}");
        assert_error_body(&body, expected_code);
    }

    // Purge: mismatch/missing never reaches supervisor purge; exact works.
    let purge_posts = |fake: &FakeSupervisor| {
        fake.requests()
            .into_iter()
            .filter(|request| request.method == "POST" && request.path.ends_with("/purge"))
            .collect::<Vec<_>>()
    };
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/api-1/purge",
            &jar,
            Some(&csrf),
            Some(r#"{"confirmation":"wrong"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "confirmation_mismatch");
    assert!(purge_posts(&env.fake).is_empty());
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/api-1/purge",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "confirmation_mismatch");
    assert!(purge_posts(&env.fake).is_empty());
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/api-1/purge",
            &jar,
            Some(&csrf),
            Some(r#"{"confirmation":"api-1"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "conflict");
    assert!(env.fake.session_exists("api-1"));
    assert_eq!(
        purge_posts(&env.fake).len(),
        1,
        "active purge attempt forwarded"
    );
    let (status, _, _) = send(
        &env.router,
        api_request(
            "DELETE",
            "/api/v1/meetings/sessions/api-1",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/meetings/sessions/api-1/purge",
            &jar,
            Some(&csrf),
            Some(r#"{"confirmation":"api-1"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["slug"], "api-1");
    let posts = purge_posts(&env.fake);
    assert_eq!(posts.len(), 2);
    let purge_json: Value = serde_json::from_str(&posts[1].body).expect("purge JSON");
    assert_eq!(purge_json["confirmation"], "api-1");
    assert!(!env.fake.session_exists("api-1"));
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/meetings/sessions/api-1", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_body(&body, "not_found");

    assert!(env
        .fake
        .requests()
        .iter()
        .all(|request| request.path.starts_with("/internal/v1/meetings")));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mirko_escapes_dynamic_text_and_allow_lists_notices() {
    let env = setup_env().await;
    let mut xss = FakeSession::new("xss-session", "xss-session");
    xss.display_name = Some("<script>alert(\"x\")</script>".to_owned());
    xss.meeting_tags = vec!["<img src=x onerror=alert(1)>".to_owned()];
    xss.state = "failed".to_owned();
    xss.last_error = Some("<svg onload=alert(2)>".to_owned());
    xss.log_tail = "<script>alert(3)</script>\n".to_owned();
    xss.settings = json!({
        "meeting": {"id": "xss-session", "title": "<b>bold</b>"},
        "ui": {"lineage_views": []}
    });
    env.fake.seed(xss);

    let mut jar = CookieJar::default();
    let _csrf = login_operator(&env.router, &mut jar).await;

    let (status, _, body) = send(&env.router, get_with_jar("/meetings", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let list = String::from_utf8(body).expect("list html");
    assert!(!list.contains("<script>alert"));
    assert!(!list.contains("<img src=x onerror"));
    assert!(!list.contains("<svg onload"));
    assert!(list.contains("&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;"));
    assert!(list.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(list.contains("&lt;svg onload=alert(2)&gt;"));

    let (status, _, body) = send(
        &env.router,
        get_with_jar("/meetings/sessions/xss-session", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail = String::from_utf8(body).expect("detail html");
    assert!(!detail.contains("<script>alert"));
    assert!(!detail.contains("<svg onload"));
    assert!(!detail.contains("<b>bold</b>"));
    assert!(detail.contains("&lt;script&gt;alert(3)&lt;/script&gt;"));
    assert!(detail.contains("&lt;svg onload=alert(2)&gt;"));
    assert!(detail.contains("&lt;b&gt;bold&lt;/b&gt;"));

    // Notice tokens are allow-listed; arbitrary text is never reflected.
    let (status, _, body) = send(
        &env.router,
        get_with_jar("/meetings?notice=%3Cscript%3Ealert(9)%3C%2Fscript%3E", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = String::from_utf8(body).expect("notice html");
    assert!(!list.contains("alert(9)"));
    assert!(!list.contains("role=\"status\""));
    let (status, _, body) = send(
        &env.router,
        get_with_jar("/meetings?notice=session_deleted", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = String::from_utf8(body).expect("allow-listed notice html");
    assert!(list.contains("Session moved to trash."));
    assert!(list.contains("shared central mail was not touched"));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mirko_stopped_peer_becomes_unavailable_without_panicking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let socket = root.join("supervisor.sock");
    let fake = FakeSupervisor::new();
    let listener = UnixListener::bind(&socket).expect("bind supervisor socket");
    let (sender, receiver) = oneshot::channel::<()>();
    let router = fake_router(fake.clone());
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = receiver.await;
            })
            .await;
    });
    let peer = FakePeer {
        shutdown: Some(sender),
        join: Some(join),
    };
    let config = hub_config(root, Some(&socket), true);
    let hub = build_role_app(config).expect("hub app");
    let router = hub.public.clone().expect("hub router");
    let mut jar = CookieJar::default();
    let _csrf = login_operator(&router, &mut jar).await;

    // Sanity: reachable before stopping.
    let (status, _, _) = send(&router, get_with_jar("/meetings", &jar)).await;
    assert_eq!(status, StatusCode::OK);

    peer.stop().await;

    let (status, _, body) = send(&router, get_with_jar("/meetings", &jar)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(body).expect("unavailable html");
    assert!(html.contains("Meetings supervisor unavailable"));
    let (status, _, body) = send(
        &router,
        api_request("GET", "/api/v1/meetings/status", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");
}
