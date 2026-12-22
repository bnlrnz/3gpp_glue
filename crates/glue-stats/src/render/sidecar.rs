//! Deterministic image sidecars built on `glue_core::sidecar::Sidecar`.
//!
//! Every rendered image is paired with a plain-text sidecar that shares the
//! image stem and uses the `.txt` extension (`foo.png` / `foo.gif` ->
//! `foo.txt`). The sidecar format is the shared deterministic format:
//!
//! ```text
//! # chart_class: spec
//! # kind: static_chart
//! # description: ...
//! # image_file: foo.png
//! # chart_type: bar
//! # title: ...
//! # <caller settings in order...>
//! # ---
//! category,value
//! 33.501,3
//! ```
//!
//! No timestamps, host names or random identifiers are ever emitted. Header
//! order is fixed: `chart_class`, `kind`, `description`, `image_file`, then
//! the chart settings in insertion order, followed by the CSV header row and
//! data rows.

use std::path::{Path, PathBuf};

use glue_core::sidecar::Sidecar;

use super::animation::{format_delay_label, validate_animation, AnimationFrame, AnimationOptions};
use super::chart::{validate_chart_spec, ChartSpec};
use super::{format_number, RenderError};

/// Sidecar `kind` value for static charts.
pub const STATIC_CHART_KIND: &str = "static_chart";

/// Sidecar `kind` value for animated timelines.
pub const ANIMATION_TIMELINE_KIND: &str = "animation_timeline";

/// Sidecar `data_format` value for animated frames (long format).
pub const ANIMATION_DATA_FORMAT: &str =
    "long (frame, meeting, series, category, value); zero-filled for categories absent from a frame";

/// Returns the sidecar path for an image path: same directory and stem, `.txt`.
pub fn chart_sidecar_path(image_path: impl AsRef<Path>) -> PathBuf {
    image_path.as_ref().with_extension("txt")
}

/// Formats a numeric value for sidecar CSV cells.
///
/// Matches rendered value labels: integral numbers omit a decimal suffix and
/// other finite values use at most three decimals with trailing zeros trimmed.
pub fn format_sidecar_number(value: f64) -> String {
    format_number(value)
}

