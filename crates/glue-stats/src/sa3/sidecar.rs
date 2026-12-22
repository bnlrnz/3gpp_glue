//! Deterministic Stats sidecar writer matching the legacy
//! `gppstats/descriptions.py::write_text_table` format.
//!
//! Metadata header lines are emitted in this fixed order:
//! `chart_class`, `kind` (only when supplied), `description`, `image_file`
//! (when an image path is supplied), then caller settings in insertion order.
//! Values are single-line: lists are joined with `"; "` and every newline is
//! collapsed to a space before trimming. The header ends with `# ---`, then
//! the CSV body (column header row followed by data rows). Lines use LF and
//! no timestamps, host names or random identifiers are emitted.
//!
//! The writer is reusable by all Stats chart classes (static, single-meeting
//! and later timeline/country charts). Images and their same-stem `.txt`
//! sidecars are written atomically through `glue_core::fs`.

use std::path::{Path, PathBuf};

use glue_core::fs::atomic_write_create_parents;
use glue_core::sidecar::{Sidecar, SEPARATOR};

use crate::render::chart_sidecar_path;
use crate::sa3::descriptions::DESCRIPTIONS;
use crate::sa3::StaticChartError;

/// Separator line between metadata headers and the CSV body.
pub const SIDECAR_SEPARATOR: &str = SEPARATOR;

/// Re-export the shared numeric sidecar formatter for callers that need to
/// build cell strings themselves (integral values omit decimals; other
/// finite values use at most three trimmed decimals).
pub use crate::render::format_sidecar_number;

/// A metadata setting value: plain text or a list joined with `"; "` when
/// written into the single-line sidecar header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarValue {
    /// Single text value (newlines are collapsed when emitted).
    Text(String),
    /// List value joined with `"; "` (then newlines collapsed) when emitted.
    List(Vec<String>),
}

impl SidecarValue {
    /// Plain text value.
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    /// List value.
    pub fn list<I, S>(items: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::List(items.into_iter().map(Into::into).collect())
    }

    /// Integer value formatted as a decimal string.
    pub fn integer(value: i64) -> Self {
        Self::Text(value.to_string())
    }

    /// Floating-point value formatted through [`format_sidecar_number`].
    pub fn number(value: f64) -> Self {
        Self::Text(format_sidecar_number(value))
    }

    /// Exact single-line header representation used by the legacy writer.
    pub fn header_value(&self) -> String {
        match self {
            Self::Text(value) => collapse_metadata_value(value),
            Self::List(items) => collapse_metadata_value(&items.join("; ")),
        }
    }
}

impl From<&str> for SidecarValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for SidecarValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&String> for SidecarValue {
    fn from(value: &String) -> Self {
        Self::Text(value.clone())
    }
}

impl From<i64> for SidecarValue {
    fn from(value: i64) -> Self {
        Self::integer(value)
    }
}

impl From<u32> for SidecarValue {
    fn from(value: u32) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<usize> for SidecarValue {
    fn from(value: usize) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<bool> for SidecarValue {
    fn from(value: bool) -> Self {
        // Python `str(True)` / `str(False)` in the legacy sidecar writer.
        Self::Text(if value { "True" } else { "False" }.to_owned())
    }
}

impl From<f64> for SidecarValue {
    fn from(value: f64) -> Self {
        Self::number(value)
    }
}

impl From<Vec<String>> for SidecarValue {
    fn from(value: Vec<String>) -> Self {
        Self::List(value)
    }
}

/// Collapse line breaks to single spaces and trim, matching legacy
/// `" ".join(str(value).splitlines()).strip()`.
pub fn collapse_metadata_value(value: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut saw_break = false;
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
                saw_break = true;
            }
            '\n' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => {
                lines.push(std::mem::take(&mut current));
                saw_break = true;
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() || !saw_break {
        lines.push(current);
    }
    lines.join(" ").trim().to_owned()
}

/// Exact deterministic sidecar table: metadata header, `# ---`, CSV body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsSidecar {
    /// Chart class key (`meetings`, `spec`, `single-wi`, ...).
    pub chart_class: String,
    /// Optional kind metadata (for example `static_chart`).
    pub kind: Option<String>,
    /// Optional description override; `None` resolves through
    /// [`DESCRIPTIONS`] and falls back to `""` for unknown classes.
    pub description_override: Option<String>,
    /// Settings in insertion order.
    pub settings: Vec<(String, SidecarValue)>,
    /// CSV header columns.
    pub columns: Vec<String>,
    /// CSV data rows (widths must match `columns`).
    pub rows: Vec<Vec<String>>,
}

impl StatsSidecar {
    /// Starts a sidecar for `chart_class`.
    pub fn new(chart_class: impl Into<String>) -> Self {
        Self {
            chart_class: chart_class.into(),
            kind: None,
            description_override: None,
            settings: Vec::new(),
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    /// Sets the `kind` metadata line.
    pub fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = Some(kind.into());
        self
    }

    /// Overrides the description looked up from [`DESCRIPTIONS`].
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description_override = Some(description.into());
        self
    }

