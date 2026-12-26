//! Deterministic heatmap/matrix rendering with sequential and diverging scales.

use plotters::style::text_anchor::{HPos, VPos};

use super::canvas::{
    contrast_text_color, draw_image, interpolate_color, validate_axis_range,
    validate_chart_options, ChartOptions, FontSizes, RgbImage, Surface,
};
use super::{
    format_number, validate_single_line, validate_value, RenderError, RgbColor, MAX_CATEGORIES,
};

/// Neutral colour used for missing (`None`) heatmap cells.
pub const HEATMAP_MISSING_COLOR: RgbColor = RgbColor::new(229, 229, 229);

const GRID_COLOR: RgbColor = RgbColor::new(205, 205, 205);
const AXIS_COLOR: RgbColor = RgbColor::new(70, 70, 70);
const TEXT_COLOR: RgbColor = RgbColor::new(0, 0, 0);

const VIRIDIS_STOPS: [RgbColor; 11] = [
    RgbColor::new(68, 1, 84),
    RgbColor::new(72, 36, 117),
    RgbColor::new(65, 68, 135),
    RgbColor::new(53, 95, 141),
    RgbColor::new(42, 120, 142),
    RgbColor::new(33, 145, 140),
    RgbColor::new(34, 168, 132),
    RgbColor::new(68, 191, 112),
    RgbColor::new(122, 209, 81),
    RgbColor::new(189, 223, 38),
    RgbColor::new(253, 231, 37),
];

const YL_OR_RD_STOPS: [RgbColor; 8] = [
    RgbColor::new(255, 255, 204),
    RgbColor::new(255, 237, 160),
    RgbColor::new(254, 217, 118),
    RgbColor::new(254, 178, 76),
    RgbColor::new(253, 141, 60),
    RgbColor::new(252, 78, 42),
    RgbColor::new(227, 26, 28),
    RgbColor::new(189, 0, 38),
];

const RED_YELLOW_GREEN_STOPS: [RgbColor; 5] = [
    RgbColor::new(178, 24, 43),
    RgbColor::new(244, 165, 130),
    RgbColor::new(247, 247, 247),
    RgbColor::new(166, 219, 160),
    RgbColor::new(26, 152, 80),
];

const RED_BLUE_STOPS: [RgbColor; 5] = [
    RgbColor::new(33, 102, 172),
    RgbColor::new(103, 169, 207),
    RgbColor::new(247, 247, 247),
    RgbColor::new(239, 138, 98),
    RgbColor::new(178, 24, 43),
];

/// Sequential colormap approximation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequentialPalette {
    /// Dark purple through teal to yellow (matplotlib `viridis`-like).
    Viridis,
    /// Pale yellow through orange to dark red (`YlOrRd`-like).
    YellowOrangeRed,
}

/// Diverging colormap approximation with a neutral midpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DivergingPalette {
    /// Red (low) - pale neutral (centre) - green (high), matching the legacy
    /// negative host effect scale.
    RedYellowGreen,
    /// Blue (low) - pale neutral (centre) - red (high).
    RedBlue,
}

/// Heatmap colour scale configuration.
#[derive(Debug, Clone, PartialEq)]
pub enum HeatmapColorMap {
    /// Sequential scale with optional explicit `(min, max)` bounds; when
    /// omitted bounds are derived from finite cells.
    Sequential {
        palette: SequentialPalette,
        range: Option<(f64, f64)>,
    },
    /// Diverging scale with explicit bounds and a strictly interior centre
    /// (for example 1.0 for presence ratios).
    Diverging {
        palette: DivergingPalette,
        center: f64,
        min: f64,
        max: f64,
    },
}

impl HeatmapColorMap {
    pub fn viridis() -> Self {
        Self::Sequential {
            palette: SequentialPalette::Viridis,
            range: None,
        }
    }

    pub fn viridis_range(min: f64, max: f64) -> Self {
        Self::Sequential {
            palette: SequentialPalette::Viridis,
            range: Some((min, max)),
        }
    }

