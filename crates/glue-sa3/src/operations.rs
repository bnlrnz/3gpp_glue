//! SA3 typed operations, outcomes, read models and errors.
//!
//! Mutating/network operations are implemented on [`Sa3Runtime`] and persisted
//! as SA3 operation rows plus `"sa3"` events (operation kind on success,
//! `<kind>.failed` on failure with a bounded error message). Mutations are
//! serialized through cross-process
//! [`ResourceLock`](glue_core::lock::ResourceLock) resources exposed in
//! [`crate::runtime`].
//!
//! Read-only read models (`list_meetings`, `load_cached_index`,
//! `filter_options`, `filter_rows`, `build_table`, `search_tdocs`,
//! `fetch_tdoc`, `status`/`typed_status`) create no operation rows and take no
//! locks. Search and fetch work only over the selected/cached meeting index
//! and local downloads directory; they never contact the network.

use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Utc};
use glue_core::events::EventsError;
use glue_core::lock::LockError;
use glue_core::ops::OpsError;
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

use crate::config::normalize_meeting_identifier;
use crate::control::ControlError;
use crate::downloads::{
    self, DownloadRequest, DownloadSummary, DownloadsError, DOCUMENT_EXTENSIONS,
};
use crate::filter::{
    evaluate_filter_plan, evaluate_legacy_filter, parse_legacy_filter, FilterOptions, FilterPath,
};
use crate::index::MeetingIndex;
use crate::index_cache::{IndexCacheError, IndexLoadOutcome, IndexManifest};
use crate::meetings::{MeetingsError, SelectedMeeting};
use crate::model::{Sa3Error, Sa3Meeting, Sa3Tdoc};
use crate::runtime::{Sa3Runtime, SA3_DOWNLOADS_RESOURCE, SA3_WORKBOOKS_RESOURCE};
use crate::table::{
    build_contribution_table_from_index, save_markdown_table, ContributionTable, SortColumn,
    TableContext, TableError, TableOptions, TableSelection,
};

/// Operation/event kind for refreshing the SA3 meeting listing.
pub const OP_MEETINGS_REFRESH: &str = "sa3.meetings.refresh";
/// Operation/event kind for selecting a meeting and loading its index.
pub const OP_INDEX_LOAD: &str = "sa3.index.load";
/// Operation/event kind for saving a manual workbook upload.
pub const OP_INDEX_UPLOAD: &str = "sa3.index.upload";
/// Operation/event kind for removing a cached meeting index.
pub const OP_INDEX_REMOVE: &str = "sa3.index.remove";
/// Operation/event kind for filtered document downloads.
pub const OP_DOWNLOADS: &str = "sa3.downloads";
/// Operation/event kind for saving a rendered contribution table.
pub const OP_TABLE_SAVE: &str = "sa3.table.save";

/// Default number of search results returned when the request omits `limit`.
pub const DEFAULT_SEARCH_LIMIT: usize = 20;
/// Maximum number of search results accepted from a request.
pub const MAX_SEARCH_LIMIT: usize = 100;
/// Maximum characters retained in operation error rows/events.
pub const MAX_OPERATION_ERROR_CHARS: usize = 2048;

/// Typed errors from SA3 runtime operations and read models.
#[derive(Debug, Error)]
pub enum Sa3OpsError {
    /// SA3 runtime configuration error (including wrong role).
    #[error("SA3 runtime configuration error: {0}")]
    Config(String),

