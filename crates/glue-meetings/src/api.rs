//! Typed Mirko session `/api/v1` API models (S6-30).
//!
//! Domain-level request/response DTOs shared by the session HTTP adapter and
//! future clients. Existing S6-20..28 read/write models are reused directly
//! (for example `TdocSummary`, `LineageResponse`, `LineageLayout`,
//! `SettingsPatch`, `NewAssertion`, `SettingsView`); this module adds the
//! envelope/request/response shapes that do not already exist.
//!
//! # Error envelope
//!
//! Every typed failure returned by `/api/v1` uses [`ErrorResponse`]:
//! `{ "error": "<stable_code>", "message": "<bounded text>" }`.
//!
//! # Secrets
//!
//! [`SettingsResponse`] and [`MeetingInfoResponse`] embed the secret-free
//! view: literal passwords and `password_env` names are never included.

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::config::{LineageFilters as ConfigLineageFilters, LineageView};
use crate::export::FinalizeResult;
use crate::runtime::{CycleReport, MeetingCounts, MeetingHealth, MeetingStatus, MeetingSyncState};
use crate::settings::{
    LineageViewsState, SettingsView, SourceSettingsView as SourceSettingsViewFields,
};
use crate::sync::FetchResult;

/// Typed error envelope returned by every `/api/v1` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    pub message: String,
}

/// Local meeting hours (`HH:MM`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoursResponse {
    pub start: String,
    pub end: String,
}

/// Public, secret-free meeting configuration summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingResponse {
    pub schema_version: i64,
    pub id: String,
    pub title: String,
    pub timezone: String,
    pub days: Vec<String>,
    pub hours: HoursResponse,
    pub tdoc_series_prefix: String,
    pub source_kind: String,
    pub endpoint: String,
    pub bar_color: String,
}

/// Stable identifiers for the running session process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Stable session identifier (the meeting id for one portable folder).
    pub session_id: String,
    pub role: String,
    pub version: String,
}

/// `GET /api/v1/status`: full `MeetingStatus` fields plus session id and
/// public meeting summary, with `role` normalized to `session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatusResponse {
    pub session_id: String,
    pub name: String,
    pub role: String,
    pub version: String,
    pub meeting_id: String,
    pub meeting: MeetingResponse,
    pub status: String,
    pub health: MeetingHealth,
    pub sync: MeetingSyncState,
    pub finalized: bool,
    pub finalized_at: Option<String>,
    pub export_path: Option<String>,
    pub counts: MeetingCounts,
    pub capabilities: Vec<String>,
    pub server_time: String,
}

impl SessionStatusResponse {
    /// Build the `/api/v1/status` response from a session id, public meeting
    /// summary and runtime `MeetingStatus` manifest.
    pub fn new(session_id: String, meeting: MeetingResponse, status: MeetingStatus) -> Self {
        Self {
            session_id,
            name: status.name,
            role: "session".to_owned(),
            version: status.version,
            meeting_id: status.meeting_id,
            meeting,
            status: status.status,
            health: status.health,
            sync: status.sync,
            finalized: status.finalized,
            finalized_at: status.finalized_at,
            export_path: status.export_path,
            counts: status.counts,
            capabilities: status.capabilities,
            server_time: status.server_time,
        }
    }
}

/// `GET /api/v1/meeting`: public meeting config, redacted settings and
/// session metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingInfoResponse {
    pub meeting: MeetingResponse,
    pub settings: SettingsResponse,
    pub session: SessionInfo,
    pub finalized: bool,
    pub finalized_at: Option<String>,
    pub export_path: Option<String>,
}

// ---------------------------------------------------------------------------
// Typed settings view (identical shape to legacy `SettingsView::to_json_value`)
// ---------------------------------------------------------------------------

