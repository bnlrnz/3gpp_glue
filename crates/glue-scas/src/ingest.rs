//! SCAS SQLite schema, document metadata and append-only ingestion writer (S3-02).
//!
//! This module ports the database-writing part of legacy
//! `text_extr.DatabaseBuilder` (and `MarkdownTable.doc_nr_nf_name`):
//!
//! - the three legacy core tables (`doc`, `test`, `test_to_doc`) are created
//!   with `CREATE TABLE IF NOT EXISTS`, so pre-existing databases keep their
//!   shape and data;
//! - document metadata is derived from the source filename using the legacy
//!   `.md` split, dash-separated version/doc-number rules, NF name map and
//!   dotted/3GPP version encodings;
//! - existing `doc_id` rows are skipped, except that changed metadata fields
//!   refresh the `doc` row while leaving tests untouched;
//! - new documents append test rows in section/testcase order with repeated
//!   section numbers suffixed `(2)`, `(3)`, ... and MD5 test ids over the
//!   legacy 13-field concatenation.
//!
//! Compatibility notes:
//!
//! - Values are stored with the same SQLite types as the Python writer:
//!   dotted (ETSI) versions store integer `release`/`mid_v`/`min_v`, while
//!   3GPP tokens store integer `release` and text `mid_v`/`min_v`. See
//!   [`SqlValue`].
//! - `source_name.split(".md")[0]` is reproduced literally: only the first
//!   `.md` marker is stripped. A filename without `.md` keeps its full name
//!   (and any other extension), which then participates in version parsing,
//!   matching legacy behavior.
//! - Legacy Python raises `IndexError` for a non-dotted 3GPP version token
//!   shorter than three characters. This module returns
//!   [`IngestError::InvalidVersion`] instead of panicking or aborting.
//!   Uppercase letters follow legacy `ord(c) - 87` and clamp to release 0.
//! - Statements are executed directly on the supplied connection without
//!   opening or committing a transaction. On a plain connection SQLite
//!   autocommits each statement (matching the legacy per-statement commits);
//!   inside a caller-owned transaction all writes remain part of that
//!   transaction, which S3-05 can use for atomic rebuilds.
//! - No files are opened for logging and nothing is printed. Structured
//!   warnings and legacy message strings are returned in [`IngestOutcome`] so
//!   S3-05/S3-10 can write them to the SCAS control log.

use std::fmt;
use std::path::Path;

use md5::{Digest, Md5};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::parser::{md_unescape, ScasDocument, ScasSection, ScasTestcase};

/// Legacy core schema statements used by `text_extr.DatabaseBuilder.print`.
pub const CORE_SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS doc(doc_id PRIMARY KEY, doc_number, nf_name, release, mid_v, min_v, UNIQUE(doc_id));
CREATE TABLE IF NOT EXISTS test(test_id PRIMARY KEY, section_nr, section_title, threat_refs, test_name, req_name, req_ref, req_desc, purpose, pre_conditions, exec_steps, exp_results, evidence_form, UNIQUE(test_id));
CREATE TABLE IF NOT EXISTS test_to_doc(doc_id, test_id, UNIQUE(doc_id, test_id));
";

/// Legacy `MarkdownTable.doc_nr_nf_name` lookup table (33 entries).
pub const NF_NAME_MAP: [(&str, &str); 33] = [
    ("33116", "MME"),
    ("33117", "General"),
    ("33129-1", "LI baseline"),
    ("33129-2", "LI embedded"),
    ("33216", "eNB"),
    ("33226", "IMS"),
    ("33250", "PGW"),
    ("33326", "NSSAAF"),
    ("33511", "gNB"),
    ("33512", "AMF"),
    ("33513", "UPF"),
    ("33514", "UDM"),
    ("33515", "SMF"),
    ("33516", "AUSF"),
    ("33517", "SEPP"),
    ("33518", "NRF"),
    ("33519", "NEF"),
    ("33520", "N3IWF"),
    ("33521", "NWDAF"),
    ("33522", "SCP"),
    ("33523", "split gNB"),
    ("33524", "Container"),
    ("33526", "MnF"),
    ("33527", "VirtNP3GPP"),
    ("33528", "PCF"),
    ("33529", "SMSF"),
    ("33530", "UDR"),
    ("33531", "CAPIF"),
    ("33537", "AKMA_AAnF"),
    ("33546", "NR Femto"),
    ("33547", "NR Femto SeGW"),
    ("33742", "spit_gNB (draft)"),
    ("33818", "VirtNP"),
];

