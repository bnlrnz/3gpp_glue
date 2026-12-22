//! SCAS internal API: AIS report artifacts and typed SCAS operations.
//!
//! These routes are mounted only on the SCAS role's internal router. The Hub
//! reads report JSON/Markdown/CSV and triggers operations exclusively through
//! this API over the peer Unix socket; it never touches SCAS files directly.

use std::path::PathBuf;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use glue_core::read_to_string_limited;
use glue_core::task::SubmitOutcome;
use glue_scas::operations::{
    AisReportUpdateOptions, ScasOpsError, ScasRuntime, ScasUpdateOptions, AIS_URL,
    LATEST_JSON_FILENAME, LATEST_MARKDOWN_FILENAME, VERZ_URL,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::routes::{json_error, OperationsResponse};
use crate::state::AppState;

const MAX_REPORT_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_OPERATION_LIMIT: usize = 50;
const MAX_OPERATION_LIMIT: usize = 200;

/// CSV columns in legacy `refinements_csv` order.
pub const REFINEMENTS_CSV_COLUMNS: [&str; 14] = [
    "refinement_id",
    "doc_number",
    "db_doc_number",
    "section_nr",
    "test_name",
    "valid_as_of",
    "old_ver",
    "new_ver",
    "old_doc",
    "new_doc",
    "baseline_changed",
    "verdict",
    "verdict_label",
    "truncated",
];

/// CSV download filename used by the Hub and SCAS internal API.
pub const REFINEMENTS_CSV_FILENAME: &str = "ais-n2-refinements.csv";

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

fn report_file(runtime: &ScasRuntime, name: &str) -> Option<String> {
    read_to_string_limited(runtime.reports_dir().join(name), MAX_REPORT_BYTES).ok()
}

fn valid_report_json(runtime: &ScasRuntime) -> Option<String> {
    let text = report_file(runtime, LATEST_JSON_FILENAME)?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(_)) => Some(text),
        _ => None,
    }
}

/// `GET /internal/v1/scas/reports/latest.json`.
pub(crate) async fn scas_report_latest_json(State(state): State<AppState>) -> Response {
    let Some(runtime) = state.scas_runtime() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_runtime_unavailable",
            "SCAS runtime is not available",
        );
    };
    let Some(text) = valid_report_json(runtime) else {
        return not_found();
    };
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        text,
    )
        .into_response()
}

/// `GET /internal/v1/scas/reports/latest.md`.
pub(crate) async fn scas_report_latest_markdown(State(state): State<AppState>) -> Response {
    let Some(runtime) = state.scas_runtime() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_runtime_unavailable",
            "SCAS runtime is not available",
        );
    };
    let Some(text) = report_file(runtime, LATEST_MARKDOWN_FILENAME) else {
        return not_found();
    };
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        )],
        text,
    )
        .into_response()
}

fn value_as_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

fn csv_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(flag)) => {
            if *flag {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') || field.contains('\r') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_owned()
    }
}

fn verdict_label(item: &serde_json::Map<String, Value>) -> String {
    let raw = item.get("verdict");
    let verdict = value_as_string(raw);
    match verdict.to_lowercase().as_str() {
        "still_open" | "keep_as_is" => "KEEP_AS_IS".to_owned(),
        _ => match raw {
            Some(Value::Null) | None => String::new(),
            Some(value) => value_as_string(Some(value)),
        },
    }
}

/// Builds the legacy refinements CSV body from a parsed report object.
pub(crate) fn refinements_csv(data: &Value) -> String {
    let mut output = String::new();
    output.push_str(&REFINEMENTS_CSV_COLUMNS.join(","));
    output.push_str("\r\n");
    let Some(refinements) = data.get("refinements").and_then(Value::as_array) else {
        return output;
    };
    for item in refinements {
        let Some(item) = item.as_object() else {
            continue;
        };
        let computed_label = verdict_label(item);
        let mut cells = Vec::with_capacity(REFINEMENTS_CSV_COLUMNS.len());
        for column in REFINEMENTS_CSV_COLUMNS {
            let cell = if column == "verdict_label" {
                computed_label.clone()
            } else {
                csv_value(item.get(column))
            };
            cells.push(csv_escape(&cell));
        }
        output.push_str(&cells.join(","));
        output.push_str("\r\n");
    }
    output
}

/// `GET /internal/v1/scas/reports/refinements.csv`.
pub(crate) async fn scas_report_refinements_csv(State(state): State<AppState>) -> Response {
    let Some(runtime) = state.scas_runtime() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_runtime_unavailable",
            "SCAS runtime is not available",
        );
    };
    let Some(text) = valid_report_json(runtime) else {
        return not_found();
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return not_found();
    };
    let body = refinements_csv(&data);
    let disposition = format!("attachment; filename=\"{REFINEMENTS_CSV_FILENAME}\"");
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

fn parse_optional_json<T>(body: &[u8]) -> Result<T, Response>
where
    T: Default + for<'de> Deserialize<'de>,
{
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice::<T>(body).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid request body: {error}"),
        )
    })
}

fn operation_response(outcome: Result<SubmitOutcome, ScasOpsError>) -> Response {
    match outcome {
        Ok(SubmitOutcome::Accepted(operation)) => {
            (StatusCode::ACCEPTED, Json(operation)).into_response()
        }
        Ok(SubmitOutcome::Busy { resource, existing }) => {
            let body = json!({
                "error": "busy",
                "resource": resource,
                "existing": existing,
                "operation": existing,
            });
            (StatusCode::CONFLICT, Json(body)).into_response()
        }
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_operation_failed",
            error.to_string(),
        ),
    }
}

