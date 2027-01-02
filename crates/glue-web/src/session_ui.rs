//! Mirko session Askama SSR shell, pages and HTML form actions (S6-33).
//!
//! Mounted on the session role's internal router only (same as the legacy
//! `/api/...` and typed `/api/v1/...` routes, which stay unchanged). Every
//! route under `/` and `/ui/...` requires the session operator credential.
//!
//! # Routes
//!
//! * `GET /` renders the complete SSR page. Query parameters:
//!   `tab=lineage|conflicts|notifications|log|mail|discovery|settings`
//!   (default `lineage`), `tdoc=<tdoc>` or `draft=<artifact id>` for the
//!   detail panel, `mail=<email id>` for the mail viewer, `view=<lineage view
//!   id>` for the active lineage tab, `status=open|all|resolved` for the
//!   conflicts filter, `q`/`mail_agenda`/`mail_tdoc` for mail search and
//!   lineage filter controls (`filter=1&agenda=...&type=...&state=...&source=...
//!   &tracked=1&include_ephemeral=1&hide_withdrawn=1&hide_not_treated=1&
//!   hide_unknown=1&show_hidden=1`). Repeated `agenda`/`type`/`state`/`source`
//!   parameters are ORed within a category and ANDed across categories.
//! * `POST /ui/sync`, `/ui/track`, `/ui/fetch`, `/ui/notes`, `/ui/status`,
//!   `/ui/hidden`, `/ui/conflicts/{id}/resolve`, `/ui/assertions`,
//!   `/ui/notifications/seen`, `/ui/settings`, `/ui/lineage-views`,
//!   `/ui/finalize`, `/ui/promote`, `/ui/import/excel`, `/ui/export`.
//!   All POST forms carry a hidden `_csrf` token (`require_csrf` semantics) and
//!   hidden `return_tab`/`return_tdoc`/`return_draft`/`return_mail`/
//!   `return_view` fields used to build a validated local 303 redirect with an
//!   escaped `notice` or `error` query parameter. Validation failures redirect
//!   with `error`; unauthorized GETs redirect to `/login?next=...` and POSTs
//!   to `/login?next=%2F`; invalid CSRF returns `403`.
//! * `GET`/`POST /ui/export` renders the Markdown export preview page (no-JS
//!   form; POST requires CSRF and optionally `download=1` returns the Markdown
//!   attachment). The preview/download link targets the existing GET
//!   `/api/export/markdown` with every option explicitly set to `1`/`0`.
//!
//! # S6-34 TS island hooks (no inline script/style)
//!
//! The lineage tab renders:
//!
//! * `<div id="lineageGraph" data-mirko-lineage data-layout="<escaped JSON>"
//!   data-tabs="<escaped JSON>" data-view-id="<id>"
//!   data-selected-tdoc="<tdoc>" data-selected-draft="<artifact id>"
//!   data-layout-api="/<prefix>/api/v1/lineage/layout"
//!   data-tabs-api="/<prefix>/api/v1/lineage-views">` (root-relative when no
//!   prefix is configured) where `data-layout` is the
//!   complete `glue_meetings::lineage::layout::LineageLayout` JSON
//!   (positioned nodes, edges, agenda groups, bands, width/height/base_width)
//!   and `data-tabs` is `{ "views": [...], "active_id": ... }` with each view's
//!   `filters`.
//! * `<section id="lineageFallback" data-mirko-lineage-fallback
//!   aria-label="Lineage nodes and edges">` containing server-rendered node and
//!   edge tables (links to TDoc/draft detail, agenda/type/state/source/tracked
//!   badges, inactive/muted markers, mail envelope counts and mail links) so
//!   the graph stays readable without JavaScript.
//!
//! Mirko requires JavaScript for the interactive SVG graph, but every list,
//! form and direct artifact/export/API link remains usable with JS disabled.
//! URLs are root-relative internally (`/`, `/ui/...`, `/api/...`) and are
//! emitted with the configured public session prefix (`/<slug>/...`) in SSR
//! pages, forms and redirects when `[meetings].session_prefix` is set; legacy
//! direct sessions without a prefix keep root-relative output unchanged. No
//! external CDN or absolute filesystem path is emitted.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use askama::Template;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, OriginalUri, Path as AxumPath, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_meetings::artifacts::DEFAULT_MAX_UPLOAD_BYTES;
use glue_meetings::config::{LineageView, MeetingConfig};
use glue_meetings::export::{render_markdown, ExportOptions, FinalizeOptions};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::lineage::filter::{filter_options_for_lineage, FilterOption, LineageFilters};
use glue_meetings::lineage::layout::{layout_visible_lineage, LineageLayout, PositionedNode};
use glue_meetings::mail::consumer::load_central_mail_state;
use glue_meetings::mail::sources::MailSource;
use glue_meetings::policy::TagMatchMode;
use glue_meetings::repository::assertions::{
    add_assertion, list_conflicts, resolve_conflict, Conflict, ConflictResolutionKind,
    NewAssertion, ResolveConflictRequest,
};
use glue_meetings::repository::collab::{
    discovery, log, notifications, DiscoveryItem, NotificationItem, NotificationQuery, UserAction,
    UserActionQuery,
};
use glue_meetings::repository::lineage::{lineage, LineageQuery};
use glue_meetings::repository::mutations::{
    add_note, delete_note, mark_notifications_seen, set_node_hidden, set_node_status, set_tracked,
    update_note, NodeStatus, DEFAULT_NOTE_SOURCE,
};
use glue_meetings::repository::tdocs::{
    find_draft, find_tdoc, get_mail_in_folder, get_mail_thread, list_mail, list_mail_mentions,
    list_tdocs, timeline, ArtifactSummary, DraftDetail, MailDetail, MailListQuery, MailMention,
    MailSummary, NoteSummary, TdocDetail, TdocListQuery, TimelineEvent,
};
use glue_meetings::runtime::{bounded_message, SessionRuntime};
use glue_meetings::settings::{
    create_lineage_view, select_lineage_view, update_lineage_view, update_mail_sources,
    FilterValues, LineageFiltersInput, LineageViewInput, LineageViewUpdate, LineageViewsState,
    SettingsPatch, SettingsView,
};
use glue_meetings::sync::FetchOptions;
use serde_json::{json, Map, Value};

use crate::auth;
use crate::session_api::{
    apply_settings_update, effective_mail_source_names, validate_mail_source_selection,
};
use crate::state::AppState;
use crate::templates::{render_response, PageShell};

const MAX_FORM_BYTES: usize = 256 * 1024;
const MAX_UI_UPLOAD_BODY_BYTES: usize = DEFAULT_MAX_UPLOAD_BYTES as usize + 512 * 1024;
const MAX_MULTIPART_PARTS: usize = 64;
const MAX_MULTIPART_HEADER_BYTES: usize = 16 * 1024;
const MAX_MULTIPART_TEXT_FIELD_BYTES: usize = 64 * 1024;
const MAX_EXPORT_BYTES: usize = 32 * 1024 * 1024;
const MAX_NOTIFICATION_REFS: usize = 500;
const MAX_NOTICE_CHARS: usize = 2000;
const MAX_FORM_PAIRS: usize = 2000;
const MAX_FILTER_LIST_VALUES: usize = 200;

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Session SSR page and HTML form routes merged into the internal session
/// router. Does not replace or alter any `/api/...` or `/api/v1/...` route.
pub(crate) fn session_ui_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(session_page))
        .route("/ui/detail", get(detail_fragment_page))
        .route("/ui/lineage", get(lineage_fragment_page))
        .route(
            "/ui/export",
            get(export_preview_get).post(export_preview_post),
        )
        .route("/ui/sync", post(ui_sync))
        .route("/ui/track", post(ui_track))
        .route("/ui/fetch", post(ui_fetch))
        .route("/ui/notes", post(ui_notes))
        .route("/ui/status", post(ui_status))
        .route("/ui/hidden", post(ui_hidden))
        .route(
            "/ui/conflicts/{conflict_id}/resolve",
            post(ui_resolve_conflict),
        )
        .route("/ui/assertions", post(ui_assertions))
        .route("/ui/notifications/seen", post(ui_notifications_seen))
        .route("/ui/settings", post(ui_settings))
        .route("/ui/mail-settings", post(ui_mail_settings))
        .route("/ui/mail-backfill", post(ui_mail_backfill))
        .route("/ui/lineage-views", post(ui_lineage_views))
        .route("/ui/finalize", post(ui_finalize))
        .route("/ui/promote", post(ui_promote))
        .route("/ui/discovery/promote", post(ui_promote))
        .route(
            "/ui/import/excel",
            post(ui_import_excel).layer(DefaultBodyLimit::max(MAX_UI_UPLOAD_BODY_BYTES)),
        )
}

// ---------------------------------------------------------------------------
// Template models
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct NavTabView {
    pub id: String,
    pub label: String,
    pub href: String,
    pub active: bool,
    pub has_count: bool,
    pub count: String,
}

#[derive(Clone, Debug, Default)]
pub struct HealthCountView {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, Default)]
pub struct HealthTabView {
    pub status: String,
    pub ok: bool,
    pub detail: String,
    pub degraded_reasons: Vec<String>,
    pub sync_health: String,
    pub source_kind: String,
    pub endpoint: String,
    pub last_attempt_raw: String,
    pub last_attempt_display: String,
    pub has_last_attempt: bool,
    pub last_success_raw: String,
    pub last_success_display: String,
    pub has_last_success: bool,
    pub next_due_raw: String,
    pub next_due_display: String,
    pub has_next_due: bool,
    pub last_error: String,
    pub has_last_error: bool,
    pub counts: Vec<HealthCountView>,
    pub version: String,
    pub server_time_raw: String,
    pub server_time_display: String,
}

#[derive(Clone, Debug)]
pub struct ViewLinkView {
    pub id: String,
    pub label: String,
    pub href: String,
    pub active: bool,
}

#[derive(Clone, Debug)]
pub struct FilterChoiceView {
    pub value: String,
    pub label: String,
    pub checked: bool,
}

#[derive(Clone, Debug, Default)]
pub struct FilterFormView {
    pub agenda: Vec<FilterChoiceView>,
    pub types: Vec<FilterChoiceView>,
    pub states: Vec<FilterChoiceView>,
    pub sources: Vec<FilterChoiceView>,
    pub tracked: bool,
    pub include_ephemeral: bool,
    pub hide_withdrawn: bool,
    pub hide_not_treated: bool,
    pub hide_unknown: bool,
    pub show_hidden: bool,
    pub has_active_filters: bool,
    pub clear_href: String,
    pub view_id: String,
}

#[derive(Clone, Debug)]
pub struct TrackedRowView {
    pub tdoc_number: String,
    pub title: String,
    pub href: String,
    pub is_provisional: bool,
    pub has_conflict: bool,
}

#[derive(Clone, Debug)]
pub struct MailLinkView {
    pub id: i64,
    pub href: String,
    pub label: String,
    pub from_addr: String,
    pub date_display: String,
}

#[derive(Clone, Debug)]
pub struct NodeRowView {
    pub id: String,
    pub kind: String,
    pub is_draft: bool,
    pub title: String,
    pub agenda_item: String,
    pub topic: String,
    pub tdoc_type: String,
    pub state: String,
    pub source: String,
    pub tracked: bool,
    pub provisional: bool,
    pub hidden: bool,
    pub node_status: String,
    pub has_status: bool,
    pub notes_count: usize,
    pub href: String,
    pub has_href: bool,
}

#[derive(Clone, Debug)]
pub struct EdgeRowView {
    pub id: String,
    pub source: String,
    pub target: String,
    pub source_href: String,
    pub target_href: String,
    pub kind: String,
    pub confidence: String,
    pub verified: bool,
    pub active: bool,
    pub muted: bool,
    pub is_inactive_muted: bool,
    pub source_ref: String,
    pub has_source_ref: bool,
    pub mail_envelope_label: String,
    pub mail_count: usize,
    pub has_mail: bool,
    pub mail_links: Vec<MailLinkView>,
}

#[derive(Clone, Debug)]
pub struct AssertionView {
    pub id: i64,
    pub source: String,
    pub predicate: String,
    pub object_ref: String,
    pub has_object_ref: bool,
    pub object_href: String,
    pub value: String,
    pub confidence: String,
    pub verified: bool,
    pub active: bool,
    pub muted: bool,
    pub source_ref: String,
    pub has_source_ref: bool,
    pub detail_text: String,
    pub has_detail: bool,
}

#[derive(Clone, Debug)]
pub struct ConflictView {
    pub id: i64,
    pub predicate: String,
    pub subject_ref: String,
    pub subject_href: String,
    pub status: String,
    pub resolution: String,
    pub created_raw: String,
    pub created_display: String,
    pub has_created: bool,
    pub resolved_raw: String,
    pub resolved_display: String,
    pub has_resolved: bool,
    pub is_open: bool,
    pub assertions: Vec<AssertionView>,
    pub has_assertions: bool,
}

#[derive(Clone, Debug)]
pub struct NotificationView {
    pub kind: String,
    pub reference: String,
    pub title: String,
    pub title_href: String,
    pub has_title_href: bool,
    pub detail: String,
    pub tdocs: Vec<TdocLinkView>,
    pub agenda_item: String,
    pub created_raw: String,
    pub created_display: String,
    pub has_created: bool,
    pub seen: bool,
    pub has_action_track: bool,
    pub action_ref: String,
}

#[derive(Clone, Debug)]
pub struct TdocLinkView {
    pub tdoc_number: String,
    pub title: String,
    pub href: String,
}

#[derive(Clone, Debug)]
pub struct LogRowView {
    pub id: i64,
    pub action: String,
    pub action_label: String,
    pub target_kind: String,
    pub target_ref: String,
    pub target_href: String,
    pub has_target_link: bool,
    pub has_target_ref: bool,
    pub detail: String,
    pub created_raw: String,
    pub created_display: String,
    pub has_created: bool,
}

#[derive(Clone, Debug)]
pub struct OperationView {
    pub id: i64,
    pub kind: String,
    pub resource: String,
    pub status: String,
    pub error: String,
    pub created_raw: String,
    pub created_display: String,
    pub has_created: bool,
}

#[derive(Clone, Debug)]
pub struct MailRowView {
    pub id: i64,
    pub subject: String,
    pub from_addr: String,
    pub date_raw: String,
    pub date_display: String,
    pub has_date: bool,
    pub agenda_item: String,
    pub meeting_id: String,
    pub selected: bool,
    pub href: String,
}

#[derive(Clone, Debug)]
pub struct MentionView {
    pub tdoc_number: String,
    pub href: String,
    pub scope: String,
    pub confidence: String,
}

#[derive(Clone, Debug, Default)]
pub struct ThreadView {
    pub id: i64,
    pub root_message_id: String,
    pub normalized_subject: String,
}

#[derive(Clone, Debug)]
pub struct MailDetailView {
    pub id: i64,
    pub subject: String,
    pub message_id: String,
    pub date_raw: String,
    pub date_display: String,
    pub has_date: bool,
    pub from_addr: String,
    pub to_addrs: String,
    pub cc_addrs: String,
    pub agenda_item: String,
    pub meeting_id: String,
    pub ingested_raw: String,
    pub ingested_display: String,
    pub has_ingested: bool,
    pub body: String,
    pub has_body: bool,
    pub mentions: Vec<MentionView>,
    pub has_mentions: bool,
    pub has_thread: bool,
    pub thread: ThreadView,
    pub attachments: Vec<String>,
    pub has_attachments: bool,
}

#[derive(Clone, Debug)]
pub struct DiscoveryArtifactView {
    pub id: i64,
    pub title: String,
    pub kind: String,
    pub logical_path: String,
    pub status: String,
    pub download_href: String,
    pub open_href: String,
    pub cached: bool,
}

