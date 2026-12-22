#![forbid(unsafe_code)]
//! Phase 5 SA3 golden replays (`S5-17`, `G-SA3`, `P`, `I-SA3`, `I-MCP`).
//!
//! Committed synthetic `.xlsx` fixtures under `fixtures/sa3/indexes/` are
//! replayed through the real SA3 workbook loader, legacy filter parser and
//! evaluator, contribution-table builder, status/cache manifest serializers,
//! download planner/executor (fake transport) and MCP tools over a real
//! `Sa3Runtime`. Outputs are compared with committed JSON goldens under
//! `fixtures/sa3/`.
//!
//! All fixture data is synthetic and fictional. See `fixtures/sa3/README.md`
//! for provenance, normalized fields and regeneration instructions. Normal
//! tests only read committed fixtures/goldens; no network, shell, Python or
//! `soffice` is used. The OpenAPI normalized golden is pinned by
//! `crates/glue-web/tests/sa3_api.rs`.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use glue_3gpp::transport::{
    sha256_hex_bytes, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, SkipReason, TransportError,
};
use glue_sa3::config::Sa3Settings;
use glue_sa3::downloads::{download_documents, plan_downloads_from_names, DownloadRequest};
use glue_sa3::filter::{
    apply_legacy_filter, evaluate_filter_plan, filter_options_from_workbook, filter_options_json,
    parse_legacy_filter, parse_simple_filters, FilterPlan, SimpleFilterPlan,
};
use glue_sa3::index_cache::{manifest_bytes, IndexManifest, IndexSource, MANIFEST_SCHEMA_VERSION};
use glue_sa3::mcp::{McpServer, Sa3ToolBackend};
use glue_sa3::model::{CachedIndex, Sa3Tdoc};
use glue_sa3::paths::Sa3Paths;
use glue_sa3::runtime::Sa3Runtime;
use glue_sa3::status::{format_utc_iso, Sa3StatusManifest};
use glue_sa3::table::{
    build_contribution_table, SortColumn, TableContext, TableOptions, TableSelection,
};
use glue_sa3::workbook::Sa3IndexWorkbook;
use serde_json::{json, Value};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

type TestResult = Result<(), Box<dyn Error>>;

const BASE_PATH: &str = "/tsg_sa/WG3_Security";
const MEETING: &str = "TSGS3_901_Synthetic";
const MINIMAL_MEETING: &str = "TSGS3_902_Minimal";
const MAIN_INDEX_FILE: &str = "meeting_index_TSGS3_901_Synthetic.xlsx";
const MINIMAL_INDEX_FILE: &str = "meeting_index_TSGS3_902_Minimal.xlsx";
const REMOTE_INDEX_FILENAME: &str = "TDoc_List_901.xlsx";
const MY_COMPANY: &str = "Firma Alpha";
const REGENERATE_HINT: &str =
    "cargo test -p glue-sa3 --test phase5_goldens regenerate_phase5_goldens -- --ignored";

const MAIN_HEADERS: [&str; 12] = [
    "TDoc",
    "Agenda item",
    "Spec",
    "Title",
    "Source",
    "Type",
    "Agenda item description",
    "Release",
    "Current Version",
    "Related WIs",
    "TDoc Status",
    "Extra Notes",
];

const MINIMAL_HEADERS: [&str; 4] = ["TDoc", "Title", "Spec", "Source"];