    /// Appends a setting in insertion order.
    pub fn push_setting(
        &mut self,
        key: impl Into<String>,
        value: impl Into<SidecarValue>,
    ) -> Result<(), StaticChartError> {
        let key = key.into();
        let value = value.into();
        if self.settings.iter().any(|(existing, _)| existing == &key) {
            return Err(glue_core::sidecar::SidecarError::DuplicateKey(key).into());
        }
        self.settings.push((key, value));
        Ok(())
    }

    /// Sets the CSV header columns (must be non-empty).
    pub fn set_columns<I, S>(&mut self, columns: I) -> Result<(), StaticChartError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let columns: Vec<String> = columns.into_iter().map(Into::into).collect();
        if columns.is_empty() {
            return Err(StaticChartError::MissingColumns);
        }
        if self.rows.iter().any(|row| row.len() != columns.len()) {
            return Err(StaticChartError::RowWidthMismatch {
                expected: columns.len(),
                got: self.rows.first().map(Vec::len).unwrap_or(0),
            });
        }
        self.columns = columns;
        Ok(())
    }

    /// Appends one CSV data row, enforcing the current column width.
    pub fn push_row<I, S>(&mut self, row: I) -> Result<(), StaticChartError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let row: Vec<String> = row.into_iter().map(Into::into).collect();
        if self.columns.is_empty() {
            return Err(StaticChartError::MissingColumns);
        }
        if row.len() != self.columns.len() {
            return Err(StaticChartError::RowWidthMismatch {
                expected: self.columns.len(),
                got: row.len(),
            });
        }
        self.rows.push(row);
        Ok(())
    }

    /// Resolved description: override (when non-empty), else [`DESCRIPTIONS`]
    /// lookup, else `""`.
    pub fn resolved_description(&self) -> &str {
        if let Some(description) = &self.description_override {
            if !description.is_empty() {
                return description;
            }
        }
        DESCRIPTIONS
            .iter()
            .find(|(key, _)| *key == self.chart_class)
            .map(|(_, description)| *description)
            .unwrap_or("")
    }

    /// Builds the `glue_core::sidecar::Sidecar` for an optional image path.
    ///
    /// `image_file` metadata is emitted only when `image_path` is `Some` and
    /// contains the image file name, never the directory.
    pub fn to_sidecar(&self, image_path: Option<&Path>) -> Result<Sidecar, StaticChartError> {
        let mut sidecar = Sidecar::new();
        sidecar.push_metadata("chart_class", self.chart_class.clone())?;
        if let Some(kind) = &self.kind {
            sidecar.push_metadata("kind", kind.clone())?;
        }
        sidecar.push_metadata(
            "description",
            collapse_metadata_value(self.resolved_description()),
        )?;
        if let Some(path) = image_path {
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| {
                    StaticChartError::MissingImageFileName(path.display().to_string())
                })?;
            sidecar.push_metadata("image_file", file_name)?;
        }
        for (key, value) in &self.settings {
            sidecar.push_metadata(key.clone(), value.header_value())?;
        }
        if !self.columns.is_empty() {
            sidecar.push_row(self.columns.iter().cloned())?;
        }
        for row in &self.rows {
            sidecar.push_row(row.iter().cloned())?;
        }
        Ok(sidecar)
    }

    /// Renders the full sidecar text for an image path.
    pub fn render_text(&self, image_path: &Path) -> Result<String, StaticChartError> {
        Ok(self.to_sidecar(Some(image_path))?.to_string())
    }

    /// Writes only the sidecar for `image_path` (same stem, `.txt`) atomically,
    /// creating parent directories.
    pub fn write_sidecar_for_image(&self, image_path: &Path) -> Result<PathBuf, StaticChartError> {
        let text = self.render_text(image_path)?;
        let sidecar_path = chart_sidecar_path(image_path);
        atomic_write_create_parents(&sidecar_path, text.as_bytes())?;
        Ok(sidecar_path)
    }

    /// Writes the image and its same-stem `.txt` sidecar atomically (creating
    /// parent directories). The sidecar is validated before the image write.
    ///
    /// Returns the sidecar path.
    pub fn write_image_and_sidecar(
        &self,
        image_path: &Path,
        image_bytes: &[u8],
    ) -> Result<PathBuf, StaticChartError> {
        let text = self.render_text(image_path)?;
        atomic_write_create_parents(image_path, image_bytes)?;
        let sidecar_path = chart_sidecar_path(image_path);
        atomic_write_create_parents(&sidecar_path, text.as_bytes())?;
        Ok(sidecar_path)
    }
}
