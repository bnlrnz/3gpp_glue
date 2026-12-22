//! Meetings supervisor internal shared-mail HTTP API (S7-19).
//!
//! These routes are mounted **only** on the internal router for
//! `Role::MeetingsSupervisor`. The internal Unix listener socket supplies the
//! access boundary; there is no service token or operator-auth/CSRF layer on
//! these endpoints. The public supervisor router stays unchanged (shell; the
//! public gateway lands in S7-13).
//!
//! # Routes (`/internal/v1/meetings/mail`)
//!
//! * `GET    /health` — [`MailServiceHealth`] (storage counts/bytes, source
//!   health, worker state, last cycle/reload/verification).
//! * `GET    /sources` — [`SourceListResponse`]: `{ sources, count,
//!   config_revision, reloaded_at }`. `sources` is read live from the store
//!   (ordered by name); `config_revision`/`reloaded_at` come from the last
//!   explicit reload/scan snapshot (`null` before any reload).
//! * `GET    /sources/{name}` — [`MailSource`].
//! * `POST   /sources` — body `{ name, kind, path, enabled }` (unknown fields
//!   rejected; `enabled` defaults to `true`); `201 Created` with [`MailSource`].
//! * `PATCH  /sources/{name}` — body `{ kind?, path?, enabled? }` (unknown
//!   fields rejected, at least one field required); [`MailSource`].
//! * `DELETE /sources/{name}` — removed [`MailSource`]. Central messages,
//!   tags, occurrences, blobs and per-file cursor audit rows are retained.
//! * `POST   /reload` — [`SourceReloadOutcome`] (configuration reload only, no
//!   scan).
//! * `POST   /scan` — optional query `?source=<name>` or JSON body
//!   `{ "source": "<name>" }` (unknown fields rejected; supplying both is
//!   invalid); empty body/query scans every enabled source. Returns
//!   [`ScanResponse`] `{ mode: "all"|"source", cycle? | source? }` where
//!   `cycle` is [`MailScanCycleOutcome`] for `mode = "all"` and `source` is
//!   [`CentralIngestResult`] for `mode = "source"`. Never starts the worker.
//! * `GET    /sources/{name}/files?limit=<n>` — [`SourceFilesResponse`]
//!   `{ source, files, count, total, limit, truncated }`: durable per-file
//!   cursor/status rows ordered by `file_key` ascending, bounded to `limit`
//!   (default/max [`DEFAULT_LIST_LIMIT`]/[`MAX_LIST_LIMIT`]).
//! * `GET    /occurrences?tag=<canonical>&after=<seq>&limit=<n>&first_only=<bool>&source=<name>`
//!   — [`OccurrenceListResponse`]: `{ occurrences: [{ occurrence, message }],
//!   count, limit, after, next_after, has_more }`. `tag` is required and is
//!   canonicalized like stored central subject tags (`SA3#130`); `after`
//!   defaults to `0`; `limit` defaults to 100 and must be 1..=500;
//!   `first_only` defaults to `false` (`true` matches only `is_first` tags for
//!   legacy first-detected compatibility; `false` matches any detected tag);
//!   optional `source` filters by validated source name. Ordered by ascending
//!   occurrence sequence; metadata only (no raw MIME/body bytes).
//! * `GET    /messages?after_seq=&limit=&source=&tag=&parse_status=&message_id=`
//!   — [`MessageListResponse`]:
//!   `{ messages: [{ message, tags }], count, limit, after_seq,
//!   next_after_seq, has_more }`. Messages are ordered by ascending `seq`;
//!   `limit` defaults to 100 and must be between 1 and 500; filters are
//!   non-empty strings and unknown query fields are rejected. `tag` matches
//!   the normalized stored tag (`tag_norm`).
//! * `GET    /messages/{seq}` — [`MessageDetailResponse`]:
//!   `{ message, tags, occurrences }`. Invalid or missing `seq` is `404`.
//! * `GET    /messages/{seq}/raw` — streams the content-addressed raw MIME
//!   blob as `Content-Type: message/rfc822`,
//!   `Content-Disposition: inline; filename="message-<seq>.eml"`,
//!   `Cache-Control: no-store` and explicit `Content-Length`. `404` when the
//!   message or blob is missing.
//! * `GET    /messages/{seq}/body` — streams the decoded plain-text body blob
//!   as `Content-Type: text/plain; charset=utf-8` with explicit
//!   `Content-Length` and `Cache-Control: no-store`. `404` when the message,
//!   body reference or body blob is missing.
//! * `POST   /verify-storage` — [`StorageVerificationReport`] (explicit full
//!   digest audit of every referenced blob; can be expensive).
//! * `POST   /prune` — body `{ "cutoff": "<RFC3339>", "dry_run": bool,
//!   "confirm": bool }` (unknown fields rejected); [`PruneReport`]. Missing or
//!   false `confirm` returns `409 confirmation_required`; an invalid/missing
//!   cutoff returns `422 validation_failed`. Explicit only; never automatic.
//! * `POST   /prune/orphans` — body `{ "dry_run": bool, "confirm": bool }`
//!   (unknown fields rejected); [`PruneOrphanBlobsReport`]. Missing or false
//!   `confirm` returns `409 confirmation_required`.
//! * `POST   /worker/start` — starts the background scan worker (idempotent)
//!   and returns [`WorkerControlResponse`] `{ worker_running }`.
//! * `POST   /worker/stop` — stops and joins the background scan worker
//!   (idempotent) and returns [`WorkerControlResponse`] `{ worker_running }`.
//!
//! Construction of [`crate::AppState`] never starts the scan worker or runs an
//! initial scan; periodic worker startup belongs to the service entry point
//! (S7-26/S7-27). Operators may also use the explicit worker routes above.
//!
//! # Errors, bodies and limits
//!
//! Every error response uses the typed
//! [`glue_meetings::api::ErrorResponse`] shape
//! `{ "error": "<code>", "message": "<bounded message>" }`. Messages are
//! bounded and never include raw MIME, body text or secrets. Blocking store,
//! source, ingest, prune and verification calls run on
//! `tokio::task::spawn_blocking`.
//!
//! JSON request bodies are limited to 1 MiB (`413 payload_too_large`);
//! malformed JSON and unknown JSON fields return `400 invalid_request`;
//! invalid query values/unknown query fields return `400 invalid_query`.
//!
//! Status mapping: missing source/message/blob and unknown scan source ->
//! `404 not_found`; duplicate source name/path or disabled selection ->
//! `409 conflict`; missing/false prune confirmation ->
//! `409 confirmation_required`; source configuration validation, invalid
//! cutoff and invalid close-time values -> `422 validation_failed`; missing
//! mail service, worker-spawn failure and SQLite storage errors ->
//! `503 unavailable`; corrupt/missing-and-unexpected blobs, schema and other
//! internal failures -> `500 internal_error`.
//!
//! Blob streaming validates the digest via the content-addressed blob store,
//! rejects a symlinked/non-directory blob root and symlinked/non-regular blob
//! entries, and streams the file with `tokio::fs::File`/`ReaderStream` without
//! loading the whole blob into memory. Content digests are verified by
//! `POST /verify-storage`, not on every stream request.

