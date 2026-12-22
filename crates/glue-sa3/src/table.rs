//! SA3 contribution tables and Markdown export (S5-07).
//!
//! This module ports the legacy `SA3DocumentManager.create_contribution_table`,
//! `get_sorted_df` and `save_markdown_table` behavior to typed, I/O-free table
//! construction plus a small atomic file writer.
//!
//! # Selection
//!
//! [`TableSelection`] mirrors the legacy company filtering:
//!
//! - [`TableSelection::All`] keeps every row.
//! - [`TableSelection::Own`] keeps rows whose `Source` contains `my_company`
//!   case-insensitively.
//! - [`TableSelection::Others`] keeps rows whose `Source` does **not** contain
//!   `my_company` case-insensitively. Missing/empty `Source` cells therefore
//!   stay in the others table, matching pandas
//!   `~str.contains(..., na=False)`.
//! - [`TableSelection::Company`] keeps rows whose `Source` contains the given
//!   company name case-insensitively.
//!
//! Missing/empty `Source` cells never match a positive (`Own` or `Company`)
//! selection. Company matching is literal substring matching, not a regular
//! expression. The legacy `create_contribution_table` error strings are
//! preserved by the typed [`TableError`] variants.
//!
//! # Titles
//!
//! With no [`TableOptions::title`] override, the base titles match
//! `create_contribution_table`:
//!
//! | selection | base title |
//! | --- | --- |
//! | `All` | `All Contributions` |
//! | `Own` | `{my_company} Contributions` |
//! | `Others` | `Other Contributions (excluding {my_company})` |
//! | `Company(name)` | `{name} Contributions` |
//!
//! When [`TableOptions::context`] is supplied, the legacy CLI/GUI wording is
//! used instead:
//!
//! - `All` + `Filtered` => `Filtered Contributions`
//! - `All` + `AllDocuments` => `All Contributions`
//! - `Own` + `Filtered` => `{my_company} Own Contributions (from filtered results)`
//! - `Own` + `AllDocuments` => `{my_company} Own Contributions (all documents)`
//! - `Others` + `Filtered` =>
//!   `Other Companies' Contributions (from filtered results, excluding {my_company})`
//! - `Others` + `AllDocuments` =>
//!   `Other Companies' Contributions (all documents, excluding {my_company})`
//! - `Company(name)` ignores the context and keeps `{name} Contributions`,
//!   because the legacy tool had no context-specific company title.
//!
//! A non-empty `title` option always wins. As in legacy Python
//! `table_title if table_title else table_type`, an empty override falls back
//! to the computed title.
//!
//! # Sorting and grouping
//!
//! The default sort reproduces `get_sorted_df`: ascending on the available
//! `Agenda item`, `Spec`, `TDoc` columns (case-insensitive header lookup), with
//! missing/blank cell values last. Rust's stable sort supplies a deterministic
//! tie-break: rows equal on all sort columns keep their pre-sort input order.
//! `TableOptions::sort` can override the columns and direction; an absent sort
//! column is skipped just like legacy `get_sorted_df`, and a missing cell is
//! always last even for descending columns. Blank means the empty string
//! produced for a missing workbook cell; whitespace-only strings are ordinary
//! values, matching the workbook model.
//!
//! `TableOptions::group_by` is an additive feature not present in legacy. When
//! `None` (the default) Markdown is byte-identical to legacy. When set to an
//! available table column, selected and sorted rows are grouped into sections
//! ordered by raw group value (empty last) while preserving sorted row order
//! inside each group. Each section is emitted as `## {column}: {value}` (an
//! empty value renders as `(blank)`) followed by a complete table with the same
//! header as the flat table.
//!
//! # Markdown format
//!
//! `render_markdown` emits the legacy header, summary lines, column subset
//! (available legacy standard columns in legacy order plus empty `Comment` and
//! `Status` columns), `|------|` separator, and rows:
//!
//! - pipes in cell values become `\|`; backslashes and newlines are not
//!   transformed (legacy only replaced `|`), so embedded newlines stay literal;
//! - the `TDoc` cell is `[value]({meeting_https_path}/{value}.zip)` with the
//!   same pipe-escaped value, without URL encoding;
//! - empty/missing cells render blank;
//! - `Comment` and `Status` cells are always blank, matching legacy.
//!
//! # Time and file writing
//!
//! The pure table builder never reads the wall clock. Callers inject a
//! [`DateTime<FixedOffset>`] representing the desired local time; formatting
//! uses its local date/time components (`%Y-%m-%d %H:%M:%S` for the Markdown
//! `Generated on:` line and `%Y%m%d_%H%M%S` for default filenames). Because
//! the workspace's `chrono` has no clock feature, later runtime adapters can
//! construct this from system time plus a configured/timezone offset.
//!
//! [`save_markdown_table`] validates the meeting identifier and output path,
//! confines the file below an explicit directory, creates missing parent
//! directories and writes atomically through `glue-core`.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use glue_core::fs::{atomic_write_create_parents, FsError};
use glue_core::paths::{contained_join, PathError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{
    normalize_meeting_identifier, Sa3Settings, DEFAULT_BASE_PATH, DEFAULT_FTP_SERVER,
    DEFAULT_MY_COMPANY,
};
use crate::index::MeetingIndex;
use crate::model::Sa3Tdoc;
use crate::workbook::LEGACY_COLUMNS;

/// Legacy standard columns that may appear in a contribution table, in legacy
/// order. `Comment` and `Status` are always appended after this subset.
pub const CONTRIBUTION_COLUMNS: &[&str] = &[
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
];

/// Presentation columns always appended to the contribution table.
pub const APPENDED_COLUMNS: &[&str] = &["Comment", "Status"];

/// Which subset of rows a contribution table contains.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableSelection {
    /// Every row in the input.
    #[default]
    All,
    /// Rows whose `Source` contains `my_company` case-insensitively.
    Own,
    /// Rows whose `Source` does not contain `my_company` case-insensitively.
    Others,
    /// Rows whose `Source` contains the named company case-insensitively.
    Company(String),
}