#[derive(Clone, Debug)]
pub struct DiscoveryView {
    pub kind: String,
    pub reference: String,
    pub title: String,
    pub detail: String,
    pub tdocs: Vec<TdocLinkView>,
    pub agenda_item: String,
    pub confidence: String,
    pub created_raw: String,
    pub created_display: String,
    pub has_created: bool,
    pub action: String,
    pub is_provisional: bool,
    pub is_filename_hint: bool,
    pub is_agenda_mail: bool,
    pub artifacts: Vec<DiscoveryArtifactView>,
    pub has_artifacts: bool,
    pub has_email: bool,
    pub email_id: i64,
    pub email_subject: String,
    pub email_from: String,
    pub email_date_display: String,
    pub email_mail_href: String,
    pub has_assertion_id: bool,
    pub assertion_id: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SharedMailSourceView {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub enabled: bool,
    pub healthy: bool,
    pub has_last_scan_at: bool,
    pub last_scan_at: String,
    pub has_last_success_at: bool,
    pub last_success_at: String,
    pub has_last_error: bool,
    pub last_error: String,
    pub config_revision: i64,
    pub checked: bool,
    pub configured: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SharedMailCursorRowView {
    pub tag: String,
    pub cursor: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SharedMailSettingsView {
    pub client_available: bool,
    pub client_error: String,
    pub has_client_error: bool,
    pub has_sources: bool,
    pub sources: Vec<SharedMailSourceView>,
    pub default_all: bool,
    pub configured_selection_text: String,
    pub selected_sources_text: String,
    pub selection_warnings: Vec<String>,
    pub has_selection_warnings: bool,
    pub has_cursor: bool,
    pub has_cursor_error: bool,
    pub cursor_error: String,
    pub cursor_version: u32,
    pub cursor_mode: String,
    pub cursor_mode_label: String,
    pub cursor_selection_sources: String,
    pub cursor_selected_sources: String,
    pub cursor_fingerprint: String,
    pub last_run_at_raw: String,
    pub last_run_at_display: String,
    pub has_last_run_at: bool,
    pub cursor_rows: Vec<SharedMailCursorRowView>,
    pub has_cursor_rows: bool,
}

#[derive(Clone, Debug)]
pub struct SettingsFormView {
    pub meeting_id: String,
    pub mail_tags: String,
    pub title: String,
    pub timezone: String,
    pub days: String,
    pub hours_start: String,
    pub hours_end: String,
    pub source_kind: String,
    pub source_protocol: String,
    pub source_host: String,
    pub source_port: String,
    pub source_base_path: String,
    pub source_username: String,
    pub source_tls: String,
    pub password_configured: bool,
    pub password_env_configured: bool,
    pub credential_configured: bool,
    pub auto_sync: bool,
    pub meeting_interval_s: i64,
    pub idle_interval_s: i64,
    pub mail_interval_s: i64,
    pub backoff_max_s: i64,
    pub jitter: String,
    pub lazy_drafts: bool,
    pub default_mode: String,
    pub bar_color: String,
    pub excel: String,
    pub finalized: bool,
    pub finalized_at_raw: String,
    pub finalized_at_display: String,
    pub has_finalized_at: bool,
    pub export_path: String,
    pub has_export_path: bool,
}

#[derive(Clone, Debug)]
pub struct LineageViewFormView {
    pub id: String,
    pub label: String,
    pub active: bool,
    pub agenda_csv: String,
    pub type_csv: String,
    pub state_csv: String,
    pub source_csv: String,
    pub tracked: bool,
    pub include_ephemeral: bool,
    pub hide_withdrawn: bool,
    pub hide_not_treated: bool,
    pub hide_unknown: bool,
    pub show_hidden: bool,
    pub filter_summary: String,
}

#[derive(Clone, Debug)]
pub struct ArtifactView {
    pub id: i64,
    pub kind: String,
    pub logical_path: String,
    pub filename: String,
    pub status: String,
    pub is_ephemeral: bool,
    pub cached: bool,
    pub blob_short: String,
    pub remote_size: String,
    pub remote_mtime_raw: String,
    pub remote_mtime_display: String,
    pub has_remote_mtime: bool,
    pub first_seen_raw: String,
    pub first_seen_display: String,
    pub download_href: String,
    pub content_href: String,
    pub open_href: String,
}

#[derive(Clone, Debug)]
pub struct NoteView {
    pub id: i64,
    pub body: String,
    pub byline: String,
    pub created_raw: String,
    pub created_display: String,
    pub has_created: bool,
    pub updated_raw: String,
    pub updated_display: String,
    pub has_updated: bool,
    pub target_kind: String,
    pub target_ref: String,
}

#[derive(Clone, Debug)]
pub struct TimelineView {
    pub kind: String,
    pub occurred_raw: String,
    pub occurred_display: String,
    pub has_occurred: bool,
    pub title: String,
    pub detail: String,
    pub source: String,
    pub has_artifact_link: bool,
    pub artifact_href: String,
    pub has_email_link: bool,
    pub email_href: String,
    pub ephemeral: bool,
}

#[derive(Clone, Debug)]
pub struct TdocDetailView {
    pub tdoc_number: String,
    pub title: String,
    pub topic: String,
    pub decision: String,
    pub state_source: String,
    pub agenda_item: String,
    pub tdoc_type: String,
    pub for_action: String,
    pub source: String,
    pub avail: String,
    pub treated: String,
    pub treated_note: String,
    pub release: String,
    pub wi_code: String,
    pub first_seen_raw: String,
    pub first_seen_display: String,
    pub has_first_seen: bool,
    pub last_seen_raw: String,
    pub last_seen_display: String,
    pub has_last_seen: bool,
    pub is_tracked: bool,
    pub is_provisional: bool,
    pub has_conflict: bool,
    pub node_status: String,
    pub has_status: bool,
    pub is_hidden: bool,
    pub notes_count: usize,
    pub artifact_count: usize,
    pub mention_count: usize,
    pub artifacts: Vec<ArtifactView>,
    pub has_artifacts: bool,
    pub notes: Vec<NoteView>,
    pub has_notes: bool,
    pub emails: Vec<MailLinkView>,
    pub has_emails: bool,
    pub assertions: Vec<AssertionView>,
    pub has_assertions: bool,
    pub merged_from: Vec<TdocLinkView>,
    pub has_merged_from: bool,
    pub conflicts: Vec<ConflictView>,
    pub has_conflicts: bool,
    pub timeline: Vec<TimelineView>,
    pub has_timeline: bool,
}

#[derive(Clone, Debug)]
pub struct DraftDetailView {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub tdoc_number: String,
    pub parent_href: String,
    pub parent_title: String,
    pub agenda_item: String,
    pub logical_path: String,
    pub filename: String,
    pub status: String,
    pub is_ephemeral: bool,
    pub cached: bool,
    pub blob_short: String,
    pub remote_size: String,
    pub remote_mtime_raw: String,
    pub remote_mtime_display: String,
    pub has_remote_mtime: bool,
    pub first_seen_raw: String,
    pub first_seen_display: String,
    pub has_first_seen: bool,
    pub last_seen_raw: String,
    pub last_seen_display: String,
    pub has_last_seen: bool,
    pub node_status: String,
    pub has_status: bool,
    pub is_hidden: bool,
    pub download_href: String,
    pub content_href: String,
    pub open_href: String,
    pub notes: Vec<NoteView>,
    pub has_notes: bool,
}

#[derive(Template)]
#[template(path = "session.html")]
pub struct SessionTemplate {
    pub shell: PageShell,
    pub notice: String,
    pub has_notice: bool,
    pub error: String,
    pub has_error: bool,
    pub meeting_title: String,
    pub meeting_id: String,
    pub meeting_endpoint: String,
    pub meeting_health: String,
    pub has_health_degraded: bool,
    pub health_detail: String,
    pub health_tab: HealthTabView,
    pub server_time_raw: String,
    pub server_time_display: String,
    pub nav_tabs: Vec<NavTabView>,
    pub show_lineage: bool,
    pub show_conflicts: bool,
    pub show_notifications: bool,
    pub show_log: bool,
    pub show_mail: bool,
    pub show_discovery: bool,
    pub show_health: bool,
    pub show_settings: bool,
    pub return_tab: String,
    pub return_tdoc: String,
    pub return_draft: String,
    pub return_mail: String,
    pub return_view: String,
    pub views: Vec<ViewLinkView>,
    pub active_view_id: String,
    pub active_view_label: String,
    pub suggested_view_id: String,
    pub suggested_view_label: String,
    pub filters: FilterFormView,
    pub tracked_tdocs: Vec<TrackedRowView>,
    pub has_tracked_tdocs: bool,
    pub nodes: Vec<NodeRowView>,
    pub edges: Vec<EdgeRowView>,
    pub has_nodes: bool,
    pub has_edges: bool,
    pub node_count: usize,
    pub edge_count: usize,
    pub layout_json: String,
    pub tabs_json: String,
    pub conflicts: Vec<ConflictView>,
    pub has_conflicts: bool,
    pub conflict_status: String,
    pub notifications: Vec<NotificationView>,
    pub has_notifications: bool,
    pub has_unseen_notifications: bool,
    pub unread_count: usize,
    pub log_rows: Vec<LogRowView>,
    pub has_log: bool,
    pub operations: Vec<OperationView>,
    pub has_operations: bool,
    pub mail_q: String,
    pub mail_agenda: String,
    pub mail_tdoc: String,
    pub mail_rows: Vec<MailRowView>,
    pub has_mail_rows: bool,
    pub selected_mail: Option<MailDetailView>,
    pub discovery: Vec<DiscoveryView>,
    pub has_discovery: bool,
    pub settings: SettingsFormView,
    pub shared_mail: SharedMailSettingsView,
    pub lineage_views: Vec<LineageViewFormView>,
    pub has_lineage_views: bool,
    pub agenda_items: Vec<String>,
    pub series_prefix: String,
    pub selected_tdoc: Option<TdocDetailView>,
    pub selected_draft: Option<DraftDetailView>,
    pub has_selection: bool,
}

#[derive(Template)]
#[template(path = "session_detail.html")]
pub struct SessionDetailTemplate {
    pub shell: PageShell,
    pub has_selection: bool,
    pub selected_tdoc: Option<TdocDetailView>,
    pub selected_draft: Option<DraftDetailView>,
    pub return_tab: String,
    pub return_tdoc: String,
    pub return_draft: String,
    pub return_mail: String,
    pub return_view: String,
    pub series_prefix: String,
}

#[derive(Template)]
#[template(path = "session_lineage.html")]
pub struct SessionLineageTemplate {
    pub shell: PageShell,
    pub show_lineage: bool,
    pub active_view_id: String,
    pub filters: FilterFormView,
    pub tracked_tdocs: Vec<TrackedRowView>,
    pub has_tracked_tdocs: bool,
    pub nodes: Vec<NodeRowView>,
    pub edges: Vec<EdgeRowView>,
    pub has_nodes: bool,
    pub has_edges: bool,
    pub node_count: usize,
    pub edge_count: usize,
    pub layout_json: String,
    pub tabs_json: String,
    pub return_tdoc: String,
    pub return_draft: String,
    pub return_mail: String,
    pub return_view: String,
    pub suggested_view_id: String,
    pub suggested_view_label: String,
}

#[derive(Template)]
#[template(path = "session_export.html")]
pub struct SessionExportTemplate {
    pub shell: PageShell,
    pub markdown: String,
    pub download_url: String,
    pub options_summary: String,
}

// ---------------------------------------------------------------------------
// Small encoding, time and form helpers
// ---------------------------------------------------------------------------

fn encode_component(value: &str) -> String {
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

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_pairs(raw: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        if pairs.len() >= MAX_FORM_PAIRS {
            break;
        }
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        pairs.push((decode_component(key), decode_component(value)));
    }
    pairs
}

fn is_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn clean_text(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn clean_notice(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn bounded_error(error: impl std::fmt::Display) -> String {
    clean_notice(&bounded_message(&error.to_string()), MAX_NOTICE_CHARS)
}

fn time_display(raw: &str) -> String {
    if raw.is_empty() {
        return "—".to_owned();
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return parsed
            .with_timezone(&Utc)
            .format("%Y-%m-%d %H:%M")
            .to_string();
    }
    if raw.len() >= 16 && matches!(raw.as_bytes().get(10), Some(b'T' | b' ')) {
        return format!("{} {}", &raw[..10], &raw[11..16]);
    }
    raw.chars().take(32).collect()
}

fn timestamp_fields(raw: Option<&str>) -> (String, String, bool) {
    match raw.filter(|value| !value.is_empty()) {
        Some(value) => (value.to_owned(), time_display(value), true),
        None => (String::new(), "—".to_owned(), false),
    }
}

fn timestamp_fields_required(raw: &str) -> (String, String, bool) {
    if raw.is_empty() {
        (String::new(), "—".to_owned(), false)
    } else {
        (raw.to_owned(), time_display(raw), true)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Lineage,
    Conflicts,
    Notifications,
    Log,
    Mail,
    Discovery,
    Health,
    Settings,
}

impl Tab {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "lineage" => Some(Self::Lineage),
            "conflicts" => Some(Self::Conflicts),
            "notifications" => Some(Self::Notifications),
            "log" => Some(Self::Log),
            "mail" => Some(Self::Mail),
            "discovery" => Some(Self::Discovery),
            "health" => Some(Self::Health),
            "settings" => Some(Self::Settings),
            _ => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Lineage => "lineage",
            Self::Conflicts => "conflicts",
            Self::Notifications => "notifications",
            Self::Log => "log",
            Self::Mail => "mail",
            Self::Discovery => "discovery",
            Self::Health => "health",
            Self::Settings => "settings",
        }
    }
}

fn prefix_path(prefix: &str, path: &str) -> String {
    crate::state::prefix_public_path(prefix, path)
}

fn tab_href(prefix: &str, tab: Tab) -> String {
    let path = match tab {
        Tab::Lineage => "/?tab=lineage",
        Tab::Conflicts => "/?tab=conflicts",
        Tab::Notifications => "/?tab=notifications",
        Tab::Log => "/?tab=log",
        Tab::Mail => "/?tab=mail",
        Tab::Discovery => "/?tab=discovery",
        Tab::Health => "/?tab=health",
        Tab::Settings => "/?tab=settings",
    };
    prefix_path(prefix, path)
}

fn tdoc_href(prefix: &str, tdoc_number: &str) -> String {
    prefix_path(
        prefix,
        &format!("/?tab=lineage&tdoc={}", encode_component(tdoc_number)),
    )
}

fn draft_href(prefix: &str, draft_id: i64) -> String {
    prefix_path(prefix, &format!("/?tab=lineage&draft={draft_id}"))
}

fn mail_href(prefix: &str, mail_id: i64) -> String {
    prefix_path(prefix, &format!("/?tab=mail&mail={mail_id}"))
}

fn conflict_subject_href(prefix: &str, subject: &str) -> String {
    tdoc_href(prefix, subject)
}

// ---------------------------------------------------------------------------
// Query / form models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct UiQuery {
    tab: Tab,
    tab_explicit: bool,
    tdoc: String,
    draft_raw: String,
    draft: Option<i64>,
    mail_raw: String,
    mail: Option<i64>,
    view: String,
    q: String,
    mail_agenda: String,
    mail_tdoc: String,
    conflict_status: String,
    filter_form: bool,
    filter_key_present: bool,
    has_agenda_key: bool,
    has_type_key: bool,
    has_state_key: bool,
    has_source_key: bool,
    agenda_values: Vec<String>,
    type_values: Vec<String>,
    state_values: Vec<String>,
    source_values: Vec<String>,
    tracked: Option<bool>,
    include_ephemeral: Option<bool>,
    hide_withdrawn: Option<bool>,
    hide_not_treated: Option<bool>,
    hide_unknown: Option<bool>,
    show_hidden: Option<bool>,
    notice: String,
    error: String,
}

impl Default for UiQuery {
    fn default() -> Self {
        Self {
            tab: Tab::Lineage,
            tab_explicit: false,
            tdoc: String::new(),
            draft_raw: String::new(),
            draft: None,
            mail_raw: String::new(),
            mail: None,
            view: String::new(),
            q: String::new(),
            mail_agenda: String::new(),
            mail_tdoc: String::new(),
            conflict_status: String::new(),
            filter_form: false,
            filter_key_present: false,
            has_agenda_key: false,
            has_type_key: false,
            has_state_key: false,
            has_source_key: false,
            agenda_values: Vec::new(),
            type_values: Vec::new(),
            state_values: Vec::new(),
            source_values: Vec::new(),
            tracked: None,
            include_ephemeral: None,
            hide_withdrawn: None,
            hide_not_treated: None,
            hide_unknown: None,
            show_hidden: None,
            notice: String::new(),
            error: String::new(),
        }
    }
}

impl UiQuery {
    fn parse(raw: Option<&str>) -> Self {
        let mut query = Self::default();
        let Some(raw) = raw else {
            return query;
        };
        for (key, value) in parse_pairs(raw) {
            match key.as_str() {
                "tab" => {
                    if let Some(tab) = Tab::parse(&value) {
                        query.tab = tab;
                        query.tab_explicit = true;
                    }
                }
                "tdoc" => query.tdoc = clean_text(&value, 128),
                "draft" => {
                    query.draft_raw = clean_text(&value, 32);
                    query.draft = query.draft_raw.parse::<i64>().ok().filter(|id| *id > 0);
                }
                "mail" => {
                    query.mail_raw = clean_text(&value, 32);
                    query.mail = query.mail_raw.parse::<i64>().ok().filter(|id| *id > 0);
                }
                "view" => query.view = clean_text(&value, 64),
                "q" => query.q = clean_text(&value, 256),
                "mail_agenda" => query.mail_agenda = clean_text(&value, 128),
                "mail_tdoc" => query.mail_tdoc = clean_text(&value, 128),
                "status" => query.conflict_status = clean_text(&value, 32),
                "filter" => {
                    query.filter_form = is_truthy(&value);
                    query.filter_key_present = true;
                }
                "agenda" => {
                    query.has_agenda_key = true;
                    query.filter_key_present = true;
                    let trimmed = clean_text(&value, 200);
                    if !trimmed.is_empty() && query.agenda_values.len() < MAX_FILTER_LIST_VALUES {
                        query.agenda_values.push(trimmed);
                    }
                }
                "type" => {
                    query.has_type_key = true;
                    query.filter_key_present = true;
                    let trimmed = clean_text(&value, 200);
                    if !trimmed.is_empty() && query.type_values.len() < MAX_FILTER_LIST_VALUES {
                        query.type_values.push(trimmed);
                    }
                }
                "state" => {
                    query.has_state_key = true;
                    query.filter_key_present = true;
                    let trimmed = clean_text(&value, 200);
                    if !trimmed.is_empty() && query.state_values.len() < MAX_FILTER_LIST_VALUES {
                        query.state_values.push(trimmed);
                    }
                }
                "source" => {
                    query.has_source_key = true;
                    query.filter_key_present = true;
                    let trimmed = clean_text(&value, 200);
                    if !trimmed.is_empty() && query.source_values.len() < MAX_FILTER_LIST_VALUES {
                        query.source_values.push(trimmed);
                    }
                }
                "tracked" => {
                    query.filter_key_present = true;
                    query.tracked = Some(is_truthy(&value));
                }
                "include_ephemeral" => {
                    query.filter_key_present = true;
                    query.include_ephemeral = Some(is_truthy(&value));
                }
                "hide_withdrawn" => {
                    query.filter_key_present = true;
                    query.hide_withdrawn = Some(is_truthy(&value));
                }
                "hide_not_treated" => {
                    query.filter_key_present = true;
                    query.hide_not_treated = Some(is_truthy(&value));
                }
                "hide_unknown" => {
                    query.filter_key_present = true;
                    query.hide_unknown = Some(is_truthy(&value));
                }
                "show_hidden" => {
                    query.filter_key_present = true;
                    query.show_hidden = Some(is_truthy(&value));
                }
                "notice" => query.notice = clean_notice(&value, MAX_NOTICE_CHARS),
                "error" => query.error = clean_notice(&value, MAX_NOTICE_CHARS),
                _ => {}
            }
        }
        if query.mail.is_some() && !query.tab_explicit {
            query.tab = Tab::Mail;
        }
        query
    }
}

#[derive(Debug, Clone, Default)]
struct FormData {
    pairs: Vec<(String, String)>,
}

impl FormData {
    fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self { pairs }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn has(&self, key: &str) -> bool {
        self.pairs.iter().any(|(name, _)| name == key)
    }

    fn all(&self, key: &str) -> Vec<&str> {
        self.pairs
            .iter()
            .filter(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    fn truthy(&self, key: &str) -> bool {
        self.get(key).is_some_and(is_truthy)
    }

    fn trimmed(&self, key: &str) -> Option<String> {
        self.get(key)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }
}

fn form_redirect_target(
    prefix: &str,
    tab: Tab,
    notice: Option<&str>,
    error: Option<&str>,
) -> String {
    let mut target = format!("/?tab={}", tab.as_str());
    if let Some(message) = notice {
        let cleaned = clean_notice(message, MAX_NOTICE_CHARS);
        if !cleaned.is_empty() {
            target.push_str("&notice=");
            target.push_str(&encode_component(&cleaned));
        }
    }
    if let Some(message) = error {
        let cleaned = clean_notice(message, MAX_NOTICE_CHARS);
        if !cleaned.is_empty() {
            target.push_str("&error=");
            target.push_str(&encode_component(&cleaned));
        }
    }
    prefix_path(prefix, &target)
}

#[derive(Debug, Clone)]
struct FormMeta {
    prefix: String,
    tab: Tab,
    tdoc: String,
    draft: String,
    mail: String,
    view: String,
}

impl FormMeta {
    fn from_form(prefix: &str, form: &FormData) -> Self {
        let tab = form
            .get("return_tab")
            .and_then(Tab::parse)
            .unwrap_or(Tab::Lineage);
        let tdoc = form
            .get("return_tdoc")
            .map(|value| clean_text(value, 128))
            .unwrap_or_default();
        let draft = form
            .get("return_draft")
            .map(|value| clean_text(value, 32))
            .filter(|value| value.parse::<i64>().is_ok_and(|id| id > 0))
            .unwrap_or_default();
        let mail = form
            .get("return_mail")
            .map(|value| clean_text(value, 32))
            .filter(|value| value.parse::<i64>().is_ok_and(|id| id > 0))
            .unwrap_or_default();
        let view = form
            .get("return_view")
            .map(|value| clean_text(value, 64))
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 64
                    && value.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
                    })
            })
            .unwrap_or_default();
        Self {
            prefix: prefix.to_owned(),
            tab,
            tdoc,
            draft,
            mail,
            view,
        }
    }

    fn redirect(&self, notice: Option<&str>, error: Option<&str>) -> Response {
        let mut path = form_redirect_target(&self.prefix, self.tab, notice, error);
        if !self.tdoc.is_empty() {
            path.push_str("&tdoc=");
            path.push_str(&encode_component(&self.tdoc));
        }
        if !self.draft.is_empty() {
            path.push_str("&draft=");
            path.push_str(&self.draft);
        }
        if !self.mail.is_empty() {
            path.push_str("&mail=");
            path.push_str(&self.mail);
        }
        if !self.view.is_empty() {
            path.push_str("&view=");
            path.push_str(&encode_component(&self.view));
        }
        let fallback = prefix_path(&self.prefix, "/?tab=lineage");
        let location = HeaderValue::from_str(&path).unwrap_or_else(|_| {
            HeaderValue::from_str(&fallback).unwrap_or_else(|_| HeaderValue::from_static("/"))
        });
        (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
    }
}

fn form_meta_settings(prefix: &str, form: &FormData) -> FormMeta {
    let mut meta = FormMeta::from_form(prefix, form);
    if form.get("return_tab").and_then(Tab::parse).is_none() {
        meta.tab = Tab::Settings;
    }
    meta
}

fn plain_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        clean_notice(message, MAX_NOTICE_CHARS),
    )
        .into_response()
}

