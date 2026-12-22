//! Deterministic animated bar-chart GIF rendering.
//!
//! Frames are rendered with the same plotters/DejaVu pipeline as static charts
//! into an in-memory RGB buffer, then quantised to a deterministic global
//! 256-colour palette (median cut over a 5-bit RGB histogram) and encoded with
//! the `gif` crate. No timestamps or random values are emitted.

use std::collections::{HashMap, HashSet};

use super::chart::{bar_y_range, render_bar_rgb, BarRender};
use super::{
    format_number, validate_single_line, validate_value, Dimensions, RenderError, RgbColor,
    MAX_CATEGORIES, OTHER_COLOR, TAB20,
};

/// Maximum number of animation frames accepted by the renderer.
pub const MAX_ANIMATION_FRAMES: usize = 600;

/// GIF delays are stored in centiseconds (`u16`).
pub const GIF_MAX_CENTISECOND_DELAY: u16 = u16::MAX;

/// One frame of a bar-chart animation.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationFrame {
    /// Frame label (normally the meeting label), shown in the caption.
    pub label: String,
    /// Category values for this frame, in first-seen order.
    pub values: Vec<(String, f64)>,
    /// Optional per-frame duration override in milliseconds.
    pub duration_ms: Option<u32>,
}

impl AnimationFrame {
    pub fn new(label: impl Into<String>, values: Vec<(String, f64)>) -> Self {
        Self {
            label: label.into(),
            values,
            duration_ms: None,
        }
    }

    pub fn with_duration_ms(mut self, duration_ms: u32) -> Self {
        self.duration_ms = Some(duration_ms);
        self
    }
}

/// Options controlling animated GIF rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationOptions {
    /// Chart title (single line); the frame label is appended to the caption.
    pub title: String,
    pub x_label: Option<String>,
    pub y_label: Option<String>,
    /// Output canvas size in pixels.
    pub dimensions: Dimensions,
    /// Default per-frame duration in milliseconds (used when a frame has no override).
    pub frame_duration_ms: u32,
    /// Extra hold time added to the first frame in milliseconds.
    pub hold_first_ms: u32,
    /// Extra hold time added to the last frame in milliseconds.
    pub hold_last_ms: u32,
    /// `true` writes a GIF that loops forever; `false` plays once.
    pub loop_forever: bool,
    /// Optional per-category colours (cycled). Empty uses the stable tab20 palette.
    pub colors: Vec<RgbColor>,
    /// Series name recorded in sidecar rows (legacy default `value`).
    pub series_name: String,
}

