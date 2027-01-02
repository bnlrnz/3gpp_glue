//! Offline integration tests for the Hub operator shared-mail sources UI and
//! JSON API (`hub_mail`).
//!
//! A fake supervisor Unix-socket server records every upstream request and
//! returns deterministic mail JSON/errors. No real process, network,
//! supervisor database, mail store or mailbox file is touched.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, Path as AxumPath, RawQuery, State};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get as route_get, post as route_post};
use axum::{Json, Router};
use glue_core::config::Config;
use glue_web::hub_mail::MAX_MAIL_JSON_BODY_BYTES;
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-hub-mail-test-token";
const BASE_TIME: &str = "2026-12-22T10:00:00Z";
const UNREFERENCED_DIGEST: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// ---------------------------------------------------------------------------
// Fake supervisor peer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    body: String,
}

#[derive(Debug, Clone)]
struct FakeSource {
    name: String,
    kind: String,
    path: String,
    enabled: bool,
    last_error: Option<String>,
    config_revision: i64,
}

impl FakeSource {
    fn new(name: &str, kind: &str, path: &str) -> Self {
        Self {
            name: name.to_owned(),
            kind: kind.to_owned(),
            path: path.to_owned(),
            enabled: true,
            last_error: None,
            config_revision: 1,
        }
    }

    fn json(&self) -> Value {
        json!({
            "name": self.name.as_str(),
            "kind": self.kind.as_str(),
            "path": self.path.as_str(),
            "enabled": self.enabled,
            "created_at": BASE_TIME,
            "updated_at": BASE_TIME,
            "last_scan_at": BASE_TIME,
            "last_success_at": if self.last_error.is_some() { Value::Null } else { json!(BASE_TIME) },
            "last_error": self.last_error.as_deref(),
            "config_revision": self.config_revision,
        })
    }

    fn health_json(&self) -> Value {
        json!({
            "name": self.name.as_str(),
            "enabled": self.enabled,
            "kind": self.kind.as_str(),
            "healthy": self.last_error.is_none(),
            "last_scan_at": BASE_TIME,
            "last_success_at": if self.last_error.is_some() { Value::Null } else { json!(BASE_TIME) },
            "last_error": self.last_error.as_deref(),
            "config_revision": self.config_revision,
        })
    }
}

struct FakeInner {
    sources: Vec<FakeSource>,
    requests: Vec<RecordedRequest>,
    worker_running: bool,
    warnings: Vec<String>,
}

impl FakeInner {
    fn find_source(&self, name: &str) -> Option<usize> {
        self.sources.iter().position(|source| source.name == name)
    }
}

#[derive(Clone)]
struct FakeMail {
    inner: Arc<Mutex<FakeInner>>,
}

impl FakeMail {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeInner {
                sources: Vec::new(),
                requests: Vec::new(),
                worker_running: false,
                warnings: vec!["Central mail store has unreferenced blobs.".to_owned()],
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

    fn seed_source(&self, source: FakeSource) {
        self.lock().sources.push(source);
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.lock().requests.clone()
    }

    fn set_warnings(&self, warnings: Vec<String>) {
        self.lock().warnings = warnings;
    }
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": code, "message": message }))).into_response()
}

fn special_error(name: &str) -> Option<Response> {
    match name {
        "bad-request" => Some(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid mail source request: fake",
        )),
        "too-large" => Some(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "mail payload too large: fake",
        )),
        "internal-error" => Some(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal mail error: fake",
        )),
        "unavailable" => Some(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "mail service unavailable: fake",
        )),
        _ => None,
    }
}

fn storage_json() -> Value {
    json!({
        "messages": 12,
        "tags": 18,
        "occurrences": 20,
        "raw_blobs": 10,
        "body_blobs": 9,
        "raw_bytes": 12345,
        "body_bytes": 6789,
        "total_blob_bytes": 19134,
        "sources": 2,
        "source_files": 3,
    })
}

fn health_json(state: &FakeInner) -> Value {
    let failing_sources: Vec<String> = state
        .sources
        .iter()
        .filter(|source| source.last_error.is_some())
        .map(|source| source.name.clone())
        .collect();
    let healthy = failing_sources.is_empty();
    let degraded_reasons: Vec<String> = failing_sources
        .iter()
        .map(|name| format!("source {name} is failing"))
        .collect();
    let source_health: Vec<Value> = state.sources.iter().map(FakeSource::health_json).collect();
    json!({
        "status": if healthy { "healthy" } else { "degraded" },
        "healthy": healthy,
        "degraded_reasons": degraded_reasons,
        "warnings": state.warnings.clone(),
        "health_errors": [],
        "store_dir": "/var/lib/glue/mail",
        "scan_interval_secs": 60,
        "worker_running": state.worker_running,
        "config_revision": "rev-1",
        "sources_total": state.sources.len(),
        "sources_enabled": state.sources.iter().filter(|source| source.enabled).count(),
        "failing_sources": failing_sources,
        "sources": source_health,
        "storage": storage_json(),
        "blob_health": {
            "contents_verified": false,
            "referenced_raw": 10,
            "referenced_body": 9,
            "missing": 0,
            "corrupt": Value::Null,
            "unreferenced": 1,
            "unreferenced_bytes": 100,
            "stored_files": 20,
            "stored_bytes": 19234,
        },
        "last_verification": {
            "verified_at": "2026-12-22T08:00:00Z",
            "healthy": true,
            "referenced_raw": 10,
            "referenced_body": 9,
            "missing": 0,
            "corrupt": 0,
            "unreferenced": 1,
            "stored_files": 20,
            "stored_bytes": 19234,
        },
        "last_verification_error": Value::Null,
        "last_reload_at": "2026-12-22T09:00:00Z",
        "last_reload_changed": true,
        "last_reload_error": Value::Null,
        "last_cycle_at": "2026-12-22T09:30:00Z",
        "last_cycle_finished_at": "2026-12-22T09:31:00Z",
        "last_cycle_success": true,
        "last_cycle_error": Value::Null,
        "checked_at": BASE_TIME,
    })
}

fn sources_response_json(state: &FakeInner) -> Value {
    let sources: Vec<Value> = state.sources.iter().map(FakeSource::json).collect();
    let count = sources.len();
    json!({
        "sources": sources,
        "count": count,
        "config_revision": "rev-1",
        "reloaded_at": "2026-12-22T09:00:00Z",
    })
}

fn reload_outcome_json(state: &FakeInner) -> Value {
    let sources: Vec<Value> = state.sources.iter().map(FakeSource::json).collect();
    let source_count = sources.len();
    let enabled_count = state.sources.iter().filter(|source| source.enabled).count();
    json!({
        "changed": true,
        "previous_revision": "rev-1",
        "current_revision": "rev-2",
        "sources": sources,
        "source_count": source_count,
        "enabled_count": enabled_count,
        "reloaded_at": BASE_TIME,
    })
}

fn ingest_result_json(name: &str) -> Value {
    json!({
        "source_name": name,
        "kind": "mbox",
        "path": "/var/mail/primary.mbox",
        "config_revision": 1,
        "examined": 5,
        "messages_seen": 5,
        "new_messages": 2,
        "deduplicated_messages": 3,
        "occurrences_added": 2,
        "tags_indexed": 2,
        "recovered_messages": 0,
        "skipped_messages": 0,
        "deferred_partial_messages": 0,
        "unchanged_files": 0,
        "reset_files": [],
        "reset_file_count": 0,
        "warnings": [],
        "warning_count": 0,
        "errors": [],
        "error_count": 0,
        "cursor_updated": true,
        "success": true,
    })
}

fn scan_cycle_json(state: &FakeInner) -> Value {
    json!({
        "started_at": BASE_TIME,
        "finished_at": BASE_TIME,
        "reload": reload_outcome_json(state),
        "ingest": {
            "results": [],
            "sources_processed": 1,
            "sources_succeeded": 1,
            "sources_failed": 0,
            "examined": 5,
            "new_messages": 2,
            "deduplicated_messages": 3,
            "occurrences_added": 2,
            "tags_indexed": 2,
            "recovered_messages": 0,
            "skipped_messages": 0,
            "warning_count": 0,
            "error_count": 0,
            "warnings": [],
            "errors": [],
            "all_succeeded": true,
        },
        "success": true,
        "error": Value::Null,
    })
}

