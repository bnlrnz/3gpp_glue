//! Deterministic line charts with optional secondary y-axis.

use plotters::style::text_anchor::{HPos, VPos};

use super::canvas::{
    draw_image, map_axis, nice_ticks, validate_axis_range, validate_chart_options, ChartOptions,
    FontSizes, LegendItem, MarkerShape, RgbImage, Surface,
};
use super::{
    format_number, validate_single_line, validate_value, RenderError, RgbColor, MAX_CATEGORIES,
    MAX_SERIES,
};

const GRID_COLOR: RgbColor = RgbColor::new(225, 225, 225);
const AXIS_COLOR: RgbColor = RgbColor::new(70, 70, 70);
const ZERO_COLOR: RgbColor = RgbColor::new(130, 130, 130);
const TEXT_COLOR: RgbColor = RgbColor::new(0, 0, 0);

/// One series of a line chart. `None` values are gaps (no line/marker).
#[derive(Debug, Clone, PartialEq)]
pub struct LineSeries {
    pub name: String,
    pub values: Vec<Option<f64>>,
    pub color: RgbColor,
    pub dashed: bool,
    pub markers: bool,
}

impl LineSeries {
    pub fn new(name: impl Into<String>, values: Vec<Option<f64>>, color: RgbColor) -> Self {
        Self {
            name: name.into(),
            values,
            color,
            dashed: false,
            markers: true,
        }
    }

    /// Convenience constructor for dense `f64` data; convert gaps to `None`
    /// yourself when needed.
    pub fn from_values(name: impl Into<String>, values: Vec<f64>, color: RgbColor) -> Self {
        Self::new(name, values.into_iter().map(Some).collect(), color)
    }

    pub fn with_dashed(mut self, dashed: bool) -> Self {
        self.dashed = dashed;
        self
    }

    pub fn with_markers(mut self, markers: bool) -> Self {
        self.markers = markers;
        self
    }
}

/// Specification of a deterministic line chart.
///
/// `series` are drawn against the left y-axis; `secondary` series are drawn
/// against the right y-axis (for example a raw-total dashed line over share
/// percentages). Sparse x-axis category labels are selected automatically so
/// labels do not collide. Explicit axis ranges clip plotted values to the
/// plot rectangle.
#[derive(Debug, Clone, PartialEq)]
pub struct LineChartSpec {
    pub options: ChartOptions,
    pub x_labels: Vec<String>,
    pub series: Vec<LineSeries>,
    pub secondary: Vec<LineSeries>,
    pub secondary_y_label: Option<String>,
    pub y_range: Option<(f64, f64)>,
    pub secondary_y_range: Option<(f64, f64)>,
    pub show_legend: bool,
    pub show_grid: bool,
}

impl LineChartSpec {
    pub fn new(options: ChartOptions, x_labels: Vec<String>, series: Vec<LineSeries>) -> Self {
        Self {
            options,
            x_labels,
            series,
            secondary: Vec::new(),
            secondary_y_label: None,
            y_range: None,
            secondary_y_range: None,
            show_legend: true,
            show_grid: true,
        }
    }

    pub fn with_secondary(mut self, secondary: Vec<LineSeries>) -> Self {
        self.secondary = secondary;
        self
    }

    pub fn with_secondary_y_label(mut self, label: impl Into<String>) -> Self {
        self.secondary_y_label = Some(label.into());
        self
    }

    pub fn with_y_range(mut self, range: (f64, f64)) -> Self {
        self.y_range = Some(range);
        self
    }

    pub fn with_secondary_y_range(mut self, range: (f64, f64)) -> Self {
        self.secondary_y_range = Some(range);
        self
    }

    pub fn with_legend(mut self, show: bool) -> Self {
        self.show_legend = show;
        self
    }

    pub fn with_grid(mut self, show: bool) -> Self {
        self.show_grid = show;
        self
    }
}

/// Renders a line chart to a deterministic RGB image.
pub fn render_line_chart_rgb(spec: &LineChartSpec) -> Result<RgbImage, RenderError> {
    let dimensions = validate_line_chart(spec)?;
    let fonts = FontSizes::for_dimensions(dimensions);
    draw_image(dimensions, |surface| draw_line_chart(surface, spec, &fonts))
}