fn forbidden_csrf_response(prefix: &str) -> Response {
    let home = prefix_path(prefix, "/");
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Forbidden</title></head>\
         <body><main><h1>Forbidden</h1><p role=\"alert\">Invalid or missing CSRF token.</p>\
         <p><a href=\"{home}\">Back to session</a></p></main></body></html>"
    );
    (StatusCode::FORBIDDEN, Html(body)).into_response()
}

fn verify_csrf_form(
    state: &AppState,
    headers: &HeaderMap,
    form: &FormData,
) -> Result<(), Response> {
    if auth::verify_csrf(state, headers, form.get("_csrf")) {
        Ok(())
    } else {
        Err(forbidden_csrf_response(state.public_prefix()))
    }
}

async fn read_body_bytes(
    body: Result<Bytes, BytesRejection>,
    limit: usize,
) -> Result<Bytes, Response> {
    match body {
        Ok(bytes) if bytes.len() > limit => Err(plain_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("request body exceeds {limit} bytes"),
        )),
        Ok(bytes) => Ok(bytes),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            Err(plain_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("request body exceeds {limit} bytes"),
            ))
        }
        Err(_) => Err(plain_response(
            StatusCode::BAD_REQUEST,
            "failed to read request body",
        )),
    }
}

async fn read_form(body: Result<Bytes, BytesRejection>) -> Result<FormData, Response> {
    let bytes = read_body_bytes(body, MAX_FORM_BYTES).await?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(FormData::from_pairs(parse_pairs(&text)))
}

async fn blocking_ui<F>(work: F) -> Response
where
    F: FnOnce() -> Result<Response, Response> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(response)) => response,
        Ok(Err(response)) => response,
        Err(error) => plain_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("session task failed: {error}"),
        ),
    }
}

fn parse_path_id_string(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok().filter(|id| *id > 0)
}

fn original_next_path(uri: &axum::http::Uri) -> String {
    uri.path_and_query()
        .map(|value| value.as_str().to_owned())
        .filter(|value| value.starts_with('/'))
        .unwrap_or_else(|| "/".to_owned())
}

// ---------------------------------------------------------------------------
// View-model conversion helpers
// ---------------------------------------------------------------------------

fn mail_link_view(prefix: &str, mail: &MailSummary) -> MailLinkView {
    let date_raw = mail
        .date_utc
        .clone()
        .unwrap_or_else(|| mail.ingested_at.clone());
    MailLinkView {
        id: mail.id,
        href: mail_href(prefix, mail.id),
        label: mail
            .subject
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "(no subject)".to_owned()),
        from_addr: mail
            .from_addr
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown sender".to_owned()),
        date_display: time_display(&date_raw),
    }
}

fn artifact_view(prefix: &str, artifact: &ArtifactSummary) -> ArtifactView {
    let (remote_mtime_raw, remote_mtime_display, has_remote_mtime) =
        timestamp_fields(artifact.remote_mtime.as_deref());
    let (first_seen_raw, first_seen_display, _) =
        timestamp_fields_required(&artifact.first_seen_at);
    ArtifactView {
        id: artifact.id,
        kind: artifact.kind.clone(),
        logical_path: artifact.logical_path.clone(),
        filename: artifact.filename.clone(),
        status: artifact.status.clone(),
        is_ephemeral: artifact.is_ephemeral,
        cached: artifact.blob_hash.is_some(),
        blob_short: artifact
            .blob_hash
            .as_deref()
            .map(|hash| hash.chars().take(12).collect())
            .unwrap_or_default(),
        remote_size: artifact
            .remote_size
            .map(|size| format!("{size} B"))
            .unwrap_or_else(|| "—".to_owned()),
        remote_mtime_raw,
        remote_mtime_display,
        has_remote_mtime,
        first_seen_raw,
        first_seen_display,
        download_href: prefix_path(prefix, &format!("/api/artifacts/{}", artifact.id)),
        content_href: prefix_path(
            prefix,
            &format!("/api/v1/artifacts/{}/content", artifact.id),
        ),
        open_href: prefix_path(prefix, &format!("/api/artifacts/{}/open", artifact.id)),
    }
}

fn note_view(note: &NoteSummary) -> NoteView {
    let (created_raw, created_display, has_created) = timestamp_fields_required(&note.created_at);
    let (updated_raw, updated_display, has_updated) = timestamp_fields_required(&note.updated_at);
    NoteView {
        id: note.id,
        body: note.body.clone(),
        byline: note
            .author
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| note.source.clone()),
        created_raw,
        created_display,
        has_created,
        updated_raw,
        updated_display,
        has_updated,
        target_kind: note.target_kind.clone(),
        target_ref: note.target_ref.clone(),
    }
}

fn value_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn detail_text(value: Option<&Value>) -> String {
    let text = value_text(value);
    clean_text(&text, 500)
}

fn assertion_view_from_summary(
    prefix: &str,
    assertion: &glue_meetings::repository::tdocs::AssertionSummary,
) -> AssertionView {
    let object_ref = assertion.object_ref.clone().unwrap_or_default();
    let has_object_ref = !object_ref.is_empty();
    AssertionView {
        id: assertion.id,
        source: assertion.source.clone(),
        predicate: assertion.predicate.clone(),
        object_href: if has_object_ref {
            tdoc_href(prefix, &object_ref)
        } else {
            String::new()
        },
        object_ref,
        has_object_ref,
        value: assertion.value.clone().unwrap_or_default(),
        confidence: format!("{:.0}%", assertion.confidence * 100.0),
        verified: assertion.verified,
        active: assertion.active,
        muted: assertion.muted,
        source_ref: String::new(),
        has_source_ref: false,
        detail_text: detail_text(assertion.detail.as_ref()),
        has_detail: assertion.detail.is_some(),
    }
}

fn assertion_view_from_assertion(
    prefix: &str,
    assertion: &glue_meetings::repository::assertions::Assertion,
) -> AssertionView {
    let object_ref = assertion.object_ref.clone().unwrap_or_default();
    let has_object_ref = !object_ref.is_empty();
    let detail = detail_text(assertion.detail.as_ref());
    AssertionView {
        id: assertion.id,
        source: assertion.source.clone(),
        predicate: assertion.predicate.clone(),
        object_href: if has_object_ref {
            tdoc_href(prefix, &object_ref)
        } else {
            String::new()
        },
        object_ref,
        has_object_ref,
        value: assertion.value.clone().unwrap_or_default(),
        confidence: format!("{:.0}%", assertion.confidence * 100.0),
        verified: assertion.verified,
        active: assertion.active,
        muted: assertion.muted,
        source_ref: assertion.source_ref.clone().unwrap_or_default(),
        has_source_ref: assertion.source_ref.is_some(),
        has_detail: !detail.is_empty(),
        detail_text: detail,
    }
}

fn conflict_view(prefix: &str, conflict: &Conflict) -> ConflictView {
    let (created_raw, created_display, has_created) =
        timestamp_fields_required(&conflict.created_at);
    let (resolved_raw, resolved_display, has_resolved) =
        timestamp_fields(conflict.resolved_at.as_deref());
    let assertions: Vec<AssertionView> = conflict
        .assertions
        .iter()
        .map(|assertion| assertion_view_from_assertion(prefix, assertion))
        .collect();
    ConflictView {
        id: conflict.id,
        predicate: conflict.predicate.clone(),
        subject_ref: conflict.subject_ref.clone(),
        subject_href: conflict_subject_href(prefix, &conflict.subject_ref),
        status: conflict.status.clone(),
        resolution: conflict.resolution.clone().unwrap_or_default(),
        created_raw,
        created_display,
        has_created,
        resolved_raw,
        resolved_display,
        has_resolved,
        is_open: conflict.status == "open",
        has_assertions: !assertions.is_empty(),
        assertions,
    }
}

fn tdoc_link(prefix: &str, tdoc_number: &str, title: Option<&str>) -> TdocLinkView {
    TdocLinkView {
        tdoc_number: tdoc_number.to_owned(),
        title: title.unwrap_or("").to_owned(),
        href: tdoc_href(prefix, tdoc_number),
    }
}

fn timeline_view(prefix: &str, event: &TimelineEvent) -> TimelineView {
    let (occurred_raw, occurred_display, has_occurred) =
        timestamp_fields(event.occurred_at.as_deref());
    let has_artifact_link = event.artifact_id.is_some();

    TimelineView {
        kind: event.kind.clone(),
        occurred_raw,
        occurred_display,
        has_occurred,
        title: event.title.clone().unwrap_or_default(),
        detail: event.detail.clone().unwrap_or_default(),
        source: event.source.clone().unwrap_or_default(),
        has_artifact_link,
        artifact_href: event
            .artifact_id
            .map(|id| prefix_path(prefix, &format!("/api/artifacts/{id}")))
            .unwrap_or_default(),
        has_email_link: event.email_id.is_some(),
        email_href: event
            .email_id
            .map(|id| mail_href(prefix, id))
            .unwrap_or_default(),
        ephemeral: event.ephemeral,
    }
}

