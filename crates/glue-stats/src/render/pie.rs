//! Deterministic pie charts with configurable side legend placement.

use std::f64::consts::TAU;

use plotters::style::text_anchor::{HPos, VPos};

use super::canvas::{
    draw_image, validate_chart_options, ChartOptions, FontSizes, RgbImage, Surface,
};
use super::{
    format_number, validate_single_line, validate_value, RenderError, RgbColor, MAX_CATEGORIES,
    TAB20,
};

/// Default pie slice colours (`tab20`, cycled by slice index).
pub const DEFAULT_PIE_COLORS: [RgbColor; 20] = TAB20;

const TEXT_COLOR: RgbColor = RgbColor::new(0, 0, 0);
const EMPTY_PIE_COLOR: RgbColor = RgbColor::new(229, 229, 229);

/// Legend placement beside the pie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LegendPosition {
    Left,
    #[default]
    Right,
}

/// One slice of a pie chart.
#[derive(Debug, Clone, PartialEq)]
pub struct PieSlice {
    pub label: String,
    pub value: f64,
    /// Optional caller-supplied percentage; when `None` the renderer computes
    /// `100 * value / sum(values)` (or `0` when the total is zero).
    pub percentage: Option<f64>,
}

impl PieSlice {
    pub fn new(label: impl Into<String>, value: f64) -> Self {
        Self {
            label: label.into(),
            value,
            percentage: None,
        }
    }

    pub fn with_percentage(mut self, percentage: f64) -> Self {
        self.percentage = Some(percentage);
        self
    }
}

/// Specification of a deterministic pie chart.
///
/// Positive slices receive a minimum angular width (0.5 degrees) so tiny
/// values remain visible; zero slices contribute no wedge. When all values are
/// zero a neutral grey disc is drawn and percentage labels show `0` (or the
/// supplied percentages). Two pies are rendered side-by-side with
/// [`super::compose_horizontal`].
#[derive(Debug, Clone, PartialEq)]
pub struct PieSpec {
    pub options: ChartOptions,
    pub slices: Vec<PieSlice>,
    /// Optional colour palette cycled per slice. Empty uses
    /// [`DEFAULT_PIE_COLORS`].
    pub colors: Vec<RgbColor>,
    pub legend_position: LegendPosition,
    pub show_legend: bool,
    pub show_percentages: bool,
    /// Decimal places used in legend percentages (0..=6, default 2).
    pub percentage_decimals: u8,
    /// Start angle in degrees measured clockwise from 12 o'clock (default 0).
    pub start_angle_deg: f64,
}

impl PieSpec {
    pub fn new(options: ChartOptions, slices: Vec<PieSlice>) -> Self {
        Self {
            options,
            slices,
            colors: Vec::new(),
            legend_position: LegendPosition::Right,
            show_legend: true,
            show_percentages: true,
            percentage_decimals: 2,
            start_angle_deg: 0.0,
        }
    }

    pub fn with_colors(mut self, colors: Vec<RgbColor>) -> Self {
        self.colors = colors;
        self
    }

    pub fn with_legend_position(mut self, position: LegendPosition) -> Self {
        self.legend_position = position;
        self
    }

    pub fn with_legend(mut self, show: bool) -> Self {
        self.show_legend = show;
        self
    }

    pub fn with_percentages(mut self, show: bool) -> Self {
        self.show_percentages = show;
        self
    }

    pub fn with_percentage_decimals(mut self, decimals: u8) -> Self {
        self.percentage_decimals = decimals;
        self
    }

    pub fn with_start_angle_deg(mut self, degrees: f64) -> Self {
        self.start_angle_deg = degrees;
        self
    }
}

/// Renders a pie chart to a deterministic RGB image.
pub fn render_pie_rgb(spec: &PieSpec) -> Result<RgbImage, RenderError> {
    let dimensions = validate_pie(spec)?;
    let fonts = FontSizes::for_dimensions(dimensions);
    draw_image(dimensions, |surface| draw_pie(surface, spec, &fonts))
}

/// Renders a pie chart to deterministic PNG bytes.
pub fn render_pie_png(spec: &PieSpec) -> Result<Vec<u8>, RenderError> {
    render_pie_rgb(spec)?.encode_png()
}