#[derive(Debug, Clone, Copy)]
enum FixtureCell {
    Text(&'static str),
    Number(&'static str),
    Blank,
}

use FixtureCell::{Blank, Number, Text};

fn main_fixture_rows() -> Vec<Vec<FixtureCell>> {
    vec![
        vec![
            Text("S3-260001"),
            Text("6.1"),
            Number("33.501"),
            Text("Post Quantum Security 33.501"),
            Text("Firma Alpha"),
            Text("CR"),
            Text("Security Assurance"),
            Text("Rel-18"),
            Text("1"),
            Text("WI-QUANTUM"),
            Text("Agreed"),
            Text("unknown extra column"),
        ],
        vec![
            Text("S3-260002"),
            Text("6.1"),
            Blank,
            Text("Firma Baseline TS 33.328 review"),
            Text("Beta Systems, Firma Alpha"),
            Text("LS"),
            Text("Security Assurance"),
            Text("Rel-19"),
            Text("2"),
            Text("WI-QUANTUM, WI-CLOUD"),
            Text("Revised"),
            Blank,
        ],
        vec![
            Text("S3-260003"),
            Text("6.1"),
            Text("33.501"),
            Text("Cloud isolation notes 24.501"),
            Text("Gamma Labs"),
            Text("CR"),
            Text("Cloud Security"),
            Text("Rel-18"),
            Text("1"),
            Text("WI-CLOUD"),
            Text("Agreed"),
            Blank,
        ],
        vec![
            Text("S3-260004"),
            Text("7.2"),
            Number("33.999"),
            Text("Draft without spec marker"),
            Text("Delta Telecom"),
            Text("discussion"),
            Text("Network Slicing & Isolation"),
            Text("Rel-19"),
            Blank,
            Blank,
            Text("Noted"),
            Blank,
        ],
        vec![
            Text("S3-260005"),
            Text(" 7.2 "),
            Blank,
            Text("No spec marker in this title"),
            Blank,
            Text("report"),
            Text("Machine Learning"),
            Text("Rel-17"),
            Text("1"),
            Text("WI-ML"),
            Text("withdrawn"),
            Blank,
        ],
        vec![
            Text("S3-260006"),
            Text("7.2"),
            Blank,
            Text("Runs 24.501 smoothly"),
            Text("Beta Systems"),
            Text("CR"),
            Text("Machine Learning"),
            Text("Rel-18"),
            Text("3"),
            Text("WI-ML, WI-CLOUD"),
            Text("Agreed"),
            Blank,
        ],
        vec![
            Text("S3-260007"),
            Text("8.1"),
            Text("33.128"),
            Text("R&D security | pipe case"),
            Text("Gamma Labs, Beta Systems"),
            Text("CR"),
            Text("Security Assurance | roadmap"),
            Text("Rel-20"),
            Text("1"),
            Text("WI-CLOUD"),
            Text("Revised"),
            Blank,
        ],
        vec![
            Text("S3-260008"),
            Text("8.1"),
            Text("24.501"),
            Text("Empty optional values"),
            Blank,
            Blank,
            Blank,
            Blank,
            Blank,
            Blank,
            Blank,
            Blank,
        ],
        vec![
            Text("S3-260009"),
            Blank,
            Text("33.501"),
            Text("Quoted, comma title and more"),
            Text("Delta Telecom, Firma Alpha"),
            Text("LS"),
            Text("Multi word quoted topic"),
            Text("Rel-18"),
            Text("2"),
            Text("WI-QUANTUM"),
            Text("Agreed"),
            Blank,
        ],
        vec![
            Text("S3-260010"),
            Text("9.1"),
            Text("33.999"),
            Text("Case Mixed TITLE"),
            Text("Firma Alpha"),
            Text("CR"),
            Text("Post Quantum"),
            Text("Rel-20"),
            Text("1"),
            Text("WI-QUANTUM"),
            Text("Noted"),
            Blank,
        ],
    ]
}

fn minimal_fixture_rows() -> Vec<Vec<FixtureCell>> {
    vec![
        vec![
            Text("S3-260101"),
            Text("Minimal workbook sample"),
            Text("33.128"),
            Text("Gamma Labs"),
        ],
        vec![
            Text("S3-260102"),
            Text("Blank optional sample"),
            Blank,
            Text("Firma Alpha"),
        ],
    ]
}

// ---------------------------------------------------------------------------
// Deterministic synthetic XLSX builder
// ---------------------------------------------------------------------------

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
</styleSheet>
"#;

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn column_name(index: usize) -> String {
    let mut name = String::new();
    let mut number = index + 1;
    while number > 0 {
        let remainder = (number - 1) % 26;
        name.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    name
}

fn row_xml(row_number: usize, cells: &[FixtureCell]) -> String {
    let mut row = format!(r#"<row r="{row_number}">"#);
    for (column, cell) in cells.iter().enumerate() {
        let reference = format!("{}{}", column_name(column), row_number);
        match cell {
            Text(value) => row.push_str(&format!(
                r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
                xml_escape(value)
            )),
            Number(value) => row.push_str(&format!(r#"<c r="{reference}"><v>{value}</v></c>"#)),
            Blank => {}
        }
    }
    row.push_str("</row>");
    row
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(ZipDateTime::default());
        writer.start_file(name.as_str(), options).expect("zip file");
        writer.write_all(data).expect("zip write");
    }
    writer.finish().expect("zip finish").into_inner()
}

fn build_xlsx(headers: &[&'static str], rows: &[Vec<FixtureCell>]) -> Vec<u8> {
    let header_cells = headers
        .iter()
        .map(|header| Text(header))
        .collect::<Vec<_>>();
    let mut sheet_data = row_xml(1, &header_cells);
    for (index, row) in rows.iter().enumerate() {
        sheet_data.push_str(&row_xml(index + 2, row));
    }
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>
"#;
    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="TDoc_List" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>
"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet_data}</sheetData>
</worksheet>
"#
    );
    zip_entries(&[
        (
            "[Content_Types].xml".to_owned(),
            content_types.as_bytes().to_vec(),
        ),
        ("_rels/.rels".to_owned(), package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml".to_owned(), workbook.as_bytes().to_vec()),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_rels.as_bytes().to_vec(),
        ),
        ("xl/styles.xml".to_owned(), STYLES_XML.as_bytes().to_vec()),
        ("xl/worksheets/sheet1.xml".to_owned(), sheet.into_bytes()),
    ])
}

fn main_workbook_bytes() -> Vec<u8> {
    build_xlsx(&MAIN_HEADERS, &main_fixture_rows())
}

fn minimal_workbook_bytes() -> Vec<u8> {
    build_xlsx(&MINIMAL_HEADERS, &minimal_fixture_rows())
}

// ---------------------------------------------------------------------------
// Paths, helpers, fake transport
// ---------------------------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sa3")
}

fn index_fixture_path(filename: &str) -> PathBuf {
    fixtures_dir().join("indexes").join(filename)
}

fn golden_path(filename: &str) -> PathBuf {
    fixtures_dir().join(filename)
}

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn fixed_timestamp() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(2 * 3600)
        .expect("fixed offset")
        .with_ymd_and_hms(2026, 12, 22, 23, 45, 9)
        .single()
        .expect("fixed timestamp")
}

fn read_json(path: &Path) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

fn write_json(path: &Path, value: &Value) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    fs::write(path, bytes)?;
    Ok(())
}

fn compare_golden(filename: &str, actual: &Value) -> TestResult {
    let expected = read_json(&golden_path(filename))?;
    assert_eq!(
        actual, &expected,
        "golden mismatch in fixtures/sa3/{filename}; review and regenerate with: {REGENERATE_HINT}"
    );
    Ok(())
}

fn load_main_fixture() -> Result<(Vec<u8>, Sa3IndexWorkbook), Box<dyn Error>> {
    let bytes = fs::read(index_fixture_path(MAIN_INDEX_FILE))?;
    let workbook = Sa3IndexWorkbook::load_bytes(&bytes, MAIN_INDEX_FILE)?;
    Ok((bytes, workbook))
}

fn load_minimal_fixture() -> Result<(Vec<u8>, Sa3IndexWorkbook), Box<dyn Error>> {
    let bytes = fs::read(index_fixture_path(MINIMAL_INDEX_FILE))?;
    let workbook = Sa3IndexWorkbook::load_bytes(&bytes, MINIMAL_INDEX_FILE)?;
    Ok((bytes, workbook))
}

fn settings_in(dir: &Path) -> Sa3Settings {
    let state = dir.join("state");
    Sa3Settings {
        paths: Sa3Paths {
            state_dir: state.clone(),
            workbooks_dir: state.join("workbooks"),
            downloads_dir: state.join("downloads"),
            control_db_path: state.join("operations.db"),
            lock_dir: state.join("locks"),
        },
        ftp_server: "ftp.example.test".to_owned(),
        ftp_port: 21,
        base_path: BASE_PATH.to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: MY_COMPANY.to_owned(),
        timeout_secs: 30,
    }
}

fn remote_entry(name: &str, is_dir: bool) -> RemoteEntry {
    RemoteEntry {
        name: name.to_owned(),
        size: None,
        modified: None,
        is_dir,
    }
}

#[derive(Default)]
struct FakeTransport {
    listings: Mutex<HashMap<String, Vec<RemoteEntry>>>,
    metadata: Mutex<HashMap<String, RemoteMetadata>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    fail_paths: Mutex<HashSet<String>>,
}

impl FakeTransport {
    fn new() -> Self {
        Self::default()
    }

    fn set_listing(&self, dir: &str, entries: Vec<RemoteEntry>) {
        self.listings
            .lock()
            .expect("listings lock")
            .insert(dir.to_owned(), entries);
    }

    fn set_metadata(&self, path: &str, metadata: RemoteMetadata) {
        self.metadata
            .lock()
            .expect("metadata lock")
            .insert(path.to_owned(), metadata);
    }

    fn set_file(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .expect("files lock")
            .insert(path.to_owned(), bytes.into());
    }

    fn fail_path(&self, path: &str) {
        self.fail_paths
            .lock()
            .expect("fail lock")
            .insert(path.to_owned());
    }
}

fn permanent(message: impl Into<String>) -> TransportError {
    TransportError::PermanentStatus {
        protocol: "ftp",
        status: Some(550),
        message: message.into(),
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        Ok(self
            .listings
            .lock()
            .expect("listings lock")
            .get(remote_dir)
            .cloned()
            .unwrap_or_default())
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        Ok(self
            .metadata
            .lock()
            .expect("metadata lock")
            .get(remote_path)
            .cloned()
            .unwrap_or(RemoteMetadata {
                size: None,
                modified: None,
            }))
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        let should_fail = self
            .fail_paths
            .lock()
            .expect("fail lock")
            .contains(remote_path);
        if should_fail {
            return Err(permanent(format!("synthetic failure for {remote_path}")));
        }
        let bytes = self
            .files
            .lock()
            .expect("files lock")
            .get(remote_path)
            .cloned()
            .ok_or_else(|| permanent(format!("missing synthetic remote file {remote_path}")))?;
        if let Some(limit) = options.max_bytes {
            if bytes.len() as u64 > limit {
                return Err(TransportError::TooLarge {
                    limit,
                    context: format!("fake download of {remote_path}"),
                });
            }
        }
        if !options.force && options.skip_unchanged {
            if let Ok(metadata) = fs::metadata(dest) {
                if metadata.is_file() && metadata.len() == bytes.len() as u64 {
                    let existing = fs::read(dest).map_err(|source| TransportError::Io {
                        context: format!("reading existing {}", dest.display()),
                        source,
                    })?;
                    if existing == bytes {
                        return Ok(DownloadOutcome {
                            path: dest.to_path_buf(),
                            status: DownloadStatus::Skipped {
                                reason: SkipReason::Unchanged,
                            },
                            size: metadata.len(),
                            sha256: sha256_hex_bytes(&existing),
                        });
                    }
                }
            }
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| TransportError::Io {
                context: format!("creating {}", parent.display()),
                source,
            })?;
        }
        fs::write(dest, &bytes).map_err(|source| TransportError::Io {
            context: format!("writing {}", dest.display()),
            source,
        })?;
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: bytes.len() as u64,
            sha256: sha256_hex_bytes(&bytes),
        })
    }
}