fn extract_mail_attachments(inference: Option<&Value>) -> Vec<String> {
    let Some(value) = inference else {
        return Vec::new();
    };
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    let Some(items) = object.get("attachments").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for item in items.iter().take(50) {
        let text = match item {
            Value::String(name) => clean_text(name, 200),
            Value::Object(fields) => {
                let name = fields
                    .get("filename")
                    .or_else(|| fields.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("attachment");
                let size = fields
                    .get("size")
                    .and_then(Value::as_u64)
                    .map(|size| format!(" ({size} B)"))
                    .unwrap_or_default();
                format!("{}{}", clean_text(name, 200), size)
            }
            other => clean_text(&value_text(Some(other)), 200),
        };
        if !text.is_empty() {
            result.push(text);
        }
    }
    result
}

fn settings_form_view(
    view: &SettingsView,
    excel_path: &str,
    runtime: &SessionRuntime,
) -> SettingsFormView {
    let status = runtime.status();
    let (finalized_at_raw, finalized_at_display, has_finalized_at) =
        timestamp_fields(status.finalized_at.as_deref());
    let source = &view.source;
    SettingsFormView {
        meeting_id: view.meeting_id.clone(),
        mail_tags: view.meeting_tags.join(", "),
        title: view.title.clone(),
        timezone: view.timezone.clone(),
        days: view.days.join(", "),
        hours_start: view.hours.start.clone(),
        hours_end: view.hours.end.clone(),
        source_kind: source.kind.clone(),
        source_protocol: source.protocol.clone(),
        source_host: source.host.clone(),
        source_port: source.port.map(|port| port.to_string()).unwrap_or_default(),
        source_base_path: source.base_path.clone(),
        source_username: source.username.clone().unwrap_or_default(),
        source_tls: source.tls.clone(),
        password_configured: source.password_configured,
        password_env_configured: source.password_env_configured,
        credential_configured: source.credential_configured,
        auto_sync: view.poll.auto_sync,
        meeting_interval_s: view.poll.meeting_interval_s,
        idle_interval_s: view.poll.idle_interval_s,
        mail_interval_s: view.poll.mail_interval_s,
        backoff_max_s: view.poll.backoff_max_s,
        jitter: view.poll.jitter.to_string(),
        lazy_drafts: view.sync.lazy_drafts,
        default_mode: view.ui.default_mode.clone(),
        bar_color: view.ui.bar_color.clone(),
        excel: excel_path.to_owned(),
        finalized: status.finalized,
        finalized_at_raw,
        finalized_at_display,
        has_finalized_at,
        export_path: status.export_path.clone().unwrap_or_default(),
        has_export_path: status.export_path.is_some(),
    }
}

fn shared_mail_source_view(
    source: &MailSource,
    selection: &[String],
    default_all: bool,
) -> SharedMailSourceView {
    let configured = selection.iter().any(|name| name == &source.name);
    let checked = if default_all {
        source.enabled
    } else {
        configured
    };
    let (last_scan_raw, last_scan_display, has_last_scan_at) =
        timestamp_fields(source.last_scan_at.as_deref());
    let (last_success_raw, last_success_display, has_last_success_at) =
        timestamp_fields(source.last_success_at.as_deref());
    let (last_error, has_last_error) = match source.last_error.as_deref() {
        Some(value) if !value.trim().is_empty() => (clean_text(&bounded_error(value), 500), true),
        _ => (String::new(), false),
    };
    SharedMailSourceView {
        name: source.name.clone(),
        kind: source.kind.as_str().to_owned(),
        path: source.path.clone(),
        enabled: source.enabled,
        healthy: source.is_healthy(),
        has_last_scan_at,
        last_scan_at: if has_last_scan_at {
            last_scan_display
        } else {
            last_scan_raw
        },
        has_last_success_at,
        last_success_at: if has_last_success_at {
            last_success_display
        } else {
            last_success_raw
        },
        has_last_error,
        last_error,
        config_revision: source.config_revision,
        checked,
        configured,
    }
}

fn cursor_mode_text(mode: TagMatchMode) -> (&'static str, &'static str) {
    match mode {
        TagMatchMode::FirstDetected => (
            "first_detected",
            "first detected subject tag only (legacy compatibility); all detected tags are indexed centrally",
        ),
        TagMatchMode::AnyDetected => (
            "any_detected",
            "any detected subject tag may match accepted meeting tags",
        ),
    }
}

fn shared_mail_settings_view(
    runtime: &SessionRuntime,
    config: &MeetingConfig,
) -> SharedMailSettingsView {
    let selection = config.mail_sources.clone();
    let default_all = selection.is_empty();
    let mut view = SharedMailSettingsView {
        default_all,
        configured_selection_text: if default_all {
            "All enabled global sources (default)".to_owned()
        } else {
            selection.join(", ")
        },
        ..SharedMailSettingsView::default()
    };
    let mut warnings: Vec<String> = Vec::new();
    let mut sources: Vec<MailSource> = Vec::new();
    match runtime.central_mail_client() {
        None => {
            view.client_available = false;
            view.client_error =
                "Central shared mail is not configured for this session; global sources and backfill are unavailable."
                    .to_owned();
            view.has_client_error = true;
            view.selected_sources_text = view.configured_selection_text.clone();
        }
        Some(client) => match client.list_sources() {
            Ok(mut list) => {
                list.sort_by(|left, right| left.name.cmp(&right.name));
                view.client_available = true;
                sources = list;
            }
            Err(error) => {
                view.client_available = false;
                view.client_error = format!(
                    "Central shared mail is unavailable: {}",
                    bounded_error(error)
                );
                view.has_client_error = true;
                view.selected_sources_text = view.configured_selection_text.clone();
            }
        },
    }
    if view.client_available {
        for name in &selection {
            match sources.iter().find(|source| source.name == *name) {
                None => warnings.push(format!(
                    "Configured source {name:?} is not defined by the supervisor; it will not be consumed until the operator adds it."
                )),
                Some(source) if !source.enabled => warnings.push(format!(
                    "Configured source {name:?} is disabled at the supervisor; the session cannot consume it until the operator enables it."
                )),
                Some(_) => {}
            }
        }
        let effective = effective_mail_source_names(&selection, &sources);
        view.selected_sources_text = if effective.is_empty() {
            "(no enabled sources)".to_owned()
        } else {
            effective.join(", ")
        };
    }
    view.sources = sources
        .iter()
        .map(|source| shared_mail_source_view(source, &selection, default_all))
        .collect();
    view.has_sources = !view.sources.is_empty();
    view.has_selection_warnings = !warnings.is_empty();
    view.selection_warnings = warnings;

    match load_central_mail_state(runtime.folder()) {
        Ok(Some(state)) => {
            let (mode_text, mode_label) = cursor_mode_text(state.mode);
            let (last_run_raw, last_run_display, has_last_run_at) =
                timestamp_fields(state.last_run_at.as_deref());
            view.has_cursor = true;
            view.cursor_version = state.version;
            view.cursor_mode = mode_text.to_owned();
            view.cursor_mode_label = mode_label.to_owned();
            view.cursor_selection_sources = if state.explicit_selection {
                if state.selection_sources.is_empty() {
                    "(explicit empty selection)".to_owned()
                } else {
                    state.selection_sources.join(", ")
                }
            } else {
                "All enabled global sources (default)".to_owned()
            };
            view.cursor_selected_sources = if state.selected_sources.is_empty() {
                "(none)".to_owned()
            } else {
                state.selected_sources.join(", ")
            };
            view.cursor_fingerprint = state.fingerprint;
            view.last_run_at_raw = last_run_raw;
            view.last_run_at_display = last_run_display;
            view.has_last_run_at = has_last_run_at;
            view.cursor_rows = state
                .cursors
                .iter()
                .map(|(tag, cursor)| SharedMailCursorRowView {
                    tag: tag.clone(),
                    cursor: *cursor,
                })
                .collect();
            view.has_cursor_rows = !view.cursor_rows.is_empty();
        }
        Ok(None) => {}
        Err(error) => {
            view.has_cursor_error = true;
            view.cursor_error = format!(
                "Stored central-mail cursor state is unreadable: {}",
                bounded_error(error)
            );
        }
    }
    view
}

fn filter_summary(filters: &LineageFilters) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !filters.agenda.is_empty() {
        parts.push(format!("agenda={}", filters.agenda.join(" | ")));
    }
    if !filters.r#type.is_empty() {
        parts.push(format!("type={}", filters.r#type.join(" | ")));
    }
    if !filters.state.is_empty() {
        parts.push(format!("state={}", filters.state.join(" | ")));
    }
    if !filters.source.is_empty() {
        parts.push(format!("source={}", filters.source.join(" | ")));
    }
    if filters.tracked {
        parts.push("tracked".to_owned());
    }
    if !filters.include_ephemeral {
        parts.push("drafts hidden".to_owned());
    }
    if filters.hide_withdrawn {
        parts.push("hide withdrawn".to_owned());
    }
    if filters.hide_not_treated {
        parts.push("hide not treated".to_owned());
    }
    if filters.hide_unknown {
        parts.push("hide unknown".to_owned());
    }
    if filters.show_hidden {
        parts.push("show hidden".to_owned());
    }
    if parts.is_empty() {
        "No filters".to_owned()
    } else {
        parts.join("; ")
    }
}

fn lineage_view_form_views(
    views: &[LineageView],
    active_id: Option<&str>,
) -> Vec<LineageViewFormView> {
    views
        .iter()
        .map(|view| {
            let filters = LineageFilters::from(&view.filters);
            LineageViewFormView {
                id: view.id.clone(),
                label: view.label.clone(),
                active: active_id == Some(view.id.as_str()),
                agenda_csv: filters.agenda.join(", "),
                type_csv: filters.r#type.join(", "),
                state_csv: filters.state.join(", "),
                source_csv: filters.source.join(", "),
                tracked: filters.tracked,
                include_ephemeral: filters.include_ephemeral,
                hide_withdrawn: filters.hide_withdrawn,
                hide_not_treated: filters.hide_not_treated,
                hide_unknown: filters.hide_unknown,
                show_hidden: filters.show_hidden,
                filter_summary: filter_summary(&filters),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Page builder
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct EffectiveView {
    id: String,
    label: String,
    filters: LineageFilters,
}

fn effective_views(config: &MeetingConfig, requested: &str) -> (Vec<EffectiveView>, String) {
    let mut views: Vec<EffectiveView> = config
        .ui
        .lineage_views
        .iter()
        .map(|view| EffectiveView {
            id: view.id.clone(),
            label: view.label.clone(),
            filters: LineageFilters::from(&view.filters),
        })
        .collect();
    if views.is_empty() {
        views.push(EffectiveView {
            id: "lineage-1".to_owned(),
            label: "Lineage".to_owned(),
            filters: LineageFilters::default(),
        });
    }
    let candidate = if !requested.is_empty() {
        Some(requested)
    } else {
        config.ui.active_lineage_view.as_deref()
    };
    let active_id = candidate
        .and_then(|id| {
            views
                .iter()
                .find(|view| view.id == id)
                .map(|view| view.id.clone())
        })
        .unwrap_or_else(|| views[0].id.clone());
    (views, active_id)
}

struct SelectionViews {
    selected_tdoc: Option<TdocDetailView>,
    selected_draft: Option<DraftDetailView>,
    selected_tdoc_number: String,
    selected_draft_id: String,
}

fn build_selection_views(
    prefix: &str,
    connection: &rusqlite::Connection,
    query: &UiQuery,
    error_messages: &mut Vec<String>,
) -> SelectionViews {
    let mut views = SelectionViews {
        selected_tdoc: None,
        selected_draft: None,
        selected_tdoc_number: String::new(),
        selected_draft_id: String::new(),
    };
    if !query.tdoc.is_empty() {
        match find_tdoc(connection, &query.tdoc) {
            Ok(Some(detail)) => {
                let timeline_events =
                    timeline(connection, &detail.summary.tdoc_number).unwrap_or_default();
                let related_conflicts = list_conflicts(connection, None)
                    .unwrap_or_default()
                    .iter()
                    .filter(|conflict| conflict.subject_ref == detail.summary.tdoc_number)
                    .map(|conflict| conflict_view(prefix, conflict))
                    .collect();
                views.selected_tdoc_number = detail.summary.tdoc_number.clone();
                views.selected_tdoc = Some(tdoc_detail_view(
                    prefix,
                    &detail,
                    related_conflicts,
                    timeline_events,
                ));
            }
            Ok(None) => error_messages.push(format!("TDoc not found: {}", query.tdoc)),
            Err(error) => error_messages.push(bounded_error(error)),
        }
    } else if !query.draft_raw.is_empty() {
        match query.draft {
            Some(draft_id) => match find_draft(connection, draft_id) {
                Ok(Some(draft)) => {
                    views.selected_draft_id = draft_id.to_string();
                    views.selected_draft = Some(draft_detail_view(prefix, &draft));
                }
                Ok(None) => error_messages.push(format!("Draft not found: {draft_id}")),
                Err(error) => error_messages.push(bounded_error(error)),
            },
            None => error_messages.push("Invalid draft id".to_owned()),
        }
    }
    views
}

fn suggested_view_identity(views: &[EffectiveView]) -> (String, String) {
    let mut number = 1usize;
    while views
        .iter()
        .any(|view| view.id == format!("lineage-{number}"))
    {
        number += 1;
    }
    let id = format!("lineage-{number}");
    let mut suffix = number;
    let mut label = if number == 1 {
        "Lineage".to_owned()
    } else {
        format!("Lineage {number}")
    };
    while views.iter().any(|view| view.label == label) {
        suffix += 1;
        label = format!("Lineage {suffix}");
    }
    (id, label)
}

fn resolve_filters(query: &UiQuery, base: &LineageFilters) -> LineageFilters {
    if query.filter_form {
        LineageFilters {
            agenda: query.agenda_values.clone(),
            r#type: query.type_values.clone(),
            state: query.state_values.clone(),
            source: query.source_values.clone(),
            tracked: query.tracked.unwrap_or(false),
            include_ephemeral: query.include_ephemeral.unwrap_or(false),
            hide_withdrawn: query.hide_withdrawn.unwrap_or(false),
            hide_not_treated: query.hide_not_treated.unwrap_or(false),
            hide_unknown: query.hide_unknown.unwrap_or(false),
            show_hidden: query.show_hidden.unwrap_or(false),
        }
    } else if query.filter_key_present {
        let mut filters = base.clone();
        if query.has_agenda_key {
            filters.agenda = query.agenda_values.clone();
        }
        if query.has_type_key {
            filters.r#type = query.type_values.clone();
        }
        if query.has_state_key {
            filters.state = query.state_values.clone();
        }
        if query.has_source_key {
            filters.source = query.source_values.clone();
        }
        if let Some(value) = query.tracked {
            filters.tracked = value;
        }
        if let Some(value) = query.include_ephemeral {
            filters.include_ephemeral = value;
        }
        if let Some(value) = query.hide_withdrawn {
            filters.hide_withdrawn = value;
        }
        if let Some(value) = query.hide_not_treated {
            filters.hide_not_treated = value;
        }
        if let Some(value) = query.hide_unknown {
            filters.hide_unknown = value;
        }
        if let Some(value) = query.show_hidden {
            filters.show_hidden = value;
        }
        filters
    } else {
        base.clone()
    }
}

fn lineage_filters_input(filters: &LineageFilters) -> LineageFiltersInput {
    LineageFiltersInput {
        agenda: Some(FilterValues::Many(filters.agenda.clone())),
        r#type: Some(FilterValues::Many(filters.r#type.clone())),
        state: Some(FilterValues::Many(filters.state.clone())),
        source: Some(FilterValues::Many(filters.source.clone())),
        tracked: Some(filters.tracked),
        include_ephemeral: Some(filters.include_ephemeral),
        hide_withdrawn: Some(filters.hide_withdrawn),
        hide_not_treated: Some(filters.hide_not_treated),
        hide_unknown: Some(filters.hide_unknown),
        show_hidden: Some(filters.show_hidden),
    }
}

fn filter_choices(options: &[FilterOption], selected: &[String]) -> Vec<FilterChoiceView> {
    let mut choices: Vec<FilterChoiceView> = options
        .iter()
        .map(|option| FilterChoiceView {
            value: option.value.clone(),
            label: option.label.clone(),
            checked: selected
                .iter()
                .any(|value| value == &option.value || value.eq_ignore_ascii_case(&option.value)),
        })
        .collect();
    for value in selected {
        if value.is_empty() {
            continue;
        }
        if !choices
            .iter()
            .any(|choice| choice.value == *value || choice.value.eq_ignore_ascii_case(value))
        {
            choices.push(FilterChoiceView {
                value: value.clone(),
                label: value.clone(),
                checked: true,
            });
        }
    }
    choices
}

fn node_row_view(prefix: &str, positioned: &PositionedNode) -> NodeRowView {
    let node = &positioned.node;
    let is_draft = node.node_kind == "draft";
    let href = if is_draft {
        node.artifact_id
            .map(|id| draft_href(prefix, id))
            .unwrap_or_default()
    } else {
        tdoc_href(prefix, &node.tdoc_number)
    };
    let has_href = !href.is_empty();
    NodeRowView {
        id: positioned.id.clone(),
        kind: node.node_kind.clone(),
        is_draft,
        title: node.title.clone().unwrap_or_default(),
        agenda_item: node.agenda_item.clone().unwrap_or_default(),
        topic: node.topic.clone().unwrap_or_default(),
        tdoc_type: node.tdoc_type.clone().unwrap_or_default(),
        state: node.decision.clone().unwrap_or_default(),
        source: node.source.clone().unwrap_or_default(),
        tracked: node.is_tracked,
        provisional: node.is_provisional,
        hidden: node.is_hidden,
        node_status: node.node_status.clone().unwrap_or_default(),
        has_status: node
            .node_status
            .as_deref()
            .is_some_and(|status| !status.is_empty()),
        notes_count: node.notes_count,
        href,
        has_href,
    }
}

fn edge_row_view(
    prefix: &str,
    edge: &glue_meetings::lineage::layout::PositionedEdge,
    hrefs: &HashMap<&str, String>,
) -> EdgeRowView {
    let source_href = hrefs
        .get(edge.source.as_str())
        .cloned()
        .unwrap_or_else(|| tdoc_href(prefix, &edge.source));
    let target_href = hrefs
        .get(edge.target.as_str())
        .cloned()
        .unwrap_or_else(|| tdoc_href(prefix, &edge.target));
    let mail_links: Vec<MailLinkView> = edge
        .emails
        .iter()
        .map(|mail| mail_link_view(prefix, mail))
        .collect();
    let mail_count = mail_links.len();
    let mail_envelope_label = edge
        .mail_marker
        .as_ref()
        .map(|marker| marker.label.clone())
        .unwrap_or_default();
    EdgeRowView {
        id: edge.id.clone(),
        source: edge.source.clone(),
        target: edge.target.clone(),
        source_href,
        target_href,
        kind: edge.kind.clone(),
        confidence: format!("{:.2}", edge.confidence),
        verified: edge.verified,
        active: edge.active,
        muted: edge.muted,
        is_inactive_muted: !edge.active || edge.muted,
        source_ref: edge.source_ref.clone().unwrap_or_default(),
        has_source_ref: edge
            .source_ref
            .as_deref()
            .is_some_and(|value| !value.is_empty()),
        mail_envelope_label,
        mail_count,
        has_mail: mail_count > 0,
        mail_links,
    }
}

fn tdoc_detail_view(
    prefix: &str,
    detail: &TdocDetail,
    conflicts: Vec<ConflictView>,
    timeline_events: Vec<TimelineEvent>,
) -> TdocDetailView {
    let summary = &detail.summary;
    let (first_seen_raw, first_seen_display, has_first_seen) =
        timestamp_fields_required(&summary.first_seen_at);
    let (last_seen_raw, last_seen_display, has_last_seen) =
        timestamp_fields_required(&summary.last_seen_at);
    let artifacts: Vec<ArtifactView> = detail
        .artifacts
        .iter()
        .map(|artifact| artifact_view(prefix, artifact))
        .collect();
    let notes: Vec<NoteView> = detail.notes.iter().map(note_view).collect();
    let emails: Vec<MailLinkView> = detail
        .emails
        .iter()
        .map(|mail| mail_link_view(prefix, mail))
        .collect();
    let assertions: Vec<AssertionView> = detail
        .assertions
        .iter()
        .map(|assertion| assertion_view_from_summary(prefix, assertion))
        .collect();
    let merged_from: Vec<TdocLinkView> = detail
        .merged_from
        .iter()
        .map(|source| tdoc_link(prefix, &source.tdoc_number, source.title.as_deref()))
        .collect();
    let timeline: Vec<TimelineView> = timeline_events
        .iter()
        .map(|event| timeline_view(prefix, event))
        .collect();
    let has_artifacts = !artifacts.is_empty();
    let has_notes = !notes.is_empty();
    let has_emails = !emails.is_empty();
    let has_assertions = !assertions.is_empty();
    let has_merged_from = !merged_from.is_empty();
    let has_conflicts = !conflicts.is_empty();
    let has_timeline = !timeline.is_empty();
    let node_status = detail.node_status.clone().unwrap_or_default();
    let has_status = !node_status.is_empty();
    TdocDetailView {
        tdoc_number: summary.tdoc_number.clone(),
        title: summary.title.clone().unwrap_or_default(),
        topic: summary.topic.clone().unwrap_or_default(),
        decision: summary.decision.clone().unwrap_or_default(),
        state_source: summary.state_source.clone().unwrap_or_default(),
        agenda_item: summary.agenda_item.clone().unwrap_or_default(),
        tdoc_type: summary.tdoc_type.clone().unwrap_or_default(),
        for_action: summary.for_action.clone().unwrap_or_default(),
        source: summary.source.clone().unwrap_or_default(),
        avail: match summary.avail {
            Some(true) => "Yes".to_owned(),
            Some(false) => "No".to_owned(),
            None => "—".to_owned(),
        },
        treated: match summary.treated {
            Some(true) => "Yes".to_owned(),
            Some(false) => "No".to_owned(),
            None => "—".to_owned(),
        },
        treated_note: summary.treated_note.clone().unwrap_or_default(),
        release: summary.release.clone().unwrap_or_default(),
        wi_code: summary.wi_code.clone().unwrap_or_default(),
        first_seen_raw,
        first_seen_display,
        has_first_seen,
        last_seen_raw,
        last_seen_display,
        has_last_seen,
        is_tracked: summary.is_tracked,
        is_provisional: summary.is_provisional,
        has_conflict: summary.has_conflict,
        node_status,
        has_status,
        is_hidden: detail.is_hidden,
        notes_count: summary.notes_count,
        artifact_count: summary.artifact_count,
        mention_count: summary.mention_count,
        artifacts,
        has_artifacts,
        notes,
        has_notes,
        emails,
        has_emails,
        assertions,
        has_assertions,
        merged_from,
        has_merged_from,
        conflicts,
        has_conflicts,
        timeline,
        has_timeline,
    }
}

fn draft_detail_view(prefix: &str, draft: &DraftDetail) -> DraftDetailView {
    let (remote_mtime_raw, remote_mtime_display, has_remote_mtime) =
        timestamp_fields(draft.remote_mtime.as_deref());
    let (first_seen_raw, first_seen_display, has_first_seen) =
        timestamp_fields_required(&draft.first_seen_at);
    let (last_seen_raw, last_seen_display, has_last_seen) =
        timestamp_fields_required(&draft.last_seen_at);
    let notes: Vec<NoteView> = draft.notes.iter().map(note_view).collect();
    let has_notes = !notes.is_empty();
    let node_status = draft.node_status.clone().unwrap_or_default();
    let has_status = !node_status.is_empty();
    DraftDetailView {
        id: draft.id,
        kind: draft.kind.clone(),
        title: draft.title.clone(),
        tdoc_number: draft.tdoc_number.clone(),
        parent_href: tdoc_href(prefix, &draft.tdoc_number),
        parent_title: draft.parent_title.clone().unwrap_or_default(),
        agenda_item: draft.agenda_item.clone().unwrap_or_default(),
        logical_path: draft.logical_path.clone(),
        filename: draft.filename.clone(),
        status: draft.status.clone(),
        is_ephemeral: draft.is_ephemeral,
        cached: draft.blob_hash.is_some(),
        blob_short: draft
            .blob_hash
            .as_deref()
            .map(|hash| hash.chars().take(12).collect())
            .unwrap_or_default(),
        remote_size: draft
            .remote_size
            .map(|size| format!("{size} B"))
            .unwrap_or_else(|| "—".to_owned()),
        remote_mtime_raw,
        remote_mtime_display,
        has_remote_mtime,
        first_seen_raw,
        first_seen_display,
        has_first_seen,
        last_seen_raw,
        last_seen_display,
        has_last_seen,
        node_status,
        has_status,
        is_hidden: draft.is_hidden,
        download_href: prefix_path(prefix, &format!("/api/artifacts/{}", draft.id)),
        content_href: prefix_path(prefix, &format!("/api/v1/artifacts/{}/content", draft.id)),
        open_href: prefix_path(prefix, &format!("/api/artifacts/{}/open", draft.id)),
        notes,
        has_notes,
    }
}

fn mail_detail_view(
    prefix: &str,
    detail: &MailDetail,
    mentions: Vec<MailMention>,
    thread: Option<glue_meetings::repository::tdocs::MailThread>,
    attachments: Vec<String>,
) -> MailDetailView {
    let summary = &detail.summary;
    let (date_raw, date_display, has_date) = timestamp_fields(summary.date_utc.as_deref());
    let (ingested_raw, ingested_display, has_ingested) =
        timestamp_fields_required(&summary.ingested_at);
    let mention_views: Vec<MentionView> = mentions
        .iter()
        .map(|mention| MentionView {
            tdoc_number: mention.tdoc_number.clone(),
            href: tdoc_href(prefix, &mention.tdoc_number),
            scope: mention.scope.clone(),
            confidence: format!("{:.0}%", mention.confidence * 100.0),
        })
        .collect();
    let has_mentions = !mention_views.is_empty();
    let thread_view = thread
        .as_ref()
        .map(|thread| ThreadView {
            id: thread.id,
            root_message_id: thread.root_message_id.clone().unwrap_or_default(),
            normalized_subject: thread.normalized_subject.clone(),
        })
        .unwrap_or_default();
    let has_thread = thread.is_some();
    let has_attachments = !attachments.is_empty();
    let body = detail.body.clone();
    let has_body = !body.trim().is_empty();
    MailDetailView {
        id: summary.id,
        subject: summary
            .subject
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "(no subject)".to_owned()),
        message_id: summary.message_id.clone(),
        date_raw,
        date_display,
        has_date,
        from_addr: summary
            .from_addr
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown sender".to_owned()),
        to_addrs: summary.to_addrs.clone().unwrap_or_default(),
        cc_addrs: summary.cc_addrs.clone().unwrap_or_default(),
        agenda_item: summary.agenda_item.clone().unwrap_or_default(),
        meeting_id: summary.meeting_id.clone().unwrap_or_default(),
        ingested_raw,
        ingested_display,
        has_ingested,
        body,
        has_body,
        mentions: mention_views,
        has_mentions,
        has_thread,
        thread: thread_view,
        attachments,
        has_attachments,
    }
}

fn discovery_view(prefix: &str, item: &DiscoveryItem) -> DiscoveryView {
    let (created_raw, created_display, has_created) = timestamp_fields(item.created_at.as_deref());
    let artifacts: Vec<DiscoveryArtifactView> = item
        .artifacts
        .iter()
        .map(|artifact| DiscoveryArtifactView {
            id: artifact.id,
            title: if artifact.filename.is_empty() {
                artifact.logical_path.clone()
            } else {
                artifact.filename.clone()
            },
            kind: artifact.kind.clone(),
            logical_path: artifact.logical_path.clone(),
            status: artifact.status.clone(),
            download_href: prefix_path(prefix, &format!("/api/artifacts/{}", artifact.id)),
            open_href: prefix_path(prefix, &format!("/api/artifacts/{}/open", artifact.id)),
            cached: artifact.blob_hash.is_some(),
        })
        .collect();
    let has_artifacts = !artifacts.is_empty();
    let tdocs: Vec<TdocLinkView> = item
        .tdocs
        .iter()
        .map(|tdoc| tdoc_link(prefix, tdoc, None))
        .collect();
    let email = item.email.as_ref();
    DiscoveryView {
        kind: item.kind.as_str().to_owned(),
        reference: item.reference.clone(),
        title: item.title.clone(),
        detail: item.detail.clone().unwrap_or_default(),
        tdocs,
        agenda_item: item.agenda_item.clone().unwrap_or_default(),
        confidence: format!("{:.0}%", item.confidence * 100.0),
        created_raw,
        created_display,
        has_created,
        action: item
            .action
            .map(|action| action.as_str().to_owned())
            .unwrap_or_default(),
        is_provisional: item.kind
            == glue_meetings::repository::collab::DiscoveryKind::ProvisionalTdoc,
        is_filename_hint: item.kind
            == glue_meetings::repository::collab::DiscoveryKind::FilenameHint,
        is_agenda_mail: item.kind == glue_meetings::repository::collab::DiscoveryKind::AgendaMail,
        artifacts,
        has_artifacts,
        has_email: email.is_some(),
        email_id: email.map(|email| email.id).unwrap_or_default(),
        email_subject: email
            .and_then(|email| email.subject.clone())
            .unwrap_or_else(|| "(no subject)".to_owned()),
        email_from: email
            .and_then(|email| email.from_addr.clone())
            .unwrap_or_else(|| "unknown sender".to_owned()),
        email_date_display: email
            .and_then(|email| {
                email
                    .date_utc
                    .clone()
                    .or_else(|| Some(email.ingested_at.clone()))
            })
            .map(|date| time_display(&date))
            .unwrap_or_default(),
        email_mail_href: email
            .map(|email| mail_href(prefix, email.id))
            .unwrap_or_default(),
        has_assertion_id: item.assertion_id.is_some(),
        assertion_id: item.assertion_id.unwrap_or_default(),
    }
}

fn notification_view(prefix: &str, item: &NotificationItem) -> NotificationView {
    let (created_raw, created_display, has_created) = timestamp_fields(item.created_at.as_deref());
    let tdocs: Vec<TdocLinkView> = item
        .tdocs
        .iter()
        .map(|tdoc| tdoc_link(prefix, tdoc, item.tdoc_titles.get(tdoc).map(String::as_str)))
        .collect();
    let mail_notification_id = if item.kind
        == glue_meetings::repository::collab::NotificationKind::Mail
    {
        item.reference
            .strip_prefix("mail-")
            .and_then(|value| value.parse::<i64>().ok())
    } else {
        None
    };
    let title_href = if let Some(mail_id) = mail_notification_id {
        mail_href(prefix, mail_id)
    } else if let Some(first) = item.tdocs.first() {
        tdoc_href(prefix, first)
    } else if let Some(action_ref) = item.action_ref.as_deref() {
        tdoc_href(prefix, action_ref)
    } else {
        String::new()
    };
    let has_title_href = !title_href.is_empty();
    let action_track = item.action
        == Some(glue_meetings::repository::collab::NotificationAction::Track)
        && item.action_ref.is_some();
    NotificationView {
        kind: item.kind.as_str().to_owned(),
        reference: item.reference.clone(),
        title: item.title.clone(),
        title_href,
        has_title_href,
        detail: item.detail.clone().unwrap_or_default(),
        tdocs,
        agenda_item: item.agenda_item.clone().unwrap_or_default(),
        created_raw,
        created_display,
        has_created,
        seen: item.seen,
        has_action_track: action_track,
        action_ref: item.action_ref.clone().unwrap_or_default(),
    }
}

fn log_row_view(prefix: &str, action: &UserAction) -> LogRowView {
    let (created_raw, created_display, has_created) =
        timestamp_fields(action.created_at.as_deref());
    let target_kind = action.target_kind.clone().unwrap_or_default();
    let target_ref = action.target_ref.clone().unwrap_or_default();
    let has_target_ref = !target_ref.is_empty();
    let (target_href, has_target_link) = if has_target_ref && target_kind == "tdoc" {
        (tdoc_href(prefix, &target_ref), true)
    } else {
        (String::new(), false)
    };
    LogRowView {
        id: action.id,
        action: action.action.clone(),
        action_label: action.action.replace('_', " "),
        target_kind,
        target_ref,
        target_href,
        has_target_link,
        has_target_ref,
        detail: action.detail.clone().unwrap_or_default(),
        created_raw,
        created_display,
        has_created,
    }
}

fn operation_view(operation: &glue_core::ops::Operation) -> OperationView {
    let created = operation
        .created_at
        .format("%Y-%m-%dT%H:%M:%S%.6fZ")
        .to_string();
    let display = operation.created_at.format("%Y-%m-%d %H:%M").to_string();
    OperationView {
        id: operation.id,
        kind: operation.kind.clone(),
        resource: operation.resource.clone().unwrap_or_default(),
        status: operation.status.as_str().to_owned(),
        error: operation.error.clone().unwrap_or_default(),
        created_raw: created,
        created_display: display,
        has_created: true,
    }
}

// ---------------------------------------------------------------------------
// GET / page handler
// ---------------------------------------------------------------------------

async fn session_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let next_path = original_next_path(&uri);
    if let Err(response) = auth::require_operator_page(&state, &headers, &next_path) {
        return response;
    }
    let runtime = match state.session_runtime().cloned() {
        Some(runtime) => runtime,
        None => {
            return plain_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session runtime is not available",
            )
        }
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", &next_path);
    let query = UiQuery::parse(raw_query.as_deref());
    blocking_ui(move || build_session_page(shell, runtime, query)).await
}

async fn detail_fragment_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let next_path = original_next_path(&uri);
    if let Err(response) = auth::require_operator_page(&state, &headers, &next_path) {
        return response;
    }
    let runtime = match state.session_runtime().cloned() {
        Some(runtime) => runtime,
        None => {
            return plain_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session runtime is not available",
            )
        }
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", &next_path);
    let query = UiQuery::parse(raw_query.as_deref());
    blocking_ui(move || build_detail_fragment(shell, runtime, query)).await
}

async fn lineage_fragment_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let next_path = original_next_path(&uri);
    if let Err(response) = auth::require_operator_page(&state, &headers, &next_path) {
        return response;
    }
    let runtime = match state.session_runtime().cloned() {
        Some(runtime) => runtime,
        None => {
            return plain_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session runtime is not available",
            )
        }
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", &next_path);
    let query = UiQuery::parse(raw_query.as_deref());
    blocking_ui(move || build_lineage_fragment(shell, runtime, query)).await
}

#[derive(Default)]
struct LineageViewData {
    filters: FilterFormView,
    nodes: Vec<NodeRowView>,
    edges: Vec<EdgeRowView>,
    layout_json: String,
    tabs_json: String,
    tracked_tdocs: Vec<TrackedRowView>,
}

fn build_lineage_view_data(
    prefix: &str,
    connection: &rusqlite::Connection,
    effective: &[EffectiveView],
    active_view_id: &str,
    filters: &LineageFilters,
    error_messages: &mut Vec<String>,
) -> LineageViewData {
    let mut filter_form = FilterFormView {
        tracked: filters.tracked,
        include_ephemeral: filters.include_ephemeral,
        hide_withdrawn: filters.hide_withdrawn,
        hide_not_treated: filters.hide_not_treated,
        hide_unknown: filters.hide_unknown,
        show_hidden: filters.show_hidden,
        has_active_filters: filters.has_filters(),
        clear_href: prefix_path(
            prefix,
            &format!(
                "/?tab=lineage&view={}&filter=1&include_ephemeral=1",
                encode_component(active_view_id)
            ),
        ),
        view_id: active_view_id.to_owned(),
        ..FilterFormView::default()
    };
    let mut nodes: Vec<NodeRowView> = Vec::new();
    let mut edges: Vec<EdgeRowView> = Vec::new();
    let mut layout_json = String::from("{}");
    let lineage_query = LineageQuery {
        tracked_only: false,
        include_inactive: false,
        include_drafts: true,
    };
    match lineage(connection, &lineage_query) {
        Ok(full_lineage) => {
            let options = filter_options_for_lineage(&full_lineage);
            filter_form.agenda = filter_choices(&options.agendas, &filters.agenda);
            filter_form.types = filter_choices(&options.types, &filters.r#type);
            filter_form.states = filter_choices(&options.states, &filters.state);
            filter_form.sources = filter_choices(&options.sources, &filters.source);
            let layout: LineageLayout = layout_visible_lineage(&full_lineage, filters);
            layout_json = serde_json::to_string(&layout).unwrap_or_else(|_| "{}".to_owned());
            let mut hrefs: HashMap<&str, String> = HashMap::new();
            for node in &layout.nodes {
                let node_model = &node.node;
                let href = if node_model.node_kind == "draft" {
                    node_model
                        .artifact_id
                        .map(|id| draft_href(prefix, id))
                        .unwrap_or_default()
                } else {
                    tdoc_href(prefix, &node_model.tdoc_number)
                };
                hrefs.insert(node.id.as_str(), href);
                nodes.push(node_row_view(prefix, node));
            }
            for edge in &layout.edges {
                edges.push(edge_row_view(prefix, edge, &hrefs));
            }
        }
        Err(error) => error_messages.push(format!(
            "Lineage graph unavailable: {}",
            bounded_error(error)
        )),
    }
    let tabs_value = json!({
        "views": effective
            .iter()
            .map(|view| json!({
                "id": view.id,
                "label": view.label,
                "filters": view.filters.to_json_value(),
            }))
            .collect::<Vec<_>>(),
        "active_id": active_view_id,
    });
    let tabs_json =
        serde_json::to_string(&tabs_value).unwrap_or_else(|_| "{}".to_owned());
    let tracked_rows = list_tdocs(
        connection,
        &TdocListQuery {
            tracked: Some(true),
            ..TdocListQuery::default()
        },
    )
    .unwrap_or_default();
    let tracked_tdocs: Vec<TrackedRowView> = tracked_rows
        .iter()
        .map(|row| TrackedRowView {
            tdoc_number: row.tdoc_number.clone(),
            title: row
                .title
                .clone()
                .or_else(|| row.topic.clone())
                .unwrap_or_else(|| "(untitled)".to_owned()),
            href: tdoc_href(prefix, &row.tdoc_number),
            is_provisional: row.is_provisional,
            has_conflict: row.has_conflict,
        })
        .collect();
    LineageViewData {
        filters: filter_form,
        nodes,
        edges,
        layout_json,
        tabs_json,
        tracked_tdocs,
    }
}

fn persist_lineage_selection(
    folder: &MeetingFolder,
    config: &MeetingConfig,
    query: &UiQuery,
    effective: &mut [EffectiveView],
    active_view_id: &str,
    active_view_label: &str,
    filters: &LineageFilters,
    error_messages: &mut Vec<String>,
) {
    if query.tab != Tab::Lineage {
        return;
    }
    let configured_view = config
        .ui
        .lineage_views
        .iter()
        .any(|view| view.id == active_view_id);
    if !query.view.is_empty() && configured_view {
        if config.ui.active_lineage_view.as_deref() != Some(active_view_id) {
            if let Err(error) = select_lineage_view(folder, Some(active_view_id)) {
                error_messages.push(format!(
                    "Could not select lineage view: {}",
                    bounded_error(error)
                ));
            }
        }
    }
    if query.filter_form || query.filter_key_present {
        let input = lineage_filters_input(filters);
        let saved = if configured_view {
            update_lineage_view(
                folder,
                active_view_id,
                &LineageViewUpdate {
                    label: None,
                    filters: Some(input),
                },
            )
            .map(|_| ())
        } else {
            create_lineage_view(
                folder,
                &LineageViewInput::with_filters(
                    active_view_id.to_owned(),
                    active_view_label.to_owned(),
                    input,
                ),
            )
            .map(|_| ())
        };
        if let Err(error) = saved {
            error_messages.push(format!(
                "Could not save lineage filters: {}",
                bounded_error(error)
            ));
        }
        if let Some(view) = effective
            .iter_mut()
            .find(|view| view.id == active_view_id)
        {
            view.filters = filters.clone();
        }
    }
}

fn build_session_page(
    shell: PageShell,
    runtime: Arc<SessionRuntime>,
    query: UiQuery,
) -> Result<Response, Response> {
    let prefix = shell.prefix.clone();
    let folder = runtime.folder();
    let loaded = folder.load_config().map_err(|error| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
    })?;
    let config = loaded.config.clone();
    let settings_view = SettingsView::from_loaded(&loaded);
    let view_state = LineageViewsState::from_loaded(&loaded);

    let mut error_messages: Vec<String> = Vec::new();
    if !query.error.is_empty() {
        error_messages.push(query.error.clone());
    }

    let (mut effective, active_view_id) = effective_views(&config, &query.view);
    let active_view = effective
        .iter()
        .find(|view| view.id == active_view_id)
        .cloned()
        .unwrap_or_else(|| EffectiveView {
            id: "lineage-1".to_owned(),
            label: "Lineage".to_owned(),
            filters: LineageFilters::default(),
        });
    let filters = resolve_filters(&query, &active_view.filters);

    // Lineage view state (active tab + filters) is persisted just like old
    // Mirko: applying filters or selecting a view tab must survive clicking a
    // node, the Lineage nav link or reloading the page without query params.
    persist_lineage_selection(
        &folder,
        &config,
        &query,
        &mut effective,
        &active_view_id,
        &active_view.label,
        &filters,
        &mut error_messages,
    );

    let connection = folder.open_db_read_only().map_err(|error| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
    })?;

    let lineage_data = if query.tab == Tab::Lineage {
        build_lineage_view_data(
            &prefix,
            &connection,
            &effective,
            &active_view_id,
            &filters,
            &mut error_messages,
        )
    } else {
        LineageViewData::default()
    };
    let LineageViewData {
        filters: filter_form,
        nodes,
        edges,
        layout_json,
        tabs_json,
        tracked_tdocs,
    } = lineage_data;

    // Tracked favourites and agenda item list.
    let lineage_for_agenda = lineage(
        &connection,
        &LineageQuery {
            tracked_only: false,
            include_inactive: false,
            include_drafts: false,
        },
    )
    .unwrap_or_default();
    let mut agenda_set: BTreeMap<String, ()> = BTreeMap::new();
    for node in &lineage_for_agenda.nodes {
        if let Some(agenda) = node
            .agenda_item
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            agenda_set.insert(agenda.to_owned(), ());
        }
    }
    let agenda_items: Vec<String> = agenda_set.into_keys().collect();

    // Detail panel selection.
    let SelectionViews {
        selected_tdoc,
        selected_draft,
        selected_tdoc_number,
        selected_draft_id,
    } = build_selection_views(&prefix, &connection, &query, &mut error_messages);

    // Notifications and log (also badges for every tab).
    let notifications_data = notifications(
        &runtime.db(),
        &NotificationQuery {
            limit: 100,
            only_unseen: false,
        },
    )
    .unwrap_or_else(|error| {
        error_messages.push(format!(
            "Notifications unavailable: {}",
            bounded_error(error)
        ));
        Vec::new()
    });
    let notification_views: Vec<NotificationView> = notifications_data
        .iter()
        .map(|item| notification_view(&prefix, item))
        .collect();
    let unread_count = notification_views.iter().filter(|item| !item.seen).count();
    let has_unseen_notifications = unread_count > 0;

    let log_data = log(&runtime.db(), &UserActionQuery::default()).unwrap_or_else(|error| {
        error_messages.push(format!("Log unavailable: {}", bounded_error(error)));
        Vec::new()
    });
    let log_rows: Vec<LogRowView> = log_data
        .iter()
        .map(|action| log_row_view(&prefix, action))
        .collect();

    let open_conflicts_count = list_conflicts(&connection, Some("open"))
        .map(|conflicts| conflicts.len())
        .unwrap_or_else(|error| {
            error_messages.push(format!("Conflicts unavailable: {}", bounded_error(error)));
            0
        });

    // Conflicts tab data.
    let mut conflicts: Vec<ConflictView> = Vec::new();
    let mut conflict_status = query.conflict_status.clone();
    if query.tab == Tab::Conflicts {
        let (normalized, filter) = match conflict_status.as_str() {
            "all" => ("all".to_owned(), None),
            "resolved" => ("resolved".to_owned(), Some("resolved")),
            _ => ("open".to_owned(), Some("open")),
        };
        conflict_status = normalized;
        conflicts = list_conflicts(&connection, filter)
            .unwrap_or_else(|error| {
                error_messages.push(format!("Conflicts unavailable: {}", bounded_error(error)));
                Vec::new()
            })
            .iter()
            .map(|conflict| conflict_view(&prefix, conflict))
            .collect();
    }

    // Log operations (events side).
    let operations: Vec<OperationView> = if query.tab == Tab::Log {
        runtime
            .list_operations(20)
            .unwrap_or_default()
            .iter()
            .map(operation_view)
            .collect()
    } else {
        Vec::new()
    };

    // Mail tab.
    let mut mail_rows: Vec<MailRowView> = Vec::new();
    let mut selected_mail: Option<MailDetailView> = None;
    let mut selected_mail_id = String::new();
    if query.tab == Tab::Mail {
        if !query.mail_raw.is_empty() && query.mail.is_none() {
            error_messages.push("Invalid mail id".to_owned());
        }
        let mail_query = MailListQuery {
            tdoc: (!query.mail_tdoc.is_empty()).then(|| query.mail_tdoc.clone()),
            agenda: (!query.mail_agenda.is_empty()).then(|| query.mail_agenda.clone()),
            q: (!query.q.is_empty()).then(|| query.q.clone()),
            limit: 100,
        };
        match list_mail(&connection, &mail_query) {
            Ok(rows) => {
                mail_rows = rows
                    .iter()
                    .map(|mail| {
                        let (date_raw, date_display, has_date) =
                            timestamp_fields(mail.date_utc.as_deref());
                        let date_raw = if date_raw.is_empty() {
                            mail.ingested_at.clone()
                        } else {
                            date_raw
                        };
                        let date_display = if has_date {
                            date_display
                        } else {
                            time_display(&mail.ingested_at)
                        };
                        MailRowView {
                            id: mail.id,
                            subject: mail
                                .subject
                                .clone()
                                .filter(|value| !value.is_empty())
                                .unwrap_or_else(|| "(no subject)".to_owned()),
                            from_addr: mail
                                .from_addr
                                .clone()
                                .filter(|value| !value.is_empty())
                                .unwrap_or_else(|| "unknown sender".to_owned()),
                            date_raw,
                            date_display,
                            has_date: true,
                            agenda_item: mail.agenda_item.clone().unwrap_or_default(),
                            meeting_id: mail.meeting_id.clone().unwrap_or_default(),
                            selected: query.mail == Some(mail.id),
                            href: mail_href(&prefix, mail.id),
                        }
                    })
                    .collect();
            }
            Err(error) => {
                error_messages.push(format!("Mail unavailable: {}", bounded_error(error)))
            }
        }
        if let Some(mail_id) = query.mail {
            match get_mail_in_folder(folder, mail_id) {
                Ok(detail) => {
                    let mentions = list_mail_mentions(&connection, mail_id).unwrap_or_default();
                    let thread = detail.thread_id.and_then(|thread_id| {
                        get_mail_thread(&connection, thread_id).ok().flatten()
                    });
                    let attachments = extract_mail_attachments(detail.summary.inference.as_ref());
                    selected_mail_id = mail_id.to_string();
                    selected_mail = Some(mail_detail_view(
                        &prefix,
                        &detail,
                        mentions,
                        thread,
                        attachments,
                    ));
                }
                Err(error) => {
                    error_messages.push(format!("Mail not found: {}", bounded_error(error)))
                }
            }
        }
    }

    // Discovery tab.
    let discovery_views: Vec<DiscoveryView> = if query.tab == Tab::Discovery {
        match discovery(
            &runtime.db(),
            &glue_meetings::repository::collab::DiscoveryQuery::legacy(),
        ) {
            Ok(items) => items
                .iter()
                .map(|item| discovery_view(&prefix, item))
                .collect(),
            Err(error) => {
                error_messages.push(format!("Discovery unavailable: {}", bounded_error(error)));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    // Settings data (always built; used only by settings tab template block).
    let settings = settings_form_view(&settings_view, &config.paths.excel, &runtime);
    let shared_mail = if query.tab == Tab::Settings {
        shared_mail_settings_view(&runtime, &config)
    } else {
        SharedMailSettingsView::default()
    };
    let lineage_views = lineage_view_form_views(&view_state.views, view_state.active_id.as_deref());

    // Navigation tabs with badges.
    // Navigation tabs with badges.
    let mut nav_tabs = Vec::new();
    for (tab, label, hit) in [
        (Tab::Lineage, "Lineage", None),
        (
            Tab::Conflicts,
            "Conflicts",
            (open_conflicts_count > 0).then(|| open_conflicts_count.to_string()),
        ),
        (
            Tab::Notifications,
            "Notifications",
            (unread_count > 0).then(|| unread_count.to_string()),
        ),
        (
            Tab::Log,
            "Log",
            (!log_rows.is_empty()).then(|| log_rows.len().to_string()),
        ),
        (Tab::Mail, "Mail", None),
        (Tab::Discovery, "Discovery", None),
        (Tab::Health, "Health", None),
        (Tab::Settings, "Settings", None),
    ] {
        let count = hit.unwrap_or_default();
        let has_count = !count.is_empty() && !(tab == Tab::Log && query.tab == Tab::Log);
        nav_tabs.push(NavTabView {
            id: tab.as_str().to_owned(),
            label: label.to_owned(),
            href: tab_href(&prefix, tab),
            active: query.tab == tab,
            has_count,
            count,
        });
    }

    let views: Vec<ViewLinkView> = effective
        .iter()
        .map(|view| ViewLinkView {
            id: view.id.clone(),
            label: view.label.clone(),
            href: prefix_path(
                &prefix,
                &format!("/?tab=lineage&view={}", encode_component(&view.id)),
            ),
            active: view.id == active_view_id,
        })
        .collect();

    // Return context for form redirects.
    let return_tab = query.tab.as_str().to_owned();
    let return_tdoc = selected_tdoc_number.clone();
    let return_draft = selected_draft_id.clone();
    let return_mail = selected_mail_id.clone();
    let return_view = active_view_id.clone();

    let notice = query.notice.clone();
    let error = error_messages
        .join("; ")
        .chars()
        .take(MAX_NOTICE_CHARS)
        .collect::<String>();

    let now = runtime.now();
    let status = runtime.status();
    let server_time_raw = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let server_time_display = now.format("%Y-%m-%d %H:%M").to_string();
    let (last_attempt_raw, last_attempt_display, has_last_attempt) =
        timestamp_fields(status.sync.last_attempt_at.as_deref());
    let (last_success_raw, last_success_display, has_last_success) =
        timestamp_fields(status.sync.last_success_at.as_deref());
    let (next_due_raw, next_due_display, has_next_due) =
        timestamp_fields(status.sync.next_due_at.as_deref());
    let health_tab = HealthTabView {
        status: status.status.clone(),
        ok: status.health.ok,
        detail: status.health.detail.clone(),
        degraded_reasons: status.health.degraded_reasons.clone(),
        sync_health: status.sync.health.clone(),
        source_kind: status.sync.source_kind.clone().unwrap_or_default(),
        endpoint: status.sync.endpoint_id.clone(),
        last_attempt_raw,
        last_attempt_display,
        has_last_attempt,
        last_success_raw,
        last_success_display,
        has_last_success,
        next_due_raw,
        next_due_display,
        has_next_due,
        last_error: status.sync.last_error.clone().unwrap_or_default(),
        has_last_error: status
            .sync
            .last_error
            .as_deref()
            .is_some_and(|value| !value.is_empty()),
        counts: vec![
            HealthCountView {
                label: "TDocs".to_owned(),
                value: status.counts.tdocs.to_string(),
            },
            HealthCountView {
                label: "Tracked".to_owned(),
                value: status.counts.tracked.to_string(),
            },
            HealthCountView {
                label: "Artifacts".to_owned(),
                value: status.counts.artifacts.to_string(),
            },
            HealthCountView {
                label: "Emails".to_owned(),
                value: status.counts.emails.to_string(),
            },
            HealthCountView {
                label: "Open conflicts".to_owned(),
                value: status.counts.open_conflicts.to_string(),
            },
            HealthCountView {
                label: "Notes".to_owned(),
                value: status.counts.notes.to_string(),
            },
            HealthCountView {
                label: "Operations".to_owned(),
                value: status.counts.operations.to_string(),
            },
            HealthCountView {
                label: "Events".to_owned(),
                value: status.counts.events.to_string(),
            },
        ],
        version: status.version.clone(),
        server_time_raw: server_time_raw.clone(),
        server_time_display: server_time_display.clone(),
    };
    let (suggested_view_id, suggested_view_label) = suggested_view_identity(&effective);
    let template = SessionTemplate {
        shell,
        server_time_raw,
        server_time_display,
        has_notice: !notice.is_empty(),
        notice,
        has_error: !error.is_empty(),
        error,
        meeting_title: config.meeting.title.clone(),
        meeting_id: config.meeting.id.clone(),
        meeting_endpoint: config.source.endpoint_id(),
        has_health_degraded: !status.health.ok,
        health_detail: status.health.detail.clone(),
        meeting_health: status.status,
        health_tab,
        nav_tabs,
        show_lineage: query.tab == Tab::Lineage,
        show_conflicts: query.tab == Tab::Conflicts,
        show_notifications: query.tab == Tab::Notifications,
        show_log: query.tab == Tab::Log,
        show_mail: query.tab == Tab::Mail,
        show_discovery: query.tab == Tab::Discovery,
        show_health: query.tab == Tab::Health,
        show_settings: query.tab == Tab::Settings,
        return_tab,
        return_tdoc,
        return_draft,
        return_mail,
        return_view,
        views,
        active_view_id: active_view_id.clone(),
        active_view_label: active_view.label.clone(),
        suggested_view_id,
        suggested_view_label,
        filters: filter_form,
        has_tracked_tdocs: !tracked_tdocs.is_empty(),
        tracked_tdocs,
        has_nodes: !nodes.is_empty(),
        node_count: nodes.len(),
        nodes,
        has_edges: !edges.is_empty(),
        edge_count: edges.len(),
        edges,
        layout_json,
        tabs_json,
        has_conflicts: !conflicts.is_empty(),
        conflicts,
        conflict_status,
        has_notifications: !notification_views.is_empty(),
        notifications: notification_views,
        has_unseen_notifications,
        unread_count,
        has_log: !log_rows.is_empty(),
        log_rows,
        has_operations: !operations.is_empty(),
        operations,
        mail_q: query.q.clone(),
        mail_agenda: query.mail_agenda.clone(),
        mail_tdoc: query.mail_tdoc.clone(),
        has_mail_rows: !mail_rows.is_empty(),
        mail_rows,
        selected_mail,
        has_discovery: !discovery_views.is_empty(),
        discovery: discovery_views,
        settings,
        shared_mail,
        has_lineage_views: !lineage_views.is_empty(),
        lineage_views,
        agenda_items,
        series_prefix: config.meeting.tdoc_series_prefix.clone(),
        has_selection: selected_tdoc.is_some() || selected_draft.is_some(),
        selected_tdoc,
        selected_draft,
    };
    Ok(render_response(&template, StatusCode::OK))
}

fn build_detail_fragment(
    shell: PageShell,
    runtime: Arc<SessionRuntime>,
    query: UiQuery,
) -> Result<Response, Response> {
    let prefix = shell.prefix.clone();
    let folder = runtime.folder();
    let loaded = folder.load_config().map_err(|error| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
    })?;
    let config = loaded.config.clone();
    let (_effective, active_view_id) = effective_views(&config, &query.view);
    let connection = folder.open_db_read_only().map_err(|error| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
    })?;
    let mut error_messages: Vec<String> = Vec::new();
    let SelectionViews {
        selected_tdoc,
        selected_draft,
        selected_tdoc_number,
        selected_draft_id,
    } = build_selection_views(&prefix, &connection, &query, &mut error_messages);
    if selected_tdoc.is_none() && selected_draft.is_none() {
        let message = if error_messages.is_empty() {
            "Selection not found".to_owned()
        } else {
            error_messages.join("; ")
        };
        return Ok(plain_response(StatusCode::NOT_FOUND, &message));
    }
    let template = SessionDetailTemplate {
        shell,
        has_selection: true,
        selected_tdoc,
        selected_draft,
        return_tab: "lineage".to_owned(),
        return_tdoc: selected_tdoc_number,
        return_draft: selected_draft_id,
        return_mail: String::new(),
        return_view: active_view_id,
        series_prefix: config.meeting.tdoc_series_prefix.clone(),
    };
    Ok(render_response(&template, StatusCode::OK))
}