fn validate_pie(spec: &PieSpec) -> Result<super::Dimensions, RenderError> {
    let dimensions = validate_chart_options(&spec.options)?;
    if spec.slices.is_empty() {
        return Err(RenderError::EmptyData);
    }
    if spec.slices.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: spec.slices.len(),
            max: MAX_CATEGORIES,
        });
    }
    if spec.percentage_decimals > 6 {
        return Err(RenderError::InvalidOption {
            field: "percentage_decimals",
            reason: "must be between 0 and 6".to_owned(),
        });
    }
    if !spec.start_angle_deg.is_finite() {
        return Err(RenderError::InvalidValue {
            context: "start_angle_deg".to_owned(),
            value: spec.start_angle_deg,
            reason: "angle must be finite",
        });
    }
    for slice in &spec.slices {
        validate_single_line("slice label", &slice.label)?;
        validate_value(&slice.label, slice.value)?;
        if slice.value < 0.0 {
            return Err(RenderError::InvalidValue {
                context: slice.label.clone(),
                value: slice.value,
                reason: "pie slice values must be non-negative",
            });
        }
        if let Some(percentage) = slice.percentage {
            validate_value(&slice.label, percentage)?;
            if percentage < 0.0 {
                return Err(RenderError::InvalidValue {
                    context: slice.label.clone(),
                    value: percentage,
                    reason: "pie percentages must be non-negative",
                });
            }
        }
    }
    Ok(dimensions)
}

fn slice_colors(spec: &PieSpec) -> Vec<RgbColor> {
    (0..spec.slices.len())
        .map(|index| {
            if spec.colors.is_empty() {
                DEFAULT_PIE_COLORS[index % DEFAULT_PIE_COLORS.len()]
            } else {
                spec.colors[index % spec.colors.len()]
            }
        })
        .collect()
}

fn legend_labels(spec: &PieSpec) -> Vec<String> {
    let total: f64 = spec.slices.iter().map(|slice| slice.value).sum();
    let decimals = usize::from(spec.percentage_decimals);
    spec.slices
        .iter()
        .map(|slice| {
            let value = format_number(slice.value);
            if !spec.show_percentages {
                return format!("{} - {value}", slice.label);
            }
            let percentage = match slice.percentage {
                Some(supplied) => supplied,
                None => {
                    if total > 0.0 {
                        100.0 * slice.value / total
                    } else {
                        0.0
                    }
                }
            };
            let percentage = if percentage == 0.0 { 0.0 } else { percentage };
            format!("{} - {value} ({percentage:.decimals$} %)", slice.label)
        })
        .collect()
}

fn wedge_angles(values: &[f64]) -> Vec<f64> {
    let total: f64 = values.iter().sum();
    if total <= 0.0 {
        return vec![0.0; values.len()];
    }
    let positive = values.iter().filter(|value| **value > 0.0).count();
    if positive == 0 {
        return vec![0.0; values.len()];
    }
    if positive == 1 {
        return values
            .iter()
            .map(|value| if *value > 0.0 { TAU } else { 0.0 })
            .collect();
    }
    let min_angle = 0.5_f64.to_radians().min(TAU / (positive as f64 * 2.0));
    let reserved = min_angle * positive as f64;
    let remainder = (TAU - reserved).max(0.0);
    values
        .iter()
        .map(|value| {
            if *value > 0.0 {
                min_angle + remainder * (*value / total)
            } else {
                0.0
            }
        })
        .collect()
}

