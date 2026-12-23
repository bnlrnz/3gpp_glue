//! SCAS debug table and Python test-stub exports (S3-03).
//!
//! This module ports the formatting/debug side of the legacy
//! `text_extr.py` tool (`OverviewTable`, `DetailsTable`, `AISTable`,
//! `PytestStub`, `wrap_text`) and the output behaviour of the `zip2tables.py`
//! / `zip2pyteststub.py` wrappers onto the typed [`ScasDocument`] tree from
//! [`crate::parser`].
//!
//! Formatting is pure: no filesystem access, no subprocesses and no output to
//! stdout/stderr. The legacy code used `print()` with `%s` interpolation and
//! did not escape table separators (`|`) or embedded newlines; that raw
//! behaviour is preserved byte-for-byte for representative documents.
//!
//! Legacy quirks intentionally retained:
//!
//! - `OverviewTable` is Confluence-flavoured, so its header uses `||...||`
//!   while its data rows still use single `|` separators.
//! - `DetailsTable` is Markdown-flavoured, prints `### <section>` and
//!   `|:------|:-----|` after the second entry, and ends every row with 40
//!   dashes plus a blank line.
//! - `AISTable` hardcodes the refinement id prefix `R_33.117_` and
//!   "Valid as of SCAS version" `16.7.0` (both marked `TODO` in the legacy
//!   source). [`ais_table`] keeps those exact defaults; use
//!   [`ais_table_with_defaults`] to supply real metadata.
//! - `PytestStub` derives `doc_num`, `version`, `nice_name` and
//!   `release_number` from the document filename, uses the legacy section
//!   number only for the output filename (so multiple test cases in one
//!   section map to the same path and later rows overwrite earlier ones when
//!   written in order), and wraps with Python `textwrap.fill` semantics
//!   (width 97, subsequent indent `#\t`).
//! - The legacy `zip2tables.py` wrapper wrote `<stem>_overview.md` and
//!   `<stem>_detail.md` from `-ot`/`-dt`, and `zip2pyteststub.py` wrote the
//!   files from `-p`. Zip extraction/conversion stays in the ingest and
//!   document-conversion modules; this module supplies the formatting and a
//!   path-contained writer for the generated stubs.

use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use crate::parser::{md_unescape, ScasDocument, ScasSection, ScasTestcase};

/// Default refinement id prefix used by the legacy `AISTable` printer.
///
/// The legacy code hardcoded `R_33.117_` with a `TODO` to keep the document
/// name; [`ais_table`] preserves that default for parity.
pub const LEGACY_AIS_REFINEMENT_PREFIX: &str = "R_33.117_";

/// Default "Valid as of SCAS version" value used by the legacy `AISTable`.
///
/// The legacy code hardcoded `16.7.0` with a `TODO`; [`ais_table`] preserves
/// that default for parity.
pub const LEGACY_AIS_VALID_AS_OF: &str = "16.7.0";

/// Width passed to Python `textwrap.fill` by the legacy `wrap_text`.
pub const WRAP_WIDTH: usize = 97;

/// Subsequent indent passed to Python `textwrap.fill` by legacy `wrap_text`.
pub const WRAP_SUBSEQUENT_INDENT: &str = "#\t";

/// Errors from table/test-stub formatting and output writing.
#[derive(Debug, Error)]
pub enum TableError {
    /// The document filename cannot be decomposed into the legacy
    /// `<doc_num>_<version>` (after stripping `.md` and replacing `-` with
    /// `_`).
    #[error("invalid SCAS document file name {0:?}: expected '<doc_num>-<version>[.md]'")]
    InvalidDocumentName(String),

    /// The version token has no release character.
    #[error("invalid SCAS document version {0:?}: missing release character")]
    InvalidVersion(String),

    /// A generated or supplied output path is not a safe relative path.
    #[error("invalid test stub output path {path:?}: {reason}")]
    InvalidOutputPath { path: PathBuf, reason: String },

    /// Lexical path containment rejected a relative path.
    #[error(transparent)]
    Path(#[from] glue_core::paths::PathError),

    /// Filesystem access failed while writing generated stubs.
    #[error("failed to write test stub path {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// One generated Python test stub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedStub {
    /// Path relative to the output root, e.g.
    /// `Rel_17/33511_gNB/test_33511_h00_4_2_1.py`.
    pub relative_path: PathBuf,
    /// Complete file contents, ending in a newline.
    pub contents: String,
}

/// Metadata used by the legacy `PytestStub` file layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PytestStubMetadata {
    /// Source document filename as written in the `# Source:` header.
    pub file_name: String,
    /// Legacy `doc_num` (`name.split("_")[0]`).
    pub doc_num: String,
    /// Legacy `version` (`name.split("_")[1]`).
    pub version: String,
    /// Legacy nice name looked up in [`doc_nice_name`] by `doc_num`.
    pub nice_name: String,
    /// Legacy release number `ord(version[0]) - 87`.
    pub release_number: i64,
}