/// Deterministic sidecar description plus CSV table for a rendered image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartSidecar {
    pub chart_class: String,
    pub kind: String,
    pub description: String,
    pub settings: Vec<(String, String)>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl ChartSidecar {
    /// Creates an empty sidecar description.
    pub fn new(
        chart_class: impl Into<String>,
        kind: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            chart_class: chart_class.into(),
            kind: kind.into(),
            description: description.into(),
            settings: Vec::new(),
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    /// Builds the sidecar for a static bar chart.
    ///
    /// Metadata keys emitted automatically are `chart_class`, `kind`,
    /// `description`, `image_file`, `chart_type` (`bar`) and `title` (from the
    /// spec). Caller settings are appended in order and must not repeat
    /// reserved keys.
    pub fn static_bar<I, K, V>(
        spec: &ChartSpec,
        chart_class: impl Into<String>,
        description: impl Into<String>,
        columns: [impl Into<String>; 2],
        settings: I,
    ) -> Result<Self, RenderError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        validate_chart_spec(spec)?;
        let mut sidecar = Self::new(chart_class, STATIC_CHART_KIND, description);
        sidecar.push_setting("chart_type", "bar")?;
        sidecar.push_setting("title", spec.title.clone())?;
        for (key, value) in settings {
            sidecar.push_setting(key, value)?;
        }
        sidecar.set_columns(columns)?;
        for (category, value) in &spec.categories {
            sidecar.push_row([category.clone(), format_number(*value)])?;
        }
        Ok(sidecar)
    }

    /// Builds the sidecar for an animated bar chart.
    ///
    /// Metadata order is `chart_class`, `kind`, `description`, `image_file`,
    /// then named settings: `chart_type`, `title`, caller settings, timing and
    /// frame settings, `meetings`/`series_name`, and `data_format`. CSV rows
    /// use columns `frame,meeting,series,category,value` with 1-based frame
    /// numbers and all categories of the union order (absent values are `0`).
    pub fn animation_bar<I, K, V>(
        frames: &[AnimationFrame],
        options: &AnimationOptions,
        chart_class: impl Into<String>,
        description: impl Into<String>,
        settings: I,
    ) -> Result<Self, RenderError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let validated = validate_animation(frames, options)?;
        let mut sidecar = Self::new(chart_class, ANIMATION_TIMELINE_KIND, description);
        sidecar.push_setting("chart_type", "bar")?;
        sidecar.push_setting("title", options.title.clone())?;
        for (key, value) in settings {
            sidecar.push_setting(key, value)?;
        }
        sidecar.push_setting(
            "frame_duration_s",
            format_delay_label(options.frame_duration_ms),
        )?;
        sidecar.push_setting("hold_first_s", format_delay_label(options.hold_first_ms))?;
        sidecar.push_setting("hold_last_s", format_delay_label(options.hold_last_ms))?;
        sidecar.push_setting(
            "loop",
            if options.loop_forever {
                "true"
            } else {
                "false"
            },
        )?;
        sidecar.push_setting("frames_count", frames.len().to_string())?;
        sidecar.push_setting("meetings_count", frames.len().to_string())?;
        let labels: Vec<&str> = frames.iter().map(|frame| frame.label.as_str()).collect();
        sidecar.push_setting("meetings_first", labels.first().copied().unwrap_or(""))?;
        sidecar.push_setting("meetings_last", labels.last().copied().unwrap_or(""))?;
        sidecar.push_setting("meetings", labels.join("; "))?;
        sidecar.push_setting("series_name", options.series_name.clone())?;
        sidecar.push_setting("data_format", ANIMATION_DATA_FORMAT)?;

        sidecar.set_columns(["frame", "meeting", "series", "category", "value"])?;
        for (frame_idx, frame) in frames.iter().enumerate() {
            for (category_idx, category) in validated.categories.iter().enumerate() {
                sidecar.push_row([
                    (frame_idx + 1).to_string(),
                    frame.label.clone(),
                    options.series_name.clone(),
                    category.clone(),
                    format_number(validated.values[frame_idx][category_idx]),
                ])?;
            }
        }
        Ok(sidecar)
    }

    /// Appends a setting in order, rejecting duplicates and invalid keys/values.
    pub fn push_setting(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), RenderError> {
        let key = key.into();
        let value = value.into();
        if self.settings.iter().any(|(existing, _)| existing == &key) {
            return Err(RenderError::DuplicateSetting(key));
        }
        let mut probe = Sidecar::new();
        probe.push_metadata(key.clone(), value.clone())?;
        self.settings.push((key, value));
        Ok(())
    }

    /// Sets the CSV header row.
    pub fn set_columns<I, S>(&mut self, columns: I) -> Result<(), RenderError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let columns: Vec<String> = columns.into_iter().map(Into::into).collect();
        if columns.is_empty() {
            return Err(RenderError::RowWidthMismatch {
                expected: 1,
                got: 0,
            });
        }
        self.columns = columns;
        Ok(())
    }

    /// Appends a CSV data row; its width must match the header columns.
    pub fn push_row<I, S>(&mut self, row: I) -> Result<(), RenderError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let row: Vec<String> = row.into_iter().map(Into::into).collect();
        if !self.columns.is_empty() && row.len() != self.columns.len() {
            return Err(RenderError::RowWidthMismatch {
                expected: self.columns.len(),
                got: row.len(),
            });
        }
        self.rows.push(row);
        Ok(())
    }

    /// Builds the deterministic `Sidecar` for an image path.
    ///
    /// The `image_file` metadata entry is the image file name only.
    pub fn to_sidecar(&self, image_path: &Path) -> Result<Sidecar, RenderError> {
        let file_name = image_path
            .file_name()
            .ok_or_else(|| RenderError::MissingImageFileName(image_path.display().to_string()))?
            .to_string_lossy()
            .into_owned();
        let mut sidecar = Sidecar::new();
        sidecar.push_metadata("chart_class", self.chart_class.clone())?;
        sidecar.push_metadata("kind", self.kind.clone())?;
        sidecar.push_metadata("description", self.description.clone())?;
        sidecar.push_metadata("image_file", file_name)?;
        for (key, value) in &self.settings {
            sidecar.push_metadata(key.clone(), value.clone())?;
        }
        if !self.columns.is_empty() {
            sidecar.push_row(self.columns.iter().cloned())?;
        }
        for row in &self.rows {
            sidecar.push_row(row.iter().cloned())?;
        }
        Ok(sidecar)
    }

    /// Renders the full sidecar text (`Display` of the underlying sidecar).
    pub fn render_text(&self, image_path: &Path) -> Result<String, RenderError> {
        Ok(self.to_sidecar(image_path)?.to_string())
    }

    /// Writes the image atomically (creating parent directories) and writes
    /// the same-stem `.txt` sidecar atomically via `Sidecar::write_to`.
    ///
    /// Returns the sidecar path.
    pub fn write_image_and_sidecar(
        &self,
        image_path: &Path,
        image_bytes: &[u8],
    ) -> Result<PathBuf, RenderError> {
        let sidecar = self.to_sidecar(image_path)?;
        glue_core::fs::atomic_write_create_parents(image_path, image_bytes)?;
        let sidecar_path = chart_sidecar_path(image_path);
        sidecar.write_to(&sidecar_path)?;
        Ok(sidecar_path)
    }
}