/// Whether the input rows are the complete document set or filtered results.
///
/// Used only to select the legacy title wording when no explicit title
/// override is supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableContext {
    /// All documents for the meeting (legacy CLI "all documents" wording).
    AllDocuments,
    /// Rows supplied by an active filter (legacy "Filtered Contributions").
    Filtered,
}

/// One sort key for contribution table rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortColumn {
    /// Legacy column name matched case-insensitively (`Agenda item`, `Spec`,
    /// `TDoc`, ...).
    pub column: String,
    /// Sort descending when true. Missing/blank values remain last.
    #[serde(default)]
    pub descending: bool,
}

impl SortColumn {
    /// Ascending sort key.
    pub fn asc(column: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            descending: false,
        }
    }

    /// Descending sort key.
    pub fn desc(column: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            descending: true,
        }
    }
}

/// Options controlling contribution table selection, title and rendering.
///
/// Defaults match the legacy SA3 manager: all contributions, company `BSI`,
/// `ftp.3gpp.org`, `/tsg_sa/WG3_Security`, no title override, no context, no
/// filter string (`Filter: None` in legacy output), and the legacy
/// `[Agenda item, Spec, TDoc]` ascending sort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TableOptions {
    /// Company selection mode.
    pub selection: TableSelection,
    /// `my_company` used by `Own`/`Others` filtering and titles.
    pub my_company: String,
    /// Explicit title override; an empty string falls back to the computed
    /// title, matching legacy truthiness.
    pub title: Option<String>,
    /// Legacy title context; `None` uses the base
    /// `create_contribution_table` titles.
    pub context: Option<TableContext>,
    /// Raw legacy filter string. `None` renders `Filter: None` like the
    /// legacy unset `filter_params`; `Some("")` renders an empty filter.
    pub filter_params: Option<String>,
    /// FTP server host shown in the header and used to derive the meeting URL.
    pub ftp_server: String,
    /// Remote SA3 base path used to derive the meeting HTTPS URL.
    pub base_path: String,
    /// Meeting identifier used in the title line and filename. For
    /// [`build_contribution_table_from_index`], `None` falls back to
    /// [`MeetingIndex::meeting`].
    pub meeting: Option<String>,
    /// Explicit meeting HTTPS `Docs` URL; overrides `ftp_server`/`base_path`
    /// derivation when set.
    pub meeting_https_path: Option<String>,
    /// Ordered sort keys. Defaults to legacy `Agenda item, Spec, TDoc`.
    pub sort: Vec<SortColumn>,
    /// Additive grouping column (case-insensitive column name).
    pub group_by: Option<String>,
}