fn source_files_json(name: &str, limit: usize) -> Value {
    json!({
        "source": name,
        "files": [{
            "source_name": name,
            "file_key": "primary.mbox",
            "inode": 42,
            "size_bytes": 2048,
            "mtime_ns": 123456789,
            "prefix_sha256": "abc123",
            "last_complete_offset": 2048,
            "status": "ok",
            "error": Value::Null,
            "updated_at": BASE_TIME,
        }],
        "count": 1,
        "total": 1,
        "limit": limit,
        "truncated": false,
    })
}

fn message_json() -> Value {
    json!({
        "seq": 1,
        "raw_sha256": "rawdigest",
        "body_sha256": "bodydigest",
        "message_id": "<msg-1@example.test>",
        "subject": "Re: [SA3_130] agenda",
        "normalized_subject": "re: [sa3_130] agenda",
        "from_addr": "alice@example.test",
        "to_addrs": "bob@example.test",
        "cc_addrs": Value::Null,
        "date_utc": "2026-12-21T10:00:00Z",
        "references": [],
        "in_reply_to": Value::Null,
        "parse_status": "ok",
        "size_bytes": 512,
        "ingested_at": BASE_TIME,
    })
}

fn message_tags_json() -> Value {
    json!([{
        "raw_sha256": "rawdigest",
        "tag_raw": "SA3_130",
        "tag_norm": "sa3_130",
        "ordinal": 0,
        "is_first": true,
    }])
}

fn messages_list_json() -> Value {
    json!({
        "messages": [{
            "message": message_json(),
            "tags": message_tags_json(),
        }],
        "count": 1,
        "limit": 100,
        "after_seq": Value::Null,
        "next_after_seq": 1,
        "has_more": false,
    })
}

fn message_detail_json() -> Value {
    json!({
        "message": message_json(),
        "tags": message_tags_json(),
        "occurrences": [{
            "seq": 1,
            "raw_sha256": "rawdigest",
            "source_name": "primary",
            "file_key": "primary.mbox",
            "message_key": "<msg-1@example.test>",
            "discovered_at": BASE_TIME,
        }],
    })
}

fn verify_report_json() -> Value {
    json!({
        "verified_at": BASE_TIME,
        "healthy": true,
        "storage": storage_json(),
        "verification": {
            "referenced_raw": 10,
            "referenced_body": 9,
            "missing": [],
            "corrupt": [],
            "unreferenced": [UNREFERENCED_DIGEST],
            "stored_files": 20,
            "stored_bytes": 19234,
        },
    })
}

fn prune_report_json(dry_run: bool, cutoff: &str) -> Value {
    json!({
        "dry_run": dry_run,
        "cutoff": cutoff,
        "messages_deleted": 4,
        "tags_deleted": 5,
        "occurrences_deleted": 6,
        "blobs_deleted": 2,
        "bytes_freed": 2048,
        "invalid_timestamps_retained": 1,
        "blob_errors": ["blob warning: fake"],
        "remaining_storage": storage_json(),
        "storage_error": Value::Null,
        "completed_at": BASE_TIME,
    })
}

fn orphans_report_json(dry_run: bool) -> Value {
    json!({
        "dry_run": dry_run,
        "blobs_deleted": 2,
        "bytes_freed": 300,
        "blob_errors": [],
        "remaining_storage": storage_json(),
        "storage_error": Value::Null,
        "completed_at": BASE_TIME,
    })
}

fn valid_source_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && !name.eq_ignore_ascii_case("all")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn valid_source_kind(kind: &str) -> bool {
    matches!(kind, "mbox" | "eml" | "thunderbird")
}

fn valid_source_path(path: &str) -> bool {
    !path.trim().is_empty()
        && path.starts_with('/')
        && !path.contains('\0')
        && !path.split('/').any(|part| part == "..")
}

async fn fake_health(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    let inner = fake.lock();
    Json(health_json(&inner)).into_response()
}

async fn fake_sources_list(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    let inner = fake.lock();
    Json(sources_response_json(&inner)).into_response()
}

async fn fake_source_get(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(name): AxumPath<String>,
) -> Response {
    fake.record(&method, &uri, &[]);
    if let Some(response) = special_error(&name) {
        return response;
    }
    let inner = fake.lock();
    match inner.find_source(&name) {
        Some(index) => Json(inner.sources[index].json()).into_response(),
        None => error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("mail source not found: {name}"),
        ),
    }
}

async fn fake_source_add(
    State(fake): State<FakeMail>,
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
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "name" | "kind" | "path" | "enabled"))
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("unknown field {key}"),
        );
    }
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing field name",
        );
    };
    let Some(kind) = object.get("kind").and_then(Value::as_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing field kind",
        );
    };
    let Some(path) = object.get("path").and_then(Value::as_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing field path",
        );
    };
    let enabled = match object.get("enabled") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "enabled must be a boolean",
            )
        }
    };
    if !valid_source_name(name) {
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "invalid mail source name",
        );
    }
    if !valid_source_kind(kind) {
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "invalid mail source kind",
        );
    }
    if !valid_source_path(path) {
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "invalid mail source path",
        );
    }
    let mut inner = fake.lock();
    if inner.sources.iter().any(|source| source.name == name) {
        return error_response(
            StatusCode::CONFLICT,
            "conflict",
            "duplicate mail source name",
        );
    }
    if inner.sources.iter().any(|source| source.path == path) {
        return error_response(
            StatusCode::CONFLICT,
            "conflict",
            "duplicate mail source path",
        );
    }
    let source = FakeSource {
        name: name.to_owned(),
        kind: kind.to_owned(),
        path: path.to_owned(),
        enabled,
        last_error: None,
        config_revision: 1,
    };
    let json = source.json();
    inner.sources.push(source);
    (StatusCode::CREATED, Json(json)).into_response()
}

async fn fake_source_patch(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(name): AxumPath<String>,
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
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "kind" | "path" | "enabled"))
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("unknown field {key}"),
        );
    }
    if object.is_empty() {
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "at least one of kind, path or enabled is required",
        );
    }
    let mut inner = fake.lock();
    let Some(index) = inner.find_source(&name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("mail source not found: {name}"),
        );
    };
    let mut kind_update = None;
    if let Some(value) = object.get("kind") {
        let Some(kind) = value.as_str() else {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "kind must be a string",
            );
        };
        if !valid_source_kind(kind) {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_failed",
                "invalid mail source kind",
            );
        }
        kind_update = Some(kind.to_owned());
    }
    let mut path_update = None;
    if let Some(value) = object.get("path") {
        let Some(path) = value.as_str() else {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "path must be a string",
            );
        };
        if !valid_source_path(path) {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_failed",
                "invalid mail source path",
            );
        }
        path_update = Some(path.to_owned());
    }
    let mut enabled_update = None;
    if let Some(value) = object.get("enabled") {
        let Some(enabled) = value.as_bool() else {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "enabled must be a boolean",
            );
        };
        enabled_update = Some(enabled);
    }
    let source = &mut inner.sources[index];
    if let Some(kind) = kind_update {
        source.kind = kind;
    }
    if let Some(path) = path_update {
        source.path = path;
    }
    if let Some(enabled) = enabled_update {
        source.enabled = enabled;
    }
    source.config_revision += 1;
    let json = source.json();
    Json(json).into_response()
}

async fn fake_source_delete(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(name): AxumPath<String>,
) -> Response {
    fake.record(&method, &uri, &[]);
    let mut inner = fake.lock();
    let Some(index) = inner.find_source(&name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("mail source not found: {name}"),
        );
    };
    let source = inner.sources.remove(index);
    Json(source.json()).into_response()
}