impl PytestStubMetadata {
    /// Derive metadata from a document filename exactly like legacy
    /// `PytestStub.print`.
    ///
    /// The legacy derivation is:
    ///
    /// ```text
    /// name = file_name.split(".md")[0].replace("-", "_")
    /// doc_num = name.split("_")[0]
    /// version = name.split("_")[1]
    /// nice_name = doc_nr_nf_name.get(doc_num, "")
    /// release_number = ord(version[0]) - 87
    /// ```
    ///
    /// Malformed names return a typed error instead of raising an index
    /// error, and path separators in the derived components are rejected so a
    /// generated stub can never escape its output root.
    pub fn from_file_name(file_name: &str) -> Result<Self, TableError> {
        let stem = file_name.split(".md").next().unwrap_or("");
        let name = stem.replace('-', "_");
        let mut parts = name.split('_');
        let doc_num = parts.next().unwrap_or("");
        let version = parts.next().unwrap_or("");

        if doc_num.is_empty() || version.is_empty() {
            return Err(TableError::InvalidDocumentName(file_name.to_owned()));
        }
        validate_component(doc_num)
            .map_err(|_| TableError::InvalidDocumentName(file_name.to_owned()))?;
        validate_component(version)
            .map_err(|_| TableError::InvalidDocumentName(file_name.to_owned()))?;

        let release_char = version
            .chars()
            .next()
            .ok_or_else(|| TableError::InvalidVersion(version.to_owned()))?;
        let release_number = i64::from(release_char as u32) - 87;
        let nice_name = doc_nice_name(doc_num).unwrap_or("").to_owned();

        Ok(Self {
            file_name: file_name.to_owned(),
            doc_num: doc_num.to_owned(),
            version: version.to_owned(),
            nice_name,
            release_number,
        })
    }

    /// Legacy release folder name, `Rel_<release_number>`.
    pub fn release_folder(&self) -> String {
        format!("Rel_{}", self.release_number)
    }

    /// Legacy document folder: `doc_num` or `doc_num_nice_name`.
    pub fn folder(&self) -> String {
        if self.nice_name.is_empty() {
            self.doc_num.clone()
        } else {
            format!("{}_{}", self.doc_num, self.nice_name)
        }
    }
}

/// Legacy `MarkdownTable.doc_nr_nf_name` lookup.
pub fn doc_nice_name(doc_number: &str) -> Option<&'static str> {
    match doc_number {
        "33116" => Some("MME"),
        "33117" => Some("General"),
        "33129-1" => Some("LI baseline"),
        "33129-2" => Some("LI embedded"),
        "33216" => Some("eNB"),
        "33226" => Some("IMS"),
        "33250" => Some("PGW"),
        "33326" => Some("NSSAAF"),
        "33511" => Some("gNB"),
        "33512" => Some("AMF"),
        "33513" => Some("UPF"),
        "33514" => Some("UDM"),
        "33515" => Some("SMF"),
        "33516" => Some("AUSF"),
        "33517" => Some("SEPP"),
        "33518" => Some("NRF"),
        "33519" => Some("NEF"),
        "33520" => Some("N3IWF"),
        "33521" => Some("NWDAF"),
        "33522" => Some("SCP"),
        "33523" => Some("split gNB"),
        "33524" => Some("Container"),
        "33526" => Some("MnF"),
        "33527" => Some("VirtNP3GPP"),
        "33528" => Some("PCF"),
        "33529" => Some("SMSF"),
        "33530" => Some("UDR"),
        "33531" => Some("CAPIF"),
        "33537" => Some("AKMA_AAnF"),
        "33546" => Some("NR Femto"),
        "33547" => Some("NR Femto SeGW"),
        "33742" => Some("spit_gNB (draft)"),
        "33818" => Some("VirtNP"),
        _ => None,
    }
}

/// One generated SCAS table export file relative to an output root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedTableExport {
    /// Path relative to the output root, e.g. `33129-1-020_overview.md`.
    pub relative_path: PathBuf,
    /// Complete file contents.
    pub contents: String,
}

/// Legacy output file name for a single-document table export under `stem`.
///
/// The legacy `zip2tables.py` wrapper wrote `<stem>_overview.md` for `-ot`
/// and `<stem>_detail.md` for `-dt`. The AIS export had no wrapper filename
/// in the legacy scripts and uses `<stem>_ais.md` here.
///
/// `stem` must be a single safe path component (no separators, NUL, `.` or
/// `..`) so generated output cannot escape an output directory.
pub fn table_export_file_name(stem: &str, kind: ExportKind) -> Result<String, TableError> {
    if stem.is_empty() {
        return Err(TableError::InvalidOutputPath {
            path: PathBuf::from(stem),
            reason: "output stem is empty".to_owned(),
        });
    }
    validate_component(stem).map_err(|reason| TableError::InvalidOutputPath {
        path: PathBuf::from(stem),
        reason,
    })?;
    let suffix = match kind {
        ExportKind::OverviewTable => "overview",
        ExportKind::DetailsTable => "detail",
        ExportKind::AisTable => "ais",
    };
    Ok(format!("{stem}_{suffix}.md"))
}