    /// A resource lock is held by another operation.
    #[error(
        "SA3 resource `{resource}` is locked by another operation{}",
        .existing_operation.map(|id| format!(" (operation {id})")).unwrap_or_default()
    )]
    Locked {
        resource: String,
        existing_operation: Option<i64>,
    },

    /// Cross-process lock acquisition failed.
    #[error(transparent)]
    Lock(#[from] LockError),

    /// Control database error.
    #[error(transparent)]
    Control(#[from] ControlError),

    /// Operation persistence error.
    #[error(transparent)]
    Ops(#[from] OpsError),

    /// Event log persistence error.
    #[error(transparent)]
    Events(#[from] EventsError),

    /// Meeting archive/listing/selection error.
    #[error(transparent)]
    Meetings(#[from] MeetingsError),

    /// Index cache error.
    #[error(transparent)]
    IndexCache(#[from] IndexCacheError),

    /// Cached index for an explicitly requested meeting is unavailable.
    #[error("cached meeting index for {meeting} is unavailable: {source}")]
    CachedIndexUnavailable {
        meeting: String,
        #[source]
        source: Box<IndexCacheError>,
    },

    /// Document download error.
    #[error(transparent)]
    Downloads(#[from] DownloadsError),

    /// Contribution table error.
    #[error(transparent)]
    Table(#[from] TableError),

    /// Shared SA3 domain error.
    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    /// JSON serialization error.
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    /// Filesystem error.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// State directory creation failed.
    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// No meeting is selected and no explicit meeting was supplied.
    #[error("no meeting is selected; select a meeting or pass an explicit meeting identifier")]
    NoSelectedMeeting,

    /// A requested TDoc id does not exist in the resolved meeting index.
    #[error("TDoc {id:?} was not found in meeting {meeting}")]
    TdocNotFound { id: String, meeting: String },

    /// Invalid operation argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Every selected document was missing or failed to download (legacy
    /// exception message).
    #[error("No documents could be downloaded from FTP server")]
    AllDownloadsFailed,

    /// The operation work panicked (caught and recorded as a failure).
    #[error("SA3 operation panicked: {0}")]
    Panicked(String),
}

/// Result of a typed SA3 operation together with its persisted operation id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3OperationOutcome<T> {
    /// Control-database operation row id.
    pub operation_id: i64,
    /// Typed operation outcome.
    pub outcome: T,
}

/// Outcome of a meeting listing refresh operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshMeetingsOutcome {
    /// Returned meetings (newest-first, limited by `limit`; `limit == 0` is all).
    pub meetings: Vec<Sa3Meeting>,
    /// Number of returned meetings.
    pub count: usize,
    /// Requested limit (`0` means all).
    pub limit: usize,
    /// Injected refresh timestamp.
    pub refreshed_at: DateTime<Utc>,
    /// True when a remote listing failure fell back to a cached list.
    pub fallback: bool,
    /// Most recent listing error, including a masked fallback error.
    pub last_error: Option<String>,
}

/// Outcome of selecting/loading or uploading a meeting index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexOperationOutcome {
    /// Resolved meeting folder and derived archive paths.
    pub meeting: Sa3Meeting,
    /// Canonical cached index filename.
    pub index_filename: String,
    /// Canonical local workbook path.
    pub workbook_path: PathBuf,
    /// Manifest describing the cached workbook.
    pub manifest: IndexManifest,
    /// Workbook headers verbatim.
    pub headers: Vec<String>,
    /// Number of loaded TDoc rows.
    pub row_count: usize,
    /// True when existing cached content was reused.
    pub cached: bool,
    /// True when the workbook was downloaded during this operation.
    pub downloaded: bool,
    /// True when remote access failed and the local cache was used.
    pub fallback: bool,
    /// True when this operation saved a manual upload.
    pub manual_upload: bool,
    /// Remote filename observed/used, when known.
    pub remote_filename: Option<String>,
    /// Remote mtime observed, when known.
    pub remote_mtime: Option<DateTime<Utc>>,
    /// Non-fatal warnings.
    pub warnings: Vec<String>,
    /// Remote error message that triggered a fallback, if any.
    pub last_error: Option<String>,
}

/// Outcome of removing a cached meeting index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveIndexOutcome {
    /// Normalized meeting identifier.
    pub meeting: String,
    /// True when a workbook or manifest file was removed.
    pub removed: bool,
    /// True when the removed meeting was the selected meeting.
    pub cleared_selection: bool,
}

/// Request for a filtered document download operation.
///
/// `meeting` defaults to the currently selected meeting. When `docs` is
/// supplied it is used verbatim (and `filter` is ignored); otherwise rows are
/// taken from the resolved meeting index, optionally filtered through the
/// legacy filter language.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DocumentDownloadRequest {
    /// Explicit meeting identifier; `None` uses the selected meeting.
    pub meeting: Option<String>,
    /// Explicit selected TDoc rows.
    pub docs: Option<Vec<Sa3Tdoc>>,
    /// Legacy filter text applied to the resolved index when `docs` is `None`.
    pub filter: Option<String>,
    /// Force re-download even when the destination looks unchanged.
    pub force: bool,
    /// Skip unchanged destinations when metadata matches (default true).
    pub skip_unchanged: bool,
    /// Optional per-file byte limit forwarded to the transport.
    pub max_bytes: Option<u64>,
}

impl Default for DocumentDownloadRequest {
    fn default() -> Self {
        Self {
            meeting: None,
            docs: None,
            filter: None,
            force: false,
            skip_unchanged: true,
            max_bytes: None,
        }
    }
}

/// Request controlling contribution table selection, filtering and rendering.
///
/// `meeting` defaults to the currently selected meeting. `filter` is applied
/// through the legacy filter language and also recorded as the Markdown
/// `Filter:` value; an absent filter renders `Filter: None`. `sort: None`
/// uses the legacy default sort. `filename` is used only by `save_table` and
/// is a safe relative path below the downloads directory (default:
/// `{meeting}_table_{timestamp}.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TableRequest {
    /// Explicit meeting identifier; `None` uses the selected meeting.
    pub meeting: Option<String>,
    /// Legacy filter text applied to the index before table selection.
    pub filter: Option<String>,
    /// Company selection mode.
    pub selection: TableSelection,
    /// Explicit title override; an empty title falls back to computed title.
    pub title: Option<String>,
    /// Legacy all/filtered title context.
    pub context: Option<TableContext>,
    /// Explicit sort keys; `None` uses the legacy default sort.
    pub sort: Option<Vec<SortColumn>>,
    /// Optional grouping column.
    pub group_by: Option<String>,
    /// Company name override; defaults to `settings.my_company`.
    pub my_company: Option<String>,
    /// Optional safe relative output filename below the downloads directory.
    pub filename: Option<String>,
}

impl TableRequest {
    /// Request for an explicit meeting.
    pub fn for_meeting(meeting: impl Into<String>) -> Self {
        Self {
            meeting: Some(meeting.into()),
            ..Self::default()
        }
    }

    /// Set the legacy filter text.
    pub fn with_filter(mut self, filter: impl Into<String>) -> Self {
        self.filter = Some(filter.into());
        self
    }

    /// Set the company selection.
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

    /// Set explicit sort keys.
    pub fn with_sort(mut self, sort: Vec<SortColumn>) -> Self {
        self.sort = Some(sort);
        self
    }

    /// Set the grouping column.
    pub fn with_group_by(mut self, column: impl Into<String>) -> Self {
        self.group_by = Some(column.into());
        self
    }

    /// Set the output filename used by `save_table`.
    pub fn with_filename(mut self, filename: impl Into<String>) -> Self {
        self.filename = Some(filename.into());
        self
    }
}

/// Result of evaluating a legacy filter over one meeting index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterRowsOutcome {
    /// Matching rows in original workbook order.
    pub rows: Vec<Sa3Tdoc>,
    /// Zero-based matching indices in original workbook order.
    pub indices: Vec<usize>,
    /// Evaluation strategy actually used.
    pub path: FilterPath,
}