    pub fn yl_or_rd() -> Self {
        Self::Sequential {
            palette: SequentialPalette::YellowOrangeRed,
            range: None,
        }
    }

    pub fn yl_or_rd_range(min: f64, max: f64) -> Self {
        Self::Sequential {
            palette: SequentialPalette::YellowOrangeRed,
            range: Some((min, max)),
        }
    }

    pub fn diverging(center: f64, min: f64, max: f64) -> Self {
        Self::Diverging {
            palette: DivergingPalette::RedYellowGreen,
            center,
            min,
            max,
        }
    }

    pub fn diverging_palette(palette: DivergingPalette, center: f64, min: f64, max: f64) -> Self {
        Self::Diverging {
            palette,
            center,
            min,
            max,
        }
    }
}

/// Specification of a deterministic heatmap.
#[derive(Debug, Clone, PartialEq)]
pub struct HeatmapSpec {
    pub options: ChartOptions,
    pub row_labels: Vec<String>,
    pub column_labels: Vec<String>,
    /// Row-major matrix: `cells[row][column]`; `None` renders the neutral
    /// missing colour.
    pub cells: Vec<Vec<Option<f64>>>,
    pub color_map: HeatmapColorMap,
    /// Colour for missing cells; defaults to [`HEATMAP_MISSING_COLOR`].
    pub missing_color: RgbColor,
    /// Draw numeric annotations inside sufficiently large cells.
    pub annotate: bool,
    /// Decimal places for numeric annotations (0..=6).
    pub annotation_decimals: u8,
    /// When set, only cells with `|value| >= threshold` are annotated.
    pub annotation_threshold: Option<f64>,
    /// Whether diagonal cells may be annotated (set false for lift matrices).
    pub annotate_diagonal: bool,
    /// Draw a vertical colour scale on the right.
    pub colorbar: bool,
    pub colorbar_label: Option<String>,
    /// Draw a vertical separator after this 0-based column index (for example
    /// government overlay columns).
    pub column_separator_after: Option<usize>,
    /// Draw a horizontal separator after this 0-based row index.
    pub row_separator_after: Option<usize>,
}

impl HeatmapSpec {
    pub fn new(
        options: ChartOptions,
        row_labels: Vec<String>,
        column_labels: Vec<String>,
        cells: Vec<Vec<Option<f64>>>,
    ) -> Self {
        Self {
            options,
            row_labels,
            column_labels,
            cells,
            color_map: HeatmapColorMap::viridis(),
            missing_color: HEATMAP_MISSING_COLOR,
            annotate: false,
            annotation_decimals: 2,
            annotation_threshold: None,
            annotate_diagonal: true,
            colorbar: true,
            colorbar_label: None,
            column_separator_after: None,
            row_separator_after: None,
        }
    }

    pub fn with_color_map(mut self, color_map: HeatmapColorMap) -> Self {
        self.color_map = color_map;
        self
    }

    pub fn with_missing_color(mut self, color: RgbColor) -> Self {
        self.missing_color = color;
        self
    }

    pub fn with_annotations(mut self, decimals: u8, threshold: Option<f64>) -> Self {
        self.annotate = true;
        self.annotation_decimals = decimals;
        self.annotation_threshold = threshold;
        self
    }

    pub fn with_diagonal_annotation(mut self, annotate: bool) -> Self {
        self.annotate_diagonal = annotate;
        self
    }

    pub fn with_colorbar(mut self, show: bool, label: Option<String>) -> Self {
        self.colorbar = show;
        self.colorbar_label = label;
        self
    }

    pub fn with_column_separator_after(mut self, index: usize) -> Self {
        self.column_separator_after = Some(index);
        self
    }

    pub fn with_row_separator_after(mut self, index: usize) -> Self {
        self.row_separator_after = Some(index);
        self
    }
}