/// One of the legacy `text_extr.py` table exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    /// `-ot` / `--overview_table` (Confluence flavour).
    OverviewTable,
    /// `-dt` / `--detailed_table` (Markdown flavour, details).
    DetailsTable,
    /// `-aist` / `--ais_table` (custom AIS layout).
    AisTable,
}

/// Render one of the single-document table exports.
pub fn render_export(document: &ScasDocument, kind: ExportKind) -> String {
    match kind {
        ExportKind::OverviewTable => overview_table(document),
        ExportKind::DetailsTable => details_table(document),
        ExportKind::AisTable => ais_table(document),
    }
}

/// Format the legacy `OverviewTable` (`text_extr.py -ot`).
pub fn overview_table(document: &ScasDocument) -> String {
    const ENTRIES: &[(&str, Option<&str>)] = &[
        ("Section", Some("section_nr")),
        ("Test Suite", Some("section_title")),
        ("Test Case", Some("test_name")),
        ("Interfaces", None),
        ("Description Status", None),
        ("Implementation Status", None),
        ("3GPP CR required", None),
        ("Status Change (Date, Initials)", None),
        ("Comments", None),
    ];

    let mut out = String::new();
    out.push_str("<!--- OverviewTable -->\n");
    out.push_str(
        "<!--- use confluence wiki syntax inside markdown macro when inserting in confluence -->\n",
    );

    out.push_str("||");
    for (index, (header, _)) in ENTRIES.iter().enumerate() {
        if index > 0 {
            out.push_str("||");
        }
        out.push_str(header);
    }
    out.push_str("||\n");

    for (section, testcase) in rows(document) {
        out.push('|');
        for (index, (header, key)) in ENTRIES.iter().enumerate() {
            if index > 0 {
                out.push('|');
            }
            match key {
                None => out.push('_'),
                Some(key) => {
                    let value = field_value(section, testcase, key);
                    if *header == "Section" {
                        out.push_str("[#");
                        out.push_str(value);
                        out.push(']');
                    } else {
                        out.push_str(value);
                    }
                }
            }
        }
        out.push_str("|\n");
    }
    out
}

/// Format the legacy `DetailsTable` (`text_extr.py -dt`).
pub fn details_table(document: &ScasDocument) -> String {
    const ENTRIES: &[(&str, Option<&str>)] = &[
        ("Section", Some("section_nr")),
        ("Section Title", Some("section_title")),
        ("Test Case", Some("test_name")),
        ("References", Some("req_ref")),
        ("Requirement Description", Some("req_desc")),
        ("Test Purpose", Some("purpose")),
        ("Reviewed Releases", None),
        ("BSI Description", None),
        ("Open Issues", None),
        ("Additional Test<br> Requirements", None),
        ("3GPP CR Suggestions", None),
        ("Lab/SW Requirements", None),
        ("Implementation Notes", None),
        ("Live Network Tracing", None),
    ];

    let mut out = String::new();
    out.push_str("<!--- DetailsTable -->\n");
    out.push_str(
        "<!--- use markdown syntax inside markdown macro when inserting in confluence -->\n",
    );

    for (section, testcase) in rows(document) {
        for (index, (header, key)) in ENTRIES.iter().enumerate() {
            if *header == "Section" {
                if let Some(key) = key {
                    out.push_str("### ");
                    out.push_str(field_value(section, testcase, key));
                    out.push('\n');
                }
            }
            if index == 1 {
                out.push_str("|:------|:-----|\n");
            }
            match key {
                None => {
                    out.push('|');
                    out.push_str(header);
                    out.push_str("|_|\n");
                }
                Some(key) => {
                    out.push('|');
                    out.push_str(header);
                    out.push('|');
                    out.push_str(field_value(section, testcase, key));
                    out.push_str("|\n");
                }
            }
        }
        out.push_str(&"-".repeat(40));
        out.push_str("\n\n");
    }
    out
}

/// Format the legacy `AISTable` (`text_extr.py -aist`) with its hardcoded
/// default prefix and version.
///
/// The legacy printer emits `R_33.117_<section_nr>` and `16.7.0`; see
/// [`ais_table_with_defaults`] for a parameterised variant.
pub fn ais_table(document: &ScasDocument) -> String {
    ais_table_with_defaults(
        document,
        LEGACY_AIS_REFINEMENT_PREFIX,
        LEGACY_AIS_VALID_AS_OF,
    )
}

