//! Askama page models and the shared shell context.
//!
//! Templates never require inline scripts or styles. All pages inherit the
//! same shell (`base.html`) with a skip link, role-aware navigation and the
//! operator login/logout controls.

use askama::Template;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use glue_core::config::Role;
use glue_specs::SpecEntry;

use crate::hub_activity::{FeedPage, OperationStatusView};
use crate::hub_pages::{HubHealthView, HubHomeView};
use crate::state::{AppState, Session};

/// Package version reported by health and status manifests and in the shell.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Human-readable role label used in the shell title and navigation.
pub fn role_display_name(role: Role) -> &'static str {
    match role {
        Role::Hub => "Hub",
        Role::Specs => "Specs",
        Role::Scas => "SCAS",
        Role::Stats => "Stats",
        Role::Sa3 => "SA3",
        Role::MeetingsSupervisor => "Meetings",
        Role::Session => "Session",
    }
}

/// Stable human-readable role name used in status manifests.
pub fn manifest_name(role: Role) -> &'static str {
    match role {
        Role::Hub => "3GPP Hub",
        Role::Specs => "Spec Butler",
        Role::Scas => "SCAS Browser",
        Role::Stats => "3GPP Stats",
        Role::Sa3 => "SA3 Document Manager",
        Role::MeetingsSupervisor => "Mirko Supervisor",
        Role::Session => "Mirko Session",
    }
}

/// Embedded tool icon path (relative to `/static/`) for a role's pages.
pub fn role_icon_path(role: Role) -> &'static str {
    match role {
        Role::Hub => "logos/hub.svg",
        Role::Specs => "logos/spec-butler.svg",
        Role::Scas => "logos/scas-browser.svg",
        Role::Stats => "logos/stats.svg",
        Role::Sa3 => "logos/sa3-doc-manager.svg",
        Role::MeetingsSupervisor | Role::Session => "logos/meetings.svg",
    }
}

/// Embedded alternate favicon path for browsers preferring `.ico`.
pub fn role_icon_ico_path(role: Role) -> &'static str {
    match role {
        Role::Hub => "logos/hub.ico",
        Role::Specs => "logos/spec-butler.ico",
        Role::Scas => "logos/scas-browser.ico",
        Role::Stats => "logos/stats.ico",
        Role::Sa3 => "logos/sa3-doc-manager.ico",
        Role::MeetingsSupervisor | Role::Session => "logos/meetings.ico",
    }
}

/// Icon for the current page: Hub subpages use their own tool icon, other
/// roles use their role/tool icon.
fn page_icon_path(role: Role, active: &str) -> &'static str {
    if role == Role::Hub {
        match active {
            "analytics" => "logos/analytics.svg",
            "ais_report" => "logos/ais-report.svg",
            "health" => "logos/health.svg",
            "activity" => "logos/activity.svg",
            "mail" => "logos/mail.svg",
            "meetings" => "logos/meetings.svg",
            _ => "logos/hub.svg",
        }
    } else {
        role_icon_path(role)
    }
}

fn page_icon_ico_path(role: Role, active: &str) -> &'static str {
    if role == Role::Hub {
        match active {
            "analytics" => "logos/analytics.ico",
            "ais_report" => "logos/ais-report.ico",
            "health" => "logos/health.ico",
            "activity" => "logos/activity.ico",
            "mail" => "logos/mail.ico",
            "meetings" => "logos/meetings.ico",
            _ => "logos/hub.ico",
        }
    } else {
        role_icon_ico_path(role)
    }
}

#[derive(Clone)]
pub struct NavItem {
    pub label: &'static str,
    pub href: String,
    pub active: bool,
}

/// Shared shell context available to every Askama page template.
#[derive(Clone)]
pub struct PageShell {
    pub role_id: &'static str,
    pub role_name: &'static str,
    pub version: &'static str,
    /// Public path prefix (`/<slug>` for generated sessions, empty otherwise).
    pub prefix: String,
    pub nav: Vec<NavItem>,
    pub operator: bool,
    pub auth_enabled: bool,
    pub csrf_token: String,
    pub login_href: String,
    /// Role/tool icon URL for the favicon, topbar brand and page title.
    pub icon_href: String,
    /// Role/tool ICO favicon URL (empty when unavailable).
    pub icon_ico_href: String,
}

impl PageShell {
    /// Builds shell data for the current request.
    pub fn new(state: &AppState, session: Option<&Session>, active: &str, next_path: &str) -> Self {
        let role = state.role();
        let auth_enabled = state.auth_enabled();
        let operator = session.is_some_and(Session::authenticated);
        let csrf_token = session
            .map(|session| session.csrf_token().to_owned())
            .unwrap_or_default();
        let login_href = if auth_enabled {
            crate::auth::login_href(state, next_path)
        } else {
            String::new()
        };
        let prefix = state.public_prefix().to_owned();
        let icon_href = format!("{prefix}/static/{}", page_icon_path(role, active));
        let icon_ico_href = format!("{prefix}/static/{}", page_icon_ico_path(role, active));
        Self {
            role_id: role.as_str(),
            role_name: role_display_name(role),
            version: APP_VERSION,
            prefix,
            nav: nav_for_role(state, active),
            operator,
            auth_enabled,
            csrf_token,
            login_href,
            icon_href,
            icon_ico_href,
        }
    }
}

