//! Deterministic static bar-chart rendering to PNG.

use plotters::prelude::{
    BitMapBackend, ChartBuilder, Color, FontStyle, FontTransform, IntoDrawingArea, IntoFont,
    IntoSegmentedCoord, RGBColor, Rectangle, SegmentValue, Text, BLACK, WHITE,
};
use plotters::style::text_anchor::{HPos, Pos, VPos};

use super::font::{load_bundled_font, FONT_FAMILY};
use super::{
    format_number, validate_single_line, validate_value, RenderError, RgbColor, DEFAULT_BAR_COLOR,
    MAX_CATEGORIES, MAX_DIMENSION_PX, MAX_PIXELS,
};

/// Default static dpi used by the legacy stats tool.
pub const STATIC_DPI: u32 = 300;

/// Pixel canvas size. Bounded by [`MAX_DIMENSION_PX`] and [`MAX_PIXELS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dimensions {
    pub width_px: u32,
    pub height_px: u32,
}

impl Dimensions {
    pub const fn new(width_px: u32, height_px: u32) -> Self {
        Self {
            width_px,
            height_px,
        }
    }

    /// Converts a figure size (inches) and dpi to rounded pixel dimensions.
    pub fn from_figsize(figsize: (f64, f64), dpi: u32) -> Result<Self, RenderError> {
        let (width_in, height_in) = figsize;
        if !width_in.is_finite()
            || !height_in.is_finite()
            || width_in <= 0.0
            || height_in <= 0.0
            || dpi == 0
        {
            return Err(RenderError::InvalidFigsize {
                width_in,
                height_in,
                dpi,
            });
        }

        let width = width_in * f64::from(dpi);
        let height = height_in * f64::from(dpi);
        let width_px = width.round();
        let height_px = height.round();
        if !width_px.is_finite()
            || !height_px.is_finite()
            || width_px < 1.0
            || height_px < 1.0
            || width_px > f64::from(u32::MAX)
            || height_px > f64::from(u32::MAX)
        {
            return Err(RenderError::InvalidDimensions {
                width: 0,
                height: 0,
                reason: "figure size does not map to a valid pixel canvas",
            });
        }
        let dimensions = Self::new(width_px as u32, height_px as u32);
        dimensions.validate()?;
        Ok(dimensions)
    }

    /// Legacy animation canvas: 12x7 inches at 120 dpi (1440x840).
    pub fn legacy_default() -> Self {
        Self::new(1440, 840)
    }

    /// Static reference canvas: 12x7 inches at 300 dpi (3600x2100).
    pub fn static_default() -> Self {
        Self::new(3600, 2100)
    }

    /// Validates size and memory bounds.
    pub fn validate(self) -> Result<(), RenderError> {
        if self.width_px == 0 || self.height_px == 0 {
            return Err(RenderError::InvalidDimensions {
                width: self.width_px,
                height: self.height_px,
                reason: "width and height must be positive",
            });
        }
        let pixels = u64::from(self.width_px) * u64::from(self.height_px);
        if self.width_px > MAX_DIMENSION_PX
            || self.height_px > MAX_DIMENSION_PX
            || pixels > MAX_PIXELS
        {
            return Err(RenderError::DimensionsTooLarge {
                width: self.width_px,
                height: self.height_px,
                max_dimension: MAX_DIMENSION_PX,
                max_pixels: MAX_PIXELS,
            });
        }
        Ok(())
    }
}

/// Specification of a deterministic bar chart.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartSpec {
    /// Chart title (single line).
    pub title: String,
    /// Optional x-axis description (single line).
    pub x_label: Option<String>,
    /// Optional y-axis description (single line).
    pub y_label: Option<String>,
    /// Categories in stable display order and their values.
    pub categories: Vec<(String, f64)>,
    /// Optional per-category colours (cycled). Empty uses the default bar colour.
    pub colors: Vec<RgbColor>,
}

impl ChartSpec {
    /// Creates a bar chart spec with the given title and categories.
    pub fn new(title: impl Into<String>, categories: Vec<(String, f64)>) -> Self {
        Self {
            title: title.into(),
            x_label: None,
            y_label: None,
            categories,
            colors: Vec::new(),
        }
    }

    pub fn with_x_label(mut self, label: impl Into<String>) -> Self {
        self.x_label = Some(label.into());
        self
    }

    pub fn with_y_label(mut self, label: impl Into<String>) -> Self {
        self.y_label = Some(label.into());
        self
    }

    pub fn with_colors(mut self, colors: Vec<RgbColor>) -> Self {
        self.colors = colors;
        self
    }
}

