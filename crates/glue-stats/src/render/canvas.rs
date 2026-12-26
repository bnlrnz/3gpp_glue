//! Shared RGB canvas, panel composition and deterministic drawing helpers.
//!
//! [`RgbImage`] is the common in-memory raster representation used by every
//! chart primitive. It is tightly bounded by [`MAX_DIMENSION_PX`] and
//! [`MAX_PIXELS`]. Drawing helpers in this module wrap `plotters`'
//! bitmap backend with the bundled DejaVu Sans font and pixel coordinates, so
//! every primitive produces opaque RGB frames deterministically.

use plotters::prelude::{
    BitMapBackend, Circle, Color, DrawingArea, FontStyle, FontTransform, IntoDrawingArea,
    PathElement, Polygon, RGBColor, Rectangle, TextStyle, WHITE,
};
use plotters::style::text_anchor::{HPos, Pos, VPos};
use plotters::style::IntoTextStyle;

use super::chart::encode_png;
use super::font::{load_bundled_font, FONT_FAMILY};
use super::{
    validate_single_line, Dimensions, RenderError, RgbColor, MAX_DIMENSION_PX, MAX_PIXELS,
};

const MAX_MEASURE_CHARS: usize = 4096;

/// Opaque RGB image in row-major order (`width * height * 3` bytes, R, G, B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbImage {
    /// Creates an image after validating dimensions and RGB buffer length.
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, RenderError> {
        let image = Self {
            width,
            height,
            pixels,
        };
        image.validate()?;
        Ok(image)
    }

    /// Creates a solid-colour image.
    pub fn filled(width: u32, height: u32, color: RgbColor) -> Result<Self, RenderError> {
        let expected = rgb_buffer_len(width, height)?;
        let mut pixels = vec![0u8; expected];
        let pixel = [color.r, color.g, color.b];
        for chunk in pixels.as_chunks_mut::<3>().0 {
            *chunk = pixel;
        }
        Self::new(width, height, pixels)
    }

    /// Creates an opaque white image.
    pub fn white(width: u32, height: u32) -> Result<Self, RenderError> {
        Self::filled(width, height, RgbColor::new(255, 255, 255))
    }

    /// Validates size limits and that `pixels` is exactly `width * height * 3`.
    pub fn validate(&self) -> Result<(), RenderError> {
        let expected = rgb_buffer_len(self.width, self.height)?;
        if self.pixels.len() != expected {
            return Err(RenderError::InvalidDimensions {
                width: self.width,
                height: self.height,
                reason: "RGB pixel buffer length does not match dimensions and channels",
            });
        }
        Ok(())
    }

    /// Pixel dimensions as [`Dimensions`].
    pub fn dimensions(&self) -> Dimensions {
        Dimensions::new(self.width, self.height)
    }

    /// Encodes this image as a deterministic RGB8 PNG.
    pub fn encode_png(&self) -> Result<Vec<u8>, RenderError> {
        self.validate()?;
        encode_png(&self.pixels, self.dimensions())
    }

    /// Returns the colour of a pixel, or `None` when out of bounds.
    pub fn pixel(&self, x: u32, y: u32) -> Option<RgbColor> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let index = ((y as usize) * (self.width as usize) + (x as usize)) * 3;
        self.pixels
            .get(index..index + 3)
            .map(|pixel| RgbColor::new(pixel[0], pixel[1], pixel[2]))
    }

    fn blit(&mut self, source: &RgbImage, dx: u32, dy: u32) {
        let row_bytes = source.width as usize * 3;
        for row in 0..source.height {
            let src_start = row as usize * row_bytes;
            let dst_start = ((dy + row) as usize * self.width as usize + dx as usize) * 3;
            self.pixels[dst_start..dst_start + row_bytes]
                .copy_from_slice(&source.pixels[src_start..src_start + row_bytes]);
        }
    }
}

/// Computes the bounded RGB byte length for a canvas size.
pub(crate) fn rgb_buffer_len(width: u32, height: u32) -> Result<usize, RenderError> {
    Dimensions::new(width, height).validate()?;
    let bytes = u64::from(width) * u64::from(height) * 3;
    usize::try_from(bytes).map_err(|_| RenderError::DimensionsTooLarge {
        width,
        height,
        max_dimension: MAX_DIMENSION_PX,
        max_pixels: MAX_PIXELS,
    })
}