/// Format the legacy `AISTable` with explicit refinement id prefix and
/// "Valid as of SCAS version" values.
///
/// `refinement_prefix` is prepended verbatim to the section number (the
/// legacy default is `R_33.117_`).
pub fn ais_table_with_defaults(
    document: &ScasDocument,
    refinement_prefix: &str,
    valid_as_of: &str,
) -> String {
    const ENTRIES: &[(&str, Option<&str>)] = &[
        ("Refinement ID", None),
        ("Section", Some("section_nr")),
        ("Section Title", Some("section_title")),
        ("Valid as of SCAS version", None),
        ("Test Case", Some("test_name")),
        ("Test Purpose", Some("purpose")),
        ("Procedure and execution steps", None),
        ("Pre-Condition", Some("pre_conditions")),
        ("Execution Steps", Some("exec_steps")),
        ("Expected Results", Some("exp_results")),
        ("Expected format of evidence", Some("evidence_form")),
    ];

    let mut out = String::new();
    out.push_str("<!--- AISTable -->\n");
    out.push_str(
        "<!--- use markdown syntax inside markdown macro when inserting in confluence -->\n",
    );

    for (section, testcase) in rows(document) {
        for (header, key) in ENTRIES {
            let value = match key {
                None => "_".to_owned(),
                Some(key) => md_unescape(field_value(section, testcase, key)),
            };

            if *header == "Section" {
                let _ = writeln!(out, "**{header} {value}** {}\n", section.section_title);
            } else if *header == "Section Title" {
                continue;
            } else if *header == "Refinement ID" {
                // Legacy TODO: document name is lost while conversion.
                let _ = writeln!(
                    out,
                    "#### {header} {refinement_prefix}{}\n",
                    section.section_nr
                );
            } else if *header == "Valid as of SCAS version" {
                // Legacy TODO: version is lost and hardcoded to 16.7.0.
                let _ = writeln!(out, "**{header}:** {valid_as_of}\n");
            } else if *header == "Test Case" || *header == "Test Purpose" {
                let _ = writeln!(out, "**{header}:** {value}\n");
            } else if *header == "Procedure and execution steps" {
                let _ = writeln!(out, "**{header}:**\n");
            } else {
                let _ = writeln!(out, "**{header}:**\n\n{value}\n");
            }
        }
        out.push_str(&"-".repeat(40));
        out.push_str("\n\n");
    }
    out
}

/// Format all Python test stubs for a document using `document.doc_file`.
///
/// Returns one [`GeneratedStub`] per test-case row in document order. See
/// [`pytest_stubs_for_file`] and [`pytest_stubs_with_metadata`] for callers
/// that already have the source filename or metadata.
pub fn pytest_stubs(document: &ScasDocument) -> Result<Vec<GeneratedStub>, TableError> {
    pytest_stubs_for_file(document, &document.doc_file)
}

/// Format all Python test stubs using an explicit source filename.
///
/// The filename is used both for the legacy metadata derivation and for the
/// `# Source:` header line.
pub fn pytest_stubs_for_file(
    document: &ScasDocument,
    file_name: &str,
) -> Result<Vec<GeneratedStub>, TableError> {
    let metadata = PytestStubMetadata::from_file_name(file_name)?;
    pytest_stubs_with_metadata(document, &metadata)
}

/// Format all Python test stubs using explicit metadata.
///
/// Legacy ordering is preserved: sections in document order and test cases in
/// section order. Because the legacy output filename depends only on the
/// section number, multiple test cases in the same section yield repeated
/// `relative_path` entries; writing them in order reproduces the legacy
/// overwrite behaviour.
pub fn pytest_stubs_with_metadata(
    document: &ScasDocument,
    metadata: &PytestStubMetadata,
) -> Result<Vec<GeneratedStub>, TableError> {
    validate_component(&metadata.doc_num).map_err(|reason| TableError::InvalidOutputPath {
        path: PathBuf::from(&metadata.doc_num),
        reason,
    })?;
    validate_component(&metadata.version).map_err(|reason| TableError::InvalidOutputPath {
        path: PathBuf::from(&metadata.version),
        reason,
    })?;
    validate_component(&metadata.nice_name).map_err(|reason| TableError::InvalidOutputPath {
        path: PathBuf::from(&metadata.nice_name),
        reason,
    })?;

    let release_folder = metadata.release_folder();
    let folder = metadata.folder();
    let mut stubs = Vec::new();

    for (section, testcase) in rows(document) {
        let section_file = section.section_nr.replace('.', "_");
        validate_component(&section_file).map_err(|reason| TableError::InvalidOutputPath {
            path: PathBuf::from(&section_file),
            reason,
        })?;

        let relative_path = PathBuf::from(&release_folder).join(&folder).join(format!(
            "test_{}_{}_{}.py",
            metadata.doc_num, metadata.version, section_file
        ));

        let contents = render_pytest_stub(metadata, section, testcase);
        stubs.push(GeneratedStub {
            relative_path,
            contents,
        });
    }
    Ok(stubs)
}

/// Write generated stubs under `root` in order.
///
/// Every relative path is validated lexically with
/// [`glue_core::paths::contained_join`] before any write, and existing path
/// components are checked so symlinks inside `root` cannot redirect a write
/// outside the output root. Returns the written paths in input order.
/// Duplicate relative paths overwrite earlier files, matching legacy
/// `PytestStub.print`.
pub fn write_pytest_stubs(
    root: &Path,
    stubs: &[GeneratedStub],
) -> Result<Vec<PathBuf>, TableError> {
    let files: Vec<(&Path, &str)> = stubs
        .iter()
        .map(|stub| (stub.relative_path.as_path(), stub.contents.as_str()))
        .collect();
    write_generated_files(root, &files)
}

