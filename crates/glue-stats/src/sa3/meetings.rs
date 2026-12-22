//! SA3 meeting registry loading, fallback discovery and TDoc workbook
//! loading (P4-07), ported from `gppstats/meetings.py`.
//!
//! `meetings.toml` keeps its legacy shape:
//!
//! ```toml
//! meetings = [
//!   { file = "TDoc_List_Meeting_SA3#109.xlsx", label = "SA3#109-Toulouse", date = "2022-11-14" },
//! ]
//! ```
//!
//! Entry order is preserved (it is the timeline order). Meeting files are
//! resolved relative to the data/base directory, matching legacy
//! `data_dir / meeting.file`. When the registry file is absent, matching
//! `TDoc_List_Meeting_SA3#*.xlsx` files are discovered and sorted by
//! `(number or 0, filename)`.
//!
//! TDoc workbooks are read through `glue_3gpp::workbook` (first worksheet,
//! header row `0`) and validated to contain the legacy required columns.
//! Cells are exposed as pandas-like strings: missing/blank cells are `""` and
//! numeric cells use `glue_3gpp::CellValue`'s shortest `f64` display form
//! (`42.0` -> `"42"`, `33.501` -> `"33.501"`), matching pandas
//! `read_excel(..., dtype={"Spec": str})`.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use glue_3gpp::workbook::{Sheet, Workbook, WorkbookError, WorkbookLimits};
use regex::Regex;
use serde::Deserialize;

use crate::sa3::Sa3Error;

/// Filename prefix stripped for the default meeting label.
pub const MEETING_FILE_PREFIX: &str = "TDoc_List_Meeting_";
/// Fallback discovery prefix (glob `TDoc_List_Meeting_SA3#*.xlsx`).
pub const FALLBACK_MEETING_PREFIX: &str = "TDoc_List_Meeting_SA3#";
/// Fallback discovery suffix.
pub const FALLBACK_MEETING_SUFFIX: &str = ".xlsx";

/// Required TDoc workbook columns, in legacy validation order.
pub const REQUIRED_COLUMNS: &[&str] = &[
    "Source",
    "Spec",
    "Type",
    "TDoc Status",
    "Related WIs",
    "Agenda item description",
    "Contact",
    "Title",
];

/// Optional TDoc workbook columns (accepted, not required).
pub const OPTIONAL_COLUMNS: &[&str] = &["Contact ID"];

/// Excel's maximum worksheet row count (1,048,576). Real TDoc exports carry
/// a trailing styled empty row at Excel row 1,048,550; the shared reader
/// checks its row limit before discarding empty cells, so SA3 accepts the full
/// Excel row range while keeping the other default limits.
pub const TDOC_MAX_ROWS: usize = 1_048_576;

static NUMBER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"#(\d+)").expect("valid meeting number regex"));

/// Extract the meeting number from the first `#<digits>` occurrence.
pub fn number_from_filename(name: &str) -> Option<u32> {
    NUMBER_RE
        .captures(name)
        .and_then(|captures| captures.get(1))
        .and_then(|digits| digits.as_str().parse::<u32>().ok())
}

/// Legacy `_label_from_file`: filename stem without the
/// `TDoc_List_Meeting_` prefix.
pub fn label_from_file(name: &str) -> String {
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    stem.strip_prefix(MEETING_FILE_PREFIX)
        .unwrap_or(stem)
        .to_owned()
}

/// True when the filename marks an ad-hoc meeting (`adhoc` or `ad hoc`,
/// case-insensitive).
pub fn is_adhoc_filename(name: &str) -> bool {
    let lowered = name.to_lowercase();
    lowered.contains("adhoc") || lowered.contains("ad hoc")
}

