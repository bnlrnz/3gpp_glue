//! Deterministic scatter and bubble charts.

use plotters::style::text_anchor::{HPos, VPos};

use super::canvas::{
    draw_image, map_axis, nice_ticks, validate_axis_range, validate_chart_options, ChartOptions,
    FontSizes, LegendItem, MarkerShape, RgbImage, Surface,
};
use super::{
    format_number, validate_single_line, validate_value, RenderError, RgbColor, DEFAULT_BAR_COLOR,
    MAX_CATEGORIES,
};

const GRID_COLOR: RgbColor = RgbColor::new(225, 225, 225);
const AXIS_COLOR: RgbColor = RgbColor::new(70, 70, 70);
const ZERO_COLOR: RgbColor = RgbColor::new(130, 130, 130);
const TEXT_COLOR: RgbColor = RgbColor::new(0, 0, 0);

/// Public marker shape alias for scatter points and legend entries.
pub type ScatterMarker = MarkerShape;

/// One scatter/bubble point.
#[derive(Debug, Clone, PartialEq)]
pub struct ScatterPoint {
    pub label: String,
    pub x: f64,
    pub y: f64,
    /// Optional non-negative bubble area weight; radius grows with `sqrt(size)`.
    /// `None` draws a fixed small marker.
    pub size: Option<f64>,
    /// Optional per-point colour; otherwise `ScatterSpec::colors` (or the
    /// default tab-blue) is used.
    pub color: Option<RgbColor>,
    pub marker: ScatterMarker,
}

impl ScatterPoint {
    pub fn new(label: impl Into<String>, x: f64, y: f64) -> Self {
        Self {
            label: label.into(),
            x,
            y,
            size: None,
            color: None,
            marker: MarkerShape::Circle,
        }
    }

    pub fn with_size(mut self, size: f64) -> Self {
        self.size = Some(size);
        self
    }

    pub fn with_color(mut self, color: RgbColor) -> Self {
        self.color = Some(color);
        self
    }

    pub fn with_marker(mut self, marker: ScatterMarker) -> Self {
        self.marker = marker;
        self
    }
}

/// Optional reference line (for example the proportional leverage diagonal).
#[derive(Debug, Clone, PartialEq)]
pub struct ScatterReferenceLine {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
    pub color: RgbColor,
    pub dashed: bool,
    /// Optional legend label for this reference line.
    pub label: Option<String>,
}

