//! Hub Analytics gallery, Stats internal API proxies and operator actions.
//!
//! The Hub never reads Stats state files. Gallery status, recipes, runs and
//! manifests are fetched from the configured `[hub.peers] stats` Unix socket
//! through the Stats internal API; artifacts and visible bundle ZIPs are
//! streamed back through the Hub; recipe/import/prune actions submit Hub
//! operations whose tasks call Stats. Generation requests and bundles are
//! owned by Stats.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use askama::Template;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::ops::Operation;
use glue_core::task::SubmitOutcome;
use glue_stats::{
    validate_artifact_name, validate_run_id, ArtifactKind, ArtifactRecord, RunManifest,
    StatsStatus, ATTENDANCE_ANIMATED_PIE_RECIPE, ATTENDANCE_COUNTRIES_RECIPE,
    ATTENDANCE_COUNTRY_PIE_RECIPE, ATTENDANCE_COUNTRY_TIMELINE_RECIPE,
    ATTENDANCE_GROUP_BRIDGES_RECIPE, ATTENDANCE_ORG_LIFT_RECIPE, ATTENDANCE_ROLES_PIE_RECIPE,
    ATTENDANCE_RUN_RECIPE, CONTRIBUTIONS_CHART_RECIPE, CONTRIBUTIONS_RENDER_ALL_RECIPE,
    LEGACY_IMPORT_RECIPE, SA3_ALL_RECIPE, SA3_ANIMATE_RECIPE, SA3_PLOT_RECIPE, SA3_SINGLE_RECIPE,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio_util::io::ReaderStream;

use crate::auth;
use crate::internal_http::{self, DEFAULT_INTERNAL_TIMEOUT, MAX_INTERNAL_RESPONSE_BYTES};
use crate::routes::json_error;
use crate::state::AppState;
use crate::stats_api::{BundleRunSpec, RecipeCatalogResponse, RunSummary, RunsResponse};
use crate::templates::{render_response, PageShell};

/// Hub operation kind recorded for a Stats recipe Run action.
pub const HUB_STATS_RECIPE_KIND: &str = "stats.recipe";
/// Hub operation kind recorded for a legacy output import action.
pub const HUB_STATS_IMPORT_KIND: &str = "stats.import";
/// Hub operation kind recorded for a run prune action.
pub const HUB_STATS_PRUNE_KIND: &str = "stats.prune";
/// Hub operation resource serializing Stats recipe runs.
pub const HUB_STATS_RECIPE_RESOURCE: &str = "stats_run";
/// Hub operation resource serializing Stats import/prune actions.
pub const HUB_STATS_RUNS_RESOURCE: &str = "stats_runs";

const STATS_STATUS_PATH: &str = "/internal/v1/stats/status";
const STATS_RECIPES_PATH: &str = "/internal/v1/stats/recipes";
const STATS_RECIPE_RUN_PATH: &str = "/internal/v1/stats/recipes/run";
const STATS_RUNS_PATH: &str = "/internal/v1/stats/runs";
const STATS_IMPORT_PATH: &str = "/internal/v1/stats/import";
const STATS_PRUNE_PATH: &str = "/internal/v1/stats/prune";
const STATS_BUNDLE_PATH: &str = "/internal/v1/stats/bundle";

const GALLERY_RUN_LIMIT: usize = 50;
const GALLERY_MANIFEST_LIMIT: usize = 40;
const GALLERY_TILE_LIMIT: usize = 200;
const STATUS_RUN_LIMIT: usize = 10;
const MAX_STATUS_OPERATIONS: usize = 100;
const MAX_STATUS_OPERATION_ROWS: usize = 20;
const MAX_BUNDLE_RUNS: usize = 64;
const MAX_BUNDLE_ARTIFACTS_PER_RUN: usize = 512;
const MAX_ARTIFACT_NAME_CHARS: usize = 1024;
const STREAM_HEADER_LIMIT: usize = 64 * 1024;
const STREAM_ERROR_BODY_LIMIT: usize = 256 * 1024;
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(300);

// ---------------------------------------------------------------------------
// Template view models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct AnalyticsCountRow {
    pub key: String,
    pub value: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsChartRow {
    pub key: String,
    pub description: String,
    pub has_description: bool,
    pub produced_by: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsRecipeOutput {
    pub text: String,
    pub is_code: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsRecipeRow {
    pub name: String,
    pub outputs: Vec<AnalyticsRecipeOutput>,
    pub note: String,
    pub has_note: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsChartGroup {
    pub label: String,
    pub charts: Vec<AnalyticsChartRow>,
    pub has_charts: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsLatestRunView {
    pub run_id: String,
    pub recipe: String,
    pub status: String,
    pub created_at: String,
    pub created_at_display: String,
    pub href: String,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsLastFetchView {
    pub kind: String,
    pub key: String,
    pub status: String,
    pub fetched_at: String,
    pub fetched_at_display: String,
    pub note: String,
    pub has_note: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsStatusView {
    pub stats_name: String,
    pub stats_version: String,
    pub health_label: String,
    pub health_ok: bool,
    pub health_detail: String,
    pub updated_at: String,
    pub updated_at_display: String,
    pub has_updated_at: bool,
    pub counts: Vec<AnalyticsCountRow>,
    pub has_counts: bool,
    pub latest_run: AnalyticsLatestRunView,
    pub has_latest_run: bool,
    pub last_fetch: AnalyticsLastFetchView,
    pub has_last_fetch: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsRunRow {
    pub run_id: String,
    pub run_short: String,
    pub recipe: String,
    pub status: String,
    pub origin: String,
    pub source_label: String,
    pub has_source_label: bool,
    pub created_at: String,
    pub created_at_display: String,
    pub finished_at: String,
    pub artifact_count: usize,
    pub visible_artifact_count: usize,
    pub error: String,
    pub has_error: bool,
    pub selected: bool,
    pub href: String,
    pub manifest_href: String,
    pub bundle_href: String,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsArtifactRow {
    pub name: String,
    pub kind: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub size_display: String,
    pub sha256: String,
    pub sha256_short: String,
    pub visible: bool,
    pub sidecar_for: String,
    pub has_sidecar_for: bool,
    pub href: String,
    pub is_image: bool,
    pub inline: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsSelectedRun {
    pub run_id: String,
    pub run_key: String,
    pub run_key_short: String,
    pub recipe: String,
    pub status: String,
    pub origin: String,
    pub created_at: String,
    pub created_at_display: String,
    pub finished_at: String,
    pub finished_at_display: String,
    pub has_finished: bool,
    pub error: String,
    pub has_error: bool,
    pub params_pretty: String,
    pub source_label: String,
    pub source_path: String,
    pub has_source: bool,
    pub manifest_href: String,
    pub bundle_href: String,
    pub artifacts: Vec<AnalyticsArtifactRow>,
    pub has_artifacts: bool,
    pub visible_count: usize,
    pub hidden_count: usize,
    pub has_hidden: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsGalleryTile {
    pub index: usize,
    pub title: String,
    pub href: String,
    pub download_name: String,
    pub sidecar_href: String,
    pub sidecar_name: String,
    pub has_sidecar: bool,
    pub kind: String,
    pub is_image: bool,
    pub is_animation: bool,
    pub categories: String,
    pub recipe: String,
    pub created_at: String,
    pub created_at_display: String,
    pub caption: String,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsGalleryChip {
    pub value: String,
    pub label: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsGalleryView {
    pub tiles: Vec<AnalyticsGalleryTile>,
    pub chips: Vec<AnalyticsGalleryChip>,
    pub has_tiles: bool,
    pub total: usize,
    pub image_count: usize,
    pub animation_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyticsOperationRow {
    pub id: i64,
    pub kind: String,
    pub resource: String,
    pub status: String,
    pub created_at: String,
    pub created_at_display: String,
    pub detail: String,
    pub has_detail: bool,
}

#[derive(Template)]
#[template(path = "analytics.html")]
pub struct AnalyticsTemplate {
    pub shell: PageShell,
    pub available: bool,
    pub unavailable_reason: String,
    pub notice: String,
    pub has_notice: bool,
    pub run_login_href: String,
    pub status: AnalyticsStatusView,
    pub gallery: AnalyticsGalleryView,
    pub recipes: Vec<AnalyticsRecipeRow>,
    pub has_recipes: bool,
    pub has_generate_all: bool,
    pub chart_groups: Vec<AnalyticsChartGroup>,
    pub has_chart_groups: bool,
    pub runs: Vec<AnalyticsRunRow>,
    pub has_runs: bool,
    pub runs_total: u64,
    pub selected: AnalyticsSelectedRun,
    pub has_selected: bool,
    pub operations: Vec<AnalyticsOperationRow>,
    pub has_operations: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct AnalyticsQuery {
    pub run: Option<String>,
    pub notice: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct BundleQuery {
    runs: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AnalyticsRunForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    recipe: Option<String>,
    #[serde(default)]
    params: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AnalyticsImportForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    source_dir: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AnalyticsPruneForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    keep_latest: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct BundleForm {
    #[serde(default)]
    runs: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn contains_forbidden_request_chars(value: &str) -> bool {
    value
        .chars()
        .any(|character| character == '\r' || character == '\n' || character == '\0')
}

fn percent_encode_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn encode_artifact_path(name: &str) -> String {
    name.split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn safe_attachment_filename(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or("artifact");
    let mut out = String::new();
    for character in base.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | ' ') {
            out.push(character);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        "artifact".to_owned()
    } else {
        trimmed.chars().take(200).collect()
    }
}

fn format_timestamp(raw: &str) -> String {
    if raw.trim().is_empty() {
        return "—".to_owned();
    }
    match DateTime::parse_from_rfc3339(raw) {
        Ok(timestamp) => timestamp
            .with_timezone(&Utc)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        Err(_) => raw.to_owned(),
    }
}

fn format_datetime(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn truncate_text(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_owned()
    } else {
        let mut out: String = value.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn short_hash(value: &str, length: usize) -> String {
    value.chars().take(length).collect()
}

fn kind_rank(kind: ArtifactKind) -> u8 {
    match kind {
        ArtifactKind::Png => 0,
        ArtifactKind::Gif => 1,
        ArtifactKind::Sidecar => 2,
        ArtifactKind::Csv => 3,
        ArtifactKind::Json => 4,
        ArtifactKind::Markdown => 5,
        ArtifactKind::Other => 6,
    }
}

fn stats_peer_socket(state: &AppState) -> Option<PathBuf> {
    state
        .hub()
        .and_then(|runtime| runtime.peers().get("stats").cloned())
}

fn internal_get(socket: &Path, path: &str) -> Result<internal_http::InternalHttpResponse, String> {
    internal_http::request_unix(
        socket,
        "GET",
        path,
        None,
        None,
        DEFAULT_INTERNAL_TIMEOUT,
        MAX_INTERNAL_RESPONSE_BYTES,
    )
}

fn redirect_303(location: &str) -> Response {
    let value = HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/"));
    (StatusCode::SEE_OTHER, [(header::LOCATION, value)]).into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, message.into()).into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

fn service_unavailable(message: &'static str) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, message).into_response()
}

fn bad_gateway(message: &'static str) -> Response {
    (StatusCode::BAD_GATEWAY, message).into_response()
}

fn parse_form<T>(body: &Bytes, label: &str) -> Result<T, Response>
where
    T: for<'de> Deserialize<'de> + Default,
{
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_urlencoded::from_bytes::<T>(body)
        .map_err(|_| (StatusCode::BAD_REQUEST, format!("invalid {label} form")).into_response())
}

fn notice_message(token: Option<&str>) -> Option<String> {
    match token?.trim() {
        "recipe_queued" => Some(
            "Stats recipe run queued. It will appear in the run list after the operation completes."
                .to_owned(),
        ),
        "import_queued" => Some(
            "Legacy output import queued. The imported run will appear after the operation completes."
                .to_owned(),
        ),
        "prune_queued" => {
            Some("Stats run prune queued. The run list updates after the operation completes.".to_owned())
        }
        _ => None,
    }
}

fn is_analytics_kind(kind: &str) -> bool {
    matches!(
        kind,
        HUB_STATS_RECIPE_KIND | HUB_STATS_IMPORT_KIND | HUB_STATS_PRUNE_KIND
    )
}

// ---------------------------------------------------------------------------
// Stats data loading and view conversion
// ---------------------------------------------------------------------------

struct GalleryData {
    status: StatsStatus,
    recipes: RecipeCatalogResponse,
    runs: RunsResponse,
    manifests: Vec<RunManifest>,
    selected: Option<RunManifest>,
    selected_missing: bool,
}

fn manifest_path(run_id: &str) -> String {
    format!("/internal/v1/stats/runs/{}", percent_encode_segment(run_id))
}

fn load_gallery(socket: &Path, selected_run: Option<&str>) -> Option<GalleryData> {
    let status_response = internal_get(socket, STATS_STATUS_PATH).ok()?;
    if status_response.status != 200 {
        return None;
    }
    let status: StatsStatus = serde_json::from_str(status_response.body_text().ok()?).ok()?;

    let recipes_response = internal_get(socket, STATS_RECIPES_PATH).ok()?;
    if recipes_response.status != 200 {
        return None;
    }
    let recipes: RecipeCatalogResponse =
        serde_json::from_str(recipes_response.body_text().ok()?).ok()?;

    let runs_path = format!("{STATS_RUNS_PATH}?limit={GALLERY_RUN_LIMIT}&offset=0");
    let runs_response = internal_get(socket, &runs_path).ok()?;
    if runs_response.status != 200 {
        return None;
    }
    let runs: RunsResponse = serde_json::from_str(runs_response.body_text().ok()?).ok()?;

    let mut selected = None;
    let mut selected_missing = false;
    if let Some(run_id) = selected_run {
        let response = internal_get(socket, &manifest_path(run_id)).ok()?;
        if response.status == 200 {
            let manifest: RunManifest = serde_json::from_str(response.body_text().ok()?).ok()?;
            selected = Some(manifest);
        } else if response.status == 404 {
            selected_missing = true;
        } else {
            return None;
        }
    }

    // Load newest run manifests for the images & animations gallery. A
    // single unreadable/vanished manifest is skipped rather than taking the
    // whole analytics page down.
    let mut manifests = Vec::new();
    if let Some(manifest) = &selected {
        manifests.push(manifest.clone());
    }
    for run in runs.runs.iter().take(GALLERY_MANIFEST_LIMIT) {
        if selected
            .as_ref()
            .is_some_and(|manifest| manifest.run_id == run.run_id)
        {
            continue;
        }
        let Ok(response) = internal_get(socket, &manifest_path(&run.run_id)) else {
            continue;
        };
        if response.status != 200 {
            continue;
        }
        let Ok(text) = response.body_text() else {
            continue;
        };
        if let Ok(manifest) = serde_json::from_str::<RunManifest>(text) {
            manifests.push(manifest);
        }
    }
    manifests.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.run_id.cmp(&left.run_id))
    });

    Some(GalleryData {
        status,
        recipes,
        runs,
        manifests,
        selected,
        selected_missing,
    })
}

fn load_status_and_runs(socket: &Path) -> Option<(StatsStatus, RunsResponse)> {
    let status_response = internal_get(socket, STATS_STATUS_PATH).ok()?;
    if status_response.status != 200 {
        return None;
    }
    let status: StatsStatus = serde_json::from_str(status_response.body_text().ok()?).ok()?;
    let runs_path = format!("{STATS_RUNS_PATH}?limit={STATUS_RUN_LIMIT}&offset=0");
    let runs_response = internal_get(socket, &runs_path).ok()?;
    if runs_response.status != 200 {
        return None;
    }
    let runs: RunsResponse = serde_json::from_str(runs_response.body_text().ok()?).ok()?;
    Some((status, runs))
}

fn load_recipe_names(socket: &Path) -> Result<Vec<String>, ()> {
    let response = internal_get(socket, STATS_RECIPES_PATH).map_err(|_| ())?;
    if response.status != 200 {
        return Err(());
    }
    let catalog: RecipeCatalogResponse =
        serde_json::from_str(response.body_text().map_err(|_| ())?).map_err(|_| ())?;
    Ok(catalog.recipe_names)
}

fn status_view(status: &StatsStatus) -> AnalyticsStatusView {
    let counts = status
        .data
        .counts
        .iter()
        .map(|(key, value)| AnalyticsCountRow {
            key: key.clone(),
            value: *value,
        })
        .collect::<Vec<_>>();
    let updated_at = status.data.updated_at.clone().unwrap_or_default();
    let latest_run = status
        .latest_run
        .as_ref()
        .map(|run| AnalyticsLatestRunView {
            run_id: run.run_id.clone(),
            recipe: run.recipe.clone(),
            status: run.status.clone(),
            created_at: run.created_at.clone(),
            created_at_display: format_timestamp(&run.created_at),
            href: format!("/analytics?run={}", percent_encode_segment(&run.run_id)),
        })
        .unwrap_or_default();
    let last_fetch = status
        .last_fetch
        .as_ref()
        .map(|fetch| AnalyticsLastFetchView {
            kind: fetch.kind.clone(),
            key: fetch.key.clone(),
            status: fetch.status.clone(),
            fetched_at: fetch.fetched_at.clone(),
            fetched_at_display: format_timestamp(&fetch.fetched_at),
            note: fetch.note.clone().unwrap_or_default(),
            has_note: fetch.note.as_deref().is_some_and(|note| !note.is_empty()),
        })
        .unwrap_or_default();
    AnalyticsStatusView {
        stats_name: status.name.clone(),
        stats_version: status.version.clone(),
        health_label: if status.health.ok {
            "ok".to_owned()
        } else {
            "degraded".to_owned()
        },
        health_ok: status.health.ok,
        health_detail: status.health.detail.clone(),
        updated_at_display: format_timestamp(&updated_at),
        has_updated_at: !updated_at.trim().is_empty(),
        updated_at,
        has_counts: !counts.is_empty(),
        counts,
        has_latest_run: status.latest_run.is_some(),
        latest_run,
        has_last_fetch: status.last_fetch.is_some(),
        last_fetch,
    }
}

fn output_code(text: &str) -> AnalyticsRecipeOutput {
    AnalyticsRecipeOutput {
        text: text.to_owned(),
        is_code: true,
    }
}

fn output_text(text: &str) -> AnalyticsRecipeOutput {
    AnalyticsRecipeOutput {
        text: text.to_owned(),
        is_code: false,
    }
}

fn recipe_catalog_row(name: &str) -> AnalyticsRecipeRow {
    let (outputs, note) = match name {
        SA3_PLOT_RECIPE => (
            vec![
                output_code("contributions_per_meeting.png"),
                output_code("contributions_per_meeting_positive.png"),
                output_code("contributions_per_spec.png"),
                output_code("contributions_per_WI.png"),
                output_code("contributions_scas_per_contributor.png"),
                output_code("contributions_per_delegate.png"),
                output_code("contributions_coop.png"),
                output_text("plus a .txt sidecar per chart"),
            ],
            "Seven static chart keys; clean and unclean_ prefixed variants (variant defaults to both); only/skip narrow the chart keys.",
        ),
        SA3_ANIMATE_RECIPE => (
            vec![
                output_code("<graph>_timeline.gif"),
                output_code("<graph>_timeline.txt"),
                output_code("<graph>_frames.csv"),
                output_code("<graph>_timeline.dry_run.json"),
            ],
            "graph is one of meetings, meetings-positive, spec, wi, scas, delegate or coop. The CSV is written with save_data=true; the dry-run JSON replaces the GIF with dry_run=true.",
        ),
        SA3_SINGLE_RECIPE => (
            vec![
                output_code("contributions_per_WI_<meeting>.png"),
                output_code("contributions_per_agenda_<meeting>.png"),
                output_text("plus a .txt sidecar per chart"),
            ],
            "Clean-only single-meeting pair; meeting selects the meeting workbook.",
        ),
        SA3_ALL_RECIPE => (
            vec![
                output_text("All static charts and sidecars from sa3.plot"),
                output_text("All seven animation GIFs and sidecars from sa3.animate"),
                output_text(
                    "All outputs from attendance.countries (unless skip_countries=true)",
                ),
            ],
            "Composite recipe: runs the static, animation and country suites together.",
        ),
        ATTENDANCE_COUNTRY_PIE_RECIPE => (
            vec![
                output_code("country_shares.png"),
                output_text("plus a .txt sidecar"),
            ],
            "",
        ),
        ATTENDANCE_ROLES_PIE_RECIPE => (
            vec![
                output_code("role_shares.png"),
                output_text("plus a .txt sidecar"),
            ],
            "",
        ),
        ATTENDANCE_COUNTRY_TIMELINE_RECIPE => (
            vec![
                output_code("country_attendance_timeline.png"),
                output_text("plus a .txt sidecar"),
            ],
            "",
        ),
        ATTENDANCE_ANIMATED_PIE_RECIPE => (
            vec![
                output_code("country_shares_timeline.gif"),
                output_text("plus a .txt sidecar"),
            ],
            "",
        ),
        ATTENDANCE_GROUP_BRIDGES_RECIPE => (
            vec![
                output_code("group_bridges.png"),
                output_text("plus a .txt sidecar"),
            ],
            "",
        ),
        ATTENDANCE_ORG_LIFT_RECIPE => (
            vec![
                output_code("org_lift.png"),
                output_text("plus a .txt sidecar"),
            ],
            "",
        ),
        ATTENDANCE_RUN_RECIPE => (
            vec![
                output_code("country_shares.png"),
                output_code("role_shares.png"),
                output_text("plus a .txt sidecar per chart"),
            ],
            "Legacy render-only attendance pair.",
        ),
        ATTENDANCE_COUNTRIES_RECIPE => (
            vec![
                output_code("country_shares.png"),
                output_code("role_shares.png"),
                output_code("country_attendance_timeline_f2f.png"),
                output_code("country_attendance_timeline_f2f_remote.png"),
                output_code("country_shares_timeline_f2f.gif"),
                output_code("country_shares_timeline_f2f_remote.gif"),
                output_code("group_bridges.png"),
                output_code("org_lift.png"),
                output_text("All contribution chart outputs and sidecars"),
            ],
            "Legacy country suite: attendance reports, group graphs and the full contribution chart set.",
        ),
        CONTRIBUTIONS_CHART_RECIPE => (
            vec![
                output_text("One contribution chart PNG or GIF selected by the chart parameter"),
                output_text("plus a .txt sidecar"),
            ],
            "Choose one of the 22 contribution chart keys in the Contribution charts table below. negative_host_effect_all_by_year writes negative_host_effect_all_<year>.png per year.",
        ),
        CONTRIBUTIONS_RENDER_ALL_RECIPE => (
            vec![
                output_text(
                    "All available contribution chart PNG/GIF outputs (up to 22) and their .txt sidecars",
                ),
            ],
            "See the Contribution charts table for chart keys and descriptions.",
        ),
        LEGACY_IMPORT_RECIPE => (
            vec![output_text(
                "Imported files from source_dir (existing PNG, GIF, .txt, CSV, JSON and Markdown artifacts)",
            )],
            "Imports an existing legacy output directory as a run; parameters: source_dir, source_label.",
        ),
        _ => (
            vec![output_text(
                "Outputs depend on the run; see the run artifacts listed below.",
            )],
            "The Hub has no output metadata for this recipe name.",
        ),
    };
    AnalyticsRecipeRow {
        name: name.to_owned(),
        outputs,
        has_note: !note.is_empty(),
        note: note.to_owned(),
    }
}

fn recipe_catalog_rows(recipe_names: &[String]) -> Vec<AnalyticsRecipeRow> {
    recipe_names
        .iter()
        .map(|name| recipe_catalog_row(name))
        .collect()
}

fn recipe_chart_groups(recipes: &RecipeCatalogResponse) -> Vec<AnalyticsChartGroup> {
    let build = |label: &str, charts: &[crate::stats_api::ChartInfo], produced_by: &[&str]| {
        AnalyticsChartGroup {
            label: label.to_owned(),
            charts: charts
                .iter()
                .map(|chart| AnalyticsChartRow {
                    key: chart.key.clone(),
                    description: chart.description.clone().unwrap_or_default(),
                    has_description: chart
                        .description
                        .as_deref()
                        .is_some_and(|description| !description.is_empty()),
                    produced_by: produced_by.iter().map(|name| (*name).to_owned()).collect(),
                })
                .collect(),
            has_charts: !charts.is_empty(),
        }
    };
    vec![
        build(
            "Contribution charts",
            &recipes.contribution_charts,
            &[
                CONTRIBUTIONS_CHART_RECIPE,
                CONTRIBUTIONS_RENDER_ALL_RECIPE,
                ATTENDANCE_COUNTRIES_RECIPE,
                SA3_ALL_RECIPE,
            ],
        ),
        build(
            "Static charts",
            &recipes.static_charts,
            &[SA3_PLOT_RECIPE, SA3_ALL_RECIPE],
        ),
        build(
            "Animation charts",
            &recipes.animation_charts,
            &[SA3_ANIMATE_RECIPE, SA3_ALL_RECIPE],
        ),
    ]
}

fn run_row(run: &RunSummary, selected: Option<&str>) -> AnalyticsRunRow {
    let encoded = percent_encode_segment(&run.run_id);
    AnalyticsRunRow {
        run_id: run.run_id.clone(),
        run_short: short_hash(&run.run_id, 12),
        recipe: run.recipe.clone(),
        status: run.status.as_str().to_owned(),
        origin: run.origin.as_str().to_owned(),
        source_label: run
            .source
            .as_ref()
            .map(|source| source.label.clone())
            .unwrap_or_default(),
        has_source_label: run.source.is_some(),
        created_at: run.created_at.clone(),
        created_at_display: format_timestamp(&run.created_at),
        finished_at: run.finished_at.clone().unwrap_or_default(),
        artifact_count: run.artifact_count,
        visible_artifact_count: run.visible_artifact_count,
        error: run.error.clone().unwrap_or_default(),
        has_error: run.error.is_some(),
        selected: selected == Some(run.run_id.as_str()),
        href: format!("/analytics?run={encoded}"),
        manifest_href: format!("/analytics/runs/{encoded}/manifest.json"),
        bundle_href: format!("/analytics/runs/{encoded}/bundle.zip"),
    }
}

fn artifact_row(run_id: &str, artifact: &ArtifactRecord) -> AnalyticsArtifactRow {
    let encoded_run = percent_encode_segment(run_id);
    let is_image = artifact.kind.is_image();
    AnalyticsArtifactRow {
        name: artifact.name.clone(),
        kind: artifact.kind.as_str().to_owned(),
        media_type: artifact.media_type.clone(),
        size_bytes: artifact.size_bytes,
        size_display: format_size(artifact.size_bytes),
        sha256_short: short_hash(&artifact.sha256, 12),
        sha256: artifact.sha256.clone(),
        visible: artifact.visible,
        sidecar_for: artifact.sidecar_for.clone().unwrap_or_default(),
        has_sidecar_for: artifact.sidecar_for.is_some(),
        href: format!(
            "/analytics/runs/{encoded_run}/artifacts/{}",
            encode_artifact_path(&artifact.name)
        ),
        is_image,
        inline: is_image,
    }
}

fn selected_run_view(manifest: &RunManifest) -> AnalyticsSelectedRun {
    let mut artifacts: Vec<&ArtifactRecord> = manifest.artifacts.iter().collect();
    artifacts.sort_by(|left, right| {
        kind_rank(left.kind)
            .cmp(&kind_rank(right.kind))
            .then_with(|| left.name.cmp(&right.name))
    });
    let rows = artifacts
        .iter()
        .map(|artifact| artifact_row(&manifest.run_id, artifact))
        .collect::<Vec<_>>();
    let hidden_count = manifest
        .artifacts
        .iter()
        .filter(|artifact| !artifact.visible)
        .count();
    let visible_count = manifest.artifacts.len().saturating_sub(hidden_count);
    let encoded = percent_encode_segment(&manifest.run_id);
    let source_label = manifest
        .source
        .as_ref()
        .map(|source| source.label.clone())
        .unwrap_or_default();
    let source_path = manifest
        .source
        .as_ref()
        .map(|source| source.path.clone())
        .unwrap_or_default();
    AnalyticsSelectedRun {
        run_id: manifest.run_id.clone(),
        run_key: manifest.run_key.clone(),
        run_key_short: short_hash(&manifest.run_key, 12),
        recipe: manifest.recipe.clone(),
        status: manifest.status.as_str().to_owned(),
        origin: manifest.origin.as_str().to_owned(),
        created_at: manifest.created_at.clone(),
        created_at_display: format_timestamp(&manifest.created_at),
        finished_at: manifest.finished_at.clone().unwrap_or_default(),
        finished_at_display: manifest
            .finished_at
            .as_deref()
            .map(format_timestamp)
            .unwrap_or_else(|| "—".to_owned()),
        has_finished: manifest.finished_at.is_some(),
        error: manifest.error.clone().unwrap_or_default(),
        has_error: manifest.error.is_some(),
        params_pretty: serde_json::to_string_pretty(&manifest.params).unwrap_or_default(),
        source_label,
        source_path,
        has_source: manifest.source.is_some(),
        manifest_href: format!("/analytics/runs/{encoded}/manifest.json"),
        bundle_href: format!("/analytics/runs/{encoded}/bundle.zip"),
        has_artifacts: !rows.is_empty(),
        artifacts: rows,
        visible_count,
        hidden_count,
        has_hidden: hidden_count > 0,
    }
}

const GALLERY_CATEGORY_LABELS: &[(&str, &str)] = &[
    ("static", "Static"),
    ("timelines", "Timelines"),
    ("tables", "Tables"),
    ("meetings", "Meetings"),
    ("specs", "Specs"),
    ("work-items", "Work items"),
    ("agenda", "Agenda"),
    ("delegates", "Delegates"),
    ("cooperation", "Cooperation"),
    ("scas", "SCAS"),
    ("attendance", "Attendance"),
    ("contributions", "Contributions"),
    ("network", "Network"),
];

fn artifact_base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn artifact_parent(name: &str) -> &str {
    match name.rsplit_once('/') {
        Some((parent, _)) => parent,
        None => "",
    }
}

fn artifact_stem_lower(name: &str) -> String {
    let base = artifact_base_name(name);
    base.rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(base)
        .to_ascii_lowercase()
}

fn artifact_extension_lower(name: &str) -> String {
    let base = artifact_base_name(name);
    base.rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

fn artifact_tokens(stem: &str) -> Vec<String> {
    stem.split(|character| character == '_' || character == '-')
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

fn is_by_year_class(class_id: &str) -> bool {
    let Some(year) = class_id.strip_prefix("negative-host-effect-all-") else {
        return false;
    };
    year.len() == 4 && year.chars().all(|character| character.is_ascii_digit())
}

fn canonical_image_class(class_id: &str) -> String {
    if is_by_year_class(class_id) {
        "negative-host-effect-all-by-year".to_owned()
    } else {
        class_id.to_owned()
    }
}

fn artifact_class_id(name: &str) -> String {
    let stem = artifact_stem_lower(name);
    let tokens = artifact_tokens(&stem);
    let kept = tokens
        .iter()
        .filter(|token| !matches!(token.as_str(), "clean" | "unclean" | "timeline" | "data"))
        .cloned()
        .collect::<Vec<_>>();
    let class_id = if kept.is_empty() {
        tokens.join("-")
    } else {
        kept.join("-")
    };
    canonical_image_class(&class_id)
}

fn artifact_variant(name: &str) -> &'static str {
    let stem = artifact_stem_lower(name);
    if artifact_tokens(&stem)
        .iter()
        .any(|token| token == "unclean")
    {
        "unclean"
    } else {
        "clean"
    }
}

fn counterpart_key(name: &str) -> (String, String) {
    let stem = artifact_stem_lower(name);
    let core = artifact_tokens(&stem)
        .into_iter()
        .filter(|token| token != "clean" && token != "unclean")
        .collect::<Vec<_>>()
        .join("_");
    (artifact_parent(name).to_owned(), core)
}

fn artifact_categories_for_class(class_id: &str) -> Option<&'static [&'static str]> {
    Some(match class_id {
        "meetings" => &["meetings"],
        "meetings-positive" => &["meetings"],
        "spec" => &["specs"],
        "wi" => &["work-items"],
        "agenda" => &["agenda"],
        "scas" => &["scas"],
        "status" => &["scas"],
        "roaming" => &["meetings"],
        "delegate" => &["delegates"],
        "coop" => &["cooperation"],
        "single-wi" => &["work-items"],
        "single-agenda" => &["agenda", "meetings"],
        "pies"
        | "roles"
        | "countries"
        | "timeline"
        | "country"
        | "country-series"
        | "hhi"
        | "newcomers"
        | "f2f-ratio"
        | "org-churn"
        | "table"
        | "country-pie"
        | "country-shares"
        | "roles-pie"
        | "role-shares"
        | "country-timeline"
        | "country-attendance-f2f"
        | "country-attendance-f2f-remote"
        | "animated-pie"
        | "country-shares-f2f"
        | "country-shares-f2f-remote"
        | "negative-host-effect"
        | "negative-host-effect-all"
        | "negative-host-effect-all-by-year" => &["attendance"],
        "network" | "brokerage" | "graph" | "edges" => &["network"],
        "group-bridges-heatmap" | "group-bridges" | "org-lift-heatmap" | "org-lift" => {
            &["network", "attendance"]
        }
        "country-contributions"
        | "country-leverage"
        | "country-outcomes"
        | "company-outcomes"
        | "company-efficiency" => &["contributions"],
        "contribution-concentration" | "host-effect" => &["contributions", "meetings"],
        "country-spec-heatmap" | "company-spec-heatmap" => &["contributions", "specs"],
        "country-wi-heatmap" | "company-wi-heatmap" => &["contributions", "work-items"],
        "country-cooperation" | "company-cooperation" => &["contributions", "cooperation"],
        "presence-effect" => &["contributions", "meetings", "attendance"],
        _ => return None,
    })
}

fn token_category(token: &str) -> Option<&'static str> {
    Some(match token {
        "spec" => "specs",
        "wi" => "work-items",
        "agenda" => "agenda",
        "delegate" | "delegates" => "delegates",
        "coop" | "cooperation" => "cooperation",
        "scas" => "scas",
        "meeting" | "meetings" => "meetings",
        "country" | "countries" | "attendance" => "attendance",
        "network" | "edges" | "graph" => "network",
        "contributions" | "contribution" => "contributions",
        _ => return None,
    })
}

fn gallery_tags(name: &str, kind: &str) -> Vec<String> {
    let stem = artifact_stem_lower(name);
    let extension = artifact_extension_lower(name);
    let tokens = artifact_tokens(&stem);
    let mut tags: Vec<String> = Vec::new();
    let is_gif = kind == "gif" || extension == "gif";
    let has_timeline = tokens.iter().any(|token| token == "timeline");
    if is_gif || has_timeline {
        tags.push("timelines".to_owned());
    }
    if kind == "png" && !is_gif && !has_timeline {
        tags.push("static".to_owned());
    }
    if kind == "csv" {
        tags.push("tables".to_owned());
    }
    let class_id = artifact_class_id(name);
    let topics: Vec<&'static str> = if let Some(topics) = artifact_categories_for_class(&class_id) {
        topics.to_vec()
    } else if stem.starts_with("contributions_per_wi") {
        vec!["work-items"]
    } else if stem.starts_with("contributions_per_agenda") {
        vec!["agenda", "meetings"]
    } else if tokens.iter().any(|token| token == "edges") {
        vec!["network"]
    } else {
        let mut found = Vec::new();
        for token in &tokens {
            if let Some(topic) = token_category(token) {
                if !found.contains(&topic) {
                    found.push(topic);
                }
            }
        }
        found
    };
    for topic in topics {
        if !tags.iter().any(|tag| tag == topic) {
            tags.push(topic.to_owned());
        }
    }
    tags
}

fn artifact_title(name: &str) -> String {
    let base = artifact_base_name(name);
    let stem = base.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(base);
    let joined = stem
        .split(|character| character == '_' || character == '-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        return base.to_owned();
    }
    let mut chars = joined.chars();
    match chars.next() {
        Some(first) => {
            let mut title = first.to_uppercase().collect::<String>();
            title.push_str(chars.as_str());
            title
        }
        None => joined,
    }
}

fn kind_caption(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Png => "Chart image produced by a Stats run.",
        ArtifactKind::Gif => "Animated chart produced by a Stats run.",
        ArtifactKind::Csv => "Machine-readable rows behind a chart.",
        ArtifactKind::Json => "JSON data produced by a Stats run.",
        ArtifactKind::Markdown => "Markdown report produced by a Stats run.",
        ArtifactKind::Sidecar => "Plain-text sidecar.",
        ArtifactKind::Other => "File produced by a Stats run.",
    }
}

fn sidecar_for_image<'a>(
    manifest: &'a RunManifest,
    image: &ArtifactRecord,
) -> Option<&'a ArtifactRecord> {
    let parent = artifact_parent(&image.name);
    let stem = artifact_stem_lower(&image.name);
    manifest.artifacts.iter().find(|candidate| {
        candidate.kind == ArtifactKind::Sidecar
            && (candidate.sidecar_for.as_deref() == Some(image.name.as_str())
                || (artifact_parent(&candidate.name) == parent
                    && artifact_stem_lower(&candidate.name) == stem
                    && candidate.name.to_ascii_lowercase().ends_with(".txt")))
    })
}

fn build_gallery(manifests: &[RunManifest]) -> AnalyticsGalleryView {
    let mut tiles: Vec<AnalyticsGalleryTile> = Vec::new();
    let mut seen: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut image_count = 0usize;
    let mut animation_count = 0usize;

    'outer: for manifest in manifests {
        let mut image_groups: BTreeMap<(String, String), [Option<&ArtifactRecord>; 2]> =
            BTreeMap::new();
        for artifact in &manifest.artifacts {
            if !artifact.visible || !artifact.kind.is_image() {
                continue;
            }
            let group = image_groups
                .entry(counterpart_key(&artifact.name))
                .or_default();
            let slot = if artifact_variant(&artifact.name) == "unclean" {
                1
            } else {
                0
            };
            if group[slot].is_none() {
                group[slot] = Some(artifact);
            }
        }
        let mut emitted_groups: BTreeSet<(String, String)> = BTreeSet::new();
        for artifact in &manifest.artifacts {
            if !artifact.visible || artifact.kind == ArtifactKind::Sidecar {
                continue;
            }
            let (chosen, dedupe_variant): (&ArtifactRecord, &str) = if artifact.kind.is_image() {
                let key = counterpart_key(&artifact.name);
                if !emitted_groups.insert(key.clone()) {
                    continue;
                }
                let Some(group) = image_groups.get(&key) else {
                    continue;
                };
                if let Some(clean) = group[0] {
                    (clean, "clean")
                } else if let Some(unclean) = group[1] {
                    (unclean, "unclean")
                } else {
                    continue;
                }
            } else {
                (artifact, "")
            };
            let (parent, core) = counterpart_key(&chosen.name);
            let dedupe_key = (
                parent,
                core,
                chosen.kind.as_str().to_owned(),
                dedupe_variant.to_owned(),
            );
            if !seen.insert(dedupe_key) {
                continue;
            }
            let tags = gallery_tags(&chosen.name, chosen.kind.as_str());
            for tag in &tags {
                *tag_counts.entry(tag.clone()).or_default() += 1;
            }
            let encoded_run = percent_encode_segment(&manifest.run_id);
            let href = format!(
                "/analytics/runs/{encoded_run}/artifacts/{}",
                encode_artifact_path(&chosen.name)
            );
            let sidecar = if chosen.kind.is_image() {
                sidecar_for_image(manifest, chosen)
            } else {
                None
            };
            let sidecar_href = sidecar
                .map(|artifact| {
                    format!(
                        "/analytics/runs/{encoded_run}/artifacts/{}",
                        encode_artifact_path(&artifact.name)
                    )
                })
                .unwrap_or_default();
            let sidecar_name = sidecar
                .map(|artifact| artifact.name.clone())
                .unwrap_or_default();
            let is_image = chosen.kind.is_image();
            if is_image {
                image_count += 1;
                if chosen.kind == ArtifactKind::Gif {
                    animation_count += 1;
                }
            }
            tiles.push(AnalyticsGalleryTile {
                index: tiles.len(),
                title: artifact_title(&chosen.name),
                href,
                download_name: artifact_base_name(&chosen.name).to_owned(),
                sidecar_href,
                has_sidecar: sidecar.is_some(),
                sidecar_name,
                kind: chosen.kind.as_str().to_owned(),
                is_image,
                is_animation: chosen.kind == ArtifactKind::Gif,
                categories: tags.join(" "),
                recipe: manifest.recipe.clone(),
                created_at: manifest.created_at.clone(),
                created_at_display: format_timestamp(&manifest.created_at),
                caption: kind_caption(chosen.kind).to_owned(),
            });
            if tiles.len() >= GALLERY_TILE_LIMIT {
                break 'outer;
            }
        }
    }

    let chips = GALLERY_CATEGORY_LABELS
        .iter()
        .filter_map(|(value, label)| {
            let count = *tag_counts.get(*value)?;
            (count > 0).then(|| AnalyticsGalleryChip {
                value: (*value).to_owned(),
                label: (*label).to_owned(),
                count,
            })
        })
        .collect::<Vec<_>>();
    AnalyticsGalleryView {
        has_tiles: !tiles.is_empty(),
        total: tiles.len(),
        tiles,
        chips,
        image_count,
        animation_count,
    }
}

fn operation_detail(operation: &Operation) -> String {
    if let Some(error) = &operation.error {
        format!("error: {}", truncate_text(error, 240))
    } else if let Some(result) = &operation.result {
        truncate_text(result, 240)
    } else if operation.status.is_active() {
        "in progress".to_owned()
    } else {
        String::new()
    }
}

fn operation_row(operation: &Operation) -> AnalyticsOperationRow {
    let detail = operation_detail(operation);
    AnalyticsOperationRow {
        id: operation.id,
        kind: operation.kind.clone(),
        resource: operation.resource.clone().unwrap_or_else(|| "-".to_owned()),
        status: operation.status.as_str().to_owned(),
        created_at: format_datetime(operation.created_at),
        created_at_display: format_timestamp(&format_datetime(operation.created_at)),
        has_detail: !detail.is_empty(),
        detail,
    }
}

fn analytics_operation_rows(
    mut operations: Vec<Operation>,
    limit: usize,
) -> Vec<AnalyticsOperationRow> {
    operations.retain(|operation| is_analytics_kind(&operation.kind));
    operations.truncate(limit);
    operations.iter().map(operation_row).collect()
}

fn operation_status_json(operation: &Operation) -> Value {
    json!({
        "id": operation.id,
        "kind": operation.kind,
        "resource": operation.resource,
        "status": operation.status.as_str(),
        "created_at": format_datetime(operation.created_at),
        "finished_at": operation.finished_at.map(format_datetime),
        "error": operation.error.as_deref().map(|error| truncate_text(error, 512)),
        "result": operation.result.as_deref().map(|result| truncate_text(result, 512)),
    })
}

// ---------------------------------------------------------------------------
// SSR pages
// ---------------------------------------------------------------------------

fn unavailable_template(
    shell: PageShell,
    reason: impl Into<String>,
    run_login_href: String,
    notice: Option<String>,
) -> AnalyticsTemplate {
    let notice_text = notice.unwrap_or_default();
    AnalyticsTemplate {
        shell,
        available: false,
        unavailable_reason: reason.into(),
        has_notice: !notice_text.is_empty(),
        notice: notice_text,
        run_login_href,
        status: AnalyticsStatusView::default(),
        gallery: AnalyticsGalleryView::default(),
        recipes: Vec::new(),
        has_recipes: false,
        has_generate_all: false,
        chart_groups: Vec::new(),
        has_chart_groups: false,
        runs: Vec::new(),
        has_runs: false,
        runs_total: 0,
        selected: AnalyticsSelectedRun::default(),
        has_selected: false,
        operations: Vec::new(),
        has_operations: false,
    }
}

async fn render_gallery(
    state: AppState,
    headers: HeaderMap,
    selected_run: Option<String>,
    notice_token: Option<String>,
) -> Response {
    let selected_run = match selected_run {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if validate_run_id(trimmed).is_err() {
                return bad_request("invalid run id");
            } else {
                Some(trimmed.to_owned())
            }
        }
        None => None,
    };

    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "analytics", "/analytics");
    let run_login_href = "/login?next=/analytics".to_owned();
    let mut notice = notice_message(notice_token.as_deref());

    let Some(socket) = stats_peer_socket(&state) else {
        return render_response(
            &unavailable_template(
                shell,
                "Stats analytics are unavailable because [hub.peers] stats is not configured.",
                run_login_href,
                notice,
            ),
            StatusCode::OK,
        );
    };

    let selected_for_load = selected_run.clone();
    let socket_for_load = socket.clone();
    let loaded = tokio::task::spawn_blocking(move || {
        load_gallery(&socket_for_load, selected_for_load.as_deref())
    })
    .await
    .ok()
    .flatten();

    let Some(data) = loaded else {
        return render_response(
            &unavailable_template(
                shell,
                "Stats analytics are unavailable because the Stats internal API did not return status, recipes and runs.",
                run_login_href,
                notice,
            ),
            StatusCode::OK,
        );
    };

    let operations = match state.hub().cloned() {
        Some(runtime) => {
            tokio::task::spawn_blocking(move || runtime.list_operations(MAX_STATUS_OPERATIONS))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        }
        None => Vec::new(),
    };
    let operation_rows = analytics_operation_rows(operations, MAX_STATUS_OPERATION_ROWS);

    let recipe_names = data.recipes.recipe_names.clone();
    let has_generate_all = recipe_names
        .iter()
        .any(|name| name == "sa3.all" || name.ends_with(".all"));
    let recipes = recipe_catalog_rows(&recipe_names);
    let gallery = build_gallery(&data.manifests);
    let chart_groups = recipe_chart_groups(&data.recipes);
    let chart_groups = chart_groups
        .into_iter()
        .filter(|group| group.has_charts)
        .collect::<Vec<_>>();
    let run_rows = data
        .runs
        .runs
        .iter()
        .map(|run| run_row(run, selected_run.as_deref()))
        .collect::<Vec<_>>();
    let status = status_view(&data.status);
    let selected = data
        .selected
        .as_ref()
        .map(selected_run_view)
        .unwrap_or_default();
    let has_selected = data.selected.is_some();
    let selected_missing = data.selected_missing;

    if selected_missing {
        if let Some(run_id) = &selected_run {
            notice = Some(format!("Run {run_id} was not found in Stats."));
        }
    }
    let notice_text = notice.unwrap_or_default();

    let template = AnalyticsTemplate {
        shell,
        available: true,
        unavailable_reason: String::new(),
        has_notice: !notice_text.is_empty(),
        notice: notice_text,
        run_login_href,
        gallery,
        has_recipes: !recipes.is_empty(),
        recipes,
        has_generate_all,
        has_chart_groups: !chart_groups.is_empty(),
        chart_groups,
        has_runs: !run_rows.is_empty(),
        runs: run_rows,
        runs_total: data.runs.total,
        has_selected,
        selected,
        has_operations: !operation_rows.is_empty(),
        operations: operation_rows,
        status,
    };
    let status_code = if selected_missing {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    render_response(&template, status_code)
}

/// `GET /analytics` on the Hub public router.
pub(crate) async fn analytics_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AnalyticsQuery>,
) -> Response {
    render_gallery(state, headers, query.run, query.notice).await
}

/// `GET /analytics/runs/{run_id}` on the Hub public router.
///
/// Renders the same gallery page with the run selected; `/analytics?run=<id>`
/// remains the canonical shareable URL.
pub(crate) async fn analytics_run_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    render_gallery(state, headers, Some(run_id), None).await
}

// ---------------------------------------------------------------------------
// Status polling
// ---------------------------------------------------------------------------

/// `GET /analytics/status`: Hub analytics operations plus Stats status/runs.
pub(crate) async fn analytics_status(State(state): State<AppState>) -> Response {
    let operations = match state.hub().cloned() {
        Some(runtime) => {
            tokio::task::spawn_blocking(move || runtime.list_operations(MAX_STATUS_OPERATIONS))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        }
        None => Vec::new(),
    };
    let operation_values = operations
        .iter()
        .filter(|operation| is_analytics_kind(&operation.kind))
        .take(MAX_STATUS_OPERATION_ROWS)
        .map(operation_status_json)
        .collect::<Vec<_>>();

    let stats_data = match stats_peer_socket(&state) {
        Some(socket) => tokio::task::spawn_blocking(move || load_status_and_runs(&socket))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let (available, stats_value, runs_value, runs_total) = match stats_data {
        Some((status, runs)) => (
            true,
            serde_json::to_value(&status).unwrap_or(Value::Null),
            serde_json::to_value(&runs.runs).unwrap_or_else(|_| json!([])),
            runs.total,
        ),
        None => (false, Value::Null, json!([]), 0),
    };
    let payload = json!({
        "available": available,
        "stats": stats_value,
        "runs": runs_value,
        "runs_total": runs_total,
        "operations": operation_values,
    });
    let mut response = Json(payload).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

// ---------------------------------------------------------------------------
// Hub operations submitting Stats internal calls
// ---------------------------------------------------------------------------

fn json_post_task(socket: &Path, path: &str, body: String) -> Result<Option<String>, String> {
    let response = internal_http::request_unix(
        socket,
        "POST",
        path,
        Some(body.as_bytes()),
        Some("application/json"),
        OPERATION_TIMEOUT,
        MAX_INTERNAL_RESPONSE_BYTES,
    )?;
    if (200..300).contains(&response.status) {
        let text = String::from_utf8(response.body)
            .map_err(|_| "Stats operation response was not valid UTF-8".to_owned())?;
        Ok(Some(text))
    } else {
        let preview: String = String::from_utf8_lossy(&response.body)
            .trim()
            .chars()
            .take(300)
            .collect();
        Err(format!(
            "Stats internal API returned HTTP {}: {preview}",
            response.status
        ))
    }
}

fn ensure_stats_socket(socket: &Path) -> Result<(), Response> {
    if !socket.exists() {
        return Err(service_unavailable("Stats peer is unavailable"));
    }
    if let Err(_error) = std::os::unix::net::UnixStream::connect(socket) {
        return Err(service_unavailable("Stats peer is unavailable"));
    }
    Ok(())
}

fn normalize_recipe_name(raw: Option<&str>) -> Result<String, &'static str> {
    let Some(raw) = raw else {
        return Err("recipe is required");
    };
    let recipe = raw.trim();
    if recipe.is_empty() {
        return Err("recipe is required");
    }
    if recipe.len() > 128 {
        return Err("recipe name is too long");
    }
    let bytes = recipe.as_bytes();
    if !bytes[0].is_ascii_alphabetic()
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err("recipe name contains invalid characters");
    }
    Ok(recipe.to_owned())
}

fn parse_params_json(raw: Option<&str>) -> Result<Value, &'static str> {
    let text = raw.unwrap_or("").trim();
    if text.len() > 64 * 1024 {
        return Err("params JSON is too large");
    }
    let value = if text.is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(text).map_err(|_| "params must be valid JSON")?
    };
    if !value.is_object() {
        return Err("params must be a JSON object");
    }
    Ok(value)
}

/// `POST /analytics/run`: queues a Hub operation that calls Stats
/// `POST /internal/v1/stats/recipes/run`.
pub(crate) async fn analytics_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let form: AnalyticsRunForm = match parse_form(&body, "analytics run") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let recipe = match normalize_recipe_name(form.recipe.as_deref()) {
        Ok(recipe) => recipe,
        Err(message) => return bad_request(message),
    };
    let params = match parse_params_json(form.params.as_deref()) {
        Ok(params) => params,
        Err(message) => return bad_request(message),
    };
    let Some(runtime) = state.hub().cloned() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Hub runtime is not available; cannot run Stats recipe",
        )
            .into_response();
    };
    let Some(socket) = runtime.peers().get("stats").cloned() else {
        return service_unavailable("Stats peer is not configured; cannot run Stats recipe");
    };
    let recipe_for_catalog = recipe.clone();
    let socket_for_catalog = socket.clone();
    let catalog = tokio::task::spawn_blocking(move || load_recipe_names(&socket_for_catalog)).await;
    match catalog {
        Ok(Ok(names)) => {
            if !names.iter().any(|name| name == &recipe_for_catalog) {
                return bad_request(format!("unknown Stats recipe `{recipe}`"));
            }
        }
        Ok(Err(())) => {
            return service_unavailable("Stats peer is unavailable; cannot run Stats recipe");
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Stats recipe catalog lookup failed",
            )
                .into_response();
        }
    }
    let stats_body = json!({
        "recipe": recipe,
        "params": params,
        "force": true,
    })
    .to_string();
    let params_json = stats_body.clone();
    let socket_for_task = socket;
    let outcome = runtime.runner().submit(
        HUB_STATS_RECIPE_KIND,
        Some(HUB_STATS_RECIPE_RESOURCE),
        Some(&params_json),
        Some("operator"),
        move || json_post_task(&socket_for_task, STATS_RECIPE_RUN_PATH, stats_body),
    );
    match outcome {
        Ok(SubmitOutcome::Accepted(_)) => redirect_303("/analytics?notice=recipe_queued"),
        Ok(SubmitOutcome::Busy { existing, .. }) => json_error(
            StatusCode::CONFLICT,
            "busy",
            format!(
                "a Stats recipe operation is already running{}",
                existing
                    .map(|operation| format!(" (operation {})", operation.id))
                    .unwrap_or_default()
            ),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("could not submit Stats recipe operation: {error}"),
        ),
    }
}

/// `POST /analytics/import`: queues a Hub operation that calls Stats
/// `POST /internal/v1/stats/import`.
pub(crate) async fn analytics_import(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let form: AnalyticsImportForm = match parse_form(&body, "analytics import") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let source_dir = form.source_dir.unwrap_or_default().trim().to_owned();
    if source_dir.is_empty() {
        return bad_request("source_dir is required");
    }
    if source_dir.len() > 4096 || source_dir.chars().any(char::is_control) {
        return bad_request("source_dir is invalid");
    }
    let label = form.label.unwrap_or_default().trim().to_owned();
    if label.len() > 256 || label.chars().any(char::is_control) {
        return bad_request("label is invalid");
    }
    let label = if label.is_empty() { None } else { Some(label) };
    let Some(runtime) = state.hub().cloned() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Hub runtime is not available; cannot import Stats outputs",
        )
            .into_response();
    };
    let Some(socket) = runtime.peers().get("stats").cloned() else {
        return service_unavailable("Stats peer is not configured; cannot import Stats outputs");
    };
    if let Err(response) = ensure_stats_socket(&socket) {
        return response;
    }
    let stats_body = json!({
        "source_dir": source_dir,
        "label": label,
    })
    .to_string();
    let params_json = stats_body.clone();
    let socket_for_task = socket;
    let outcome = runtime.runner().submit(
        HUB_STATS_IMPORT_KIND,
        Some(HUB_STATS_RUNS_RESOURCE),
        Some(&params_json),
        Some("operator"),
        move || json_post_task(&socket_for_task, STATS_IMPORT_PATH, stats_body),
    );
    match outcome {
        Ok(SubmitOutcome::Accepted(_)) => redirect_303("/analytics?notice=import_queued"),
        Ok(SubmitOutcome::Busy { existing, .. }) => json_error(
            StatusCode::CONFLICT,
            "busy",
            format!(
                "a Stats runs operation is already running{}",
                existing
                    .map(|operation| format!(" (operation {})", operation.id))
                    .unwrap_or_default()
            ),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("could not submit Stats import operation: {error}"),
        ),
    }
}