pub(crate) fn validate_chart_spec(spec: &ChartSpec) -> Result<(), RenderError> {
    validate_single_line("title", &spec.title)?;
    if let Some(label) = &spec.x_label {
        validate_single_line("x_label", label)?;
    }
    if let Some(label) = &spec.y_label {
        validate_single_line("y_label", label)?;
    }
    if spec.categories.is_empty() {
        return Err(RenderError::EmptyData);
    }
    if spec.categories.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.categories.len(),
            max: MAX_CATEGORIES,
        });
    }
    for (category, value) in &spec.categories {
        validate_single_line("category", category)?;
        validate_value(category, *value)?;
    }
    Ok(())
}

/// Renders a static bar chart to deterministic PNG bytes.
pub fn render_static_bar_png(
    spec: &ChartSpec,
    width_px: u32,
    height_px: u32,
) -> Result<Vec<u8>, RenderError> {
    render_static_bar_png_sized(spec, Dimensions::new(width_px, height_px))
}

/// Renders a static bar chart to deterministic PNG bytes.
pub fn render_static_bar_png_sized(
    spec: &ChartSpec,
    dimensions: Dimensions,
) -> Result<Vec<u8>, RenderError> {
    dimensions.validate()?;
    validate_chart_spec(spec)?;
    load_bundled_font()?;

    let labels: Vec<String> = spec
        .categories
        .iter()
        .map(|(label, _)| label.clone())
        .collect();
    let values: Vec<f64> = spec.categories.iter().map(|(_, value)| *value).collect();
    let colors: Vec<RgbColor> = if spec.colors.is_empty() {
        vec![DEFAULT_BAR_COLOR; labels.len()]
    } else {
        (0..labels.len())
            .map(|index| spec.colors[index % spec.colors.len()])
            .collect()
    };
    let y_range = bar_y_range(values.iter().copied());

    let render = BarRender {
        title: &spec.title,
        x_label: spec.x_label.as_deref(),
        y_label: spec.y_label.as_deref(),
        labels: &labels,
        values: &values,
        colors: &colors,
        dimensions,
        y_range,
        total: values.iter().sum(),
    };
    let rgb = render_bar_rgb(&render)?;
    encode_png(&rgb, dimensions)
}

pub(crate) struct BarRender<'a> {
    pub title: &'a str,
    pub x_label: Option<&'a str>,
    pub y_label: Option<&'a str>,
    pub labels: &'a [String],
    pub values: &'a [f64],
    pub colors: &'a [RgbColor],
    pub dimensions: Dimensions,
    pub y_range: (f64, f64),
    pub total: f64,
}

pub(crate) fn bar_y_range(values: impl Iterator<Item = f64>) -> (f64, f64) {
    let mut raw_min = 0.0_f64;
    let mut raw_max = 0.0_f64;
    for value in values {
        raw_min = raw_min.min(value);
        raw_max = raw_max.max(value);
    }
    let span = raw_max - raw_min;
    let pad = if span > 0.0 { span * 0.08 } else { 1.0 };
    let y_min = if raw_min < 0.0 { raw_min - pad } else { 0.0 };
    let y_max = if raw_max > 0.0 {
        raw_max + pad
    } else if raw_min < 0.0 {
        pad * 0.2
    } else {
        1.0
    };
    (y_min, y_max)
}