/// Renders a heatmap to a deterministic RGB image.
pub fn render_heatmap_rgb(spec: &HeatmapSpec) -> Result<RgbImage, RenderError> {
    let dimensions = validate_heatmap(spec)?;
    let fonts = FontSizes::for_dimensions(dimensions);
    draw_image(dimensions, |surface| draw_heatmap(surface, spec, &fonts))
}

/// Renders a heatmap to deterministic PNG bytes.
pub fn render_heatmap_png(spec: &HeatmapSpec) -> Result<Vec<u8>, RenderError> {
    render_heatmap_rgb(spec)?.encode_png()
}

fn validate_heatmap(spec: &HeatmapSpec) -> Result<super::Dimensions, RenderError> {
    let dimensions = validate_chart_options(&spec.options)?;
    if spec.row_labels.is_empty() || spec.column_labels.is_empty() {
        return Err(RenderError::EmptyData);
    }
    if spec.row_labels.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.row_labels.len(),
            max: MAX_CATEGORIES,
        });
    }
    if spec.column_labels.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.column_labels.len(),
            max: MAX_CATEGORIES,
        });
    }
    for label in &spec.row_labels {
        validate_single_line("row label", label)?;
    }
    for label in &spec.column_labels {
        validate_single_line("column label", label)?;
    }
    if spec.cells.len() != spec.row_labels.len() {
        return Err(RenderError::MismatchedSeriesLength {
            field: "heatmap rows",
            expected: spec.row_labels.len(),
            got: spec.cells.len(),
        });
    }
    for row in &spec.cells {
        if row.len() != spec.column_labels.len() {
            return Err(RenderError::MismatchedSeriesLength {
                field: "heatmap row cells",
                expected: spec.column_labels.len(),
                got: row.len(),
            });
        }
        for value in row.iter().flatten() {
            validate_value("heatmap cell", *value)?;
        }
    }
    if spec.annotation_decimals > 6 {
        return Err(RenderError::InvalidOption {
            field: "annotation_decimals",
            reason: "must be between 0 and 6".to_owned(),
        });
    }
    if let Some(threshold) = spec.annotation_threshold {
        validate_value("annotation_threshold", threshold)?;
        if threshold < 0.0 {
            return Err(RenderError::InvalidValue {
                context: "annotation_threshold".to_owned(),
                value: threshold,
                reason: "threshold must be non-negative",
            });
        }
    }
    if let Some(label) = &spec.colorbar_label {
        validate_single_line("colorbar_label", label)?;
    }
    match &spec.color_map {
        HeatmapColorMap::Sequential { range, .. } => {
            if let Some(range) = range {
                validate_axis_range("color", *range)?;
            }
        }
        HeatmapColorMap::Diverging {
            center, min, max, ..
        } => {
            validate_axis_range("color", (*min, *max))?;
            validate_value("color_map center", *center)?;
            if !(min < center && center < max) {
                return Err(RenderError::InvalidOption {
                    field: "color_map",
                    reason: "diverging center must lie strictly between min and max".to_owned(),
                });
            }
        }
    }
    let column_count = spec.column_labels.len();
    if let Some(index) = spec.column_separator_after {
        if index >= column_count {
            return Err(RenderError::InvalidOption {
                field: "column_separator_after",
                reason: format!("index {index} is out of range for {column_count} columns"),
            });
        }
    }
    if let Some(index) = spec.row_separator_after {
        if index >= spec.row_labels.len() {
            return Err(RenderError::InvalidOption {
                field: "row_separator_after",
                reason: format!(
                    "index {index} is out of range for {} rows",
                    spec.row_labels.len()
                ),
            });
        }
    }
    Ok(dimensions)
}

#[derive(Debug, Clone)]
struct ResolvedScale {
    min: f64,
    max: f64,
    center: Option<f64>,
    stops: Vec<RgbColor>,
}