impl AnimationOptions {
    /// Creates options with legacy defaults: 1000ms frames, 3s last hold, loop on.
    pub fn new(title: impl Into<String>, dimensions: Dimensions) -> Self {
        Self {
            title: title.into(),
            x_label: None,
            y_label: None,
            dimensions,
            frame_duration_ms: 1000,
            hold_first_ms: 0,
            hold_last_ms: 3000,
            loop_forever: true,
            colors: Vec::new(),
            series_name: "value".to_owned(),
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

    pub fn with_frame_duration_ms(mut self, duration_ms: u32) -> Self {
        self.frame_duration_ms = duration_ms;
        self
    }

    pub fn with_hold_first_ms(mut self, hold_ms: u32) -> Self {
        self.hold_first_ms = hold_ms;
        self
    }

    pub fn with_hold_last_ms(mut self, hold_ms: u32) -> Self {
        self.hold_last_ms = hold_ms;
        self
    }

    pub fn with_loop(mut self, loop_forever: bool) -> Self {
        self.loop_forever = loop_forever;
        self
    }

    pub fn with_colors(mut self, colors: Vec<RgbColor>) -> Self {
        self.colors = colors;
        self
    }

    pub fn with_series_name(mut self, series_name: impl Into<String>) -> Self {
        self.series_name = series_name.into();
        self
    }
}

/// One frame of a rich SA3 timeline animation.
///
/// `secondary` enables the legacy overlay-positive style for this frame when
/// present: totals are drawn as grey 0.6-width background bars and positives
/// as yellow 0.3-width foreground bars. `caption` is caller-supplied progress
/// text (for example `1/6`); when present the second title line reads
/// `{label} · {caption}`, otherwise it reads `{label}`.
#[derive(Debug, Clone, PartialEq)]
pub struct RichFrame {
    /// Frame label (normally the meeting label), shown in the caption line.
    pub label: String,
    /// Primary/total category values in first-seen/base category order.
    pub values: Vec<(String, f64)>,
    /// Optional positive/foreground category values for overlay mode.
    pub secondary: Option<Vec<(String, f64)>>,
    /// Optional caption/progress text appended to the frame label.
    pub caption: Option<String>,
    /// Optional per-frame duration override in milliseconds.
    pub duration_ms: Option<u32>,
}

impl RichFrame {
    pub fn new(label: impl Into<String>, values: Vec<(String, f64)>) -> Self {
        Self {
            label: label.into(),
            values,
            secondary: None,
            caption: None,
            duration_ms: None,
        }
    }

    pub fn with_secondary(mut self, secondary: Vec<(String, f64)>) -> Self {
        self.secondary = Some(secondary);
        self
    }

    pub fn with_caption(mut self, caption: impl Into<String>) -> Self {
        self.caption = Some(caption.into());
        self
    }

    pub fn with_duration_ms(mut self, duration_ms: u32) -> Self {
        self.duration_ms = Some(duration_ms);
        self
    }
}

/// Y-axis scaling mode for rich animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnimationScale {
    /// One y-range across all frames, considering primary and secondary values.
    #[default]
    Fixed,
    /// Recompute the y-range for each frame from its own values (and secondary).
    Frame,
}

/// Options controlling rich animated GIF rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct RichAnimationOptions {
    /// Chart title (single line); the frame caption forms the second title line.
    pub title: String,
    pub x_label: Option<String>,
    pub y_label: Option<String>,
    /// Output canvas size in pixels.
    pub dimensions: Dimensions,
    /// Default per-frame duration in milliseconds (used when a frame has no override).
    pub frame_duration_ms: u32,
    /// Extra hold time added to the first frame in milliseconds.
    pub hold_first_ms: u32,
    /// Extra hold time added to the last frame in milliseconds.
    pub hold_last_ms: u32,
    /// `true` writes a GIF that loops forever; `false` plays once.
    pub loop_forever: bool,
    /// Per-category colours keyed to base first-seen union order (cycled).
    pub colors: Vec<RgbColor>,
    /// Draw value labels (`value` or `positive/total`); defaults to `true`.
    pub show_labels: bool,
    /// Draw the top-right `Total: ...` annotation; defaults to `true`.
    pub total_annotation: bool,
    /// Sort categories per frame by descending primary value (tie by name).
    pub sort_by_frame: bool,
    /// Global or per-frame y-axis scaling.
    pub scale: AnimationScale,
    /// Series name recorded in sidecar rows (legacy default `value`).
    pub series_name: String,
}