/// One configured or discovered meeting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingEntry {
    /// Registry `file` value (relative to the data directory unless absolute).
    pub file: PathBuf,
    /// Display label (custom from the registry or derived from the filename).
    pub label: String,
    /// Optional ISO date string from the registry.
    pub date: Option<String>,
    /// Meeting number parsed from `#<digits>` in the filename.
    pub number: Option<u32>,
    /// Ad-hoc flag derived from the filename.
    pub adhoc: bool,
}

impl MeetingEntry {
    /// Build an entry with an explicit label, deriving `number` and `adhoc`
    /// from the file name.
    pub fn new(file: impl Into<PathBuf>, label: impl Into<String>, date: Option<String>) -> Self {
        let file = file.into();
        let file_text = file.to_string_lossy();
        let number = number_from_filename(&file_text);
        let adhoc = is_adhoc_filename(&file_text);
        Self {
            file,
            label: label.into(),
            date,
            number,
            adhoc,
        }
    }

    /// Build an entry from a registry/discovery file value, deriving the
    /// label when none was configured.
    pub fn from_file(
        file: impl Into<PathBuf>,
        label: Option<String>,
        date: Option<String>,
    ) -> Self {
        let file = file.into();
        let label = label.unwrap_or_else(|| label_from_file(&file.to_string_lossy()));
        Self::new(file, label, date)
    }

    /// Resolve the workbook path against the data/base directory. Absolute
    /// registry paths are kept as-is, matching `Path` joining in Python.
    pub fn resolve_path(&self, base_dir: &Path) -> PathBuf {
        if self.file.is_absolute() {
            self.file.clone()
        } else {
            base_dir.join(&self.file)
        }
    }
}

#[derive(Debug, Deserialize)]
struct RegistryDocument {
    meetings: Vec<RegistryMeeting>,
}

#[derive(Debug, Deserialize)]
struct RegistryMeeting {
    file: String,
    label: Option<String>,
    date: Option<String>,
}

/// Resolve the registry path: explicit path, else `<data_dir>/meetings.toml`.
pub fn registry_path(data_dir: &Path, registry: Option<&Path>) -> PathBuf {
    registry
        .map(Path::to_path_buf)
        .unwrap_or_else(|| data_dir.join("meetings.toml"))
}

/// Read the meeting registry (or fall back to discovery when the registry
/// file does not exist), preserving registry order.
pub fn read_registry(
    data_dir: &Path,
    registry: Option<&Path>,
) -> Result<Vec<MeetingEntry>, Sa3Error> {
    let path = registry_path(data_dir, registry);
    if path.exists() {
        let text = std::fs::read_to_string(&path).map_err(|source| Sa3Error::Io {
            path: path.clone(),
            source,
        })?;
        let document: RegistryDocument =
            toml::from_str(&text).map_err(|source| Sa3Error::Registry {
                path: path.clone(),
                source,
            })?;
        Ok(document
            .meetings
            .into_iter()
            .map(|entry| MeetingEntry::from_file(entry.file, entry.label, entry.date))
            .collect())
    } else {
        discover_meetings(data_dir)
    }
}

fn is_fallback_meeting_file(name: &str) -> bool {
    name.starts_with(FALLBACK_MEETING_PREFIX) && name.ends_with(FALLBACK_MEETING_SUFFIX)
}

/// Discover `TDoc_List_Meeting_SA3#*.xlsx` files in `data_dir`, sorted by
/// `(number or 0, filename)`.
pub fn discover_meetings(data_dir: &Path) -> Result<Vec<MeetingEntry>, Sa3Error> {
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(Sa3Error::NoMeetings {
                path: data_dir.to_path_buf(),
            });
        }
        Err(source) => {
            return Err(Sa3Error::Io {
                path: data_dir.to_path_buf(),
                source,
            });
        }
    };
    let mut files: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| Sa3Error::Io {
            path: data_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_fallback_meeting_file(name) && path.is_file() {
            files.push(name.to_owned());
        }
    }
    if files.is_empty() {
        return Err(Sa3Error::NoMeetings {
            path: data_dir.to_path_buf(),
        });
    }
    files.sort_by(|left, right| {
        let left_key = (number_from_filename(left).unwrap_or(0), left.as_str());
        let right_key = (number_from_filename(right).unwrap_or(0), right.as_str());
        left_key.cmp(&right_key)
    });
    Ok(files
        .into_iter()
        .map(|name| MeetingEntry::from_file(PathBuf::from(&name), None, None))
        .collect())
}