impl ResolvedScale {
    fn resolve(spec: &HeatmapSpec) -> Self {
        match &spec.color_map {
            HeatmapColorMap::Sequential { palette, range } => {
                let (min, max) = match range {
                    Some((min, max)) => (*min, *max),
                    None => auto_sequential_range(&spec.cells),
                };
                let stops = match palette {
                    SequentialPalette::Viridis => VIRIDIS_STOPS.to_vec(),
                    SequentialPalette::YellowOrangeRed => YL_OR_RD_STOPS.to_vec(),
                };
                Self {
                    min,
                    max,
                    center: None,
                    stops,
                }
            }
            HeatmapColorMap::Diverging {
                palette,
                center,
                min,
                max,
            } => {
                let stops = match palette {
                    DivergingPalette::RedYellowGreen => RED_YELLOW_GREEN_STOPS.to_vec(),
                    DivergingPalette::RedBlue => RED_BLUE_STOPS.to_vec(),
                };
                Self {
                    min: *min,
                    max: *max,
                    center: Some(*center),
                    stops,
                }
            }
        }
    }

    fn t_for_value(&self, value: f64) -> f64 {
        match self.center {
            Some(center) if value <= center => {
                let span = center - self.min;
                if span <= 0.0 {
                    0.5
                } else {
                    (0.5 * (value - self.min) / span).clamp(0.0, 0.5)
                }
            }
            Some(center) => {
                let span = self.max - center;
                if span <= 0.0 {
                    0.5
                } else {
                    (0.5 + 0.5 * (value - center) / span).clamp(0.5, 1.0)
                }
            }
            None => {
                let span = self.max - self.min;
                if span <= 0.0 {
                    0.5
                } else {
                    ((value - self.min) / span).clamp(0.0, 1.0)
                }
            }
        }
    }

    fn color_for_value(&self, value: f64) -> RgbColor {
        self.color_for_t(self.t_for_value(value))
    }

    fn color_for_t(&self, t: f64) -> RgbColor {
        interpolate_color(&self.stops, t)
    }

    fn middle_value(&self) -> f64 {
        self.center.unwrap_or((self.min + self.max) / 2.0)
    }
}

fn auto_sequential_range(cells: &[Vec<Option<f64>>]) -> (f64, f64) {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for row in cells {
        for cell in row.iter().flatten() {
            min = min.min(*cell);
            max = max.max(*cell);
        }
    }
    if !min.is_finite() || !max.is_finite() {
        return (0.0, 1.0);
    }
    if max <= min {
        let pad = (min.abs() * 0.05).max(0.5);
        return (min - pad, max + pad);
    }
    (min, max)
}