// ---------------------------------------------------------------------------
// Golden snapshots
// ---------------------------------------------------------------------------

fn workbook_snapshot() -> Result<Value, Box<dyn Error>> {
    let (_, main) = load_main_fixture()?;
    let (_, minimal) = load_minimal_fixture()?;
    let main_options = filter_options_from_workbook(&main);
    let minimal_options = filter_options_from_workbook(&minimal);
    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Synthetic SA3 meeting-index workbooks authored for S5-17 golden replay; all meetings, TDocs, companies, titles and values are fictional.",
        "workbooks": [
            {
                "fixture": format!("fixtures/sa3/indexes/{MAIN_INDEX_FILE}"),
                "sheet_name": main.sheet_name,
                "headers": main.headers,
                "rows": main.rows,
                "row_count": main.rows.len(),
                "filter_options": main_options,
                "filter_options_json": filter_options_json(&main_options)?,
            },
            {
                "fixture": format!("fixtures/sa3/indexes/{MINIMAL_INDEX_FILE}"),
                "sheet_name": minimal.sheet_name,
                "headers": minimal.headers,
                "rows": minimal.rows,
                "row_count": minimal.rows.len(),
                "filter_options": minimal_options,
                "filter_options_json": filter_options_json(&minimal_options)?,
            }
        ]
    }))
}