/// Secret-free settings response matching `SettingsView::to_json_value()`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsResponse {
    pub meeting: SettingsMeeting,
    pub meeting_tags: Vec<String>,
    pub source: SettingsSource,
    pub mail: Option<SettingsMail>,
    pub paths: SettingsPaths,
    pub poll: SettingsPoll,
    pub sync: SettingsSync,
    pub ui: SettingsUi,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsMeeting {
    pub id: String,
    pub title: String,
    pub timezone: String,
    pub days: Vec<String>,
    pub hours: HoursResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsSource {
    pub kind: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    pub base_path: String,
    pub username: Option<String>,
    pub tls: String,
    pub credential_configured: bool,
    pub password_configured: bool,
    pub password_env_configured: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsMail {
    pub kind: String,
    pub path: Option<String>,
    pub eml_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsPaths {
    pub drafts: String,
    pub inbox: String,
    pub agenda_glob: String,
    pub excel: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsPoll {
    pub auto_sync: bool,
    pub meeting_interval_s: i64,
    pub idle_interval_s: i64,
    pub mail_interval_s: i64,
    pub backoff_max_s: i64,
    pub jitter: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsSync {
    pub lazy_drafts: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsUi {
    pub default_mode: String,
    pub bar_color: String,
    pub lineage_views: Vec<LineageViewDto>,
    pub active_lineage_view: Option<String>,
}

impl From<&SettingsView> for SettingsResponse {
    fn from(view: &SettingsView) -> Self {
        Self {
            meeting: SettingsMeeting {
                id: view.meeting_id.clone(),
                title: view.title.clone(),
                timezone: view.timezone.clone(),
                days: view.days.clone(),
                hours: HoursResponse {
                    start: view.hours.start.clone(),
                    end: view.hours.end.clone(),
                },
            },
            meeting_tags: view.meeting_tags.clone(),
            source: SettingsSource::from(&view.source),
            mail: view.mail.as_ref().map(|mail| SettingsMail {
                kind: mail.kind.clone(),
                path: mail.path.clone(),
                eml_dir: mail.eml_dir.clone(),
            }),
            paths: SettingsPaths {
                drafts: view.paths.drafts.clone(),
                inbox: view.paths.inbox.clone(),
                agenda_glob: view.paths.agenda_glob.clone(),
                excel: view.paths.excel.clone(),
            },
            poll: SettingsPoll {
                auto_sync: view.poll.auto_sync,
                meeting_interval_s: view.poll.meeting_interval_s,
                idle_interval_s: view.poll.idle_interval_s,
                mail_interval_s: view.poll.mail_interval_s,
                backoff_max_s: view.poll.backoff_max_s,
                jitter: view.poll.jitter,
            },
            sync: SettingsSync {
                lazy_drafts: view.sync.lazy_drafts,
            },
            ui: SettingsUi {
                default_mode: view.ui.default_mode.clone(),
                bar_color: view.ui.bar_color.clone(),
                lineage_views: view
                    .ui
                    .lineage_views
                    .iter()
                    .map(LineageViewDto::from)
                    .collect(),
                active_lineage_view: view.ui.active_lineage_view.clone(),
            },
        }
    }
}

impl From<&SourceSettingsViewFields> for SettingsSource {
    fn from(source: &SourceSettingsViewFields) -> Self {
        Self {
            kind: source.kind.clone(),
            protocol: source.protocol.clone(),
            host: source.host.clone(),
            port: source.port,
            base_path: source.base_path.clone(),
            username: source.username.clone(),
            tls: source.tls.clone(),
            credential_configured: source.credential_configured,
            password_configured: source.password_configured,
            password_env_configured: source.password_env_configured,
        }
    }
}

// ---------------------------------------------------------------------------
// Lineage views and filter controls
// ---------------------------------------------------------------------------

/// Legacy-compatible filter controls (arrays plus display booleans).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageFiltersDto {
    pub agenda: Vec<String>,
    #[serde(rename = "type")]
    pub tdoc_type: Vec<String>,
    pub state: Vec<String>,
    pub source: Vec<String>,
    pub tracked: bool,
    pub include_ephemeral: bool,
    pub hide_withdrawn: bool,
    pub hide_not_treated: bool,
    pub hide_unknown: bool,
    pub show_hidden: bool,
}

impl From<&ConfigLineageFilters> for LineageFiltersDto {
    fn from(filters: &ConfigLineageFilters) -> Self {
        Self {
            agenda: filters.agenda.clone(),
            tdoc_type: filters.r#type.clone(),
            state: filters.state.clone(),
            source: filters.source.clone(),
            tracked: filters.tracked,
            include_ephemeral: filters.include_ephemeral,
            hide_withdrawn: filters.hide_withdrawn,
            hide_not_treated: filters.hide_not_treated,
            hide_unknown: filters.hide_unknown,
            show_hidden: filters.show_hidden,
        }
    }
}

impl From<&crate::lineage::filter::LineageFilters> for LineageFiltersDto {
    fn from(filters: &crate::lineage::filter::LineageFilters) -> Self {
        Self {
            agenda: filters.agenda.clone(),
            tdoc_type: filters.r#type.clone(),
            state: filters.state.clone(),
            source: filters.source.clone(),
            tracked: filters.tracked,
            include_ephemeral: filters.include_ephemeral,
            hide_withdrawn: filters.hide_withdrawn,
            hide_not_treated: filters.hide_not_treated,
            hide_unknown: filters.hide_unknown,
            show_hidden: filters.show_hidden,
        }
    }
}

/// Named lineage tab/view with its filter controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageViewDto {
    pub id: String,
    pub label: String,
    pub filters: LineageFiltersDto,
}

impl From<&LineageView> for LineageViewDto {
    fn from(view: &LineageView) -> Self {
        Self {
            id: view.id.clone(),
            label: view.label.clone(),
            filters: LineageFiltersDto::from(&view.filters),
        }
    }
}

/// `GET`/`PUT /api/v1/lineage-views`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageViewsResponse {
    pub views: Vec<LineageViewDto>,
    pub active_id: Option<String>,
}

impl From<&LineageViewsState> for LineageViewsResponse {
    fn from(state: &LineageViewsState) -> Self {
        Self {
            views: state.views.iter().map(LineageViewDto::from).collect(),
            active_id: state.active_id.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// `POST /api/v1/notes` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteRequest {
    pub target_kind: String,
    pub target_ref: String,
    pub body: String,
}

/// `PATCH /api/v1/notes/{id}` request body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotePatch {
    #[serde(default)]
    pub body: Option<String>,
}

/// `PUT /api/v1/status` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatusRequest {
    pub target_kind: String,
    pub target_ref: String,
    #[serde(default)]
    pub status: Option<crate::repository::mutations::NodeStatus>,
}

/// `PUT /api/v1/status` typed response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatusResponse {
    pub target_kind: String,
    pub target_ref: String,
    pub status: Option<String>,
}

/// `PUT /api/v1/hidden` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHiddenRequest {
    pub target_kind: String,
    pub target_ref: String,
    pub hidden: bool,
}

/// `PUT /api/v1/hidden` typed response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHiddenResponse {
    pub target_kind: String,
    pub target_ref: String,
    pub hidden: bool,
}

