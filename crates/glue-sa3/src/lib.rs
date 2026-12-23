#![forbid(unsafe_code)]
//! SA3 role: meeting index, filter AST/evaluator, tables and downloads.
//!
//! This crate provides the shared configuration/settings resolution, role
//! paths, typed meeting/TDoc/cached-index models, the legacy-compatible
//! read-only status manifest, archive listing, workbook parsing, filtering,
//! tables, downloads, the control store and the synchronous runtime facade
//! with typed operations and read-model APIs used by HTTP, CLI and MCP
//! adapters.

pub mod config;
pub mod control;
pub mod downloads;
pub mod filter;
pub mod index;
pub mod index_cache;
pub mod mcp;
pub mod meetings;
pub mod migrate;
pub mod model;
pub mod operations;
pub mod paths;
pub mod runtime;
pub mod status;
pub mod table;
pub mod workbook;

pub use config::{
    normalize_meeting_identifier, Sa3Settings, DEFAULT_BASE_PATH, DEFAULT_FTP_PORT,
    DEFAULT_FTP_SERVER, DEFAULT_MY_COMPANY, DEFAULT_SYNC_PATH, DEFAULT_TIMEOUT_SECS,
    INDEX_FILE_PREFIX, INDEX_FILE_SUFFIX,
};
pub use control::{sa3_migrations, ControlError, Sa3ControlStore, SA3_MIGRATIONS, SA3_SOURCE};
pub use downloads::{
    candidate_filenames, download_documents, execute_downloads, extract_tdoc_selection,
    plan_downloads, plan_downloads_from_index, plan_downloads_from_names, validate_tdoc_stem,
    DownloadItem, DownloadItemResult, DownloadItemStatus, DownloadListingEntry, DownloadPlan,
    DownloadPlanCounts, DownloadRequest, DownloadSummary, DownloadsError, DOCUMENT_EXTENSIONS,
    LEGACY_EXTENSIONS,
};
pub use index_cache::{
    cache_workbook_path, find_index_file, load_manifest, manifest_bytes, manifest_path,
    remove_cached_index, scan_manifests, IndexCache, IndexCacheError, IndexFileChoice,
    IndexLoadOutcome, IndexManifest, IndexSource, DEFAULT_MAX_INDEX_DOWNLOAD_BYTES,
    INDEX_FILE_HINTS, MANIFEST_FILE_SUFFIX, MANIFEST_SCHEMA_VERSION, MAX_MANIFEST_BYTES,
    MAX_ORIGINAL_FILENAME_BYTES,
};
pub use model::{CachedIndex, Sa3Error, Sa3Meeting, Sa3Tdoc, TdocRow};
pub use operations::{
    effective_search_limit, DocumentDownloadRequest, FetchOutcome, FetchRequest, FilterRowsOutcome,
    IndexOperationOutcome, RefreshMeetingsOutcome, RemoveIndexOutcome, Sa3OperationOutcome,
    Sa3OpsError, SavedTableOutcome, SearchOutcome, SearchRequest, SearchResult, TableRequest,
    DEFAULT_SEARCH_LIMIT, MAX_OPERATION_ERROR_CHARS, MAX_SEARCH_LIMIT, OP_DOWNLOADS, OP_INDEX_LOAD,
    OP_INDEX_REMOVE, OP_INDEX_UPLOAD, OP_MEETINGS_REFRESH, OP_TABLE_SAVE,
};
pub use paths::Sa3Paths;
pub use runtime::{
    bounded_message, Sa3Runtime, SelectedMeetingState, SA3_DOWNLOADS_RESOURCE,
    SA3_WORKBOOKS_RESOURCE,
};
pub use status::{
    collect_status, collect_typed_status, format_utc_iso, is_index_filename,
    meeting_from_index_filename, scan_cached_indexes, Sa3Counts, Sa3Data, Sa3Health,
    Sa3LatestOperation, Sa3Links, Sa3Manifest, Sa3SelectedMeeting, Sa3StatusManifest, Sa3TypedData,
    Sa3TypedHealth, Sa3TypedLinks, Sa3TypedStatus, SA3_CAPABILITIES, SA3_ROLE, SA3_STATUS_NAME,
    SA3_TYPED_CAPABILITIES, SA3_VERSION,
};
pub use table::{
    build_contribution_table, build_contribution_table_from_index, default_table_filename,
    format_table_filename_timestamp, format_table_timestamp, render_contribution_markdown,
    save_contribution_table, save_markdown_table, ContributionTable, SortColumn, TableContext,
    TableError, TableGroup, TableOptions, TableSelection, APPENDED_COLUMNS, CONTRIBUTION_COLUMNS,
};
