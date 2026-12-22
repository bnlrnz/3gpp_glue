//! Tolerant raw `.xlsx` workbook reader shared by Stats and SA3 (P4-01).
//!
//! This module intentionally knows nothing about TDoc numbers, column aliases
//! or 3GPP domain rules. It wraps `calamine` and exposes owned, typed rows and
//! cells so callers can apply their own dialect on top.
//!
//! Choices that callers can rely on:
//!
//! - Cells keep their raw kind: blank cells are [`CellValue::Empty`], strings
//!   (including literal `"nan"`/`"NaN"`/`"None"`) stay [`CellValue::Text`], and
//!   numbers, booleans, dates and spreadsheet errors have their own variants.
//! - Completely empty rows and trailing empty cells are omitted. A [`Row`]
//!   stores only non-empty cells as sorted `(column_index, value)` pairs and
//!   keeps its zero-based worksheet row index in [`Row::index`]. Missing cells
//!   read back as `None` from [`Row::get`] or as [`CellValue::Empty`] from
//!   [`Row::cell`].
//! - Formulas are not evaluated. Cached formula results are read by `calamine`
//!   and exposed like literal values; a formula cell without a cached value is
//!   empty.
//! - Excel date/time values are formatted as ISO 8601 timestamps
//!   (`YYYY-MM-DDTHH:MM:SS.mmm`) using `calamine`'s 1900/1904 conversion.
//!   Durations are formatted as ISO 8601 durations (`PT...H...M...S`).
//! - Sheet names are matched case-sensitively and exactly. Header lookup uses
//!   the first non-empty row verbatim (no trimming or alias resolution) and the
//!   first matching column wins.
//! - Limits protect callers from malformed or oversized workbooks. Defaults
//!   live in the `DEFAULT_MAX_*` constants and can be overridden with
//!   [`WorkbookLimits`] via [`Workbook::open_with_limits`] or
//!   [`Workbook::from_bytes_with_limits`].

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use calamine::{DataRef, ExcelDateTime, Reader, Xlsx, XlsxError};
use thiserror::Error;

/// Default maximum workbook file size (64 MiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum number of sheets in one workbook.
pub const DEFAULT_MAX_SHEETS: usize = 64;
/// Default maximum worksheet rows (one-based Excel rows `1..=100000`).
pub const DEFAULT_MAX_ROWS: usize = 100_000;
/// Default maximum worksheet columns (one-based Excel columns `A..=ALL`).
pub const DEFAULT_MAX_COLUMNS: usize = 1_024;
/// Default maximum length of one cell's string value in UTF-8 bytes.
pub const DEFAULT_MAX_CELL_TEXT_LEN: usize = 1_000_000;

/// Safety limits applied while opening and reading a workbook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkbookLimits {
    /// Maximum accepted `.xlsx` file size in bytes.
    pub max_file_bytes: u64,
    /// Maximum number of sheets in the workbook.
    pub max_sheets: usize,
    /// Maximum worksheet rows; a cell at zero-based row `r` requires `r < max_rows`.
    pub max_rows: usize,
    /// Maximum worksheet columns; a cell at zero-based column `c` requires `c < max_columns`.
    pub max_columns: usize,
    /// Maximum UTF-8 byte length of a string cell value.
    pub max_cell_text_len: usize,
}

impl Default for WorkbookLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_sheets: DEFAULT_MAX_SHEETS,
            max_rows: DEFAULT_MAX_ROWS,
            max_columns: DEFAULT_MAX_COLUMNS,
            max_cell_text_len: DEFAULT_MAX_CELL_TEXT_LEN,
        }
    }
}

/// Typed errors from opening or reading a workbook.
#[derive(Debug, Error)]
pub enum WorkbookError {
    /// The requested path does not exist.
    #[error("workbook file not found: {path}")]
    NotFound { path: String },

    /// The workbook file could not be read.
    #[error("cannot read workbook {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// The file is not a supported `.xlsx` workbook (for example password
    /// protected, or a sheet is not a worksheet).
    #[error("unsupported workbook {name}: {message}")]
    Unsupported { name: String, message: String },

    /// The workbook container or worksheet XML is malformed or unreadable.
    #[error("corrupt workbook {name}: {message}")]
    Corrupt { name: String, message: String },

    /// No sheet with the requested exact name exists.
    #[error("worksheet {sheet:?} not found in workbook {name}")]
    SheetNotFound { name: String, sheet: String },

    /// A sheet index is outside the workbook's sheet list.
    #[error("worksheet index {index} out of range in workbook {name} ({count} sheets)")]
    SheetIndexOutOfRange {
        name: String,
        index: usize,
        count: usize,
    },