/// One row of a TDoc workbook, stored as pandas-like strings aligned to
/// [`TdocWorkbook::headers`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdocRow {
    cells: Vec<String>,
}

impl TdocRow {
    /// All cells aligned with the workbook headers; missing cells are `""`.
    pub fn cells(&self) -> &[String] {
        &self.cells
    }

    /// Cell by zero-based column index; missing cells return `""`.
    pub fn get(&self, column: usize) -> &str {
        self.cells.get(column).map(String::as_str).unwrap_or("")
    }

    /// Iterate cells in header order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.cells.iter().map(String::as_str)
    }
}

/// A TDoc meeting workbook: validated headers plus string rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdocWorkbook {
    workbook_name: String,
    sheet_name: String,
    headers: Vec<String>,
    rows: Vec<TdocRow>,
}

/// Alias for [`TdocWorkbook`].
pub type MeetingWorkbook = TdocWorkbook;

impl TdocWorkbook {
    /// Load the first worksheet of an `.xlsx` workbook and validate the
    /// required TDoc columns.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, Sa3Error> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(Sa3Error::MeetingNotFound {
                path: path.to_path_buf(),
            });
        }
        let limits = WorkbookLimits {
            max_rows: TDOC_MAX_ROWS,
            ..WorkbookLimits::default()
        };
        let mut workbook = Workbook::open_with_limits(path, limits)
            .map_err(|source| map_workbook_error(path, source))?;
        let sheet = workbook
            .first_sheet()
            .map_err(|source| map_workbook_error(path, source))?;
        let workbook_name = path.display().to_string();
        Self::from_sheet(&sheet, workbook_name)
    }

    /// Build from an already-read `glue_3gpp` worksheet.
    pub fn from_sheet(sheet: &Sheet, workbook_name: impl Into<String>) -> Result<Self, Sa3Error> {
        let workbook_name = workbook_name.into();
        let sheet_name = sheet.name().to_owned();
        let headers = sheet.headers().to_vec();
        validate_headers(&headers, &workbook_name, &sheet_name)?;
        let rows = sheet
            .data_rows()
            .map(|row| {
                let mut cells = vec![String::new(); headers.len()];
                for (column, value) in row.iter() {
                    if let Some(slot) = cells.get_mut(column) {
                        *slot = value.display_string();
                    }
                }
                TdocRow { cells }
            })
            .collect();
        Ok(Self {
            workbook_name,
            sheet_name,
            headers,
            rows,
        })
    }

    /// Build from in-memory headers and rows (mainly for tests and callers
    /// with already-parsed data). Rows are padded/truncated to header width.
    pub fn from_rows<H, HeaderCell, R, RowCells, Cell>(
        headers: H,
        rows: R,
    ) -> Result<Self, Sa3Error>
    where
        H: IntoIterator<Item = HeaderCell>,
        HeaderCell: AsRef<str>,
        R: IntoIterator<Item = RowCells>,
        RowCells: IntoIterator<Item = Cell>,
        Cell: AsRef<str>,
    {
        let headers: Vec<String> = headers
            .into_iter()
            .map(|header| header.as_ref().to_owned())
            .collect();
        let workbook_name = "<memory>".to_owned();
        let sheet_name = "rows".to_owned();
        validate_headers(&headers, &workbook_name, &sheet_name)?;
        let width = headers.len();
        let rows = rows
            .into_iter()
            .map(|row| {
                let mut cells: Vec<String> = row
                    .into_iter()
                    .map(|cell| cell.as_ref().to_owned())
                    .collect();
                cells.resize(width, String::new());
                cells.truncate(width);
                TdocRow { cells }
            })
            .collect();
        Ok(Self {
            workbook_name,
            sheet_name,
            headers,
            rows,
        })
    }

    /// Name used in workbook errors (path or caller label).
    pub fn workbook_name(&self) -> &str {
        &self.workbook_name
    }

    /// Worksheet name used in errors.
    pub fn sheet_name(&self) -> &str {
        &self.sheet_name
    }

    /// Header labels verbatim.
    pub fn headers(&self) -> &[String] {
        &self.headers
    }

    /// Data rows (header excluded).
    pub fn rows(&self) -> &[TdocRow] {
        &self.rows
    }

    /// Row by zero-based data-row position.
    pub fn row(&self, index: usize) -> Option<&TdocRow> {
        self.rows.get(index)
    }

    /// Number of data rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// True when there are no data rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Exact, case-sensitive column index; the first duplicate wins.
    pub fn column_index(&self, header: &str) -> Option<usize> {
        if header.is_empty() {
            return None;
        }
        self.headers.iter().position(|label| label == header)
    }

    /// Cell string by row position and header; `None` only when the row or
    /// header does not exist. Existing blank cells return `Some("")`.
    pub fn cell(&self, row: usize, header: &str) -> Option<&str> {
        let column = self.column_index(header)?;
        self.rows.get(row).map(|row| row.get(column))
    }

    /// All values of one column, or `None` when the header does not exist.
    pub fn column_values(&self, header: &str) -> Option<Vec<&str>> {
        let column = self.column_index(header)?;
        Some(self.rows.iter().map(|row| row.get(column)).collect())
    }

    pub(crate) fn required_column_index(&self, header: &str) -> Result<usize, Sa3Error> {
        self.column_index(header)
            .ok_or_else(|| Sa3Error::MissingRequiredColumn {
                workbook: self.workbook_name.clone(),
                sheet: self.sheet_name.clone(),
                column: header.to_owned(),
            })
    }
}