impl Default for TableOptions {
    fn default() -> Self {
        Self {
            selection: TableSelection::All,
            my_company: DEFAULT_MY_COMPANY.to_owned(),
            title: None,
            context: None,
            filter_params: None,
            ftp_server: DEFAULT_FTP_SERVER.to_owned(),
            base_path: DEFAULT_BASE_PATH.to_owned(),
            meeting: None,
            meeting_https_path: None,
            sort: default_sort(),
            group_by: None,
        }
    }
}

impl TableOptions {
    /// Build options seeded from resolved SA3 settings (`ftp_server`,
    /// `base_path`, `my_company`).
    pub fn from_settings(settings: &Sa3Settings) -> Self {
        Self {
            my_company: settings.my_company.clone(),
            ftp_server: settings.ftp_server.clone(),
            base_path: settings.base_path.clone(),
            ..Self::default()
        }
    }

    /// Set the selection mode.
    pub fn with_selection(mut self, selection: TableSelection) -> Self {
        self.selection = selection;
        self
    }

    /// Set an explicit title override.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the legacy all/filtered title context.
    pub fn with_context(mut self, context: TableContext) -> Self {
        self.context = Some(context);
        self
    }

    /// Set the raw filter string shown in the Markdown header.
    pub fn with_filter_params(mut self, filter: impl Into<String>) -> Self {
        self.filter_params = Some(filter.into());
        self
    }

    /// Set the meeting identifier.
    pub fn with_meeting(mut self, meeting: impl Into<String>) -> Self {
        self.meeting = Some(meeting.into());
        self
    }

    /// Set an explicit meeting HTTPS `Docs` URL.
    pub fn with_meeting_https_path(mut self, path: impl Into<String>) -> Self {
        self.meeting_https_path = Some(path.into());
        self
    }

    /// Replace the sort specification.
    pub fn with_sort(mut self, sort: Vec<SortColumn>) -> Self {
        self.sort = sort;
        self
    }

    /// Group rows by an available table column.
    pub fn with_group_by(mut self, column: impl Into<String>) -> Self {
        self.group_by = Some(column.into());
        self
    }
}

fn default_sort() -> Vec<SortColumn> {
    vec![
        SortColumn::asc("Agenda item"),
        SortColumn::asc("Spec"),
        SortColumn::asc("TDoc"),
    ]
}

/// One group/section of a grouped contribution table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableGroup {
    /// Raw value of the grouping column (empty for missing/blank).
    pub value: String,
    /// Rows in sorted order. The section heading uses the same column name as
    /// [`ContributionTable::group_by`] and renders an empty value as
    /// `(blank)`.
    pub rows: Vec<Sa3Tdoc>,
}

/// A constructed contribution table with structured data and Markdown
/// rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContributionTable {
    /// Final title, without the trailing ` - {meeting}` suffix.
    pub title: String,
    /// Normalized meeting identifier.
    pub meeting: String,
    /// Injected local timestamp used for the Markdown `Generated on:` line.
    pub generated_at: DateTime<FixedOffset>,
    /// Raw legacy filter string, or `None` (rendered as `None`).
    pub filter_params: Option<String>,
    /// FTP server host shown in the header.
    pub ftp_server: String,
    /// Resolved meeting HTTPS `Docs` URL used for TDoc links (no trailing
    /// slash).
    pub meeting_https_path: String,
    /// Number of selected/sorted rows.
    pub total_contributions: usize,
    /// Available legacy standard columns (without `Comment`/`Status`).
    pub columns: Vec<String>,
    /// Selected and sorted rows.
    pub rows: Vec<Sa3Tdoc>,
    /// Canonical grouping column name when [`TableOptions::group_by`] was set.
    pub group_by: Option<String>,
    /// Grouped rows, empty when ungrouped.
    pub groups: Vec<TableGroup>,
}