/// Search request over a selected or cached meeting index (no network).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchRequest {
    /// Case-insensitive query text.
    pub query: String,
    /// Explicit meeting identifier; `None` searches the selected meeting.
    pub meeting: Option<String>,
    /// Maximum results; `None` defaults to 20 and values above 100 clamp to 100.
    pub limit: Option<usize>,
}

impl SearchRequest {
    /// Search request for `query` with default meeting/limit.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            meeting: None,
            limit: None,
        }
    }
}

/// One deterministic search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Legacy-compatible id: canonical TDoc (or `meeting#rowN` when blank).
    pub id: String,
    /// Legacy-compatible title (workbook `Title` cell).
    pub title: String,
    /// Deterministic metadata summary of non-empty TDoc fields.
    pub text: String,
    /// Public HTTPS download URL `{docs_url}/{tdoc}.zip` (or the Docs URL
    /// when the row has no TDoc).
    pub url: String,
    /// Resolved meeting folder.
    pub meeting: String,
    /// Canonical trimmed TDoc value.
    pub tdoc: String,
    /// Workbook `Source` cell.
    pub source: String,
    /// Workbook `Spec` cell.
    pub spec: String,
    /// Workbook `Agenda item` cell.
    pub agenda_item: String,
    /// Workbook `Type` cell (legacy key `type`).
    #[serde(rename = "type")]
    pub doc_type: String,
    /// Workbook `Release` cell.
    pub release: String,
    /// Workbook `Current Version` cell.
    pub current_version: String,
    /// Workbook `Related WIs` cell.
    pub related_wis: String,
    /// Workbook `TDoc Status` cell.
    pub tdoc_status: String,
}

/// Deterministic outcome of a search request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOutcome {
    /// Original query text.
    pub query: String,
    /// Resolved meeting searched.
    pub meeting: String,
    /// Effective result limit.
    pub limit: usize,
    /// Total matching rows before applying the limit.
    pub total_matches: usize,
    /// True when `total_matches` exceeds the returned results.
    pub truncated: bool,
    /// Matching results in deterministic rank/original-row order.
    pub results: Vec<SearchResult>,
}

/// Fetch request over a selected or cached meeting index (no network).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FetchRequest {
    /// TDoc id to fetch (case-insensitive trimmed match).
    pub id: String,
    /// Explicit meeting identifier; `None` uses the selected meeting.
    pub meeting: Option<String>,
}

impl FetchRequest {
    /// Fetch request for `id` with default meeting.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            meeting: None,
        }
    }
}