/// Composes images left-to-right with a background-coloured gap and
/// background-coloured unused area. Smaller panels are vertically centred.
pub fn compose_horizontal(
    images: &[RgbImage],
    background: RgbColor,
    gap_px: u32,
) -> Result<RgbImage, RenderError> {
    if images.is_empty() {
        return Err(RenderError::EmptyData);
    }
    for image in images {
        image.validate()?;
    }
    let gap = u64::from(gap_px);
    let total_width: u64 = images
        .iter()
        .map(|image| u64::from(image.width))
        .sum::<u64>()
        .saturating_add(gap.saturating_mul(images.len() as u64 - 1));
    let height = images.iter().map(|image| image.height).max().unwrap_or(0);
    let (width, height) = validate_compose_dimensions(total_width, u64::from(height))?;
    let mut canvas = RgbImage::filled(width, height, background)?;
    let mut cursor_x = 0u64;
    for image in images {
        let x = u32::try_from(cursor_x).unwrap_or(u32::MAX);
        let y = (height - image.height) / 2;
        canvas.blit(image, x, y);
        cursor_x = cursor_x
            .saturating_add(u64::from(image.width))
            .saturating_add(gap);
    }
    Ok(canvas)
}

/// Composes images top-to-bottom with a background-coloured gap and
/// background-coloured unused area. Smaller panels are horizontally centred.
pub fn compose_vertical(
    images: &[RgbImage],
    background: RgbColor,
    gap_px: u32,
) -> Result<RgbImage, RenderError> {
    if images.is_empty() {
        return Err(RenderError::EmptyData);
    }
    for image in images {
        image.validate()?;
    }
    let gap = u64::from(gap_px);
    let total_height: u64 = images
        .iter()
        .map(|image| u64::from(image.height))
        .sum::<u64>()
        .saturating_add(gap.saturating_mul(images.len() as u64 - 1));
    let width = images.iter().map(|image| image.width).max().unwrap_or(0);
    let (width, height) = validate_compose_dimensions(u64::from(width), total_height)?;
    let mut canvas = RgbImage::filled(width, height, background)?;
    let mut cursor_y = 0u64;
    for image in images {
        let y = u32::try_from(cursor_y).unwrap_or(u32::MAX);
        let x = (width - image.width) / 2;
        canvas.blit(image, x, y);
        cursor_y = cursor_y
            .saturating_add(u64::from(image.height))
            .saturating_add(gap);
    }
    Ok(canvas)
}

fn validate_compose_dimensions(width: u64, height: u64) -> Result<(u32, u32), RenderError> {
    let width_u32 = u32::try_from(width).unwrap_or(u32::MAX);
    let height_u32 = u32::try_from(height).unwrap_or(u32::MAX);
    if width > u64::from(MAX_DIMENSION_PX)
        || height > u64::from(MAX_DIMENSION_PX)
        || width.saturating_mul(height) > MAX_PIXELS
    {
        return Err(RenderError::DimensionsTooLarge {
            width: width_u32,
            height: height_u32,
            max_dimension: MAX_DIMENSION_PX,
            max_pixels: MAX_PIXELS,
        });
    }
    if width == 0 || height == 0 {
        return Err(RenderError::InvalidDimensions {
            width: width_u32,
            height: height_u32,
            reason: "composed canvas dimensions must be positive",
        });
    }
    Ok((width_u32, height_u32))
}

/// Shared chart metadata and figure sizing for the drawing primitives.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartOptions {
    /// Chart title (single line).
    pub title: String,
    /// Optional second title line (subtitle/note), for example coverage text.
    pub subtitle: Option<String>,
    /// Optional x-axis description (single line).
    pub x_label: Option<String>,
    /// Optional y-axis description (single line).
    pub y_label: Option<String>,
    /// Figure size in inches.
    pub figsize_in: (f64, f64),
    /// Figure resolution in dots per inch.
    pub dpi: u32,
}

