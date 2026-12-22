//! SA3 meeting index model and legacy filter-options extraction (S5-03).
//!
//! [`MeetingIndex`] owns one meeting's loaded rows and workbook headers. It is
//! intentionally storage-light: callers such as the index cache, tables, web
//! routes and MCP tools can construct it from a [`Sa3IndexWorkbook`] plus
//! optional meeting/name/filename metadata.
//!
//! [`FilterOptions::from_rows`] reproduces the legacy
//! `SA3DocumentManager.get_filter_options` result (and `/filter_options`
//! `filter_options` JSON object) from typed rows:
//!
//! ```json
//! {
//!   "agenda": [...],
//!   "agenda_desc": [...],
//!   "source": [...],
//!   "type": [...],
//!   "release": [...],
//!   "spec": [...],
//!   "status": [...],
//!   "wi": [...],
//!   "title": ["Use: title=keyword1,keyword2 or title=\"multi word keyword\""]
//! }
//! ```
//!
//! Omission/collation rules:
//! - Blank cells are represented as `""` in [`Sa3Tdoc`]; empty strings are
//!   omitted for every option list (pandas `dropna()` behavior). Explicit
//!   whitespace-only strings are preserved verbatim, matching legacy pandas,
//!   which does not trim cell strings.
//! - `agenda`, `source` and `type` use raw unique values. In particular
//!   `source` is the raw combined cell string such as `"Nokia, Ericsson"`;
//!   splitting source strings happens only in legacy web-display formatting,
//!   not in the filter-options API.
//! - `agenda_desc`, `release`, `spec`, `status` and `wi` use the same raw
//!   unique strings with empty values omitted. `status` comes from the
//!   workbook's `TDoc Status` column, not the table-only `Status` field.
//! - Every list is sorted as Unicode scalar values (Rust `String`/UTF-8 order,
//!   equivalent to Python `sorted` on strings). Numeric workbook cells have
//!   already been converted to deterministic strings by
//!   [`crate::workbook`], so sorting is always string collation rather than
//!   mixing numeric and text values.
//! - `title` is always the single legacy hint string.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::model::Sa3Tdoc;
use crate::workbook::Sa3IndexWorkbook;

/// The single legacy `title` option hint returned by `get_filter_options`.
pub const TITLE_FILTER_HINT: &str = r#"Use: title=keyword1,keyword2 or title="multi word keyword""#;

/// Filter options in the exact legacy `get_filter_options` JSON shape.
///
/// Field order matches the legacy dictionary order. `type` serializes under
/// the legacy key `"type"`; in Rust the field is named `doc_type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterOptions {
    #[serde(default)]
    pub agenda: Vec<String>,
    #[serde(default)]
    pub agenda_desc: Vec<String>,
    #[serde(default)]
    pub source: Vec<String>,
    #[serde(rename = "type", default)]
    pub doc_type: Vec<String>,
    #[serde(default)]
    pub release: Vec<String>,
    #[serde(default)]
    pub spec: Vec<String>,
    #[serde(default)]
    pub status: Vec<String>,
    #[serde(default)]
    pub wi: Vec<String>,
    #[serde(default = "default_title_hint")]
    pub title: Vec<String>,
}

fn default_title_hint() -> Vec<String> {
    vec![TITLE_FILTER_HINT.to_owned()]
}

impl Default for FilterOptions {
    fn default() -> Self {
        Self {
            agenda: Vec::new(),
            agenda_desc: Vec::new(),
            source: Vec::new(),
            doc_type: Vec::new(),
            release: Vec::new(),
            spec: Vec::new(),
            status: Vec::new(),
            wi: Vec::new(),
            title: default_title_hint(),
        }
    }
}

impl FilterOptions {
    /// Build filter options from typed rows using the legacy omission, unique
    /// and collation rules.
    pub fn from_rows(rows: &[Sa3Tdoc]) -> Self {
        Self {
            agenda: sorted_unique(rows.iter().map(|row| row.agenda_item.as_str())),
            agenda_desc: sorted_unique(rows.iter().map(|row| row.agenda_description.as_str())),
            source: sorted_unique(rows.iter().map(|row| row.source.as_str())),
            doc_type: sorted_unique(rows.iter().map(|row| row.doc_type.as_str())),
            release: sorted_unique(rows.iter().map(|row| row.release.as_str())),
            spec: sorted_unique(rows.iter().map(|row| row.spec.as_str())),
            status: sorted_unique(rows.iter().map(|row| row.tdoc_status.as_str())),
            wi: sorted_unique(rows.iter().map(|row| row.related_wis.as_str())),
            title: default_title_hint(),
        }
    }

    /// Build filter options from a loaded SA3 index workbook.
    pub fn from_workbook(workbook: &Sa3IndexWorkbook) -> Self {
        Self::from_rows(&workbook.rows)
    }

    /// Build filter options from a [`MeetingIndex`].
    pub fn from_index(index: &MeetingIndex) -> Self {
        Self::from_rows(&index.rows)
    }
}

fn sorted_unique<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    values
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

/// One SA3 meeting index: optional meeting/name/filename metadata, workbook
/// headers and typed rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingIndex {
    /// Meeting identifier/folder name such as `TSGS3_125_Dallas`.
    #[serde(default)]
    pub meeting: Option<String>,
    /// Optional display name/label for the index/workbook.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional workbook filename or path.
    #[serde(default)]
    pub filename: Option<String>,
    /// Workbook headers verbatim (including unknown/extra columns).
    #[serde(default)]
    pub headers: Vec<String>,
    /// Typed TDoc rows in workbook order.
    #[serde(default)]
    pub rows: Vec<Sa3Tdoc>,
}

/// Alternate name matching the shared SA3 index vocabulary.
pub type Sa3Index = MeetingIndex;

impl MeetingIndex {
    /// Build an index from headers and rows without metadata.
    pub fn new(headers: Vec<String>, rows: Vec<Sa3Tdoc>) -> Self {
        Self {
            meeting: None,
            name: None,
            filename: None,
            headers,
            rows,
        }
    }

    /// Build an index from a loaded workbook, leaving metadata unset.
    pub fn from_workbook(workbook: Sa3IndexWorkbook) -> Self {
        Self::new(workbook.headers, workbook.rows)
    }

    /// Set the meeting identifier metadata.
    pub fn with_meeting(mut self, meeting: impl Into<String>) -> Self {
        self.meeting = Some(meeting.into());
        self
    }

    /// Set the optional display name/label metadata.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set the optional workbook filename/path metadata.
    pub fn with_filename(mut self, filename: impl Into<String>) -> Self {
        self.filename = Some(filename.into());
        self
    }

    /// Workbook headers verbatim.
    pub fn headers(&self) -> &[String] {
        &self.headers
    }

    /// Typed TDoc rows in workbook order.
    pub fn rows(&self) -> &[Sa3Tdoc] {
        &self.rows
    }

    /// Number of rows in the index.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// True when the index has no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Row by zero-based position.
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

    /// Compute legacy filter options from this index's rows on demand.
    pub fn filter_options(&self) -> FilterOptions {
        FilterOptions::from_rows(&self.rows)
    }
}

impl From<Sa3IndexWorkbook> for MeetingIndex {
    fn from(workbook: Sa3IndexWorkbook) -> Self {
        Self::from_workbook(workbook)
    }
}