impl RichAnimationOptions {
    /// Creates options with legacy animation defaults.
    pub fn new(title: impl Into<String>, dimensions: Dimensions) -> Self {
        Self {
            title: title.into(),
            x_label: None,
            y_label: None,
            dimensions,
            frame_duration_ms: 1000,
            hold_first_ms: 0,
            hold_last_ms: 3000,
            loop_forever: true,
            colors: Vec::new(),
            show_labels: true,
            total_annotation: true,
            sort_by_frame: false,
            scale: AnimationScale::Fixed,
            series_name: "value".to_owned(),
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

    pub fn with_frame_duration_ms(mut self, duration_ms: u32) -> Self {
        self.frame_duration_ms = duration_ms;
        self
    }

    pub fn with_hold_first_ms(mut self, hold_ms: u32) -> Self {
        self.hold_first_ms = hold_ms;
        self
    }

    pub fn with_hold_last_ms(mut self, hold_ms: u32) -> Self {
        self.hold_last_ms = hold_ms;
        self
    }

    pub fn with_loop(mut self, loop_forever: bool) -> Self {
        self.loop_forever = loop_forever;
        self
    }

    pub fn with_colors(mut self, colors: Vec<RgbColor>) -> Self {
        self.colors = colors;
        self
    }

    pub fn with_show_labels(mut self, show_labels: bool) -> Self {
        self.show_labels = show_labels;
        self
    }

    pub fn with_total_annotation(mut self, total_annotation: bool) -> Self {
        self.total_annotation = total_annotation;
        self
    }

    pub fn with_sort_by_frame(mut self, sort_by_frame: bool) -> Self {
        self.sort_by_frame = sort_by_frame;
        self
    }

    pub fn with_scale(mut self, scale: AnimationScale) -> Self {
        self.scale = scale;
        self
    }

    pub fn with_series_name(mut self, series_name: impl Into<String>) -> Self {
        self.series_name = series_name.into();
        self
    }
}

pub(crate) struct ValidatedAnimation {
    pub categories: Vec<String>,
    pub values: Vec<Vec<f64>>,
    pub colors: Vec<RgbColor>,
    pub delay_cs: Vec<u16>,
    pub y_range: (f64, f64),
}

pub(crate) fn validate_animation(
    frames: &[AnimationFrame],
    options: &AnimationOptions,
) -> Result<ValidatedAnimation, RenderError> {
    options.dimensions.validate()?;
    validate_single_line("title", &options.title)?;
    validate_single_line("series_name", &options.series_name)?;
    if let Some(label) = &options.x_label {
        validate_single_line("x_label", label)?;
    }
    if let Some(label) = &options.y_label {
        validate_single_line("y_label", label)?;
    }
    if options.frame_duration_ms == 0 {
        return Err(RenderError::InvalidTiming {
            reason: "frame_duration_ms must be positive".to_owned(),
        });
    }
    if frames.is_empty() {
        return Err(RenderError::EmptyAnimation);
    }
    if frames.len() > MAX_ANIMATION_FRAMES {
        return Err(RenderError::TooManyFrames {
            count: frames.len(),
            max: MAX_ANIMATION_FRAMES,
        });
    }

    let mut categories: Vec<String> = Vec::new();
    let mut category_index: HashMap<String, usize> = HashMap::new();
    for frame in frames {
        validate_single_line("frame label", &frame.label)?;
        if frame.values.is_empty() {
            return Err(RenderError::EmptyFrame {
                frame: frame.label.clone(),
            });
        }
        if frame.values.len() > MAX_CATEGORIES {
            return Err(RenderError::TooManyCategories {
                count: frame.values.len(),
                max: MAX_CATEGORIES,
            });
        }
        let mut seen = HashSet::with_capacity(frame.values.len());
        for (category, value) in &frame.values {
            validate_single_line("category", category)?;
            validate_value(category, *value)?;
            if !seen.insert(category.as_str()) {
                return Err(RenderError::DuplicateCategory {
                    frame: frame.label.clone(),
                    category: category.clone(),
                });
            }
            if !category_index.contains_key(category) {
                let index = categories.len();
                category_index.insert(category.clone(), index);
                categories.push(category.clone());
            }
        }
    }
    if categories.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: categories.len(),
            max: MAX_CATEGORIES,
        });
    }

    let mut values = vec![vec![0.0_f64; categories.len()]; frames.len()];
    for (frame_idx, frame) in frames.iter().enumerate() {
        for (category, value) in &frame.values {
            let index = category_index[category];
            values[frame_idx][index] = *value;
        }
    }

    let colors: Vec<RgbColor> = if options.colors.is_empty() {
        categories
            .iter()
            .enumerate()
            .map(|(index, category)| {
                if category == "Other" {
                    OTHER_COLOR
                } else {
                    TAB20[index % TAB20.len()]
                }
            })
            .collect()
    } else {
        (0..categories.len())
            .map(|index| options.colors[index % options.colors.len()])
            .collect()
    };

    let mut delay_cs = Vec::with_capacity(frames.len());
    for (index, frame) in frames.iter().enumerate() {
        let base_ms = frame.duration_ms.unwrap_or(options.frame_duration_ms);
        delay_cs.push(compute_frame_delay(
            index,
            frames.len(),
            base_ms,
            options.hold_first_ms,
            options.hold_last_ms,
        )?);
    }

    let y_range = bar_y_range(values.iter().flat_map(|frame| frame.iter().copied()));

    Ok(ValidatedAnimation {
        categories,
        values,
        colors,
        delay_cs,
        y_range,
    })
}