impl ChartOptions {
    /// Creates options with default 12x7 inch figure at 150 dpi.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            subtitle: None,
            x_label: None,
            y_label: None,
            figsize_in: (12.0, 7.0),
            dpi: 150,
        }
    }

    pub fn with_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    pub fn with_subtitle_opt(mut self, subtitle: Option<String>) -> Self {
        self.subtitle = subtitle;
        self
    }

    pub fn with_x_label(mut self, label: impl Into<String>) -> Self {
        self.x_label = Some(label.into());
        self
    }

    pub fn with_y_label(mut self, label: impl Into<String>) -> Self {
        self.y_label = Some(label.into());
        self
    }

    pub fn with_figsize(mut self, figsize_in: (f64, f64), dpi: u32) -> Self {
        self.figsize_in = figsize_in;
        self.dpi = dpi;
        self
    }

    pub fn with_dpi(mut self, dpi: u32) -> Self {
        self.dpi = dpi;
        self
    }

    /// Resolves pixel dimensions from `figsize_in` and `dpi`.
    pub fn dimensions(&self) -> Result<Dimensions, RenderError> {
        Dimensions::from_figsize(self.figsize_in, self.dpi)
    }
}

/// Validates shared options and resolves the canvas dimensions.
pub(crate) fn validate_chart_options(options: &ChartOptions) -> Result<Dimensions, RenderError> {
    validate_single_line("title", &options.title)?;
    if let Some(subtitle) = &options.subtitle {
        validate_single_line("subtitle", subtitle)?;
    }
    if let Some(label) = &options.x_label {
        validate_single_line("x_label", label)?;
    }
    if let Some(label) = &options.y_label {
        validate_single_line("y_label", label)?;
    }
    options.dimensions()
}

/// Marker shapes for scatter points and legends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerShape {
    Circle,
    Diamond,
    Cross,
    Square,
}

/// Deterministic font sizes derived from canvas dimensions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FontSizes {
    pub title: f64,
    pub subtitle: f64,
    pub axis_label: f64,
    pub tick: f64,
    pub value: f64,
    pub small: f64,
}

impl FontSizes {
    pub fn for_dimensions(dimensions: Dimensions) -> Self {
        let h = f64::from(dimensions.height_px);
        let title = (h * 0.032).clamp(15.0, 72.0);
        Self {
            title,
            subtitle: (title * 0.74).clamp(12.0, 56.0),
            axis_label: (h * 0.021).clamp(12.0, 42.0),
            tick: (h * 0.018).clamp(11.0, 34.0),
            value: (h * 0.017).clamp(11.0, 32.0),
            small: (h * 0.0145).clamp(10.0, 26.0),
        }
    }
}

/// Icon style used by horizontal legend bands.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LegendIcon {
    Swatch,
    Line {
        dashed: bool,
        marker: Option<MarkerShape>,
    },
    Marker(MarkerShape),
}

/// One entry in a horizontal legend band.
#[derive(Debug, Clone)]
pub(crate) struct LegendItem {
    pub label: String,
    pub color: RgbColor,
    pub icon: LegendIcon,
}

impl LegendItem {
    pub fn swatch(label: impl Into<String>, color: RgbColor) -> Self {
        Self {
            label: label.into(),
            color,
            icon: LegendIcon::Swatch,
        }
    }

    pub fn line(
        label: impl Into<String>,
        color: RgbColor,
        dashed: bool,
        marker: Option<MarkerShape>,
    ) -> Self {
        Self {
            label: label.into(),
            color,
            icon: LegendIcon::Line { dashed, marker },
        }
    }

    pub fn marker(label: impl Into<String>, color: RgbColor, marker: MarkerShape) -> Self {
        Self {
            label: label.into(),
            color,
            icon: LegendIcon::Marker(marker),
        }
    }
}

/// Pixel-space drawing surface backed by the plotters bitmap renderer.
pub(crate) struct Surface<'a> {
    root: DrawingArea<BitMapBackend<'a, plotters::backend::RGBPixel>, plotters::coord::Shift>,
    width: u32,
    height: u32,
}

impl<'a> Surface<'a> {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fill_rect(
        &self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: RgbColor,
    ) -> Result<(), RenderError> {
        let Some((x0, y0, x1, y1)) = self.clip_rect(x0, y0, x1, y1) else {
            return Ok(());
        };
        let style = RGBColor(color.r, color.g, color.b).filled();
        self.root
            .draw(&Rectangle::new([(x0, y0), (x1, y1)], style))
            .map_err(drawing_error)
    }

