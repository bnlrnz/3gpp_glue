//! Deterministic static bar-chart rendering to PNG.

use std::collections::HashSet;

use plotters::prelude::{
    BitMapBackend, ChartBuilder, Color, FontStyle, FontTransform, IntoDrawingArea, IntoFont,
    IntoSegmentedCoord, RGBColor, Rectangle, SegmentValue, Text, BLACK, WHITE,
};
use plotters::style::text_anchor::{HPos, Pos, VPos};
use plotters::style::IntoTextStyle;

use super::font::{load_bundled_font, FONT_FAMILY};
use super::{
    format_number, validate_single_line, validate_value, RenderError, RgbColor, DEFAULT_BAR_COLOR,
    MAX_CATEGORIES, MAX_DIMENSION_PX, MAX_PIXELS,
};

/// Default static dpi used by the legacy stats tool.
pub const STATIC_DPI: u32 = 300;

/// Legacy overlay-positive background bar colour (matplotlib `"0.75"` grey).
pub const OVERLAY_BACKGROUND_COLOR: RgbColor = RgbColor::new(191, 191, 191);

/// Legacy overlay-positive foreground bar colour (matplotlib `"yellow"`).
pub const OVERLAY_FOREGROUND_COLOR: RgbColor = RgbColor::new(255, 255, 0);

/// Fraction of a category slot occupied by the background/total overlay bar.
pub const OVERLAY_BACKGROUND_BAR_WIDTH: f64 = 0.6;

/// Fraction of a category slot occupied by the foreground/positive overlay bar.
pub const OVERLAY_FOREGROUND_BAR_WIDTH: f64 = 0.3;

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

/// One category of a static overlay-positive bar chart.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayCategory {
    /// Category label (for example a meeting label).
    pub name: String,
    /// Total/background value.
    pub total: f64,
    /// Positive/foreground value drawn narrower over the total bar.
    pub positive: f64,
}

impl OverlayCategory {
    pub fn new(name: impl Into<String>, total: f64, positive: f64) -> Self {
        Self {
            name: name.into(),
            total,
            positive,
        }
    }
}

/// Specification of a static overlay-positive bar chart.
///
/// The background bar for `total` uses the legacy grey (`"0.75"`) colour and
/// 0.6 slot width; the foreground bar for `positive` uses yellow and 0.3 slot
/// width. Value labels read `positive/total` above each total bar.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayBarSpec {
    pub title: String,
    pub x_label: Option<String>,
    pub y_label: Option<String>,
    pub categories: Vec<OverlayCategory>,
}