fn compute_frame_delay(
    index: usize,
    frame_count: usize,
    base_ms: u32,
    hold_first_ms: u32,
    hold_last_ms: u32,
) -> Result<u16, RenderError> {
    if base_ms == 0 {
        return Err(RenderError::InvalidTiming {
            reason: format!("frame {index} duration must be positive"),
        });
    }
    let mut total_ms = u64::from(base_ms);
    if index == 0 {
        total_ms += u64::from(hold_first_ms);
    }
    if index + 1 == frame_count {
        total_ms += u64::from(hold_last_ms);
    }
    let centiseconds = total_ms.div_ceil(10);
    if centiseconds > u64::from(GIF_MAX_CENTISECOND_DELAY) {
        return Err(RenderError::InvalidTiming {
            reason: format!(
                "frame {index} delay {total_ms}ms exceeds the GIF limit of {}ms",
                u64::from(GIF_MAX_CENTISECOND_DELAY) * 10
            ),
        });
    }
    Ok(centiseconds as u16)
}

pub(crate) struct ValidatedRichAnimation {
    pub categories: Vec<String>,
    pub primary: Vec<Vec<f64>>,
    pub secondary: Vec<Option<Vec<f64>>>,
    pub colors: Vec<RgbColor>,
    pub delay_cs: Vec<u16>,
    pub fixed_range: (f64, f64),
    pub frame_ranges: Vec<(f64, f64)>,
}

pub(crate) fn validate_rich_animation(
    frames: &[RichFrame],
    options: &RichAnimationOptions,
) -> Result<ValidatedRichAnimation, RenderError> {
    options.dimensions.validate()?;
    validate_single_line("title", &options.title)?;
    validate_single_line("series_name", &options.series_name)?;
    if let Some(label) = &options.x_label {
        validate_single_line("x_label", label)?;
    }
    if let Some(label) = &options.y_label {
        validate_single_line("y_label", label)?;
    }
    if options.frame_duration_ms == 0 {
        return Err(RenderError::InvalidTiming {
            reason: "frame_duration_ms must be positive".to_owned(),
        });
    }
    if frames.is_empty() {
        return Err(RenderError::EmptyAnimation);
    }
    if frames.len() > MAX_ANIMATION_FRAMES {
        return Err(RenderError::TooManyFrames {
            count: frames.len(),
            max: MAX_ANIMATION_FRAMES,
        });
    }

    let mut categories: Vec<String> = Vec::new();
    let mut category_index: HashMap<String, usize> = HashMap::new();
    for frame in frames {
        validate_single_line("frame label", &frame.label)?;
        if let Some(caption) = &frame.caption {
            validate_single_line("caption", caption)?;
        }
        if frame.values.is_empty() {
            return Err(RenderError::EmptyFrame {
                frame: frame.label.clone(),
            });
        }
        if frame.values.len() > MAX_CATEGORIES {
            return Err(RenderError::TooManyCategories {
                count: frame.values.len(),
                max: MAX_CATEGORIES,
            });
        }
        let mut seen = HashSet::with_capacity(frame.values.len());
        for (category, value) in &frame.values {
            validate_single_line("category", category)?;
            validate_value(category, *value)?;
            if !seen.insert(category.as_str()) {
                return Err(RenderError::DuplicateCategory {
                    frame: frame.label.clone(),
                    category: category.clone(),
                });
            }
            if !category_index.contains_key(category) {
                let index = categories.len();
                category_index.insert(category.clone(), index);
                categories.push(category.clone());
            }
        }
        if let Some(secondary) = &frame.secondary {
            if secondary.is_empty() {
                return Err(RenderError::EmptyFrame {
                    frame: frame.label.clone(),
                });
            }
            if secondary.len() > MAX_CATEGORIES {
                return Err(RenderError::TooManyCategories {
                    count: secondary.len(),
                    max: MAX_CATEGORIES,
                });
            }
            let mut seen = HashSet::with_capacity(secondary.len());
            for (category, value) in secondary {
                validate_single_line("category", category)?;
                validate_value(category, *value)?;
                if !seen.insert(category.as_str()) {
                    return Err(RenderError::DuplicateCategory {
                        frame: frame.label.clone(),
                        category: category.clone(),
                    });
                }
                if !category_index.contains_key(category) {
                    let index = categories.len();
                    category_index.insert(category.clone(), index);
                    categories.push(category.clone());
                }
            }
        }
    }
    if categories.len() > MAX_CATEGORIES {
        return Err(RenderError::TooManyCategories {
            count: categories.len(),
            max: MAX_CATEGORIES,
        });
    }

    let mut primary = vec![vec![0.0_f64; categories.len()]; frames.len()];
    let mut secondary = vec![None; frames.len()];
    for (frame_idx, frame) in frames.iter().enumerate() {
        for (category, value) in &frame.values {
            let index = category_index[category];
            primary[frame_idx][index] = *value;
        }
        if let Some(frame_secondary) = &frame.secondary {
            let mut values = vec![0.0_f64; categories.len()];
            for (category, value) in frame_secondary {
                let index = category_index[category];
                values[index] = *value;
            }
            secondary[frame_idx] = Some(values);
        }
    }

    let colors: Vec<RgbColor> = if options.colors.is_empty() {
        categories
            .iter()
            .enumerate()
            .map(|(index, category)| {
                if category == "Other" {
                    OTHER_COLOR
                } else {
                    TAB20[index % TAB20.len()]
                }
            })
            .collect()
    } else {
        (0..categories.len())
            .map(|index| options.colors[index % options.colors.len()])
            .collect()
    };

    let mut delay_cs = Vec::with_capacity(frames.len());
    for (index, frame) in frames.iter().enumerate() {
        let base_ms = frame.duration_ms.unwrap_or(options.frame_duration_ms);
        delay_cs.push(compute_frame_delay(
            index,
            frames.len(),
            base_ms,
            options.hold_first_ms,
            options.hold_last_ms,
        )?);
    }

    let mut frame_ranges = Vec::with_capacity(frames.len());
    let mut all_values = Vec::with_capacity(categories.len() * frames.len() * 2);
    for frame_idx in 0..frames.len() {
        let mut frame_values = Vec::with_capacity(categories.len() * 2);
        frame_values.extend_from_slice(&primary[frame_idx]);
        if let Some(secondary_values) = &secondary[frame_idx] {
            frame_values.extend_from_slice(secondary_values);
        }
        frame_ranges.push(bar_y_range(frame_values.iter().copied()));
        all_values.extend_from_slice(&frame_values);
    }
    let fixed_range = bar_y_range(all_values.into_iter());

    Ok(ValidatedRichAnimation {
        categories,
        primary,
        secondary,
        colors,
        delay_cs,
        fixed_range,
        frame_ranges,
    })
}