/// `POST /api/v1/notifications/seen` request body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationSeenRequest {
    #[serde(default)]
    pub refs: Vec<String>,
}

/// `POST /api/v1/notifications/seen` typed response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationSeenResponse {
    pub marked: usize,
}

// ---------------------------------------------------------------------------
// Operation responses
// ---------------------------------------------------------------------------

/// `POST /api/v1/sync` typed response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncResponse {
    pub operation_id: i64,
    pub outcome: CycleReport,
}

/// `POST /api/v1/tdocs/{tdoc}/fetch` typed response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchResponse {
    pub operation_id: i64,
    pub tdoc_number: String,
    pub outcome: FetchResult,
}

/// `POST /api/v1/import/excel` typed response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcelImportResponse {
    pub operation_id: i64,
    pub status: String,
    pub path: String,
    pub row_count: usize,
    pub edge_count: usize,
    pub issue_count: usize,
    pub ingest_run_id: i64,
    pub content_hash: String,
}

/// `POST /api/v1/finalize` typed response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizeResponse {
    pub operation_id: i64,
    pub outcome: FinalizeResult,
}

// ---------------------------------------------------------------------------
// SSE envelope
// ---------------------------------------------------------------------------

/// Typed SSE `event: change` data frame for `/api/v1/events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEventEnvelope {
    pub id: i64,
    pub kind: String,
    pub payload: JsonValue,
    pub created_at: DateTime<Utc>,
    pub operation_id: Option<i64>,
}

impl From<&glue_core::events::Event> for SessionEventEnvelope {
    fn from(event: &glue_core::events::Event) -> Self {
        Self {
            id: event.id,
            kind: event.kind.clone(),
            payload: event.payload.clone(),
            created_at: event.created_at,
            operation_id: event.operation_id,
        }
    }
}