fn build_lineage_fragment(
    shell: PageShell,
    runtime: Arc<SessionRuntime>,
    query: UiQuery,
) -> Result<Response, Response> {
    let prefix = shell.prefix.clone();
    let folder = runtime.folder();
    let loaded = folder.load_config().map_err(|error| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
    })?;
    let config = loaded.config.clone();
    let (mut effective, active_view_id) = effective_views(&config, &query.view);
    let active_view = effective
        .iter()
        .find(|view| view.id == active_view_id)
        .cloned()
        .unwrap_or_else(|| EffectiveView {
            id: "lineage-1".to_owned(),
            label: "Lineage".to_owned(),
            filters: LineageFilters::default(),
        });
    let filters = resolve_filters(&query, &active_view.filters);
    let mut error_messages: Vec<String> = Vec::new();
    persist_lineage_selection(
        &folder,
        &config,
        &query,
        &mut effective,
        &active_view_id,
        &active_view.label,
        &filters,
        &mut error_messages,
    );
    let connection = folder.open_db_read_only().map_err(|error| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
    })?;
    let data = build_lineage_view_data(
        &prefix,
        &connection,
        &effective,
        &active_view_id,
        &filters,
        &mut error_messages,
    );
    let (suggested_view_id, suggested_view_label) = suggested_view_identity(&effective);
    let return_tdoc = query.tdoc.clone();
    let return_draft = query
        .draft
        .map(|id| id.to_string())
        .unwrap_or_default();
    let template = SessionLineageTemplate {
        shell,
        show_lineage: true,
        active_view_id: active_view_id.clone(),
        filters: data.filters,
        has_tracked_tdocs: !data.tracked_tdocs.is_empty(),
        tracked_tdocs: data.tracked_tdocs,
        has_nodes: !data.nodes.is_empty(),
        node_count: data.nodes.len(),
        nodes: data.nodes,
        has_edges: !data.edges.is_empty(),
        edge_count: data.edges.len(),
        edges: data.edges,
        layout_json: data.layout_json,
        tabs_json: data.tabs_json,
        return_tdoc,
        return_draft,
        return_mail: String::new(),
        return_view: active_view_id,
        suggested_view_id,
        suggested_view_label,
    };
    Ok(render_response(&template, StatusCode::OK))
}