#![forbid(unsafe_code)]

use std::fs;
use std::io;

use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use glue_meetings::api::ErrorResponse;
use glue_meetings::blobs::BlobError;
use glue_meetings::mail::blobs::MailBlobError;
use glue_meetings::mail::ingest::{CentralIngestError, CentralIngestResult};
use glue_meetings::mail::service::{
    CentralMailService, MailScanCycleOutcome, MailServiceError, PruneRequest,
};
use glue_meetings::mail::sources::{
    add_source, edit_source, get_source, list_source_file_states, list_sources, parse_source_kind,
    remove_source, validate_source_name, MailSource, MailSourceError, MailSourceInput,
    MailSourceUpdate,
};
use glue_meetings::mail::store::{
    CentralMailStore, CentralMessage, MailMessageTag, MailOccurrence, MailStoreError, MessageQuery,
    SourceFileState, TaggedOccurrence, MAX_QUERY_LIMIT,
};
use glue_meetings::policy::canonical_meeting_tag;
use glue_meetings::runtime::bounded_message;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio_util::io::ReaderStream;

use crate::state::AppState;

/// Maximum JSON request body accepted by the internal mail API.
const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
/// Default bounded page size for message and source-file listings.
pub const DEFAULT_LIST_LIMIT: usize = 100;
/// Maximum accepted page size for message and source-file listings.
pub const MAX_LIST_LIMIT: usize = 500;

// ---------------------------------------------------------------------------
// Request and response models
// ---------------------------------------------------------------------------

/// Response body for `GET /internal/v1/meetings/mail/sources`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceListResponse {
    pub sources: Vec<MailSource>,
    pub count: usize,
    pub config_revision: Option<String>,
    pub reloaded_at: Option<String>,
}

/// Request body for `POST /internal/v1/meetings/mail/sources`.
///
/// `kind` is parsed with the domain source-kind parser (`mbox`, `eml`,
/// `thunderbird` and accepted aliases); `enabled` defaults to `true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddSourceRequest {
    pub name: String,
    pub kind: String,
    pub path: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

/// Request body for `PATCH /internal/v1/meetings/mail/sources/{name}`.
///
/// The source name is immutable and is not part of the update; unknown fields
/// are rejected and at least one of `kind`, `path`, `enabled` is required.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateSourceRequest {
    pub kind: Option<String>,
    pub path: Option<String>,
    pub enabled: Option<bool>,
}

/// Optional JSON body for `POST /internal/v1/meetings/mail/scan`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanRequest {
    pub source: Option<String>,
}

/// Response body for `POST /internal/v1/meetings/mail/scan`.
///
/// `mode` is `"all"` with `cycle` set for an all-enabled cycle, or `"source"`
/// with `source` set for a named on-demand scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResponse {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle: Option<MailScanCycleOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<CentralIngestResult>,
}

