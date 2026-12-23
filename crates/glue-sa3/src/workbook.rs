//! SA3 meeting-index workbook dialect, row loading and legacy `Spec` repair
//! (S5-03).
//!
//! [`glue_3gpp::workbook`] reads raw worksheet cells without any domain rules;
//! this module applies the SA3 meeting-index dialect to the first worksheet of
//! an `.xlsx` workbook. The legacy Python manager reads the workbook with
//! `pandas.read_excel(local_filename)` (first sheet) and looks up columns by
//! their exact names.
//!
//! ## Header matching
//!
//! - Columns are matched exactly and case-sensitively, without trimming or
//!   alias resolution, matching legacy pandas column lookups. The first
//!   duplicate header wins. Unknown/extra columns are retained verbatim in
//!   [`Sa3IndexWorkbook::headers`] and ignored for typed row fields.
//! - Required columns are `TDoc`, `Title` and `Spec`: a workbook with a header
//!   row missing one of them returns
//!   [`WorkbookIndexError::MissingRequiredColumn`]. All other legacy columns
//!   (`Agenda item`, `Source`, `Type`, `Agenda item description`, `Release`,
//!   `Current Version`, `Related WIs`, `TDoc Status`, `Comment`, `Status`) are
//!   optional; missing or blank cells become empty strings. `Current Version`,
//!   `Comment` and `Status` are absent from real SA3 exports; `Comment` and
//!   `Status` are table-only presentation columns in legacy tables.
//! - An empty worksheet (no non-empty rows) loads as an empty
//!   [`Sa3IndexWorkbook`] with no headers and no rows. A header-only worksheet
//!   with the required columns loads with headers and zero rows.
//!
//! ## Cell conversion
//!
//! Cell values are converted deterministically through the shared
//! [`glue_3gpp::workbook::CellValue`] display rules:
//!
//! - blank/missing cells and literal empty text become `""`;
//! - text, date/time, duration and error cells keep their string verbatim
//!   (including surrounding whitespace and literal `"nan"`/`"None"` text, which
//!   the shared reader deliberately keeps distinct from blank cells);
//! - numbers use shortest `f64` formatting (`7` not `7.0`, `6.1`, `33.328`;
//!   zero renders as `"0"`);
//! - booleans render as lowercase `"true"`/`"false"`.
//!
//! ## Legacy `Spec` repair
//!
//! Legacy `_load_index_file` scans the regex
//! `((TR)?|(TS)?)( )?\d{2}\.\d{3}` in `Title` when `Spec` is a pandas float
//! (blank/missing or numeric) and replaces `Spec` with regex `group(0)` when it
//! matches. This module applies the same rule to blank rows (`Empty`/empty
//! text) and numeric `Spec` cells; explicit text `Spec` cells are never
//! overwritten. If there is no match, a numeric `Spec` keeps its stringified
//! original value and a blank `Spec` stays `""`. Missing or non-text `Title`
//! cells are converted to their string form first, so a missing title simply
//! produces no match instead of the legacy Python `TypeError`.
//!
//! The regex is kept verbatim, including the legacy alternation quirk
//! `((TR)?|(TS)?)`: a match may include one leading space before the two
//! digits (for example `see 33.328` yields `" 33.328"`), and `TS33.328` still
//! matches without a space. The match is stored verbatim as `group(0)`, without
//! trimming.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use glue_3gpp::workbook::{CellValue, Row, Sheet, Workbook, WorkbookError, WorkbookLimits};
use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::{Sa3Error, Sa3Tdoc};

/// All legacy SA3 index/table columns in legacy order.
pub const LEGACY_COLUMNS: &[&str] = &[
    "TDoc",
    "Agenda item",
    "Spec",
    "Title",
    "Source",
    "Type",
    "Agenda item description",
    "Release",
    "Current Version",
    "Related WIs",
    "TDoc Status",
    "Comment",
    "Status",
];