// ---------------------------------------------------------------------------
// Mutation handlers
// ---------------------------------------------------------------------------

fn mutation_runtime(state: &AppState) -> Result<Arc<SessionRuntime>, Response> {
    state.session_runtime().cloned().ok_or_else(|| {
        plain_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "session runtime is not available",
        )
    })
}

async fn ui_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || match runtime.sync_now() {
        Ok(outcome) => {
            let report = outcome.outcome;
            let notice = format!(
                "Sync {}: fetched {}, agenda {}, excel {}",
                report.status,
                report.fetched,
                report.agenda.as_deref().unwrap_or("unchanged"),
                report.excel.as_deref().unwrap_or("unchanged"),
            );
            Ok(meta.redirect(Some(&notice), None))
        }
        Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
    })
    .await
}

async fn ui_track(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let tdoc_number = form
        .trimmed("target_ref")
        .or_else(|| form.trimmed("tdoc_number"))
        .or_else(|| form.trimmed("tdoc"))
        .unwrap_or_default();
    let tracked = match form.get("tracked") {
        Some(value) => is_truthy(value),
        None => match form.get("action") {
            Some(action) => !matches!(action.trim(), "untrack" | "remove" | "delete"),
            None => true,
        },
    };
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        if tdoc_number.is_empty() {
            return Ok(meta.redirect(None, Some("TDoc number is required")));
        }
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        match set_tracked(&connection, &tdoc_number, tracked, runtime.now()) {
            Ok(result) => {
                let verb = if result.is_tracked {
                    "Tracked"
                } else {
                    "Untracked"
                };
                Ok(meta.redirect(
                    Some(&format!(
                        "{verb} {} ({} changed)",
                        result.tdoc_number,
                        result.changed_tdocs.len()
                    )),
                    None,
                ))
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let tdoc_number = form
        .trimmed("tdoc_number")
        .or_else(|| form.trimmed("tdoc"))
        .or_else(|| form.trimmed("target_ref"))
        .unwrap_or_default();
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        if tdoc_number.is_empty() {
            return Ok(meta.redirect(None, Some("TDoc number is required")));
        }
        let options = FetchOptions::default().with_include_lineage(false);
        match runtime.fetch_tdoc(&tdoc_number, &options) {
            Ok(outcome) => {
                let result = outcome.outcome;
                if result.failures.is_empty() {
                    Ok(meta.redirect(
                        Some(&format!(
                            "Fetched {} artifact(s) for {}",
                            result.fetched.len(),
                            tdoc_number
                        )),
                        None,
                    ))
                } else {
                    let failures: Vec<String> = result
                        .failures
                        .iter()
                        .take(3)
                        .map(|failure| format!("{}: {}", failure.path, failure.error))
                        .collect();
                    Ok(meta.redirect(
                        Some(&format!("Fetched {} artifact(s)", result.fetched.len())),
                        Some(&format!("Fetch failures: {}", failures.join("; "))),
                    ))
                }
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_notes(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let action = form
        .get("action")
        .map(str::to_owned)
        .unwrap_or_else(|| "add".to_owned());
    let target_kind = form.trimmed("target_kind").unwrap_or_default();
    let target_ref = form
        .trimmed("target_ref")
        .or_else(|| form.trimmed("tdoc_number"))
        .unwrap_or_default();
    let note_id = form.get("note_id").and_then(parse_path_id_string);
    let body_text = form
        .get("body")
        .or_else(|| form.get("note"))
        .or_else(|| form.get("text"))
        .unwrap_or_default()
        .to_owned();
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        let now = runtime.now();
        match action.as_str() {
            "add" => {
                if target_kind.is_empty() || target_ref.is_empty() {
                    return Ok(meta.redirect(None, Some("Note target is required")));
                }
                match add_note(
                    &connection,
                    &target_kind,
                    &target_ref,
                    &body_text,
                    None,
                    DEFAULT_NOTE_SOURCE,
                    now,
                ) {
                    Ok(note) => Ok(meta.redirect(Some(&format!("Note {} added", note.id)), None)),
                    Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
                }
            }
            "update" => {
                let Some(note_id) = note_id else {
                    return Ok(meta.redirect(None, Some("Note id is required")));
                };
                match update_note(&connection, note_id, Some(&body_text), now) {
                    Ok(note) => Ok(meta.redirect(Some(&format!("Note {} updated", note.id)), None)),
                    Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
                }
            }
            "delete" => {
                let Some(note_id) = note_id else {
                    return Ok(meta.redirect(None, Some("Note id is required")));
                };
                match delete_note(&connection, note_id, now) {
                    Ok(()) => Ok(meta.redirect(Some(&format!("Note {note_id} deleted")), None)),
                    Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
                }
            }
            _ => Ok(meta.redirect(None, Some("Unknown note action"))),
        }
    })
    .await
}

async fn ui_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let target_kind = form.trimmed("target_kind").unwrap_or_default();
    let target_ref = form
        .trimmed("target_ref")
        .or_else(|| form.trimmed("tdoc_number"))
        .unwrap_or_default();
    let status_raw = form
        .trimmed("status")
        .or_else(|| form.trimmed("node_status"))
        .unwrap_or_default();
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        if target_kind.is_empty() || target_ref.is_empty() {
            return Ok(meta.redirect(None, Some("Status target is required")));
        }
        let parsed_status = if status_raw.is_empty() {
            Ok(None)
        } else {
            NodeStatus::parse(&status_raw)
                .map(Some)
                .map_err(bounded_error)
        };
        let status = match parsed_status {
            Ok(status) => status,
            Err(message) => return Ok(meta.redirect(None, Some(&message))),
        };
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        match set_node_status(
            &connection,
            &target_kind,
            &target_ref,
            status,
            runtime.now(),
        ) {
            Ok(value) => {
                let notice = match value {
                    Some(status) => format!("Status set to {}", status.as_str()),
                    None => "Status cleared".to_owned(),
                };
                Ok(meta.redirect(Some(&notice), None))
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_hidden(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let target_kind = form.trimmed("target_kind").unwrap_or_default();
    let target_ref = form
        .trimmed("target_ref")
        .or_else(|| form.trimmed("tdoc_number"))
        .unwrap_or_default();
    let hidden = form.truthy("hidden");
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        if target_kind.is_empty() || target_ref.is_empty() {
            return Ok(meta.redirect(None, Some("Visibility target is required")));
        }
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        match set_node_hidden(
            &connection,
            &target_kind,
            &target_ref,
            hidden,
            runtime.now(),
        ) {
            Ok(hidden) => Ok(meta.redirect(
                Some(if hidden { "Node hidden" } else { "Node shown" }),
                None,
            )),
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_resolve_conflict(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conflict_id): AxumPath<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let Some(conflict_id) = parse_path_id_string(&conflict_id) else {
        return plain_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "conflict_id must be an integer",
        );
    };
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let resolution_raw = form.trimmed("resolution").unwrap_or_default();
    let request = match ConflictResolutionKind::parse(&resolution_raw) {
        Ok(resolution) => ResolveConflictRequest {
            resolution,
            note: form.trimmed("note"),
            value: if resolution == ConflictResolutionKind::Repair {
                form.trimmed("value")
            } else {
                None
            },
            object_kind: if resolution == ConflictResolutionKind::Repair {
                form.trimmed("object_kind")
            } else {
                None
            },
            object_ref: if resolution == ConflictResolutionKind::Repair {
                form.trimmed("object_ref")
            } else {
                None
            },
            predicate: if resolution == ConflictResolutionKind::Repair {
                form.trimmed("predicate")
            } else {
                None
            },
            detail: if resolution == ConflictResolutionKind::Repair {
                form.trimmed("detail")
            } else {
                None
            },
        },
        Err(error) => return meta.redirect(None, Some(&bounded_error(error))),
    };
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        match resolve_conflict(&connection, conflict_id, &request, runtime.now()) {
            Ok(conflict) => Ok(meta.redirect(
                Some(&format!(
                    "Conflict {} resolved ({})",
                    conflict.id, conflict.status
                )),
                None,
            )),
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_assertions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let subject_ref = form.trimmed("subject_ref").unwrap_or_default();
    let predicate = form.trimmed("predicate").unwrap_or_default();
    let object_ref = form.trimmed("object_ref").unwrap_or_default();
    let value = form.trimmed("value");
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        if subject_ref.is_empty() {
            return Ok(meta.redirect(None, Some("Assertion subject is required")));
        }
        if predicate.is_empty() {
            return Ok(meta.redirect(None, Some("Assertion predicate is required")));
        }
        let mut assertion = if predicate == "decision" {
            let Some(value) = value else {
                return Ok(meta.redirect(None, Some("Decision value is required")));
            };
            NewAssertion::decision(&subject_ref, value)
        } else {
            if object_ref.is_empty() {
                return Ok(meta.redirect(None, Some("Link target TDoc is required")));
            }
            NewAssertion::manual_link(&subject_ref, &predicate, &object_ref)
        };
        assertion.subject_kind = "tdoc".to_owned();
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        match add_assertion(&connection, &assertion, runtime.now()) {
            Ok(result) => {
                let conflict_text = result
                    .conflict
                    .as_ref()
                    .map(|conflict| format!(", conflict {}", conflict.id))
                    .unwrap_or_default();
                Ok(meta.redirect(
                    Some(&format!(
                        "Assertion {} saved{}",
                        result.assertion.id, conflict_text
                    )),
                    None,
                ))
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_notifications_seen(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let mut refs: Vec<String> = Vec::new();
    for value in form.all("ref") {
        let cleaned = clean_text(value, 200);
        if !cleaned.is_empty() {
            refs.push(cleaned);
        }
    }
    for value in form.all("refs") {
        for part in value.split(',') {
            let cleaned = clean_text(part, 200);
            if !cleaned.is_empty() {
                refs.push(cleaned);
            }
        }
    }
    refs.truncate(MAX_NOTIFICATION_REFS + 1);
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        if refs.len() > MAX_NOTIFICATION_REFS {
            return Ok(meta.redirect(
                None,
                Some(&format!(
                    "at most {MAX_NOTIFICATION_REFS} notification refs may be marked at once"
                )),
            ));
        }
        if refs.is_empty() {
            return Ok(meta.redirect(None, Some("No notifications selected")));
        }
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        match mark_notifications_seen(&connection, &refs, runtime.now()) {
            Ok(marked) => {
                Ok(meta.redirect(Some(&format!("Marked {marked} notification(s) seen")), None))
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_promote(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let kind_raw = form.trimmed("kind").unwrap_or_default();
    let reference = form.trimmed("ref").unwrap_or_default();
    let assertion_id = form.get("assertion_id").and_then(parse_path_id_string);
    let kind = match kind_raw.as_str() {
        "provisional_tdoc" => Ok(glue_meetings::repository::collab::DiscoveryKind::ProvisionalTdoc),
        "filename_hint" => Ok(glue_meetings::repository::collab::DiscoveryKind::FilenameHint),
        "agenda_mail" => Ok(glue_meetings::repository::collab::DiscoveryKind::AgendaMail),
        _ => Err("Unknown discovery kind".to_owned()),
    };
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        let kind = match kind {
            Ok(kind) => kind,
            Err(message) => return Ok(meta.redirect(None, Some(&message))),
        };
        if reference.is_empty() {
            return Ok(meta.redirect(None, Some("Discovery reference is required")));
        }
        let request = glue_meetings::repository::assertions::PromoteDiscoveryRequest {
            kind,
            reference: reference.clone(),
            assertion_id,
        };
        let connection = match runtime.db().connect() {
            Ok(connection) => connection,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        match glue_meetings::repository::assertions::promote_discovery(
            &connection,
            &request,
            runtime.now(),
        ) {
            Ok(result) => Ok(meta.redirect(
                Some(&format!(
                    "Promoted {} {}",
                    result.kind.as_str(),
                    result.reference
                )),
                None,
            )),
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

// ---------------------------------------------------------------------------
// Settings / lineage views / finalize / excel / export handlers
// ---------------------------------------------------------------------------

fn parse_list_field(form: &FormData, name: &str) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    for raw in form.all(name) {
        for part in raw.split(',') {
            let value = clean_text(part, 200);
            if !value.is_empty()
                && !values.contains(&value)
                && values.len() < MAX_FILTER_LIST_VALUES
            {
                values.push(value);
            }
        }
    }
    values
}

fn filters_from_form(form: &FormData) -> LineageFiltersInput {
    LineageFiltersInput {
        agenda: Some(FilterValues::Many(parse_list_field(form, "agenda"))),
        r#type: Some(FilterValues::Many(parse_list_field(form, "type"))),
        state: Some(FilterValues::Many(parse_list_field(form, "state"))),
        source: Some(FilterValues::Many(parse_list_field(form, "source"))),
        tracked: Some(form.truthy("tracked")),
        include_ephemeral: Some(form.truthy("include_ephemeral")),
        hide_withdrawn: Some(form.truthy("hide_withdrawn")),
        hide_not_treated: Some(form.truthy("hide_not_treated")),
        hide_unknown: Some(form.truthy("hide_unknown")),
        show_hidden: Some(form.truthy("show_hidden")),
    }
}

async fn ui_lineage_views(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let action = form
        .get("action")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "update".to_owned());
    let view_id = form
        .trimmed("view_id")
        .or_else(|| form.trimmed("id"))
        .unwrap_or_default();
    let label = form.trimmed("label").unwrap_or_default();
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        let folder = runtime.folder();
        let result = match action.as_str() {
            "create" => {
                if view_id.is_empty() {
                    return Ok(meta.redirect(None, Some("View id is required")));
                }
                if label.is_empty() {
                    return Ok(meta.redirect(None, Some("View label is required")));
                }
                let input = LineageViewInput {
                    id: view_id.clone(),
                    label: label.clone(),
                    filters: Some(filters_from_form(&form)),
                };
                glue_meetings::settings::create_lineage_view(folder, &input)
            }
            "update" => {
                if view_id.is_empty() {
                    return Ok(meta.redirect(None, Some("View id is required")));
                }
                let update = LineageViewUpdate {
                    label: (!label.is_empty()).then(|| label.clone()),
                    filters: Some(filters_from_form(&form)),
                };
                glue_meetings::settings::update_lineage_view(folder, &view_id, &update)
            }
            "delete" => {
                if view_id.is_empty() {
                    return Ok(meta.redirect(None, Some("View id is required")));
                }
                glue_meetings::settings::delete_lineage_view(folder, &view_id)
            }
            "select" => {
                if view_id.is_empty() {
                    return Ok(meta.redirect(None, Some("View id is required")));
                }
                glue_meetings::settings::select_lineage_view(folder, Some(&view_id))
            }
            _ => return Ok(meta.redirect(None, Some("Unknown lineage view action"))),
        };
        match result {
            Ok(state) => Ok(meta.redirect(
                Some(&format!(
                    "Lineage views saved ({} view(s), active {})",
                    state.views.len(),
                    state.active_id.as_deref().unwrap_or("none")
                )),
                None,
            )),
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

fn build_settings_patch(form: &FormData) -> Result<SettingsPatch, String> {
    let full_form = form.has("full_form");
    let mut root = Map::new();

    let mut meeting = Map::new();
    if let Some(value) = form.get("meeting_title") {
        meeting.insert("title".to_owned(), json!(value));
    }
    if let Some(value) = form.get("meeting_timezone") {
        meeting.insert("timezone".to_owned(), json!(value));
    }
    if let Some(value) = form.get("meeting_days") {
        let days: Vec<String> = value
            .split(',')
            .map(|day| day.trim().to_owned())
            .filter(|day| !day.is_empty())
            .collect();
        meeting.insert("days".to_owned(), json!(days));
    }
    let mut hours = Map::new();
    if let Some(value) = form.get("meeting_hours_start") {
        hours.insert("start".to_owned(), json!(value));
    }
    if let Some(value) = form.get("meeting_hours_end") {
        hours.insert("end".to_owned(), json!(value));
    }
    if !hours.is_empty() {
        meeting.insert("hours".to_owned(), Value::Object(hours));
    }
    if !meeting.is_empty() {
        root.insert("meeting".to_owned(), Value::Object(meeting));
    }

    if let Some(value) = form.get("meeting_tags") {
        let tags: Vec<String> = value
            .split(|character: char| character == ',' || character.is_whitespace())
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned)
            .collect();
        root.insert("meeting_tags".to_owned(), json!(tags));
    }

    let mut source = Map::new();
    if let Some(value) = form.get("source_kind") {
        source.insert("kind".to_owned(), json!(value));
    }
    if let Some(value) = form.get("source_protocol") {
        source.insert("protocol".to_owned(), json!(value));
    }
    if let Some(value) = form.get("source_host") {
        source.insert("host".to_owned(), json!(value));
    }
    if let Some(value) = form.get("source_port") {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            source.insert("port".to_owned(), Value::Null);
        } else {
            let port: u16 = trimmed
                .parse()
                .map_err(|_| "source port must be an integer between 0 and 65535".to_owned())?;
            source.insert("port".to_owned(), json!(port));
        }
    }
    if let Some(value) = form.get("source_base_path") {
        source.insert("base_path".to_owned(), json!(value));
    }
    if let Some(value) = form.get("source_username") {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            source.insert("username".to_owned(), Value::Null);
        } else {
            source.insert("username".to_owned(), json!(trimmed));
        }
    }
    if let Some(value) = form.get("source_tls") {
        source.insert("tls".to_owned(), json!(value));
    }
    if let Some(mode) = form.get("password_mode") {
        let password_value = match mode.trim() {
            "keep" | "" => None,
            "clear" => Some(json!("clear")),
            "set" => Some(json!({ "set": form.get("password").unwrap_or_default() })),
            "set_env" => Some(json!({ "set_env": form.get("password_env").unwrap_or_default() })),
            _ => return Err("password mode must be keep, set, set_env or clear".to_owned()),
        };
        if let Some(value) = password_value {
            source.insert("password".to_owned(), value);
        }
    }
    if !source.is_empty() {
        root.insert("source".to_owned(), Value::Object(source));
    }

    let mut poll = Map::new();
    if full_form || form.has("auto_sync") {
        poll.insert("auto_sync".to_owned(), json!(form.truthy("auto_sync")));
    }
    for (field, label) in [
        ("meeting_interval_s", "meeting interval"),
        ("idle_interval_s", "idle interval"),
        ("mail_interval_s", "mail interval"),
        ("backoff_max_s", "backoff max"),
    ] {
        if let Some(value) = form.get(field) {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                if full_form {
                    return Err(format!("{label} must be an integer"));
                }
                continue;
            }
            let parsed: i64 = trimmed
                .parse()
                .map_err(|_| format!("{label} must be an integer"))?;
            poll.insert(field.to_owned(), json!(parsed));
        }
    }
    if let Some(value) = form.get("jitter") {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            if full_form {
                return Err("jitter must be a number".to_owned());
            }
        } else {
            let parsed: f64 = trimmed
                .parse()
                .map_err(|_| "jitter must be a number".to_owned())?;
            poll.insert("jitter".to_owned(), json!(parsed));
        }
    }
    if !poll.is_empty() {
        root.insert("poll".to_owned(), Value::Object(poll));
    }

    if full_form || form.has("lazy_drafts") {
        root.insert(
            "sync".to_owned(),
            json!({ "lazy_drafts": form.truthy("lazy_drafts") }),
        );
    }

    let mut ui = Map::new();
    if let Some(value) = form.get("default_mode") {
        ui.insert("default_mode".to_owned(), json!(value));
    }
    if let Some(value) = form.get("bar_color") {
        ui.insert("bar_color".to_owned(), json!(value));
    }
    if !ui.is_empty() {
        root.insert("ui".to_owned(), Value::Object(ui));
    }

    if root.is_empty() {
        return Err("No settings fields submitted".to_owned());
    }
    SettingsPatch::from_json_value(&Value::Object(root)).map_err(bounded_error)
}

async fn ui_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        let patch = match build_settings_patch(&form) {
            Ok(patch) => patch,
            Err(message) => return Ok(meta.redirect(None, Some(&message))),
        };
        match apply_settings_update(&state, &runtime, &patch) {
            Ok(outcome) => {
                let mut notice = format!("Settings saved for {}", outcome.view.meeting_id);
                if outcome.mail_tags_changed {
                    if let Some(count) = outcome.backfill_new_messages {
                        notice.push_str(&format!(
                            "; mail tags updated, central mail synced ({count} new message(s))"
                        ));
                    } else if outcome.mail_backfill_error.is_none() {
                        notice.push_str("; mail tags updated");
                    }
                    if let Some(error) = outcome.mail_backfill_error {
                        notice.push_str(&format!(
                            "; mail tags updated but central mail sync failed: {}",
                            bounded_error(&error)
                        ));
                    }
                    if let Some(error) = outcome.supervisor_sync_error {
                        notice.push_str(&format!(
                            "; mail tags saved locally but supervisor metadata sync failed: {}",
                            bounded_error(&error)
                        ));
                    }
                }
                Ok(meta.redirect(Some(&notice), None))
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_mail_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = form_meta_settings(state.public_prefix(), &form);
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        let mode = form
            .get("selection_mode")
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let selection: Vec<String> = match mode.as_str() {
            "all" => Vec::new(),
            "selected" => form
                .all("mail_sources")
                .into_iter()
                .map(str::to_owned)
                .collect(),
            "" => {
                if form.truthy("all_enabled") || form.truthy("default_all") {
                    Vec::new()
                } else {
                    form.all("mail_sources")
                        .into_iter()
                        .map(str::to_owned)
                        .collect()
                }
            }
            other => {
                return Ok(meta.redirect(
                    None,
                    Some(&format!(
                        "Selection mode must be all or selected (got {other})"
                    )),
                ))
            }
        };
        let Some(client) = runtime.central_mail_client().cloned() else {
            return Ok(meta.redirect(
                None,
                Some("Central shared mail is unavailable; source selection was not changed."),
            ));
        };
        let mut sources = match client.list_sources() {
            Ok(list) => list,
            Err(error) => {
                return Ok(meta.redirect(
                    None,
                    Some(&format!(
                        "Central shared mail is unavailable; source selection was not changed: {}",
                        bounded_error(error)
                    )),
                ))
            }
        };
        sources.sort_by(|left, right| left.name.cmp(&right.name));
        let validated = match validate_mail_source_selection(&selection, &sources) {
            Ok(validated) => validated,
            Err(message) => return Ok(meta.redirect(None, Some(&message))),
        };
        match update_mail_sources(runtime.folder(), &validated) {
            Ok(_) => {
                let notice = if validated.is_empty() {
                    "Shared mail selection saved: all enabled global sources (default)".to_owned()
                } else {
                    format!(
                        "Shared mail selection saved ({} source(s))",
                        validated.len()
                    )
                };
                Ok(meta.redirect(Some(&notice), None))
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

async fn ui_mail_backfill(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = form_meta_settings(state.public_prefix(), &form);
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        if runtime.central_mail_client().is_none() {
            return Ok(meta.redirect(
                None,
                Some("Central shared mail is unavailable; backfill was not started."),
            ));
        }
        if form
            .get("confirm")
            .is_some_and(|value| !is_truthy(value))
        {
            return Ok(meta.redirect(None, Some("Backfill confirmation is required.")));
        }
        match runtime.ingest_central_mail() {
            Ok(outcome) => {
                let report = outcome.outcome;
                let phase = if report.backfill {
                    "backfill"
                } else {
                    "incremental"
                };
                let notice = format!(
                    "Central mail {} complete: {} new message(s), {} examined, {} skipped, {} mention(s)",
                    phase,
                    report.new_messages,
                    report.examined,
                    report.skipped,
                    report.mentions
                );
                Ok(meta.redirect(Some(&notice), None))
            }
            Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
        }
    })
    .await
}

fn parse_export_options(form: &FormData) -> ExportOptions {
    let full_form = form.has("export_form");
    let tracked_only = match form.get("scope") {
        Some(scope) => !scope.trim().eq_ignore_ascii_case("all"),
        None => match form.get("tracked_only") {
            Some(value) => is_truthy(value),
            None => true,
        },
    };
    let agenda_item = form
        .get("agenda_item")
        .or_else(|| form.get("agenda"))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let flag = |name: &str, default: bool| -> bool {
        match form.get(name) {
            Some(value) => is_truthy(value),
            None => {
                if full_form {
                    false
                } else {
                    default
                }
            }
        }
    };
    ExportOptions {
        tracked_only,
        agenda_item,
        include_lineage: flag("include_lineage", true),
        include_timeline: flag("include_timeline", true),
        include_artifacts: flag("include_artifacts", true),
        include_notes: flag("include_notes", true),
        include_meeting_notes: flag("include_meeting_notes", true),
        include_state: flag("include_state", true),
        include_mail: flag("include_mail", false),
    }
}

fn export_download_url(options: &ExportOptions, prefix: &str) -> String {
    let bool_flag = |value: bool| if value { "1" } else { "0" };
    let mut url = format!(
        "/api/export/markdown?tracked_only={}&include_lineage={}&include_timeline={}&\
         include_artifacts={}&include_notes={}&include_meeting_notes={}&include_state={}&include_mail={}",
        bool_flag(options.tracked_only),
        bool_flag(options.include_lineage),
        bool_flag(options.include_timeline),
        bool_flag(options.include_artifacts),
        bool_flag(options.include_notes),
        bool_flag(options.include_meeting_notes),
        bool_flag(options.include_state),
        bool_flag(options.include_mail),
    );
    if let Some(agenda) = options
        .agenda_item
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        url.push_str("&agenda_item=");
        url.push_str(&encode_component(agenda));
    }
    prefix_path(prefix, &url)
}

fn export_options_summary(options: &ExportOptions) -> String {
    let mut parts = vec![if options.tracked_only {
        "tracked TDocs only".to_owned()
    } else {
        "all TDocs".to_owned()
    }];
    if let Some(agenda) = options
        .agenda_item
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("agenda {agenda}"));
    }
    let mut sections = Vec::new();
    if options.include_lineage {
        sections.push("lineage");
    }
    if options.include_timeline {
        sections.push("timeline");
    }
    if options.include_artifacts {
        sections.push("artifacts");
    }
    if options.include_notes {
        sections.push("notes");
    }
    if options.include_meeting_notes {
        sections.push("meeting notes");
    }
    if options.include_state {
        sections.push("state");
    }
    if options.include_mail {
        sections.push("mail");
    }
    parts.push(if sections.is_empty() {
        "no sections".to_owned()
    } else {
        format!("include {}", sections.join(", "))
    });
    parts.join("; ")
}

fn export_preview_response(
    shell: PageShell,
    runtime: Arc<SessionRuntime>,
    options: ExportOptions,
    download: bool,
) -> Result<Response, Response> {
    let folder =
        glue_meetings::folder::MeetingFolder::open(runtime.folder().root()).map_err(|error| {
            plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
        })?;
    let markdown = render_markdown(&folder, &options, runtime.now()).map_err(|error| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, &bounded_error(error))
    })?;
    if markdown.len() > MAX_EXPORT_BYTES {
        return Err(plain_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "rendered markdown exceeds export limit",
        ));
    }
    if download {
        let mut response = markdown.into_response();
        *response.status_mut() = StatusCode::OK;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        );
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"mirko-export.md\""),
        );
        return Ok(response);
    }
    let template = SessionExportTemplate {
        download_url: export_download_url(&options, &shell.prefix),
        shell,
        markdown,
        options_summary: export_options_summary(&options),
    };
    Ok(render_response(&template, StatusCode::OK))
}

async fn export_preview_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let next_path = original_next_path(&uri);
    if let Err(response) = auth::require_operator_page(&state, &headers, &next_path) {
        return response;
    }
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", &next_path);
    let form = FormData::from_pairs(parse_pairs(raw_query.as_deref().unwrap_or("")));
    let options = parse_export_options(&form);
    blocking_ui(move || export_preview_response(shell, runtime, options, false)).await
}

async fn export_preview_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", "/?tab=settings");
    let options = parse_export_options(&form);
    let download = form.truthy("download");
    blocking_ui(move || export_preview_response(shell, runtime, options, download)).await
}

async fn ui_finalize(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let form = match read_form(body).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &form) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &form);
    let mirror = if form.has("finalize_form") {
        form.truthy("mirror")
    } else {
        form.get("mirror").map(is_truthy).unwrap_or(true)
    };
    let options = FinalizeOptions {
        include_mail: form.truthy("include_mail"),
        mirror,
    };
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || match runtime.finalize(&options, None) {
        Ok(outcome) => {
            let result = outcome.outcome;
            Ok(meta.redirect(
                Some(&format!(
                    "Finalized: {} written ({} mirror link(s), {})",
                    result.export_path, result.mirror_links, result.status
                )),
                None,
            ))
        }
        Err(error) => Ok(meta.redirect(None, Some(&bounded_error(error)))),
    })
    .await
}

