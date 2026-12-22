//! Ported `spec_downloader` document selection, version-bearing download
//! selection, direct PDF-source discovery, safe archive preparation and
//! bounded archive processing.

pub mod archive;
pub mod convert;
pub mod jobs;
pub mod list;
pub mod pdf_source;
pub mod select;

pub use archive::{
    extract_spec, validate_zip, ArchiveError, ExtractedArchive, ZipLimits, ZipMemberInfo,
    DOC_SUFFIXES,
};
pub use convert::{
    find_executable_in_path, find_soffice_in_path, soffice_args, ConvertError, DocConverter,
    SofficeConverter, MAX_CONVERTER_OUTPUT_BYTES,
};
pub use jobs::{
    process_archive, ArchiveProcessor, ProcessOptions, ProcessResult, ProcessorError,
    ProcessorSummary, DEFAULT_CONVERSION_TIMEOUT,
};
pub use list::{
    collect_selection, parse_document_list, parse_documents_arg, parse_major_versions,
    parse_series_arg, DocumentListError, DocumentRequest, SeriesSelection,
};
pub use pdf_source::{
    archive_document_dir, archive_series_dir, discover_pdf_source, discover_pdf_source_with,
    is_pdf_snapshot_dir, list_names, PdfSource, ARCHIVE_ROOT, PDF_ROOT,
};
pub use select::{
    output_exists, select_downloads, select_versions, version_of, version_of_archive_filename,
};