/// Look up the legacy NF name for a stored `doc_number`, or `""` when unknown.
pub fn nf_name_for(doc_number: &str) -> &'static str {
    NF_NAME_MAP
        .iter()
        .find_map(|(number, name)| (*number == doc_number).then_some(*name))
        .unwrap_or("")
}

/// Errors returned by the SCAS ingestion writer.
#[derive(Debug, Error)]
pub enum IngestError {
    /// A SQLite operation failed.
    #[error("SCAS SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Opening the database file for [`ingest_document_file`] failed.
    #[error("failed to open SCAS database: {0}")]
    Database(#[from] glue_core::db::DbError),

    /// A version token could not be decoded with legacy slice semantics.
    #[error("invalid version token {version:?} in source name {source_name:?}: {reason}")]
    InvalidVersion {
        source_name: String,
        version: String,
        reason: &'static str,
    },
}

/// Optional metadata overrides passed to [`derive_doc_metadata`] and
/// [`ingest_document`], matching legacy `DatabaseBuilder(doc_meta=...)`.
///
/// Python truthiness quirks are preserved: empty `version`, `doc_number` and
/// `doc_id` strings fall back to filename-derived values, while an explicitly
/// present `nf_name` (even `Some("")`) suppresses the NF name map lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocMetadataInput {
    pub doc_number: Option<String>,
    pub nf_name: Option<String>,
    pub doc_id: Option<String>,
    pub version: Option<String>,
}

/// Short alias for [`DocMetadataInput`].
pub type DocMeta = DocMetadataInput;

/// A string-or-integer SQLite value.
///
/// The legacy schema has no declared column types, so Python's sqlite3 module
/// preserves whether a value was inserted as an integer or as text. This enum
/// represents that distinction for `mid_v`/`min_v` (and lets callers inspect
/// stored metadata without losing the legacy Python tuple types).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SqlValue {
    Integer(i64),
    Text(String),
}

impl SqlValue {
    /// Construct a text value.
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    /// Integer contents, if this is an integer value.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            Self::Text(_) => None,
        }
    }

    /// Text contents, if this is a text value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Integer(_) => None,
            Self::Text(value) => Some(value),
        }
    }
}

impl fmt::Display for SqlValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer(value) => write!(f, "{value}"),
            Self::Text(value) => write!(f, "'{value}'"),
        }
    }
}

impl From<&SqlValue> for Value {
    fn from(value: &SqlValue) -> Self {
        match value {
            SqlValue::Integer(number) => Self::Integer(*number),
            SqlValue::Text(text) => Self::Text(text.clone()),
        }
    }
}

fn sql_value(value: &SqlValue) -> Value {
    Value::from(value)
}

/// Fully derived document metadata, matching legacy `_doc_metadata` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocMetadata {
    pub doc_id: String,
    pub doc_number: String,
    pub nf_name: String,
    pub release: i64,
    pub mid_v: SqlValue,
    pub min_v: SqlValue,
    pub version: String,
}

/// Create the three legacy core tables if they do not exist.
///
/// Existing tables (including databases created by the legacy Python tool)
/// are left untouched because every statement uses `CREATE TABLE IF NOT
/// EXISTS`.
pub fn ensure_core_schema(conn: &Connection) -> Result<(), IngestError> {
    conn.execute_batch(CORE_SCHEMA_SQL)?;
    Ok(())
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|text| !text.is_empty())
}