/// Write generated table export files under `root` in order.
///
/// Relative paths and existing path components receive the same containment
/// and symlink checks as [`write_pytest_stubs`]; all paths are validated
/// before any file is written. Existing target files are overwritten
/// deterministically.
pub fn write_table_exports(
    root: &Path,
    exports: &[GeneratedTableExport],
) -> Result<Vec<PathBuf>, TableError> {
    let files: Vec<(&Path, &str)> = exports
        .iter()
        .map(|export| (export.relative_path.as_path(), export.contents.as_str()))
        .collect();
    write_generated_files(root, &files)
}

fn write_generated_files(root: &Path, files: &[(&Path, &str)]) -> Result<Vec<PathBuf>, TableError> {
    let mut targets = Vec::with_capacity(files.len());
    for (relative_path, _) in files {
        let target = glue_core::paths::contained_join(root, relative_path)?;
        validate_relative_path(relative_path)?;
        targets.push(target);
    }

    fs::create_dir_all(root).map_err(|source| TableError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let canonical_root = fs::canonicalize(root).map_err(|source| TableError::Io {
        path: root.to_path_buf(),
        source,
    })?;

    let mut written = Vec::with_capacity(files.len());
    for ((relative_path, contents), target) in files.iter().copied().zip(targets) {
        let mut current = root.to_path_buf();
        let mut components = relative_path.components().peekable();
        while let Some(component) = components.next() {
            match component {
                Component::CurDir => continue,
                Component::Normal(part) => {
                    current.push(part);
                    if components.peek().is_some() {
                        ensure_safe_dir(&current)?;
                    }
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(TableError::InvalidOutputPath {
                        path: relative_path.to_path_buf(),
                        reason: "path contains an unsafe component".to_owned(),
                    });
                }
            }
        }

        let parent = target.parent().unwrap_or(root);
        let canonical_parent = fs::canonicalize(parent).map_err(|source| TableError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        if !canonical_parent.starts_with(&canonical_root) {
            return Err(TableError::InvalidOutputPath {
                path: relative_path.to_path_buf(),
                reason: "path escapes the output root".to_owned(),
            });
        }

        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(TableError::InvalidOutputPath {
                    path: relative_path.to_path_buf(),
                    reason: "target is a symlink".to_owned(),
                });
            }
            Ok(metadata) if metadata.is_dir() => {
                return Err(TableError::InvalidOutputPath {
                    path: relative_path.to_path_buf(),
                    reason: "target is a directory".to_owned(),
                });
            }
            Ok(_) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(TableError::Io {
                    path: target,
                    source,
                });
            }
        }

        fs::write(&target, contents).map_err(|source| TableError::Io {
            path: target.clone(),
            source,
        })?;
        written.push(target);
    }
    Ok(written)
}