impl ContributionTable {
    /// Render the exact legacy-compatible Markdown table (plus additive group
    /// sections when grouping is enabled).
    pub fn render_markdown(&self) -> String {
        let mut markdown = String::new();
        markdown.push_str(&format!("# {} - {}\n\n", self.title, self.meeting));
        markdown.push_str(&format!(
            "Generated on: {}\n",
            format_table_timestamp(self.generated_at)
        ));
        markdown.push_str(&format!(
            "Data source: 3GPP FTP Server ({})\n",
            self.ftp_server
        ));
        markdown.push_str(&format!(
            "Filter: {}\n\n",
            self.filter_params.as_deref().unwrap_or("None")
        ));
        markdown.push_str(&format!(
            "Total contributions: {}\n\n",
            self.total_contributions
        ));

        if self.groups.is_empty() {
            self.render_table(&mut markdown, &self.rows);
        } else {
            let column = self.group_by.as_deref().unwrap_or("Group");
            for (index, group) in self.groups.iter().enumerate() {
                if index > 0 {
                    markdown.push('\n');
                }
                let label = if group.value.is_empty() {
                    "(blank)"
                } else {
                    group.value.as_str()
                };
                let _ = writeln!(markdown, "## {column}: {label}\n");
                self.render_table(&mut markdown, &group.rows);
            }
        }

        markdown
    }

    /// Render the table and save it under its default filename in `directory`.
    pub fn save(&self, directory: impl AsRef<Path>) -> Result<PathBuf, TableError> {
        save_contribution_table(self, directory)
    }

    /// Render the table and save it under an explicit relative filename in
    /// `directory`.
    pub fn save_as(
        &self,
        directory: impl AsRef<Path>,
        filename: &str,
    ) -> Result<PathBuf, TableError> {
        save_markdown_table(
            directory,
            &self.render_markdown(),
            &self.meeting,
            Some(filename),
            self.generated_at,
        )
    }

    /// Default filename for this table (`{meeting}_table_{timestamp}.md`).
    pub fn default_filename(&self) -> Result<String, TableError> {
        default_table_filename(&self.meeting, self.generated_at)
    }

    fn render_table(&self, markdown: &mut String, rows: &[Sa3Tdoc]) {
        let mut header_columns: Vec<&str> = self.columns.iter().map(String::as_str).collect();
        header_columns.extend_from_slice(APPENDED_COLUMNS);
        markdown.push_str("| ");
        markdown.push_str(&header_columns.join(" | "));
        markdown.push_str(" |\n");
        markdown.push('|');
        for _ in &header_columns {
            markdown.push_str("------|");
        }
        markdown.push('\n');

        for row in rows {
            let mut values = Vec::with_capacity(header_columns.len());
            for column in &self.columns {
                let raw = column_value(row, column);
                let escaped = raw.replace('|', r"\|");
                if column == "TDoc" {
                    values.push(format!(
                        "[{escaped}]({}/{escaped}.zip)",
                        self.meeting_https_path
                    ));
                } else {
                    values.push(escaped);
                }
            }
            values.push(String::new());
            values.push(String::new());
            markdown.push_str("| ");
            markdown.push_str(&values.join(" | "));
            markdown.push_str(" |\n");
        }
    }
}

/// Errors produced by SA3 contribution table construction and export.
#[derive(Debug, Error)]
pub enum TableError {
    /// The input document set is empty (legacy: no data available).
    #[error("No document data available for table creation.")]
    NoDocumentData,

