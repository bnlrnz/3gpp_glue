//! Policy-driven parser for the pre-meeting 3GPP TDoc allocation workbook
//! (`S3-26_meeting_allocation.xlsx` and equivalents).
//!
//! This module ports the workbook dialect of legacy
//! `mirko.ingest.excel_ingest` on top of the shared tolerant
//! [`glue_3gpp::workbook`] reader. It produces the same [`ParsedAgendaHtml`]
//! shape as the HTML parser (S6-11) and delegates row interpretation to the
//! shared [`interpret_rows`] step, so both sources share projection, decision
//! vocabularies and lineage-column semantics. S6-12 lineage/LS derivation is
//! not performed here; callers combine this result with
//! [`enrich_parsed_agenda`] (or use the `*_with_lineage` convenience entry
//! points).
//!
//! # Legacy workbook rules preserved
//!
//! * **Worksheet choice** — the first worksheet whose casefolded name contains
//!   `policy.agenda.excel.sheet_title_marker` (legacy `"tdoc"`); otherwise the
//!   first worksheet (legacy fallback is the active sheet; the raw reader does
//!   not expose an active-sheet marker, so the first sheet is used).
//! * **Header detection** — the first row among the first
//!   `policy.agenda.excel.header_search_rows` (legacy 40) rows that has a
//!   canonical `tdoc` column plus an `agenda`/`topic` column or a `title`
//!   column. Headers are resolved with
//!   [`AgendaDialect::resolve_column_key`](crate::policy::AgendaDialect::resolve_column_key),
//!   so legacy aliases such as `AI`, `Temp Doc`, `TDoc Status`,
//!   `Is revision of` and `Revised to`, reordered columns, duplicate headers
//!   (last wins) and unknown columns are handled.
//! * **Bounded reading** — stop after
//!   `policy.agenda.excel.consecutive_blank_rows` (legacy 100) consecutive blank
//!   rows once data was seen, and enforce `policy.agenda.excel.max_rows`
//!   (legacy 50,000 rows including the header). Blank rows are derived from
//!   stored row positions, so absent/sparse rows count as blank.
//! * **Cell conversion** — booleans become `Yes`/`No`, whole numbers lose
//!   their `.0`, and text is normalized with [`normalize_text`]. Formulas use
//!   the cached value supplied by the raw reader (or empty when uncached);
//!   dates/durations/errors use the reader's display string.
//! * **Withdrawn status** — a decision cell equal to `withdrawn`
//!   (case-insensitive, trimmed) sets the withdrawn column to `Yes`, matching
//!   legacy preprocessing before [`interpret_rows`].
//! * **Row selection** — completely blank rows and rows without TDoc text are
//!   skipped after `raw_row_count` is counted. `raw_row_count` is the number of
//!   body rows read after the header (including blank rows), matching legacy
//!   `len(data_rows)`.
//! * **Header field** — normalized header cell texts in worksheet column order.
//! * **Timestamp** — legacy allocation parsing sets `source_timestamp` to
//!   `None`; the same is preserved here.

use std::collections::BTreeMap;
use std::path::Path;

use glue_3gpp::workbook::{CellValue, Row, Sheet, Workbook, WorkbookError};
use thiserror::Error;

use crate::ingest::agenda_html::{
    interpret_rows, normalize_text, AgendaCell, LineageIssue, ParsedAgendaHtml,
};
use crate::ingest::agenda_lineage::{enrich_parsed_agenda, AgendaLineageResult};
use crate::policy::SessionPolicy;