pub(crate) fn render_bar_rgb(render: &BarRender<'_>) -> Result<Vec<u8>, RenderError> {
    let dimensions = render.dimensions;
    dimensions.validate()?;
    let count = render.labels.len();
    if count == 0 {
        return Err(RenderError::EmptyData);
    }
    if count > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count,
            max: MAX_CATEGORIES,
        });
    }
    if render.values.len() != count || render.colors.len() != count {
        return Err(RenderError::InvalidDimensions {
            width: dimensions.width_px,
            height: dimensions.height_px,
            reason: "internal bar series lengths do not match",
        });
    }

    let width = dimensions.width_px;
    let height = dimensions.height_px;
    let pixel_count = usize::try_from(u64::from(width) * u64::from(height) * 3).map_err(|_| {
        RenderError::DimensionsTooLarge {
            width,
            height,
            max_dimension: MAX_DIMENSION_PX,
            max_pixels: MAX_PIXELS,
        }
    })?;
    let mut buffer = vec![0u8; pixel_count];

    {
        let backend = BitMapBackend::<plotters::backend::RGBPixel>::with_buffer_and_format(
            &mut buffer,
            (width, height),
        )
        .map_err(|error| RenderError::Drawing(error.to_string()))?;
        let root = backend.into_drawing_area();
        root.fill(&WHITE)
            .map_err(|error| RenderError::Drawing(error.to_string()))?;

        let w = f64::from(width);
        let h = f64::from(height);
        let margin = ((w.min(h) * 0.015).round() as u32).clamp(2, 48);
        let left_area = ((w * 0.075).round() as u32).clamp(8, 220).min(width / 3);
        let bottom_area = ((h * 0.18).round() as u32).clamp(8, 320).min(height / 3);
        let title_px = (h * 0.030).clamp(10.0, 96.0);
        let label_px = (h * 0.017).clamp(7.0, 40.0);
        let value_px = (h * 0.015).clamp(6.0, 36.0);

        let caption_style = (FONT_FAMILY, title_px, FontStyle::Bold);
        let label_style = (FONT_FAMILY, label_px).into_font();
        let rotated_label_style = label_style.clone().transform(FontTransform::Rotate90);
        let axis_style = (FONT_FAMILY, label_px).into_font();

        let labels = render.labels;
        let values = render.values;
        let colors = render.colors;
        let bar_margin = ((w / count as f64) * 0.20).floor().clamp(0.0, 24.0) as u32;

        let total_text = format!("Total: {}", format_number(render.total));

        {
            let mut builder = ChartBuilder::on(&root);
            builder
                .margin(margin)
                .caption(render.title, caption_style)
                .x_label_area_size(bottom_area)
                .y_label_area_size(left_area);

            let mut chart = builder
                .build_cartesian_2d(
                    (0u32..count as u32).into_segmented(),
                    render.y_range.0..render.y_range.1,
                )
                .map_err(|error| RenderError::Drawing(error.to_string()))?;

            let x_formatter = |value: &SegmentValue<u32>| match value {
                SegmentValue::Exact(index) | SegmentValue::CenterOf(index) => {
                    labels.get(*index as usize).cloned().unwrap_or_default()
                }
                SegmentValue::Last => String::new(),
            };
            let y_formatter = |value: &f64| format_number(*value);
            let mut mesh = chart.configure_mesh();
            mesh.disable_x_mesh()
                .x_labels(count)
                .y_labels(6)
                .axis_style(RGBColor(0, 0, 0))
                .bold_line_style(RGBColor(210, 210, 210))
                .light_line_style(RGBColor(238, 238, 238))
                .label_style(label_style)
                .x_label_style(rotated_label_style)
                .axis_desc_style(axis_style)
                .x_label_formatter(&x_formatter)
                .y_label_formatter(&y_formatter);
            if let Some(x_label) = render.x_label {
                mesh.x_desc(x_label);
            }
            if let Some(y_label) = render.y_label {
                mesh.y_desc(y_label);
            }
            mesh.draw()
                .map_err(|error| RenderError::Drawing(error.to_string()))?;

            let bars = (0..count).map(|index| {
                let color = colors[index];
                let mut rect = Rectangle::new(
                    [
                        (SegmentValue::Exact(index as u32), 0.0_f64),
                        (SegmentValue::Exact(index as u32 + 1), values[index]),
                    ],
                    RGBColor(color.r, color.g, color.b).filled(),
                );
                rect.set_margin(0, 0, bar_margin, bar_margin);
                rect
            });
            chart
                .draw_series(bars)
                .map_err(|error| RenderError::Drawing(error.to_string()))?;

            let value_style = (FONT_FAMILY, value_px).into_font();
            let value_labels = (0..count).map(|index| {
                let vertical = if values[index] >= 0.0 {
                    VPos::Bottom
                } else {
                    VPos::Top
                };
                let style = value_style
                    .clone()
                    .color(&BLACK)
                    .pos(Pos::new(HPos::Center, vertical));
                Text::new(
                    format_number(values[index]),
                    (SegmentValue::CenterOf(index as u32), values[index]),
                    style,
                )
            });
            chart
                .draw_series(value_labels)
                .map_err(|error| RenderError::Drawing(error.to_string()))?;
        }

        let total_style = (FONT_FAMILY, label_px)
            .into_font()
            .color(&BLACK)
            .pos(Pos::new(HPos::Right, VPos::Top));
        root.draw_text(
            &total_text,
            &total_style,
            (
                width.saturating_sub(margin).min(i32::MAX as u32) as i32,
                margin.min(i32::MAX as u32) as i32,
            ),
        )
        .map_err(|error| RenderError::Drawing(error.to_string()))?;

        root.present()
            .map_err(|error| RenderError::Drawing(error.to_string()))?;
    }

    Ok(buffer)
}

pub(crate) fn encode_png(rgb: &[u8], dimensions: Dimensions) -> Result<Vec<u8>, RenderError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, dimensions.width_px, dimensions.height_px);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Default);
        encoder.set_filter(png::FilterType::Sub);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgb)?;
    }
    Ok(out)
}