fn draw_heatmap(
    surface: &Surface<'_>,
    spec: &HeatmapSpec,
    fonts: &FontSizes,
) -> Result<(), RenderError> {
    let width = surface.width();
    let height = surface.height();
    let margin = (f64::from(width.min(height)) * 0.03)
        .round()
        .clamp(12.0, 96.0) as u32;
    let small_gap = (f64::from(height) * 0.012).round().clamp(4.0, 32.0) as u32;
    let title_bottom = surface.draw_title_band(&spec.options, fonts, margin, small_gap)?;
    let scale = ResolvedScale::resolve(spec);

    let rows = spec.row_labels.len();
    let cols = spec.column_labels.len();

    let max_row_label_width = spec
        .row_labels
        .iter()
        .map(|label| surface.measure_text(label, fonts.value, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let row_label_cap = ((f64::from(width) * 0.28).round() as u32).max(24);
    let row_label_col = max_row_label_width.min(row_label_cap);
    let y_label_gutter = if spec.options.y_label.is_some() {
        (fonts.axis_label * 1.6).round() as u32
    } else {
        0
    };

    let colorbar_strip_width = (f64::from(width) * 0.018).round().clamp(10.0, 32.0) as u32;
    let colorbar_tick_values = if spec.colorbar {
        vec![scale.min, scale.middle_value(), scale.max]
    } else {
        Vec::new()
    };
    let max_colorbar_tick_width = colorbar_tick_values
        .iter()
        .map(|value| surface.measure_text(&format_number(*value), fonts.tick, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let colorbar_tick_gap = (fonts.tick * 0.3).round().max(2.0) as u32;
    let base_colorbar_col = if spec.colorbar {
        colorbar_strip_width
            .saturating_add(colorbar_tick_gap)
            .saturating_add(max_colorbar_tick_width)
    } else {
        0
    };
    let colorbar_label_width = if let Some(label) = &spec.colorbar_label {
        surface.measure_text(label, fonts.small, false)?.0
    } else {
        0
    };
    let colorbar_col = if spec.colorbar {
        if spec.colorbar_label.is_some() {
            let max_label_col = (f64::from(width) * 0.16).round() as u32;
            base_colorbar_col.max(colorbar_label_width.min(max_label_col))
        } else {
            base_colorbar_col
        }
    } else {
        0
    };
    let colorbar_gap = if spec.colorbar { small_gap.max(8) } else { 0 };

    let max_x_caption_width = width
        .saturating_sub(margin.saturating_mul(2))
        .saturating_sub(y_label_gutter)
        .max(1);
    let x_caption_lines = if let Some(label) = &spec.options.x_label {
        surface.wrap_text(label, max_x_caption_width, fonts.axis_label, false)?
    } else {
        Vec::new()
    };
    let axis_line_height = if x_caption_lines.is_empty() {
        0
    } else {
        surface.measure_text("Mg", fonts.axis_label, false)?.1
    };
    let axis_line_gap = (fonts.axis_label * 0.15).round().max(1.0) as u32;
    let x_caption_height = if x_caption_lines.is_empty() {
        0
    } else {
        axis_line_height
            .saturating_mul(x_caption_lines.len() as u32)
            .saturating_add(axis_line_gap.saturating_mul(x_caption_lines.len().saturating_sub(1) as u32))
    };
    let max_x_label_width = spec
        .column_labels
        .iter()
        .map(|label| surface.measure_text(label, fonts.tick, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let x_label_gap = small_gap.max(4);
    let bottom_area = margin
        .saturating_add(x_label_gap)
        .saturating_add(max_x_label_width)
        .saturating_add(if x_caption_lines.is_empty() {
            0
        } else {
            small_gap.saturating_add(x_caption_height)
        });
    let plot_left = margin
        .saturating_add(y_label_gutter)
        .saturating_add(row_label_col)
        .saturating_add(small_gap)
        .min(width.saturating_sub(8));
    let plot_right = width
        .saturating_sub(margin)
        .saturating_sub(colorbar_col)
        .saturating_sub(colorbar_gap)
        .max(plot_left.saturating_add(1))
        .min(width);
    let plot_top = title_bottom.min(height.saturating_sub(1));
    let plot_bottom = height
        .saturating_sub(bottom_area)
        .max(plot_top.saturating_add(1))
        .min(height);

    let available_width = plot_right.saturating_sub(plot_left);
    let available_height = plot_bottom.saturating_sub(plot_top);
    let square_size = ((available_width as usize) / cols)
        .min((available_height as usize) / rows)
        .max(1) as u32;
    let square_width = square_size.saturating_mul(cols as u32);
    let square_height = square_size.saturating_mul(rows as u32);
    let use_squares = square_width <= available_width && square_height <= available_height;
    let (grid_left, grid_top) = if use_squares {
        (
            plot_left + (available_width - square_width) / 2,
            plot_top + (available_height - square_height) / 2,
        )
    } else {
        (plot_left, plot_top)
    };
    let grid_right = if use_squares {
        grid_left + square_width
    } else {
        plot_right
    };
    let grid_bottom = if use_squares {
        grid_top + square_height
    } else {
        plot_bottom
    };

    let cell_x = |column: usize| -> (i32, i32) {
        if use_squares {
            let x0 = grid_left + column as u32 * square_size;
            (x0 as i32, (x0 + square_size) as i32)
        } else {
            let x0 =
                grid_left as f64 + (column as f64 * f64::from(grid_right - grid_left) / cols as f64).round();
            let x1 = grid_left as f64
                + ((column + 1) as f64 * f64::from(grid_right - grid_left) / cols as f64).round();
            (
                (x0.round() as i32).min(grid_right as i32),
                (x1.round() as i32).min(grid_right as i32),
            )
        }
    };
    let cell_y = |row: usize| -> (i32, i32) {
        if use_squares {
            let y0 = grid_top + row as u32 * square_size;
            (y0 as i32, (y0 + square_size) as i32)
        } else {
            let y0 =
                grid_top as f64 + (row as f64 * f64::from(grid_bottom - grid_top) / rows as f64).round();
            let y1 = grid_top as f64
                + ((row + 1) as f64 * f64::from(grid_bottom - grid_top) / rows as f64).round();
            (
                (y0.round() as i32).min(grid_bottom as i32),
                (y1.round() as i32).min(grid_bottom as i32),
            )
        }
    };

    for (row_index, row) in spec.cells.iter().enumerate() {
        let (y0, y1) = cell_y(row_index);
        let center_y = (y0 + y1) / 2;
        for (column_index, cell) in row.iter().enumerate() {
            let (x0, x1) = cell_x(column_index);
            let color = match cell {
                Some(value) => scale.color_for_value(*value),
                None => spec.missing_color,
            };
            surface.fill_rect(x0, y0, x1, y1, color)?;
            if spec.annotate {
                if let Some(value) = cell {
                    let cell_width = (x1 - x0).max(0) as u32;
                    let cell_height = (y1 - y0).max(0) as u32;
                    let passes_threshold = spec
                        .annotation_threshold
                        .is_none_or(|threshold| value.abs() >= threshold);
                    let diagonal_ok = spec.annotate_diagonal || row_index != column_index;
                    let min_text_width = (fonts.small * 2.0).ceil() as u32;
                    let min_text_height = (fonts.small * 1.1).ceil() as u32;
                    let fits = cell_width >= 14.max(min_text_width)
                        && cell_height >= 10.max(min_text_height);
                    if passes_threshold && diagonal_ok && fits {
                        let value = if *value == 0.0 { 0.0 } else { *value };
                        let text = format!("{:.*}", usize::from(spec.annotation_decimals), value);
                        let (text_width, text_height) =
                            surface.measure_text(&text, fonts.small, false)?;
                        if text_width.saturating_add(4) <= cell_width
                            && text_height.saturating_add(2) <= cell_height
                        {
                            let center_x = (x0 + x1) / 2;
                            surface.draw_text(
                                &text,
                                center_x,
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
        let fitted_row_label = surface.fit_text(
            &spec.row_labels[row_index],
            row_label_col,
            fonts.value,
            false,
        )?;
        if !fitted_row_label.is_empty() {
            surface.draw_text(
                &fitted_row_label,
                grid_left as i32 - small_gap as i32,
                center_y,
                fonts.value,
                false,
                TEXT_COLOR,
                HPos::Right,
                VPos::Center,
            )?;
        }
    }

    for (column_index, label) in spec.column_labels.iter().enumerate() {
        let (x0, x1) = cell_x(column_index);
        let center_x = (x0 + x1) / 2;
        surface.draw_text_rotated_ccw(
            label,
            center_x,
            grid_bottom as i32 + x_label_gap as i32,
            fonts.tick,
            false,
            TEXT_COLOR,
            HPos::Right,
            VPos::Center,
        )?;
    }

    surface.rect_outline(
        grid_left as i32,
        grid_top as i32,
        grid_right as i32,
        grid_bottom as i32,
        GRID_COLOR,
        1,
    )?;

    if let Some(index) = spec.column_separator_after {
        let (_, boundary) = cell_x(index);
        let boundary = boundary.clamp(grid_left as i32, grid_right as i32);
        surface.line(
            boundary,
            grid_top as i32,
            boundary,
            grid_bottom as i32,
            AXIS_COLOR,
            3,
        )?;
    }
    if let Some(index) = spec.row_separator_after {
        let (_, boundary) = cell_y(index);
        let boundary = boundary.clamp(grid_top as i32, grid_bottom as i32);
        surface.line(
            grid_left as i32,
            boundary,
            grid_right as i32,
            boundary,
            AXIS_COLOR,
            3,
        )?;
    }

    if spec.colorbar {
        let colorbar_left = grid_right + colorbar_gap;
        let mut strip_top = grid_top;
        if let Some(label) = &spec.colorbar_label {
            let label_width = colorbar_col.max(1);
            let lines = surface.wrap_text(label, label_width, fonts.small, false)?;
            let line_gap = (fonts.small * 0.12).round().max(1.0) as u32;
            let center_x = (colorbar_left + colorbar_col / 2) as i32;
            let mut y = grid_top;
            for line in lines {
                if line.is_empty() {
                    continue;
                }
                let (_, line_height) = surface.measure_text(&line, fonts.small, false)?;
                surface.draw_text(
                    &line,
                    center_x,
                    y as i32,
                    fonts.small,
                    false,
                    TEXT_COLOR,
                    HPos::Center,
                    VPos::Top,
                )?;
                y = y.saturating_add(line_height).saturating_add(line_gap);
            }
            strip_top = y
                .saturating_sub(line_gap)
                .saturating_add(small_gap / 2);
        }
        let strip_bottom = grid_bottom;
        let strip_height = strip_bottom.saturating_sub(strip_top);
        if strip_height >= 2 {
            for offset in 0..strip_height {
                let fraction = 1.0 - f64::from(offset) / f64::from(strip_height - 1);
                let color = scale.color_for_t(fraction);
                surface.fill_rect(
                    colorbar_left as i32,
                    (strip_top + offset) as i32,
                    (colorbar_left + colorbar_strip_width) as i32,
                    (strip_top + offset + 1) as i32,
                    color,
                )?;
            }
            surface.rect_outline(
                colorbar_left as i32,
                strip_top as i32,
                (colorbar_left + colorbar_strip_width) as i32,
                strip_bottom as i32,
                AXIS_COLOR,
                1,
            )?;
            for (index, value) in colorbar_tick_values.iter().enumerate() {
                let fraction = match (&spec.color_map, index) {
                    (HeatmapColorMap::Sequential { .. }, 0) => 0.0,
                    (HeatmapColorMap::Sequential { .. }, 1) => 0.5,
                    (HeatmapColorMap::Sequential { .. }, _) => 1.0,
                    (HeatmapColorMap::Diverging { .. }, 0) => 0.0,
                    (HeatmapColorMap::Diverging { .. }, 1) => 0.5,
                    (HeatmapColorMap::Diverging { .. }, _) => 1.0,
                };
                let y =
                    strip_bottom as i32 - (fraction * f64::from(strip_height - 1)).round() as i32;
                surface.line(
                    (colorbar_left + colorbar_strip_width) as i32,
                    y,
                    (colorbar_left + colorbar_strip_width + 3) as i32,
                    y,
                    AXIS_COLOR,
                    1,
                )?;
                surface.draw_text(
                    &format_number(*value),
                    (colorbar_left + colorbar_strip_width + colorbar_tick_gap) as i32,
                    y,
                    fonts.tick,
                    false,
                    TEXT_COLOR,
                    HPos::Left,
                    VPos::Center,
                )?;
            }
        }
    }

    if !x_caption_lines.is_empty() {
        let center_x = ((margin + y_label_gutter + width.saturating_sub(margin)) / 2) as i32;
        let mut caption_y = height
            .saturating_sub(margin)
            .saturating_sub(x_caption_height);
        for line in &x_caption_lines {
            if line.is_empty() {
                continue;
            }
            surface.draw_text(
                line,
                center_x,
                caption_y as i32,
                fonts.axis_label,
                false,
                TEXT_COLOR,
                HPos::Center,
                VPos::Top,
            )?;
            caption_y = caption_y
                .saturating_add(axis_line_height)
                .saturating_add(axis_line_gap);
        }
    }
    if let Some(y_label) = &spec.options.y_label {
        let center_y = ((grid_top + grid_bottom) / 2) as i32;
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