/// Derive legacy document metadata from a legacy source filename and optional
/// overrides.
///
/// Reproduces `DatabaseBuilder._doc_metadata`:
///
/// ```text
/// name = source_name.split(".md")[0]
/// version = input.version or name.split("-")[-1]
/// doc_number = input.doc_number or "-".join(name.split("-")[:-1])
/// nf_name = input.nf_name if present else NF_NAME_MAP.get(doc_number, "")
/// doc_id = input.doc_id or name
/// ```
///
/// Dotted versions (`5.3.1`) produce integer `release`/`mid_v`/`min_v` (any
/// non-ASCII-digit or missing component is 0). Non-dotted 3GPP tokens
/// (`k10`, `100`, `020`) produce an integer `release` and text `mid_v`/`min_v`
/// taken from characters 2 and 3; non-digit first characters use
/// `ord(ch) - 87` clamped to 0. Tokens shorter than three characters return
/// [`IngestError::InvalidVersion`].
pub fn derive_doc_metadata(
    source_name: &str,
    input: &DocMetadataInput,
) -> Result<DocMetadata, IngestError> {
    let name = source_name.split(".md").next().unwrap_or(source_name);

    let version = match non_empty(&input.version) {
        Some(value) => value.to_owned(),
        None => name.rsplit('-').next().unwrap_or("").to_owned(),
    };
    let doc_number = match non_empty(&input.doc_number) {
        Some(value) => value.to_owned(),
        None => name
            .rsplit_once('-')
            .map(|(prefix, _)| prefix)
            .unwrap_or("")
            .to_owned(),
    };
    let nf_name = match &input.nf_name {
        Some(value) => value.clone(),
        None => nf_name_for(&doc_number).to_owned(),
    };
    let doc_id = match non_empty(&input.doc_id) {
        Some(value) => value.to_owned(),
        None => name.to_owned(),
    };

    let (release, mid_v, min_v) = if version.contains('.') {
        let parts: Vec<&str> = version.split('.').collect();
        let release = dotted_component(parts.first().copied(), source_name, &version)?;
        let mid_v = dotted_component(parts.get(1).copied(), source_name, &version)?;
        let min_v = dotted_component(parts.get(2).copied(), source_name, &version)?;
        (release, SqlValue::Integer(mid_v), SqlValue::Integer(min_v))
    } else {
        let chars: Vec<char> = version.chars().collect();
        if chars.len() < 3 {
            return Err(IngestError::InvalidVersion {
                source_name: source_name.to_owned(),
                version,
                reason: "3GPP version token must contain at least three characters",
            });
        }
        let release = if chars[0].is_ascii_digit() {
            i64::from(chars[0] as u32 - u32::from('0'))
        } else {
            let value = i64::from(chars[0] as u32) - 87;
            if value < 0 {
                0
            } else {
                value
            }
        };
        (
            release,
            SqlValue::Text(chars[1].to_string()),
            SqlValue::Text(chars[2].to_string()),
        )
    };

    Ok(DocMetadata {
        doc_id,
        doc_number,
        nf_name,
        release,
        mid_v,
        min_v,
        version,
    })
}

fn dotted_component(
    part: Option<&str>,
    source_name: &str,
    version: &str,
) -> Result<i64, IngestError> {
    let Some(part) = part else {
        return Ok(0);
    };
    if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
        return Ok(0);
    }
    part.parse::<i64>()
        .map_err(|_| IngestError::InvalidVersion {
            source_name: source_name.to_owned(),
            version: version.to_owned(),
            reason: "dotted version component is out of range",
        })
}