/// Legacy `wrap_text`: `textwrap.fill` each `\n`-separated line at width 97
/// with subsequent indent `#\t`, then join with `\n`.
pub fn wrap_text(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let chunks = split_chunks(&munge_whitespace(line));
            let lines = wrap_chunks(chunks, WRAP_WIDTH, WRAP_SUBSEQUENT_INDENT);
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn rows(document: &ScasDocument) -> impl Iterator<Item = (&ScasSection, &ScasTestcase)> {
    document.sections.iter().flat_map(|section| {
        section
            .testcases
            .iter()
            .map(move |testcase| (section, testcase))
    })
}

fn field_value<'a>(section: &'a ScasSection, testcase: &'a ScasTestcase, key: &str) -> &'a str {
    match key {
        "section_nr" => &section.section_nr,
        "section_title" => &section.section_title,
        "req_name" => &section.req_name,
        "req_ref" => &section.req_ref,
        "req_desc" => &section.req_desc,
        "threat_refs" => &section.threat_refs,
        "header" => &testcase.header,
        "test_name" => &testcase.test_name,
        "purpose" => &testcase.purpose,
        "pre_conditions" => &testcase.pre_conditions,
        "exec_steps" => &testcase.exec_steps,
        "exp_results" => &testcase.exp_results,
        "evidence_form" => &testcase.evidence_form,
        _ => "",
    }
}

fn render_pytest_stub(
    metadata: &PytestStubMetadata,
    section: &ScasSection,
    testcase: &ScasTestcase,
) -> String {
    let mut out = String::new();
    out.push_str("#!/usr/bin/python3\n");
    out.push('\n');
    out.push_str("from pytest import skip\n");
    out.push('\n');
    let _ = writeln!(out, "# Function: {}", wrap_text(&metadata.nice_name));
    let _ = writeln!(out, "# Source: {}", wrap_text(&metadata.file_name));
    let _ = writeln!(out, "# Section: {}", wrap_text(&section.section_nr));
    let _ = writeln!(out, "# Title: {}", wrap_text(&section.section_title));

    let purpose = replace_stub_breaks(&testcase.purpose);
    let _ = writeln!(out, "# Purpose:\n# {}", wrap_text(&purpose));
    out.push_str("#\n");
    out.push_str("# Execution Steps:\n");
    out.push_str("# ----------------\n");
    let steps = replace_stub_breaks(&testcase.exec_steps);
    let _ = writeln!(out, "# {}", wrap_text(&steps));
    out.push_str("#\n");
    out.push_str("# Expected Results:\n");
    out.push_str("# ----------------\n");
    let results = replace_stub_breaks(&testcase.exp_results);
    let _ = writeln!(out, "# {}", wrap_text(&results));
    out.push('\n');
    out.push('\n');

    let test_name = sanitize_test_name(&testcase.test_name);
    if test_name.is_empty() {
        let section_nr = section
            .section_nr
            .replace('.', "_")
            .replace('*', "")
            .replace(['-', '/'], "_");
        let _ = writeln!(
            out,
            "def test_{}_{}_{}():",
            metadata.doc_num, metadata.version, section_nr
        );
        if testcase.exec_steps.is_empty() {
            out.push_str("\tskip('Missing test case name, missing steps...')\n");
        } else {
            out.push_str("\tskip('Missing test case name...')\n");
        }
    } else {
        let _ = writeln!(
            out,
            "def test_{}_{}_{}():",
            metadata.doc_num, metadata.version, test_name
        );
        out.push_str("\tskip('Not implemented...')\n");
    }
    out
}

fn replace_stub_breaks(value: &str) -> String {
    value
        .replace("<br><br>  ", "\n# ")
        .replace("<br><br> ", "\n# ")
}

fn sanitize_test_name(value: &str) -> String {
    let value = value.replace(' ', "_").replace("\\*", "_STAR");
    value
        .replace('*', "")
        .replace(['-', '/'], "_")
        .replace('\u{00ad}', "")
        .replace("__", "_")
}

fn validate_component(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Ok(());
    }
    if value == "." || value == ".." {
        return Err("path component is '.' or '..'".to_owned());
    }
    if value.contains('/') || value.contains('\\') || value.contains('\0') {
        return Err("path component contains a path separator or NUL".to_owned());
    }
    Ok(())
}

fn validate_relative_path(path: &Path) -> Result<(), TableError> {
    let mut last_is_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => last_is_normal = true,
            Component::CurDir => last_is_normal = false,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(TableError::InvalidOutputPath {
                    path: path.to_path_buf(),
                    reason: "path contains an unsafe component".to_owned(),
                });
            }
        }
    }
    if !last_is_normal {
        return Err(TableError::InvalidOutputPath {
            path: path.to_path_buf(),
            reason: "path must name a file".to_owned(),
        });
    }
    Ok(())
}