/// Result of fetching one TDoc metadata record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchOutcome {
    /// Canonical trimmed TDoc id.
    pub id: String,
    /// Workbook `Title` cell.
    pub title: String,
    /// Deterministic metadata summary of non-empty TDoc fields.
    pub text: String,
    /// Public HTTPS download URL `{docs_url}/{tdoc}.zip`.
    pub url: String,
    /// Resolved meeting folder.
    pub meeting: String,
    /// Canonical trimmed TDoc value.
    pub tdoc: String,
    pub source: String,
    pub spec: String,
    pub agenda_item: String,
    /// Workbook `Type` cell (legacy key `type`).
    #[serde(rename = "type")]
    pub doc_type: String,
    pub agenda_description: String,
    pub release: String,
    pub current_version: String,
    pub related_wis: String,
    pub tdoc_status: String,
    /// True when a local document file exists in the downloads directory.
    pub artifact_available: bool,
    /// First existing local document filename in legacy extension precedence.
    pub artifact_filename: Option<String>,
    /// Full local path of the first existing document file.
    pub artifact_path: Option<PathBuf>,
}

/// Outcome of saving a rendered contribution table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTableOutcome {
    /// Absolute/contained path of the saved Markdown file.
    pub path: PathBuf,
    /// Path relative to the downloads directory (or the full path fallback).
    pub filename: String,
    /// Normalized meeting identifier.
    pub meeting: String,
    /// Final table title.
    pub title: String,
    /// Number of rows in the table.
    pub total_contributions: usize,
    /// Injected table generation timestamp.
    pub generated_at: DateTime<FixedOffset>,
    /// Injected save timestamp.
    pub saved_at: DateTime<Utc>,
    /// Filter text recorded in the table header.
    pub filter_params: Option<String>,
}

impl Sa3Runtime {
    /// Returns the cached meeting list (possibly empty) without contacting the
    /// remote archive.
    pub fn cached_meetings(&self) -> Vec<Sa3Meeting> {
        self.archive().cached_meetings()
    }

    /// Most recent meeting-listing error (including a masked cache fallback).
    pub fn last_error(&self) -> Option<String> {
        self.archive().last_error()
    }

    /// Lists available meetings using legacy cache/fallback semantics.
    ///
    /// `limit == 0` returns all meetings; a non-zero limit truncates the
    /// newest-first list. Read-only: no operation row or lock is created.
    pub fn list_meetings(
        &self,
        use_cache: bool,
        limit: usize,
    ) -> Result<Vec<Sa3Meeting>, Sa3OpsError> {
        Ok(self.archive().list_meetings(use_cache, limit)?)
    }

    /// Loads a valid locally cached index without contacting the network.
    pub fn load_cached_index(&self, meeting: &str) -> Result<IndexLoadOutcome, Sa3OpsError> {
        let name = self.resolve_meeting_name(meeting)?;
        self.index_cache()
            .load_cached_index(&name)
            .map_err(|source| Sa3OpsError::CachedIndexUnavailable {
                meeting: name,
                source: Box::new(source),
            })
    }

    /// Returns legacy filter options for an explicit meeting or the selected
    /// meeting (no network, no operation row/lock).
    pub fn filter_options(&self, meeting: Option<&str>) -> Result<FilterOptions, Sa3OpsError> {
        let (_meeting, index) = self.resolve_read_index(meeting)?;
        Ok(FilterOptions::from_index(&index))
    }

    /// Evaluates a legacy filter string over an explicit or selected meeting
    /// index (no network, no operation row/lock).
    pub fn filter_rows(
        &self,
        meeting: Option<&str>,
        filter_text: &str,
    ) -> Result<FilterRowsOutcome, Sa3OpsError> {
        let (_meeting, index) = self.resolve_read_index(meeting)?;
        let plan = parse_legacy_filter(filter_text);
        let result = evaluate_filter_plan(&index.rows, &plan);
        let rows = result
            .rows(&index.rows)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        Ok(FilterRowsOutcome {
            rows,
            indices: result.indices,
            path: result.path,
        })
    }

    /// Builds a typed contribution table from the selected or cached index
    /// (no network, no operation row/lock).
    pub fn build_table(
        &self,
        request: &TableRequest,
        generated_at: DateTime<FixedOffset>,
    ) -> Result<ContributionTable, Sa3OpsError> {
        let (meeting, index) = self.resolve_read_index(request.meeting.as_deref())?;
        let rows = match request.filter.as_deref() {
            Some(filter) => evaluate_legacy_filter(&index.rows, filter).into_rows(&index.rows),
            None => index.rows.clone(),
        };
        let filtered_index = MeetingIndex {
            meeting: Some(meeting.clone()),
            name: index.name.clone(),
            filename: index.filename.clone(),
            headers: index.headers.clone(),
            rows,
        };
        let mut options = TableOptions::from_settings(self.settings());
        options.selection = request.selection.clone();
        options.title = request.title.clone();
        options.context = request.context;
        options.filter_params = request.filter.clone();
        if let Some(sort) = &request.sort {
            options.sort = sort.clone();
        }
        options.group_by = request.group_by.clone();
        if let Some(company) = &request.my_company {
            options.my_company = company.clone();
        }
        options.meeting = Some(meeting.clone());
        options.meeting_https_path = Some(self.settings().meeting_docs_https_url(&meeting)?);
        Ok(build_contribution_table_from_index(
            &filtered_index,
            &options,
            generated_at,
        )?)
    }