/// Renders an animation of bar-chart frames to deterministic GIF bytes.
pub fn render_bar_gif(
    frames: &[AnimationFrame],
    options: &AnimationOptions,
) -> Result<Vec<u8>, RenderError> {
    let validated = validate_animation(frames, options)?;
    super::font::load_bundled_font()?;
    encode_gif_frames(
        frames.len(),
        options.dimensions,
        &validated.delay_cs,
        options.loop_forever,
        |frame_idx| render_animation_frame(frames, options, &validated, frame_idx),
    )
}

/// Renders a rich SA3 timeline animation to deterministic GIF bytes.
///
/// Supports per-frame category sorting, fixed or per-frame y scaling,
/// overlay-positive frames (when a frame has `secondary` values), optional
/// value labels/total annotation, and a two-line title with frame captions.
///
/// Y-range decisions: both `AnimationScale::Fixed` (all frames) and
/// `AnimationScale::Frame` (one frame) use the existing `bar_y_range` over both
/// primary and secondary values. For non-negative data this is exactly legacy
/// `max * 1.08`, or `1` when the maximum is zero. Negative values extend the
/// range below zero as in the existing static/animation bar renderer instead
/// of legacy `ylim(0, limit)` clipping, so negative bars remain visible.
/// Total annotations always sum the frame's primary values.
pub fn render_rich_bar_gif(
    frames: &[RichFrame],
    options: &RichAnimationOptions,
) -> Result<Vec<u8>, RenderError> {
    let validated = validate_rich_animation(frames, options)?;
    super::font::load_bundled_font()?;
    encode_gif_frames(
        frames.len(),
        options.dimensions,
        &validated.delay_cs,
        options.loop_forever,
        |frame_idx| render_rich_animation_frame(frames, options, &validated, frame_idx),
    )
}