/// `POST /analytics/prune`: queues a Hub operation that calls Stats
/// `POST /internal/v1/stats/prune`.
pub(crate) async fn analytics_prune(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = auth::require_operator_api(&state, &headers) {
        return response;
    }
    let form: AnalyticsPruneForm = match parse_form(&body, "analytics prune") {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = auth::require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    let raw_keep = form.keep_latest.unwrap_or_default();
    let keep_latest = match raw_keep.trim().parse::<usize>() {
        Ok(value) => value,
        Err(_) => return bad_request("keep_latest must be a non-negative integer"),
    };
    let Some(runtime) = state.hub().cloned() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Hub runtime is not available; cannot prune Stats runs",
        )
            .into_response();
    };
    let Some(socket) = runtime.peers().get("stats").cloned() else {
        return service_unavailable("Stats peer is not configured; cannot prune Stats runs");
    };
    if let Err(response) = ensure_stats_socket(&socket) {
        return response;
    }
    let stats_body = json!({ "keep_latest": keep_latest }).to_string();
    let params_json = stats_body.clone();
    let socket_for_task = socket;
    let outcome = runtime.runner().submit(
        HUB_STATS_PRUNE_KIND,
        Some(HUB_STATS_RUNS_RESOURCE),
        Some(&params_json),
        Some("operator"),
        move || json_post_task(&socket_for_task, STATS_PRUNE_PATH, stats_body),
    );
    match outcome {
        Ok(SubmitOutcome::Accepted(_)) => redirect_303("/analytics?notice=prune_queued"),
        Ok(SubmitOutcome::Busy { existing, .. }) => json_error(
            StatusCode::CONFLICT,
            "busy",
            format!(
                "a Stats runs operation is already running{}",
                existing
                    .map(|operation| format!(" (operation {})", operation.id))
                    .unwrap_or_default()
            ),
        ),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("could not submit Stats prune operation: {error}"),
        ),
    }
}

