#![forbid(unsafe_code)]
//! Shared 3GPP layer: remote archive transports, release/filename rules,
//! tolerant workbook reading and generic source splitting.

pub mod filename;
pub mod release;
pub mod spec_ref;

pub use filename::{
    archive_format, duplicate_rank, entry_sort_key, is_duplicate_style_filename,
    is_spec_archive_suffix, parse_spec_filename, parse_version, version_of_archive_filename,
    ArchiveFilename, ArchiveFormat, EntrySortKey, ParsedVersion, VersionTuple,
};
pub use release::{
    parse_release_dir_letter, parse_release_dir_number, release_dir_letter, Release,
};
pub use spec_ref::{parse_document, validate_document_number, SpecRef, SpecRefError};