/// Shared two-pass deterministic GIF encoder (histogram -> global palette ->
/// indexed frames). Reused by the legacy and rich animation renderers so the
/// palette, quantisation and loop/timing encoding are identical.
///
/// `pub(crate)` so other chart renderers can reuse the same deterministic GIF
/// pipeline with a frame-render closure.
pub(crate) fn encode_gif_frames<F>(
    frame_count: usize,
    dimensions: Dimensions,
    delay_cs: &[u16],
    loop_forever: bool,
    mut render_frame: F,
) -> Result<Vec<u8>, RenderError>
where
    F: FnMut(usize) -> Result<Vec<u8>, RenderError>,
{
    if delay_cs.len() != frame_count {
        return Err(RenderError::InvalidTiming {
            reason: "internal GIF delay count does not match frame count".to_owned(),
        });
    }
    let width = dimensions.width_px;
    let height = dimensions.height_px;

    // First pass: accumulate a 5-bit RGB histogram over all rendered frames.
    // Only the histogram is retained, keeping memory bounded to one RGB frame.
    let mut histogram = vec![HistBin::default(); 32 * 32 * 32];
    for frame_idx in 0..frame_count {
        let rgb = render_frame(frame_idx)?;
        accumulate_histogram(&rgb, &mut histogram);
    }
    let (palette, lookup) = build_palette_and_lookup(&histogram);
    if palette.is_empty() {
        return Err(RenderError::Drawing(
            "animation produced no pixels to quantise".to_owned(),
        ));
    }
    let mut palette_bytes = Vec::with_capacity(palette.len() * 3);
    for color in &palette {
        palette_bytes.extend_from_slice(&[color.r, color.g, color.b]);
    }

    // Second pass: render again and encode indexed frames with the global palette.
    let mut out = Vec::new();
    {
        let mut encoder = gif::Encoder::new(
            &mut out,
            u16::try_from(width).map_err(|_| RenderError::InvalidDimensions {
                width,
                height,
                reason: "width exceeds GIF limit",
            })?,
            u16::try_from(height).map_err(|_| RenderError::InvalidDimensions {
                width,
                height,
                reason: "height exceeds GIF limit",
            })?,
            &palette_bytes,
        )?;
        encoder.set_repeat(if loop_forever {
            gif::Repeat::Infinite
        } else {
            gif::Repeat::Finite(0)
        })?;
        for (frame_idx, &delay) in delay_cs.iter().enumerate() {
            let rgb = render_frame(frame_idx)?;
            let indexed = map_to_palette(&rgb, &lookup);
            let mut gif_frame =
                gif::Frame::from_indexed_pixels(width as u16, height as u16, indexed, None);
            gif_frame.delay = delay;
            gif_frame.dispose = gif::DisposalMethod::Keep;
            encoder.write_frame(&gif_frame)?;
        }
    }

    Ok(out)
}

fn render_animation_frame(
    frames: &[AnimationFrame],
    options: &AnimationOptions,
    validated: &ValidatedAnimation,
    frame_idx: usize,
) -> Result<Vec<u8>, RenderError> {
    let frame = &frames[frame_idx];
    let title = format!(
        "{} · {} ({}/{})",
        options.title,
        frame.label,
        frame_idx + 1,
        frames.len()
    );
    let values = &validated.values[frame_idx];
    let total = values.iter().sum();
    let render = BarRender {
        title: &title,
        subtitle: None,
        x_label: options.x_label.as_deref(),
        y_label: options.y_label.as_deref(),
        labels: &validated.categories,
        values,
        colors: &validated.colors,
        dimensions: options.dimensions,
        y_range: validated.y_range,
        total,
        overlay: None,
        show_labels: true,
        show_total: true,
        fit_title: false,
    };
    render_bar_rgb(&render)
}

fn ordered_frame_indices(categories: &[String], values: &[f64], sort_by_frame: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..categories.len()).collect();
    if sort_by_frame {
        order.sort_by(|&left, &right| {
            values[right]
                .partial_cmp(&values[left])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    categories[left]
                        .to_lowercase()
                        .cmp(&categories[right].to_lowercase())
                })
        });
    }
    order
}