impl ScanResponse {
    pub fn all(cycle: MailScanCycleOutcome) -> Self {
        Self {
            mode: "all".to_owned(),
            cycle: Some(cycle),
            source: None,
        }
    }

    pub fn named(source: CentralIngestResult) -> Self {
        Self {
            mode: "source".to_owned(),
            cycle: None,
            source: Some(source),
        }
    }
}

/// Response body for `GET /internal/v1/meetings/mail/sources/{name}/files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFilesResponse {
    pub source: String,
    pub files: Vec<SourceFileState>,
    pub count: usize,
    pub total: usize,
    pub limit: usize,
    pub truncated: bool,
}

/// One central message plus its indexed subject tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageWithTags {
    pub message: CentralMessage,
    pub tags: Vec<MailMessageTag>,
}

/// Response body for `GET /internal/v1/meetings/mail/occurrences`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OccurrenceListResponse {
    pub occurrences: Vec<TaggedOccurrence>,
    pub count: usize,
    pub limit: usize,
    pub after: i64,
    pub next_after: i64,
    pub has_more: bool,
}

/// Response body for `GET /internal/v1/meetings/mail/messages`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageListResponse {
    pub messages: Vec<MessageWithTags>,
    pub count: usize,
    pub limit: usize,
    pub after_seq: Option<i64>,
    pub next_after_seq: Option<i64>,
    pub has_more: bool,
}

/// Response body for `GET /internal/v1/meetings/mail/messages/{seq}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDetailResponse {
    pub message: CentralMessage,
    pub tags: Vec<MailMessageTag>,
    pub occurrences: Vec<MailOccurrence>,
}

/// Request body for `POST /internal/v1/meetings/mail/prune`.
///
/// `cutoff` is required and must be RFC 3339; `dry_run` and `confirm` default
/// to `false`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PruneApiRequest {
    pub cutoff: Option<String>,
    pub dry_run: bool,
    pub confirm: bool,
}

/// Request body for `POST /internal/v1/meetings/mail/prune/orphans`.
///
/// `dry_run` and `confirm` default to `false`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PruneOrphansRequest {
    pub dry_run: bool,
    pub confirm: bool,
}

/// Response body for worker start/stop endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerControlResponse {
    pub worker_running: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NoQuery {}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ScanQuery {
    source: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SourceFilesQuery {
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OccurrencesQuery {
    tag: Option<String>,
    after: Option<String>,
    limit: Option<String>,
    first_only: Option<String>,
    source: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MessagesQuery {
    after_seq: Option<String>,
    limit: Option<String>,
    source: Option<String>,
    tag: Option<String>,
    parse_status: Option<String>,
    message_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Error, body, query and response helpers
// ---------------------------------------------------------------------------

fn typed_error(status: StatusCode, code: &str, message: impl AsRef<str>) -> Response {
    let message = bounded_message(message.as_ref());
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

fn payload_too_large() -> Response {
    typed_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("request body exceeds {MAX_JSON_BODY_BYTES} bytes"),
    )
}

fn not_found(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::NOT_FOUND, "not_found", message)
}

fn conflict(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::CONFLICT, "conflict", message)
}

fn confirmation_required(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::CONFLICT, "confirmation_required", message)
}

fn unavailable(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
}

fn internal_error(message: impl AsRef<str>) -> Response {
    typed_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
}

fn task_error(error: tokio::task::JoinError) -> Response {
    internal_error(format!("mail task failed: {error}"))
}

fn blob_error(error: MailBlobError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MailBlobError::Blob(BlobError::MissingBlob { .. }) => not_found(message),
        _ => internal_error(message),
    }
}

fn store_error(error: MailStoreError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MailStoreError::Validation { .. } | MailStoreError::InvalidLimit { .. } => {
            validation_failed(message)
        }
        MailStoreError::Blob(inner) => blob_error(inner),
        MailStoreError::Sqlite(_) => unavailable(message),
        _ => internal_error(message),
    }
}

fn source_error(error: MailSourceError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MailSourceError::Validation { .. }
        | MailSourceError::InvalidKind { .. }
        | MailSourceError::InvalidTimestamp { .. }
        | MailSourceError::DuplicateSelection { .. } => validation_failed(message),
        MailSourceError::DuplicateName { .. }
        | MailSourceError::DuplicatePath { .. }
        | MailSourceError::Disabled { .. } => conflict(message),
        MailSourceError::NotFound { .. } | MailSourceError::UnknownSource { .. } => {
            not_found(message)
        }
        MailSourceError::Store(inner) => store_error(inner),
        MailSourceError::Sqlite(_) => unavailable(message),
    }
}

fn reader_source_error(error: glue_meetings::mail::source::MailSourceError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        glue_meetings::mail::source::MailSourceError::NotFound { .. } => not_found(message),
        _ => internal_error(message),
    }
}

fn ingest_error(error: CentralIngestError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        CentralIngestError::Store(inner) => store_error(inner),
        CentralIngestError::Source(inner) => reader_source_error(inner),
        CentralIngestError::SourceConfig(inner) => source_error(inner),
        CentralIngestError::UnknownSource { .. } => not_found(message),
        CentralIngestError::InvalidTimestamp { .. } => validation_failed(message),
        CentralIngestError::Sqlite(_) => unavailable(message),
        _ => internal_error(message),
    }
}