fn ensure_safe_dir(path: &Path) -> Result<(), TableError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(TableError::InvalidOutputPath {
            path: path.to_path_buf(),
            reason: "parent path component is a symlink".to_owned(),
        }),
        Ok(metadata) if !metadata.is_dir() => Err(TableError::InvalidOutputPath {
            path: path.to_path_buf(),
            reason: "parent path component is not a directory".to_owned(),
        }),
        Ok(_) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => fs::create_dir(path)
            .map_err(|source| TableError::Io {
                path: path.to_path_buf(),
                source,
            }),
        Err(source) => Err(TableError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn is_python_whitespace(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\u{000b}' | '\u{000c}' | '\r' | ' ')
}

fn expand_tabs(text: &str, tabsize: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut column = 0usize;
    for ch in text.chars() {
        if ch == '\t' {
            let spaces = tabsize - (column % tabsize);
            for _ in 0..spaces {
                out.push(' ');
            }
            column += spaces;
        } else if ch == '\n' || ch == '\r' {
            out.push(ch);
            column = 0;
        } else {
            out.push(ch);
            column += 1;
        }
    }
    out
}

fn munge_whitespace(text: &str) -> String {
    expand_tabs(text, 8)
        .chars()
        .map(|ch| if is_python_whitespace(ch) { ' ' } else { ch })
        .collect()
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_letter(ch: char) -> bool {
    ch.is_alphabetic() || ch == '_'
}

fn is_word_punct(ch: char) -> bool {
    is_word_char(ch) || matches!(ch, '!' | '"' | '\'' | '&' | '.' | ',' | '?')
}

fn split_chunks(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut chunks = Vec::new();
    let mut index = 0usize;

    while index < chars.len() {
        if is_python_whitespace(chars[index]) {
            let start = index;
            while index < chars.len() && is_python_whitespace(chars[index]) {
                index += 1;
            }
            chunks.push(chars[start..index].iter().collect());
            continue;
        }

        if chars[index] == '-' {
            let run_start = index;
            while index < chars.len() && chars[index] == '-' {
                index += 1;
            }
            let run = index - run_start;
            if run >= 2
                && run_start > 0
                && is_word_punct(chars[run_start - 1])
                && index < chars.len()
                && is_word_char(chars[index])
            {
                chunks.push(chars[run_start..index].iter().collect());
                continue;
            }
            index = run_start;
        }

        let start = index;
        index += 1;
        while index < chars.len() {
            if is_python_whitespace(chars[index]) {
                break;
            }
            if index > start && is_word_punct(chars[index - 1]) && chars[index] == '-' {
                let mut run_end = index;
                while run_end < chars.len() && chars[run_end] == '-' {
                    run_end += 1;
                }
                if run_end - index >= 2 && run_end < chars.len() && is_word_char(chars[run_end]) {
                    break;
                }
            }
            if chars[index] == '-' {
                let hyphen = index;
                let before_ok =
                    (hyphen >= 2 && is_letter(chars[hyphen - 2]) && is_letter(chars[hyphen - 1]))
                        || (hyphen >= 3
                            && is_letter(chars[hyphen - 3])
                            && chars[hyphen - 2] == '-'
                            && is_letter(chars[hyphen - 1]));
                let after_ok = hyphen + 1 < chars.len()
                    && is_letter(chars[hyphen + 1])
                    && ((hyphen + 2 < chars.len() && is_letter(chars[hyphen + 2]))
                        || (hyphen + 3 < chars.len()
                            && chars[hyphen + 2] == '-'
                            && is_letter(chars[hyphen + 3])));
                if before_ok && after_ok {
                    index = hyphen + 1;
                    break;
                }
            }
            index += 1;
        }
        chunks.push(chars[start..index].iter().collect());
    }
    chunks
}

fn wrap_chunks(mut chunks: Vec<String>, width: usize, subsequent_indent: &str) -> Vec<String> {
    let mut lines = Vec::new();
    chunks.reverse();

    while !chunks.is_empty() {
        let mut cur_line: Vec<String> = Vec::new();
        let mut cur_len = 0usize;
        let indent = if lines.is_empty() {
            ""
        } else {
            subsequent_indent
        };
        let line_width = width.saturating_sub(indent.chars().count());

        if !lines.is_empty()
            && chunks
                .last()
                .map(|chunk| chunk.trim().is_empty())
                .unwrap_or(false)
        {
            chunks.pop();
            if chunks.is_empty() {
                continue;
            }
        }

        while let Some(chunk) = chunks.last() {
            let length = chunk.chars().count();
            if cur_len + length <= line_width {
                let chunk = chunks.pop().unwrap_or_default();
                cur_line.push(chunk);
                cur_len += length;
            } else {
                break;
            }
        }

        if let Some(chunk) = chunks.last() {
            if chunk.chars().count() > line_width {
                handle_long_word(&mut chunks, &mut cur_line, cur_len, line_width);
            }
        }

        if cur_line
            .last()
            .map(|chunk| chunk.trim().is_empty())
            .unwrap_or(false)
        {
            cur_line.pop();
        }

        if !cur_line.is_empty() {
            let mut line = String::from(indent);
            for chunk in cur_line {
                line.push_str(&chunk);
            }
            lines.push(line);
        }
    }

    lines
}

fn handle_long_word(
    chunks: &mut Vec<String>,
    cur_line: &mut Vec<String>,
    cur_len: usize,
    width: usize,
) {
    let space_left = if width < 1 {
        1
    } else {
        width.saturating_sub(cur_len)
    };
    let Some(chunk) = chunks.last() else {
        return;
    };
    let chars: Vec<char> = chunk.chars().collect();
    let mut end = space_left.min(chars.len());
    if chars.len() > space_left {
        let limit = space_left.min(chars.len());
        if let Some(hyphen) = chars[..limit].iter().rposition(|&ch| ch == '-') {
            if hyphen > 0 && chars[..hyphen].iter().any(|&ch| ch != '-') {
                end = hyphen + 1;
            }
        }
    }
    end = end.min(chars.len());
    cur_line.push(chars[..end].iter().collect());
    let rest: String = chars[end..].iter().collect();
    if rest.is_empty() {
        chunks.pop();
    } else if let Some(last) = chunks.last_mut() {
        *last = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_nice_name_covers_legacy_map() {
        assert_eq!(doc_nice_name("33511"), Some("gNB"));
        assert_eq!(doc_nice_name("33129-1"), Some("LI baseline"));
        assert_eq!(doc_nice_name("33818"), Some("VirtNP"));
        assert_eq!(doc_nice_name("99999"), None);
    }

    #[test]
    fn metadata_derivation_matches_legacy_quirks() {
        let meta = PytestStubMetadata::from_file_name("33511-h00.md").expect("valid metadata");
        assert_eq!(meta.doc_num, "33511");
        assert_eq!(meta.version, "h00");
        assert_eq!(meta.nice_name, "gNB");
        assert_eq!(meta.release_number, 17);
        assert_eq!(meta.release_folder(), "Rel_17");
        assert_eq!(meta.folder(), "33511_gNB");

        let unknown = PytestStubMetadata::from_file_name("33999-k10.md").expect("valid metadata");
        assert_eq!(unknown.release_number, 20);
        assert_eq!(unknown.nice_name, "");
        assert_eq!(unknown.folder(), "33999");

        assert!(matches!(
            PytestStubMetadata::from_file_name("33511.md"),
            Err(TableError::InvalidDocumentName(_))
        ));
        assert!(matches!(
            PytestStubMetadata::from_file_name(""),
            Err(TableError::InvalidDocumentName(_))
        ));
        assert!(matches!(
            PytestStubMetadata::from_file_name("../evil-h00.md"),
            Err(TableError::InvalidDocumentName(_))
        ));
    }

    #[test]
    fn wrap_text_matches_legacy_fill() {
        let input = "The purpose of this test is to verify that a very long registration procedure with many words wraps at the legacy width of ninety seven characters and uses the hash tab subsequent indent correctly.";
        assert_eq!(
            wrap_text(input),
            "The purpose of this test is to verify that a very long registration procedure with many words\n#\twraps at the legacy width of ninety seven characters and uses the hash tab subsequent indent\n#\tcorrectly."
        );
        assert_eq!(
            wrap_text("  leading  and trailing  "),
            "  leading  and trailing"
        );
        assert_eq!(wrap_text("line1\nline2"), "line1\nline2");
        assert_eq!(
            wrap_text(&"x".repeat(120)),
            format!("{}\n#\t{}", "x".repeat(97), "x".repeat(23))
        );
        assert_eq!(
            wrap_text(&"foo-bar-baz ".repeat(12)),
            "foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz\n#\tfoo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz"
        );
    }

    #[test]
    fn table_export_file_names_match_legacy_wrappers_and_reject_unsafe_stems() {
        assert_eq!(
            table_export_file_name("33129-1-020", ExportKind::OverviewTable).unwrap(),
            "33129-1-020_overview.md"
        );
        assert_eq!(
            table_export_file_name("33129-1-020", ExportKind::DetailsTable).unwrap(),
            "33129-1-020_detail.md"
        );
        assert_eq!(
            table_export_file_name("33129-1-020", ExportKind::AisTable).unwrap(),
            "33129-1-020_ais.md"
        );
        for unsafe_stem in ["", ".", "..", "../escape", "/tmp/abs", "a/b", "a\\b"] {
            assert!(
                matches!(
                    table_export_file_name(unsafe_stem, ExportKind::OverviewTable),
                    Err(TableError::InvalidOutputPath { .. })
                ),
                "stem {unsafe_stem:?} must be rejected"
            );
        }
    }

    #[test]
    fn write_table_exports_overwrites_and_rejects_escapes() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let export = |relative_path: &str, contents: &str| GeneratedTableExport {
            relative_path: PathBuf::from(relative_path),
            contents: contents.to_owned(),
        };
        let target = dir.path().join("33511-h00_overview.md");
        fs::write(&target, "stale\n").expect("write stale file");
        let written =
            write_table_exports(dir.path(), &[export("33511-h00_overview.md", "fresh\n")])
                .expect("write table export");
        assert_eq!(written, vec![target.clone()]);
        assert_eq!(fs::read_to_string(&target).unwrap(), "fresh\n");

        assert!(matches!(
            write_table_exports(dir.path(), &[export("../escape.md", "no\n")]),
            Err(TableError::Path(_))
        ));
        assert!(matches!(
            write_table_exports(dir.path(), &[export("/tmp/escape.md", "no\n")]),
            Err(TableError::Path(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn write_table_exports_rejects_symlink_targets_and_parents() {
        use std::os::unix::fs::symlink;

        let root_dir = tempfile::tempdir().expect("create root temp dir");
        let outside_dir = tempfile::tempdir().expect("create outside temp dir");
        let outside_file = outside_dir.path().join("target.md");
        fs::write(&outside_file, "untouched\n").expect("write outside file");
        symlink(&outside_file, root_dir.path().join("33511-h00_overview.md"))
            .expect("create target symlink");
        let target_export = GeneratedTableExport {
            relative_path: PathBuf::from("33511-h00_overview.md"),
            contents: "overwritten\n".to_owned(),
        };
        assert!(matches!(
            write_table_exports(root_dir.path(), &[target_export]),
            Err(TableError::InvalidOutputPath { .. })
        ));
        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "untouched\n");

        let parent_root = tempfile::tempdir().expect("create parent root temp dir");
        symlink(outside_dir.path(), parent_root.path().join("sub")).expect("create parent symlink");
        let parent_export = GeneratedTableExport {
            relative_path: PathBuf::from("sub/escape.md"),
            contents: "no\n".to_owned(),
        };
        assert!(matches!(
            write_table_exports(parent_root.path(), &[parent_export]),
            Err(TableError::InvalidOutputPath { .. })
        ));
        assert!(!outside_dir.path().join("escape.md").exists());
    }
}