/// Columns required to load an SA3 index workbook with a header row.
pub const REQUIRED_COLUMNS: &[&str] = &["TDoc", "Title", "Spec"];

/// Optional legacy columns; missing columns/cells become empty strings.
pub const OPTIONAL_COLUMNS: &[&str] = &[
    "Agenda item",
    "Source",
    "Type",
    "Agenda item description",
    "Release",
    "Current Version",
    "Related WIs",
    "TDoc Status",
    "Comment",
    "Status",
];

/// Excel's maximum worksheet row count, used as the default row limit for SA3
/// index workbooks. Real TDoc exports carry a trailing styled empty row at
/// Excel row 1,048,550; the shared reader checks its row limit before
/// discarding empty rows, so the default 100,000-row reader limit would reject
/// real SA3 workbooks.
pub const SA3_MAX_ROWS: usize = 1_048_576;

/// Default workbook limits for SA3 index workbooks.
pub fn default_index_limits() -> WorkbookLimits {
    WorkbookLimits {
        max_rows: SA3_MAX_ROWS,
        ..WorkbookLimits::default()
    }
}

/// Exact legacy regex used to recover a missing/numeric `Spec` from `Title`.
pub const SPEC_REPAIR_PATTERN: &str = r"((TR)?|(TS)?)( )?\d{2}\.\d{3}";

static SPEC_REPAIR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SPEC_REPAIR_PATTERN).expect("SA3 Spec repair regex is valid"));

/// Typed errors from loading an SA3 index workbook.
#[derive(Debug, Error)]
pub enum WorkbookIndexError {
    /// Filesystem read failed (including a missing path).
    #[error("failed to read SA3 index workbook {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// The shared workbook reader rejected the container or worksheet.
    #[error(transparent)]
    Workbook(#[from] WorkbookError),

    /// An SA3-domain error (kept for callers that wrap SA3 operations).
    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    /// A required legacy column was missing from the header row.
    #[error(
        "SA3 index workbook {workbook:?} sheet {sheet:?} is missing required column {column:?}"
    )]
    MissingRequiredColumn {
        workbook: String,
        sheet: String,
        column: String,
    },
}

impl WorkbookIndexError {
    fn missing_column(workbook: &str, sheet: &str, column: &str) -> Self {
        Self::MissingRequiredColumn {
            workbook: workbook.to_owned(),
            sheet: sheet.to_owned(),
            column: column.to_owned(),
        }
    }
}

/// Loaded SA3 meeting-index workbook: source metadata, raw headers and typed
/// TDoc rows in worksheet order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3IndexWorkbook {
    /// Workbook path or caller-supplied label used in errors and metadata.
    pub source: String,
    /// Name of the first worksheet that was loaded.
    pub sheet_name: String,
    /// Header labels verbatim, including unknown/extra columns.
    pub headers: Vec<String>,
    /// Typed rows in worksheet order (header row excluded).
    pub rows: Vec<Sa3Tdoc>,
}

/// Alternate name for [`Sa3IndexWorkbook`].
pub type LoadedWorkbook = Sa3IndexWorkbook;

impl Sa3IndexWorkbook {
    /// Load the first worksheet of an `.xlsx` path with default limits.
    pub fn load_path(path: impl AsRef<Path>) -> Result<Self, WorkbookIndexError> {
        Self::load_path_with_limits(path, default_index_limits())
    }

    /// Load the first worksheet of an `.xlsx` path with explicit limits.
    pub fn load_path_with_limits(
        path: impl AsRef<Path>,
        limits: WorkbookLimits,
    ) -> Result<Self, WorkbookIndexError> {
        let path = path.as_ref();
        let source = path.display().to_string();
        let mut workbook = Workbook::open_with_limits(path, limits).map_err(map_workbook_error)?;
        let sheet = workbook.first_sheet().map_err(map_workbook_error)?;
        Self::from_sheet(&sheet, source)
    }

