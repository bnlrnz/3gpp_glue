//! Ported `spec_downloader` document selection, version-bearing download
//! selection and direct PDF-source discovery rules.

pub mod list;
pub mod pdf_source;
pub mod select;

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