// ---------------------------------------------------------------------------
// Manifest and artifact/zip proxies
// ---------------------------------------------------------------------------

/// `GET /analytics/runs/{run_id}/manifest.json`: proxies the Stats manifest.
pub(crate) async fn analytics_manifest(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    if validate_run_id(&run_id).is_err() {
        return bad_request("invalid run id");
    }
    let Some(socket) = stats_peer_socket(&state) else {
        return service_unavailable("Stats peer is not configured");
    };
    let path = format!(
        "/internal/v1/stats/runs/{}",
        percent_encode_segment(&run_id)
    );
    let fetched = tokio::task::spawn_blocking(move || internal_get(&socket, &path)).await;
    match fetched {
        Ok(Ok(response)) if response.status == 200 => {
            if serde_json::from_slice::<Value>(&response.body).is_err() {
                return bad_gateway("Stats returned an invalid manifest");
            }
            let mut response_out = Response::new(Body::from(response.body));
            *response_out.status_mut() = StatusCode::OK;
            let headers = response_out.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            if let Ok(value) = HeaderValue::from_str(&format!(
                "inline; filename=\"{}-manifest.json\"",
                safe_attachment_filename(&run_id)
            )) {
                headers.insert(header::CONTENT_DISPOSITION, value);
            }
            response_out
        }
        Ok(Ok(response)) if response.status == 404 => not_found(),
        Ok(Ok(_)) => bad_gateway("Stats manifest request failed"),
        Ok(Err(_)) => service_unavailable("Stats peer is unavailable"),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "manifest proxy task failed",
        )
            .into_response(),
    }
}