fn raw_filter_case(rows: &[Sa3Tdoc], name: &str, filter: &str) -> Value {
    let plan = parse_legacy_filter(filter);
    let result = evaluate_filter_plan(rows, &plan);
    filter_case_value(rows, name, "raw", filter, &result)
}

fn filter_case_value(
    rows: &[Sa3Tdoc],
    name: &str,
    kind: &str,
    filter: &str,
    result: &glue_sa3::filter::FilterResult,
) -> Value {
    json!({
        "name": name,
        "kind": kind,
        "filter": filter,
        "path": result.path,
        "indices": result.indices,
        "matched_tdocs": result
            .rows(rows)
            .into_iter()
            .map(|row| row.tdoc.clone())
            .collect::<Vec<_>>(),
    })
}

fn filter_snapshot() -> Result<Value, Box<dyn Error>> {
    let (_, main) = load_main_fixture()?;
    let rows = &main.rows;
    let mut cases = Vec::new();
    let raw_cases = [
        ("identity_empty", ""),
        (
            "boolean_and_or_no_precedence_or_first",
            r#"title=security | source="Delta Telecom" & type=LS"#,
        ),
        (
            "boolean_and_or_no_precedence_and_first",
            r#"source="Delta Telecom" & type=CR | title=security"#,
        ),
        (
            "boolean_comma_and_quoted_keywords",
            r#"title="Quoted, comma title and more","Post Quantum Security 33.501" & ~type=report"#,
        ),
        (
            "simple_quoted_comma_keyword",
            r#"title="Quoted, comma title and more""#,
        ),
        (
            "boolean_case_insensitive_regex_anchored",
            r#"title="^case mixed" & type=cr"#,
        ),
        (
            "boolean_agenda_exact_trims_row_and_keyword",
            "agenda=7.2 & ~type=CR",
        ),
        ("boolean_agenda_exact_is_not_a_prefix", "agenda=7 & type=CR"),
        ("boolean_negation_includes_blank_cells", "~type=CR"),
        (
            "boolean_multi_source_substring_case_insensitive",
            r#"source="delta telecom" & ~type=CR"#,
        ),
        (
            "boolean_quoted_operator_naive_spacing_quirk",
            r#"title="R&D security" & type=CR"#,
        ),
        (
            "boolean_parse_error_falls_back_to_simple_or",
            "title=security & source",
        ),
        ("simple_title_substring_case_insensitive", "title=security"),
        (
            "simple_or_retains_title_and_source",
            "title=quantum source=gamma",
        ),
        (
            "simple_or_ignores_spec_and_type",
            "title=security spec=24.501 type=LS",
        ),
        (
            "simple_tokenization_failure_unclosed_quote",
            r#"title="unclosed"#,
        ),
    ];
    for (name, filter) in raw_cases {
        cases.push(raw_filter_case(rows, name, filter));
    }

    let forced_and_filter = "agenda=6.1,8.1 spec=33.501 type=CR";
    let forced_plan = FilterPlan::Simple(SimpleFilterPlan {
        filters: parse_simple_filters(forced_and_filter)?,
        tokenization_failed: true,
        tokenization_error: Some("forced legacy AND fallback".to_owned()),
    });
    let forced_result = evaluate_filter_plan(rows, &forced_plan);
    cases.push(filter_case_value(
        rows,
        "simple_and_fallback_manual",
        "forced_simple_and_fallback",
        forced_and_filter,
        &forced_result,
    ));

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Replay of legacy SA3 filter parser/evaluator over the synthetic TSGS3_901_Synthetic workbook; expectations reviewed against legacy left-to-right boolean, simple-OR and fallback semantics.",
        "input_fixture": format!("fixtures/sa3/indexes/{MAIN_INDEX_FILE}"),
        "cases": cases,
    }))
}