fn service_error(error: MailServiceError) -> Response {
    let message = bounded_message(&error.to_string());
    match error {
        MailServiceError::Store(inner) => store_error(inner),
        MailServiceError::Blob(inner) => blob_error(inner),
        MailServiceError::Source(inner) => source_error(inner),
        MailServiceError::Ingest(inner) => ingest_error(inner),
        MailServiceError::Sqlite(_) => unavailable(message),
        MailServiceError::InvalidScanInterval(_) | MailServiceError::InvalidCutoff => {
            validation_failed(message)
        }
        MailServiceError::PruneConfirmationRequired => confirmation_required(message),
        MailServiceError::WorkerSpawn { .. } => unavailable(message),
    }
}

fn mail_for(state: &AppState) -> Result<std::sync::Arc<CentralMailService>, Response> {
    state
        .mail_service()
        .cloned()
        .ok_or_else(|| unavailable("mail service is not available for this role"))
}

async fn read_body(body: Result<Bytes, BytesRejection>) -> Result<Bytes, Response> {
    match body {
        Ok(bytes) if bytes.len() > MAX_JSON_BODY_BYTES => Err(payload_too_large()),
        Ok(bytes) => Ok(bytes),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            Err(payload_too_large())
        }
        Err(_) => Err(invalid_request("failed to read request body")),
    }
}

fn parse_required_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Response> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(invalid_request("request body must be a JSON object"));
    }
    serde_json::from_slice::<T>(bytes)
        .map_err(|error| invalid_request(format!("invalid JSON body: {error}")))
}

fn parse_optional_json<T: Default + DeserializeOwned>(bytes: &[u8]) -> Result<T, Response> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice::<T>(bytes)
        .map_err(|error| invalid_request(format!("invalid JSON body: {error}")))
}

fn parse_query<T: Default + DeserializeOwned>(raw: Option<String>) -> Result<T, Response> {
    match raw {
        None => Ok(T::default()),
        Some(raw) if raw.trim().is_empty() => Ok(T::default()),
        Some(raw) => serde_urlencoded::from_str::<T>(&raw)
            .map_err(|error| invalid_query(format!("invalid query string: {error}"))),
    }
}

fn parse_bounded_limit(
    raw: Option<&str>,
    default: usize,
    min: usize,
    max: usize,
    field: &str,
) -> Result<usize, Response> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let parsed = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| invalid_query(format!("{field} must be a non-negative integer")))?;
    if parsed < min || parsed > max {
        return Err(invalid_query(format!(
            "{field} must be between {min} and {max}"
        )));
    }
    Ok(parsed)
}

fn non_empty_filter(value: Option<String>, field: &str) -> Result<Option<String>, Response> {
    match value {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(invalid_query(format!("{field} must not be empty")))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
    }
}

fn parse_optional_source_name(
    value: Option<String>,
    field: &str,
) -> Result<Option<String>, Response> {
    match non_empty_filter(value, field)? {
        None => Ok(None),
        Some(name) => {
            validate_source_name(&name)
                .map_err(|error| invalid_query(format!("{field}: {error}")))?;
            Ok(Some(name))
        }
    }
}

fn now_rfc3339() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    match DateTime::<Utc>::from_timestamp(seconds, now.subsec_nanos()) {
        Some(moment) => moment.to_rfc3339_opts(SecondsFormat::Micros, true),
        None => "1970-01-01T00:00:00.000000Z".to_owned(),
    }
}

fn require_no_query(raw: Option<String>) -> Result<(), Response> {
    let _: NoQuery = parse_query(raw)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Health, sources and reload
// ---------------------------------------------------------------------------

/// `GET /internal/v1/meetings/mail/health`.
pub(crate) async fn mail_health(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || service.health()).await {
        Ok(health) => Json(health).into_response(),
        Err(error) => task_error(error),
    }
}

