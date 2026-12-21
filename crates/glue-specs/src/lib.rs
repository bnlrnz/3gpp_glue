#![forbid(unsafe_code)]
//! Specs role: archive index, title catalog, search and fetch.

pub mod index;

pub use index::{
    build_entries, discover_archive_files, mark_versions, scan_archive_dir, static_url,
    ArchiveError, ArchiveFile, SpecEntry,
};