    pub fn rect_outline(
        &self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: RgbColor,
        width: u32,
    ) -> Result<(), RenderError> {
        let Some((x0, y0, x1, y1)) = self.clip_rect(x0, y0, x1, y1) else {
            return Ok(());
        };
        let style = RGBColor(color.r, color.g, color.b).stroke_width(width.max(1));
        self.root
            .draw(&Rectangle::new([(x0, y0), (x1, y1)], style))
            .map_err(drawing_error)
    }

    pub fn polyline(
        &self,
        points: &[(i32, i32)],
        color: RgbColor,
        width: u32,
    ) -> Result<(), RenderError> {
        if points.len() < 2 {
            return Ok(());
        }
        let style = RGBColor(color.r, color.g, color.b).stroke_width(width.max(1));
        self.root
            .draw(&PathElement::new(points.to_vec(), style))
            .map_err(drawing_error)
    }

    pub fn line(
        &self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: RgbColor,
        width: u32,
    ) -> Result<(), RenderError> {
        self.polyline(&[(x0, y0), (x1, y1)], color, width)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn dashed_line(
        &self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: RgbColor,
        width: u32,
        dash_px: f64,
        gap_px: f64,
    ) -> Result<(), RenderError> {
        let dx = f64::from(x1 - x0);
        let dy = f64::from(y1 - y0);
        let length = (dx * dx + dy * dy).sqrt();
        if length <= 0.0 || !length.is_finite() {
            return Ok(());
        }
        let dash = dash_px.max(1.0);
        let gap = gap_px.max(1.0);
        let mut position = 0.0_f64;
        while position < length {
            let end = (position + dash).min(length);
            let t0 = position / length;
            let t1 = end / length;
            let sx = (f64::from(x0) + dx * t0).round() as i32;
            let sy = (f64::from(y0) + dy * t0).round() as i32;
            let ex = (f64::from(x0) + dx * t1).round() as i32;
            let ey = (f64::from(y0) + dy * t1).round() as i32;
            self.line(sx, sy, ex, ey, color, width)?;
            position += dash + gap;
        }
        Ok(())
    }

    pub fn polygon(&self, points: &[(i32, i32)], color: RgbColor) -> Result<(), RenderError> {
        if points.len() < 3 {
            return Ok(());
        }
        let style = RGBColor(color.r, color.g, color.b).filled();
        self.root
            .draw(&Polygon::new(points.to_vec(), style))
            .map_err(drawing_error)
    }

    pub fn circle_filled(
        &self,
        cx: i32,
        cy: i32,
        radius: i32,
        color: RgbColor,
    ) -> Result<(), RenderError> {
        if radius < 0 {
            return Ok(());
        }
        let style = RGBColor(color.r, color.g, color.b).filled();
        self.root
            .draw(&Circle::new((cx, cy), radius, style))
            .map_err(drawing_error)
    }

    pub fn marker(
        &self,
        cx: i32,
        cy: i32,
        radius: i32,
        color: RgbColor,
        shape: MarkerShape,
    ) -> Result<(), RenderError> {
        match shape {
            MarkerShape::Circle => self.circle_filled(cx, cy, radius.max(0), color),
            MarkerShape::Square => {
                let r = radius.max(0);
                self.fill_rect(cx - r, cy - r, cx + r, cy + r, color)
            }
            MarkerShape::Diamond => {
                let r = radius.max(1);
                let points = [(cx, cy - r), (cx + r, cy), (cx, cy + r), (cx - r, cy)];
                self.polygon(&points, color)
            }
            MarkerShape::Cross => {
                let r = radius.max(1);
                self.line(cx - r, cy - r, cx + r, cy + r, color, 2)?;
                self.line(cx - r, cy + r, cx + r, cy - r, color, 2)
            }
        }
    }

    pub fn measure_text(
        &self,
        text: &str,
        size_px: f64,
        bold: bool,
    ) -> Result<(u32, u32), RenderError> {
        let style = text_style(&self.root, size_px, bold, None, None, None);
        let preview = match text.char_indices().nth(MAX_MEASURE_CHARS) {
            Some((index, _)) => &text[..index],
            None => text,
        };
        self.root
            .estimate_text_size(preview, &style)
            .map_err(drawing_error)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &self,
        text: &str,
        x: i32,
        y: i32,
        size_px: f64,
        bold: bool,
        color: RgbColor,
        hpos: HPos,
        vpos: VPos,
    ) -> Result<(), RenderError> {
        let style = text_style(
            &self.root,
            size_px,
            bold,
            Some(color),
            Some(hpos),
            Some(vpos),
        );
        self.root
            .draw_text(text, &style, (x, y))
            .map_err(drawing_error)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_rotated(
        &self,
        text: &str,
        x: i32,
        y: i32,
        size_px: f64,
        bold: bool,
        color: RgbColor,
        hpos: HPos,
        vpos: VPos,
    ) -> Result<(), RenderError> {
        let style = text_style(
            &self.root,
            size_px,
            bold,
            Some(color),
            Some(hpos),
            Some(vpos),
        )
        .transform(FontTransform::Rotate90);
        self.root
            .draw_text(text, &style, (x, y))
            .map_err(drawing_error)
    }

    /// Draws text rotated 90 degrees counter-clockwise (reading bottom-to-top).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_rotated_ccw(
        &self,
        text: &str,
        x: i32,
        y: i32,
        size_px: f64,
        bold: bool,
        color: RgbColor,
        hpos: HPos,
        vpos: VPos,
    ) -> Result<(), RenderError> {
        let style = text_style(
            &self.root,
            size_px,
            bold,
            Some(color),
            Some(hpos),
            Some(vpos),
        )
        .transform(FontTransform::Rotate270);
        self.root
            .draw_text(text, &style, (x, y))
            .map_err(drawing_error)
    }

    /// Wraps text onto multiple lines so each line fits within `max_width`.
    ///
    /// Unlike [`Self::fit_text`], no text is dropped: long words are broken
    /// across lines when needed.
    pub fn wrap_text(
        &self,
        text: &str,
        max_width: u32,
        size_px: f64,
        bold: bool,
    ) -> Result<Vec<String>, RenderError> {
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let max_width = max_width.max(1);
        let mut lines: Vec<String> = Vec::new();
        let mut current = String::new();
        for word in text.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_owned()
            } else {
                format!("{current} {word}")
            };
            let (candidate_width, _) = self.measure_text(&candidate, size_px, bold)?;
            if candidate_width <= max_width {
                current = candidate;
                continue;
            }
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            let (word_width, _) = self.measure_text(word, size_px, bold)?;
            if word_width <= max_width {
                current = word.to_owned();
            } else {
                let mut chunks = self.break_word(word, max_width, size_px, bold)?;
                if let Some(last) = chunks.pop() {
                    lines.extend(chunks);
                    current = last;
                }
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
        if lines.is_empty() {
            lines.push(text.to_owned());
        }
        Ok(lines)
    }

    fn break_word(
        &self,
        word: &str,
        max_width: u32,
        size_px: f64,
        bold: bool,
    ) -> Result<Vec<String>, RenderError> {
        let mut chunks: Vec<String> = Vec::new();
        let mut current = String::new();
        for ch in word.chars() {
            let mut candidate = current.clone();
            candidate.push(ch);
            let (width, _) = self.measure_text(&candidate, size_px, bold)?;
            if width > max_width && !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            current.push(ch);
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        Ok(chunks)
    }

    /// Truncates text with a trailing `...` so it fits within `max_width`.
    pub fn fit_text(
        &self,
        text: &str,
        max_width: u32,
        size_px: f64,
        bold: bool,
    ) -> Result<String, RenderError> {
        if text.is_empty() || max_width == 0 {
            return Ok(String::new());
        }
        // Bound the amount of text examined for a single label so oversized
        // caller labels cannot cause unbounded glyph layout/allocation.
        let max_chars = (max_width as usize)
            .saturating_add(8)
            .min(MAX_MEASURE_CHARS.saturating_sub(4))
            .max(1);
        let mut chars: Vec<char> = text.chars().take(max_chars + 1).collect();
        let oversized = chars.len() > max_chars;
        if oversized {
            chars.truncate(max_chars);
        } else {
            let (text_width, _) = self.measure_text(text, size_px, bold)?;
            if text_width <= max_width {
                return Ok(text.to_owned());
            }
        }
        let suffix = "...";
        let (suffix_width, _) = self.measure_text(suffix, size_px, bold)?;
        if suffix_width >= max_width {
            return Ok(String::new());
        }
        let mut low = 0usize;
        let mut high = chars.len();
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let mut candidate: String = chars[..mid].iter().collect();
            candidate.push_str(suffix);
            let (candidate_width, _) = self.measure_text(&candidate, size_px, bold)?;
            if candidate_width <= max_width {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let mut fitted: String = chars[..low].iter().collect();
        fitted.push_str(suffix);
        Ok(fitted)
    }

    /// Draws a centred title plus optional wrapped subtitle and returns the y
    /// coordinate immediately below the title band.
    pub fn draw_title_band(
        &self,
        options: &ChartOptions,
        fonts: &FontSizes,
        margin: u32,
        gap_after: u32,
    ) -> Result<u32, RenderError> {
        let max_width = self.width.saturating_sub(margin.saturating_mul(2)).max(1);
        let center_x = (self.width / 2).min(i32::MAX as u32) as i32;
        let mut y = margin;
        let title_lines = self.wrap_text(&options.title, max_width, fonts.title, true)?;
        let title_line_gap = (fonts.title * 0.10).round().max(1.0) as u32;
        for (index, title) in title_lines.iter().enumerate() {
            if title.is_empty() {
                continue;
            }
            let (_, height) = self.measure_text(title, fonts.title, true)?;
            self.draw_text(
                title,
                center_x,
                i32::try_from(y).unwrap_or(i32::MAX),
                fonts.title,
                true,
                RgbColor::new(0, 0, 0),
                HPos::Center,
                VPos::Top,
            )?;
            y = y.saturating_add(height);
            if index + 1 < title_lines.len() {
                y = y.saturating_add(title_line_gap);
            }
        }
        if !title_lines.is_empty() {
            y = y
                .saturating_add((fonts.title * 0.08).round().max(1.0) as u32);
        }
        if let Some(subtitle) = &options.subtitle {
            let subtitle_lines =
                self.wrap_text(subtitle, max_width, fonts.subtitle, false)?;
            let subtitle_line_gap = (fonts.subtitle * 0.10).round().max(1.0) as u32;
            for (index, line) in subtitle_lines.iter().enumerate() {
                if line.is_empty() {
                    continue;
                }
                let (_, height) = self.measure_text(line, fonts.subtitle, false)?;
                self.draw_text(
                    line,
                    center_x,
                    i32::try_from(y).unwrap_or(i32::MAX),
                    fonts.subtitle,
                    false,
                    RgbColor::new(0, 0, 0),
                    HPos::Center,
                    VPos::Top,
                )?;
                y = y.saturating_add(height);
                if index + 1 < subtitle_lines.len() {
                    y = y.saturating_add(subtitle_line_gap);
                }
            }
        }
        Ok(y.saturating_add(gap_after))
    }

    /// Computes the wrapped row layout for horizontal legend entries.
    fn legend_rows(
        &self,
        items: &[LegendItem],
        size_px: f64,
        max_width: u32,
    ) -> Result<Vec<(Vec<usize>, u32)>, RenderError> {
        let icon_width = (size_px * 1.4).round().max(4.0) as u32;
        let icon_gap = (size_px * 0.4).round().max(2.0) as u32;
        let item_spacing = (size_px * 0.9).round().max(4.0) as u32;
        let mut rows: Vec<(Vec<usize>, u32)> = Vec::new();
        let mut current: Vec<usize> = Vec::new();
        let mut current_width = 0u32;
        for (index, item) in items.iter().enumerate() {
            let (text_width, _) = self.measure_text(&item.label, size_px, false)?;
            let item_width = icon_width
                .saturating_add(icon_gap)
                .saturating_add(text_width);
            let needed = if current.is_empty() {
                item_width
            } else {
                current_width
                    .saturating_add(item_spacing)
                    .saturating_add(item_width)
            };
            if !current.is_empty() && needed > max_width {
                let width = current_width;
                rows.push((std::mem::take(&mut current), width));
                current.push(index);
                current_width = item_width;
            } else {
                current.push(index);
                current_width = needed;
            }
        }
        if !current.is_empty() {
            rows.push((current, current_width));
        }
        Ok(rows)
    }

    /// Draws wrapping horizontal legend rows centred within `max_width`,
    /// starting at `top_y`, and returns the height consumed.
    pub fn draw_legend_band(
        &self,
        items: &[LegendItem],
        top_y: u32,
        size_px: f64,
        max_width: u32,
    ) -> Result<u32, RenderError> {
        if items.is_empty() {
            return Ok(0);
        }
        let rows = self.legend_rows(items, size_px, max_width)?;
        let row_height = (size_px * 1.55).round().max(4.0) as u32;
        let icon_width = (size_px * 1.4).round().max(4.0) as u32;
        let icon_gap = (size_px * 0.4).round().max(2.0) as u32;
        let item_spacing = (size_px * 0.9).round().max(4.0) as u32;
        let left = (self.width.saturating_sub(max_width)) / 2;
        for (row_index, (row_items, row_width)) in rows.iter().enumerate() {
            let row_y = top_y + row_height * row_index as u32;
            let mut x = left + max_width.saturating_sub(*row_width) / 2;
            let center_y = row_y + row_height / 2;
            for &item_index in row_items {
                let item = &items[item_index];
                let icon_x0 = x;
                let icon_x1 = x + icon_width;
                let color = item.color;
                match item.icon {
                    LegendIcon::Swatch => {
                        let half = (size_px * 0.35).round().max(2.0) as i32;
                        self.fill_rect(
                            icon_x0 as i32,
                            center_y as i32 - half,
                            icon_x1 as i32,
                            center_y as i32 + half,
                            color,
                        )?;
                    }
                    LegendIcon::Line { dashed, marker } => {
                        let line_y = center_y as i32;
                        if dashed {
                            self.dashed_line(
                                icon_x0 as i32,
                                line_y,
                                icon_x1 as i32,
                                line_y,
                                color,
                                2,
                                5.0,
                                3.0,
                            )?;
                        } else {
                            self.line(icon_x0 as i32, line_y, icon_x1 as i32, line_y, color, 2)?;
                        }
                        if let Some(shape) = marker {
                            let cx = ((icon_x0 + icon_x1) / 2) as i32;
                            let radius = (size_px * 0.22).round().max(2.0) as i32;
                            self.marker(cx, line_y, radius, color, shape)?;
                        }
                    }
                    LegendIcon::Marker(shape) => {
                        let cx = ((icon_x0 + icon_x1) / 2) as i32;
                        let radius = (size_px * 0.28).round().max(2.0) as i32;
                        self.marker(cx, center_y as i32, radius, color, shape)?;
                    }
                }
                let text_x = icon_x1 + icon_gap;
                self.draw_text(
                    &item.label,
                    text_x as i32,
                    center_y as i32,
                    size_px,
                    false,
                    RgbColor::new(0, 0, 0),
                    HPos::Left,
                    VPos::Center,
                )?;
                let (text_width, _) = self.measure_text(&item.label, size_px, false)?;
                x = icon_x1
                    .saturating_add(icon_gap)
                    .saturating_add(text_width)
                    .saturating_add(item_spacing);
            }
        }
        Ok(row_height.saturating_mul(rows.len() as u32))
    }

    fn clip_rect(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> Option<(i32, i32, i32, i32)> {
        let x0 = x0.max(0).min(self.width as i32);
        let y0 = y0.max(0).min(self.height as i32);
        let x1 = x1.max(0).min(self.width as i32);
        let y1 = y1.max(0).min(self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            None
        } else {
            Some((x0, y0, x1, y1))
        }
    }
}

fn text_style<'a>(
    root: &DrawingArea<BitMapBackend<'a, plotters::backend::RGBPixel>, plotters::coord::Shift>,
    size_px: f64,
    bold: bool,
    color: Option<RgbColor>,
    hpos: Option<HPos>,
    vpos: Option<VPos>,
) -> TextStyle<'a> {
    let font_style = if bold {
        FontStyle::Bold
    } else {
        FontStyle::Normal
    };
    let mut style = (FONT_FAMILY, size_px, font_style).into_text_style(root);
    if let Some(color) = color {
        style.color = RGBColor(color.r, color.g, color.b).to_backend_color();
    }
    if let Some(hpos) = hpos {
        let vpos = vpos.unwrap_or(VPos::Top);
        style.pos = Pos::new(hpos, vpos);
    }
    style
}

/// Creates a white RGB canvas, draws into it and returns the resulting image.
pub(crate) fn draw_image<F>(dimensions: Dimensions, draw: F) -> Result<RgbImage, RenderError>
where
    F: FnOnce(&Surface<'_>) -> Result<(), RenderError>,
{
    dimensions.validate()?;
    load_bundled_font()?;
    let expected = rgb_buffer_len(dimensions.width_px, dimensions.height_px)?;
    let mut buffer = vec![0u8; expected];
    {
        let backend = BitMapBackend::<plotters::backend::RGBPixel>::with_buffer_and_format(
            &mut buffer,
            (dimensions.width_px, dimensions.height_px),
        )
        .map_err(|error| RenderError::Drawing(error.to_string()))?;
        let root = backend.into_drawing_area();
        root.fill(&WHITE).map_err(drawing_error)?;
        let surface = Surface {
            root,
            width: dimensions.width_px,
            height: dimensions.height_px,
        };
        draw(&surface)?;
        surface.root.present().map_err(drawing_error)?;
    }
    RgbImage::new(dimensions.width_px, dimensions.height_px, buffer)
}

pub(crate) fn drawing_error<E: std::fmt::Display>(error: E) -> RenderError {
    RenderError::Drawing(error.to_string())
}

/// Returns deterministic "nice" linear axis ticks within `[min, max]`.
pub(crate) fn nice_ticks(min: f64, max: f64, target: usize) -> Vec<f64> {
    if !min.is_finite() || !max.is_finite() || max <= min {
        return Vec::new();
    }
    let target = target.max(1) as f64;
    let raw_step = (max - min) / target;
    let magnitude = 10f64.powf(raw_step.log10().floor());
    let residual = raw_step / magnitude;
    let nice = if residual <= 1.0 {
        1.0
    } else if residual <= 2.0 {
        2.0
    } else if residual <= 5.0 {
        5.0
    } else {
        10.0
    };
    let step = nice * magnitude;
    if !step.is_finite() || step <= 0.0 {
        return Vec::new();
    }
    let start = (min / step).ceil() * step;
    let mut ticks = Vec::new();
    for index in 0..128 {
        let value = start + step * f64::from(index);
        if value > max + step * 1e-9 {
            break;
        }
        if value >= min - step * 1e-9 {
            ticks.push(if value.abs() < step * 1e-12 {
                0.0
            } else {
                value
            });
        }
    }
    ticks
}

/// Linearly interpolates between colour stops (`t` clamped to `[0, 1]`).
pub(crate) fn interpolate_color(stops: &[RgbColor], t: f64) -> RgbColor {
    if stops.is_empty() {
        return RgbColor::new(0, 0, 0);
    }
    if stops.len() == 1 {
        return stops[0];
    }
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let position = t * (stops.len() - 1) as f64;
    let lower = position.floor() as usize;
    let upper = (lower + 1).min(stops.len() - 1);
    let fraction = position - lower as f64;
    let mix = |a: u8, b: u8| -> u8 {
        (f64::from(a) + (f64::from(b) - f64::from(a)) * fraction)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    RgbColor::new(
        mix(stops[lower].r, stops[upper].r),
        mix(stops[lower].g, stops[upper].g),
        mix(stops[lower].b, stops[upper].b),
    )
}

pub(crate) fn map_axis(value: f64, min: f64, max: f64, pixel_min: i32, pixel_max: i32) -> i32 {
    let span = max - min;
    if !span.is_finite() || span <= 0.0 {
        return pixel_min;
    }
    let fraction = (value - min) / span;
    (f64::from(pixel_min) + fraction * f64::from(pixel_max - pixel_min)).round() as i32
}

pub(crate) fn contrast_text_color(background: RgbColor) -> RgbColor {
    let luminance = 0.299 * f64::from(background.r)
        + 0.587 * f64::from(background.g)
        + 0.114 * f64::from(background.b);
    if luminance < 150.0 {
        RgbColor::new(255, 255, 255)
    } else {
        RgbColor::new(0, 0, 0)
    }
}

pub(crate) fn validate_axis_range(
    field: &'static str,
    range: (f64, f64),
) -> Result<(f64, f64), RenderError> {
    let (min, max) = range;
    if !min.is_finite() || !max.is_finite() || min >= max {
        return Err(RenderError::InvalidAxisRange { field, min, max });
    }
    if min.abs() > super::MAX_ABS_VALUE || max.abs() > super::MAX_ABS_VALUE {
        return Err(RenderError::InvalidAxisRange { field, min, max });
    }
    Ok((min, max))
}