impl OverlayBarSpec {
    pub fn new(title: impl Into<String>, categories: Vec<OverlayCategory>) -> Self {
        Self {
            title: title.into(),
            x_label: None,
            y_label: None,
            categories,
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
}

pub(crate) fn validate_overlay_spec(spec: &OverlayBarSpec) -> Result<(), RenderError> {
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
    let mut seen = HashSet::with_capacity(spec.categories.len());
    for category in &spec.categories {
        validate_single_line("category", &category.name)?;
        validate_value(&category.name, category.total)?;
        validate_value(&category.name, category.positive)?;
        if !seen.insert(category.name.as_str()) {
            return Err(RenderError::DuplicateCategory {
                frame: spec.title.clone(),
                category: category.name.clone(),
            });
        }
    }
    Ok(())
}

/// Renders a static overlay-positive bar chart to deterministic PNG bytes.
pub fn render_static_overlay_png(
    spec: &OverlayBarSpec,
    width_px: u32,
    height_px: u32,
) -> Result<Vec<u8>, RenderError> {
    render_static_overlay_png_sized(spec, Dimensions::new(width_px, height_px))
}

/// Renders a static overlay-positive bar chart to deterministic PNG bytes.
pub fn render_static_overlay_png_sized(
    spec: &OverlayBarSpec,
    dimensions: Dimensions,
) -> Result<Vec<u8>, RenderError> {
    dimensions.validate()?;
    validate_overlay_spec(spec)?;
    load_bundled_font()?;

    let labels: Vec<String> = spec
        .categories
        .iter()
        .map(|category| category.name.clone())
        .collect();
    let totals: Vec<f64> = spec
        .categories
        .iter()
        .map(|category| category.total)
        .collect();
    let positives: Vec<f64> = spec
        .categories
        .iter()
        .map(|category| category.positive)
        .collect();
    let colors = vec![OVERLAY_BACKGROUND_COLOR; labels.len()];
    let y_range = bar_y_range(totals.iter().chain(positives.iter()).copied());
    let total = totals.iter().sum();

    let render = BarRender {
        title: &spec.title,
        subtitle: None,
        x_label: spec.x_label.as_deref(),
        y_label: spec.y_label.as_deref(),
        labels: &labels,
        values: &totals,
        colors: &colors,
        dimensions,
        y_range,
        total,
        overlay: Some(&positives),
        show_labels: true,
        show_total: true,
        fit_title: true,
    };
    let rgb = render_bar_rgb(&render)?;
    encode_png(&rgb, dimensions)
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
        subtitle: None,
        x_label: spec.x_label.as_deref(),
        y_label: spec.y_label.as_deref(),
        labels: &labels,
        values: &values,
        colors: &colors,
        dimensions,
        y_range,
        total: values.iter().sum(),
        overlay: None,
        show_labels: true,
        show_total: true,
        fit_title: false,
    };
    let rgb = render_bar_rgb(&render)?;
    encode_png(&rgb, dimensions)
}

pub(crate) struct BarRender<'a> {
    pub title: &'a str,
    pub subtitle: Option<&'a str>,
    pub x_label: Option<&'a str>,
    pub y_label: Option<&'a str>,
    pub labels: &'a [String],
    pub values: &'a [f64],
    pub colors: &'a [RgbColor],
    pub dimensions: Dimensions,
    pub y_range: (f64, f64),
    pub total: f64,
    pub overlay: Option<&'a [f64]>,
    pub show_labels: bool,
    pub show_total: bool,
    pub fit_title: bool,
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
    let _ = render.fit_title;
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
    if let Some(overlay) = render.overlay {
        if overlay.len() != count {
            return Err(RenderError::InvalidDimensions {
                width: dimensions.width_px,
                height: dimensions.height_px,
                reason: "internal overlay series length does not match",
            });
        }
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
        let left_area = ((w * 0.085).round() as u32).clamp(8, 220).min(width / 3);
        let title_px = (h * 0.030).clamp(14.0, 96.0);
        let subtitle_px = (title_px * 0.82).clamp(11.0, 80.0);
        let label_px = (h * 0.017).clamp(11.0, 40.0);
        let value_px = (h * 0.015).clamp(10.0, 36.0);

        let label_style = (FONT_FAMILY, label_px).into_font();
        let axis_style = (FONT_FAMILY, label_px).into_font();

        let labels = render.labels;
        let values = render.values;
        let colors = render.colors;
        let bar_margin = ((w / count as f64) * 0.20).floor().clamp(0.0, 24.0) as u32;

        let total_text = format!("Total: {}", format_number(render.total));
        let total_text_width = if render.show_total {
            let measure_style = (FONT_FAMILY, label_px).into_text_style(&root);
            root.estimate_text_size(&total_text, &measure_style)
                .map_err(|error| RenderError::Drawing(error.to_string()))?
                .0
        } else {
            0
        };

        let max_label_width = {
            let measure_style = (FONT_FAMILY, label_px).into_text_style(&root);
            let mut widest = 0u32;
            for label in labels {
                let (width, _) = root
                    .estimate_text_size(label, &measure_style)
                    .map_err(|error| RenderError::Drawing(error.to_string()))?;
                widest = widest.max(width);
            }
            widest
        };
        let label_gap = ((label_px * 0.35).round() as u32).max(3);
        let axis_desc_space = if render.x_label.is_some() {
            (label_px * 1.6).round() as u32
        } else {
            0
        };
        let bottom_area = label_gap
            .saturating_add(max_label_width)
            .saturating_add((label_px * 0.6).round() as u32)
            .saturating_add(axis_desc_space)
            .clamp(8, (height / 2).max(8));

        let max_title_width = width
            .saturating_sub(margin.saturating_mul(2))
            .saturating_sub(4)
            .saturating_sub(if render.show_total {
                total_text_width.saturating_mul(2).saturating_add(12)
            } else {
                0
            })
            .max(1);
        let title_style = (FONT_FAMILY, title_px, FontStyle::Bold)
            .into_text_style(&root)
            .color(&BLACK)
            .pos(Pos::new(HPos::Center, VPos::Top));
        let subtitle_style = (FONT_FAMILY, subtitle_px)
            .into_text_style(&root)
            .color(&BLACK)
            .pos(Pos::new(HPos::Center, VPos::Top));
        let center_x = (width / 2).min(i32::MAX as u32) as i32;
        let title_gap = ((title_px * 0.10).round() as u32).max(1);
        let mut y = margin;
        let title_lines = wrap_text_to_width(render.title, max_title_width, |text| {
            root.estimate_text_size(text, &title_style)
                .map_err(|error| RenderError::Drawing(error.to_string()))
        })?;
        for (index, line) in title_lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let (_, line_height) = root
                .estimate_text_size(line, &title_style)
                .map_err(|error| RenderError::Drawing(error.to_string()))?;
            root.draw_text(line, &title_style, (center_x, y as i32))
                .map_err(|error| RenderError::Drawing(error.to_string()))?;
            y = y.saturating_add(line_height);
            if index + 1 < title_lines.len() {
                y = y.saturating_add(title_gap);
            }
        }
        if let Some(subtitle) = render.subtitle {
            y = y.saturating_add((title_px * 0.10).round().max(1.0) as u32);
            let subtitle_lines =
                wrap_text_to_width(subtitle, max_title_width, |text| {
                    root.estimate_text_size(text, &subtitle_style)
                        .map_err(|error| RenderError::Drawing(error.to_string()))
                })?;
            let subtitle_gap = ((subtitle_px * 0.10).round() as u32).max(1);
            for (index, line) in subtitle_lines.iter().enumerate() {
                if line.is_empty() {
                    continue;
                }
                let (_, line_height) = root
                    .estimate_text_size(line, &subtitle_style)
                    .map_err(|error| RenderError::Drawing(error.to_string()))?;
                root.draw_text(line, &subtitle_style, (center_x, y as i32))
                    .map_err(|error| RenderError::Drawing(error.to_string()))?;
                y = y.saturating_add(line_height);
                if index + 1 < subtitle_lines.len() {
                    y = y.saturating_add(subtitle_gap);
                }
            }
        }
        let content_top = y.saturating_add(label_px.round() as u32).min(height.saturating_sub(1));