impl ScatterReferenceLine {
    pub fn new(x0: f64, y0: f64, x1: f64, y1: f64, color: RgbColor, dashed: bool) -> Self {
        Self {
            x0,
            y0,
            x1,
            y1,
            color,
            dashed,
            label: None,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

/// Extra legend entry for a scatter chart (for point categories).
#[derive(Debug, Clone, PartialEq)]
pub struct ScatterLegendEntry {
    pub label: String,
    pub color: RgbColor,
    /// `Some(marker)` draws a marker swatch; `None` draws a line swatch.
    pub marker: Option<ScatterMarker>,
    pub dashed: bool,
}

impl ScatterLegendEntry {
    pub fn marker(label: impl Into<String>, color: RgbColor, marker: ScatterMarker) -> Self {
        Self {
            label: label.into(),
            color,
            marker: Some(marker),
            dashed: false,
        }
    }

    pub fn line(label: impl Into<String>, color: RgbColor, dashed: bool) -> Self {
        Self {
            label: label.into(),
            color,
            marker: None,
            dashed,
        }
    }
}

/// Specification of a deterministic scatter/bubble chart.
#[derive(Debug, Clone, PartialEq)]
pub struct ScatterSpec {
    pub options: ChartOptions,
    pub points: Vec<ScatterPoint>,
    /// Optional colour palette cycled per point when the point has no colour.
    /// Empty uses [`DEFAULT_BAR_COLOR`].
    pub colors: Vec<RgbColor>,
    pub x_range: Option<(f64, f64)>,
    pub y_range: Option<(f64, f64)>,
    pub reference: Option<ScatterReferenceLine>,
    pub legend: Vec<ScatterLegendEntry>,
    pub show_labels: bool,
    pub show_legend: bool,
    pub show_grid: bool,
}

impl ScatterSpec {
    pub fn new(options: ChartOptions, points: Vec<ScatterPoint>) -> Self {
        Self {
            options,
            points,
            colors: Vec::new(),
            x_range: None,
            y_range: None,
            reference: None,
            legend: Vec::new(),
            show_labels: true,
            show_legend: true,
            show_grid: true,
        }
    }

    pub fn with_colors(mut self, colors: Vec<RgbColor>) -> Self {
        self.colors = colors;
        self
    }

    pub fn with_x_range(mut self, range: (f64, f64)) -> Self {
        self.x_range = Some(range);
        self
    }

    pub fn with_y_range(mut self, range: (f64, f64)) -> Self {
        self.y_range = Some(range);
        self
    }

    pub fn with_reference(mut self, reference: ScatterReferenceLine) -> Self {
        self.reference = Some(reference);
        self
    }

    pub fn with_legend(mut self, legend: Vec<ScatterLegendEntry>) -> Self {
        self.legend = legend;
        self
    }

    pub fn with_labels(mut self, show: bool) -> Self {
        self.show_labels = show;
        self
    }

    pub fn with_legend_visible(mut self, show: bool) -> Self {
        self.show_legend = show;
        self
    }

    pub fn with_grid(mut self, show: bool) -> Self {
        self.show_grid = show;
        self
    }
}

/// Renders a scatter/bubble chart to a deterministic RGB image.
pub fn render_scatter_rgb(spec: &ScatterSpec) -> Result<RgbImage, RenderError> {
    let dimensions = validate_scatter(spec)?;
    let fonts = FontSizes::for_dimensions(dimensions);
    draw_image(dimensions, |surface| draw_scatter(surface, spec, &fonts))
}

/// Renders a scatter/bubble chart to deterministic PNG bytes.
pub fn render_scatter_png(spec: &ScatterSpec) -> Result<Vec<u8>, RenderError> {
    render_scatter_rgb(spec)?.encode_png()
}

fn validate_scatter(spec: &ScatterSpec) -> Result<super::Dimensions, RenderError> {
    let dimensions = validate_chart_options(&spec.options)?;
    if spec.points.is_empty() {
        return Err(RenderError::EmptyData);
    }
    if spec.points.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.points.len(),
            max: MAX_CATEGORIES,
        });
    }
    for point in &spec.points {
        validate_single_line("point label", &point.label)?;
        validate_value(&point.label, point.x)?;
        validate_value(&point.label, point.y)?;
        if let Some(size) = point.size {
            validate_value(&point.label, size)?;
            if size < 0.0 {
                return Err(RenderError::InvalidValue {
                    context: point.label.clone(),
                    value: size,
                    reason: "bubble size must be non-negative",
                });
            }
        }
    }
    if let Some(reference) = &spec.reference {
        validate_value("reference line", reference.x0)?;
        validate_value("reference line", reference.y0)?;
        validate_value("reference line", reference.x1)?;
        validate_value("reference line", reference.y1)?;
        if let Some(label) = &reference.label {
            validate_single_line("reference label", label)?;
        }
    }
    for entry in &spec.legend {
        validate_single_line("legend label", &entry.label)?;
    }
    if let Some(range) = spec.x_range {
        validate_axis_range("x", range)?;
    }
    if let Some(range) = spec.y_range {
        validate_axis_range("y", range)?;
    }
    Ok(dimensions)
}

fn auto_scatter_range(spec: &ScatterSpec, is_x: bool) -> (f64, f64) {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for point in &spec.points {
        let value = if is_x { point.x } else { point.y };
        min = min.min(value);
        max = max.max(value);
    }
    if let Some(reference) = &spec.reference {
        let values = if is_x {
            [reference.x0, reference.x1]
        } else {
            [reference.y0, reference.y1]
        };
        for value in values {
            min = min.min(value);
            max = max.max(value);
        }
    }
    if !min.is_finite() || !max.is_finite() {
        return (0.0, 1.0);
    }
    let span = max - min;
    if span <= 0.0 {
        let pad = (min.abs() * 0.1).max(1.0);
        return (min - pad, max + pad);
    }
    let pad = span * 0.08;
    let lower = if min >= 0.0 { 0.0 } else { min - pad };
    let upper = max + pad;
    if upper <= lower {
        (lower, lower + 1.0)
    } else {
        (lower, upper)
    }
}

