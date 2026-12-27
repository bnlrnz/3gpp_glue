//! Embedded shared UI assets.
//!
//! The committed build outputs under `web/dist/` and the tool favicons under
//! `crates/glue-web/static/logos/` are included directly so the binary has no
//! runtime dependency on Node or the source tree.

use axum::body::Body;
use axum::extract::Path;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

pub const APP_CSS: &str = include_str!("../../../web/dist/app.css");
pub const APP_JS: &str = include_str!("../../../web/dist/app.js");

macro_rules! logo {
    ($name:literal, $content_type:literal) => {
        (
            concat!("logos/", $name),
            include_bytes!(concat!("../static/logos/", $name)) as &'static [u8],
            $content_type,
        )
    };
}

static LOGOS: &[(&str, &[u8], &str)] = &[
    logo!("hub.svg", "image/svg+xml"),
    logo!("hub.ico", "image/x-icon"),
    logo!("hub-32.png", "image/png"),
    logo!("hub-180.png", "image/png"),
    logo!("spec-butler.svg", "image/svg+xml"),
    logo!("spec-butler.ico", "image/x-icon"),
    logo!("spec-butler-32.png", "image/png"),
    logo!("spec-butler-180.png", "image/png"),
    logo!("specs.svg", "image/svg+xml"),
    logo!("spec.svg", "image/svg+xml"),
    logo!("scas-browser.svg", "image/svg+xml"),
    logo!("scas-browser.ico", "image/x-icon"),
    logo!("scas-browser-32.png", "image/png"),
    logo!("scas-browser-180.png", "image/png"),
    logo!("scas.svg", "image/svg+xml"),
    logo!("sa3-doc-manager.svg", "image/svg+xml"),
    logo!("sa3-doc-manager.ico", "image/x-icon"),
    logo!("sa3-doc-manager-32.png", "image/png"),
    logo!("sa3-doc-manager-180.png", "image/png"),
    logo!("stats.svg", "image/svg+xml"),
    logo!("stats.ico", "image/x-icon"),
    logo!("stats-32.png", "image/png"),
    logo!("stats-180.png", "image/png"),
    logo!("analytics.svg", "image/svg+xml"),
    logo!("analytics.ico", "image/x-icon"),
    logo!("analytics-32.png", "image/png"),
    logo!("analytics-180.png", "image/png"),
    logo!("ais-report.svg", "image/svg+xml"),
    logo!("ais-report.ico", "image/x-icon"),
    logo!("ais-report-32.png", "image/png"),
    logo!("ais-report-180.png", "image/png"),
    logo!("meetings.svg", "image/svg+xml"),
    logo!("meetings.ico", "image/x-icon"),
    logo!("meetings-32.png", "image/png"),
    logo!("meetings-180.png", "image/png"),
    logo!("mail.svg", "image/svg+xml"),
    logo!("mail.ico", "image/x-icon"),
    logo!("mail-32.png", "image/png"),
    logo!("mail-180.png", "image/png"),
    logo!("health.svg", "image/svg+xml"),
    logo!("health.ico", "image/x-icon"),
    logo!("health-32.png", "image/png"),
    logo!("health-180.png", "image/png"),
    logo!("activity.svg", "image/svg+xml"),
    logo!("activity.ico", "image/x-icon"),
    logo!("activity-32.png", "image/png"),
    logo!("activity-180.png", "image/png"),
];

/// Embedded logo bytes and content type for a `logos/<name>` asset path.
pub(crate) fn logo_asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    LOGOS
        .iter()
        .find(|(candidate, _, _)| *candidate == path)
        .map(|(_, bytes, content_type)| (*bytes, *content_type))
}

/// Builds the immutable response for one embedded logo asset.
pub(crate) fn logo_response(name: &str) -> Response {
    let path = format!("logos/{name}");
    match logo_asset(&path) {
        Some((bytes, content_type)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=86400"),
                ),
            ],
            Body::from(bytes),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) async fn app_css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS)
}

pub(crate) async fn app_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        APP_JS,
    )
}

pub(crate) async fn logo(Path(name): Path<String>) -> Response {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    logo_response(&name)
}