fn nav_item(state: &AppState, label: &'static str, href: &str, active: bool) -> NavItem {
    NavItem {
        label,
        href: state.public_url(href),
        active,
    }
}

fn nav_for_role(state: &AppState, active: &str) -> Vec<NavItem> {
    match state.role() {
        Role::Hub => vec![
            nav_item(state, "Overview", "/", active == "home"),
            nav_item(state, "Health", "/health", active == "health"),
            nav_item(state, "Activity", "/activity", active == "activity"),
            nav_item(state, "Analytics", "/analytics", active == "analytics"),
            nav_item(state, "AIS report", "/ais-report", active == "ais_report"),
            nav_item(state, "Meetings", "/meetings", active == "meetings"),
            nav_item(state, "Mail", "/mail", active == "mail"),
        ],
        Role::Scas => vec![
            nav_item(state, "Documents", "/", active == "home"),
            nav_item(state, "Search", "/search", active == "search"),
            nav_item(state, "Updates", "/updates", active == "updates"),
        ],
        Role::Sa3 => vec![nav_item(state, "Web UI", "/", active == "home")],
        Role::Session => vec![nav_item(state, "Lineage", "/", active == "home")],
        _ => vec![nav_item(state, "Overview", "/", active == "home")],
    }
}

/// Display row for one Hub operation in SSR tables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OperationRow {
    pub id: i64,
    pub status: String,
    pub kind: String,
    pub resource: String,
    pub created_at: String,
    pub finished_at: String,
    pub elapsed: String,
    pub detail: String,
}

/// Display row for one aggregated event in SSR tables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventRow {
    pub id: i64,
    pub created_at: String,
    pub source: String,
    pub severity: String,
    pub kind: String,
    pub key: String,
    pub operation_id: String,
}

/// Hub-only overview snippets rendered on the landing page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubOverview {
    pub operations: Vec<OperationRow>,
    pub events: Vec<EventRow>,
    pub pull_errors: Vec<String>,
}

#[derive(Template)]
#[template(path = "home.html")]
pub struct HomeTemplate {
    pub shell: PageShell,
    pub heading: String,
    pub summary: String,
    pub status_label: String,
    pub message: String,
    pub hub: Option<HubOverview>,
    pub hub_home: Option<HubHomeView>,
}

#[derive(Template)]
#[template(path = "health.html")]
pub struct HealthTemplate {
    pub shell: PageShell,
    pub message: String,
    pub health_view: Option<HubHealthView>,
}

#[derive(Template)]
#[template(path = "activity.html")]
pub struct ActivityTemplate {
    pub shell: PageShell,
    pub pull_errors: Vec<String>,
    pub notice: Option<String>,
    pub notice_kind: String,
    /// Configured jobs/actions with latest operation status.
    pub configured_operations: Vec<OperationStatusView>,
    /// Recent Hub operation rows (existing chronological log).
    pub operations: Vec<OperationRow>,
    /// Filtered/paginated aggregated change feed.
    pub feed: FeedPage,
}

/// One release option in the Specs SSR search form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseOption {
    pub value: u32,
    pub label: String,
    pub selected: bool,
}

/// Specs landing/search page rendered server-side from the live archive index.
#[derive(Template)]
#[template(path = "specs.html")]
pub struct SpecsHomeTemplate {
    pub shell: PageShell,
    pub query: String,
    pub latest_only: bool,
    pub release_selected_all: bool,
    pub releases: Vec<ReleaseOption>,
    pub results: Vec<SpecEntry>,
    pub result_count: usize,
    pub total: usize,
    pub health_label: String,
    pub health_detail: String,
    pub health_ok: bool,
    pub counts_summary: String,
    pub catalog_summary: String,
    pub catalog_error: String,
    pub no_results_message: String,
    pub fetch_note: String,
}

#[derive(Template)]
#[template(path = "login.html")]
pub struct LoginTemplate {
    pub shell: PageShell,
    pub error: Option<String>,
    pub csrf_token: String,
    pub next: String,
}

/// Renders an Askama template with a status code, returning a plain 500 on an
/// unexpected render failure.
pub(crate) fn render_response<T: Template>(template: &T, status: StatusCode) -> Response {
    match template.render() {
        Ok(html) => {
            let mut response = Html(html).into_response();
            *response.status_mut() = status;
            response
        }
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "template rendering failed",
        )
            .into_response(),
    }
}