    /// The input headers do not include the exact `Source` column.
    #[error("No Source column found in document data - cannot filter by company")]
    MissingSourceColumn,

    /// Positive company selection matched no rows.
    #[error("No documents found for company '{company}' in current dataset")]
    NoDocumentsForCompany { company: String },

    /// Others selection left no rows.
    #[error("No documents found excluding {company} contributions")]
    NoDocumentsExcluding { company: String },

    /// All selection produced no rows (defensive; empty input is caught
    /// earlier).
    #[error("No documents found in current dataset")]
    NoDocumentsInDataset,

    /// Meeting identifier is missing, empty, absolute, traversal or otherwise
    /// not a safe single path segment.
    #[error("invalid SA3 meeting identifier {0:?}")]
    InvalidMeeting(String),

    /// No meeting identifier was supplied by options or index metadata.
    #[error("meeting identifier is required to build an SA3 contribution table")]
    MissingMeeting,

    /// Malformed options such as an empty company name or URL.
    #[error("invalid table options: {0}")]
    InvalidOptions(String),

    /// A sort specification names a column that is not a legacy table column.
    #[error("unknown sort column {0:?}")]
    UnknownSortColumn(String),

    /// A grouping column is unknown or not present in the available table
    /// columns.
    #[error("cannot group table by {0:?}: column is not available")]
    InvalidGroupColumn(String),

    /// Explicit output filename is empty or not a safe relative name.
    #[error("invalid output filename {0:?}")]
    InvalidPath(String),