fn table_case(
    rows: &[Sa3Tdoc],
    headers: &[String],
    options: &TableOptions,
) -> Result<Value, Box<dyn Error>> {
    let generated_at = fixed_timestamp();
    let table = build_contribution_table(rows, Some(headers), options, generated_at)?;
    Ok(json!({
        "title": table.title,
        "meeting": table.meeting,
        "generated_at": "2026-12-22T23:45:09+02:00",
        "filter_params": table.filter_params,
        "total_contributions": table.total_contributions,
        "columns": table.columns,
        "group_by": table.group_by,
        "tdocs": table.rows.iter().map(|row| row.tdoc.clone()).collect::<Vec<_>>(),
        "markdown": table.render_markdown(),
    }))
}

fn base_table_options(meeting: &str, selection: TableSelection) -> TableOptions {
    let mut options = TableOptions::default()
        .with_meeting(meeting)
        .with_selection(selection);
    options.my_company = MY_COMPANY.to_owned();
    options
}

fn table_snapshot() -> Result<Value, Box<dyn Error>> {
    let (_, main) = load_main_fixture()?;
    let rows = &main.rows;
    let headers = &main.headers;

    let filtered_raw = r#"type=CR | source="Firma Alpha""#;
    let filtered_rows = apply_legacy_filter(rows, filtered_raw);

    let mut grouped = base_table_options(MEETING, TableSelection::All).with_group_by("Release");
    grouped.filter_params = None;

    let cases = vec![
        (
            "all_default",
            table_case(
                rows,
                headers,
                &base_table_options(MEETING, TableSelection::All),
            )?,
        ),
        (
            "own",
            table_case(
                rows,
                headers,
                &base_table_options(MEETING, TableSelection::Own),
            )?,
        ),
        (
            "others",
            table_case(
                rows,
                headers,
                &base_table_options(MEETING, TableSelection::Others),
            )?,
        ),
        (
            "company_gamma",
            table_case(
                rows,
                headers,
                &base_table_options(MEETING, TableSelection::Company("gamma labs".to_owned())),
            )?,
        ),
        (
            "filtered_context",
            table_case(
                &filtered_rows,
                headers,
                &base_table_options(MEETING, TableSelection::All)
                    .with_context(TableContext::Filtered)
                    .with_filter_params(filtered_raw),
            )?,
        ),
        (
            "sorted_desc_blanks_last",
            table_case(
                rows,
                headers,
                &base_table_options(MEETING, TableSelection::All).with_sort(vec![
                    SortColumn::desc("Agenda item"),
                    SortColumn::asc("Spec"),
                    SortColumn::asc("TDoc"),
                ]),
            )?,
        ),
        ("grouped_by_release", table_case(rows, headers, &grouped)?),
    ];

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Contribution-table replay over the synthetic index fixture with fixed injected timestamp 2026-12-22T23:45:09+02:00 and fictional company Firma Alpha.",
        "input_fixture": format!("fixtures/sa3/indexes/{MAIN_INDEX_FILE}"),
        "my_company": MY_COMPANY,
        "cases": cases.into_iter().map(|(name, value)| {
            let mut object = serde_json::Map::new();
            object.insert("name".to_owned(), json!(name));
            if let Value::Object(fields) = value {
                object.extend(fields);
            }
            Value::Object(object)
        }).collect::<Vec<_>>(),
    }))
}