// ---------------------------------------------------------------------------
// Bounded multipart parser (single workbook upload)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct UploadedFile {
    filename: String,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct UploadForm {
    fields: FormData,
    file: Option<UploadedFile>,
    file_error: Option<String>,
}

fn find_bytes(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() || needle.len() > haystack.len() - start {
        return None;
    }
    let first = needle[0];
    let mut offset = start;
    let last_start = haystack.len() - needle.len();
    while offset <= last_start {
        let slice = &haystack[offset..=last_start];
        let relative = slice.iter().position(|&byte| byte == first)?;
        let index = offset + relative;
        if haystack[index..index + needle.len()] == *needle {
            return Some(index);
        }
        offset = index + 1;
    }
    None
}

fn multipart_boundary(content_type: &str) -> Result<String, String> {
    let mut parts = content_type.split(';');
    let media_type = parts.next().unwrap_or("").trim();
    if !media_type.eq_ignore_ascii_case("multipart/form-data") {
        return Err("Content-Type must be multipart/form-data".to_owned());
    }
    let mut boundary = None;
    for part in parts {
        if let Some((key, value)) = part.split_once('=') {
            if key.trim().eq_ignore_ascii_case("boundary") {
                let mut value = value.trim().to_owned();
                if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
                    value = value[1..value.len() - 1].to_owned();
                }
                boundary = Some(value);
            }
        }
    }
    let boundary = boundary.ok_or_else(|| "multipart boundary is missing".to_owned())?;
    if boundary.is_empty()
        || boundary.len() > 200
        || boundary
            .chars()
            .any(|character| character.is_control() || character == '"' || character == '\\')
    {
        return Err("multipart boundary is invalid".to_owned());
    }
    Ok(boundary)
}