async fn fake_reload(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    let inner = fake.lock();
    Json(reload_outcome_json(&inner)).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct FakeScanQuery {
    source: Option<String>,
}

async fn fake_scan(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    fake.record(&method, &uri, &body);
    let query_source = match raw_query
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        None => None,
        Some(raw) => match serde_urlencoded::from_str::<FakeScanQuery>(raw) {
            Ok(query) => query.source,
            Err(_) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_query",
                    "invalid query string",
                )
            }
        },
    };
    let payload: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "invalid JSON body",
                )
            }
        }
    };
    let Some(object) = payload.as_object() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object",
        );
    };
    if let Some(key) = object.keys().find(|key| key.as_str() != "source") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("unknown field {key}"),
        );
    }
    let body_source = match object.get("source") {
        None | Some(Value::Null) => None,
        Some(Value::String(source)) => Some(source.clone()),
        Some(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "source must be a string",
            )
        }
    };
    let target = match (query_source, body_source) {
        (Some(_), Some(_)) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "source must be supplied either as query or JSON body, not both",
            )
        }
        (Some(source), None) | (None, Some(source)) => Some(source),
        (None, None) => None,
    };
    if let Some(source) = &target {
        if let Some(response) = special_error(source) {
            return response;
        }
    }
    let inner = fake.lock();
    match target {
        Some(source) => {
            if inner.find_source(&source).is_none() {
                return error_response(StatusCode::NOT_FOUND, "not_found", "mail source not found");
            }
            Json(json!({
                "mode": "source",
                "source": ingest_result_json(&source),
            }))
            .into_response()
        }
        None => Json(json!({
            "mode": "all",
            "cycle": scan_cycle_json(&inner),
        }))
        .into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct FakeFilesQuery {
    limit: Option<String>,
}

async fn fake_source_files(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(name): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    fake.record(&method, &uri, &[]);
    let limit = match raw_query
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        None => 100,
        Some(raw) => match serde_urlencoded::from_str::<FakeFilesQuery>(raw) {
            Ok(query) => match query.limit {
                None => 100,
                Some(raw) => match raw.trim().parse::<usize>() {
                    Ok(limit) if (1..=500).contains(&limit) => limit,
                    _ => {
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_query",
                            "limit must be between 1 and 500",
                        )
                    }
                },
            },
            Err(_) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_query",
                    "invalid query string",
                )
            }
        },
    };
    let inner = fake.lock();
    if inner.find_source(&name).is_none() {
        return error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("mail source not found: {name}"),
        );
    }
    Json(source_files_json(&name, limit)).into_response()
}

async fn fake_messages_list(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    Json(messages_list_json()).into_response()
}

async fn fake_message_get(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    AxumPath(seq): AxumPath<String>,
) -> Response {
    fake.record(&method, &uri, &[]);
    if seq == "1" {
        Json(message_detail_json()).into_response()
    } else {
        error_response(StatusCode::NOT_FOUND, "not_found", "mail message not found")
    }
}

async fn fake_verify_storage(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    Json(verify_report_json()).into_response()
}

async fn fake_prune(
    State(fake): State<FakeMail>,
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
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "cutoff" | "dry_run" | "confirm"))
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("unknown field {key}"),
        );
    }
    let confirm = object
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !confirm {
        return error_response(
            StatusCode::CONFLICT,
            "confirmation_required",
            "mail prune requires explicit operator confirmation",
        );
    }
    let cutoff = match object.get("cutoff").and_then(Value::as_str) {
        Some(cutoff)
            if !cutoff.trim().is_empty()
                && chrono::DateTime::parse_from_rfc3339(cutoff).is_ok() =>
        {
            cutoff.to_owned()
        }
        _ => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_failed",
                "cutoff is required and must be an RFC 3339 timestamp",
            )
        }
    };
    let dry_run = object
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Json(prune_report_json(dry_run, &cutoff)).into_response()
}

async fn fake_prune_orphans(
    State(fake): State<FakeMail>,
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
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "dry_run" | "confirm"))
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("unknown field {key}"),
        );
    }
    let confirm = object
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !confirm {
        return error_response(
            StatusCode::CONFLICT,
            "confirmation_required",
            "orphan blob prune requires explicit operator confirmation",
        );
    }
    let dry_run = object
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Json(orphans_report_json(dry_run)).into_response()
}

async fn fake_worker_start(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    let mut inner = fake.lock();
    inner.worker_running = true;
    Json(json!({ "worker_running": inner.worker_running })).into_response()
}