fn manifests_snapshot() -> Result<Value, Box<dyn Error>> {
    let (main_bytes, _) = load_main_fixture()?;
    let (minimal_bytes, _) = load_minimal_fixture()?;

    let remote_manifest = IndexManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        meeting: MEETING.to_owned(),
        local_filename: MAIN_INDEX_FILE.to_owned(),
        remote_filename: Some(REMOTE_INDEX_FILENAME.to_owned()),
        remote_mtime: Some(ts("2025-01-01T08:00:00Z")),
        size_bytes: main_bytes.len() as u64,
        sha256: sha256_hex_bytes(&main_bytes),
        updated_at: ts("2025-01-02T03:04:05Z"),
        source: IndexSource::Remote,
        original_filename: None,
    };
    let manual_manifest = IndexManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        meeting: MINIMAL_MEETING.to_owned(),
        local_filename: MINIMAL_INDEX_FILE.to_owned(),
        remote_filename: None,
        remote_mtime: None,
        size_bytes: minimal_bytes.len() as u64,
        sha256: sha256_hex_bytes(&minimal_bytes),
        updated_at: ts("2025-01-03T04:05:06Z"),
        source: IndexSource::Manual,
        original_filename: Some("synthetic-upload.xlsx".to_owned()),
    };

    let remote_json = String::from_utf8(manifest_bytes(&remote_manifest)?)?;
    let manual_json = String::from_utf8(manifest_bytes(&manual_manifest)?)?;

    let cached = |meeting: &str, filename: &str, modified_at: DateTime<Utc>| CachedIndex {
        meeting: meeting.to_owned(),
        filename: filename.to_owned(),
        path: PathBuf::from("synthetic/state/workbooks").join(filename),
        size_bytes: 1024,
        modified_at,
        sha256: None,
    };

    let status_zero = Sa3StatusManifest::from_cached_indexes(&[]);
    let status_one = Sa3StatusManifest::from_cached_indexes(&[cached(
        MEETING,
        MAIN_INDEX_FILE,
        ts("2025-03-04T05:06:07Z"),
    )]);
    let status_many_entries = vec![
        cached(MEETING, MAIN_INDEX_FILE, ts("2025-03-04T05:06:07Z")),
        cached(
            MINIMAL_MEETING,
            MINIMAL_INDEX_FILE,
            ts("2025-03-04T05:06:07.123456Z"),
        ),
    ];
    let status_many = Sa3StatusManifest::from_cached_indexes(&status_many_entries);

    let updated_cases = [
        "2025-03-04T05:06:07Z",
        "2025-03-04T05:06:07.123456Z",
        "2025-03-04T05:06:07.000500Z",
    ]
    .iter()
    .map(|raw| {
        json!({
            "input": raw,
            "formatted": format_utc_iso(ts(raw)),
        })
    })
    .collect::<Vec<_>>();

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Status manifest (0/1/N cached indexes) and index-cache manifest serialization goldens; timestamps are injected fixed values.",
        "status_manifests": {
            "zero": {
                "json": serde_json::to_string(&status_zero)?,
                "value": status_zero,
            },
            "one": {
                "json": serde_json::to_string(&status_one)?,
                "value": status_one,
            },
            "many": {
                "json": serde_json::to_string(&status_many)?,
                "value": status_many,
            },
        },
        "updated_at_formatting": updated_cases,
        "index_manifests": {
            "remote": {
                "json": remote_json,
                "value": remote_manifest,
            },
            "manual": {
                "json": manual_json,
                "value": manual_manifest,
            },
        }
    }))
}

fn normalize_download_summary(summary: &mut Value, destination: &Path) {
    let destination_text = destination.display().to_string();
    let Some(object) = summary.as_object_mut() else {
        return;
    };
    object.insert("destination_dir".to_owned(), json!("<downloads>"));
    if let Some(items) = object.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(path) = item.get("local_path").and_then(Value::as_str) {
                let relative = path
                    .strip_prefix(&destination_text)
                    .unwrap_or(path)
                    .trim_start_matches('/');
                item["local_path"] = json!(format!("<downloads>/{relative}"));
            }
        }
    }
}