        let plot_bounds: Option<(i32, i32, i32)>;
        {
            let mut builder = ChartBuilder::on(&root);
            builder.margin(margin);
            builder.margin_top(content_top);
            builder
                .x_label_area_size(bottom_area)
                .y_label_area_size(left_area);

            let mut chart = builder
                .build_cartesian_2d(
                    (0u32..count as u32).into_segmented(),
                    render.y_range.0..render.y_range.1,
                )
                .map_err(|error| RenderError::Drawing(error.to_string()))?;

            let x_formatter = |_value: &SegmentValue<u32>| String::new();
            let y_formatter = |value: &f64| format_number(*value);
            let mut mesh = chart.configure_mesh();
            mesh.disable_x_mesh()
                .x_labels(count)
                .y_labels(6)
                .axis_style(RGBColor(0, 0, 0))
                .bold_line_style(RGBColor(210, 210, 210))
                .light_line_style(RGBColor(238, 238, 238))
                .label_style(label_style.clone())
                .x_label_style(label_style.clone())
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

            if let Some(overlay_values) = render.overlay {
                let slot_px = w / count as f64;
                let background_margin = (slot_px * (1.0 - OVERLAY_BACKGROUND_BAR_WIDTH) / 2.0)
                    .round()
                    .clamp(0.0, f64::from(u32::MAX)) as u32;
                let foreground_margin = (slot_px * (1.0 - OVERLAY_FOREGROUND_BAR_WIDTH) / 2.0)
                    .round()
                    .clamp(0.0, f64::from(u32::MAX)) as u32;
                let background_bars = (0..count).map(|index| {
                    let mut rect = Rectangle::new(
                        [
                            (SegmentValue::Exact(index as u32), 0.0_f64),
                            (SegmentValue::Exact(index as u32 + 1), values[index]),
                        ],
                        RGBColor(
                            OVERLAY_BACKGROUND_COLOR.r,
                            OVERLAY_BACKGROUND_COLOR.g,
                            OVERLAY_BACKGROUND_COLOR.b,
                        )
                        .filled(),
                    );
                    rect.set_margin(0, 0, background_margin, background_margin);
                    rect
                });
                chart
                    .draw_series(background_bars)
                    .map_err(|error| RenderError::Drawing(error.to_string()))?;
                let foreground_bars = (0..count).map(|index| {
                    let mut rect = Rectangle::new(
                        [
                            (SegmentValue::Exact(index as u32), 0.0_f64),
                            (SegmentValue::Exact(index as u32 + 1), overlay_values[index]),
                        ],
                        RGBColor(
                            OVERLAY_FOREGROUND_COLOR.r,
                            OVERLAY_FOREGROUND_COLOR.g,
                            OVERLAY_FOREGROUND_COLOR.b,
                        )
                        .filled(),
                    );
                    rect.set_margin(0, 0, foreground_margin, foreground_margin);
                    rect
                });
                chart
                    .draw_series(foreground_bars)
                    .map_err(|error| RenderError::Drawing(error.to_string()))?;
            } else {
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
            }

            if render.show_labels {
                let overlay_values = render.overlay;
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
                    let text = if let Some(overlay) = overlay_values {
                        format!(
                            "{}/{}",
                            format_number(overlay[index]),
                            format_number(values[index])
                        )
                    } else {
                        format_number(values[index])
                    };
                    Text::new(
                        text,
                        (SegmentValue::CenterOf(index as u32), values[index]),
                        style,
                    )
                });
                chart
                    .draw_series(value_labels)
                    .map_err(|error| RenderError::Drawing(error.to_string()))?;
            }

            let pixel_range = chart.plotting_area().get_pixel_range();
            plot_bounds = Some((
                pixel_range.0.start,
                pixel_range.0.end,
                pixel_range.1.end,
            ));
        }

        if let Some((plot_left, plot_right, plot_bottom)) = plot_bounds {
            let rotated_style = (FONT_FAMILY, label_px)
                .into_text_style(&root)
                .color(&BLACK)
                .transform(FontTransform::Rotate270)
                .pos(Pos::new(HPos::Right, VPos::Center));
            let plot_width = f64::from((plot_right - plot_left).max(1));
            for (index, label) in labels.iter().enumerate() {
                if label.is_empty() {
                    continue;
                }
                let fraction = (index as f64 + 0.5) / count as f64;
                let x = plot_left + (fraction * plot_width).round() as i32;
                root.draw_text(
                    label,
                    &rotated_style,
                    (x, plot_bottom + label_gap as i32),
                )
                .map_err(|error| RenderError::Drawing(error.to_string()))?;
            }
        }

        if render.show_total {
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
        }

        root.present()
            .map_err(|error| RenderError::Drawing(error.to_string()))?;
    }

    Ok(buffer)
}