/// One row destined for the legacy `test` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRow {
    pub test_id: String,
    pub section_nr: String,
    pub section_title: String,
    pub threat_refs: String,
    pub test_name: String,
    pub req_name: String,
    pub req_ref: String,
    pub req_desc: String,
    pub purpose: String,
    pub pre_conditions: String,
    pub exec_steps: String,
    pub exp_results: String,
    pub evidence_form: String,
}

/// Compute the legacy MD5 test id for a row.
///
/// The digest input is the concatenation (no separators, UTF-8) of the empty
/// `test_id` slot followed by `section_nr`, `section_title`, `threat_refs`,
/// `test_name`, `req_name`, `req_ref`, `req_desc`, `purpose`,
/// `pre_conditions`, `exec_steps`, `exp_results` and `evidence_form`.
/// `row.test_id` itself is ignored.
pub fn legacy_test_id(row: &TestRow) -> String {
    let mut digest = Md5::new();
    digest.update(b""); // legacy test_id slot is empty before hashing
    digest.update(row.section_nr.as_bytes());
    digest.update(row.section_title.as_bytes());
    digest.update(row.threat_refs.as_bytes());
    digest.update(row.test_name.as_bytes());
    digest.update(row.req_name.as_bytes());
    digest.update(row.req_ref.as_bytes());
    digest.update(row.req_desc.as_bytes());
    digest.update(row.purpose.as_bytes());
    digest.update(row.pre_conditions.as_bytes());
    digest.update(row.exec_steps.as_bytes());
    digest.update(row.exp_results.as_bytes());
    digest.update(row.evidence_form.as_bytes());
    format!("{:x}", digest.finalize())
}

/// Which legacy "empty field" warning was emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyField {
    RequirementDescription,
    Purpose,
    PreConditions,
    ExecutionSteps,
    ExpectedResults,
    EvidenceForm,
}

impl EmptyField {
    fn legacy_message(self) -> &'static str {
        match self {
            Self::RequirementDescription => "empty requirement description.",
            Self::Purpose => "empty purpose.",
            Self::PreConditions => "empty pre-conditions.",
            Self::ExecutionSteps => "empty execution steps.",
            Self::ExpectedResults => "empty expected results.",
            Self::EvidenceForm => "empty format of evidence.",
        }
    }
}

/// Structured ingest warning whose [`fmt::Display`] matches the legacy log
/// message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IngestWarning {
    SectionMissing {
        nf_name: String,
        doc_id: String,
        section_nr: String,
        section_title: String,
    },
    TestNameWeird {
        nf_name: String,
        doc_id: String,
        section_nr: String,
        section_title: String,
        test_name: String,
    },
    EmptyField {
        nf_name: String,
        doc_id: String,
        section_nr: String,
        section_title: String,
        field: EmptyField,
    },
    AllFieldsEmpty {
        nf_name: String,
        doc_id: String,
        section_nr: String,
        section_title: String,
    },
    DuplicateTest {
        section_nr: String,
        section_title: String,
        test_id: String,
    },
}

impl fmt::Display for IngestWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SectionMissing {
                nf_name,
                doc_id,
                section_nr,
                section_title,
            } => write!(
                f,
                "{nf_name}: {doc_id}: [{section_nr}] {section_title}: section number missing or wrong, skipping..."
            ),
            Self::TestNameWeird {
                nf_name,
                doc_id,
                section_nr,
                section_title,
                test_name,
            } => write!(
                f,
                "{nf_name}: {doc_id}: [{section_nr}] {section_title}: test name is weird [{test_name}]"
            ),
            Self::EmptyField {
                nf_name,
                doc_id,
                section_nr,
                section_title,
                field,
            } => write!(
                f,
                "{nf_name}: {doc_id}: [{section_nr}] {section_title}: {}",
                field.legacy_message()
            ),
            Self::AllFieldsEmpty {
                nf_name,
                doc_id,
                section_nr,
                section_title,
            } => write!(
                f,
                "{nf_name}: {doc_id}: [{section_nr}] {section_title} seems to be empty, skipping..."
            ),
            Self::DuplicateTest {
                section_nr,
                section_title,
                ..
            } => write!(
                f,
                "Test [{section_nr}] {section_title} already in database, skipping..."
            ),
        }
    }
}