fn render_rich_animation_frame(
    frames: &[RichFrame],
    options: &RichAnimationOptions,
    validated: &ValidatedRichAnimation,
    frame_idx: usize,
) -> Result<Vec<u8>, RenderError> {
    let frame = &frames[frame_idx];
    let primary_values = &validated.primary[frame_idx];
    let order = ordered_frame_indices(&validated.categories, primary_values, options.sort_by_frame);
    let labels: Vec<String> = order
        .iter()
        .map(|&index| validated.categories[index].clone())
        .collect();
    let values: Vec<f64> = order.iter().map(|&index| primary_values[index]).collect();
    let colors: Vec<RgbColor> = order.iter().map(|&index| validated.colors[index]).collect();
    let secondary_values: Option<Vec<f64>> = validated.secondary[frame_idx]
        .as_ref()
        .map(|secondary| order.iter().map(|&index| secondary[index]).collect());
    let overlay = secondary_values.as_deref();
    let y_range = match options.scale {
        AnimationScale::Fixed => validated.fixed_range,
        AnimationScale::Frame => validated.frame_ranges[frame_idx],
    };
    let subtitle = match &frame.caption {
        Some(caption) => format!("{} · {}", frame.label, caption),
        None => frame.label.clone(),
    };
    let total = values.iter().sum();
    let render = BarRender {
        title: &options.title,
        subtitle: Some(&subtitle),
        x_label: options.x_label.as_deref(),
        y_label: options.y_label.as_deref(),
        labels: &labels,
        values: &values,
        colors: &colors,
        dimensions: options.dimensions,
        y_range,
        total,
        overlay,
        show_labels: options.show_labels,
        show_total: options.total_annotation,
        fit_title: true,
    };
    render_bar_rgb(&render)
}

#[derive(Debug, Clone, Copy, Default)]
struct HistBin {
    count: u64,
    r_sum: u64,
    g_sum: u64,
    b_sum: u64,
}

fn bin_key(r: u8, g: u8, b: u8) -> usize {
    (usize::from(r >> 3) << 10) | (usize::from(g >> 3) << 5) | usize::from(b >> 3)
}

fn accumulate_histogram(rgb: &[u8], histogram: &mut [HistBin]) {
    for pixel in rgb.as_chunks::<3>().0 {
        let key = bin_key(pixel[0], pixel[1], pixel[2]);
        let bin = &mut histogram[key];
        bin.count += 1;
        bin.r_sum += u64::from(pixel[0]);
        bin.g_sum += u64::from(pixel[1]);
        bin.b_sum += u64::from(pixel[2]);
    }
}

#[derive(Debug, Clone)]
struct ColorEntry {
    key: usize,
    count: u64,
    r_sum: u64,
    g_sum: u64,
    b_sum: u64,
    r: u8,
    g: u8,
    b: u8,
}

impl ColorEntry {
    fn channel(&self, channel: usize) -> u8 {
        match channel {
            0 => self.r,
            1 => self.g,
            _ => self.b,
        }
    }
}

fn build_palette_and_lookup(histogram: &[HistBin]) -> (Vec<RgbColor>, Vec<u8>) {
    let mut entries = Vec::new();
    for (key, bin) in histogram.iter().enumerate() {
        if bin.count == 0 {
            continue;
        }
        let r = ((bin.r_sum + bin.count / 2) / bin.count).min(255) as u8;
        let g = ((bin.g_sum + bin.count / 2) / bin.count).min(255) as u8;
        let b = ((bin.b_sum + bin.count / 2) / bin.count).min(255) as u8;
        entries.push(ColorEntry {
            key,
            count: bin.count,
            r_sum: bin.r_sum,
            g_sum: bin.g_sum,
            b_sum: bin.b_sum,
            r,
            g,
            b,
        });
    }

    let palette = median_cut(entries, 256);
    let mut lookup = vec![0u8; 32 * 32 * 32];
    for (key, bin) in histogram.iter().enumerate() {
        if bin.count == 0 {
            continue;
        }
        let r = ((bin.r_sum + bin.count / 2) / bin.count).min(255) as i64;
        let g = ((bin.g_sum + bin.count / 2) / bin.count).min(255) as i64;
        let b = ((bin.b_sum + bin.count / 2) / bin.count).min(255) as i64;
        let mut best_index = 0usize;
        let mut best_distance = i64::MAX;
        for (index, color) in palette.iter().enumerate() {
            let dr = r - i64::from(color.r);
            let dg = g - i64::from(color.g);
            let db = b - i64::from(color.b);
            let distance = dr * dr + dg * dg + db * db;
            if distance < best_distance {
                best_distance = distance;
                best_index = index;
            }
        }
        lookup[key] = best_index as u8;
    }
    (palette, lookup)
}