fn unquote_param(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut output = String::new();
        let mut escaped = false;
        for character in inner.chars() {
            if escaped {
                output.push(character);
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else {
                output.push(character);
            }
        }
        output
    } else {
        trimmed.to_owned()
    }
}

fn parse_disposition(value: &str) -> Result<(HashMap<String, String>, String), String> {
    let mut parts = value.split(';');
    let kind = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if kind != "form-data" {
        return Err("unsupported multipart Content-Disposition".to_owned());
    }
    let mut params = HashMap::new();
    for part in parts {
        if let Some((key, raw_value)) = part.split_once('=') {
            params.insert(key.trim().to_ascii_lowercase(), unquote_param(raw_value));
        }
    }
    let name = params
        .remove("name")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "multipart part is missing a form field name".to_owned())?;
    Ok((params, name))
}

fn parse_multipart(content_type: &str, body: &[u8]) -> Result<UploadForm, String> {
    let boundary = multipart_boundary(content_type)?;
    let delimiter = format!("--{boundary}");
    let delimiter_bytes = delimiter.as_bytes();
    if !body.starts_with(delimiter_bytes) {
        return Err("malformed multipart body: missing initial boundary".to_owned());
    }
    let separator = format!("\r\n--{boundary}");
    let separator_bytes = separator.as_bytes();
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut file: Option<UploadedFile> = None;
    let mut file_error: Option<String> = None;
    let mut position = delimiter_bytes.len();
    let mut part_count = 0usize;
    loop {
        if body[position..].starts_with(b"--") {
            break;
        }
        if !body[position..].starts_with(b"\r\n") {
            return Err("malformed multipart body: expected CRLF after boundary".to_owned());
        }
        position += 2;
        part_count += 1;
        if part_count > MAX_MULTIPART_PARTS {
            return Err("multipart body has too many parts".to_owned());
        }
        let Some(header_end) = find_bytes(body, b"\r\n\r\n", position) else {
            return Err("malformed multipart part: missing header terminator".to_owned());
        };
        if header_end - position > MAX_MULTIPART_HEADER_BYTES {
            return Err("malformed multipart part headers are too large".to_owned());
        }
        let header_bytes = &body[position..header_end];
        let header_text = std::str::from_utf8(header_bytes)
            .map_err(|_| "multipart part headers are not UTF-8".to_owned())?;
        let mut disposition: Option<&str> = None;
        for line in header_text.split("\r\n") {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-disposition") {
                    disposition = Some(value.trim());
                }
            }
        }
        let disposition = disposition
            .ok_or_else(|| "multipart part is missing Content-Disposition".to_owned())?;
        let (params, field_name) = parse_disposition(disposition)?;
        let content_start = header_end + 4;
        let next_boundary = find_bytes(body, separator_bytes, content_start)
            .ok_or_else(|| "malformed multipart body: missing closing boundary".to_owned())?;
        let content = &body[content_start..next_boundary];
        match params.get("filename") {
            Some(filename) => {
                let _ = &field_name;
                if filename.is_empty() {
                    // Empty file input: treat as no file selected.
                } else if file.is_some() {
                    return Err("only one uploaded file is accepted".to_owned());
                } else if filename.contains('/')
                    || filename.contains('\\')
                    || filename.chars().any(char::is_control)
                    || filename.len() > 255
                {
                    file_error = Some("uploaded filename is invalid".to_owned());
                } else {
                    file = Some(UploadedFile {
                        filename: filename.clone(),
                        bytes: content.to_vec(),
                    });
                }
            }
            None => {
                if content.len() > MAX_MULTIPART_TEXT_FIELD_BYTES {
                    return Err("multipart text field is too large".to_owned());
                }
                fields.push((field_name, String::from_utf8_lossy(content).into_owned()));
            }
        }
        position = next_boundary + separator_bytes.len();
        if fields.len() > MAX_FORM_PAIRS {
            return Err("too many multipart fields".to_owned());
        }
    }
    Ok(UploadForm {
        fields: FormData::from_pairs(fields),
        file,
        file_error,
    })
}

async fn ui_import_excel(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = auth::require_operator_page(&state, &headers, "/") {
        return response;
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = match read_body_bytes(body, MAX_UI_UPLOAD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let upload = match parse_multipart(&content_type, &bytes) {
        Ok(upload) => upload,
        Err(message) => return plain_response(StatusCode::BAD_REQUEST, &message),
    };
    if let Err(response) = verify_csrf_form(&state, &headers, &upload.fields) {
        return response;
    }
    let meta = FormMeta::from_form(state.public_prefix(), &upload.fields);
    if let Some(message) = upload.file_error {
        return meta.redirect(None, Some(&message));
    }
    let Some(file) = upload.file else {
        return meta.redirect(None, Some("Choose an .xlsx or .xls workbook to upload"));
    };
    let force = upload.fields.truthy("force");
    if file.bytes.is_empty() {
        return meta.redirect(None, Some("Uploaded workbook is empty"));
    }
    if file.bytes.len() > DEFAULT_MAX_UPLOAD_BYTES as usize {
        return meta.redirect(
            None,
            Some(&format!(
                "workbook exceeds {} bytes",
                DEFAULT_MAX_UPLOAD_BYTES
            )),
        );
    }
    let lowercase = file.filename.to_ascii_lowercase();
    if !(lowercase.ends_with(".xlsx") || lowercase.ends_with(".xls")) {
        return meta.redirect(None, Some("filename must end with .xlsx or .xls"));
    }
    let filename = file.filename.clone();
    let runtime = match mutation_runtime(&state) {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    blocking_ui(move || {
        let outcome = match runtime.upload_excel(&filename, &file.bytes, force) {
            Ok(outcome) => outcome,
            Err(error) => return Ok(meta.redirect(None, Some(&bounded_error(error)))),
        };
        let result = outcome.outcome;
        if let Err(error) = update_excel_path(runtime.as_ref(), &filename) {
            return Ok(meta.redirect(None, Some(&bounded_error(error))));
        }
        Ok(meta.redirect(
            Some(&format!(
                "Workbook {} {}: {} rows, {} edges, {} issues",
                filename,
                result.status.as_str(),
                result.row_count,
                result.edge_count,
                result.issue_count
            )),
            None,
        ))
    })
    .await
}

fn update_excel_path(
    runtime: &SessionRuntime,
    filename: &str,
) -> Result<(), glue_meetings::folder::MeetingFolderError> {
    let loaded = runtime.folder().load_config()?;
    let mut config = loaded.config;
    config.paths.excel = filename.to_owned();
    runtime.folder().update_config(&config)?;
    Ok(())
}