/// Result of [`ingest_document`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestOutcome {
    /// Metadata derived for the document.
    pub metadata: DocMetadata,
    /// True when the `doc_id` already existed and the document was skipped.
    pub existing_doc: bool,
    /// True when an existing `doc` row was refreshed with new metadata.
    pub metadata_updated: bool,
    /// Tests not already present in `test` (legacy `log_msg_collector` size).
    pub new_tests: usize,
    /// All testcase rows considered from the document, including skipped ones.
    pub total_tests: usize,
    /// Testcase rows skipped because their (suffixed) section number was too short.
    pub skipped_sections: usize,
    /// Ordered structured warnings/debug events from the write.
    pub warnings: Vec<IngestWarning>,
    /// Info log lines: final "New Document (...)" line followed by per-test
    /// lines (or the metadata-refresh line for an existing document).
    pub info_logs: Vec<String>,
}

#[derive(Debug, Clone)]
enum StoredField {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl StoredField {
    fn from_ref(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(number) => Self::Integer(number),
            ValueRef::Real(number) => Self::Real(number),
            ValueRef::Text(bytes) => Self::Text(String::from_utf8_lossy(bytes).into_owned()),
            ValueRef::Blob(bytes) => Self::Blob(bytes.to_vec()),
        }
    }

    fn matches_text(&self, expected: &str) -> bool {
        matches!(self, Self::Text(value) if value == expected)
    }

    fn matches_int(&self, expected: i64) -> bool {
        matches!(self, Self::Integer(value) if *value == expected)
    }

    fn matches_sql_value(&self, expected: &SqlValue) -> bool {
        match expected {
            SqlValue::Integer(value) => self.matches_int(*value),
            SqlValue::Text(value) => self.matches_text(value),
        }
    }
}

fn stored_row(row: &Row<'_>, index: usize) -> rusqlite::Result<StoredField> {
    Ok(StoredField::from_ref(row.get_ref(index)?))
}

fn python_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

fn format_stored_tuple(values: &[StoredField; 5]) -> String {
    let parts: Vec<String> = values
        .iter()
        .map(|value| match value {
            StoredField::Null => "None".to_owned(),
            StoredField::Integer(number) => number.to_string(),
            StoredField::Real(number) => format!("{number:?}"),
            StoredField::Text(text) => python_quote(text),
            StoredField::Blob(bytes) => format!("{bytes:?}"),
        })
        .collect();
    format!("({})", parts.join(", "))
}

fn format_metadata_tuple(metadata: &DocMetadata) -> String {
    format!(
        "({}, {}, {}, {}, {})",
        python_quote(&metadata.doc_number),
        python_quote(&metadata.nf_name),
        metadata.release,
        metadata.mid_v,
        metadata.min_v
    )
}

fn build_test_row(section: &ScasSection, testcase: &ScasTestcase) -> TestRow {
    TestRow {
        test_id: String::new(),
        section_nr: md_unescape(&section.section_nr),
        section_title: md_unescape(&section.section_title),
        threat_refs: md_unescape(&section.threat_refs),
        test_name: md_unescape(&testcase.test_name.replace("**", "")),
        req_name: md_unescape(&section.req_name),
        req_ref: md_unescape(&section.req_ref),
        req_desc: md_unescape(&section.req_desc),
        purpose: md_unescape(&testcase.purpose),
        pre_conditions: md_unescape(&testcase.pre_conditions),
        exec_steps: md_unescape(&testcase.exec_steps),
        exp_results: md_unescape(&testcase.exp_results),
        evidence_form: md_unescape(&testcase.evidence_form),
    }
}

