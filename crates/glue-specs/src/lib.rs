#![forbid(unsafe_code)]
//! Specs role: archive index, title catalog, search, fetch and sync
//! operations with persisted status/history and single-run locking.

pub mod config;
pub mod events;
pub mod fetch;
pub mod index;
pub mod migrate;
pub mod operations;
pub mod runtime;
pub mod search;
pub mod settings;
pub mod store;
pub mod sync;
pub mod watcher;

pub use events::{diff_events, normalize_spec_subject, ScanBaseline, SPECS_EVENT_SOURCE};
pub use fetch::{
    parse_fetch_documents, parse_fetch_documents_value, DocumentsInput, FetchInputError,
    FetchService, FetchState, FetchStatus, ReconcileSummary, SpecsOperations,
    RECONCILE_INTERRUPTED_ERROR,
};
pub use index::{
    build_entries, discover_archive_files, mark_versions, scan_archive_dir, static_url,
    ArchiveError, ArchiveFile, SpecEntry,
};
pub use operations::{
    specs_migrations, FetchHistoryEntry, FetchHistoryRecord, OperationStore, SpecsControlStore,
    SpecsOpsError, SpecsStoreError, SPECS_CATALOG_RESOURCE, SPECS_DOWNLOAD_RESOURCE,
    SPECS_MIGRATIONS,
};
pub use search::{score_entry, search_entries, search_entries_with, SearchOptions, DEFAULT_CUTOFF};
pub use settings::{
    filter_series_documents, group_documents_by_series, normalize_document_numbers,
    parse_release_filter, remote_archive_document_dir, remote_archive_series_dir,
    FetchFlagOverrides, FetchOptions, SpecsFetchSettings, DEFAULT_ARCHIVE_ROOT,
    DEFAULT_FETCH_TIMEOUT, DEFAULT_JOBS, DEFAULT_PDF_ROOT, MAX_OUTPUT_TAIL_CHARS,
};
pub use store::{
    CatalogStatus, IndexSnapshot, IndexStatus, ScanListener, ScanOutcome, ScanUpdate, SpecIndex,
    DEFAULT_SCAN_INTERVAL, MIN_SCAN_INTERVAL,
};
pub use sync::{discover_sync_documents, normalize_sync_documents};
pub use watcher::{scan_once, start_watcher, WatcherHandle};

pub use config::{
    EnvMap, SpecsSettings, SpecsSettingsError, DEFAULT_FETCH_TIMEOUT_SECS,
    DEFAULT_REMOTE_ARCHIVE_ROOT, DEFAULT_REMOTE_PDF_ROOT, DEFAULT_ROLE_FETCH_TIMEOUT,
    DEFAULT_SCAN_INTERVAL_SECS, DEFAULT_TRANSPORT_BASE_URL, ENV_CATALOG, ENV_DOWNLOADER,
    ENV_FETCH_TIMEOUT, ENV_NO_WATCHER, ENV_RELEASES, ENV_SCAN_INTERVAL, ENV_STATIC,
};
pub use runtime::{
    ensure_seed_catalog, merge_seed_catalog, CatalogSeedError, CatalogSeedOutcome,
    SpecsCatalogError, SpecsRuntime, SpecsRuntimeError,
};