    /// Output path containment check failed.
    #[error(transparent)]
    Path(#[from] PathError),

    /// Atomic filesystem write failed.
    #[error("failed to write table: {0}")]
    Fs(#[from] FsError),
}

/// Build a contribution table from typed rows and optional workbook headers.
///
/// `headers` is the legacy workbook column set. When supplied, it controls
/// which standard columns are included (exact legacy names) and whether the
/// exact `Source` column is present (otherwise
/// [`TableError::MissingSourceColumn`]). When `None`, all legacy standard
/// columns are considered available and the row struct's `source` field is
/// treated as an existing `Source` column.
///
/// The meeting comes from [`TableOptions::meeting`]. Use
/// [`build_contribution_table_from_index`] to fall back to
/// [`MeetingIndex::meeting`].
pub fn build_contribution_table(
    rows: &[Sa3Tdoc],
    headers: Option<&[String]>,
    options: &TableOptions,
    generated_at: DateTime<FixedOffset>,
) -> Result<ContributionTable, TableError> {
    build_internal(rows, headers, None, options, generated_at)
}

/// Build a contribution table from a [`MeetingIndex`], using its `headers`,
/// `rows` and (when `options.meeting` is unset) `meeting` metadata.
pub fn build_contribution_table_from_index(
    index: &MeetingIndex,
    options: &TableOptions,
    generated_at: DateTime<FixedOffset>,
) -> Result<ContributionTable, TableError> {
    build_internal(
        &index.rows,
        Some(&index.headers),
        index.meeting.as_deref(),
        options,
        generated_at,
    )
}

/// Convenience wrapper returning rendered Markdown directly.
pub fn render_contribution_markdown(
    rows: &[Sa3Tdoc],
    headers: Option<&[String]>,
    options: &TableOptions,
    generated_at: DateTime<FixedOffset>,
) -> Result<String, TableError> {
    Ok(build_contribution_table(rows, headers, options, generated_at)?.render_markdown())
}

fn build_internal(
    rows: &[Sa3Tdoc],
    headers: Option<&[String]>,
    index_meeting: Option<&str>,
    options: &TableOptions,
    generated_at: DateTime<FixedOffset>,
) -> Result<ContributionTable, TableError> {
    if rows.is_empty() {
        return Err(TableError::NoDocumentData);
    }

    if let Some(headers) = headers {
        if !headers.iter().any(|header| header == "Source") {
            return Err(TableError::MissingSourceColumn);
        }
    }

    let mut selected = select_rows(rows, &options.selection, &options.my_company)?;
    let columns = available_columns(headers);
    let sort_specs = resolve_sort_specs(&options.sort, headers)?;
    sort_rows_in_place(&mut selected, &sort_specs);

    let meeting_raw = options
        .meeting
        .as_deref()
        .or(index_meeting)
        .ok_or(TableError::MissingMeeting)?;
    let meeting = normalize_meeting_identifier(meeting_raw)
        .map_err(|_| TableError::InvalidMeeting(meeting_raw.to_owned()))?;

    let title = resolve_title(
        &options.selection,
        &options.my_company,
        options.context,
        options.title.as_deref(),
    );
    let meeting_https_path = resolve_meeting_https_path(options, &meeting)?;

    let (group_by, groups) = match options.group_by.as_deref() {
        Some(column) => {
            let canonical = resolve_column(column)
                .ok_or_else(|| TableError::InvalidGroupColumn(column.to_owned()))?;
            if !CONTRIBUTION_COLUMNS.contains(&canonical)
                || !columns.iter().any(|available| available == canonical)
            {
                return Err(TableError::InvalidGroupColumn(column.to_owned()));
            }
            let groups = build_groups(&selected, canonical);
            (Some(canonical.to_owned()), groups)
        }
        None => (None, Vec::new()),
    };

    Ok(ContributionTable {
        title,
        meeting,
        generated_at,
        filter_params: options.filter_params.clone(),
        ftp_server: options.ftp_server.clone(),
        meeting_https_path,
        total_contributions: selected.len(),
        columns,
        rows: selected,
        group_by,
        groups,
    })
}

fn select_rows(
    rows: &[Sa3Tdoc],
    selection: &TableSelection,
    my_company: &str,
) -> Result<Vec<Sa3Tdoc>, TableError> {
    let selected: Vec<Sa3Tdoc> = match selection {
        TableSelection::All => rows.to_vec(),
        TableSelection::Own => {
            if my_company.is_empty() {
                return Err(TableError::InvalidOptions(
                    "my_company must not be empty for own contributions".to_owned(),
                ));
            }
            rows.iter()
                .filter(|row| source_contains(&row.source, my_company))
                .cloned()
                .collect()
        }
        TableSelection::Others => {
            if my_company.is_empty() {
                return Err(TableError::InvalidOptions(
                    "my_company must not be empty for other contributions".to_owned(),
                ));
            }
            rows.iter()
                .filter(|row| !source_contains(&row.source, my_company))
                .cloned()
                .collect()
        }
        TableSelection::Company(company) => {
            if company.is_empty() {
                return Err(TableError::InvalidOptions(
                    "company name must not be empty".to_owned(),
                ));
            }
            rows.iter()
                .filter(|row| source_contains(&row.source, company))
                .cloned()
                .collect()
        }
    };

    if selected.is_empty() {
        return match selection {
            TableSelection::All => Err(TableError::NoDocumentsInDataset),
            TableSelection::Own => Err(TableError::NoDocumentsForCompany {
                company: my_company.to_owned(),
            }),
            TableSelection::Others => Err(TableError::NoDocumentsExcluding {
                company: my_company.to_owned(),
            }),
            TableSelection::Company(company) => Err(TableError::NoDocumentsForCompany {
                company: company.clone(),
            }),
        };
    }

    Ok(selected)
}

fn source_contains(source: &str, company: &str) -> bool {
    !source.is_empty()
        && !company.is_empty()
        && source.to_lowercase().contains(&company.to_lowercase())
}

fn resolve_title(
    selection: &TableSelection,
    my_company: &str,
    context: Option<TableContext>,
    title_override: Option<&str>,
) -> String {
    if let Some(title) = title_override.filter(|title| !title.is_empty()) {
        return title.to_owned();
    }

    match (selection, context) {
        (TableSelection::All, Some(TableContext::Filtered)) => "Filtered Contributions".to_owned(),
        (TableSelection::All, _) => "All Contributions".to_owned(),
        (TableSelection::Own, Some(TableContext::Filtered)) => {
            format!("{my_company} Own Contributions (from filtered results)")
        }
        (TableSelection::Own, Some(TableContext::AllDocuments)) => {
            format!("{my_company} Own Contributions (all documents)")
        }
        (TableSelection::Own, None) => format!("{my_company} Contributions"),
        (TableSelection::Others, Some(TableContext::Filtered)) => format!(
            "Other Companies' Contributions (from filtered results, excluding {my_company})"
        ),
        (TableSelection::Others, Some(TableContext::AllDocuments)) => {
            format!("Other Companies' Contributions (all documents, excluding {my_company})")
        }
        (TableSelection::Others, None) => {
            format!("Other Contributions (excluding {my_company})")
        }
        (TableSelection::Company(company), _) => format!("{company} Contributions"),
    }
}

fn resolve_meeting_https_path(options: &TableOptions, meeting: &str) -> Result<String, TableError> {
    if let Some(path) = options.meeting_https_path.as_deref() {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(TableError::InvalidOptions(
                "meeting_https_path must not be empty".to_owned(),
            ));
        }
        return Ok(trimmed.to_owned());
    }

    let base = normalize_remote_base(&options.base_path);
    let base = base.trim_end_matches('/');
    let relative = format!("{meeting}/Docs");
    let joined = if base.is_empty() {
        format!("/{relative}")
    } else {
        format!("{base}/{relative}")
    };
    Ok(format!("https://{}{joined}", options.ftp_server))
}

fn normalize_remote_base(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn available_columns(headers: Option<&[String]>) -> Vec<String> {
    match headers {
        Some(headers) => CONTRIBUTION_COLUMNS
            .iter()
            .filter(|column| headers.iter().any(|header| header == **column))
            .map(|column| (*column).to_owned())
            .collect(),
        None => CONTRIBUTION_COLUMNS
            .iter()
            .map(|column| (*column).to_owned())
            .collect(),
    }
}

fn resolve_column(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    LEGACY_COLUMNS
        .iter()
        .copied()
        .find(|column| column.to_lowercase() == lower)
}

fn header_matches(headers: Option<&[String]>, canonical: &str) -> bool {
    match headers {
        Some(headers) => {
            let lower = canonical.to_lowercase();
            headers.iter().any(|header| header.to_lowercase() == lower)
        }
        None => true,
    }
}

fn resolve_sort_specs(
    sort: &[SortColumn],
    headers: Option<&[String]>,
) -> Result<Vec<(&'static str, bool)>, TableError> {
    let mut resolved = Vec::new();
    for spec in sort {
        let canonical = resolve_column(&spec.column)
            .ok_or_else(|| TableError::UnknownSortColumn(spec.column.clone()))?;
        if header_matches(headers, canonical) {
            resolved.push((canonical, spec.descending));
        }
    }
    Ok(resolved)
}

fn sort_rows_in_place(rows: &mut [Sa3Tdoc], specs: &[(&str, bool)]) {
    if specs.is_empty() {
        return;
    }
    rows.sort_by(|left, right| {
        for &(column, descending) in specs {
            let ordering = compare_values(
                column_value(left, column),
                column_value(right, column),
                descending,
            );
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        Ordering::Equal
    });
}

fn compare_values(left: &str, right: &str, descending: bool) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            if descending {
                right.cmp(left)
            } else {
                left.cmp(right)
            }
        }
    }
}

