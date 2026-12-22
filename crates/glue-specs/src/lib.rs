#![forbid(unsafe_code)]
//! Specs role: archive index, title catalog, search and fetch.

pub mod index;
pub mod search;
pub mod store;
pub mod watcher;

pub use index::{
    build_entries, discover_archive_files, mark_versions, scan_archive_dir, static_url,
    ArchiveError, ArchiveFile, SpecEntry,
};
pub use search::{score_entry, search_entries, search_entries_with, SearchOptions, DEFAULT_CUTOFF};
pub use store::{
    CatalogStatus, IndexSnapshot, IndexStatus, ScanOutcome, SpecIndex, DEFAULT_SCAN_INTERVAL,
    MIN_SCAN_INTERVAL,
};
pub use watcher::{scan_once, start_watcher, WatcherHandle};