fn downloads_snapshot() -> Result<Value, Box<dyn Error>> {
    let (_, main) = load_main_fixture()?;
    let rows = &main.rows;
    let docs = vec![
        rows[0].clone(),
        rows[1].clone(),
        rows[2].clone(),
        rows[3].clone(),
        rows[5].clone(),
        rows[9].clone(),
        rows[8].clone(),
        rows[0].clone(),
    ];
    let listing_names = [
        "S3-260001.doc",
        "S3-260001.pdf",
        "S3-260001.zip",
        "S3-260002.zip",
        "S3-260004.docx",
        "S3-260004.zip",
        "S3-260006.pdf",
        "S3-260006.zip",
        "S3-260009.pdf",
        "S3-260010.doc",
        "unrelated.txt",
    ];
    let plan = plan_downloads_from_names(&docs, &listing_names)?;

    let dir = tempdir()?;
    let settings = settings_in(dir.path());
    let fake = Arc::new(FakeTransport::new());
    let docs_path = format!("{BASE_PATH}/{MEETING}/Docs");
    fake.set_listing(
        &docs_path,
        listing_names
            .iter()
            .map(|name| remote_entry(name, false))
            .collect(),
    );
    let file_contents = [
        ("S3-260001.doc", "synthetic doc content 1"),
        (
            "S3-260001.pdf",
            "synthetic pdf content 1 must not be chosen",
        ),
        (
            "S3-260001.zip",
            "synthetic zip content 1 must not be chosen",
        ),
        ("S3-260002.zip", "synthetic zip content 2"),
        ("S3-260004.docx", "synthetic docx content 4"),
        (
            "S3-260004.zip",
            "synthetic zip content 4 must not be chosen",
        ),
        ("S3-260006.pdf", "synthetic failing pdf content 6"),
        ("S3-260006.zip", "synthetic zip fallback content 6"),
        ("S3-260009.pdf", "synthetic failing pdf content 9"),
        ("S3-260010.doc", "synthetic skipped doc content 10"),
    ];
    for (filename, content) in file_contents {
        let remote = format!("{docs_path}/{filename}");
        fake.set_file(&remote, content.as_bytes());
        if filename == "S3-260006.pdf" || filename == "S3-260009.pdf" {
            fake.fail_path(&remote);
        }
    }

    let destination = dir.path().join("downloads");
    fs::create_dir_all(&destination)?;
    fs::write(
        destination.join("S3-260010.doc"),
        b"synthetic skipped doc content 10",
    )?;
    let request = DownloadRequest::new(&destination);
    let summary = download_documents(fake.as_ref(), &settings, MEETING, &docs, &request)?;
    let mut summary_value = serde_json::to_value(&summary)?;
    normalize_download_summary(&mut summary_value, &destination);

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Download plan and fake-transport execution summary over synthetic fixture TDocs; destination paths normalized to <downloads>/..., source failure messages are deterministic fake transport strings.",
        "normalization": {
            "destination": "<downloads>",
            "note": "Temporary download destination and local_path prefixes are replaced with the stable placeholder; SHA-256 values, sizes, statuses and errors are exact.",
        },
        "input_fixture": format!("fixtures/sa3/indexes/{MAIN_INDEX_FILE}"),
        "listing_names": listing_names,
        "plan": plan,
        "summary": summary_value,
    }))
}

fn mcp_request(id: u64, method: &str, params: Option<Value>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("jsonrpc".to_owned(), json!("2.0"));
    object.insert("id".to_owned(), json!(id));
    object.insert("method".to_owned(), json!(method));
    if let Some(params) = params {
        object.insert("params".to_owned(), json!(params));
    }
    Value::Object(object)
}

fn mcp_tools_call(server: &McpServer, id: u64, name: &str, arguments: Value) -> Value {
    let response = server
        .handle_message(&mcp_request(
            id,
            "tools/call",
            Some(json!({ "name": name, "arguments": arguments })),
        ))
        .expect("MCP tools/call response");
    assert!(
        response.get("error").is_none(),
        "unexpected MCP error for {name}: {response}"
    );
    response
}