fn draw_pie(surface: &Surface<'_>, spec: &PieSpec, fonts: &FontSizes) -> Result<(), RenderError> {
    let width = surface.width();
    let height = surface.height();
    let margin = (f64::from(width.min(height)) * 0.03)
        .round()
        .clamp(12.0, 96.0) as u32;
    let small_gap = (f64::from(height) * 0.012).round().clamp(4.0, 32.0) as u32;
    let title_bottom = surface.draw_title_band(&spec.options, fonts, margin, small_gap)?;

    let colors = slice_colors(spec);
    let labels = legend_labels(spec);
    let legend_font = fonts.tick;
    let legend_row_height = (legend_font * 1.55).round().max(4.0) as u32;
    let swatch_size = (legend_font * 0.9).round().max(3.0) as u32;
    let swatch_gap = (legend_font * 0.35).round().max(2.0) as u32;
    let content_top = title_bottom.min(height.saturating_sub(1));
    let content_bottom = height.saturating_sub(margin).max(content_top);
    let available_legend_height = content_bottom.saturating_sub(content_top);

    let mut legend_entries: Vec<(Option<RgbColor>, String)> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| (Some(colors[index]), label.clone()))
        .collect();
    let max_rows = (available_legend_height / legend_row_height.max(1)).max(1) as usize;
    if legend_entries.len() > max_rows {
        let keep = max_rows.saturating_sub(1);
        let omitted = legend_entries.len() - keep;
        legend_entries.truncate(keep);
        legend_entries.push((None, format!("+{omitted} more")));
    }

    let max_legend_text_width = legend_entries
        .iter()
        .map(|(_, label)| surface.measure_text(label, legend_font, false))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(w, _)| w)
        .max()
        .unwrap_or(0);
    let legend_column_max = ((f64::from(width) * 0.48).round() as u32).max(32);
    let legend_column = if spec.show_legend {
        max_legend_text_width
            .saturating_add(swatch_size)
            .saturating_add(swatch_gap)
            .min(legend_column_max)
    } else {
        0
    };
    let gap = if spec.show_legend {
        small_gap.max(8)
    } else {
        0
    };

    let (pie_left, pie_right, legend_x) = match spec.legend_position {
        LegendPosition::Left => {
            let legend_x = margin;
            let pie_left = margin
                .saturating_add(legend_column)
                .saturating_add(gap)
                .min(width.saturating_sub(1));
            (pie_left, width.saturating_sub(margin), legend_x)
        }
        LegendPosition::Right => {
            let pie_right = width
                .saturating_sub(margin)
                .saturating_sub(legend_column)
                .saturating_sub(gap)
                .max(margin.saturating_add(1))
                .min(width);
            let legend_x = width.saturating_sub(margin).saturating_sub(legend_column);
            (margin, pie_right, legend_x)
        }
    };

    let pie_width = f64::from(pie_right.saturating_sub(pie_left));
    let pie_height = f64::from(content_bottom.saturating_sub(content_top));
    let radius = (pie_width.min(pie_height) * 0.44).floor();
    let center_x = (pie_left as f64 + pie_width / 2.0).round() as i32;
    let center_y = (content_top as f64 + pie_height / 2.0).round() as i32;

    if radius >= 1.0 {
        let total: f64 = spec.slices.iter().map(|slice| slice.value).sum();
        if total <= 0.0 {
            surface.circle_filled(center_x, center_y, radius as i32, EMPTY_PIE_COLOR)?;
        } else {
            let angles = wedge_angles(&spec.slices[..].iter().map(|s| s.value).collect::<Vec<_>>());
            let mut current = spec.start_angle_deg.to_radians();
            for (index, angle) in angles.iter().enumerate() {
                if *angle <= 0.0 {
                    continue;
                }
                let color = colors[index];
                if *angle >= TAU - 1e-9 {
                    surface.circle_filled(center_x, center_y, radius as i32, color)?;
                } else {
                    let segments = ((*angle / 3.0_f64.to_radians()).ceil() as usize).max(2);
                    let mut points = Vec::with_capacity(segments + 2);
                    points.push((center_x, center_y));
                    for step in 0..=segments {
                        let a = current + *angle * (step as f64 / segments as f64);
                        let x = center_x as f64 + radius * a.sin();
                        let y = center_y as f64 - radius * a.cos();
                        points.push((x.round() as i32, y.round() as i32));
                    }
                    surface.polygon(&points, color)?;
                }
                current += *angle;
            }
        }
    }

    if spec.show_legend {
        let total_height = legend_row_height.saturating_mul(legend_entries.len() as u32);
        let content_height = content_bottom.saturating_sub(content_top);
        let mut y = content_top + content_height.saturating_sub(total_height) / 2;
        let text_max_width = legend_column.saturating_sub(swatch_size + swatch_gap);
        for (color, label) in &legend_entries {
            let center_y = y + legend_row_height / 2;
            if let Some(color) = color {
                let swatch_y0 = center_y.saturating_sub(swatch_size / 2);
                surface.fill_rect(
                    legend_x as i32,
                    swatch_y0 as i32,
                    (legend_x + swatch_size) as i32,
                    (swatch_y0 + swatch_size) as i32,
                    *color,
                )?;
            }
            let fitted = surface.fit_text(label, text_max_width, legend_font, false)?;
            if !fitted.is_empty() {
                surface.draw_text(
                    &fitted,
                    (legend_x + swatch_size + swatch_gap) as i32,
                    center_y as i32,
                    legend_font,
                    false,
                    TEXT_COLOR,
                    HPos::Left,
                    VPos::Center,
                )?;
            }
            y = y.saturating_add(legend_row_height);
        }
    }
    Ok(())
}
