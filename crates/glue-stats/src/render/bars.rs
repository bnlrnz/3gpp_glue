//! Deterministic horizontal bar and 100% stacked horizontal bar charts.

use plotters::style::text_anchor::{HPos, VPos};

use super::canvas::{
    contrast_text_color, draw_image, map_axis, nice_ticks, validate_axis_range,
    validate_chart_options, ChartOptions, FontSizes, LegendItem, RgbImage, Surface,
};
use super::{
    format_number, validate_single_line, validate_value, RenderError, RgbColor, MAX_CATEGORIES,
    MAX_SERIES,
};

/// Default horizontal bar colour (legacy contribution `#4C78A8`).
pub const HORIZONTAL_BAR_DEFAULT_COLOR: RgbColor = RgbColor::new(76, 120, 168);

const GRID_COLOR: RgbColor = RgbColor::new(222, 222, 222);
const AXIS_COLOR: RgbColor = RgbColor::new(70, 70, 70);
const TEXT_COLOR: RgbColor = RgbColor::new(0, 0, 0);
const ZERO_ROW_COLOR: RgbColor = RgbColor::new(229, 229, 229);

/// Specification of a horizontal bar chart.
///
/// Rows are drawn top-to-bottom in caller order. Negative values extend left
/// of the zero baseline; positive values extend right. Long row labels are
/// truncated with `...` to fit the reserved label column.
#[derive(Debug, Clone, PartialEq)]
pub struct HorizontalBarSpec {
    pub options: ChartOptions,
    /// Row labels and values in display order.
    pub rows: Vec<(String, f64)>,
    /// Optional colour palette cycled per row. Empty uses
    /// [`HORIZONTAL_BAR_DEFAULT_COLOR`].
    pub colors: Vec<RgbColor>,
    /// Optional per-row custom value label text (drawn instead of the default
    /// formatted value). Empty, or one entry with `None` per row.
    pub annotations: Vec<Option<String>>,
    /// Optional explicit x-axis range; values outside are clipped to the plot.
    pub value_range: Option<(f64, f64)>,
    /// Draw value labels beyond each bar end (default `true`).
    pub show_value_labels: bool,
    /// Draw vertical grid lines at x ticks (default `true`).
    pub show_grid: bool,
}

impl HorizontalBarSpec {
    pub fn new(options: ChartOptions, rows: Vec<(String, f64)>) -> Self {
        Self {
            options,
            rows,
            colors: Vec::new(),
            annotations: Vec::new(),
            value_range: None,
            show_value_labels: true,
            show_grid: true,
        }
    }

    pub fn with_colors(mut self, colors: Vec<RgbColor>) -> Self {
        self.colors = colors;
        self
    }

    pub fn with_annotations(mut self, annotations: Vec<Option<String>>) -> Self {
        self.annotations = annotations;
        self
    }

    pub fn with_value_range(mut self, range: (f64, f64)) -> Self {
        self.value_range = Some(range);
        self
    }

    pub fn with_value_labels(mut self, show: bool) -> Self {
        self.show_value_labels = show;
        self
    }

    pub fn with_grid(mut self, show: bool) -> Self {
        self.show_grid = show;
        self
    }
}

/// Renders a horizontal bar chart to a deterministic RGB image.
pub fn render_horizontal_bar_rgb(spec: &HorizontalBarSpec) -> Result<RgbImage, RenderError> {
    let dimensions = validate_horizontal_bar(spec)?;
    let fonts = FontSizes::for_dimensions(dimensions);
    draw_image(dimensions, |surface| {
        draw_horizontal_bars(surface, spec, &fonts)
    })
}

/// Renders a horizontal bar chart to deterministic PNG bytes.
pub fn render_horizontal_bar_png(spec: &HorizontalBarSpec) -> Result<Vec<u8>, RenderError> {
    render_horizontal_bar_rgb(spec)?.encode_png()
}

fn validate_horizontal_bar(spec: &HorizontalBarSpec) -> Result<super::Dimensions, RenderError> {
    let dimensions = validate_chart_options(&spec.options)?;
    if spec.rows.is_empty() {
        return Err(RenderError::EmptyData);
    }
    if spec.rows.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.rows.len(),
            max: MAX_CATEGORIES,
        });
    }
    for (label, value) in &spec.rows {
        validate_single_line("row label", label)?;
        validate_value(label, *value)?;
    }
    if !spec.annotations.is_empty() && spec.annotations.len() != spec.rows.len() {
        return Err(RenderError::MismatchedSeriesLength {
            field: "annotations",
            expected: spec.rows.len(),
            got: spec.annotations.len(),
        });
    }
    for annotation in spec.annotations.iter().flatten() {
        validate_single_line("annotation", annotation)?;
    }
    if let Some(range) = spec.value_range {
        validate_axis_range("value", range)?;
    }
    Ok(dimensions)
}