    /// Renders a contribution table as legacy-compatible Markdown.
    pub fn render_table_markdown(
        &self,
        request: &TableRequest,
        generated_at: DateTime<FixedOffset>,
    ) -> Result<String, Sa3OpsError> {
        Ok(self.build_table(request, generated_at)?.render_markdown())
    }

    /// Searches TDoc metadata in the selected or cached meeting index.
    ///
    /// Matching is case-insensitive across `TDoc`, `Title`, `Source`, `Spec`,
    /// `Agenda item`, `Agenda item description`, `Related WIs`, `Type`,
    /// `Release` and `TDoc Status`. Ranking is deterministic:
    /// 0 exact TDoc, 1 TDoc prefix, 2 TDoc substring, 3 Title prefix,
    /// 4 Title substring, 5 any other field substring; ties keep original row
    /// order. An empty/whitespace query yields no results. The effective limit
    /// is `None -> 20`, `Some(n) -> min(n, 100)`.
    pub fn search_tdocs(&self, request: &SearchRequest) -> Result<SearchOutcome, Sa3OpsError> {
        let (meeting, index) = self.resolve_read_index(request.meeting.as_deref())?;
        let query = request.query.trim();
        let limit = effective_search_limit(request.limit);
        if query.is_empty() {
            return Ok(SearchOutcome {
                query: request.query.clone(),
                meeting,
                limit,
                total_matches: 0,
                truncated: false,
                results: Vec::new(),
            });
        }
        let needle = query.to_lowercase();
        let docs_url = self.settings().meeting_docs_https_url(&meeting)?;
        let mut ranked: Vec<(u8, usize, SearchResult)> = Vec::new();
        for (row_index, row) in index.rows.iter().enumerate() {
            let Some(rank) = search_rank(row, &needle) else {
                continue;
            };
            let result = build_search_result(row, row_index, &meeting, &docs_url);
            ranked.push((rank, row_index, result));
        }
        ranked.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        let total_matches = ranked.len();
        let results = ranked
            .into_iter()
            .take(limit)
            .map(|(_, _, result)| result)
            .collect::<Vec<_>>();
        let truncated = total_matches > results.len();
        Ok(SearchOutcome {
            query: request.query.clone(),
            meeting,
            limit,
            total_matches,
            truncated,
            results,
        })
    }

    /// Fetches one TDoc metadata record from the selected or cached index.
    ///
    /// The id is matched case-insensitively after trimming. No network access
    /// is performed; local document availability is checked in the downloads
    /// directory using legacy extension precedence
    /// `.doc`, `.docx`, `.pdf`, `.zip`.
    pub fn fetch_tdoc(&self, request: &FetchRequest) -> Result<FetchOutcome, Sa3OpsError> {
        let id = request.id.trim();
        if id.is_empty() {
            return Err(Sa3OpsError::InvalidArgument(
                "fetch id must not be empty".to_owned(),
            ));
        }
        let (meeting, index) = self.resolve_read_index(request.meeting.as_deref())?;
        let Some(row) = index
            .rows
            .iter()
            .find(|row| row.tdoc.trim().eq_ignore_ascii_case(id))
        else {
            return Err(Sa3OpsError::TdocNotFound {
                id: request.id.clone(),
                meeting,
            });
        };
        let docs_url = self.settings().meeting_docs_https_url(&meeting)?;
        let tdoc = row.tdoc.trim().to_owned();
        let url = tdoc_url(&docs_url, &tdoc);
        let (artifact_filename, artifact_path) = find_cached_artifact(self.downloads_dir(), &tdoc);
        let artifact_available = artifact_filename.is_some();
        let text = metadata_summary(&meeting, row);
        Ok(FetchOutcome {
            id: tdoc.clone(),
            title: row.title.clone(),
            text,
            url,
            meeting,
            tdoc: tdoc.clone(),
            source: row.source.clone(),
            spec: row.spec.clone(),
            agenda_item: row.agenda_item.clone(),
            doc_type: row.doc_type.clone(),
            agenda_description: row.agenda_description.clone(),
            release: row.release.clone(),
            current_version: row.current_version.clone(),
            related_wis: row.related_wis.clone(),
            tdoc_status: row.tdoc_status.clone(),
            artifact_available,
            artifact_filename,
            artifact_path,
        })
    }