/// Renders a line chart to deterministic PNG bytes.
pub fn render_line_chart_png(spec: &LineChartSpec) -> Result<Vec<u8>, RenderError> {
    render_line_chart_rgb(spec)?.encode_png()
}

fn validate_line_chart(spec: &LineChartSpec) -> Result<super::Dimensions, RenderError> {
    let dimensions = validate_chart_options(&spec.options)?;
    if spec.x_labels.is_empty() || spec.series.is_empty() {
        return Err(RenderError::EmptyData);
    }
    if spec.x_labels.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.x_labels.len(),
            max: MAX_CATEGORIES,
        });
    }
    if spec.series.len() > MAX_SERIES {
        return Err(RenderError::TooManySeries {
            count: spec.series.len(),
            max: MAX_SERIES,
        });
    }
    if spec.secondary.len() > MAX_SERIES {
        return Err(RenderError::TooManySeries {
            count: spec.secondary.len(),
            max: MAX_SERIES,
        });
    }
    for label in &spec.x_labels {
        validate_single_line("x tick label", label)?;
    }
    if let Some(label) = &spec.secondary_y_label {
        validate_single_line("secondary_y_label", label)?;
    }
    for series in spec.series.iter().chain(spec.secondary.iter()) {
        validate_single_line("series name", &series.name)?;
        if series.values.len() != spec.x_labels.len() {
            return Err(RenderError::MismatchedSeriesLength {
                field: "line series values",
                expected: spec.x_labels.len(),
                got: series.values.len(),
            });
        }
        for value in series.values.iter().flatten() {
            validate_value(&series.name, *value)?;
        }
    }
    if let Some(range) = spec.y_range {
        validate_axis_range("y", range)?;
    }
    if let Some(range) = spec.secondary_y_range {
        validate_axis_range("secondary y", range)?;
    }
    Ok(dimensions)
}

fn auto_line_range<'a>(series: impl Iterator<Item = &'a [Option<f64>]>) -> (f64, f64) {
    let mut raw_min = f64::INFINITY;
    let mut raw_max = f64::NEG_INFINITY;
    let mut any = false;
    for values in series {
        for value in values.iter().flatten() {
            raw_min = raw_min.min(*value);
            raw_max = raw_max.max(*value);
            any = true;
        }
    }
    if !any {
        return (0.0, 1.0);
    }
    let low = raw_min.min(0.0);
    let high = raw_max.max(0.0);
    let span = high - low;
    if span <= 0.0 {
        return (0.0, 1.0);
    }
    let pad = span * 0.06;
    let min = if low < 0.0 { low - pad } else { 0.0 };
    let max = if high > 0.0 { high + pad } else { 0.0 };
    if max <= min {
        (min, min + 1.0)
    } else {
        (min, max)
    }
}

fn series_values(spec: &LineChartSpec) -> (&[LineSeries], &[LineSeries]) {
    (&spec.series, &spec.secondary)
}

fn plot_y(value: f64, range: (f64, f64), plot_top: u32, plot_bottom: u32) -> i32 {
    map_axis(value, range.0, range.1, plot_bottom as i32, plot_top as i32)
        .clamp(plot_top as i32, plot_bottom as i32)
}

fn x_position(index: usize, count: usize, plot_left: u32, plot_right: u32) -> i32 {
    if count <= 1 {
        return ((plot_left + plot_right) / 2) as i32;
    }
    let fraction = (index as f64 + 0.5) / count as f64;
    plot_left as i32 + (fraction * f64::from(plot_right - plot_left)).round() as i32
}