    /// The workbook contains no sheets at all.
    #[error("workbook {name} contains no sheets")]
    NoSheets { name: String },

    /// A configured safety limit was exceeded.
    #[error("workbook {name} exceeds {what} limit ({actual} > {limit})")]
    LimitExceeded {
        name: String,
        what: &'static str,
        limit: u64,
        actual: u64,
    },
}

/// One raw cell value read from a worksheet.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// Blank/missing cell.
    Empty,
    /// Text cell, including literal `"nan"`, `"NaN"` or `"None"` strings.
    Text(String),
    /// Numeric cell (integers and floats are both represented as `f64`).
    Number(f64),
    /// Boolean cell.
    Bool(bool),
    /// Date/time cell formatted as ISO 8601 (`YYYY-MM-DDTHH:MM:SS.mmm`).
    DateTime(String),
    /// Duration cell formatted as an ISO 8601 duration (`PT...H...M...S`).
    Duration(String),
    /// Spreadsheet error cell such as `#DIV/0!` or `#N/A`.
    Error(String),
}

impl CellValue {
    /// True only for a genuinely blank cell (`Empty`). A literal empty string
    /// is still `Text("")`.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Convenience predicate for legacy pandas-style missing values: `Empty`
    /// and text that is empty/whitespace or equal (ASCII case-insensitively) to
    /// `"nan"` or `"none"`. Raw values are never rewritten by this check.
    pub fn is_missing(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Text(text) => {
                let trimmed = text.trim();
                trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("nan")
                    || trimmed.eq_ignore_ascii_case("none")
            }
            _ => false,
        }
    }

    /// Borrow the text of a text cell; other variants return `None`.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    /// Numeric view: numbers directly, and text cells parsed as a trimmed
    /// floating-point number. Other variants return `None`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            Self::Text(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        }
    }

    /// Lossy display text for callers that need a string regardless of the
    /// cell kind. `Empty` becomes `""`, booleans become `"true"`/`"false"`,
    /// and numbers use Rust's shortest `f64` formatting (`42.0` -> `"42"`).
    pub fn as_str_lossy(&self) -> Cow<'_, str> {
        match self {
            Self::Empty => Cow::Borrowed(""),
            Self::Text(text) | Self::DateTime(text) | Self::Duration(text) | Self::Error(text) => {
                Cow::Borrowed(text)
            }
            Self::Number(number) => {
                if *number == 0.0 {
                    Cow::Borrowed("0")
                } else {
                    Cow::Owned(number.to_string())
                }
            }
            Self::Bool(value) => Cow::Borrowed(if *value { "true" } else { "false" }),
        }
    }

    /// Owned version of [`CellValue::as_str_lossy`].
    pub fn display_string(&self) -> String {
        self.as_str_lossy().into_owned()
    }

    fn text_len(&self) -> Option<usize> {
        match self {
            Self::Text(text) | Self::DateTime(text) | Self::Duration(text) | Self::Error(text) => {
                Some(text.len())
            }
            _ => None,
        }
    }
}

static EMPTY_CELL: CellValue = CellValue::Empty;

/// One non-empty worksheet row.
///
/// `cells` holds sorted, zero-based column indices; completely empty rows are
/// not stored. The row index is the original zero-based worksheet row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    index: usize,
    cells: Vec<(usize, CellValue)>,
}

impl Row {
    /// Zero-based worksheet row index (`0` is Excel row 1).
    pub fn index(&self) -> usize {
        self.index
    }

    /// Sparse non-empty cells as sorted `(column_index, value)` pairs.
    pub fn cells(&self) -> &[(usize, CellValue)] {
        &self.cells
    }

    /// Number of stored non-empty cells in this row.
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// True when this row stores no cells.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Look up a cell by zero-based column index. Missing/blank cells return
    /// `None`; an explicit `Text("")` is returned as `Some`.
    pub fn get(&self, column: usize) -> Option<&CellValue> {
        self.cells
            .binary_search_by_key(&column, |(index, _)| *index)
            .ok()
            .map(|position| &self.cells[position].1)
    }

    /// Look up a cell by zero-based column index, returning [`CellValue::Empty`]
    /// when the cell is absent.
    pub fn cell(&self, column: usize) -> &CellValue {
        self.get(column).unwrap_or(&EMPTY_CELL)
    }

    /// Iterate stored non-empty cells with their zero-based column indices.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &CellValue)> + '_ {
        self.cells.iter().map(|(column, value)| (*column, value))
    }
}