fn wrap_text_to_width<F>(
    text: &str,
    max_width_px: u32,
    mut estimate_width: F,
) -> Result<Vec<String>, RenderError>
where
    F: FnMut(&str) -> Result<(u32, u32), RenderError>,
{
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let max_width_px = max_width_px.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        let (candidate_width, _) = estimate_width(&candidate)?;
        if candidate_width <= max_width_px {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        let (word_width, _) = estimate_width(word)?;
        if word_width <= max_width_px {
            current = word.to_owned();
        } else {
            let mut chunk = String::new();
            for ch in word.chars() {
                let mut probe = chunk.clone();
                probe.push(ch);
                let (probe_width, _) = estimate_width(&probe)?;
                if probe_width > max_width_px && !chunk.is_empty() {
                    lines.push(std::mem::take(&mut chunk));
                }
                chunk.push(ch);
            }
            current = chunk;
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

/// Encodes an RGB8 buffer (`width * height * 3` bytes) as deterministic PNG.
pub fn encode_rgb_png(rgb: &[u8], dimensions: Dimensions) -> Result<Vec<u8>, RenderError> {
    dimensions.validate()?;
    let expected =
        usize::try_from(u64::from(dimensions.width_px) * u64::from(dimensions.height_px) * 3)
            .map_err(|_| RenderError::InvalidDimensions {
                width: dimensions.width_px,
                height: dimensions.height_px,
                reason: "RGB buffer size overflow",
            })?;
    if rgb.len() != expected {
        return Err(RenderError::InvalidDimensions {
            width: dimensions.width_px,
            height: dimensions.height_px,
            reason: "RGB buffer length does not match dimensions",
        });
    }
    encode_png(rgb, dimensions)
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