    /// Load the first worksheet from in-memory `.xlsx` bytes with default
    /// limits. `name` labels the workbook in metadata and errors.
    pub fn load_bytes(
        bytes: impl AsRef<[u8]>,
        name: impl Into<String>,
    ) -> Result<Self, WorkbookIndexError> {
        Self::load_bytes_with_limits(bytes, name, default_index_limits())
    }

    /// Load the first worksheet from in-memory `.xlsx` bytes with explicit
    /// limits.
    pub fn load_bytes_with_limits(
        bytes: impl AsRef<[u8]>,
        name: impl Into<String>,
        limits: WorkbookLimits,
    ) -> Result<Self, WorkbookIndexError> {
        let name = name.into();
        let mut workbook = Workbook::from_bytes_with_limits(bytes, name.clone(), limits)
            .map_err(map_workbook_error)?;
        let sheet = workbook.first_sheet().map_err(map_workbook_error)?;
        Self::from_sheet(&sheet, name)
    }

    /// Apply the SA3 index dialect to an already-read worksheet.
    ///
    /// Empty sheets load as empty workbooks. Otherwise the header row is
    /// validated for [`REQUIRED_COLUMNS`] before rows are converted.
    pub fn from_sheet(
        sheet: &Sheet,
        source: impl Into<String>,
    ) -> Result<Self, WorkbookIndexError> {
        let source = source.into();
        let sheet_name = sheet.name().to_owned();
        if sheet.is_empty() {
            return Ok(Self {
                source,
                sheet_name,
                headers: Vec::new(),
                rows: Vec::new(),
            });
        }

        let headers = sheet.headers().to_vec();
        let columns = LegacyColumns::resolve(&headers, &source, &sheet_name)?;
        let mut rows = Vec::with_capacity(sheet.len().saturating_sub(1));
        for row in sheet.data_rows() {
            rows.push(columns.read_row(row));
        }
        Ok(Self {
            source,
            sheet_name,
            headers,
            rows,
        })
    }

    /// Header labels verbatim, including unknown/extra columns.
    pub fn headers(&self) -> &[String] {
        &self.headers
    }

    /// Typed rows in worksheet order.
    pub fn rows(&self) -> &[Sa3Tdoc] {
        &self.rows
    }

    /// Number of data rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// True when there are no data rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Row by zero-based data-row position.
    pub fn row(&self, index: usize) -> Option<&Sa3Tdoc> {
        self.rows.get(index)
    }

    /// Exact, case-sensitive column index; the first duplicate header wins.
    pub fn column_index(&self, header: &str) -> Option<usize> {
        if header.is_empty() {
            return None;
        }
        self.headers.iter().position(|label| label == header)
    }

    /// True when an exact column header is present.
    pub fn has_column(&self, header: &str) -> bool {
        self.column_index(header).is_some()
    }
}

/// Load the first worksheet of an `.xlsx` path using the SA3 index dialect.
pub fn load_index_workbook(path: impl AsRef<Path>) -> Result<Sa3IndexWorkbook, WorkbookIndexError> {
    Sa3IndexWorkbook::load_path(path)
}

/// Load the first worksheet of an `.xlsx` path with explicit workbook limits.
pub fn load_index_workbook_with_limits(
    path: impl AsRef<Path>,
    limits: WorkbookLimits,
) -> Result<Sa3IndexWorkbook, WorkbookIndexError> {
    Sa3IndexWorkbook::load_path_with_limits(path, limits)
}

/// Load the first worksheet from in-memory `.xlsx` bytes.
pub fn load_index_workbook_bytes(
    bytes: impl AsRef<[u8]>,
    name: impl Into<String>,
) -> Result<Sa3IndexWorkbook, WorkbookIndexError> {
    Sa3IndexWorkbook::load_bytes(bytes, name)
}

/// Load the first worksheet from in-memory `.xlsx` bytes with explicit limits.
pub fn load_index_workbook_bytes_with_limits(
    bytes: impl AsRef<[u8]>,
    name: impl Into<String>,
    limits: WorkbookLimits,
) -> Result<Sa3IndexWorkbook, WorkbookIndexError> {
    Sa3IndexWorkbook::load_bytes_with_limits(bytes, name, limits)
}