/// One parsed worksheet.
///
/// Rows are the non-empty rows in ascending worksheet order; the first one is
/// used as the raw header row for header-based lookup. Empty sheets have no
/// rows and no headers.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    name: String,
    rows: Vec<Row>,
    headers: Vec<String>,
}

impl Sheet {
    /// Exact sheet name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Iterate non-empty rows in worksheet order.
    pub fn rows(&self) -> std::slice::Iter<'_, Row> {
        self.rows.iter()
    }

    /// Number of stored non-empty rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// True when the sheet has no non-empty rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Row by positional index in [`Sheet::rows`].
    pub fn row(&self, position: usize) -> Option<&Row> {
        self.rows.get(position)
    }

    /// Row by original zero-based worksheet row index.
    pub fn row_at_index(&self, worksheet_row_index: usize) -> Option<&Row> {
        self.rows
            .binary_search_by_key(&worksheet_row_index, Row::index)
            .ok()
            .map(|position| &self.rows[position])
    }

    /// Header labels derived from the first non-empty row, indexed by column.
    ///
    /// Values are kept verbatim; missing/blank header cells are empty strings.
    pub fn headers(&self) -> &[String] {
        &self.headers
    }

    /// The first non-empty row, if any.
    pub fn header_row(&self) -> Option<&Row> {
        self.rows.first()
    }

    /// Iterate rows after the first non-empty (header) row.
    pub fn data_rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().skip(1)
    }

    /// Exact, case-sensitive column index of a non-empty header label. The
    /// first duplicate match wins; empty header labels are not indexed.
    pub fn column_index(&self, header: &str) -> Option<usize> {
        if header.is_empty() {
            return None;
        }
        self.headers.iter().position(|label| label == header)
    }

    /// Look up a row's cell by header label. Returns `None` when the header is
    /// unknown or the cell is absent/blank.
    pub fn cell_by_header<'a>(&self, row: &'a Row, header: &str) -> Option<&'a CellValue> {
        let column = self.column_index(header)?;
        row.get(column)
    }
}

/// Owned, lazy raw `.xlsx` workbook.
///
/// Opening validates the container and reads sheet metadata. Individual sheets
/// are parsed on demand with [`Workbook::sheet`], [`Workbook::sheet_at`] or
/// [`Workbook::first_sheet`].
pub struct Workbook {
    name: String,
    xlsx: Xlsx<Cursor<Vec<u8>>>,
    sheet_names: Vec<String>,
    limits: WorkbookLimits,
}

impl fmt::Debug for Workbook {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Workbook")
            .field("name", &self.name)
            .field("sheet_names", &self.sheet_names)
            .field("limits", &self.limits)
            .finish()
    }
}

