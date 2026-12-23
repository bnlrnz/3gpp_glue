#![forbid(unsafe_code)]
//! SCAS role: ingestion, document IR adapters, schema/query/diff, ETSI/AIS/NESAS.

pub mod ais;
pub mod ais_ingest;
pub mod compare;
pub mod control;
pub mod db;
pub mod doc_convert;
pub mod docx;
pub mod edition;
pub mod etsi;
pub mod export;
pub mod helpers;
pub mod ingest;
pub mod ir;
pub mod matrix;
pub mod migrate;
pub mod model;
pub mod nesas;
pub mod nesas_lookup;
pub mod operations;
pub mod parser;
pub mod pdf;
pub mod rebuild;
pub mod render;
pub mod search;
pub mod status;
pub mod tables;
pub mod updates;
pub mod zip_ingest;

pub use db::{Capabilities, ScasDb, ScasError};
pub use edition::{
    build_version_chain, build_version_chain_from_family, family_tests_for_doc_number,
    load_edition, load_edition_for_doc, load_edition_for_doc_with_specs_base,
    load_edition_with_specs_base, match_rank, EditionDetail, FamilyTest, RenderedFields,
    RenderedTest, VersionChain, VersionChainEntry, VersionChainGroup, CURRENT_TEST_RANK,
};
pub use helpers::{
    doc_number_key, normalize_match, occurrence_matches, parse_section_nr, release_column,
    release_column_label, sanitize_attachment_filename, section_matches, spec_number_display,
    version_display, version_string,
};
pub use matrix::{
    family_detail, release_matrix, FamilyDetail, FamilyEdition, MatrixCell, MatrixFamily,
    ReleaseColumn, ReleaseMatrix,
};
pub use model::{AisDoc, AisField, AisLink, AisRefinement, AisSpan, Doc, DocFamily, ScasTest};
pub use render::{
    field_label, render_markdown, render_markdown_with_base, specs_search_link, specs_search_query,
    text_to_doc_link, DEFAULT_SPECS_BASE_URL, DIFF_FIELDS, FIELD_LABELS, MARKDOWN_FIELDS,
};
pub use status::{
    scas_health, scas_manifest, status_snapshot, ScasCounts, ScasHealth, ScasHealthResponse,
    ScasManifest, ScasManifestData, ScasManifestHealth, ScasManifestLinks, ScasPaths,
    StatusSnapshot,
};
pub use updates::{read_update_log, update_log_lines, DEFAULT_UPDATE_LOG_LINES};

pub use doc_convert::{
    convert_doc_to_docx, find_executable_in_path, soffice_docx_args, validate_legacy_doc_path,
    DocConvertError, DocxConverter, SofficeDocxConverter, MAX_CONVERTER_OUTPUT_BYTES,
};
pub use docx::{parse_docx, parse_docx_file, parse_docx_with_limits, DocxLimits};
pub use ir::{
    ais_field_from_tokens, classify_token_marks, collapse_ws, extract_heading_number,
    extract_verzeichnisse_versions, finalize_ir, is_preamble_label, plain_runs, split_label_value,
    AisFieldText, AisMarkedSpan, DocumentIr, DocumentMetadata, ExtractedField, IrBlock, IrError,
    IrRange, IrResult, IrSpan, IrTableCell, IrTableRow, PositionedLine, PositionedToken,
    RulingLine, RulingMark, VerzeichnisseRow, IR_SCHEMA_VERSION, KNOWN_FIELD_LABELS,
};
pub use pdf::{parse_pdf, parse_pdf_file, parse_pdf_with_limits, PdfLimits};
