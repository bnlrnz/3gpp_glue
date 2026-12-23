//! Specs internal API: locked title-catalog update/check operations.
//!
//! These routes are mounted only on the Specs role's internal router. Each
//! request is a bounded JSON object with optional legacy selector fields; the
//! response is the compact update/check summary also emitted by `glue specs
//! catalog --json`. Network fetches use the shared native title-page source
//! and happen only when the selection requests a refresh; check-only requests
//! never fetch or rewrite the catalog.

use std::path::{Component, PathBuf};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use glue_3gpp::{CatalogUpdateSelection, NativeTitleSource, UpdateOutcome};
use glue_specs::SpecsCatalogError;
use serde::{Deserialize, Serialize};

use crate::routes::json_error;
use crate::state::AppState;

/// Maximum JSON request body accepted by Specs internal POST endpoints.
const MAX_JSON_BODY_BYTES: usize = 64 * 1024;

/// Request body for `POST /internal/v1/specs/catalog/{update,check}`.
///
/// All fields are optional; selectors follow the legacy comma-separated
/// `--series`/`--documents` syntax. The check endpoint always forces
/// `check = true`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogRequest {
    #[serde(default)]
    pub series: Option<String>,
    #[serde(default)]
    pub documents: Option<String>,
    #[serde(default)]
    pub all_series: bool,
    #[serde(default)]
    pub check: bool,
    /// Optional absolute static directory (must not contain `..`). Defaults to
    /// the runtime's configured archive directory.
    #[serde(default)]
    pub static_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct CatalogSummary {
    fetched_series: Vec<String>,
    failed_series: Vec<String>,
    warnings: Vec<String>,
    missing_requested: Vec<String>,
    check_missing: Vec<String>,
    wrote_catalog: bool,
    exit_code: i32,
    error: Option<String>,
    catalog_count: usize,
    catalog_generated_at: Option<String>,
}

impl CatalogSummary {
    fn from_outcome(outcome: &UpdateOutcome) -> Self {
        Self {
            fetched_series: outcome.fetched_series.clone(),
            failed_series: outcome.failed_series.clone(),
            warnings: outcome.warnings.clone(),
            missing_requested: outcome.missing_requested.clone(),
            check_missing: outcome.check_missing.clone(),
            wrote_catalog: outcome.wrote_catalog,
            exit_code: outcome.exit_code,
            error: outcome.error.clone(),
            catalog_count: outcome.catalog.count(),
            catalog_generated_at: outcome.catalog.generated_at.clone(),
        }
    }
}

fn payload_too_large() -> Response {
    json_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("request body exceeds {MAX_JSON_BODY_BYTES} bytes"),
    )
}

fn parse_request(body: &Bytes) -> Result<CatalogRequest, Response> {
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(payload_too_large());
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(CatalogRequest::default());
    }
    serde_json::from_slice(body).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid JSON body: {error}"),
        )
    })
}

fn validate_static_dir(raw: &str) -> Result<PathBuf, Response> {
    if raw.trim().is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "static_dir must not be empty",
        ));
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("static_dir must be an absolute path: {raw}"),
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "static_dir must not contain `..`",
        ));
    }
    Ok(path)
}

fn catalog_result_response(result: Result<UpdateOutcome, SpecsCatalogError>) -> Response {
    match result {
        Ok(outcome) if outcome.exit_code == 2 => {
            let message = outcome.error.clone().unwrap_or_else(|| {
                if outcome.warnings.is_empty() {
                    "invalid catalog selection".to_owned()
                } else {
                    outcome.warnings.join("; ")
                }
            });
            json_error(StatusCode::BAD_REQUEST, "invalid_selection", message)
        }
        Ok(outcome) => Json(CatalogSummary::from_outcome(&outcome)).into_response(),
        Err(SpecsCatalogError::Busy) => json_error(
            StatusCode::CONFLICT,
            "busy",
            SpecsCatalogError::Busy.to_string(),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_catalog_failed",
            error.to_string(),
        ),
    }
}

async fn catalog_operation(state: AppState, body: Bytes, force_check: bool) -> Response {
    let Some(runtime) = state.specs_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_runtime_unavailable",
            "Specs runtime is not available",
        );
    };
    let request = match parse_request(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let static_dir = match request.static_dir.as_deref() {
        Some(raw) => match validate_static_dir(raw) {
            Ok(path) => path,
            Err(response) => return response,
        },
        None => runtime.settings().archive_dir.clone(),
    };
    let check = force_check || request.check;
    let selection = match CatalogUpdateSelection::from_cli(
        request.series.as_deref(),
        request.documents.as_deref(),
        request.all_series,
        check,
        Some(static_dir),
    ) {
        Ok(selection) => selection,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_selection",
                error.to_string(),
            );
        }
    };
    let result = tokio::task::spawn_blocking(move || {
        runtime.update_catalog_with_source(&selection, &NativeTitleSource::new())
    })
    .await;
    match result {
        Ok(result) => catalog_result_response(result),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "specs_task_failed",
            error.to_string(),
        ),
    }
}

/// `POST /internal/v1/specs/catalog/update`.
pub(crate) async fn specs_catalog_update(State(state): State<AppState>, body: Bytes) -> Response {
    catalog_operation(state, body, false).await
}

/// `POST /internal/v1/specs/catalog/check`.
pub(crate) async fn specs_catalog_check(State(state): State<AppState>, body: Bytes) -> Response {
    catalog_operation(state, body, true).await
}

/// Internal Specs catalog routes, mounted only on the internal router for role
/// `specs`.
pub(crate) fn specs_internal_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/internal/v1/specs/catalog/update",
            post(specs_catalog_update),
        )
        .route(
            "/internal/v1/specs/catalog/check",
            post(specs_catalog_check),
        )
}
