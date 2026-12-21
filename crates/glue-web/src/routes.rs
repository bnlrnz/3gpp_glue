//! Role router composition, public placeholder pages and health/status
//! manifests.
//!
//! Every role mounts the same internal manifest routes on `/internal/v1/...`.
//! Those paths are never mounted on a public router.

use std::collections::BTreeMap;

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use glue_core::config::Role;
use serde::{Deserialize, Serialize};

use crate::assets::{app_css, app_js};
use crate::auth;
use crate::security::security_headers;
use crate::state::AppState;
use crate::templates::{
    manifest_name, render_response, role_display_name, ActivityTemplate, HealthTemplate,
    HomeTemplate, PageShell, APP_VERSION,
};

/// Stable health JSON returned by `/healthz`, `/internal/v1/health` and the
/// SA3 `/health` route.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub status: String,
    pub role: String,
    pub version: String,
}

/// Health summary embedded in the status manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestHealth {
    pub ok: bool,
    pub detail: String,
}

/// Data summary embedded in the status manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestData {
    pub updated_at: Option<String>,
    pub counts: BTreeMap<String, u64>,
}

/// Stable relative links embedded in the status manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestLinks {
    pub home: String,
    pub health: String,
    pub status: String,
}

/// Role status manifest returned by `/api/status` and
/// `/internal/v1/status`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusManifest {
    pub name: String,
    pub role: String,
    pub version: String,
    pub health: ManifestHealth,
    pub data: ManifestData,
    pub capabilities: Vec<String>,
    pub links: ManifestLinks,
}

/// Builds the stable health payload for a role.
pub fn health_manifest(role: Role) -> HealthResponse {
    HealthResponse {
        status: "ok".to_owned(),
        role: role.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
    }
}

/// Builds the placeholder status manifest for a role.
pub fn status_manifest(role: Role) -> StatusManifest {
    StatusManifest {
        name: manifest_name(role).to_owned(),
        role: role.as_str().to_owned(),
        version: APP_VERSION.to_owned(),
        health: ManifestHealth {
            ok: true,
            detail: "role skeleton is running".to_owned(),
        },
        data: ManifestData {
            updated_at: None,
            counts: BTreeMap::new(),
        },
        capabilities: Vec::new(),
        links: ManifestLinks {
            home: "/".to_owned(),
            health: "/healthz".to_owned(),
            status: "/api/status".to_owned(),
        },
    }
}

async fn healthz(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(health_manifest(state.role()))
}

async fn api_status(State(state): State<AppState>) -> Json<StatusManifest> {
    Json(status_manifest(state.role()))
}

/// Internal router mounted on the separate internal listener for every role.
pub fn internal_router(state: &AppState) -> Router {
    Router::new()
        .route("/internal/v1/health", get(healthz))
        .route("/internal/v1/status", get(api_status))
        .with_state(state.clone())
        .layer(middleware::from_fn(security_headers))
}

fn home_summary(role: Role) -> &'static str {
    match role {
        Role::Hub => "Overview of Glue roles, operations and recent changes.",
        Role::Specs => "Archive index, title catalog, search and fetching.",
        Role::Scas => "SCAS viewer, ingestion, updates and reports.",
        Role::Stats => "Analytics datasets, recipes and chart generation.",
        Role::Sa3 => "Meeting indexes, filters, contribution tables and downloads.",
        Role::MeetingsSupervisor => "Mirko session supervisor and public gateway.",
        Role::Session => "Mirko meeting session.",
    }
}

fn home_message(role: Role) -> &'static str {
    match role {
        Role::Hub => {
            "The Hub shell is running. Overview cards, meeting windows, operations and changes arrive in later tasks."
        }
        Role::Specs => "The Specs role shell is running. Archive and catalog features arrive in later tasks.",
        Role::Scas => "The SCAS role shell is running. Ingestion and viewer features arrive in later tasks.",
        Role::Stats => "The Stats role shell is running. It is served over the internal listener only.",
        Role::Sa3 => "The SA3 role shell is running. Meeting index and table features arrive in later tasks.",
        Role::MeetingsSupervisor => {
            "The supervisor shell is running. Gateway routing and session lifecycle arrive in later tasks."
        }
        Role::Session => "The Mirko session shell is running. Session features arrive in later tasks.",
    }
}

async fn role_home(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let role = state.role();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", "/");
    let template = HomeTemplate {
        shell,
        heading: role_display_name(role).to_owned(),
        summary: home_summary(role).to_owned(),
        status_label: "operational".to_owned(),
        message: home_message(role).to_owned(),
    };
    render_response(&template, StatusCode::OK)
}

async fn hub_health_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "health", "/health");
    let template = HealthTemplate {
        shell,
        message: "Module health manifests, operation freshness and inventory will appear here."
            .to_owned(),
    };
    render_response(&template, StatusCode::OK)
}

async fn hub_activity_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "activity", "/activity");
    let template = ActivityTemplate {
        shell,
        message: "Unified operations and the change feed will appear here.".to_owned(),
    };
    render_response(&template, StatusCode::OK)
}

async fn redirect_to_activity() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, HeaderValue::from_static("/activity"))],
    )
        .into_response()
}

fn static_routes() -> Router<AppState> {
    Router::new()
        .route("/static/app.css", get(app_css))
        .route("/static/app.js", get(app_js))
}

fn health_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/status", get(api_status))
}

fn hub_routes() -> Router<AppState> {
    health_routes()
        .route("/", get(role_home))
        .route("/health", get(hub_health_page))
        .route("/activity", get(hub_activity_page))
        .route("/changes", get(redirect_to_activity))
        .route("/actions", get(redirect_to_activity))
}

fn simple_role_routes() -> Router<AppState> {
    health_routes().route("/", get(role_home))
}

fn sa3_routes() -> Router<AppState> {
    health_routes()
        .route("/", get(role_home))
        .route("/health", get(healthz))
}

fn supervisor_public_routes() -> Router<AppState> {
    Router::new().route("/healthz", get(healthz))
}

fn build_public_router(state: &AppState) -> Option<Router> {
    let role = state.role();
    if matches!(role, Role::Stats | Role::Session) {
        return None;
    }
    if role == Role::MeetingsSupervisor && state.config().public_listener.is_none() {
        return None;
    }

    let mut router = match role {
        Role::Hub => hub_routes(),
        Role::Specs | Role::Scas => simple_role_routes(),
        Role::Sa3 => sa3_routes(),
        Role::MeetingsSupervisor => supervisor_public_routes(),
        Role::Stats | Role::Session => return None,
    };
    router = router.merge(static_routes());
    if state.auth_config().is_some() {
        router = router
            .route("/login", get(auth::login_page).post(auth::login_submit))
            .route("/logout", post(auth::logout));
    }
    Some(
        router
            .with_state(state.clone())
            .layer(middleware::from_fn(security_headers)),
    )
}

/// A role's routers plus shared state.
#[derive(Clone)]
pub struct RoleApp {
    pub public: Option<Router>,
    pub internal: Router,
    pub state: AppState,
}

/// Builds the public (when applicable) and internal routers for a config's
/// role. Fails closed when auth is required but cannot be resolved.
pub fn build_role_app(
    config: glue_core::config::Config,
) -> Result<RoleApp, crate::error::WebError> {
    config
        .validate()
        .map_err(|error| crate::error::WebError::InvalidConfig(error.to_string()))?;
    let state = AppState::from_config(config)?;
    let public = build_public_router(&state);
    let internal = internal_router(&state);
    Ok(RoleApp {
        public,
        internal,
        state,
    })
}
