//! Bundled font loading for deterministic headless rendering.
//!
//! The renderer never discovers or reads system fonts. DejaVu Sans (regular
//! and bold) is embedded into the binary from `assets/fonts/` and registered
//! with plotters' `ab_glyph` backend before any text is drawn.

use std::sync::OnceLock;

use plotters::style::{register_font, FontStyle};

use super::RenderError;

/// Font family name used by plotters for the bundled font.
pub const FONT_FAMILY: &str = "Glue DejaVu Sans";

/// Embedded DejaVu Sans regular face.
pub const BUNDLED_FONT_REGULAR: &[u8] = include_bytes!("../../assets/fonts/DejaVuSans.ttf");

/// Embedded DejaVu Sans bold face.
pub const BUNDLED_FONT_BOLD: &[u8] = include_bytes!("../../assets/fonts/DejaVuSans-Bold.ttf");

static FONT_REGISTERED: OnceLock<()> = OnceLock::new();

/// Registers the bundled font faces with plotters.
///
/// Idempotent and thread-safe for the common path. The bundled assets are
/// validated once; a failure is reported as [`RenderError::Font`].
pub fn load_bundled_font() -> Result<(), RenderError> {
    if FONT_REGISTERED.get().is_some() {
        return Ok(());
    }

    register_font(FONT_FAMILY, FontStyle::Normal, BUNDLED_FONT_REGULAR)
        .map_err(|_| RenderError::Font("bundled DejaVuSans.ttf is not a valid font".to_owned()))?;
    register_font(FONT_FAMILY, FontStyle::Bold, BUNDLED_FONT_BOLD).map_err(|_| {
        RenderError::Font("bundled DejaVuSans-Bold.ttf is not a valid font".to_owned())
    })?;

    let _ = FONT_REGISTERED.set(());
    Ok(())
}
