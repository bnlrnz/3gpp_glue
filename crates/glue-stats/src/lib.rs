#![forbid(unsafe_code)]
//! Stats role: portal ingest, resolution, analytics and chart/GIF rendering.
//!
//! The rendering foundation lives in [`render`]; Phase 4 adds the legacy chart
//! classes, recipes and analytics on top of it.

pub mod db;
pub mod render;
pub mod schema;
pub mod settings;
pub mod snapshots;

pub use render::{
    chart_sidecar_path, load_bundled_font, render_bar_gif, render_static_bar_png, AnimationFrame,
    AnimationOptions, ChartSidecar, ChartSpec, Dimensions, RenderError, RgbColor,
    ANIMATION_DATA_FORMAT, ANIMATION_TIMELINE_KIND, BUNDLED_FONT_BOLD, BUNDLED_FONT_REGULAR,
    DEFAULT_DPI, DEFAULT_FIGSIZE_IN, FONT_FAMILY, STATIC_CHART_KIND, STATIC_DPI,
};