    /// Refreshes the meeting list from the remote archive as a persisted
    /// operation with the `sa3.workbooks` lock.
    pub fn refresh_meetings(
        &self,
        limit: usize,
        now: DateTime<Utc>,
    ) -> Result<Sa3OperationOutcome<RefreshMeetingsOutcome>, Sa3OpsError> {
        let params = json!({ "limit": limit, "requested_at": now });
        self.run_operation(
            OP_MEETINGS_REFRESH,
            SA3_WORKBOOKS_RESOURCE,
            &[SA3_WORKBOOKS_RESOURCE],
            &params,
            || {
                let meetings = self.archive().refresh_meetings(limit)?;
                let last_error = self.archive().last_error();
                let outcome = RefreshMeetingsOutcome {
                    count: meetings.len(),
                    meetings,
                    limit,
                    refreshed_at: now,
                    fallback: last_error.is_some(),
                    last_error,
                };
                let summary = serde_json::to_value(&outcome)?;
                Ok((outcome, summary))
            },
        )
    }

    /// Selects a meeting and loads its index as a persisted `sa3.index.load`
    /// operation under the `sa3.workbooks` lock. Updates the in-memory
    /// selected meeting state on success.
    pub fn select_meeting(
        &self,
        identifier: &str,
        now: DateTime<Utc>,
    ) -> Result<Sa3OperationOutcome<IndexOperationOutcome>, Sa3OpsError> {
        self.run_index_load(identifier, now)
    }

    /// Loads the index for a meeting identifier as a persisted
    /// `sa3.index.load` operation under the `sa3.workbooks` lock. Full folder
    /// names are used directly; bare identifiers resolve against the archive
    /// cache (or fabricate `TSGS3_<id>`). Updates selected state on success.
    pub fn load_index(
        &self,
        meeting: &str,
        now: DateTime<Utc>,
    ) -> Result<Sa3OperationOutcome<IndexOperationOutcome>, Sa3OpsError> {
        self.run_index_load(meeting, now)
    }