async fn fake_worker_stop(
    State(fake): State<FakeMail>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response {
    fake.record(&method, &uri, &[]);
    let mut inner = fake.lock();
    inner.worker_running = false;
    Json(json!({ "worker_running": inner.worker_running })).into_response()
}

fn fake_router(fake: FakeMail) -> Router {
    Router::new()
        .route("/internal/v1/meetings/mail/health", route_get(fake_health))
        .route(
            "/internal/v1/meetings/mail/sources",
            route_get(fake_sources_list).post(fake_source_add),
        )
        .route(
            "/internal/v1/meetings/mail/sources/{name}",
            route_get(fake_source_get)
                .patch(fake_source_patch)
                .delete(fake_source_delete),
        )
        .route(
            "/internal/v1/meetings/mail/sources/{name}/files",
            route_get(fake_source_files),
        )
        .route("/internal/v1/meetings/mail/reload", route_post(fake_reload))
        .route("/internal/v1/meetings/mail/scan", route_post(fake_scan))
        .route(
            "/internal/v1/meetings/mail/messages",
            route_get(fake_messages_list),
        )
        .route(
            "/internal/v1/meetings/mail/messages/{seq}",
            route_get(fake_message_get),
        )
        .route(
            "/internal/v1/meetings/mail/verify-storage",
            route_post(fake_verify_storage),
        )
        .route("/internal/v1/meetings/mail/prune", route_post(fake_prune))
        .route(
            "/internal/v1/meetings/mail/prune/orphans",
            route_post(fake_prune_orphans),
        )
        .route(
            "/internal/v1/meetings/mail/worker/start",
            route_post(fake_worker_start),
        )
        .route(
            "/internal/v1/meetings/mail/worker/stop",
            route_post(fake_worker_stop),
        )
        .with_state(fake)
}

// ---------------------------------------------------------------------------
// Test environment and HTTP helpers
// ---------------------------------------------------------------------------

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
    fake: FakeMail,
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

fn hub_config(root: &Path, supervisor_socket: Option<&Path>) -> Config {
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
    let fake = FakeMail::new();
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
    let config = hub_config(root, Some(&socket));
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

fn seed_basic(fake: &FakeMail) {
    let mut primary = FakeSource::new("primary", "mbox", "/var/mail/primary.mbox");
    primary.config_revision = 2;
    fake.seed_source(primary);

    let mut archive = FakeSource::new("archive", "thunderbird", "/var/mail/thunderbird");
    archive.enabled = false;
    archive.config_revision = 3;
    fake.seed_source(archive);
}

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
    let (status, headers, body) = get_text(router, "/login?next=/mail").await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    let csrf = extract_csrf(&body);
    let request = request_with_jar(
        "POST",
        "/login",
        &encode_form(&[
            ("token", OPERATOR_TOKEN),
            ("_csrf", &csrf),
            ("next", "/mail"),
        ]),
        jar,
    );
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);
    let (status, headers, body) = send(router, get_with_jar("/login?next=/mail", jar)).await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    extract_csrf(&String::from_utf8(body).expect("login html"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hub_mail_requires_operator_and_renders_health_storage_sources_and_nav() {
    let env = setup_env().await;
    seed_basic(&env.fake);

    // Unauthenticated page redirects to login with next=/mail.
    let (status, headers, _) = send(&env.router, get("/mail")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/login?next=%2Fmail");
    let anonymous = CookieJar::default();
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/health", &anonymous, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_body(&body, "unauthorized");

    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    let (status, _, body) = send(&env.router, get_with_jar("/mail", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("mail html");
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("main id=\"main\""));
    assert!(html.contains("<a href=\"/mail\" aria-current=\"page\">Mail</a>"));
    assert!(html.contains("href=\"/meetings\""));
    assert!(html.contains("href=\"/activity\""));
    assert!(!html.contains("<script>"));
    assert!(!html.contains(" style="));
    assert!(!html.contains("onclick="));
    assert!(!html.contains("onload="));
    assert!(html.contains("Mail sources"));

    // Health/storage/worker status and warnings.
    assert!(html.contains("Mail source health"));
    assert!(html.contains("<span class=\"pill pill-ok\">healthy</span>"));
    assert!(html.contains("worker stopped"));
    assert!(html.contains("Central mail store has unreferenced blobs."));
    assert!(html.contains("<code>/var/lib/glue/mail</code>"));
    assert!(html.contains("60 seconds"));
    assert!(html.contains("<code>rev-1</code>"));
    assert!(html.contains("1 enabled of 2"));
    assert!(html.contains("success"));
    assert!(html.contains("changed"));
    assert!(html.contains("2026-12-22T08:00:00Z"));
    assert!(html.contains("Central mail storage counts and bytes"));
    assert!(html.contains("<td>12</td>"));
    assert!(html.contains("<td>18</td>"));
    assert!(html.contains("<td>20</td>"));
    assert!(html.contains("<td>19134</td>"));
    assert!(html.contains("Blob health metadata"));
    assert!(html.contains("not verified"));
    assert!(html.contains("Last storage verification"));

    // Source table and forms.
    assert!(html.contains("Configured central mail sources"));
    assert!(html.contains("<th scope=\"col\">Name</th>"));
    assert!(html.contains("<th scope=\"col\">Kind</th>"));
    assert!(html.contains("<th scope=\"col\">Path</th>"));
    assert!(html.contains("<th scope=\"col\">Enabled</th>"));
    assert!(html.contains("<th scope=\"col\">Health</th>"));
    assert!(html.contains("<th scope=\"col\">Last scan</th>"));
    assert!(html.contains("<th scope=\"col\">Last success</th>"));
    assert!(html.contains("<th scope=\"col\">Last error</th>"));
    assert!(html.contains("<th scope=\"col\">Revision</th>"));
    assert!(html.contains("<code>primary</code>"));
    assert!(html.contains("<code>/var/mail/primary.mbox</code>"));
    assert!(html.contains("<td>mbox</td>"));
    assert!(html.contains("<td>thunderbird</td>"));
    assert!(html.contains(">Disable</button>"));
    assert!(html.contains(">Enable</button>"));
    assert!(html.contains(">Scan</button>"));
    assert!(html.contains("action=\"/mail/sources/primary/edit\""));
    assert!(html.contains("action=\"/mail/sources/primary/toggle\""));
    assert!(html.contains("action=\"/mail/sources/primary/delete\""));
    assert!(html.contains(
        "data-confirm=\"Delete mail source primary? Central messages, tags, occurrences, blobs and per-file cursors are retained.\""
    ));
    assert!(html.contains("Source name <code>primary</code> is immutable."));
    assert!(html.contains("value=\"/var/mail/primary.mbox\""));

    // Add/edit/action/prune forms with labels and CSRF.
    assert!(html.contains("action=\"/mail/sources\""));
    assert!(html.contains("name=\"name\""));
    assert!(html.contains("name=\"kind\""));
    assert!(html.contains("name=\"path\""));
    assert!(html.contains("name=\"enabled\""));
    assert!(html.contains("<option value=\"mbox\">mbox</option>"));
    assert!(html.contains("<option value=\"eml\">eml</option>"));
    assert!(html.contains("<option value=\"thunderbird\">thunderbird</option>"));
    assert!(html.contains("action=\"/mail/reload\""));
    assert!(html.contains("action=\"/mail/scan\""));
    assert!(html.contains("action=\"/mail/verify-storage\""));
    assert!(html.contains("action=\"/mail/worker/start\""));
    assert!(html.contains("action=\"/mail/worker/stop\""));
    assert!(html.contains("data-confirm=\"Stop the mail scan worker?\""));
    assert!(html.contains("action=\"/mail/prune\""));
    assert!(html.contains("action=\"/mail/prune/orphans\""));
    assert!(html.contains("name=\"cutoff\""));
    assert!(html.contains("name=\"dry_run\""));
    assert!(html.contains("name=\"confirm\""));
    assert!(html.contains("required"));
    assert!(html.contains("retained indefinitely by default"));
    assert!(html.contains("never prune"));
    assert!(html.contains("Explicit confirmation is required even for a dry run."));
    assert!(html.contains("Deleting a source removes only its configuration"));
    assert!(html
        .contains("Central messages, tags, occurrences, blobs and per-file cursors are retained"));
    assert!(html.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));

    let requests = env.fake.requests();
    assert!(requests
        .iter()
        .any(|request| request.method == "GET"
            && request.path == "/internal/v1/meetings/mail/health"));
    assert!(requests
        .iter()
        .any(|request| request.method == "GET"
            && request.path == "/internal/v1/meetings/mail/sources"));
    assert!(requests
        .iter()
        .all(|request| request.path.starts_with("/internal/v1/meetings/mail")));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mail_peer_missing_unreachable_and_stopped_are_unavailable() {
    // No supervisor peer configured.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let config = hub_config(root, None);
    let hub = build_role_app(config).expect("hub app");
    let router = hub.public.clone().expect("hub router");
    let mut jar = CookieJar::default();
    let _csrf = login_operator(&router, &mut jar).await;
    let (status, _, body) = send(&router, get_with_jar("/mail", &jar)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Mail supervisor not configured"));
    assert!(html.contains("[hub.peers] supervisor"));
    let (status, _, body) = send(
        &router,
        api_request("GET", "/api/v1/mail/health", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");

    // Configured socket missing.
    let dir2 = tempfile::tempdir().expect("tempdir");
    let root2 = dir2.path();
    let missing_socket = root2.join("missing-supervisor.sock");
    let config = hub_config(root2, Some(&missing_socket));
    let hub = build_role_app(config).expect("hub app");
    let router = hub.public.clone().expect("hub router");
    let mut jar = CookieJar::default();
    let csrf = login_operator(&router, &mut jar).await;
    let (status, _, body) = send(&router, get_with_jar("/mail", &jar)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Mail supervisor unavailable"));
    assert!(html.contains("internal socket is reachable"));
    let (status, _, body) = send(
        &router,
        api_request("GET", "/api/v1/mail/sources", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");
    let (status, _, body) = send(
        &router,
        api_request("POST", "/api/v1/mail/reload", &jar, Some(&csrf), None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");

    // Stopped peer becomes unavailable without panicking.
    let env = setup_env().await;
    let mut jar = CookieJar::default();
    let _csrf = login_operator(&env.router, &mut jar).await;
    let (status, _, _) = send(&env.router, get_with_jar("/mail", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    env.peer.stop().await;
    let (status, _, body) = send(&env.router, get_with_jar("/mail", &jar)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(body).expect("unavailable html");
    assert!(html.contains("Mail supervisor unavailable"));
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/health", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_body(&body, "unavailable");
}

#[tokio::test]
async fn hub_mail_ui_source_crud_reload_scan_verify_and_worker_actions() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    // Decoy central mailbox file must never be touched by the Hub.
    let decoy = env._dir.path().join("central-decoy.mbox");
    let decoy_contents = b"From: colleague@example.test\nSubject: [SA3_130] hello\n";
    fs::write(&decoy, decoy_contents).expect("write decoy");

    // Add source.
    let form = encode_form(&[
        ("_csrf", &csrf),
        ("name", "team"),
        ("kind", "eml"),
        ("path", "/var/mail/team.eml"),
        ("enabled", "true"),
    ]);
    let (status, headers, _) = send(
        &env.router,
        request_with_jar("POST", "/mail/sources", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=source_added");
    let add_request = env
        .fake
        .requests()
        .into_iter()
        .find(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/mail/sources"
        })
        .expect("add source recorded");
    assert!(!add_request.body.contains("_csrf"));
    let add_json: Value = serde_json::from_str(&add_request.body).expect("add JSON");
    assert_eq!(add_json["name"], "team");
    assert_eq!(add_json["kind"], "eml");
    assert_eq!(add_json["path"], "/var/mail/team.eml");
    assert_eq!(add_json["enabled"], true);
    let (status, _, body) =
        send(&env.router, get_with_jar("/mail?notice=source_added", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("added page");
    assert!(html.contains("Mail source added."));
    assert!(html.contains("<code>team</code>"));

    // Add validation error is shown and no source is added.
    let bad = encode_form(&[
        ("_csrf", &csrf),
        ("name", "bad name!"),
        ("kind", "mbox"),
        ("path", "/var/mail/bad.mbox"),
    ]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/mail/sources", &bad, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let html = String::from_utf8(body).expect("validation error html");
    assert!(html.contains("Validation failed"));
    assert!(html.contains("invalid mail source name"));

    // Edit source.
    let edit = encode_form(&[
        ("_csrf", &csrf),
        ("kind", "mbox"),
        ("path", "/var/mail/updated.mbox"),
        ("enabled", "true"),
    ]);
    let (status, headers, _) = send(
        &env.router,
        request_with_jar("POST", "/mail/sources/primary/edit", &edit, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=source_updated");
    let patch = env
        .fake
        .requests()
        .into_iter()
        .find(|request| request.method == "PATCH")
        .expect("patch recorded");
    assert_eq!(patch.path, "/internal/v1/meetings/mail/sources/primary");
    assert!(!patch.body.contains("_csrf"));
    let patch_json: Value = serde_json::from_str(&patch.body).expect("patch JSON");
    assert_eq!(patch_json["kind"], "mbox");
    assert_eq!(patch_json["path"], "/var/mail/updated.mbox");
    assert_eq!(patch_json["enabled"], true);

    // Toggle source (archive is initially disabled -> enable -> disable).
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/sources/archive/toggle",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=source_enabled");
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/sources/archive/toggle",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=source_disabled");
    let toggle_patches: Vec<RecordedRequest> = env
        .fake
        .requests()
        .into_iter()
        .filter(|request| {
            request.method == "PATCH"
                && request.path == "/internal/v1/meetings/mail/sources/archive"
        })
        .collect();
    assert_eq!(toggle_patches.len(), 2);
    let first_toggle: Value = serde_json::from_str(&toggle_patches[0].body).expect("toggle 1");
    let second_toggle: Value = serde_json::from_str(&toggle_patches[1].body).expect("toggle 2");
    assert_eq!(first_toggle["enabled"], true);
    assert_eq!(second_toggle["enabled"], false);

    // Delete source; central retention note is shown.
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/sources/team/delete",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=source_deleted");
    assert!(env.fake.requests().iter().any(|request| {
        request.method == "DELETE" && request.path == "/internal/v1/meetings/mail/sources/team"
    }));
    let (status, _, body) = send(
        &env.router,
        get_with_jar("/mail?notice=source_deleted", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("deleted page");
    assert!(html.contains("Mail source deleted."));
    assert!(html
        .contains("Central messages, tags, occurrences, blobs and per-file cursors are retained."));
    assert!(!html.contains("<code>team</code>"));

    // Reload.
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/reload",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=sources_reloaded");
    assert!(env.fake.requests().iter().any(|request| {
        request.method == "POST" && request.path == "/internal/v1/meetings/mail/reload"
    }));

    // Scan all.
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/scan",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=scan_completed");
    let scan_all = env
        .fake
        .requests()
        .into_iter()
        .rfind(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/mail/scan"
        })
        .expect("scan all recorded");
    let scan_all_json: Value = serde_json::from_str(&scan_all.body).expect("scan all JSON");
    assert_eq!(scan_all_json, json!({}));

    // Scan named source.
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/scan",
            &encode_form(&[("_csrf", &csrf), ("source", "primary")]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=source_scanned");
    let scan_named = env
        .fake
        .requests()
        .into_iter()
        .rfind(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/mail/scan"
        })
        .expect("scan named recorded");
    let scan_named_json: Value = serde_json::from_str(&scan_named.body).expect("scan named JSON");
    assert_eq!(scan_named_json["source"], "primary");

    // Unknown named scan maps to a 404 page.
    let (status, _, body) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/scan",
            &encode_form(&[("_csrf", &csrf), ("source", "unknown")]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let html = String::from_utf8(body).expect("scan error page");
    assert!(html.contains("Not found"));
    assert!(html.contains("mail source not found"));

    // Verify storage result page is no-store and shows report details.
    let (status, headers, body) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/verify-storage",
            &encode_form(&[("_csrf", &csrf)]),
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
    let html = String::from_utf8(body).expect("verify result");
    assert!(html.contains("Storage verification"));
    assert!(html.contains("healthy"));
    assert!(html.contains("Central mail storage at verification time"));
    assert!(html.contains("Referenced raw blobs"));
    assert!(html.contains("Unreferenced digests"));
    assert!(html.contains(UNREFERENCED_DIGEST));
    assert!(html.contains("href=\"/mail\""));

    // Worker start/stop and status.
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/worker/start",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=worker_started");
    let (_, _, body) = send(&env.router, get_with_jar("/mail", &jar)).await;
    let html = String::from_utf8(body).expect("worker running page");
    assert!(html.contains("worker running"));
    let (status, headers, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/mail/worker/stop",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/mail?notice=worker_stopped");
    let (_, _, body) = send(&env.router, get_with_jar("/mail", &jar)).await;
    let html = String::from_utf8(body).expect("worker stopped page");
    assert!(html.contains("worker stopped"));

    // Decoy mailbox unchanged; all upstream traffic stayed on internal mail routes.
    assert_eq!(fs::read(&decoy).expect("read decoy"), decoy_contents);
    assert!(!env.hub_state.join("mail").exists());
    let requests = env.fake.requests();
    assert!(!requests.is_empty());
    assert!(requests
        .iter()
        .all(|request| request.path.starts_with("/internal/v1/meetings/mail")));
    assert!(requests
        .iter()
        .all(|request| !request.body.contains("_csrf")));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mail_ui_prune_requires_confirm_and_distinguishes_dry_run() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;
    let prune_posts = |fake: &FakeMail| {
        fake.requests()
            .into_iter()
            .filter(|request| {
                request.method == "POST" && request.path == "/internal/v1/meetings/mail/prune"
            })
            .collect::<Vec<_>>()
    };
    let orphan_posts = |fake: &FakeMail| {
        fake.requests()
            .into_iter()
            .filter(|request| {
                request.method == "POST"
                    && request.path == "/internal/v1/meetings/mail/prune/orphans"
            })
            .collect::<Vec<_>>()
    };

    // Missing confirm checkbox is rejected locally and never reaches supervisor.
    let missing_confirm = encode_form(&[
        ("_csrf", &csrf),
        ("cutoff", "2026-01-01T00:00:00Z"),
        ("dry_run", "true"),
    ]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/mail/prune", &missing_confirm, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let html = String::from_utf8(body).expect("confirm error");
    assert!(html.contains("Validation failed"));
    assert!(html.contains("Prune requires the explicit confirmation checkbox."));
    assert!(prune_posts(&env.fake).is_empty());

    // Missing or invalid cutoff is rejected locally without upstream calls.
    for cutoff in ["", "not-a-date"] {
        let form = encode_form(&[
            ("_csrf", &csrf),
            ("cutoff", cutoff),
            ("dry_run", "true"),
            ("confirm", "true"),
        ]);
        let (status, _, body) = send(
            &env.router,
            request_with_jar("POST", "/mail/prune", &form, &jar),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let html = String::from_utf8(body).expect("cutoff error");
        assert!(html.contains("cutoff is required and must be an RFC 3339 timestamp"));
    }
    assert!(prune_posts(&env.fake).is_empty());

    // Dry run with explicit confirmation sends confirm=true and dry_run=true.
    let dry_form = encode_form(&[
        ("_csrf", &csrf),
        ("cutoff", "2026-01-01T00:00:00Z"),
        ("dry_run", "true"),
        ("confirm", "true"),
    ]);
    let (status, headers, body) = send(
        &env.router,
        request_with_jar("POST", "/mail/prune", &dry_form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    assert_eq!(headers.get(header::PRAGMA).expect("pragma"), "no-cache");
    let html = String::from_utf8(body).expect("dry run page");
    assert!(html.contains("Mail prune dry run"));
    assert!(
        html.contains("Dry run only: these are exact would-delete counts; nothing was deleted.")
    );
    assert!(html.contains("Messages deleted"));
    assert!(html.contains("<dd>4</dd>"));
    assert!(html.contains("<dd>5</dd>"));
    assert!(html.contains("<dd>6</dd>"));
    assert!(html.contains("<dd>2048</dd>"));
    assert!(html.contains("Invalid timestamps retained"));
    assert!(html.contains("blob warning: fake"));
    assert!(html.contains("Remaining storage"));
    assert!(html.contains("Central mail storage after prune"));
    let posts = prune_posts(&env.fake);
    assert_eq!(posts.len(), 1);
    let sent: Value = serde_json::from_str(&posts[0].body).expect("prune JSON");
    assert_eq!(sent["cutoff"], "2026-01-01T00:00:00Z");
    assert_eq!(sent["dry_run"], true);
    assert_eq!(sent["confirm"], true);
    assert!(!posts[0].body.contains("_csrf"));

    // Real prune (dry_run checkbox unchecked) sends dry_run=false.
    let real_form = encode_form(&[
        ("_csrf", &csrf),
        ("cutoff", "2026-02-01T00:00:00Z"),
        ("confirm", "true"),
    ]);
    let (status, headers, body) = send(
        &env.router,
        request_with_jar("POST", "/mail/prune", &real_form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    let html = String::from_utf8(body).expect("real prune page");
    assert!(html.contains("Mail prune result"));
    assert!(html.contains("Prune completed with explicit operator confirmation."));
    assert!(!html.contains("Dry run only"));
    let posts = prune_posts(&env.fake);
    assert_eq!(posts.len(), 2);
    let sent: Value = serde_json::from_str(&posts[1].body).expect("real prune JSON");
    assert_eq!(sent["cutoff"], "2026-02-01T00:00:00Z");
    assert_eq!(sent["dry_run"], false);
    assert_eq!(sent["confirm"], true);

    // Orphan prune requires confirm server-side.
    let missing_orphan_confirm = encode_form(&[("_csrf", &csrf), ("dry_run", "true")]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/mail/prune/orphans", &missing_orphan_confirm, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let html = String::from_utf8(body).expect("orphan confirm error");
    assert!(html.contains("Orphan blob prune requires the explicit confirmation checkbox."));
    assert!(orphan_posts(&env.fake).is_empty());

    // Orphan dry run.
    let orphan_dry = encode_form(&[("_csrf", &csrf), ("dry_run", "true"), ("confirm", "true")]);
    let (status, headers, body) = send(
        &env.router,
        request_with_jar("POST", "/mail/prune/orphans", &orphan_dry, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    let html = String::from_utf8(body).expect("orphan dry page");
    assert!(html.contains("Orphan blob prune dry run"));
    assert!(html.contains("Dry run only"));
    assert!(html.contains("<dd>2</dd>"));
    assert!(html.contains("<dd>300</dd>"));
    assert!(html.contains("Central mail storage after orphan blob prune"));
    let posts = orphan_posts(&env.fake);
    assert_eq!(posts.len(), 1);
    let sent: Value = serde_json::from_str(&posts[0].body).expect("orphan dry JSON");
    assert_eq!(sent["dry_run"], true);
    assert_eq!(sent["confirm"], true);

    // Orphan real prune.
    let orphan_real = encode_form(&[("_csrf", &csrf), ("confirm", "true")]);
    let (status, _, body) = send(
        &env.router,
        request_with_jar("POST", "/mail/prune/orphans", &orphan_real, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("orphan real page");
    assert!(html.contains("Orphan blob prune result"));
    assert!(!html.contains("Dry run only"));
    let posts = orphan_posts(&env.fake);
    assert_eq!(posts.len(), 2);
    let sent: Value = serde_json::from_str(&posts[1].body).expect("orphan real JSON");
    assert_eq!(sent["dry_run"], false);
    assert_eq!(sent["confirm"], true);

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mail_forms_and_api_enforce_auth_and_csrf() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let anonymous = CookieJar::default();

    // Anonymous form mutation -> 401 and no upstream call.
    let (status, _, body) = send(
        &env.router,
        post_form(
            "/mail/sources",
            "name=x&kind=mbox&path=/var/mail/x.mbox&_csrf=whatever",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_body(&body, "unauthorized");
    assert!(env.fake.requests().is_empty());

    // Anonymous API reads and mutations -> 401.
    for (method, path, body) in [
        ("GET", "/api/v1/mail/health", None),
        ("GET", "/api/v1/mail/sources", None),
        (
            "POST",
            "/api/v1/mail/sources",
            Some(r#"{"name":"x","kind":"mbox","path":"/var/mail/x.mbox"}"#),
        ),
        ("GET", "/api/v1/mail/sources/primary", None),
        (
            "PATCH",
            "/api/v1/mail/sources/primary",
            Some(r#"{"enabled":false}"#),
        ),
        ("DELETE", "/api/v1/mail/sources/primary", None),
        ("GET", "/api/v1/mail/sources/primary/files", None),
        ("POST", "/api/v1/mail/reload", None),
        ("POST", "/api/v1/mail/scan", None),
        ("GET", "/api/v1/mail/messages", None),
        ("GET", "/api/v1/mail/messages/1", None),
        ("POST", "/api/v1/mail/verify-storage", None),
        (
            "POST",
            "/api/v1/mail/prune",
            Some(r#"{"cutoff":"2026-01-01T00:00:00Z","confirm":true}"#),
        ),
        (
            "POST",
            "/api/v1/mail/prune/orphans",
            Some(r#"{"confirm":true}"#),
        ),
        ("POST", "/api/v1/mail/worker/start", None),
        ("POST", "/api/v1/mail/worker/stop", None),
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

    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    // Logged-in form mutations with missing/wrong CSRF -> 403, no upstream.
    for (path, form) in [
        (
            "/mail/sources",
            "name=x&kind=mbox&path=/var/mail/x.mbox".to_owned(),
        ),
        (
            "/mail/sources",
            "_csrf=wrong&name=x&kind=mbox&path=/var/mail/x.mbox".to_owned(),
        ),
        (
            "/mail/sources/primary/edit",
            "_csrf=wrong&kind=mbox&path=/var/mail/x".to_owned(),
        ),
        ("/mail/sources/primary/toggle", "_csrf=wrong".to_owned()),
        ("/mail/sources/primary/delete", "_csrf=wrong".to_owned()),
        ("/mail/reload", "_csrf=wrong".to_owned()),
        ("/mail/scan", "_csrf=wrong".to_owned()),
        ("/mail/verify-storage", "_csrf=wrong".to_owned()),
        (
            "/mail/prune",
            "_csrf=wrong&cutoff=2026-01-01T00:00:00Z&confirm=true".to_owned(),
        ),
        ("/mail/prune/orphans", "_csrf=wrong&confirm=true".to_owned()),
        ("/mail/worker/start", "_csrf=wrong".to_owned()),
        ("/mail/worker/stop", "_csrf=wrong".to_owned()),
    ] {
        let (status, _, body) =
            send(&env.router, request_with_jar("POST", path, &form, &jar)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert_error_body(&body, "forbidden");
    }
    assert!(env.fake.requests().is_empty());

    // API mutations with missing/wrong CSRF -> 403, no upstream.
    for (method, path, header, body) in [
        (
            "POST",
            "/api/v1/mail/sources",
            None,
            Some(r#"{"name":"api_x","kind":"mbox","path":"/var/mail/api-x.mbox"}"#),
        ),
        (
            "POST",
            "/api/v1/mail/sources",
            Some("wrong"),
            Some(r#"{"name":"api_x","kind":"mbox","path":"/var/mail/api-x.mbox"}"#),
        ),
        (
            "POST",
            "/api/v1/mail/sources",
            None,
            Some(r#"{"name":"api_x","kind":"mbox","path":"/var/mail/api-x.mbox","_csrf":"wrong"}"#),
        ),
        (
            "PATCH",
            "/api/v1/mail/sources/primary",
            None,
            Some(r#"{"enabled":false}"#),
        ),
        ("DELETE", "/api/v1/mail/sources/primary", None, None),
        ("POST", "/api/v1/mail/reload", None, None),
        ("POST", "/api/v1/mail/scan", None, None),
        ("POST", "/api/v1/mail/verify-storage", None, None),
        (
            "POST",
            "/api/v1/mail/prune",
            None,
            Some(r#"{"cutoff":"2026-01-01T00:00:00Z","confirm":true}"#),
        ),
        (
            "POST",
            "/api/v1/mail/prune/orphans",
            None,
            Some(r#"{"confirm":true}"#),
        ),
        ("POST", "/api/v1/mail/worker/start", None, None),
        ("POST", "/api/v1/mail/worker/stop", None, None),
    ] {
        let (status, _, body) =
            send(&env.router, api_request(method, path, &jar, header, body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_error_body(&body, "forbidden");
    }
    assert!(env.fake.requests().is_empty());

    // Header CSRF works and is not forwarded.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            Some(&csrf),
            Some(r#"{"name":"api_header","kind":"mbox","path":"/var/mail/api-header.mbox"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json_body(&body)["name"], "api_header");

    // JSON body `_csrf` works and is removed before forwarding.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            None,
            Some(&format!(
                r#"{{"_csrf":"{csrf}","name":"api_body","kind":"eml","path":"/var/mail/api-body.eml"}}"#
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json_body(&body)["name"], "api_body");
    let create_bodies: Vec<String> = env
        .fake
        .requests()
        .into_iter()
        .filter(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/mail/sources"
        })
        .map(|request| request.body)
        .collect();
    assert_eq!(create_bodies.len(), 2);
    for body in create_bodies {
        assert!(!body.contains("_csrf"));
    }

    // Form-encoded fallback works for body-less mutations.
    let (status, _, _) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/api/v1/mail/worker/start",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        &env.router,
        request_with_jar(
            "DELETE",
            "/api/v1/mail/sources/api_body",
            &encode_form(&[("_csrf", &csrf)]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // JSON `_csrf` works for body-less mutations too; the token is not forwarded.
    let (status, _, _) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/reload",
            &jar,
            None,
            Some(&format!(r#"{{"_csrf":"{csrf}"}}"#)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reload_request = env
        .fake
        .requests()
        .into_iter()
        .find(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/mail/reload"
        })
        .expect("reload recorded");
    assert!(reload_request.body.is_empty());
    assert!(env
        .fake
        .requests()
        .iter()
        .all(|request| !request.body.contains("_csrf")));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mail_json_api_crud_files_messages_health_prune_and_errors() {
    let env = setup_env().await;
    seed_basic(&env.fake);
    let mut jar = CookieJar::default();
    let csrf = login_operator(&env.router, &mut jar).await;

    // Health and sources.
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/health", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let health = json_body(&body);
    assert_eq!(health["status"], "healthy");
    assert_eq!(health["healthy"], true);
    assert_eq!(health["worker_running"], false);
    assert_eq!(health["storage"]["messages"], 12);
    assert_eq!(health["blob_health"]["referenced_raw"], 10);

    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/sources", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sources = json_body(&body);
    assert_eq!(sources["count"], 2);
    assert_eq!(sources["config_revision"], "rev-1");
    assert_eq!(sources["sources"][0]["name"], "primary");
    assert_eq!(sources["sources"][1]["name"], "archive");

    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/sources/primary", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["path"], "/var/mail/primary.mbox");

    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/mail/sources/primary?extra=1",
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
        api_request("GET", "/api/v1/mail/sources/unknown", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_body(&body, "not_found");

    let before = env.fake.requests().len();
    for path in [
        "/api/v1/mail/sources/bad%20name",
        "/api/v1/mail/sources/%2E%2E",
    ] {
        let (status, _, body) = send(&env.router, api_request("GET", path, &jar, None, None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_error_body(&body, "invalid_source_name");
    }
    assert_eq!(env.fake.requests().len(), before);

    // Create source validation, malformed/unknown/oversize bodies.
    for body_text in ["{not json", "[1,2,3]"] {
        let (status, _, body) = send(
            &env.router,
            api_request(
                "POST",
                "/api/v1/mail/sources",
                &jar,
                Some(&csrf),
                Some(body_text),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body_text}");
        assert_error_body(&body, "invalid_request");
    }
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            Some(&csrf),
            Some(r#"{"name":"x","kind":"mbox","path":"/var/mail/x.mbox","extra":1}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let error = assert_error_body(&body, "invalid_request");
    assert!(error["message"]
        .as_str()
        .expect("message")
        .contains("unknown field extra"));
    let oversize = format!(
        r#"{{"name":"BIG","kind":"mbox","path":"/var/mail/big.mbox","padding":"{}"}}"#,
        "x".repeat(MAX_MAIL_JSON_BODY_BYTES)
    );
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            Some(&csrf),
            Some(&oversize),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_error_body(&body, "payload_too_large");
    assert_eq!(env.fake.requests().len(), before);

    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            Some(&csrf),
            Some(r#"{"name":"api_one","kind":"mbox","path":"/var/mail/api-one.mbox"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json_body(&body)["name"], "api_one");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            None,
            Some(&format!(
                r#"{{"_csrf":"{csrf}","name":"api_two","kind":"thunderbird","path":"/var/mail/api-two"}}"#
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json_body(&body)["name"], "api_two");

    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            Some(&csrf),
            Some(r#"{"name":"api_one","kind":"mbox","path":"/var/mail/dup.mbox"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "conflict");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/sources",
            &jar,
            Some(&csrf),
            Some(r#"{"name":"bad name!","kind":"mbox","path":"/var/mail/bad.mbox"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_body(&body, "validation_failed");

    // PATCH source.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/mail/sources/api_one",
            &jar,
            Some(&csrf),
            Some(r#"{"path":"/var/mail/api-one.mbox","enabled":false}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let updated = json_body(&body);
    assert_eq!(updated["enabled"], false);
    assert_eq!(updated["path"], "/var/mail/api-one.mbox");
    let patch = env
        .fake
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PATCH")
        .expect("patch recorded");
    assert!(!patch.body.contains("_csrf"));

    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/mail/sources/api_one",
            &jar,
            Some(&csrf),
            Some(r#"{"extra":1}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/mail/sources/api_one",
            &jar,
            Some(&csrf),
            Some("{}"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_body(&body, "validation_failed");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/mail/sources/unknown",
            &jar,
            Some(&csrf),
            Some(r#"{"enabled":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_body(&body, "not_found");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "PATCH",
            "/api/v1/mail/sources/bad%20name",
            &jar,
            Some(&csrf),
            Some(r#"{"enabled":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_source_name");

    // Source files list and validation.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "GET",
            "/api/v1/mail/sources/primary/files?limit=5",
            &jar,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let files = json_body(&body);
    assert_eq!(files["source"], "primary");
    assert_eq!(files["limit"], 5);
    assert_eq!(files["files"][0]["file_key"], "primary.mbox");
    assert!(env.fake.requests().iter().any(|request| {
        request.path == "/internal/v1/meetings/mail/sources/primary/files?limit=5"
    }));
    let before = env.fake.requests().len();
    for path in [
        "/api/v1/mail/sources/primary/files?limit=0",
        "/api/v1/mail/sources/primary/files?limit=501",
        "/api/v1/mail/sources/primary/files?limit=bad",
        "/api/v1/mail/sources/primary/files?other=1",
    ] {
        let (status, _, body) = send(&env.router, api_request("GET", path, &jar, None, None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_error_body(&body, "invalid_query");
    }
    assert_eq!(env.fake.requests().len(), before);

    // Messages list with filters and validation.
    let message_path = "/api/v1/mail/messages?after_seq=2&limit=10&source=primary&tag=sa3_130&parse_status=ok&message_id=%3Cmsg-1%40example.test%3E";
    let (status, _, body) = send(
        &env.router,
        api_request("GET", message_path, &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let messages = json_body(&body);
    assert_eq!(messages["count"], 1);
    assert_eq!(messages["messages"][0]["message"]["seq"], 1);
    assert_eq!(messages["messages"][0]["tags"][0]["tag_norm"], "sa3_130");
    let recorded = env
        .fake
        .requests()
        .into_iter()
        .rev()
        .find(|request| {
            request.method == "GET"
                && request
                    .path
                    .starts_with("/internal/v1/meetings/mail/messages?")
        })
        .expect("messages request recorded");
    for expected in [
        "after_seq=2",
        "limit=10",
        "source=primary",
        "tag=sa3_130",
        "parse_status=ok",
        "message_id=",
    ] {
        assert!(
            recorded.path.contains(expected),
            "missing {expected} in {}",
            recorded.path
        );
    }
    let before = env.fake.requests().len();
    for path in [
        "/api/v1/mail/messages?after_seq=-1",
        "/api/v1/mail/messages?after_seq=bad",
        "/api/v1/mail/messages?limit=0",
        "/api/v1/mail/messages?limit=501",
        "/api/v1/mail/messages?limit=bad",
        "/api/v1/mail/messages?source=bad%20name",
        "/api/v1/mail/messages?tag=",
        "/api/v1/mail/messages?unknown=1",
    ] {
        let (status, _, body) = send(&env.router, api_request("GET", path, &jar, None, None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_error_body(&body, "invalid_query");
    }
    assert_eq!(env.fake.requests().len(), before);

    // Message detail and seq validation.
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/messages/1", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail = json_body(&body);
    assert_eq!(detail["message"]["seq"], 1);
    assert_eq!(detail["occurrences"][0]["source_name"], "primary");
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/messages/999", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_body(&body, "not_found");
    let before = env.fake.requests().len();
    for path in [
        "/api/v1/mail/messages/abc",
        "/api/v1/mail/messages/0",
        "/api/v1/mail/messages/-1",
    ] {
        let (status, _, body) = send(&env.router, api_request("GET", path, &jar, None, None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_error_body(&body, "invalid_seq");
    }
    assert_eq!(env.fake.requests().len(), before);
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/messages/1?x=1", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_query");

    // Reload.
    let (status, _, body) = send(
        &env.router,
        api_request("POST", "/api/v1/mail/reload", &jar, Some(&csrf), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["changed"], true);
    assert_eq!(json_body(&body)["current_revision"], "rev-2");

    // Scan variants.
    let (status, _, body) = send(
        &env.router,
        api_request("POST", "/api/v1/mail/scan", &jar, Some(&csrf), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["mode"], "all");
    let scan_all = env
        .fake
        .requests()
        .into_iter()
        .rev()
        .find(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/mail/scan"
        })
        .expect("scan all recorded");
    assert_eq!(scan_all.body, "{}");

    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/scan?source=primary",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["mode"], "source");
    let scan_query = env
        .fake
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.path == "/internal/v1/meetings/mail/scan?source=primary")
        .expect("scan query recorded");
    assert_eq!(scan_query.body, "{}");

    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/scan",
            &jar,
            Some(&csrf),
            Some(r#"{"source":"primary"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["source"]["source_name"], "primary");
    let scan_body = env
        .fake
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.path == "/internal/v1/meetings/mail/scan")
        .expect("scan body recorded");
    let scan_body_json: Value = serde_json::from_str(&scan_body.body).expect("scan body JSON");
    assert_eq!(scan_body_json["source"], "primary");

    let (status, _, _) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/scan",
            &jar,
            None,
            Some(&format!(r#"{{"_csrf":"{csrf}","source":"primary"}}"#)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = send(
        &env.router,
        request_with_jar(
            "POST",
            "/api/v1/mail/scan",
            &encode_form(&[("_csrf", &csrf), ("source", "primary")]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["mode"], "source");

    let before = env.fake.requests().len();
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/scan?source=primary",
            &jar,
            Some(&csrf),
            Some(r#"{"source":"archive"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/scan?source=bad%20name",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_query");
    for body_text in [
        r#"{"source":"bad name!"}"#,
        r#"{"unknown":1}"#,
        r#"{"source":5}"#,
        "{not json",
    ] {
        let (status, _, body) = send(
            &env.router,
            api_request(
                "POST",
                "/api/v1/mail/scan",
                &jar,
                Some(&csrf),
                Some(body_text),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body_text}");
        assert_error_body(&body, "invalid_request");
    }
    assert_eq!(env.fake.requests().len(), before);

    // Verify storage.
    let (status, headers, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/verify-storage",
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
    let report = json_body(&body);
    assert_eq!(report["healthy"], true);
    assert_eq!(
        report["verification"]["unreferenced"][0],
        UNREFERENCED_DIGEST
    );

    // Prune confirmation is preserved as supervisor 409; validation/unknown/oversize local.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            Some(&csrf),
            Some(r#"{"cutoff":"2026-01-01T00:00:00Z","dry_run":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "confirmation_required");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            Some(&csrf),
            Some(r#"{"cutoff":"2026-01-01T00:00:00Z","confirm":false}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "confirmation_required");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            Some(&csrf),
            Some(r#"{"cutoff":"not-a-date","confirm":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_body(&body, "validation_failed");

    let before = env.fake.requests().len();
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            Some(&csrf),
            Some(r#"{"cutoff":"2026-01-01T00:00:00Z","confirm":true,"extra":1}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            Some(&csrf),
            Some("{not json"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    let oversize = format!(
        r#"{{"cutoff":"2026-01-01T00:00:00Z","confirm":true,"padding":"{}"}}"#,
        "x".repeat(MAX_MAIL_JSON_BODY_BYTES)
    );
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            Some(&csrf),
            Some(&oversize),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_error_body(&body, "payload_too_large");
    assert_eq!(env.fake.requests().len(), before);

    let (status, headers, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            Some(&csrf),
            Some(r#"{"cutoff":"2026-01-01T00:00:00Z","dry_run":true,"confirm":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    let report = json_body(&body);
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["messages_deleted"], 4);
    let prune_request = env
        .fake
        .requests()
        .into_iter()
        .rev()
        .find(|request| {
            request.method == "POST" && request.path == "/internal/v1/meetings/mail/prune"
        })
        .expect("prune recorded");
    let sent: Value = serde_json::from_str(&prune_request.body).expect("prune JSON");
    assert_eq!(sent["dry_run"], true);
    assert_eq!(sent["confirm"], true);
    assert!(!prune_request.body.contains("_csrf"));

    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune",
            &jar,
            None,
            Some(&format!(
                r#"{{"_csrf":"{csrf}","cutoff":"2026-02-01T00:00:00Z","dry_run":false,"confirm":true}}"#
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["dry_run"], false);

    // Orphan prune.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune/orphans",
            &jar,
            Some(&csrf),
            Some(r#"{"dry_run":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error_body(&body, "confirmation_required");
    let (status, _, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune/orphans",
            &jar,
            Some(&csrf),
            Some(r#"{"dry_run":true,"confirm":true,"extra":1}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    let (status, headers, body) = send(
        &env.router,
        api_request(
            "POST",
            "/api/v1/mail/prune/orphans",
            &jar,
            Some(&csrf),
            Some(r#"{"dry_run":true,"confirm":true}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    let report = json_body(&body);
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["blobs_deleted"], 2);

    // Worker start/stop.
    let (status, _, body) = send(
        &env.router,
        api_request("POST", "/api/v1/mail/worker/start", &jar, Some(&csrf), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["worker_running"], true);
    let (status, _, body) = send(
        &env.router,
        api_request("POST", "/api/v1/mail/worker/stop", &jar, Some(&csrf), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["worker_running"], false);

    // Supervisor status codes are preserved (400/404/409/413/422/500/503).
    let (status, _, body) = send(
        &env.router,
        api_request("GET", "/api/v1/mail/sources/bad-request", &jar, None, None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body, "invalid_request");
    for (source, expected_status, expected_code) in [
        (
            "too-large",
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ),
        (
            "internal-error",
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
        ),
        (
            "unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        ),
    ] {
        let (status, _, body) = send(
            &env.router,
            api_request(
                "POST",
                "/api/v1/mail/scan",
                &jar,
                Some(&csrf),
                Some(&format!(r#"{{"source":"{source}"}}"#)),
            ),
        )
        .await;
        assert_eq!(status, expected_status, "{source}");
        assert_error_body(&body, expected_code);
    }

    // Delete source via API with header CSRF.
    let (status, _, body) = send(
        &env.router,
        api_request(
            "DELETE",
            "/api/v1/mail/sources/api_two",
            &jar,
            Some(&csrf),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["name"], "api_two");

    let requests = env.fake.requests();
    assert!(requests
        .iter()
        .all(|request| request.path.starts_with("/internal/v1/meetings/mail")));
    assert!(requests
        .iter()
        .all(|request| !request.body.contains("_csrf")));

    env.shutdown().await;
}

#[tokio::test]
async fn hub_mail_escapes_dynamic_text_and_allow_lists_notices() {
    let env = setup_env().await;
    let mut xss = FakeSource::new("xss-source", "mbox", "<script>alert(\"path\")</script>");
    xss.last_error = Some("<svg onload=alert(2)>".to_owned());
    env.fake.seed_source(xss);
    env.fake
        .set_warnings(vec!["<img src=x onerror=alert(1)>".to_owned()]);

    let mut jar = CookieJar::default();
    let _csrf = login_operator(&env.router, &mut jar).await;

    let (status, _, body) = send(&env.router, get_with_jar("/mail", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("mail html");
    assert!(!html.contains("<script>alert(\"path\")"));
    assert!(!html.contains("<svg onload"));
    assert!(!html.contains("<img src=x onerror"));
    assert!(html.contains("&lt;script&gt;alert(&quot;path&quot;)&lt;/script&gt;"));
    assert!(html.contains("&lt;svg onload=alert(2)&gt;"));
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(html.contains("Degraded reasons"));
    assert!(html.contains("source xss-source is failing"));
    assert!(html.contains("<span class=\"pill pill-warn\">degraded</span>"));

    // Notice tokens are allow-listed; arbitrary text is never reflected.
    let (status, _, body) = send(
        &env.router,
        get_with_jar("/mail?notice=%3Cscript%3Ealert(9)%3C%2Fscript%3E", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("notice html");
    assert!(!html.contains("alert(9)"));
    assert!(!html.contains("role=\"status\""));
    let (status, _, body) = send(
        &env.router,
        get_with_jar("/mail?notice=source_deleted", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("allow-listed notice html");
    assert!(html.contains("Mail source deleted."));
    assert!(html
        .contains("Central messages, tags, occurrences, blobs and per-file cursors are retained."));

    env.shutdown().await;
}