/// Optional request body for `POST /internal/v1/scas/operations/ais-report-update`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AisReportUpdateRequest {
    #[serde(default)]
    pub refresh_verzeichnisse: bool,
    /// Defaults to `true` (matching `AisReportUpdateOptions`).
    #[serde(default)]
    pub check_latest: Option<bool>,
    /// Defaults to `true`; internal/offline callers may disable downloads.
    #[serde(default)]
    pub download: Option<bool>,
    /// Optional download URL overrides (socket-only, operator-triggered; the
    /// SCAS fetcher accepts bounded `http(s)`/local `file://` sources).
    #[serde(default)]
    pub ais_url: Option<String>,
    #[serde(default)]
    pub verz_url: Option<String>,
    #[serde(default)]
    pub extra_old_dir: Option<PathBuf>,
    #[serde(default)]
    pub extra_new_dir: Option<PathBuf>,
    #[serde(default)]
    pub generated_at: Option<String>,
}

/// `POST /internal/v1/scas/operations/ais-report-update`.
pub(crate) async fn scas_operation_ais_report_update(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let Some(runtime) = state.scas_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_runtime_unavailable",
            "SCAS runtime is not available",
        );
    };
    let request: AisReportUpdateRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let options = AisReportUpdateOptions {
        ais_dir: runtime.ais_dir().to_path_buf(),
        out_dir: runtime.reports_dir().to_path_buf(),
        ais_url: request.ais_url.unwrap_or_else(|| AIS_URL.to_owned()),
        verz_url: request.verz_url.unwrap_or_else(|| VERZ_URL.to_owned()),
        refresh_verzeichnisse: request.refresh_verzeichnisse,
        download: request.download.unwrap_or(true),
        check_latest: request.check_latest.unwrap_or(true),
        extra_old_dir: request.extra_old_dir,
        extra_new_dir: request.extra_new_dir,
        generated_at: request.generated_at,
        ..AisReportUpdateOptions::default()
    };
    let outcome = runtime.submit_ais_report_update(options, Some("scas-internal-api"));
    operation_response(outcome)
}

/// Optional request body for `POST /internal/v1/scas/operations/update`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScasUpdateRequest {
    #[serde(default)]
    pub run_etsi: bool,
    #[serde(default)]
    pub etsi_specs: Vec<String>,
    #[serde(default)]
    pub etsi_latest_only: bool,
    #[serde(default)]
    pub etsi_cache_dir: Option<PathBuf>,
    #[serde(default)]
    pub latest_only: Option<bool>,
    #[serde(default)]
    pub list_path: Option<PathBuf>,
}

/// `POST /internal/v1/scas/operations/update`.
pub(crate) async fn scas_operation_update(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(runtime) = state.scas_runtime().cloned() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_runtime_unavailable",
            "SCAS runtime is not available",
        );
    };
    let request: ScasUpdateRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let options = ScasUpdateOptions {
        archive_dir: runtime.paths().archive_dir.clone(),
        list_path: request.list_path,
        latest_only: request.latest_only.unwrap_or(true),
        run_etsi: request.run_etsi,
        etsi_specs: request.etsi_specs,
        etsi_latest_only: request.etsi_latest_only,
        etsi_cache_dir: request.etsi_cache_dir,
        ..ScasUpdateOptions::default()
    };
    let outcome = runtime.submit_update(options, Some("scas-internal-api"));
    operation_response(outcome)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScasOperationsQuery {
    limit: Option<usize>,
}

/// `GET /internal/v1/scas/operations`.
pub(crate) async fn scas_operations(
    State(state): State<AppState>,
    Query(query): Query<ScasOperationsQuery>,
) -> Response {
    let Some(runtime) = state.scas_runtime() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_runtime_unavailable",
            "SCAS runtime is not available",
        );
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_OPERATION_LIMIT)
        .min(MAX_OPERATION_LIMIT);
    match runtime.list_operations(limit) {
        Ok(operations) => Json(OperationsResponse {
            count: operations.len(),
            operations,
        })
        .into_response(),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_operation_query_failed",
            error.to_string(),
        ),
    }
}

/// `GET /internal/v1/scas/operations/{id}`.
pub(crate) async fn scas_operation_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(runtime) = state.scas_runtime() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_runtime_unavailable",
            "SCAS runtime is not available",
        );
    };
    let Ok(id) = id.parse::<i64>() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_operation_id",
            "operation id must be an integer",
        );
    };
    match runtime.operation(id) {
        Ok(Some(operation)) => Json(operation).into_response(),
        Ok(None) => json_error(
            StatusCode::NOT_FOUND,
            "operation_not_found",
            format!("operation {id} not found"),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scas_operation_query_failed",
            error.to_string(),
        ),
    }
}

/// Internal SCAS report and operation routes, mounted only on the internal
/// router for role `scas`.
pub(crate) fn scas_internal_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/internal/v1/scas/reports/latest.json",
            get(scas_report_latest_json),
        )
        .route(
            "/internal/v1/scas/reports/latest.md",
            get(scas_report_latest_markdown),
        )
        .route(
            "/internal/v1/scas/reports/refinements.csv",
            get(scas_report_refinements_csv),
        )
        .route(
            "/internal/v1/scas/operations/ais-report-update",
            post(scas_operation_ais_report_update),
        )
        .route(
            "/internal/v1/scas/operations/update",
            post(scas_operation_update),
        )
        .route("/internal/v1/scas/operations", get(scas_operations))
        .route(
            "/internal/v1/scas/operations/{id}",
            get(scas_operation_by_id),
        )
}
