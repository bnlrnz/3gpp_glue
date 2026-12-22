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

#[derive(Clone)]
pub struct NavItem {
    pub label: &'static str,
    pub href: &'static str,
    pub active: bool,
}

/// Shared shell context available to every Askama page template.
#[derive(Clone)]
pub struct PageShell {
    pub role_id: &'static str,
    pub role_name: &'static str,
    pub version: &'static str,
    pub nav: Vec<NavItem>,
    pub operator: bool,
    pub auth_enabled: bool,
    pub csrf_token: String,
    pub login_href: String,
}

impl PageShell {
    /// Builds shell data for the current request.
    pub fn new(state: &AppState, session: Option<&Session>, active: &str, next_path: &str) -> Self {
        let role = state.role();
        let auth_enabled = state.auth_config().is_some();
        let operator = session.is_some_and(Session::authenticated);
        let csrf_token = session
            .map(|session| session.csrf_token().to_owned())
            .unwrap_or_default();
        let login_href = if auth_enabled {
            crate::auth::login_href(next_path)
        } else {
            String::new()
        };
        Self {
            role_id: role.as_str(),
            role_name: role_display_name(role),
            version: APP_VERSION,
            nav: nav_for_role(role, active),
            operator,
            auth_enabled,
            csrf_token,
            login_href,
        }
    }
}

fn nav_for_role(role: Role, active: &str) -> Vec<NavItem> {
    match role {
        Role::Hub => vec![
            NavItem {
                label: "Overview",
                href: "/",
                active: active == "home",
            },
            NavItem {
                label: "Health",
                href: "/health",
                active: active == "health",
            },
            NavItem {
                label: "Activity",
                href: "/activity",
                active: active == "activity",
            },
            NavItem {
                label: "Analytics",
                href: "/analytics",
                active: active == "analytics",
            },
            NavItem {
                label: "AIS report",
                href: "/ais-report",
                active: active == "ais_report",
            },
            NavItem {
                label: "Meetings",
                href: "/meetings",
                active: active == "meetings",
            },
            NavItem {
                label: "Mail",
                href: "/mail",
                active: active == "mail",
            },
        ],
        Role::Scas => vec![
            NavItem {
                label: "Documents",
                href: "/",
                active: active == "home",
            },
            NavItem {
                label: "Search",
                href: "/search",
                active: active == "search",
            },
            NavItem {
                label: "Updates",
                href: "/updates",
                active: active == "updates",
            },
        ],
        Role::Sa3 => vec![NavItem {
            label: "Web UI",
            href: "/",
            active: active == "home",
        }],
        _ => vec![NavItem {
            label: "Overview",
            href: "/",
            active: active == "home",
        }],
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
}

#[derive(Template)]
#[template(path = "health.html")]
pub struct HealthTemplate {
    pub shell: PageShell,
    pub message: String,
}

#[derive(Template)]
#[template(path = "activity.html")]
pub struct ActivityTemplate {
    pub shell: PageShell,
    pub pull_errors: Vec<String>,
    pub operations: Vec<OperationRow>,
    pub events: Vec<EventRow>,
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
