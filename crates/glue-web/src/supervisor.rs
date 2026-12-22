//! Supervisor public dynamic gateway router (S7-13).
//!
//! Mounts `/<slug>` and `/<slug>/<rest>` on the `meetings-supervisor`
//! public listener. Every dynamic request validates the first path segment as
//! a public session slug, resolves a routable (`starting`/`running`,
//! non-trashed) session from the supervisor registry and forwards the request
//! through the shared [`GatewayProxy`](crate::gateway::GatewayProxy) with the
//! `/<slug>` prefix stripped.
//!
//! Unknown, reserved, inactive and invalid slugs always return the same
//! generic `404` response before any session lookup detail can leak. Static
//! routes (`/healthz`, `/api/status`, `/static/...`, optional login routes)
//! are registered separately and keep precedence over the dynamic patterns.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::any;
use axum::Router;

use crate::gateway::{
    generic_error_response, generic_not_found, validate_public_slug, MAX_REQUEST_TARGET_BYTES,
};
use crate::state::AppState;

/// Dynamic public routes for the supervisor gateway role.
pub(crate) fn gateway_routes() -> Router<AppState> {
    Router::new()
        .route("/{slug}", any(supervisor_gateway))
        .route("/{slug}/", any(supervisor_gateway))
        .route("/{slug}/{*rest}", any(supervisor_gateway))
}

/// Returns the raw first path segment (`<slug>`) of an origin-form path.
fn first_segment(path: &str) -> Option<&str> {
    let rest = path.strip_prefix('/')?;
    let segment = rest.split('/').next().unwrap_or("");
    if segment.is_empty() {
        None
    } else {
        Some(segment)
    }
}

/// Public gateway handler for `/<slug>` and `/<slug>/<rest>`.
pub async fn supervisor_gateway(State(state): State<AppState>, request: Request) -> Response {
    if request.uri().scheme().is_some() || request.uri().authority().is_some() {
        return generic_error_response(StatusCode::BAD_REQUEST);
    }
    let target_len = request
        .uri()
        .path_and_query()
        .map_or(0, |value| value.as_str().len());
    if target_len == 0 || target_len > MAX_REQUEST_TARGET_BYTES {
        return generic_error_response(StatusCode::BAD_REQUEST);
    }

    let Some(slug) = first_segment(request.uri().path()) else {
        return generic_not_found();
    };
    if validate_public_slug(slug).is_err() {
        return generic_not_found();
    }
    let prefix = format!("/{slug}");
    if let Some(rest) = request.uri().path().strip_prefix(&prefix) {
        if rest == "/internal" || rest.starts_with("/internal/") {
            return generic_not_found();
        }
    }

    let Some(runtime) = state.supervisor_runtime().cloned() else {
        return generic_not_found();
    };
    let Some(proxy) = state.gateway_proxy().cloned() else {
        return generic_not_found();
    };

    let registry = runtime.registry().clone();
    let lookup_slug = slug.to_owned();
    let lookup =
        tokio::task::spawn_blocking(move || registry.get_routable_session_by_slug(&lookup_slug))
            .await;
    let session = match lookup {
        Ok(Ok(Some(session))) => session,
        // Unknown slugs, inactive/trashed sessions and registry failures all
        // collapse to the same generic response without leaking existence.
        _ => return generic_not_found(),
    };

    proxy
        .forward(request, &session.socket_path, Some(&prefix))
        .await
}
