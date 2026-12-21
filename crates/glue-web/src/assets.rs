//! Embedded shared UI assets.
//!
//! The committed build outputs under `web/dist/` are included directly so the
//! binary has no runtime dependency on Node or the source tree.

use axum::http::header;
use axum::response::IntoResponse;

pub const APP_CSS: &str = include_str!("../../../web/dist/app.css");
pub const APP_JS: &str = include_str!("../../../web/dist/app.js");

pub(crate) async fn app_css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS)
}

pub(crate) async fn app_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        APP_JS,
    )
}
