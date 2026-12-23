#![forbid(unsafe_code)]
#![recursion_limit = "512"]
//! HTTP adapters, shared Askama shell and operator auth/session/CSRF
//! primitives for Glue roles.
//!
//! Domain crates never depend on this crate; `glue-cli` composes role routers
//! with [`build_role_app`]. See [`auth`] for route-protection helpers and
//! [`listener`] for binding and serving the public/internal listeners.

pub mod aisreport;
pub mod analytics;
pub mod assets;
pub mod auth;
mod cookies;
pub mod error;
pub mod gateway;
pub mod hub;
pub mod hub_actions;
pub mod hub_activity;
pub mod hub_daily;
pub mod hub_health;
pub mod hub_mail;
pub mod hub_migrate;
pub mod hub_mirko;
pub mod hub_notify;
pub mod hub_pages;
pub mod internal_http;
pub mod listener;
pub mod meetings_api;
pub mod meetings_mail_api;
pub mod openapi;
pub mod routes;
pub mod sa3;
pub mod sa3_api;
pub mod scas;
pub mod scas_api;
pub mod security;
pub mod session;
pub mod session_api;
pub mod session_ui;
pub mod specs_api;
pub mod state;
pub mod stats_api;
pub mod supervisor;
pub mod templates;

pub use auth::{
    constant_time_eq, csrf_token, is_operator, require_csrf, require_operator_api,
    require_operator_page, safe_next_path, session_for_request, verify_csrf,
};
pub use error::WebError;
pub use hub::{
    AggregatedEvent, DummyOperationRequest, EventQuery, HubError, HubRuntime, PullSummary,
    SourcePullSummary, HUB_MIGRATIONS, HUB_SOURCE,
};
pub use hub_actions::{
    action_resource, job_resource, sanitize_trigger, scas_new_documents, HubActions,
    HubActionsError, HUB_ACTION_OPERATION_KIND, HUB_JOB_OPERATION_KIND,
};
pub use hub_activity::{
    ActivityData, EventView, FeedFilters, FeedPage, FeedQueryParams, OperationStatusView,
    OperationsStatusResponse,
};
pub use hub_daily::{
    daily_event_cursor, daily_jobs, last_daily_report, run_daily, run_daily_with, DailyError,
    DailyJobResult, DailyReport, DAILY_EVENT_CURSOR_META_KEY, DAILY_REPORT_META_KEY,
};
pub use hub_health::{
    collect_health, collect_inventory, collect_snapshot, hub_status_manifest,
    parse_manifest_summary, HealthReport, HealthSnapshot, HealthWarning, HubManifestSummary,
    InventoryCount, InventorySummary, JobHealth, ServiceHealth, PROBE_TIMEOUT, STALE_AFTER_S,
};
pub use hub_pages::{
    build_daily_summary, build_health_view, build_home_view, safe_href, AnalyticsSnippet,
    DailyJobSummary, DailySummaryView, HealthJobRow, HealthServiceRow, HubHealthView, HubHomeView,
    HubToolCard, PeerCountRow, HEALTH_AUTO_REFRESH_SECONDS,
};
pub use listener::{
    bind_config_listeners, bind_listener, serve_bound_listeners, serve_public_and_internal,
    BoundAddr, BoundListener, BoundListeners,
};
pub use routes::{
    build_role_app, build_role_app_with_sa3, build_role_app_with_scas, build_role_app_with_session,
    build_role_app_with_specs, build_role_app_with_stats, build_role_app_with_supervisor,
    build_role_app_with_supervisor_and_mail, build_role_app_with_supervisor_proxy, health_manifest,
    internal_router, status_manifest, EventFeedResponse, HealthResponse, InternalEventsResponse,
    LegacyCapability, ManifestData, ManifestHealth, ManifestLinks, OperationsResponse, RoleApp,
    SpecsHealthResponse, SpecsManifestLinks, SpecsPublicStatus, SpecsSearchResponse,
    StatusManifest,
};
pub use state::{AppState, Session, SESSION_TTL_SECONDS};
pub use templates::APP_VERSION;