/// Typed errors from allocation workbook ingestion.
#[derive(Debug, Error)]
pub enum ExcelParseError {
    /// The workbook could not be opened or read by the shared reader.
    #[error("failed to read allocation workbook: {0}")]
    Workbook(#[from] WorkbookError),

    /// No row among the configured header search range satisfied the legacy
    /// header criteria (a TDoc column plus agenda/topic or title).
    #[error("could not locate a header row with a TDoc column in the workbook")]
    HeaderNotFound,
}

// ---------------------------------------------------------------------------
// Cell conversion helpers
// ---------------------------------------------------------------------------

/// Convert one raw workbook cell to legacy `_cell_text` normalized text.
fn cell_text(value: &CellValue) -> String {
    match value {
        CellValue::Empty => String::new(),
        CellValue::Text(text) => normalize_text(text),
        CellValue::Bool(true) => "Yes".to_owned(),
        CellValue::Bool(false) => "No".to_owned(),
        CellValue::Number(number) => {
            if number.is_finite() && number.fract() == 0.0 {
                format!("{}", *number as i64)
            } else {
                normalize_text(&number.to_string())
            }
        }
        CellValue::DateTime(text) | CellValue::Duration(text) | CellValue::Error(text) => {
            normalize_text(text)
        }
    }
}

/// Convert one raw header cell to the text legacy `str(value)` would yield.
fn header_cell_text(value: &CellValue) -> String {
    let raw = match value {
        CellValue::Empty => String::new(),
        CellValue::Text(text) => text.clone(),
        CellValue::Bool(true) => "True".to_owned(),
        CellValue::Bool(false) => "False".to_owned(),
        CellValue::Number(number) => {
            if number.is_finite() && number.fract() == 0.0 {
                format!("{:.1}", number)
            } else {
                number.to_string()
            }
        }
        CellValue::DateTime(text) | CellValue::Duration(text) | CellValue::Error(text) => {
            text.clone()
        }
    };
    normalize_text(&raw)
}

fn row_is_blank(row: &Row) -> bool {
    row.cells()
        .iter()
        .all(|(_, value)| cell_text(value).is_empty())
}

// ---------------------------------------------------------------------------
// Worksheet selection and legacy read-range simulation
// ---------------------------------------------------------------------------

/// Select the worksheet following the legacy preference rule.
fn select_sheet_name(workbook: &Workbook, policy: &SessionPolicy) -> Option<String> {
    let marker = policy.agenda.excel.sheet_title_marker.to_lowercase();
    workbook
        .sheet_names()
        .iter()
        .find(|name| name.to_lowercase().contains(&marker))
        .cloned()
        .or_else(|| workbook.sheet_names().first().cloned())
}

/// Emulate legacy `_read_rows` length over sparse rows.
///
/// The raw workbook reader omits completely empty rows, so gaps between stored
/// row indices are treated as blank rows. Trailing empty rows not present in
/// the raw reader are not visible; stored rows (including rows containing only
/// empty text cells) preserve the worksheet tail.
fn rows_read_count(sheet: &Sheet, policy: &SessionPolicy) -> usize {
    let limits = &policy.agenda.excel;
    let max_rows = limits.max_rows;
    let blank_limit = limits.consecutive_blank_rows;
    let mut stored = sheet.rows().peekable();
    let mut seen_data = false;
    let mut blanks = 0usize;
    let mut rows_read = 0usize;
    let mut row_index = 0usize;

    while row_index < max_rows {
        let next_stored_index = stored.peek().map(|row| row.index());
        if next_stored_index != Some(row_index) {
            // No more stored rows: the raw reader cannot see trailing blanks.
            if next_stored_index.is_none() {
                break;
            }
            blanks += 1;
            rows_read = row_index + 1;
            if seen_data && blanks >= blank_limit {
                break;
            }
            row_index += 1;
            continue;
        }
        let row = stored.next().expect("peeked stored row");
        if row_is_blank(row) {
            blanks += 1;
            rows_read = row_index + 1;
            if seen_data && blanks >= blank_limit {
                break;
            }
        } else {
            seen_data = true;
            blanks = 0;
            rows_read = row_index + 1;
        }
        row_index += 1;
    }

    rows_read
}

fn sheet_width(sheet: &Sheet) -> usize {
    sheet
        .rows()
        .flat_map(|row| row.cells().iter())
        .map(|(column, _)| column.saturating_add(1))
        .max()
        .unwrap_or(0)
}

fn resolve_header_keys(row: &Row, width: usize, policy: &SessionPolicy) -> Vec<Option<String>> {
    (0..width)
        .map(|column| {
            let text = header_cell_text(row.cell(column));
            if text.is_empty() {
                None
            } else {
                policy.agenda.resolve_column_key(&text)
            }
        })
        .collect()
}

fn header_matches(keys: &[Option<String>]) -> bool {
    let has = |needle: &str| keys.iter().any(|key| key.as_deref() == Some(needle));
    has("tdoc") && (has("agenda") || has("topic") || has("title"))
}

fn header_texts(row: &Row, width: usize) -> Vec<String> {
    (0..width)
        .map(|column| header_cell_text(row.cell(column)))
        .collect()
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Parse an already-open allocation workbook under `policy`.
///
/// The workbook is read through the shared tolerant reader; no macros are
/// executed and cached formula values are used when present.
pub fn parse_allocation_workbook(
    workbook: &mut Workbook,
    policy: &SessionPolicy,
) -> Result<ParsedAgendaHtml, ExcelParseError> {
    let sheet_name = select_sheet_name(workbook, policy).ok_or_else(|| {
        ExcelParseError::Workbook(WorkbookError::NoSheets {
            name: workbook.name().to_owned(),
        })
    })?;
    let sheet = workbook.sheet(&sheet_name)?;
    parse_allocation_sheet(&sheet, policy)
}

fn parse_allocation_sheet(
    sheet: &Sheet,
    policy: &SessionPolicy,
) -> Result<ParsedAgendaHtml, ExcelParseError> {
    let width = sheet_width(sheet);
    let rows_read = rows_read_count(sheet, policy);

    let header_limit = policy.agenda.excel.header_search_rows.min(rows_read);
    let mut detected: Option<(usize, Vec<Option<String>>)> = None;
    for row in sheet.rows() {
        if row.index() >= header_limit {
            break;
        }
        let keys = resolve_header_keys(row, width, policy);
        if header_matches(&keys) {
            detected = Some((row.index(), keys));
            break;
        }
    }
    let Some((header_index, keys)) = detected else {
        return Err(ExcelParseError::HeaderNotFound);
    };

    let header_row = sheet
        .row_at_index(header_index)
        .expect("detected header row exists in the sheet");
    let header = header_texts(header_row, width);

    let lineage = &policy.agenda.lineage;
    let mut mapped_rows: Vec<BTreeMap<String, AgendaCell>> = Vec::new();
    for row in sheet.rows() {
        if row.index() <= header_index {
            continue;
        }
        if row.index() >= rows_read {
            break;
        }
        if row_is_blank(row) {
            continue;
        }

        let mut mapped = BTreeMap::new();
        for (column, key) in keys.iter().enumerate() {
            let Some(key) = key else {
                continue;
            };
            let text = cell_text(row.cell(column));
            mapped.insert(key.clone(), AgendaCell::from_text(text));
        }

        let has_tdoc = mapped
            .get("tdoc")
            .map(|cell| !cell.text.is_empty())
            .unwrap_or(false);
        if !has_tdoc {
            continue;
        }

        if let Some(status) = mapped.get(&lineage.decision) {
            if status.text.trim().to_lowercase() == "withdrawn" {
                mapped.insert(lineage.withdrawn.clone(), AgendaCell::from_text("Yes"));
            }
        }
        mapped_rows.push(mapped);
    }

    let (rows, mut issues) = interpret_rows(&mapped_rows, policy);
    sort_issues(&mut issues);

    let raw_row_count = rows_read.saturating_sub(header_index.saturating_add(1));
    Ok(ParsedAgendaHtml {
        source_timestamp: None,
        rows,
        issues,
        header,
        raw_row_count,
    })
}

fn sort_issues(issues: &mut [LineageIssue]) {
    issues.sort_by(|left, right| {
        left.kind.cmp(&right.kind).then_with(|| {
            left.tdoc
                .as_deref()
                .unwrap_or("")
                .cmp(right.tdoc.as_deref().unwrap_or(""))
        })
    });
}

/// Parse allocation workbook bytes under `policy` using default reader limits.
pub fn parse_allocation_excel_bytes(
    bytes: impl AsRef<[u8]>,
    policy: &SessionPolicy,
) -> Result<ParsedAgendaHtml, ExcelParseError> {
    let mut workbook = Workbook::from_bytes(bytes, "allocation.xlsx")?;
    parse_allocation_workbook(&mut workbook, policy)
}

/// Read and parse an allocation workbook file under `policy`.
pub fn parse_allocation_excel_file(
    path: impl AsRef<Path>,
    policy: &SessionPolicy,
) -> Result<ParsedAgendaHtml, ExcelParseError> {
    let mut workbook = Workbook::open(path)?;
    parse_allocation_workbook(&mut workbook, policy)
}

/// Parse allocation workbook bytes and derive lineage/LS edges and combined
/// issues via [`enrich_parsed_agenda`].
pub fn parse_allocation_excel_bytes_with_lineage(
    bytes: impl AsRef<[u8]>,
    policy: &SessionPolicy,
) -> Result<AgendaLineageResult, ExcelParseError> {
    let parsed = parse_allocation_excel_bytes(bytes, policy)?;
    Ok(enrich_parsed_agenda(parsed, policy))
}

/// Read an allocation workbook file and derive lineage/LS edges/issues.
pub fn parse_allocation_excel_file_with_lineage(
    path: impl AsRef<Path>,
    policy: &SessionPolicy,
) -> Result<AgendaLineageResult, ExcelParseError> {
    let parsed = parse_allocation_excel_file(path, policy)?;
    Ok(enrich_parsed_agenda(parsed, policy))
}

/// Parse an open allocation workbook and derive lineage/LS edges/issues.
pub fn parse_allocation_workbook_with_lineage(
    workbook: &mut Workbook,
    policy: &SessionPolicy,
) -> Result<AgendaLineageResult, ExcelParseError> {
    let parsed = parse_allocation_workbook(workbook, policy)?;
    Ok(enrich_parsed_agenda(parsed, policy))
}