fn draw_line_chart(
    surface: &Surface<'_>,
    spec: &LineChartSpec,
    fonts: &FontSizes,
) -> Result<(), RenderError> {
    let width = surface.width();
    let height = surface.height();
    let margin = (f64::from(width.min(height)) * 0.03)
        .round()
        .clamp(12.0, 96.0) as u32;
    let small_gap = (f64::from(height) * 0.012).round().clamp(4.0, 32.0) as u32;
    let mut content_top = surface.draw_title_band(&spec.options, fonts, margin, small_gap)?;

    let (primary_series, secondary_series) = series_values(spec);
    let mut legend_items: Vec<LegendItem> = Vec::new();
    for series in primary_series.iter().chain(secondary_series.iter()) {
        legend_items.push(LegendItem::line(
            series.name.clone(),
            series.color,
            series.dashed,
            if series.markers {
                Some(MarkerShape::Circle)
            } else {
                None
            },
        ));
    }
    if spec.show_legend && !legend_items.is_empty() {
        let legend_width = width.saturating_sub(margin.saturating_mul(2)).max(1);
        let legend_height =
            surface.draw_legend_band(&legend_items, content_top, fonts.small, legend_width)?;
        content_top = content_top
            .saturating_add(legend_height)
            .saturating_add(small_gap);
    }

    let primary_range = match spec.y_range {
        Some(range) => range,
        None => auto_line_range(primary_series.iter().map(|series| series.values.as_slice())),
    };
    let secondary_range = match spec.secondary_y_range {
        Some(range) => range,
        None => auto_line_range(
            secondary_series
                .iter()
                .map(|series| series.values.as_slice()),
        ),
    };
    let left_tick_count = 6usize;
    let primary_ticks = nice_ticks(primary_range.0, primary_range.1, left_tick_count);
    let secondary_ticks = if secondary_series.is_empty() {
        Vec::new()
    } else {
        nice_ticks(secondary_range.0, secondary_range.1, left_tick_count)
    };

    let max_left_tick_width = primary_ticks
        .iter()
        .map(|tick| surface.measure_text(&format_number(*tick), fonts.tick, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let max_right_tick_width = secondary_ticks
        .iter()
        .map(|tick| surface.measure_text(&format_number(*tick), fonts.tick, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let y_label_gutter = if spec.options.y_label.is_some() {
        (fonts.axis_label * 1.6).round() as u32
    } else {
        0
    };
    let secondary_gutter = if secondary_series.is_empty() {
        0
    } else {
        let label_gutter = if spec.secondary_y_label.is_some() {
            (fonts.axis_label * 1.6).round() as u32
        } else {
            0
        };
        max_right_tick_width
            .saturating_add(small_gap)
            .saturating_add(label_gutter)
    };
    let (tick_height, axis_label_height) = {
        let (_, tick_h) = surface.measure_text("0", fonts.tick, false)?;
        let (_, axis_h) = surface.measure_text("Mg", fonts.axis_label, false)?;
        (tick_h, axis_h)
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
        .saturating_add(max_left_tick_width)
        .saturating_add(small_gap)
        .min(width.saturating_sub(8));
    let plot_right = width
        .saturating_sub(margin)
        .saturating_sub(secondary_gutter)
        .max(plot_left.saturating_add(1))
        .min(width);
    let plot_top = content_top.min(height.saturating_sub(1));
    let plot_bottom = height
        .saturating_sub(bottom_area)
        .max(plot_top.saturating_add(1))
        .min(height);

    if spec.show_grid {
        for &tick in &primary_ticks {
            let y = plot_y(tick, primary_range, plot_top, plot_bottom);
            surface.line(plot_left as i32, y, plot_right as i32, y, GRID_COLOR, 1)?;
        }
    }
    if primary_range.0 <= 0.0 && primary_range.1 >= 0.0 {
        let y = plot_y(0.0, primary_range, plot_top, plot_bottom);
        surface.line(plot_left as i32, y, plot_right as i32, y, ZERO_COLOR, 1)?;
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

    for &tick in &primary_ticks {
        let y = plot_y(tick, primary_range, plot_top, plot_bottom);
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
    for &tick in &secondary_ticks {
        let y = plot_y(tick, secondary_range, plot_top, plot_bottom);
        surface.line(
            plot_right as i32,
            y,
            plot_right as i32 + 4,
            y,
            AXIS_COLOR,
            1,
        )?;
        surface.draw_text(
            &format_number(tick),
            plot_right as i32 + 6,
            y,
            fonts.tick,
            false,
            TEXT_COLOR,
            HPos::Left,
            VPos::Center,
        )?;
    }

    let x_count = spec.x_labels.len();
    let max_x_label_width = spec
        .x_labels
        .iter()
        .map(|label| surface.measure_text(label, fonts.tick, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let label_spacing = max_x_label_width.saturating_add(12).max(1);
    let max_labels = (plot_right.saturating_sub(plot_left) / label_spacing).max(1) as usize;
    let step = x_count.div_ceil(max_labels).max(1);
    let mut tick_indices: Vec<usize> = (0..x_count).step_by(step).collect();
    if x_count > 1 && tick_indices.last().copied() != Some(x_count - 1) {
        let last = x_count - 1;
        let previous = tick_indices.last().copied().unwrap_or(0);
        let spacing = f64::from(plot_right.saturating_sub(plot_left))
            / (x_count.saturating_sub(1).max(1) as f64);
        if (last - previous) as f64 * spacing >= f64::from(label_spacing) {
            tick_indices.push(last);
        }
    }
    for &index in &tick_indices {
        if spec.show_grid {
            let x = x_position(index, x_count, plot_left, plot_right);
            surface.line(x, plot_top as i32, x, plot_bottom as i32, GRID_COLOR, 1)?;
        }
        let x = x_position(index, x_count, plot_left, plot_right);
        surface.line(
            x,
            plot_bottom as i32,
            x,
            plot_bottom as i32 + 4,
            AXIS_COLOR,
            1,
        )?;
        let label = &spec.x_labels[index];
        let fitted = surface.fit_text(label, label_spacing.saturating_sub(6), fonts.tick, false)?;
        if !fitted.is_empty() {
            surface.draw_text(
                &fitted,
                x,
                plot_bottom as i32 + 6,
                fonts.tick,
                false,
                TEXT_COLOR,
                HPos::Center,
                VPos::Top,
            )?;
        }
    }

    let line_width = (f64::from(height) * 0.003).round().clamp(1.0, 5.0) as u32;
    let marker_radius = (f64::from(height) * 0.004).round().clamp(2.0, 10.0) as i32;
    let draw_series = |series: &LineSeries, range: (f64, f64)| -> Result<(), RenderError> {
        let points: Vec<Option<(i32, i32)>> = series
            .values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                value.map(|value| {
                    let x = x_position(index, x_count, plot_left, plot_right);
                    let y = plot_y(value, range, plot_top, plot_bottom);
                    (x, y)
                })
            })
            .collect();
        let mut run: Vec<(i32, i32)> = Vec::new();
        let flush = |points: &mut Vec<(i32, i32)>| -> Result<(), RenderError> {
            if points.len() >= 2 {
                if series.dashed {
                    for pair in points.windows(2) {
                        surface.dashed_line(
                            pair[0].0,
                            pair[0].1,
                            pair[1].0,
                            pair[1].1,
                            series.color,
                            line_width,
                            8.0,
                            5.0,
                        )?;
                    }
                } else {
                    surface.polyline(points, series.color, line_width)?;
                }
            }
            points.clear();
            Ok(())
        };
        for point in points {
            match point {
                Some(point) => run.push(point),
                None => flush(&mut run)?,
            }
        }
        flush(&mut run)?;
        if series.markers {
            for point in series.values.iter().enumerate() {
                if let (index, Some(value)) = point {
                    let x = x_position(index, x_count, plot_left, plot_right);
                    let y = plot_y(*value, range, plot_top, plot_bottom);
                    surface.marker(x, y, marker_radius, series.color, MarkerShape::Circle)?;
                }
            }
        }
        Ok(())
    };

    for series in primary_series {
        draw_series(series, primary_range)?;
    }
    for series in secondary_series {
        draw_series(series, secondary_range)?;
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
    if let Some(y_label) = &spec.secondary_y_label {
        if !secondary_series.is_empty() {
            let gutter = (fonts.axis_label * 1.6).round() as u32;
            let center_y = ((plot_top + plot_bottom) / 2) as i32;
            surface.draw_text_rotated(
                y_label,
                width.saturating_sub(margin + gutter / 2) as i32,
                center_y,
                fonts.axis_label,
                false,
                TEXT_COLOR,
                HPos::Center,
                VPos::Center,
            )?;
        }
    }
    Ok(())
}
