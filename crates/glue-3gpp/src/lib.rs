#![forbid(unsafe_code)]
//! Shared 3GPP layer: remote archive transports, release/filename rules,
//! tolerant workbook reading and generic source splitting.

pub mod catalog;
pub mod catalog_source;
pub mod downloader;
pub mod filename;
pub mod release;
pub mod spec_ref;
pub mod transport;
pub mod workbook;

pub use catalog::{
    check_catalog, detect_series, display_title, merge_packaged_seed, merge_series_update,
    packaged_seed, parse_documents, parse_series, parse_series_page, parse_titles, update_catalog,
    Catalog, CatalogEntry, CatalogError, CatalogLoad, CatalogSelectionError,
    CatalogUpdateSelection, SelectionError, UpdateOutcome, ALL_SERIES,
};
pub use catalog_source::{
    series_url, series_url_with_template, validate_series, NativeTitleSource, TitlePageSource,
    DEFAULT_TITLE_SOURCE_BASE_URL, DEFAULT_TITLE_SOURCE_TIMEOUT, DEFAULT_TITLE_SOURCE_USER_AGENT,
    MAX_TITLE_PAGE_BYTES,
};
pub use filename::{
    archive_format, duplicate_rank, entry_sort_key, is_duplicate_style_filename,
    is_spec_archive_suffix, parse_spec_filename, parse_version, version_of_archive_filename,
    ArchiveFilename, ArchiveFormat, EntrySortKey, ParsedVersion, VersionTuple,
};
pub use release::{
    parse_release_dir_letter, parse_release_dir_number, release_dir_letter, Release,
};
pub use spec_ref::{parse_document, validate_document_number, SpecRef, SpecRefError};
pub use transport::{
    join_remote_path, normalize_remote_path, sha256_hex_bytes, sha256_hex_file, DownloadOptions,
    DownloadOutcome, DownloadStatus, NativeTransport, RemoteEntry, RemoteMetadata, RemoteTransport,
    RetryPolicy, SkipReason, TransportConfig, TransportEndpoint, TransportError,
};
pub use workbook::{
    read_first_sheet, CellValue, Row, Sheet, Workbook, WorkbookError, WorkbookLimits,
    DEFAULT_MAX_CELL_TEXT_LEN, DEFAULT_MAX_COLUMNS, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_ROWS,
    DEFAULT_MAX_SHEETS,
};