fn median_cut(entries: Vec<ColorEntry>, max_colors: usize) -> Vec<RgbColor> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut boxes: Vec<Vec<ColorEntry>> = vec![entries];
    while boxes.len() < max_colors {
        let mut candidate: Option<(usize, usize, u8)> = None;
        for (index, color_box) in boxes.iter().enumerate() {
            if color_box.len() < 2 {
                continue;
            }
            let (channel, range) = widest_channel(color_box);
            if range == 0 {
                continue;
            }
            let better = match candidate {
                None => true,
                Some((_, best_channel, best_range)) => {
                    range > best_range || (range == best_range && channel < best_channel)
                }
            };
            if better {
                candidate = Some((index, channel, range));
            }
        }
        let Some((box_index, channel, _)) = candidate else {
            break;
        };
        let mut color_box = boxes.remove(box_index);
        color_box.sort_by(|a, b| {
            a.channel(channel)
                .cmp(&b.channel(channel))
                .then_with(|| a.r.cmp(&b.r))
                .then_with(|| a.g.cmp(&b.g))
                .then_with(|| a.b.cmp(&b.b))
                .then_with(|| a.key.cmp(&b.key))
        });
        let total_weight: u64 = color_box.iter().map(|entry| entry.count).sum();
        let half = total_weight / 2;
        let mut cumulative = 0u64;
        let mut split = 1usize;
        for (index, entry) in color_box.iter().enumerate() {
            cumulative += entry.count;
            if cumulative > half {
                split = index + 1;
                break;
            }
        }
        if split >= color_box.len() {
            split = color_box.len() - 1;
        }
        if split == 0 {
            split = 1;
        }
        let right = color_box.split_off(split);
        boxes.insert(box_index, right);
        boxes.insert(box_index, color_box);
    }

    boxes
        .into_iter()
        .map(|color_box| {
            let mut count = 0u64;
            let mut r_sum = 0u64;
            let mut g_sum = 0u64;
            let mut b_sum = 0u64;
            for entry in &color_box {
                count += entry.count;
                r_sum += entry.r_sum;
                g_sum += entry.g_sum;
                b_sum += entry.b_sum;
            }
            let r = ((r_sum + count / 2) / count).min(255) as u8;
            let g = ((g_sum + count / 2) / count).min(255) as u8;
            let b = ((b_sum + count / 2) / count).min(255) as u8;
            RgbColor::new(r, g, b)
        })
        .collect()
}

fn widest_channel(color_box: &[ColorEntry]) -> (usize, u8) {
    let mut min = [255u8; 3];
    let mut max = [0u8; 3];
    for entry in color_box {
        let values = [entry.r, entry.g, entry.b];
        for channel in 0..3 {
            min[channel] = min[channel].min(values[channel]);
            max[channel] = max[channel].max(values[channel]);
        }
    }
    let mut best_channel = 0usize;
    let mut best_range = 0u8;
    for channel in 0..3 {
        let range = max[channel] - min[channel];
        if range > best_range {
            best_range = range;
            best_channel = channel;
        }
    }
    (best_channel, best_range)
}

fn map_to_palette(rgb: &[u8], lookup: &[u8]) -> Vec<u8> {
    let mut indexed = Vec::with_capacity(rgb.len() / 3);
    for pixel in rgb.as_chunks::<3>().0 {
        let key = bin_key(pixel[0], pixel[1], pixel[2]);
        indexed.push(lookup[key]);
    }
    indexed
}

#[allow(dead_code)]
pub(crate) fn format_delay_label(delay_ms: u32) -> String {
    format_number(f64::from(delay_ms) / 1000.0)
}
