#![forbid(unsafe_code)]
//! SA3 role: meeting index, filter AST/evaluator, tables and downloads.
//!
//! This foundation module provides the shared configuration/settings
//! resolution, role paths, typed meeting/TDoc/cached-index models and the
//! legacy-compatible read-only status manifest. Later phases build archive
//! listing, workbook parsing, filtering, tables and downloads on these types.

pub mod config;
pub mod filter;
pub mod index;
pub mod meetings;
pub mod model;
pub mod paths;
pub mod status;
pub mod workbook;

pub use config::{
    normalize_meeting_identifier, Sa3Settings, DEFAULT_BASE_PATH, DEFAULT_FTP_PORT,
    DEFAULT_FTP_SERVER, DEFAULT_MY_COMPANY, DEFAULT_SYNC_PATH, DEFAULT_TIMEOUT_SECS,
    INDEX_FILE_PREFIX, INDEX_FILE_SUFFIX,
};
pub use model::{CachedIndex, Sa3Error, Sa3Meeting, Sa3Tdoc, TdocRow};
pub use paths::Sa3Paths;
pub use status::{
    collect_status, format_utc_iso, is_index_filename, meeting_from_index_filename,
    scan_cached_indexes, Sa3Counts, Sa3Data, Sa3Health, Sa3Links, Sa3Manifest, Sa3StatusManifest,
    SA3_CAPABILITIES, SA3_STATUS_NAME, SA3_VERSION,
};