fn auto_horizontal_range(values: impl Iterator<Item = f64>) -> (f64, f64) {
    let mut raw_min = 0.0_f64;
    let mut raw_max = 0.0_f64;
    for value in values {
        raw_min = raw_min.min(value);
        raw_max = raw_max.max(value);
    }
    let span = raw_max - raw_min;
    if span <= 0.0 {
        return (0.0, 1.0);
    }
    let pad = span * 0.08;
    let min = if raw_min < 0.0 { raw_min - pad } else { 0.0 };
    let max = if raw_max > 0.0 { raw_max + pad } else { 0.0 };
    if max <= min {
        (min, min + 1.0)
    } else {
        (min, max)
    }
}

fn draw_horizontal_bars(
    surface: &Surface<'_>,
    spec: &HorizontalBarSpec,
    fonts: &FontSizes,
) -> Result<(), RenderError> {
    let width = surface.width();
    let height = surface.height();
    let margin = (f64::from(width.min(height)) * 0.03)
        .round()
        .clamp(12.0, 96.0) as u32;
    let small_gap = (f64::from(height) * 0.012).round().clamp(4.0, 32.0) as u32;
    let title_bottom = surface.draw_title_band(&spec.options, fonts, margin, small_gap)?;

    let max_text_width = spec
        .rows
        .iter()
        .map(|(label, _)| surface.measure_text(label, fonts.value, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let label_cap = ((f64::from(width) * 0.30).round() as u32).max(24);
    let label_width = max_text_width.min(label_cap);
    let y_label_gutter = if spec.options.y_label.is_some() {
        (fonts.axis_label * 1.6).round() as u32
    } else {
        0
    };
    let value_texts: Vec<String> = spec
        .rows
        .iter()
        .enumerate()
        .map(|(index, (_label, value))| {
            match spec.annotations.get(index).and_then(Option::as_ref) {
                Some(annotation) => annotation.clone(),
                None => format_number(*value),
            }
        })
        .collect();
    let max_value_width = value_texts
        .iter()
        .map(|text| surface.measure_text(text, fonts.value, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let value_cap = ((f64::from(width) * 0.32).round() as u32).max(24);
    let value_band = if spec.show_value_labels {
        max_value_width.min(value_cap).saturating_add(small_gap)
    } else {
        0
    };

    let (tick_height, axis_label_height, tick_width_estimate) = {
        let (_, tick_h) = surface.measure_text("0", fonts.tick, false)?;
        let (_, axis_h) = surface.measure_text("Mg", fonts.axis_label, false)?;
        let (tick_w, _) = surface.measure_text("-0000", fonts.tick, false)?;
        (tick_h, axis_h, tick_w)
    };
    let bottom_area = margin
        .saturating_add(tick_height)
        .saturating_add(small_gap)
        .saturating_add(if spec.options.x_label.is_some() {
            axis_label_height.saturating_add(small_gap)
        } else {
            0
        });
    let left_base = margin
        .saturating_add(y_label_gutter)
        .saturating_add(label_width)
        .saturating_add(small_gap);
    let plot_left = left_base.min(width.saturating_sub(8));
    let plot_right = width
        .saturating_sub(margin)
        .saturating_sub(value_band)
        .max(plot_left.saturating_add(1))
        .min(width);
    let plot_top = title_bottom.min(height.saturating_sub(1));
    let plot_bottom = height
        .saturating_sub(bottom_area)
        .max(plot_top.saturating_add(1))
        .min(height);

    let (x_min, x_max) = match spec.value_range {
        Some(range) => range,
        None => auto_horizontal_range(spec.rows.iter().map(|(_, value)| *value)),
    };

    let ticks_target =
        ((plot_right.saturating_sub(plot_left)) / tick_width_estimate.max(1)).clamp(2, 7) as usize;
    let ticks = nice_ticks(x_min, x_max, ticks_target);

    if spec.show_grid {
        for &tick in &ticks {
            let x = map_axis(tick, x_min, x_max, plot_left as i32, plot_right as i32);
            surface.line(x, plot_top as i32, x, plot_bottom as i32, GRID_COLOR, 1)?;
        }
    }

    let zero_x = map_axis(0.0, x_min, x_max, plot_left as i32, plot_right as i32)
        .clamp(plot_left as i32, plot_right as i32);
    if x_min <= 0.0 && x_max >= 0.0 {
        surface.line(
            zero_x,
            plot_top as i32,
            zero_x,
            plot_bottom as i32,
            AXIS_COLOR,
            1,
        )?;
    }

    for &tick in &ticks {
        let x = map_axis(tick, x_min, x_max, plot_left as i32, plot_right as i32);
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

    let row_count = spec.rows.len() as f64;
    let plot_height = f64::from(plot_bottom - plot_top);
    let row_height = (plot_height / row_count).max(1.0);
    let bar_height = (row_height * 0.68).round().clamp(1.0, 96.0) as i32;
    let label_x = plot_left as i32 - small_gap as i32;

    for (index, (label, value)) in spec.rows.iter().enumerate() {
        let center_y = plot_top as i32 + ((index as f64 + 0.5) * row_height).round() as i32;
        let fitted_label = surface.fit_text(label, label_width, fonts.value, false)?;
        if !fitted_label.is_empty() {
            surface.draw_text(
                &fitted_label,
                label_x,
                center_y,
                fonts.value,
                false,
                TEXT_COLOR,
                HPos::Right,
                VPos::Center,
            )?;
        }
        let y0 = center_y - bar_height / 2;
        let y1 = (y0 + bar_height).max(y0 + 1);
        let value_x = map_axis(*value, x_min, x_max, plot_left as i32, plot_right as i32)
            .clamp(plot_left as i32, plot_right as i32);
        let (x0, x1) = if *value >= 0.0 {
            (zero_x, value_x)
        } else {
            (value_x, zero_x)
        };
        let color = if spec.colors.is_empty() {
            HORIZONTAL_BAR_DEFAULT_COLOR
        } else {
            spec.colors[index % spec.colors.len()]
        };
        if x1 > x0 {
            surface.fill_rect(x0, y0, x1, y1, color)?;
        }

        if spec.show_value_labels {
            let text = &value_texts[index];
            if !text.is_empty() {
                if *value >= 0.0 {
                    let text_x = x1.saturating_add(4).clamp(0, width as i32);
                    let available = width.saturating_sub(margin).saturating_sub(text_x as u32);
                    let fitted = surface.fit_text(text, available, fonts.value, false)?;
                    if !fitted.is_empty() {
                        surface.draw_text(
                            &fitted,
                            text_x,
                            center_y,
                            fonts.value,
                            false,
                            TEXT_COLOR,
                            HPos::Left,
                            VPos::Center,
                        )?;
                    }
                } else {
                    let text_x = x0.saturating_sub(4).clamp(0, width as i32);
                    let available = (text_x as u32).saturating_sub(margin);
                    let fitted = surface.fit_text(text, available, fonts.value, false)?;
                    if !fitted.is_empty() {
                        surface.draw_text(
                            &fitted,
                            text_x,
                            center_y,
                            fonts.value,
                            false,
                            TEXT_COLOR,
                            HPos::Right,
                            VPos::Center,
                        )?;
                    }
                }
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

/// One series in a 100% stacked horizontal bar chart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackedBarSeries {
    pub name: String,
    pub color: RgbColor,
}

impl StackedBarSeries {
    pub fn new(name: impl Into<String>, color: RgbColor) -> Self {
        Self {
            name: name.into(),
            color,
        }
    }
}

/// One row of a 100% stacked horizontal bar chart.
#[derive(Debug, Clone, PartialEq)]
pub struct StackedBarRow {
    pub label: String,
    pub values: Vec<f64>,
}

impl StackedBarRow {
    pub fn new(label: impl Into<String>, values: Vec<f64>) -> Self {
        Self {
            label: label.into(),
            values,
        }
    }
}

/// Specification of a 100% stacked horizontal bar chart.
///
/// Each row's non-negative values are normalised to percentages of that row's
/// total. Rows whose total is zero draw a neutral light-grey placeholder bar.
#[derive(Debug, Clone, PartialEq)]
pub struct StackedBarSpec {
    pub options: ChartOptions,
    pub rows: Vec<StackedBarRow>,
    pub series: Vec<StackedBarSeries>,
    /// Draw percentage labels inside segments wide enough to contain them.
    pub show_segment_labels: bool,
    /// Draw each row's raw total to the right of its 100% bar.
    pub show_row_totals: bool,
    /// Draw a horizontal legend band for the series.
    pub show_legend: bool,
}

impl StackedBarSpec {
    pub fn new(
        options: ChartOptions,
        rows: Vec<StackedBarRow>,
        series: Vec<StackedBarSeries>,
    ) -> Self {
        Self {
            options,
            rows,
            series,
            show_segment_labels: false,
            show_row_totals: false,
            show_legend: true,
        }
    }

    pub fn with_segment_labels(mut self, show: bool) -> Self {
        self.show_segment_labels = show;
        self
    }

    pub fn with_row_totals(mut self, show: bool) -> Self {
        self.show_row_totals = show;
        self
    }

    pub fn with_legend(mut self, show: bool) -> Self {
        self.show_legend = show;
        self
    }
}

/// Renders a 100% stacked horizontal bar chart to a deterministic RGB image.
pub fn render_stacked_bar_rgb(spec: &StackedBarSpec) -> Result<RgbImage, RenderError> {
    let dimensions = validate_stacked_bar(spec)?;
    let fonts = FontSizes::for_dimensions(dimensions);
    draw_image(dimensions, |surface| {
        draw_stacked_bars(surface, spec, &fonts)
    })
}

/// Renders a 100% stacked horizontal bar chart to deterministic PNG bytes.
pub fn render_stacked_bar_png(spec: &StackedBarSpec) -> Result<Vec<u8>, RenderError> {
    render_stacked_bar_rgb(spec)?.encode_png()
}

fn validate_stacked_bar(spec: &StackedBarSpec) -> Result<super::Dimensions, RenderError> {
    let dimensions = validate_chart_options(&spec.options)?;
    if spec.rows.is_empty() || spec.series.is_empty() {
        return Err(RenderError::EmptyData);
    }
    if spec.rows.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.rows.len(),
            max: MAX_CATEGORIES,
        });
    }
    if spec.series.len() > MAX_SERIES {
        return Err(RenderError::TooManySeries {
            count: spec.series.len(),
            max: MAX_SERIES,
        });
    }
    for series in &spec.series {
        validate_single_line("series name", &series.name)?;
    }
    for row in &spec.rows {
        validate_single_line("row label", &row.label)?;
        if row.values.len() != spec.series.len() {
            return Err(RenderError::MismatchedSeriesLength {
                field: "stacked row values",
                expected: spec.series.len(),
                got: row.values.len(),
            });
        }
        for value in &row.values {
            validate_value(&row.label, *value)?;
            if *value < 0.0 {
                return Err(RenderError::InvalidValue {
                    context: row.label.clone(),
                    value: *value,
                    reason: "stacked bar values must be non-negative",
                });
            }
        }
    }
    Ok(dimensions)
}

fn draw_stacked_bars(
    surface: &Surface<'_>,
    spec: &StackedBarSpec,
    fonts: &FontSizes,
) -> Result<(), RenderError> {
    let width = surface.width();
    let height = surface.height();
    let margin = (f64::from(width.min(height)) * 0.03)
        .round()
        .clamp(12.0, 96.0) as u32;
    let small_gap = (f64::from(height) * 0.012).round().clamp(4.0, 32.0) as u32;
    let mut title_bottom = surface.draw_title_band(&spec.options, fonts, margin, small_gap)?;

    if spec.show_legend && !spec.series.is_empty() {
        let items: Vec<LegendItem> = spec
            .series
            .iter()
            .map(|series| LegendItem::swatch(series.name.clone(), series.color))
            .collect();
        let legend_width = width.saturating_sub(margin.saturating_mul(2)).max(1);
        let legend_height =
            surface.draw_legend_band(&items, title_bottom, fonts.small, legend_width)?;
        title_bottom = title_bottom
            .saturating_add(legend_height)
            .saturating_add(small_gap);
    }

    let max_label_width = spec
        .rows
        .iter()
        .map(|row| surface.measure_text(&row.label, fonts.value, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let label_cap = ((f64::from(width) * 0.30).round() as u32).max(24);
    let label_width = max_label_width.min(label_cap);
    let y_label_gutter = if spec.options.y_label.is_some() {
        (fonts.axis_label * 1.6).round() as u32
    } else {
        0
    };
    let totals_width = if spec.show_row_totals {
        let max_total: f64 = spec
            .rows
            .iter()
            .map(|row| row.values.iter().sum::<f64>())
            .fold(0.0_f64, f64::max);
        let (w, _) = surface.measure_text(&format_number(max_total), fonts.value, false)?;
        w.min(((f64::from(width) * 0.2).round() as u32).max(24))
            .saturating_add(small_gap)
    } else {
        0
    };
    let (tick_height, axis_label_height, tick_width_estimate) = {
        let (_, tick_h) = surface.measure_text("100", fonts.tick, false)?;
        let (_, axis_h) = surface.measure_text("Mg", fonts.axis_label, false)?;
        let (tick_w, _) = surface.measure_text("100", fonts.tick, false)?;
        (tick_h, axis_h, tick_w)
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
        .saturating_add(label_width)
        .saturating_add(small_gap)
        .min(width.saturating_sub(8));
    let plot_right = width
        .saturating_sub(margin)
        .saturating_sub(totals_width)
        .max(plot_left.saturating_add(1))
        .min(width);
    let plot_top = title_bottom.min(height.saturating_sub(1));
    let plot_bottom = height
        .saturating_sub(bottom_area)
        .max(plot_top.saturating_add(1))
        .min(height);

    let tick_target =
        ((plot_right.saturating_sub(plot_left)) / tick_width_estimate.max(1)).clamp(2, 7) as usize;
    let ticks = nice_ticks(0.0, 100.0, tick_target);
    for &tick in &ticks {
        let x = map_axis(tick, 0.0, 100.0, plot_left as i32, plot_right as i32);
        surface.line(x, plot_top as i32, x, plot_bottom as i32, GRID_COLOR, 1)?;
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

    let row_count = spec.rows.len() as f64;
    let plot_height = f64::from(plot_bottom - plot_top);
    let row_height = (plot_height / row_count).max(1.0);
    let bar_height = (row_height * 0.68).round().clamp(1.0, 96.0) as i32;
    let plot_width = f64::from(plot_right - plot_left);
    let label_x = plot_left as i32 - small_gap as i32;

    for (row_index, row) in spec.rows.iter().enumerate() {
        let center_y = plot_top as i32 + ((row_index as f64 + 0.5) * row_height).round() as i32;
        let y0 = center_y - bar_height / 2;
        let y1 = (y0 + bar_height).max(y0 + 1);
        let fitted_label = surface.fit_text(&row.label, label_width, fonts.value, false)?;
        if !fitted_label.is_empty() {
            surface.draw_text(
                &fitted_label,
                label_x,
                center_y,
                fonts.value,
                false,
                TEXT_COLOR,
                HPos::Right,
                VPos::Center,
            )?;
        }
        let total: f64 = row.values.iter().sum();
        if total <= 0.0 {
            surface.fill_rect(plot_left as i32, y0, plot_right as i32, y1, ZERO_ROW_COLOR)?;
        } else {
            let mut cumulative = 0.0_f64;
            for (series_index, value) in row.values.iter().enumerate() {
                let start_fraction = cumulative / total;
                cumulative += *value;
                let end_fraction = cumulative / total;
                let x0 = plot_left as i32 + (start_fraction * plot_width).round() as i32;
                let x1 = plot_left as i32 + (end_fraction * plot_width).round() as i32;
                let x1 = if *value > 0.0 { x1.max(x0 + 1) } else { x1 };
                if x1 > x0 {
                    let color = spec.series[series_index].color;
                    surface.fill_rect(x0, y0, x1.min(plot_right as i32), y1, color)?;
                    if spec.show_segment_labels {
                        let percent = value / total * 100.0;
                        let text = format!("{percent:.0}%");
                        let (text_width, _) = surface.measure_text(&text, fonts.small, false)?;
                        if (x1 - x0) as u32 >= text_width + 4 {
                            surface.draw_text(
                                &text,
                                (x0 + x1) / 2,
                                center_y,
                                fonts.small,
                                false,
                                contrast_text_color(color),
                                HPos::Center,
                                VPos::Center,
                            )?;
                        }
                    }
                }
            }
        }
        if spec.show_row_totals {
            surface.draw_text(
                &format_number(total),
                plot_right as i32 + small_gap as i32,
                center_y,
                fonts.value,
                false,
                TEXT_COLOR,
                HPos::Left,
                VPos::Center,
            )?;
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