/// Convert one raw worksheet cell using the deterministic SA3 display rules.
pub fn cell_to_string(value: &CellValue) -> String {
    value.display_string()
}

fn cell_text(row: &Row, column: usize) -> String {
    cell_to_string(row.cell(column))
}

fn optional_cell_text(row: &Row, column: Option<usize>) -> String {
    column.map_or_else(String::new, |column| cell_text(row, column))
}

fn needs_spec_repair(value: &CellValue) -> bool {
    match value {
        CellValue::Empty | CellValue::Number(_) => true,
        CellValue::Text(text) => text.is_empty(),
        _ => false,
    }
}

fn repaired_spec(value: &CellValue, title: &str) -> String {
    if needs_spec_repair(value) {
        if let Some(found) = SPEC_REPAIR_RE.find(title) {
            return found.as_str().to_owned();
        }
    }
    cell_to_string(value)
}

fn map_workbook_error(error: WorkbookError) -> WorkbookIndexError {
    match error {
        WorkbookError::NotFound { path } => WorkbookIndexError::Io {
            path: PathBuf::from(&path),
            source: io::Error::new(
                io::ErrorKind::NotFound,
                format!("workbook file not found: {path}"),
            ),
        },
        WorkbookError::Io { path, source } => WorkbookIndexError::Io {
            path: PathBuf::from(path),
            source,
        },
        other => WorkbookIndexError::Workbook(other),
    }
}

struct LegacyColumns {
    tdoc: usize,
    agenda_item: Option<usize>,
    spec: usize,
    title: usize,
    source: Option<usize>,
    doc_type: Option<usize>,
    agenda_description: Option<usize>,
    release: Option<usize>,
    current_version: Option<usize>,
    related_wis: Option<usize>,
    tdoc_status: Option<usize>,
    comment: Option<usize>,
    status: Option<usize>,
}

impl LegacyColumns {
    fn resolve(
        headers: &[String],
        workbook: &str,
        sheet: &str,
    ) -> Result<Self, WorkbookIndexError> {
        let required = |name: &str| {
            Self::find(headers, name)
                .ok_or_else(|| WorkbookIndexError::missing_column(workbook, sheet, name))
        };
        Ok(Self {
            tdoc: required("TDoc")?,
            agenda_item: Self::find(headers, "Agenda item"),
            spec: required("Spec")?,
            title: required("Title")?,
            source: Self::find(headers, "Source"),
            doc_type: Self::find(headers, "Type"),
            agenda_description: Self::find(headers, "Agenda item description"),
            release: Self::find(headers, "Release"),
            current_version: Self::find(headers, "Current Version"),
            related_wis: Self::find(headers, "Related WIs"),
            tdoc_status: Self::find(headers, "TDoc Status"),
            comment: Self::find(headers, "Comment"),
            status: Self::find(headers, "Status"),
        })
    }

    fn find(headers: &[String], name: &str) -> Option<usize> {
        headers.iter().position(|header| header == name)
    }

    fn read_row(&self, row: &Row) -> Sa3Tdoc {
        let title = cell_text(row, self.title);
        let spec = repaired_spec(row.cell(self.spec), &title);
        Sa3Tdoc {
            tdoc: cell_text(row, self.tdoc),
            agenda_item: optional_cell_text(row, self.agenda_item),
            spec,
            title,
            source: optional_cell_text(row, self.source),
            doc_type: optional_cell_text(row, self.doc_type),
            agenda_description: optional_cell_text(row, self.agenda_description),
            release: optional_cell_text(row, self.release),
            current_version: optional_cell_text(row, self.current_version),
            related_wis: optional_cell_text(row, self.related_wis),
            tdoc_status: optional_cell_text(row, self.tdoc_status),
            comment: optional_cell_text(row, self.comment),
            status: optional_cell_text(row, self.status),
        }
    }
}