impl Workbook {
    /// Open a workbook from a filesystem path with default limits.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WorkbookError> {
        Self::open_with_limits(path, WorkbookLimits::default())
    }

    /// Open a workbook from a filesystem path with explicit limits.
    pub fn open_with_limits(
        path: impl AsRef<Path>,
        limits: WorkbookLimits,
    ) -> Result<Self, WorkbookError> {
        let path = path.as_ref();
        let name = path.display().to_string();
        let file = File::open(path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                WorkbookError::NotFound { path: name.clone() }
            } else {
                WorkbookError::Io {
                    path: name.clone(),
                    source,
                }
            }
        })?;
        let metadata = file.metadata().map_err(|source| WorkbookError::Io {
            path: name.clone(),
            source,
        })?;
        if metadata.len() > limits.max_file_bytes {
            return Err(WorkbookError::LimitExceeded {
                name,
                what: "file bytes",
                limit: limits.max_file_bytes,
                actual: metadata.len(),
            });
        }
        let mut bytes = Vec::new();
        let mut reader = file.take(limits.max_file_bytes.saturating_add(1));
        reader
            .read_to_end(&mut bytes)
            .map_err(|source| WorkbookError::Io {
                path: name.clone(),
                source,
            })?;
        let actual = bytes.len() as u64;
        if actual > limits.max_file_bytes {
            return Err(WorkbookError::LimitExceeded {
                name,
                what: "file bytes",
                limit: limits.max_file_bytes,
                actual,
            });
        }
        Self::from_owned_bytes(bytes, name, limits)
    }

    /// Open a workbook from in-memory bytes with default limits.
    pub fn from_bytes(
        bytes: impl AsRef<[u8]>,
        name: impl Into<String>,
    ) -> Result<Self, WorkbookError> {
        Self::from_bytes_with_limits(bytes, name, WorkbookLimits::default())
    }

    /// Open a workbook from in-memory bytes with explicit limits.
    pub fn from_bytes_with_limits(
        bytes: impl AsRef<[u8]>,
        name: impl Into<String>,
        limits: WorkbookLimits,
    ) -> Result<Self, WorkbookError> {
        let bytes = bytes.as_ref();
        let name = name.into();
        let actual = bytes.len() as u64;
        if actual > limits.max_file_bytes {
            return Err(WorkbookError::LimitExceeded {
                name,
                what: "file bytes",
                limit: limits.max_file_bytes,
                actual,
            });
        }
        Self::from_owned_bytes(bytes.to_vec(), name, limits)
    }

    fn from_owned_bytes(
        bytes: Vec<u8>,
        name: String,
        limits: WorkbookLimits,
    ) -> Result<Self, WorkbookError> {
        let xlsx: Xlsx<Cursor<Vec<u8>>> =
            Xlsx::new(Cursor::new(bytes)).map_err(|error| map_xlsx_error(&name, error))?;
        let sheet_names = xlsx.sheet_names();
        let actual = sheet_names.len() as u64;
        if sheet_names.len() > limits.max_sheets {
            return Err(WorkbookError::LimitExceeded {
                name,
                what: "sheets",
                limit: limits.max_sheets as u64,
                actual,
            });
        }
        Ok(Self {
            name,
            xlsx,
            sheet_names,
            limits,
        })
    }

    /// Name used in error messages (the path or caller-supplied label).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Limits active for this workbook.
    pub fn limits(&self) -> WorkbookLimits {
        self.limits
    }

    /// Sheet names in workbook order.
    pub fn sheet_names(&self) -> &[String] {
        &self.sheet_names
    }

    /// True when a sheet with the exact name exists.
    pub fn contains_sheet(&self, name: &str) -> bool {
        self.sheet_names.iter().any(|sheet| sheet == name)
    }

    /// Read a sheet by exact, case-sensitive name.
    pub fn sheet(&mut self, name: &str) -> Result<Sheet, WorkbookError> {
        if !self.contains_sheet(name) {
            return Err(WorkbookError::SheetNotFound {
                name: self.name.clone(),
                sheet: name.to_owned(),
            });
        }
        let workbook_name = self.name.clone();
        let limits = self.limits;
        let mut reader = self
            .xlsx
            .worksheet_cells_reader(name)
            .map_err(|error| map_sheet_error(&workbook_name, name, error))?;

        let mut rows_by_index: BTreeMap<usize, BTreeMap<usize, CellValue>> = BTreeMap::new();
        loop {
            let cell = reader
                .next_cell()
                .map_err(|error| map_sheet_error(&workbook_name, name, error))?;
            let Some(cell) = cell else {
                break;
            };
            let (row, column) = cell.get_position();
            let row_index = row as usize;
            let column_index = column as usize;
            if row_index >= limits.max_rows {
                return Err(WorkbookError::LimitExceeded {
                    name: workbook_name,
                    what: "rows",
                    limit: limits.max_rows as u64,
                    actual: row_index as u64 + 1,
                });
            }
            if column_index >= limits.max_columns {
                return Err(WorkbookError::LimitExceeded {
                    name: workbook_name,
                    what: "columns",
                    limit: limits.max_columns as u64,
                    actual: column_index as u64 + 1,
                });
            }
            let value = convert_cell_value(cell.get_value());
            if value.is_empty() {
                continue;
            }
            if let Some(length) = value.text_len() {
                if length > limits.max_cell_text_len {
                    return Err(WorkbookError::LimitExceeded {
                        name: workbook_name,
                        what: "cell text length",
                        limit: limits.max_cell_text_len as u64,
                        actual: length as u64,
                    });
                }
            }
            rows_by_index
                .entry(row_index)
                .or_default()
                .insert(column_index, value);
        }

        let rows: Vec<Row> = rows_by_index
            .into_iter()
            .map(|(index, cells)| Row {
                index,
                cells: cells.into_iter().collect(),
            })
            .collect();
        let headers = headers_from_rows(&rows);
        Ok(Sheet {
            name: name.to_owned(),
            rows,
            headers,
        })
    }

    /// Read a sheet by zero-based index in workbook order.
    pub fn sheet_at(&mut self, index: usize) -> Result<Sheet, WorkbookError> {
        let count = self.sheet_names.len();
        let name = self.sheet_names.get(index).cloned().ok_or_else(|| {
            WorkbookError::SheetIndexOutOfRange {
                name: self.name.clone(),
                index,
                count,
            }
        })?;
        self.sheet(&name)
    }

    /// Read the first sheet, or report [`WorkbookError::NoSheets`].
    pub fn first_sheet(&mut self) -> Result<Sheet, WorkbookError> {
        if self.sheet_names.is_empty() {
            return Err(WorkbookError::NoSheets {
                name: self.name.clone(),
            });
        }
        self.sheet_at(0)
    }
}