fn draw_scatter(
    surface: &Surface<'_>,
    spec: &ScatterSpec,
    fonts: &FontSizes,
) -> Result<(), RenderError> {
    let width = surface.width();
    let height = surface.height();
    let margin = (f64::from(width.min(height)) * 0.03)
        .round()
        .clamp(12.0, 96.0) as u32;
    let small_gap = (f64::from(height) * 0.012).round().clamp(4.0, 32.0) as u32;
    let mut content_top = surface.draw_title_band(&spec.options, fonts, margin, small_gap)?;

    let mut legend_items: Vec<LegendItem> = Vec::new();
    if let Some(reference) = &spec.reference {
        if let Some(label) = &reference.label {
            legend_items.push(LegendItem::line(
                label.clone(),
                reference.color,
                reference.dashed,
                None,
            ));
        }
    }
    for entry in &spec.legend {
        match entry.marker {
            Some(marker) => {
                legend_items.push(LegendItem::marker(entry.label.clone(), entry.color, marker))
            }
            None => legend_items.push(LegendItem::line(
                entry.label.clone(),
                entry.color,
                entry.dashed,
                None,
            )),
        }
    }
    if spec.show_legend && !legend_items.is_empty() {
        let legend_width = width.saturating_sub(margin.saturating_mul(2)).max(1);
        let legend_height =
            surface.draw_legend_band(&legend_items, content_top, fonts.small, legend_width)?;
        content_top = content_top
            .saturating_add(legend_height)
            .saturating_add(small_gap);
    }

    let x_range = spec
        .x_range
        .unwrap_or_else(|| auto_scatter_range(spec, true));
    let y_range = spec
        .y_range
        .unwrap_or_else(|| auto_scatter_range(spec, false));
    let (tick_height, axis_label_height) = {
        let (_, tick_h) = surface.measure_text("0", fonts.tick, false)?;
        let (_, axis_h) = surface.measure_text("Mg", fonts.axis_label, false)?;
        (tick_h, axis_h)
    };
    let y_label_gutter = if spec.options.y_label.is_some() {
        (fonts.axis_label * 1.6).round() as u32
    } else {
        0
    };
    let max_y_tick_width = {
        let ticks = nice_ticks(y_range.0, y_range.1, 6);
        ticks
            .iter()
            .map(|tick| surface.measure_text(&format_number(*tick), fonts.tick, false))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|(w, _)| w)
            .max()
            .unwrap_or(0)
    };
    let bottom_area = margin
        .saturating_add(tick_height)
        .saturating_add(small_gap)
        .saturating_add(if spec.options.x_label.is_some() {
            axis_label_height.saturating_add(small_gap)
        } else {
            0
        });
    let plot_left = margin
        .saturating_add(y_label_gutter)
        .saturating_add(max_y_tick_width)
        .saturating_add(small_gap)
        .min(width.saturating_sub(8));
    let plot_right = width
        .saturating_sub(margin)
        .max(plot_left.saturating_add(1))
        .min(width);
    let plot_top = content_top.min(height.saturating_sub(1));
    let plot_bottom = height
        .saturating_sub(bottom_area)
        .max(plot_top.saturating_add(1))
        .min(height);

    let x_tick_width = surface.measure_text("-0000", fonts.tick, false)?.0.max(1);
    let x_ticks_target =
        ((plot_right.saturating_sub(plot_left)) / (x_tick_width + 12)).clamp(2, 8) as usize;
    let x_ticks = nice_ticks(x_range.0, x_range.1, x_ticks_target);
    let y_ticks = nice_ticks(y_range.0, y_range.1, 6);

    let map_x = |value: f64| -> i32 {
        map_axis(
            value,
            x_range.0,
            x_range.1,
            plot_left as i32,
            plot_right as i32,
        )
        .clamp(plot_left as i32, plot_right as i32)
    };
    let map_y = |value: f64| -> i32 {
        map_axis(
            value,
            y_range.0,
            y_range.1,
            plot_bottom as i32,
            plot_top as i32,
        )
        .clamp(plot_top as i32, plot_bottom as i32)
    };

    if spec.show_grid {
        for &tick in &y_ticks {
            let y = map_y(tick);
            surface.line(plot_left as i32, y, plot_right as i32, y, GRID_COLOR, 1)?;
        }
        for &tick in &x_ticks {
            let x = map_x(tick);
            surface.line(x, plot_top as i32, x, plot_bottom as i32, GRID_COLOR, 1)?;
        }
    }
    if y_range.0 <= 0.0 && y_range.1 >= 0.0 {
        let y = map_y(0.0);
        surface.line(plot_left as i32, y, plot_right as i32, y, ZERO_COLOR, 1)?;
    }
    if x_range.0 <= 0.0 && x_range.1 >= 0.0 {
        let x = map_x(0.0);
        surface.line(x, plot_top as i32, x, plot_bottom as i32, ZERO_COLOR, 1)?;
    }
    surface.line(
        plot_left as i32,
        plot_top as i32,
        plot_left as i32,
        plot_bottom as i32,
        AXIS_COLOR,
        1,
    )?;
    surface.line(
        plot_left as i32,
        plot_bottom as i32,
        plot_right as i32,
        plot_bottom as i32,
        AXIS_COLOR,
        1,
    )?;

    for &tick in &y_ticks {
        let y = map_y(tick);
        surface.line(plot_left as i32 - 4, y, plot_left as i32, y, AXIS_COLOR, 1)?;
        surface.draw_text(
            &format_number(tick),
            plot_left as i32 - 6,
            y,
            fonts.tick,
            false,
            TEXT_COLOR,
            HPos::Right,
            VPos::Center,
        )?;
    }
    for &tick in &x_ticks {
        let x = map_x(tick);
        surface.line(
            x,
            plot_bottom as i32,
            x,
            plot_bottom as i32 + 4,
            AXIS_COLOR,
            1,
        )?;
        surface.draw_text(
            &format_number(tick),
            x,
            plot_bottom as i32 + 6,
            fonts.tick,
            false,
            TEXT_COLOR,
            HPos::Center,
            VPos::Top,
        )?;
    }

    if let Some(reference) = &spec.reference {
        let x0 = map_x(reference.x0);
        let y0 = map_y(reference.y0);
        let x1 = map_x(reference.x1);
        let y1 = map_y(reference.y1);
        if reference.dashed {
            surface.dashed_line(x0, y0, x1, y1, reference.color, 2, 10.0, 6.0)?;
        } else {
            surface.line(x0, y0, x1, y1, reference.color, 2)?;
        }
    }

    let scale = (f64::from(height) / 900.0).clamp(0.5, 4.0);
    let default_radius = (4.0 * scale).round().clamp(2.0, 16.0) as i32;
    let mut placed_labels: Vec<(i32, i32, i32, i32)> = Vec::new();
    let max_radius = (f64::from(plot_right.saturating_sub(plot_left))
        .min(f64::from(plot_bottom.saturating_sub(plot_top)))
        * 0.12)
        .round()
        .clamp(4.0, 160.0) as i32;
    for (index, point) in spec.points.iter().enumerate() {
        let x = map_x(point.x);
        let y = map_y(point.y);
        let color = point.color.unwrap_or_else(|| {
            if spec.colors.is_empty() {
                DEFAULT_BAR_COLOR
            } else {
                spec.colors[index % spec.colors.len()]
            }
        });
        let radius = match point.size {
            Some(size) => ((size.sqrt() * scale).round() as i32).clamp(1, max_radius),
            None => default_radius,
        };
        surface.marker(x, y, radius, color, point.marker)?;
        if spec.show_labels && !point.label.is_empty() {
            let label_size = fonts.value;
            let offset = radius.max(2) + 4;
            let candidates: [(HPos, VPos, i32, i32); 8] = [
                (HPos::Left, VPos::Bottom, offset, -2),
                (HPos::Left, VPos::Top, offset, 2),
                (HPos::Right, VPos::Bottom, -offset, -2),
                (HPos::Right, VPos::Top, -offset, 2),
                (HPos::Left, VPos::Center, offset, 0),
                (HPos::Right, VPos::Center, -offset, 0),
                (HPos::Center, VPos::Bottom, 0, -offset),
                (HPos::Center, VPos::Top, 0, offset),
            ];
            let plot_left_i = plot_left as i32;
            let plot_right_i = plot_right as i32;
            let plot_top_i = plot_top as i32;
            let plot_bottom_i = plot_bottom as i32;
            let mut chosen: Option<(String, HPos, VPos, i32, i32, (i32, i32, i32, i32))> = None;
            let mut fallback: Option<(String, HPos, VPos, i32, i32, (i32, i32, i32, i32))> = None;
            for (hpos, vpos, dx, dy) in candidates {
                let text_x = x + dx;
                let text_y = y + dy;
                let available = match hpos {
                    HPos::Left => (plot_right_i - text_x).max(0) as u32,
                    HPos::Right => (text_x - plot_left_i).max(0) as u32,
                    HPos::Center => (plot_right_i - plot_left_i).max(0) as u32,
                };
                if available == 0 {
                    continue;
                }
                let fitted = surface.fit_text(&point.label, available, label_size, false)?;
                if fitted.is_empty() {
                    continue;
                }
                let (text_width, text_height) =
                    surface.measure_text(&fitted, label_size, false)?;
                let tw = text_width as i32;
                let th = text_height as i32;
                let left = match hpos {
                    HPos::Left => text_x,
                    HPos::Right => text_x - tw,
                    HPos::Center => text_x - tw / 2,
                };
                let top = match vpos {
                    VPos::Top => text_y,
                    VPos::Bottom => text_y - th,
                    VPos::Center => text_y - th / 2,
                };
                let rect = (left, top, left + tw, top + th);
                let inside = left >= plot_left_i
                    && rect.2 <= plot_right_i
                    && top >= plot_top_i
                    && rect.3 <= plot_bottom_i;
                let collides = placed_labels.iter().any(|other| {
                    rect.0 < other.2 + 2
                        && rect.2 + 2 > other.0
                        && rect.1 < other.3 + 2
                        && rect.3 + 2 > other.1
                });
                if fallback.is_none() {
                    fallback = Some((
                        fitted.clone(),
                        hpos,
                        vpos,
                        text_x,
                        text_y,
                        rect,
                    ));
                }
                if inside && !collides {
                    chosen = Some((fitted, hpos, vpos, text_x, text_y, rect));
                    break;
                }
            }
            if let Some((fitted, hpos, vpos, text_x, text_y, rect)) = chosen.or(fallback) {
                placed_labels.push(rect);
                surface.draw_text(
                    &fitted,
                    text_x,
                    text_y,
                    label_size,
                    false,
                    TEXT_COLOR,
                    hpos,
                    vpos,
                )?;
            }
        }
    }

    if let Some(x_label) = &spec.options.x_label {
        let center_x = ((plot_left + plot_right) / 2) as i32;
        surface.draw_text(
            x_label,
            center_x,
            height.saturating_sub(margin) as i32,
            fonts.axis_label,
            false,
            TEXT_COLOR,
            HPos::Center,
            VPos::Bottom,
        )?;
    }
    if let Some(y_label) = &spec.options.y_label {
        let center_y = ((plot_top + plot_bottom) / 2) as i32;
        surface.draw_text_rotated(
            y_label,
            (margin + y_label_gutter / 2) as i32,
            center_y,
            fonts.axis_label,
            false,
            TEXT_COLOR,
            HPos::Center,
            VPos::Center,
        )?;
    }
    Ok(())
}