fn normalize_generated_line(markdown: &str) -> String {
    let mut found = false;
    let normalized = markdown
        .split('\n')
        .map(|line| {
            if line.starts_with("Generated on: ") {
                found = true;
                "Generated on: <current-utc>".to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(found, "table markdown has no Generated on line: {markdown}");
    normalized
}

fn normalize_mcp_table_response(mut response: Value) -> Result<Value, Box<dyn Error>> {
    let result = response
        .get_mut("result")
        .ok_or("MCP response missing result")?;
    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(first) = content.first_mut() {
            let text = first
                .get("text")
                .and_then(Value::as_str)
                .ok_or("MCP content missing text")?;
            let mut payload: Value = serde_json::from_str(text)?;
            let table = payload
                .get("table")
                .and_then(Value::as_str)
                .ok_or("MCP table payload missing table string")?;
            let normalized = normalize_generated_line(table);
            payload["table"] = json!(normalized);
            first["text"] = json!(serde_json::to_string(&payload)?);
        }
    }
    if let Some(structured) = result.get_mut("structuredContent") {
        if let Some(table) = structured.get("table").and_then(Value::as_str) {
            let normalized = normalize_generated_line(table);
            structured["table"] = json!(normalized);
        }
    }
    Ok(response)
}

fn mcp_snapshot() -> Result<Value, Box<dyn Error>> {
    let (main_bytes, _) = load_main_fixture()?;
    let dir = tempdir()?;
    let settings = settings_in(dir.path());
    let fake = Arc::new(FakeTransport::new());
    let docs_path = format!("{BASE_PATH}/{MEETING}/Docs");
    fake.set_listing(
        BASE_PATH,
        vec![
            remote_entry(MEETING, true),
            remote_entry(MINIMAL_MEETING, true),
        ],
    );
    fake.set_listing(
        &docs_path,
        vec![
            remote_entry("notes.txt", false),
            remote_entry(REMOTE_INDEX_FILENAME, false),
        ],
    );
    let remote_index_path = format!("{docs_path}/{REMOTE_INDEX_FILENAME}");
    fake.set_metadata(
        &remote_index_path,
        RemoteMetadata {
            size: Some(main_bytes.len() as u64),
            modified: Some(ts("2025-01-01T08:00:00Z")),
        },
    );
    fake.set_file(&remote_index_path, main_bytes);

    let runtime = Sa3Runtime::from_settings_with_transport(settings, fake)?;
    runtime.load_index(MEETING, ts("2025-01-02T03:04:05Z"))?;
    let server = McpServer::new(Sa3ToolBackend::new(runtime));

    let tools_list = server
        .handle_message(&mcp_request(1, "tools/list", None))
        .ok_or("tools/list notification returned no response")?;
    let meetings = mcp_tools_call(&server, 2, "meetings", json!({ "limit": 0 }));
    let table = normalize_mcp_table_response(mcp_tools_call(
        &server,
        3,
        "table",
        json!({ "meeting_number": 901, "filter": "source=\"Firma Alpha\"" }),
    ))?;
    let search = mcp_tools_call(
        &server,
        4,
        "search",
        json!({ "query": "quantum", "limit": 2 }),
    );
    let fetch = mcp_tools_call(&server, 5, "fetch", json!({ "id": "  s3-260002  " }));

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "JSON-RPC 2.0 MCP responses from the real Sa3ToolBackend over a temp runtime, fake transport and the synthetic TSGS3_901_Synthetic workbook.",
        "normalization": {
            "table_timestamp": "Generated on: <current-utc>",
            "note": "The MCP table handler formats the current UTC time (legacy behavior); only that Generated on line is normalized, in both the compact JSON text and structuredContent. All other bytes are exact.",
        },
        "input_fixture": format!("fixtures/sa3/indexes/{MAIN_INDEX_FILE}"),
        "responses": {
            "tools_list": tools_list,
            "meetings": meetings,
            "table": table,
            "search": search,
            "fetch": fetch,
        }
    }))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn committed_index_fixtures_match_deterministic_builder() -> TestResult {
    let expected_main = main_workbook_bytes();
    let expected_minimal = minimal_workbook_bytes();
    let committed_main = fs::read(index_fixture_path(MAIN_INDEX_FILE))?;
    let committed_minimal = fs::read(index_fixture_path(MINIMAL_INDEX_FILE))?;
    assert_eq!(
        committed_main, expected_main,
        "{MAIN_INDEX_FILE} drifted from the deterministic synthetic builder; run {REGENERATE_HINT}"
    );
    assert_eq!(
        committed_minimal, expected_minimal,
        "{MINIMAL_INDEX_FILE} drifted from the deterministic synthetic builder; run {REGENERATE_HINT}"
    );
    Ok(())
}

#[test]
fn workbook_fixture_and_filter_options_golden_replay() -> TestResult {
    let actual = workbook_snapshot()?;
    compare_golden("workbook.golden.json", &actual)
}

#[test]
fn filter_cases_golden_replay() -> TestResult {
    let actual = filter_snapshot()?;
    compare_golden("filter.golden.json", &actual)
}

#[test]
fn table_markdown_golden_replay() -> TestResult {
    let actual = table_snapshot()?;
    compare_golden("table.golden.json", &actual)
}

#[test]
fn status_and_index_manifest_goldens_replay() -> TestResult {
    let actual = manifests_snapshot()?;
    compare_golden("manifests.golden.json", &actual)
}

#[test]
fn download_plan_and_summary_golden_replay() -> TestResult {
    let actual = downloads_snapshot()?;
    compare_golden("downloads.golden.json", &actual)
}

#[test]
fn mcp_tool_response_golden_replay() -> TestResult {
    let actual = mcp_snapshot()?;
    compare_golden("mcp.golden.json", &actual)
}

#[test]
#[ignore = "rewrites fixtures/sa3 synthetic indexes and golden JSON files; review git diff"]
fn regenerate_phase5_goldens() -> TestResult {
    let index_dir = fixtures_dir().join("indexes");
    fs::create_dir_all(&index_dir)?;
    fs::write(index_fixture_path(MAIN_INDEX_FILE), main_workbook_bytes())?;
    fs::write(
        index_fixture_path(MINIMAL_INDEX_FILE),
        minimal_workbook_bytes(),
    )?;
    write_json(&golden_path("workbook.golden.json"), &workbook_snapshot()?)?;
    write_json(&golden_path("filter.golden.json"), &filter_snapshot()?)?;
    write_json(&golden_path("table.golden.json"), &table_snapshot()?)?;
    write_json(
        &golden_path("manifests.golden.json"),
        &manifests_snapshot()?,
    )?;
    write_json(
        &golden_path("downloads.golden.json"),
        &downloads_snapshot()?,
    )?;
    write_json(&golden_path("mcp.golden.json"), &mcp_snapshot()?)?;
    Ok(())
}