/// `GET /internal/v1/meetings/mail/sources`.
pub(crate) async fn mail_list_sources(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || -> Result<SourceListResponse, MailServiceError> {
        let sources = list_sources(service.store())?;
        let snapshot = service.sources_snapshot();
        Ok(SourceListResponse {
            count: sources.len(),
            sources,
            config_revision: snapshot.as_ref().map(|s| s.config_revision.clone()),
            reloaded_at: snapshot.map(|s| s.reloaded_at),
        })
    })
    .await
    {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

/// `GET /internal/v1/meetings/mail/sources/{name}`.
pub(crate) async fn mail_get_source(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || -> Result<Option<MailSource>, MailSourceError> {
        validate_source_name(&name)?;
        get_source(service.store(), &name)
    })
    .await
    {
        Ok(Ok(Some(source))) => Json(source).into_response(),
        Ok(Ok(None)) => not_found("mail source not found"),
        Ok(Err(error)) => source_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/mail/sources`.
pub(crate) async fn mail_add_source(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: AddSourceRequest = match parse_required_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let kind = match parse_source_kind(&request.kind) {
        Ok(kind) => kind,
        Err(error) => return source_error(error),
    };
    let input = MailSourceInput {
        name: request.name,
        kind,
        path: request.path,
        enabled: request.enabled,
    };
    let now = now_rfc3339();
    match tokio::task::spawn_blocking(move || -> Result<MailSource, MailSourceError> {
        add_source(service.store(), &input, &now)
    })
    .await
    {
        Ok(Ok(source)) => (StatusCode::CREATED, Json(source)).into_response(),
        Ok(Err(error)) => source_error(error),
        Err(error) => task_error(error),
    }
}

/// `PATCH /internal/v1/meetings/mail/sources/{name}`.
pub(crate) async fn mail_update_source(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: UpdateSourceRequest = match parse_required_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.kind.is_none() && request.path.is_none() && request.enabled.is_none() {
        return validation_failed("at least one of kind, path or enabled is required");
    }
    let kind = match request.kind {
        Some(raw) => match parse_source_kind(&raw) {
            Ok(kind) => Some(kind),
            Err(error) => return source_error(error),
        },
        None => None,
    };
    let update = MailSourceUpdate {
        kind,
        path: request.path,
        enabled: request.enabled,
    };
    let now = now_rfc3339();
    match tokio::task::spawn_blocking(move || -> Result<MailSource, MailSourceError> {
        edit_source(service.store(), &name, &update, &now)
    })
    .await
    {
        Ok(Ok(source)) => Json(source).into_response(),
        Ok(Err(error)) => source_error(error),
        Err(error) => task_error(error),
    }
}

/// `DELETE /internal/v1/meetings/mail/sources/{name}`.
pub(crate) async fn mail_delete_source(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || -> Result<MailSource, MailSourceError> {
        remove_source(service.store(), &name)
    })
    .await
    {
        Ok(Ok(source)) => Json(source).into_response(),
        Ok(Err(error)) => source_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/mail/reload`.
pub(crate) async fn mail_reload(State(state): State<AppState>) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || service.reload_sources()).await {
        Ok(Ok(outcome)) => Json(outcome).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/mail/scan`.
pub(crate) async fn mail_scan(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let query: ScanQuery = match parse_query(raw_query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let payload: ScanRequest = match parse_optional_json(&bytes) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let query_source = match non_empty_filter(query.source, "source") {
        Ok(source) => source,
        Err(response) => return response,
    };
    let body_source = match non_empty_filter(payload.source, "source") {
        Ok(source) => source,
        Err(response) => return response,
    };
    let target = match (query_source, body_source) {
        (Some(_), Some(_)) => {
            return invalid_request(
                "source must be supplied either as query or JSON body, not both",
            )
        }
        (Some(source), None) | (None, Some(source)) => Some(source),
        (None, None) => None,
    };
    let target = match parse_optional_source_name(target, "source") {
        Ok(target) => target,
        Err(response) => return response,
    };
    let outcome = tokio::task::spawn_blocking(move || -> Result<ScanResponse, MailServiceError> {
        match target {
            Some(name) => service.scan_source(&name).map(ScanResponse::named),
            None => service.run_cycle().map(ScanResponse::all),
        }
    })
    .await;
    match outcome {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

/// `GET /internal/v1/meetings/mail/sources/{name}/files`.
pub(crate) async fn mail_source_files(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let query: SourceFilesQuery = match parse_query(raw_query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let limit = match parse_bounded_limit(
        query.limit.as_deref(),
        DEFAULT_LIST_LIMIT,
        1,
        MAX_LIST_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || -> Result<SourceFilesResponse, MailServiceError> {
        validate_source_name(&name)?;
        let store = service.store();
        if get_source(store, &name)?.is_none() {
            return Err(MailServiceError::Source(MailSourceError::NotFound {
                name: name.clone(),
            }));
        }
        let mut files = list_source_file_states(store, &name)?;
        let total = files.len();
        let truncated = total > limit;
        files.truncate(limit);
        Ok(SourceFilesResponse {
            source: name,
            count: files.len(),
            files,
            total,
            limit,
            truncated,
        })
    })
    .await
    {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

// ---------------------------------------------------------------------------
// Occurrence cursors
// ---------------------------------------------------------------------------

fn parse_occurrence_tag(raw: Option<String>) -> Result<String, Response> {
    let Some(raw) = raw else {
        return Err(invalid_query("tag is required"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err(invalid_query(
            "tag must be a canonical meeting tag such as SA3#130",
        ));
    }
    canonical_meeting_tag(trimmed)
        .ok_or_else(|| invalid_query("tag must be a canonical meeting tag such as SA3#130"))
}

fn fetch_tagged_occurrences(
    store: &CentralMailStore,
    tag_norm: &str,
    after: i64,
    limit: usize,
    first_only: bool,
    source_name: Option<&str>,
) -> Result<OccurrenceListResponse, MailStoreError> {
    let fetch = |cursor: i64, page_limit: usize| -> Result<Vec<TaggedOccurrence>, MailStoreError> {
        if first_only {
            store.list_messages_by_first_tag_after_occurrence(tag_norm, cursor, page_limit)
        } else {
            store.list_messages_by_tag_after_occurrence(tag_norm, cursor, page_limit)
        }
    };
    let Some(source_name) = source_name else {
        let occurrences = fetch(after, limit)?;
        let count = occurrences.len();
        let next_after = occurrences
            .last()
            .map(|tagged| tagged.occurrence.seq)
            .unwrap_or(after);
        let has_more = count == limit;
        return Ok(OccurrenceListResponse {
            occurrences,
            count,
            limit,
            after,
            next_after,
            has_more,
        });
    };

    // The central store tag query does not take a source filter; scan bounded
    // pages and collect at most `limit + 1` matching rows so `next_after` and
    // `has_more` stay exact.
    let mut matches = Vec::new();
    let mut cursor = after;
    let mut has_more = false;
    loop {
        let rows = fetch(cursor, MAX_QUERY_LIMIT)?;
        let fetched = rows.len();
        if fetched == 0 {
            break;
        }
        let mut last_seq = cursor;
        for row in rows {
            last_seq = row.occurrence.seq;
            if row.occurrence.source_name == source_name {
                if matches.len() >= limit {
                    has_more = true;
                    break;
                }
                matches.push(row);
            }
        }
        if has_more || fetched < MAX_QUERY_LIMIT || last_seq <= cursor {
            break;
        }
        cursor = last_seq;
    }
    let count = matches.len();
    let next_after = matches
        .last()
        .map(|tagged| tagged.occurrence.seq)
        .unwrap_or(after);
    Ok(OccurrenceListResponse {
        occurrences: matches,
        count,
        limit,
        after,
        next_after,
        has_more,
    })
}

/// `GET /internal/v1/meetings/mail/occurrences`.
pub(crate) async fn mail_list_occurrences(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let query: OccurrencesQuery = match parse_query(raw_query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let tag_norm = match parse_occurrence_tag(query.tag) {
        Ok(tag) => tag,
        Err(response) => return response,
    };
    let after = match query.after {
        None => 0,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => return invalid_query("after must be a non-negative integer"),
        },
    };
    let limit = match parse_bounded_limit(
        query.limit.as_deref(),
        DEFAULT_LIST_LIMIT,
        1,
        MAX_LIST_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let first_only = match query.first_only {
        None => false,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" => true,
            "false" => false,
            _ => return invalid_query("first_only must be true or false"),
        },
    };
    let source_name = match parse_optional_source_name(query.source, "source") {
        Ok(source) => source,
        Err(response) => return response,
    };

    match tokio::task::spawn_blocking(move || {
        fetch_tagged_occurrences(
            service.store(),
            &tag_norm,
            after,
            limit,
            first_only,
            source_name.as_deref(),
        )
    })
    .await
    {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => store_error(error),
        Err(error) => task_error(error),
    }
}

// ---------------------------------------------------------------------------
// Messages and blob streaming
// ---------------------------------------------------------------------------

/// `GET /internal/v1/meetings/mail/messages`.
pub(crate) async fn mail_list_messages(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let query: MessagesQuery = match parse_query(raw_query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let after_seq = match query.after_seq {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => Some(value),
            _ => return invalid_query("after_seq must be a non-negative integer"),
        },
    };
    let limit = match parse_bounded_limit(
        query.limit.as_deref(),
        DEFAULT_LIST_LIMIT,
        1,
        MAX_LIST_LIMIT,
        "limit",
    ) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let source_name = match parse_optional_source_name(query.source, "source") {
        Ok(source) => source,
        Err(response) => return response,
    };
    let tag_norm = match non_empty_filter(query.tag, "tag") {
        Ok(tag) => tag,
        Err(response) => return response,
    };
    let parse_status = match non_empty_filter(query.parse_status, "parse_status") {
        Ok(status) => status,
        Err(response) => return response,
    };
    let message_id = match non_empty_filter(query.message_id, "message_id") {
        Ok(message_id) => message_id,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || -> Result<MessageListResponse, MailStoreError> {
        let store = service.store();
        let mut message_query = MessageQuery::new().limit(limit);
        if let Some(after_seq) = after_seq {
            message_query = message_query.after_seq(after_seq);
        }
        if let Some(source_name) = source_name {
            message_query = message_query.source_name(source_name);
        }
        if let Some(tag_norm) = tag_norm {
            message_query = message_query.tag_norm(tag_norm);
        }
        if let Some(parse_status) = parse_status {
            message_query = message_query.parse_status(parse_status);
        }
        if let Some(message_id) = message_id {
            message_query = message_query.message_id(message_id);
        }
        let messages = store.list_messages(&message_query)?;
        let has_more = messages.len() == limit;
        let mut items = Vec::with_capacity(messages.len());
        for message in messages {
            let tags = store.list_tags(&message.raw_sha256)?;
            items.push(MessageWithTags { message, tags });
        }
        let next_after_seq = items.last().map(|item| item.message.seq);
        Ok(MessageListResponse {
            count: items.len(),
            messages: items,
            limit,
            after_seq,
            next_after_seq,
            has_more,
        })
    })
    .await
    {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => store_error(error),
        Err(error) => task_error(error),
    }
}

fn parse_seq_path(raw: &str) -> Option<i64> {
    match raw.trim().parse::<i64>() {
        Ok(seq) if seq > 0 => Some(seq),
        _ => None,
    }
}

/// `GET /internal/v1/meetings/mail/messages/{seq}`.
pub(crate) async fn mail_get_message(
    State(state): State<AppState>,
    AxumPath(seq): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let Some(seq) = parse_seq_path(&seq) else {
        return not_found("mail message not found");
    };
    match tokio::task::spawn_blocking(
        move || -> Result<Option<MessageDetailResponse>, MailStoreError> {
            let store = service.store();
            let Some(message) = store.get_message_by_seq(seq)? else {
                return Ok(None);
            };
            let tags = store.list_tags(&message.raw_sha256)?;
            let occurrences = store.list_occurrences_for_message(&message.raw_sha256)?;
            Ok(Some(MessageDetailResponse {
                message,
                tags,
                occurrences,
            }))
        },
    )
    .await
    {
        Ok(Ok(Some(response))) => Json(response).into_response(),
        Ok(Ok(None)) => not_found("mail message not found"),
        Ok(Err(error)) => store_error(error),
        Err(error) => task_error(error),
    }
}

#[derive(Debug, Clone, Copy)]
enum BlobKind {
    Raw,
    Body,
}

enum PreparedBlob {
    Ready { file: fs::File, size: u64 },
    Missing(String),
    Internal(String),
}

fn prepare_blob(service: &CentralMailService, seq: i64, kind: BlobKind) -> PreparedBlob {
    let store = service.store();
    let message = match store.get_message_by_seq(seq) {
        Ok(Some(message)) => message,
        Ok(None) => return PreparedBlob::Missing("mail message not found".to_owned()),
        Err(error) => return PreparedBlob::Internal(bounded_message(&error.to_string())),
    };
    let digest = match kind {
        BlobKind::Raw => message.raw_sha256,
        BlobKind::Body => match message.body_sha256 {
            Some(digest) => digest,
            None => return PreparedBlob::Missing("mail message has no decoded body".to_owned()),
        },
    };
    let blobs = store.blobs();
    let root = blobs.root();
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return PreparedBlob::Internal(
                    "mail blob root is not a regular directory".to_owned(),
                );
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return PreparedBlob::Missing("mail blob is missing".to_owned())
        }
        Err(error) => {
            return PreparedBlob::Internal(bounded_message(&format!(
                "failed to inspect mail blob root: {error}"
            )))
        }
    }
    let path = match blobs.path_for(&digest) {
        Ok(path) => path,
        Err(error) => return PreparedBlob::Internal(bounded_message(&error.to_string())),
    };
    if path.parent() != Some(root) || !path.starts_with(root) {
        return PreparedBlob::Internal("mail blob path escapes the blob root".to_owned());
    }
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return PreparedBlob::Internal("mail blob path is not a regular file".to_owned());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return PreparedBlob::Missing("mail blob is missing".to_owned())
        }
        Err(error) => {
            return PreparedBlob::Internal(bounded_message(&format!(
                "failed to inspect mail blob: {error}"
            )))
        }
    }
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return PreparedBlob::Missing("mail blob is missing".to_owned())
        }
        Err(error) => {
            return PreparedBlob::Internal(bounded_message(&format!(
                "failed to open mail blob: {error}"
            )))
        }
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            return PreparedBlob::Internal(bounded_message(&format!(
                "failed to inspect mail blob: {error}"
            )))
        }
    };
    if !metadata.file_type().is_file() {
        return PreparedBlob::Internal("mail blob path is not a regular file".to_owned());
    }
    PreparedBlob::Ready {
        file,
        size: metadata.len(),
    }
}

fn content_length_header(size: u64) -> Option<HeaderValue> {
    HeaderValue::from_str(&size.to_string()).ok()
}

async fn stream_message_blob(state: AppState, seq: String, kind: BlobKind) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let Some(seq) = parse_seq_path(&seq) else {
        return not_found("mail message not found");
    };
    let prepared = tokio::task::spawn_blocking(move || prepare_blob(&service, seq, kind)).await;
    let (file, size) = match prepared {
        Ok(PreparedBlob::Ready { file, size }) => (file, size),
        Ok(PreparedBlob::Missing(message)) => return not_found(message),
        Ok(PreparedBlob::Internal(message)) => return internal_error(message),
        Err(error) => return task_error(error),
    };
    let Some(content_length) = content_length_header(size) else {
        return internal_error("failed to encode blob content length");
    };
    let stream = ReaderStream::new(tokio::fs::File::from_std(file));
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    match kind {
        BlobKind::Raw => {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("message/rfc822"),
            );
            if let Ok(disposition) =
                HeaderValue::from_str(&format!("inline; filename=\"message-{seq}.eml\""))
            {
                headers.insert(header::CONTENT_DISPOSITION, disposition);
            }
        }
        BlobKind::Body => {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            if let Ok(disposition) =
                HeaderValue::from_str(&format!("inline; filename=\"message-{seq}.txt\""))
            {
                headers.insert(header::CONTENT_DISPOSITION, disposition);
            }
        }
    }
    headers.insert(header::CONTENT_LENGTH, content_length);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `GET /internal/v1/meetings/mail/messages/{seq}/raw`.
pub(crate) async fn mail_message_raw(
    State(state): State<AppState>,
    AxumPath(seq): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    stream_message_blob(state, seq, BlobKind::Raw).await
}

/// `GET /internal/v1/meetings/mail/messages/{seq}/body`.
pub(crate) async fn mail_message_body(
    State(state): State<AppState>,
    AxumPath(seq): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if let Err(response) = require_no_query(raw_query) {
        return response;
    }
    stream_message_blob(state, seq, BlobKind::Body).await
}

// ---------------------------------------------------------------------------
// Storage verification, explicit prune and worker control
// ---------------------------------------------------------------------------

/// `POST /internal/v1/meetings/mail/verify-storage`.
pub(crate) async fn mail_verify_storage(State(state): State<AppState>) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || service.verify_storage()).await {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/mail/prune`.
pub(crate) async fn mail_prune(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: PruneApiRequest = match parse_required_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if !request.confirm {
        return confirmation_required("mail prune requires explicit operator confirmation");
    }
    let Some(cutoff) = request
        .cutoff
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return validation_failed("cutoff is required and must be an RFC 3339 timestamp");
    };
    let prune_request = match PruneRequest::from_rfc3339(cutoff, request.dry_run, true) {
        Ok(request) => request,
        Err(error) => return service_error(error),
    };
    match tokio::task::spawn_blocking(move || service.prune_older_than(&prune_request)).await {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/mail/prune/orphans`.
pub(crate) async fn mail_prune_orphans(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request: PruneOrphansRequest = match parse_required_json(&bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if !request.confirm {
        return confirmation_required("orphan blob prune requires explicit operator confirmation");
    }
    match tokio::task::spawn_blocking(move || {
        service.prune_orphan_blobs(request.dry_run, request.confirm)
    })
    .await
    {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/mail/worker/start`.
pub(crate) async fn mail_worker_start(State(state): State<AppState>) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || -> Result<bool, MailServiceError> {
        service.start_worker()?;
        Ok(service.worker_running())
    })
    .await
    {
        Ok(Ok(worker_running)) => Json(WorkerControlResponse { worker_running }).into_response(),
        Ok(Err(error)) => service_error(error),
        Err(error) => task_error(error),
    }
}

/// `POST /internal/v1/meetings/mail/worker/stop`.
pub(crate) async fn mail_worker_stop(State(state): State<AppState>) -> Response {
    let service = match mail_for(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || -> bool {
        service.stop_worker();
        service.worker_running()
    })
    .await
    {
        Ok(worker_running) => Json(WorkerControlResponse { worker_running }).into_response(),
        Err(error) => task_error(error),
    }
}

/// Internal supervisor shared-mail routes, mounted only on the internal
/// router for `Role::MeetingsSupervisor`.
pub(crate) fn mail_internal_routes() -> Router<AppState> {
    Router::new()
        .route("/internal/v1/meetings/mail/health", get(mail_health))
        .route(
            "/internal/v1/meetings/mail/sources",
            get(mail_list_sources).post(mail_add_source),
        )
        .route(
            "/internal/v1/meetings/mail/sources/{name}",
            get(mail_get_source)
                .patch(mail_update_source)
                .delete(mail_delete_source),
        )
        .route(
            "/internal/v1/meetings/mail/sources/{name}/files",
            get(mail_source_files),
        )
        .route("/internal/v1/meetings/mail/reload", post(mail_reload))
        .route("/internal/v1/meetings/mail/scan", post(mail_scan))
        .route(
            "/internal/v1/meetings/mail/occurrences",
            get(mail_list_occurrences),
        )
        .route(
            "/internal/v1/meetings/mail/messages",
            get(mail_list_messages),
        )
        .route(
            "/internal/v1/meetings/mail/messages/{seq}",
            get(mail_get_message),
        )
        .route(
            "/internal/v1/meetings/mail/messages/{seq}/raw",
            get(mail_message_raw),
        )
        .route(
            "/internal/v1/meetings/mail/messages/{seq}/body",
            get(mail_message_body),
        )
        .route(
            "/internal/v1/meetings/mail/verify-storage",
            post(mail_verify_storage),
        )
        .route("/internal/v1/meetings/mail/prune", post(mail_prune))
        .route(
            "/internal/v1/meetings/mail/prune/orphans",
            post(mail_prune_orphans),
        )
        .route(
            "/internal/v1/meetings/mail/worker/start",
            post(mail_worker_start),
        )
        .route(
            "/internal/v1/meetings/mail/worker/stop",
            post(mail_worker_stop),
        )
}