fn build_groups(rows: &[Sa3Tdoc], column: &str) -> Vec<TableGroup> {
    let mut groups: Vec<TableGroup> = Vec::new();
    for row in rows {
        let value = column_value(row, column).to_owned();
        if let Some(group) = groups.iter_mut().find(|group| group.value == value) {
            group.rows.push(row.clone());
        } else {
            groups.push(TableGroup {
                value,
                rows: vec![row.clone()],
            });
        }
    }
    groups.sort_by(|left, right| compare_values(&left.value, &right.value, false));
    groups
}

fn column_value<'a>(row: &'a Sa3Tdoc, column: &str) -> &'a str {
    match column {
        "TDoc" => &row.tdoc,
        "Agenda item" => &row.agenda_item,
        "Spec" => &row.spec,
        "Title" => &row.title,
        "Source" => &row.source,
        "Type" => &row.doc_type,
        "Agenda item description" => &row.agenda_description,
        "Release" => &row.release,
        "Current Version" => &row.current_version,
        "Related WIs" => &row.related_wis,
        "TDoc Status" => &row.tdoc_status,
        "Comment" => &row.comment,
        "Status" => &row.status,
        _ => "",
    }
}

/// Format a timestamp for the Markdown `Generated on:` line (`YYYY-MM-DD
/// HH:MM:SS` in the timestamp's own offset).
pub fn format_table_timestamp(timestamp: DateTime<FixedOffset>) -> String {
    timestamp.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Format a timestamp for the default table filename (`YYYYMMDD_HHMMSS` in
/// the timestamp's own offset).
pub fn format_table_filename_timestamp(timestamp: DateTime<FixedOffset>) -> String {
    timestamp.format("%Y%m%d_%H%M%S").to_string()
}

/// Build the default table filename `{meeting}_table_{YYYYMMDD_HHMMSS}.md`.
///
/// The meeting identifier is validated with the shared SA3 single-segment
/// rules; traversal, absolute paths and unsafe characters are rejected with
/// [`TableError::InvalidMeeting`].
pub fn default_table_filename(
    meeting: &str,
    generated_at: DateTime<FixedOffset>,
) -> Result<String, TableError> {
    let meeting = normalize_meeting_identifier(meeting)
        .map_err(|_| TableError::InvalidMeeting(meeting.to_owned()))?;
    Ok(format!(
        "{meeting}_table_{}.md",
        format_table_filename_timestamp(generated_at)
    ))
}

/// Atomically write Markdown table content below `directory`.
///
/// `meeting` is always validated as a safe SA3 identifier. When `filename` is
/// `None`, the default `{meeting}_table_{YYYYMMDD_HHMMSS}.md` is used. An
/// explicit filename must consist solely of normal relative path components
/// (nested paths are allowed; absolute paths, `.`/`..` components, traversal
/// and trailing separators are rejected). Missing parent directories are
/// created and the write is atomic through `glue-core`.
pub fn save_markdown_table(
    directory: impl AsRef<Path>,
    markdown_content: &str,
    meeting: &str,
    filename: Option<&str>,
    generated_at: DateTime<FixedOffset>,
) -> Result<PathBuf, TableError> {
    let directory = directory.as_ref();
    let meeting = normalize_meeting_identifier(meeting)
        .map_err(|_| TableError::InvalidMeeting(meeting.to_owned()))?;

    let default_name;
    let filename = match filename {
        Some(filename) => filename,
        None => {
            default_name = format!(
                "{meeting}_table_{}.md",
                format_table_filename_timestamp(generated_at)
            );
            default_name.as_str()
        }
    };

    validate_output_filename(filename)?;
    let path = contained_join(directory, Path::new(filename))?;
    atomic_write_create_parents(&path, markdown_content.as_bytes())?;
    Ok(path)
}

fn validate_output_filename(filename: &str) -> Result<(), TableError> {
    if filename.is_empty() || filename.ends_with('/') {
        return Err(TableError::InvalidPath(filename.to_owned()));
    }
    let path = Path::new(filename);
    if path.is_absolute() {
        return Err(TableError::InvalidPath(filename.to_owned()));
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(TableError::InvalidPath(filename.to_owned()));
            }
        }
    }
    if !has_normal {
        return Err(TableError::InvalidPath(filename.to_owned()));
    }
    Ok(())
}

/// Render and save a [`ContributionTable`] under its default filename in
/// `directory`.
pub fn save_contribution_table(
    table: &ContributionTable,
    directory: impl AsRef<Path>,
) -> Result<PathBuf, TableError> {
    save_markdown_table(
        directory,
        &table.render_markdown(),
        &table.meeting,
        None,
        table.generated_at,
    )
}