    /// Saves manually uploaded workbook bytes as the meeting cache entry as a
    /// persisted `sa3.index.upload` operation under the `sa3.workbooks` lock.
    /// Updates the selected index when the same meeting is selected.
    pub fn save_manual_upload(
        &self,
        meeting: &str,
        bytes: impl AsRef<[u8]>,
        original_filename: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Sa3OperationOutcome<IndexOperationOutcome>, Sa3OpsError> {
        let normalized = normalize_meeting_identifier(meeting)?;
        let bytes = bytes.as_ref();
        let params = json!({
            "meeting": normalized,
            "original_filename": original_filename,
            "bytes": bytes.len(),
            "requested_at": now,
        });
        self.run_operation(
            OP_INDEX_UPLOAD,
            SA3_WORKBOOKS_RESOURCE,
            &[SA3_WORKBOOKS_RESOURCE],
            &params,
            || {
                let selected = self.archive().select_meeting(&normalized)?;
                let load = self.index_cache().save_manual_upload(
                    &normalized,
                    bytes,
                    original_filename,
                    now,
                )?;
                self.refresh_selected_if_meeting(&normalized, &load);
                let outcome = index_outcome(&selected, &load);
                let summary = serde_json::to_value(&outcome)?;
                Ok((outcome, summary))
            },
        )
    }

    /// Removes the cached workbook and manifest for a meeting as a persisted
    /// `sa3.index.remove` operation under the `sa3.workbooks` lock. Clears the
    /// in-memory selection when it matches the removed meeting.
    pub fn remove_cached_index(
        &self,
        meeting: &str,
    ) -> Result<Sa3OperationOutcome<RemoveIndexOutcome>, Sa3OpsError> {
        let normalized = normalize_meeting_identifier(meeting)?;
        let params = json!({ "meeting": normalized });
        self.run_operation(
            OP_INDEX_REMOVE,
            SA3_WORKBOOKS_RESOURCE,
            &[SA3_WORKBOOKS_RESOURCE],
            &params,
            || {
                let removed = crate::index_cache::remove_cached_index(self.paths(), &normalized)?;
                let cleared_selection = self.clear_selected_if_meeting(&normalized);
                let outcome = RemoveIndexOutcome {
                    meeting: normalized.clone(),
                    removed,
                    cleared_selection,
                };
                let summary = serde_json::to_value(&outcome)?;
                Ok((outcome, summary))
            },
        )
    }

    /// Downloads selected/filtered meeting documents as a persisted
    /// `sa3.downloads` operation under the `sa3.downloads` lock.
    ///
    /// Zero successful downloads (`summary.all_failed`) are mapped to
    /// [`Sa3OpsError::AllDownloadsFailed`] with the legacy message, producing
    /// a failed operation plus `sa3.downloads.failed` event.
    pub fn download_documents(
        &self,
        request: &DocumentDownloadRequest,
    ) -> Result<Sa3OperationOutcome<DownloadSummary>, Sa3OpsError> {
        let meeting = match &request.meeting {
            Some(raw) => self.resolve_meeting_name(raw)?,
            None => self
                .selected_meeting()
                .map(|selected| selected.meeting.name)
                .ok_or(Sa3OpsError::NoSelectedMeeting)?,
        };
        let docs = match &request.docs {
            Some(docs) => docs.clone(),
            None => {
                let (_meeting, index) = self.resolve_read_index(Some(&meeting))?;
                match &request.filter {
                    Some(filter) => {
                        evaluate_legacy_filter(&index.rows, filter).into_rows(&index.rows)
                    }
                    None => index.rows.clone(),
                }
            }
        };
        // Validate the selection before creating an operation row.
        let _ = downloads::extract_tdoc_selection(&docs)?;
        let params = json!({
            "meeting": meeting,
            "document_count": docs.len(),
            "filter": request.filter,
            "force": request.force,
            "skip_unchanged": request.skip_unchanged,
            "max_bytes": request.max_bytes,
        });
        let download_request = DownloadRequest::from_settings(self.settings())
            .with_force(request.force)
            .with_skip_unchanged(request.skip_unchanged)
            .with_max_bytes(request.max_bytes);
        self.run_operation(
            OP_DOWNLOADS,
            SA3_DOWNLOADS_RESOURCE,
            &[SA3_DOWNLOADS_RESOURCE],
            &params,
            || {
                let summary = downloads::download_documents(
                    self.transport().as_ref(),
                    self.settings(),
                    &meeting,
                    &docs,
                    &download_request,
                )?;
                if summary.all_failed {
                    return Err(Sa3OpsError::AllDownloadsFailed);
                }
                let value = serde_json::to_value(&summary)?;
                Ok((summary, value))
            },
        )
    }

    /// Renders and saves a contribution table Markdown file as a persisted
    /// `sa3.table.save` operation under the `sa3.downloads` lock.
    ///
    /// The table is built/validated before creating the operation row. Output
    /// is confined below `settings.paths.downloads_dir`; `TableRequest::filename`
    /// is a safe relative filename (default `{meeting}_table_{timestamp}.md`).
    pub fn save_table(
        &self,
        request: &TableRequest,
        generated_at: DateTime<FixedOffset>,
        now: DateTime<Utc>,
    ) -> Result<Sa3OperationOutcome<SavedTableOutcome>, Sa3OpsError> {
        let table = self.build_table(request, generated_at)?;
        let params = json!({
            "meeting": table.meeting,
            "filter": request.filter,
            "filename": request.filename,
            "title": table.title,
            "generated_at": generated_at,
            "saved_at": now,
        });
        self.run_operation(
            OP_TABLE_SAVE,
            SA3_DOWNLOADS_RESOURCE,
            &[SA3_DOWNLOADS_RESOURCE],
            &params,
            || {
                let markdown = table.render_markdown();
                let path = save_markdown_table(
                    self.downloads_dir(),
                    &markdown,
                    &table.meeting,
                    request.filename.as_deref(),
                    generated_at,
                )?;
                let filename = path
                    .strip_prefix(self.downloads_dir())
                    .map(|relative| relative.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| path.display().to_string());
                let outcome = SavedTableOutcome {
                    path,
                    filename,
                    meeting: table.meeting.clone(),
                    title: table.title.clone(),
                    total_contributions: table.total_contributions,
                    generated_at,
                    saved_at: now,
                    filter_params: table.filter_params.clone(),
                };
                let summary = serde_json::to_value(&outcome)?;
                Ok((outcome, summary))
            },
        )
    }

    fn run_index_load(
        &self,
        identifier: &str,
        now: DateTime<Utc>,
    ) -> Result<Sa3OperationOutcome<IndexOperationOutcome>, Sa3OpsError> {
        let normalized = normalize_meeting_identifier(identifier)?;
        let params = json!({ "identifier": normalized, "requested_at": now });
        self.run_operation(
            OP_INDEX_LOAD,
            SA3_WORKBOOKS_RESOURCE,
            &[SA3_WORKBOOKS_RESOURCE],
            &params,
            || {
                let selected = self.archive().select_meeting(&normalized)?;
                let load = self.index_cache().load_selected_meeting(&selected, now)?;
                let outcome = index_outcome(&selected, &load);
                let summary = serde_json::to_value(&outcome)?;
                self.store_selected(selected, &load);
                Ok((outcome, summary))
            },
        )
    }

    fn resolve_meeting_name(&self, raw: &str) -> Result<String, Sa3OpsError> {
        let selected = self.archive().select_meeting(raw)?;
        Ok(selected.meeting.name)
    }

    fn resolve_read_index(
        &self,
        meeting: Option<&str>,
    ) -> Result<(String, MeetingIndex), Sa3OpsError> {
        match meeting {
            Some(raw) => {
                let name = self.resolve_meeting_name(raw)?;
                if let Some(state) = self.selected_state() {
                    if state.selection.meeting.name == name {
                        return Ok((name, state.index));
                    }
                }
                let loaded = self
                    .index_cache()
                    .load_cached_index(&name)
                    .map_err(|source| Sa3OpsError::CachedIndexUnavailable {
                        meeting: name.clone(),
                        source: Box::new(source),
                    })?;
                Ok((name, loaded.index))
            }
            None => {
                let state = self
                    .selected_state()
                    .ok_or(Sa3OpsError::NoSelectedMeeting)?;
                Ok((state.selection.meeting.name, state.index))
            }
        }
    }
}

/// Effective search limit (`None -> 20`, values clamped to `100`).
pub fn effective_search_limit(limit: Option<usize>) -> usize {
    match limit {
        None => DEFAULT_SEARCH_LIMIT,
        Some(limit) => limit.min(MAX_SEARCH_LIMIT),
    }
}

fn index_outcome(selected: &SelectedMeeting, load: &IndexLoadOutcome) -> IndexOperationOutcome {
    IndexOperationOutcome {
        meeting: selected.meeting.clone(),
        index_filename: selected.index_filename.clone(),
        workbook_path: load.workbook_path.clone(),
        manifest: load.manifest.clone(),
        headers: load.index.headers.clone(),
        row_count: load.index.rows.len(),
        cached: load.cached,
        downloaded: load.downloaded,
        fallback: load.fallback,
        manual_upload: load.manual_upload,
        remote_filename: load.remote_filename.clone(),
        remote_mtime: load.remote_mtime,
        warnings: load.warnings.clone(),
        last_error: load.last_error.clone(),
    }
}

fn search_rank(row: &Sa3Tdoc, needle: &str) -> Option<u8> {
    let tdoc = row.tdoc.to_lowercase();
    if tdoc == needle {
        return Some(0);
    }
    if tdoc.starts_with(needle) {
        return Some(1);
    }
    if tdoc.contains(needle) {
        return Some(2);
    }
    let title = row.title.to_lowercase();
    if title.starts_with(needle) {
        return Some(3);
    }
    if title.contains(needle) {
        return Some(4);
    }
    for field in [
        &row.source,
        &row.spec,
        &row.agenda_item,
        &row.agenda_description,
        &row.related_wis,
        &row.doc_type,
        &row.release,
        &row.tdoc_status,
    ] {
        if field.to_lowercase().contains(needle) {
            return Some(5);
        }
    }
    None
}

fn build_search_result(
    row: &Sa3Tdoc,
    row_index: usize,
    meeting: &str,
    docs_url: &str,
) -> SearchResult {
    let tdoc = row.tdoc.trim().to_owned();
    let id = if tdoc.is_empty() {
        format!("{meeting}#row{}", row_index + 1)
    } else {
        tdoc.clone()
    };
    SearchResult {
        id,
        title: row.title.clone(),
        text: metadata_summary(meeting, row),
        url: tdoc_url(docs_url, &tdoc),
        meeting: meeting.to_owned(),
        tdoc,
        source: row.source.clone(),
        spec: row.spec.clone(),
        agenda_item: row.agenda_item.clone(),
        doc_type: row.doc_type.clone(),
        release: row.release.clone(),
        current_version: row.current_version.clone(),
        related_wis: row.related_wis.clone(),
        tdoc_status: row.tdoc_status.clone(),
    }
}

fn tdoc_url(docs_url: &str, tdoc: &str) -> String {
    let base = docs_url.trim_end_matches('/');
    if tdoc.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{tdoc}.zip")
    }
}

fn metadata_summary(meeting: &str, row: &Sa3Tdoc) -> String {
    let fields = [
        ("Meeting", meeting),
        ("TDoc", row.tdoc.trim()),
        ("Title", row.title.trim()),
        ("Agenda item", row.agenda_item.trim()),
        ("Agenda item description", row.agenda_description.trim()),
        ("Spec", row.spec.trim()),
        ("Source", row.source.trim()),
        ("Type", row.doc_type.trim()),
        ("Release", row.release.trim()),
        ("Current Version", row.current_version.trim()),
        ("Related WIs", row.related_wis.trim()),
        ("TDoc Status", row.tdoc_status.trim()),
    ];
    fields
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(label, value)| format!("{label}: {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn find_cached_artifact(downloads_dir: &Path, tdoc: &str) -> (Option<String>, Option<PathBuf>) {
    let trimmed = tdoc.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
    {
        return (None, None);
    }
    for extension in DOCUMENT_EXTENSIONS {
        let filename = format!("{trimmed}{extension}");
        let path = downloads_dir.join(&filename);
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            if !metadata.file_type().is_symlink() && metadata.file_type().is_file() {
                return (Some(filename), Some(path));
            }
        }
    }
    (None, None)
}