fn insert_test(conn: &Connection, row: &TestRow) -> Result<(), IngestError> {
    conn.execute(
        "INSERT OR IGNORE INTO test VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            row.test_id,
            row.section_nr,
            row.section_title,
            row.threat_refs,
            row.test_name,
            row.req_name,
            row.req_ref,
            row.req_desc,
            row.purpose,
            row.pre_conditions,
            row.exec_steps,
            row.exp_results,
            row.evidence_form,
        ],
    )?;
    Ok(())
}

/// Ingest one parsed SCAS document into the legacy schema on `conn`.
///
/// The connection is not committed by this function; see the module docs for
/// autocommit and caller-transaction behavior. The schema is ensured first.
/// Existing documents are skipped after refreshing changed metadata; new
/// documents insert their `doc` row and then append eligible tests and
/// `test_to_doc` links in document order.
pub fn ingest_document(
    conn: &Connection,
    document: &ScasDocument,
    meta: &DocMetadataInput,
) -> Result<IngestOutcome, IngestError> {
    ensure_core_schema(conn)?;
    let metadata = derive_doc_metadata(&document.doc_file, meta)?;

    let existing = conn
        .query_row(
            "SELECT doc_number, nf_name, release, mid_v, min_v FROM doc WHERE doc_id = ?1",
            [metadata.doc_id.as_str()],
            |row| {
                Ok([
                    stored_row(row, 0)?,
                    stored_row(row, 1)?,
                    stored_row(row, 2)?,
                    stored_row(row, 3)?,
                    stored_row(row, 4)?,
                ])
            },
        )
        .optional()?;

    if let Some(stored) = existing {
        let matches = stored[0].matches_text(&metadata.doc_number)
            && stored[1].matches_text(&metadata.nf_name)
            && stored[2].matches_int(metadata.release)
            && stored[3].matches_sql_value(&metadata.mid_v)
            && stored[4].matches_sql_value(&metadata.min_v);
        let mut info_logs = Vec::new();
        if !matches {
            let line = format!(
                "{}: {}: updating document metadata {} -> {}",
                metadata.nf_name,
                metadata.doc_id,
                format_stored_tuple(&stored),
                format_metadata_tuple(&metadata)
            );
            conn.execute(
                "UPDATE doc SET doc_number=?1, nf_name=?2, release=?3, mid_v=?4, min_v=?5 WHERE doc_id=?6",
                params![
                    metadata.doc_number.as_str(),
                    metadata.nf_name.as_str(),
                    metadata.release,
                    sql_value(&metadata.mid_v),
                    sql_value(&metadata.min_v),
                    metadata.doc_id.as_str(),
                ],
            )?;
            info_logs.push(line);
        }
        return Ok(IngestOutcome {
            metadata,
            existing_doc: true,
            metadata_updated: !matches,
            new_tests: 0,
            total_tests: 0,
            skipped_sections: 0,
            warnings: Vec::new(),
            info_logs,
        });
    }

    conn.execute(
        "INSERT OR IGNORE INTO doc VALUES(?,?,?,?,?,?)",
        params![
            metadata.doc_id.as_str(),
            metadata.doc_number.as_str(),
            metadata.nf_name.as_str(),
            metadata.release,
            sql_value(&metadata.mid_v),
            sql_value(&metadata.min_v),
        ],
    )?;

    let nf_name = metadata.nf_name.clone();
    let doc_id = metadata.doc_id.clone();
    let mut old_section_nr = String::new();
    let mut test_counter: usize = 2;
    let mut warnings = Vec::new();
    let mut new_test_logs = Vec::new();
    let mut new_tests = 0usize;
    let mut total_tests = 0usize;
    let mut skipped_sections = 0usize;

    for section in &document.sections {
        for testcase in &section.testcases {
            total_tests += 1;
            let mut row = build_test_row(section, testcase);
            let raw_section_nr = row.section_nr.clone();
            if raw_section_nr == old_section_nr {
                old_section_nr = raw_section_nr;
                row.section_nr = format!("{}({test_counter})", row.section_nr);
                test_counter += 1;
            } else {
                old_section_nr = raw_section_nr;
                test_counter = 2;
            }

            if row.section_nr.chars().count() < 3 {
                skipped_sections += 1;
                warnings.push(IngestWarning::SectionMissing {
                    nf_name: nf_name.clone(),
                    doc_id: doc_id.clone(),
                    section_nr: row.section_nr.clone(),
                    section_title: row.section_title.clone(),
                });
                continue;
            }

            if row.test_name.chars().count() < 2 {
                warnings.push(IngestWarning::TestNameWeird {
                    nf_name: nf_name.clone(),
                    doc_id: doc_id.clone(),
                    section_nr: row.section_nr.clone(),
                    section_title: row.section_title.clone(),
                    test_name: row.test_name.clone(),
                });
            }

            let empty_fields = [
                (EmptyField::RequirementDescription, row.req_desc.is_empty()),
                (EmptyField::Purpose, row.purpose.is_empty()),
                (EmptyField::PreConditions, row.pre_conditions.is_empty()),
                (EmptyField::ExecutionSteps, row.exec_steps.is_empty()),
                (EmptyField::ExpectedResults, row.exp_results.is_empty()),
                (EmptyField::EvidenceForm, row.evidence_form.is_empty()),
            ];
            for (field, is_empty) in empty_fields {
                if is_empty {
                    warnings.push(IngestWarning::EmptyField {
                        nf_name: nf_name.clone(),
                        doc_id: doc_id.clone(),
                        section_nr: row.section_nr.clone(),
                        section_title: row.section_title.clone(),
                        field,
                    });
                }
            }

            if row.req_desc.is_empty()
                && row.purpose.is_empty()
                && row.pre_conditions.is_empty()
                && row.exec_steps.is_empty()
                && row.exp_results.is_empty()
                && row.evidence_form.is_empty()
            {
                warnings.push(IngestWarning::AllFieldsEmpty {
                    nf_name: nf_name.clone(),
                    doc_id: doc_id.clone(),
                    section_nr: row.section_nr.clone(),
                    section_title: row.section_title.clone(),
                });
                continue;
            }

            row.test_id = legacy_test_id(&row);
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM test WHERE test_id = ?1 LIMIT 1",
                    [row.test_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                warnings.push(IngestWarning::DuplicateTest {
                    section_nr: row.section_nr.clone(),
                    section_title: row.section_title.clone(),
                    test_id: row.test_id.clone(),
                });
            } else {
                new_tests += 1;
                new_test_logs.push(format!(
                    "{nf_name}: {doc_id}: [{}] {}",
                    row.section_nr, row.section_title
                ));
            }

            insert_test(conn, &row)?;
            conn.execute(
                "INSERT OR IGNORE INTO test_to_doc VALUES(?,?)",
                params![doc_id.as_str(), row.test_id.as_str()],
            )?;
        }
    }

    let mut info_logs = vec![format!(
        "{nf_name}: {doc_id}: New Document ({new_tests} new/modified tests of {total_tests} total tests)"
    )];
    info_logs.extend(new_test_logs);

    Ok(IngestOutcome {
        metadata,
        existing_doc: false,
        metadata_updated: false,
        new_tests,
        total_tests,
        skipped_sections,
        warnings,
        info_logs,
    })
}

/// Open `db_path` with the shared [`glue_core::db`] helper and ingest one
/// document.
///
/// This convenience is equivalent to opening a writable connection and calling
/// [`ingest_document`].
pub fn ingest_document_file(
    db_path: impl AsRef<Path>,
    document: &ScasDocument,
    meta: &DocMetadataInput,
) -> Result<IngestOutcome, IngestError> {
    let conn = glue_core::db::open(db_path)?;
    ingest_document(&conn, document, meta)
}