fn validate_headers(headers: &[String], workbook: &str, sheet: &str) -> Result<(), Sa3Error> {
    let mut present: HashSet<&str> = HashSet::with_capacity(headers.len());
    for header in headers {
        present.insert(header.as_str());
    }
    for required in REQUIRED_COLUMNS {
        if !present.contains(required) {
            return Err(Sa3Error::MissingRequiredColumn {
                workbook: workbook.to_owned(),
                sheet: sheet.to_owned(),
                column: (*required).to_owned(),
            });
        }
    }
    Ok(())
}

fn map_workbook_error(path: &Path, source: WorkbookError) -> Sa3Error {
    match source {
        WorkbookError::NotFound { .. } => Sa3Error::MeetingNotFound {
            path: path.to_path_buf(),
        },
        other => Sa3Error::Workbook {
            path: path.to_path_buf(),
            source: other,
        },
    }
}

/// A meeting entry together with its loaded workbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedMeeting {
    pub entry: MeetingEntry,
    pub workbook: TdocWorkbook,
}

/// Load one meeting workbook relative to the data/base directory.
pub fn load_meeting_workbook(
    entry: &MeetingEntry,
    data_dir: &Path,
) -> Result<TdocWorkbook, Sa3Error> {
    let path = entry.resolve_path(data_dir);
    if !path.exists() {
        return Err(Sa3Error::MeetingNotFound { path });
    }
    TdocWorkbook::load(&path)
}

/// Load all meeting workbooks in entry order, preserving timeline order.
pub fn load_meetings(
    entries: &[MeetingEntry],
    data_dir: &Path,
) -> Result<Vec<LoadedMeeting>, Sa3Error> {
    entries
        .iter()
        .map(|entry| {
            let workbook = load_meeting_workbook(entry, data_dir)?;
            Ok(LoadedMeeting {
                entry: entry.clone(),
                workbook,
            })
        })
        .collect()
}