/// Convenience helper: open a workbook and return its first sheet.
pub fn read_first_sheet(path: impl AsRef<Path>) -> Result<Sheet, WorkbookError> {
    Workbook::open(path)?.first_sheet()
}

fn headers_from_rows(rows: &[Row]) -> Vec<String> {
    let Some(first) = rows.first() else {
        return Vec::new();
    };
    let width = first
        .cells
        .last()
        .map_or(0, |(column, _)| column.saturating_add(1));
    let mut headers = vec![String::new(); width];
    for (column, value) in &first.cells {
        if let Some(slot) = headers.get_mut(*column) {
            *slot = value.display_string();
        }
    }
    headers
}

fn convert_cell_value(value: &DataRef<'_>) -> CellValue {
    match value {
        DataRef::Empty => CellValue::Empty,
        DataRef::String(text) => CellValue::Text(text.clone()),
        DataRef::SharedString(text) => CellValue::Text((*text).to_owned()),
        DataRef::Int(number) => CellValue::Number(*number as f64),
        DataRef::Float(number) => CellValue::Number(*number),
        DataRef::Bool(value) => CellValue::Bool(*value),
        DataRef::DateTime(value) if value.is_duration() => {
            CellValue::Duration(format_excel_duration(*value))
        }
        DataRef::DateTime(value) => CellValue::DateTime(format_excel_datetime(*value)),
        DataRef::DateTimeIso(value) => CellValue::DateTime(value.clone()),
        DataRef::DurationIso(value) => CellValue::Duration(value.clone()),
        DataRef::Error(error) => CellValue::Error(error.to_string()),
    }
}

fn format_excel_datetime(value: ExcelDateTime) -> String {
    let (year, month, day, hour, minute, second, millisecond) = value.to_ymd_hms_milli();
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millisecond:03}")
}

fn format_excel_duration(value: ExcelDateTime) -> String {
    let days = value.as_f64();
    if !days.is_finite() {
        return days.to_string();
    }
    let total_ms = (days * 86_400_000.0).round();
    if !total_ms.is_finite() || total_ms.abs() > 9_007_199_254_740_992.0 {
        return days.to_string();
    }
    let negative = total_ms < 0.0;
    let abs_ms = total_ms.abs() as u64;
    let millisecond = abs_ms % 1_000;
    let total_seconds = abs_ms / 1_000;
    let second = total_seconds % 60;
    let total_minutes = total_seconds / 60;
    let minute = total_minutes % 60;
    let hour = total_minutes / 60;
    let sign = if negative { "-" } else { "" };
    format!("{sign}PT{hour}H{minute}M{second}.{millisecond:03}S")
}

fn map_xlsx_error(name: &str, error: XlsxError) -> WorkbookError {
    match error {
        XlsxError::Password => WorkbookError::Unsupported {
            name: name.to_owned(),
            message: "password-protected workbooks are not supported".to_owned(),
        },
        XlsxError::Io(source) => WorkbookError::Io {
            path: name.to_owned(),
            source,
        },
        XlsxError::Zip(source) => WorkbookError::Corrupt {
            name: name.to_owned(),
            message: format!("invalid zip container: {source}"),
        },
        XlsxError::FileNotFound(part) => WorkbookError::Corrupt {
            name: name.to_owned(),
            message: format!("missing workbook part {part:?}"),
        },
        XlsxError::RelationshipNotFound => WorkbookError::Corrupt {
            name: name.to_owned(),
            message: "missing workbook relationship".to_owned(),
        },
        other => WorkbookError::Corrupt {
            name: name.to_owned(),
            message: other.to_string(),
        },
    }
}

fn map_sheet_error(workbook: &str, sheet: &str, error: XlsxError) -> WorkbookError {
    match error {
        XlsxError::NotAWorksheet(kind) => WorkbookError::Unsupported {
            name: workbook.to_owned(),
            message: format!("sheet {sheet:?} is not a worksheet ({kind})"),
        },
        XlsxError::WorksheetNotFound(_) => WorkbookError::SheetNotFound {
            name: workbook.to_owned(),
            sheet: sheet.to_owned(),
        },
        other => map_xlsx_error(workbook, other),
    }
}