enum UpstreamError {
    Unavailable,
    BadResponse,
}

struct StreamedStatsResponse {
    status: u16,
    content_type: Option<String>,
    content_length: Option<usize>,
    body: Body,
}

async fn stream_stats_request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    content_type: Option<&str>,
) -> Result<StreamedStatsResponse, UpstreamError> {
    if method.is_empty()
        || path.is_empty()
        || contains_forbidden_request_chars(method)
        || contains_forbidden_request_chars(path)
    {
        return Err(UpstreamError::BadResponse);
    }
    let mut stream = match tokio::time::timeout(STREAM_TIMEOUT, UnixStream::connect(socket)).await {
        Ok(Ok(stream)) => stream,
        _ => return Err(UpstreamError::Unavailable),
    };
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Accept: */*\r\n\
         Connection: close\r\n"
    );
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        if let Some(content_type) = content_type {
            if !contains_forbidden_request_chars(content_type) {
                request.push_str(&format!("Content-Type: {content_type}\r\n"));
            }
        }
    }
    request.push_str("\r\n");
    let write_ok = matches!(
        tokio::time::timeout(STREAM_TIMEOUT, stream.write_all(request.as_bytes())).await,
        Ok(Ok(()))
    );
    if !write_ok {
        return Err(UpstreamError::Unavailable);
    }
    if let Some(body) = body {
        let body_ok = matches!(
            tokio::time::timeout(STREAM_TIMEOUT, stream.write_all(body)).await,
            Ok(Ok(()))
        );
        if !body_ok {
            return Err(UpstreamError::Unavailable);
        }
    }
    let _ = tokio::time::timeout(STREAM_TIMEOUT, stream.flush()).await;

    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    let header_end = loop {
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
        if buffer.len() > STREAM_HEADER_LIMIT {
            return Err(UpstreamError::BadResponse);
        }
        match tokio::time::timeout(STREAM_TIMEOUT, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => return Err(UpstreamError::Unavailable),
            Ok(Ok(read)) => buffer.extend_from_slice(&chunk[..read]),
        }
    };
    let head =
        std::str::from_utf8(&buffer[..header_end]).map_err(|_| UpstreamError::BadResponse)?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(UpstreamError::BadResponse)?;
    let mut status_parts = status_line.split_whitespace();
    let _version = status_parts.next().ok_or(UpstreamError::BadResponse)?;
    let status = status_parts
        .next()
        .ok_or(UpstreamError::BadResponse)?
        .parse::<u16>()
        .map_err(|_| UpstreamError::BadResponse)?;
    let mut content_type = None;
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-type" => content_type = Some(value.to_owned()),
            "content-length" => {
                content_length = Some(
                    value
                        .parse::<usize>()
                        .map_err(|_| UpstreamError::BadResponse)?,
                );
            }
            "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                chunked = true;
            }
            _ => {}
        }
    }
    let leftover = buffer[header_end + 4..].to_vec();

    if (200..300).contains(&status) {
        if chunked {
            return Err(UpstreamError::BadResponse);
        }
        let reader = std::io::Cursor::new(leftover).chain(stream);
        let limit = content_length
            .map(|length| u64::try_from(length).unwrap_or(u64::MAX))
            .unwrap_or(u64::MAX);
        let limited = reader.take(limit);
        let body = Body::from_stream(ReaderStream::with_capacity(limited, 64 * 1024));
        return Ok(StreamedStatsResponse {
            status,
            content_type,
            content_length,
            body,
        });
    }

    let mut error_body = leftover;
    if let Some(length) = content_length {
        while error_body.len() < length && error_body.len() < STREAM_ERROR_BODY_LIMIT {
            match tokio::time::timeout(STREAM_TIMEOUT, stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                Ok(Ok(read)) => error_body.extend_from_slice(&chunk[..read]),
            }
        }
        error_body.truncate(length.min(STREAM_ERROR_BODY_LIMIT));
    } else {
        while error_body.len() < STREAM_ERROR_BODY_LIMIT {
            match tokio::time::timeout(STREAM_TIMEOUT, stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                Ok(Ok(read)) => error_body.extend_from_slice(&chunk[..read]),
            }
        }
    }
    Ok(StreamedStatsResponse {
        status,
        content_type,
        content_length: Some(error_body.len()),
        body: Body::from(error_body),
    })
}

fn upstream_error_response(streamed: StreamedStatsResponse) -> Response {
    if streamed.status >= 400 && streamed.status < 500 {
        let status = StatusCode::from_u16(streamed.status).unwrap_or(StatusCode::BAD_REQUEST);
        let mut response = Response::new(streamed.body);
        *response.status_mut() = status;
        if let Some(content_type) = streamed.content_type {
            if let Ok(value) = HeaderValue::from_str(&content_type) {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
        }
        response
    } else {
        bad_gateway("Stats request failed")
    }
}

fn stream_error_response(error: UpstreamError) -> Response {
    match error {
        UpstreamError::Unavailable => service_unavailable("Stats peer is unavailable"),
        UpstreamError::BadResponse => {
            bad_gateway("Stats internal API returned an invalid response")
        }
    }
}

async fn fetch_manifest_artifact(
    socket: &Path,
    run_id: &str,
    name: &str,
) -> Result<ArtifactRecord, Response> {
    let path = format!("/internal/v1/stats/runs/{}", percent_encode_segment(run_id));
    let socket_for_meta = socket.to_path_buf();
    let fetched = tokio::task::spawn_blocking(move || internal_get(&socket_for_meta, &path)).await;
    let response = match fetched {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => return Err(service_unavailable("Stats peer is unavailable")),
        Err(_) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Stats manifest lookup task failed",
            )
                .into_response());
        }
    };
    match response.status {
        200 => {
            let manifest: RunManifest =
                match serde_json::from_str(response.body_text().unwrap_or("")) {
                    Ok(manifest) => manifest,
                    Err(_) => return Err(bad_gateway("Stats returned an invalid run manifest")),
                };
            manifest
                .artifacts
                .into_iter()
                .find(|artifact| artifact.name == name)
                .ok_or_else(not_found)
        }
        404 => Err(not_found()),
        _ => Err(bad_gateway("Stats manifest request failed")),
    }
}

/// `GET /analytics/runs/{run_id}/artifacts/{*name}`: streams artifact bytes
/// from the Stats internal API.
pub(crate) async fn analytics_artifact(
    State(state): State<AppState>,
    AxumPath((run_id, name)): AxumPath<(String, String)>,
) -> Response {
    if validate_run_id(&run_id).is_err() {
        return bad_request("invalid run id");
    }
    if name.is_empty()
        || name.chars().count() > MAX_ARTIFACT_NAME_CHARS
        || validate_artifact_name(&name).is_err()
    {
        return bad_request("invalid artifact name");
    }
    let Some(socket) = stats_peer_socket(&state) else {
        return service_unavailable("Stats peer is not configured");
    };
    let artifact = match fetch_manifest_artifact(&socket, &run_id, &name).await {
        Ok(artifact) => artifact,
        Err(response) => return response,
    };
    let upstream_path = format!(
        "/internal/v1/stats/runs/{}/artifacts/{}",
        percent_encode_segment(&run_id),
        encode_artifact_path(&name)
    );
    let streamed = match stream_stats_request(&socket, "GET", &upstream_path, None, None).await {
        Ok(streamed) => streamed,
        Err(error) => return stream_error_response(error),
    };
    if !(200..300).contains(&streamed.status) {
        return upstream_error_response(streamed);
    }
    let mut response = Response::new(streamed.body);
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    let content_type = streamed
        .content_type
        .unwrap_or_else(|| artifact.media_type.clone());
    let content_type_value = HeaderValue::from_str(&content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_TYPE, content_type_value);
    if let Some(length) = streamed.content_length {
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            headers.insert(header::CONTENT_LENGTH, value);
        }
    }
    let disposition = if artifact.kind.is_image() {
        "inline"
    } else {
        "attachment"
    };
    let filename = safe_attachment_filename(&artifact.name);
    if let Ok(value) = HeaderValue::from_str(&format!("{disposition}; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

fn zip_proxy_response(streamed: StreamedStatsResponse, filename: &str) -> Response {
    let mut response = Response::new(streamed.body);
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    if let Some(length) = streamed.content_length {
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            headers.insert(header::CONTENT_LENGTH, value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// `GET /analytics/runs/{run_id}/bundle.zip`: proxies the Stats visible bundle.
pub(crate) async fn analytics_run_bundle(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    if validate_run_id(&run_id).is_err() {
        return bad_request("invalid run id");
    }
    let Some(socket) = stats_peer_socket(&state) else {
        return service_unavailable("Stats peer is not configured");
    };
    let path = format!(
        "/internal/v1/stats/runs/{}/bundle.zip",
        percent_encode_segment(&run_id)
    );
    let streamed = match stream_stats_request(&socket, "GET", &path, None, None).await {
        Ok(streamed) => streamed,
        Err(error) => return stream_error_response(error),
    };
    if !(200..300).contains(&streamed.status) {
        return upstream_error_response(streamed);
    }
    zip_proxy_response(streamed, &format!("stats-{run_id}.zip"))
}

fn parse_run_ids(raw: &str) -> Result<Vec<String>, String> {
    let ids = raw
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Err("at least one run id is required".to_owned());
    }
    if ids.len() > MAX_BUNDLE_RUNS {
        return Err(format!("at most {MAX_BUNDLE_RUNS} run ids are allowed"));
    }
    let mut seen = BTreeSet::new();
    for id in &ids {
        if validate_run_id(id).is_err() {
            return Err(format!("invalid run id `{id}`"));
        }
        if !seen.insert(id.clone()) {
            return Err(format!("duplicate run id `{id}`"));
        }
    }
    Ok(ids)
}

fn validate_bundle_specs(specs: Vec<BundleRunSpec>) -> Result<Vec<BundleRunSpec>, String> {
    if specs.is_empty() {
        return Err("at least one run is required".to_owned());
    }
    if specs.len() > MAX_BUNDLE_RUNS {
        return Err(format!("at most {MAX_BUNDLE_RUNS} runs are allowed"));
    }
    let mut seen = BTreeSet::new();
    for spec in &specs {
        if validate_run_id(&spec.run_id).is_err() {
            return Err(format!("invalid run id `{}`", spec.run_id));
        }
        if !seen.insert(spec.run_id.clone()) {
            return Err(format!("duplicate run id `{}`", spec.run_id));
        }
        if let Some(artifacts) = &spec.artifacts {
            if artifacts.len() > MAX_BUNDLE_ARTIFACTS_PER_RUN {
                return Err(format!("run {} requests too many artifacts", spec.run_id));
            }
            for artifact in artifacts {
                if validate_artifact_name(artifact).is_err() {
                    return Err(format!("invalid artifact name `{artifact}`"));
                }
            }
        }
    }
    Ok(specs)
}

fn parse_bundle_request(
    content_type: Option<&str>,
    body: &Bytes,
) -> Result<Vec<BundleRunSpec>, String> {
    let content_type = content_type.unwrap_or("").to_ascii_lowercase();
    let first = body
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace());
    let looks_json =
        content_type.contains("application/json") || matches!(first, Some(b'{') | Some(b'['));
    if looks_json {
        if body.iter().all(u8::is_ascii_whitespace) {
            return Err("request body must be JSON or form data".to_owned());
        }
        let value: Value =
            serde_json::from_slice(body).map_err(|error| format!("invalid JSON body: {error}"))?;
        let runs_value = value
            .get("runs")
            .ok_or_else(|| "runs is required".to_owned())?;
        let array = runs_value
            .as_array()
            .ok_or_else(|| "runs must be an array".to_owned())?;
        let mut specs = Vec::with_capacity(array.len());
        for item in array {
            match item {
                Value::String(run_id) => specs.push(BundleRunSpec {
                    run_id: run_id.clone(),
                    artifacts: None,
                }),
                Value::Object(_) => {
                    let spec: BundleRunSpec = serde_json::from_value(item.clone())
                        .map_err(|error| format!("invalid bundle run: {error}"))?;
                    specs.push(spec);
                }
                _ => return Err("runs entries must be strings or objects".to_owned()),
            }
        }
        validate_bundle_specs(specs)
    } else {
        let form: BundleForm =
            serde_urlencoded::from_bytes(body).map_err(|_| "invalid bundle form".to_owned())?;
        let ids = parse_run_ids(form.runs.as_deref().unwrap_or(""))?;
        let specs = ids
            .into_iter()
            .map(|run_id| BundleRunSpec {
                run_id,
                artifacts: None,
            })
            .collect::<Vec<_>>();
        validate_bundle_specs(specs)
    }
}

fn bundle_specs_json(specs: &[BundleRunSpec]) -> String {
    let runs = specs
        .iter()
        .map(|spec| {
            let mut object = serde_json::Map::new();
            object.insert("run_id".to_owned(), Value::String(spec.run_id.clone()));
            if let Some(artifacts) = &spec.artifacts {
                object.insert("artifacts".to_owned(), json!(artifacts));
            }
            Value::Object(object)
        })
        .collect::<Vec<_>>();
    json!({ "runs": runs }).to_string()
}

async fn proxy_bundle(state: AppState, specs: Vec<BundleRunSpec>) -> Response {
    let Some(socket) = stats_peer_socket(&state) else {
        return service_unavailable("Stats peer is not configured");
    };
    let body = bundle_specs_json(&specs);
    let streamed = match stream_stats_request(
        &socket,
        "POST",
        STATS_BUNDLE_PATH,
        Some(body.as_bytes()),
        Some("application/json"),
    )
    .await
    {
        Ok(streamed) => streamed,
        Err(error) => return stream_error_response(error),
    };
    if !(200..300).contains(&streamed.status) {
        return upstream_error_response(streamed);
    }
    zip_proxy_response(streamed, "stats-bundle.zip")
}

/// `GET /analytics/bundle.zip?runs=id1,id2`: multi-run visible bundle proxy.
pub(crate) async fn analytics_bundle_get(
    State(state): State<AppState>,
    Query(query): Query<BundleQuery>,
) -> Response {
    let ids = match parse_run_ids(query.runs.as_deref().unwrap_or("")) {
        Ok(ids) => ids,
        Err(message) => return bad_request(message),
    };
    let specs = ids
        .into_iter()
        .map(|run_id| BundleRunSpec {
            run_id,
            artifacts: None,
        })
        .collect();
    proxy_bundle(state, specs).await
}

/// `POST /analytics/bundle`: multi-run visible bundle proxy (form or JSON).
pub(crate) async fn analytics_bundle_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let specs = match parse_bundle_request(content_type, &body) {
        Ok(specs) => specs,
        Err(message) => return bad_request(message),
    };
    proxy_bundle(state, specs).await
}
