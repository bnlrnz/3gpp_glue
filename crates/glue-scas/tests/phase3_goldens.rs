#![forbid(unsafe_code)]
//! Phase 3 end-to-end golden replays (S3-12).
//!
//! Replays the committed synthetic fixtures through the production ingestion
//! and report pipelines and compares full row/log/report snapshots against
//! committed goldens under `fixtures/scas/phase3/`. All fixtures are synthetic;
//! see `fixtures/scas/README.md` and `fixtures/scas/phase3/README.md` for
//! provenance and regeneration instructions.

use std::fs;
use std::path::{Path, PathBuf};

use glue_scas::etsi::ingest_etsi_pdf;
use glue_scas::ingest::{ingest_document, DocMetadataInput, IngestOutcome};
use glue_scas::operations::{
    ais_report_update, AisReportUpdateOptions, PdfSnapshotOutcome, AIS_PDF_FILENAME,
    LATEST_JSON_FILENAME, LATEST_MARKDOWN_FILENAME, VERZEICHNISSE_FILENAME,
};
use glue_scas::parser::{ScasDocument, ScasSection, ScasTestcase};
use glue_scas::zip_ingest::{ingest_zip, ZipIngestOptions};
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use tempfile::tempdir;

#[path = "support/ir_fixtures.rs"]
#[allow(dead_code)]
mod ir_fixtures;

const GOLDEN_DIR: &str = "fixtures/scas/phase3";
const ZIP_FIXTURE: &str = "fixtures/scas/operations/33129-1-020.zip";
const ETSI_FIXTURE: &str = "fixtures/scas/ir/etsi_sample.pdf";
const AIS_FIXTURE_LABEL: &str =
    "in-test synthetic AIS N2 PDF (phase3_goldens::synthetic_ais_pdf_bytes)";
const VERZ_FIXTURE_LABEL: &str =
    "in-test synthetic Verzeichnisse PDF (phase3_goldens::synthetic_verzeichnisse_pdf_bytes)";

const DOC_COLUMNS: &[&str] = &[
    "doc_id",
    "doc_number",
    "nf_name",
    "release",
    "mid_v",
    "min_v",
];
const TEST_COLUMNS: &[&str] = &[
    "test_id",
    "section_nr",
    "section_title",
    "threat_refs",
    "test_name",
    "req_name",
    "req_ref",
    "req_desc",
    "purpose",
    "pre_conditions",
    "exec_steps",
    "exp_results",
    "evidence_form",
];
const AIS_DOC_COLUMNS: &[&str] = &["ais_version", "ais_date", "source_file", "sha256"];
const AIS_REFINEMENT_COLUMNS: &[&str] = &[
    "ais_version",
    "sha256",
    "refinement_id",
    "doc_number",
    "section_nr",
    "occurrence",
    "section_title",
    "valid_as_of",
    "test_name",
];
const AIS_FIELD_COLUMNS: &[&str] = &[
    "ais_version",
    "sha256",
    "refinement_id",
    "field",
    "baseline_text",
    "refined_text",
    "plain_text",
];
const AIS_SPAN_COLUMNS: &[&str] = &[
    "ais_version",
    "sha256",
    "refinement_id",
    "field",
    "kind",
    "text",
    "baseline_start",
    "baseline_end",
    "seq_no",
    "token_start",
];
const AIS_LINK_COLUMNS: &[&str] = &[
    "ais_version",
    "sha256",
    "refinement_id",
    "doc_id",
    "test_id",
    "match_method",
    "match_ratio",
    "field_ratios",
];

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas")
}

fn golden_dir() -> PathBuf {
    fixtures_dir().join("phase3")
}

fn json_value_for_sql(value: SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(number) => json!(number),
        SqlValue::Real(number) => json!(number),
        SqlValue::Text(text) => Value::String(text),
        SqlValue::Blob(bytes) => Value::String(format!("blob:{}", hex(&bytes))),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn table_rows(conn: &Connection, table: &str, columns: &[&str], order_by: &str) -> Value {
    let selected = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {selected} FROM \"{table}\" ORDER BY {order_by}");
    let mut statement = conn.prepare(&sql).expect("prepare table snapshot query");
    let mapped = statement
        .query_map([], |row| {
            let mut object = Map::new();
            for (index, column) in columns.iter().enumerate() {
                let value: SqlValue = row.get(index)?;
                object.insert((*column).to_owned(), json_value_for_sql(value));
            }
            Ok(Value::Object(object))
        })
        .expect("query table snapshot");
    Value::Array(mapped.map(Result::unwrap).collect())
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info(\"{table}\")"))
        .expect("prepare table_info");
    statement
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query table_info")
        .map(Result::unwrap)
        .collect()
}

fn core_snapshot(conn: &Connection) -> Value {
    json!({
        "doc": table_rows(conn, "doc", DOC_COLUMNS, "doc_id"),
        "test": table_rows(conn, "test", TEST_COLUMNS, "test_id"),
        "test_to_doc": table_rows(conn, "test_to_doc", &["doc_id", "test_id"], "doc_id, test_id"),
    })
}

fn ais_snapshot(conn: &Connection) -> Value {
    json!({
        "core": core_snapshot(conn),
        "ais_doc_columns": table_columns(conn, "ais_doc"),
        "ais_doc": table_rows(conn, "ais_doc", AIS_DOC_COLUMNS, "ais_version, sha256"),
        "ais_refinement": table_rows(
            conn,
            "ais_refinement",
            AIS_REFINEMENT_COLUMNS,
            "ais_version, sha256, refinement_id",
        ),
        "ais_refinement_field": table_rows(
            conn,
            "ais_refinement_field",
            AIS_FIELD_COLUMNS,
            "ais_version, sha256, refinement_id, field",
        ),
        "ais_refinement_span": table_rows(
            conn,
            "ais_refinement_span",
            AIS_SPAN_COLUMNS,
            "ais_version, sha256, refinement_id, field, seq_no",
        ),
        "ais_refinement_link": table_rows(
            conn,
            "ais_refinement_link",
            AIS_LINK_COLUMNS,
            "ais_version, sha256, refinement_id",
        ),
    })
}

fn normalize_text(text: &str, replacements: &[(String, String)]) -> String {
    let mut output = text.to_owned();
    for (from, to) in replacements {
        if !from.is_empty() && output.contains(from) {
            output = output.replace(from, to);
        }
    }
    output
}

fn normalize_value(value: &mut Value, replacements: &[(String, String)]) {
    match value {
        Value::String(text) => *text = normalize_text(text, replacements),
        Value::Array(items) => {
            for item in items {
                normalize_value(item, replacements);
            }
        }
        Value::Object(entries) => {
            for entry in entries.values_mut() {
                normalize_value(entry, replacements);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn path_replacements(temp_root: Option<&Path>) -> Vec<(String, String)> {
    let mut replacements = Vec::new();
    if let Some(temp_root) = temp_root {
        replacements.push((temp_root.display().to_string(), "<TMP>".to_owned()));
    }
    replacements.push((
        fixtures_dir().display().to_string(),
        "fixtures/scas".to_owned(),
    ));
    replacements
}

fn assert_json_golden(file_name: &str, actual: &Value) {
    let path = golden_dir().join(file_name);
    let golden = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let mut expected_text = serde_json::to_string_pretty(actual).expect("serialize actual golden");
    expected_text.push('\n');
    assert_eq!(
        expected_text, golden,
        "golden mismatch for {}; regenerate with: cargo test -p glue-scas --test phase3_goldens regenerate_phase3_goldens -- --ignored",
        path.display()
    );
    let expected: Value = serde_json::from_str(&golden).expect("parse golden JSON");
    assert_eq!(&expected, actual, "golden JSON roundtrip mismatch");
}

fn write_json_golden(file_name: &str, value: &Value) -> Result<(), Box<dyn std::error::Error>> {
    let dir = golden_dir();
    fs::create_dir_all(&dir)?;
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    fs::write(dir.join(file_name), text)?;
    Ok(())
}

// --------------------------------------------------------------------------
// ZIP / DOCX ingestion golden
// --------------------------------------------------------------------------

fn zip_ingest_snapshot(dir: &Path) -> Value {
    let archive = fixtures_dir().join("operations/33129-1-020.zip");
    let db_path = dir.join("scas.db");
    let first =
        ingest_zip(&archive, &db_path, &ZipIngestOptions::default()).expect("first zip ingest");
    let second = ingest_zip(&archive, &db_path, &ZipIngestOptions::default())
        .expect("second zip ingest (append-only skip)");
    let conn = Connection::open(&db_path).expect("open zip ingest database");

    let replacements = path_replacements(Some(dir));
    let mut snapshot = json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Synthetic fixture replay generated by crates/glue-scas/tests/phase3_goldens.rs; no real or private 3GPP/SCAS data.",
        "input": ZIP_FIXTURE,
        "first_ingest": serde_json::to_value(&first).expect("serialize first zip outcome"),
        "second_ingest": serde_json::to_value(&second).expect("serialize second zip outcome"),
        "database": core_snapshot(&conn),
    });
    normalize_value(&mut snapshot, &replacements);
    snapshot
}

// --------------------------------------------------------------------------
// ETSI NFV-SEC ingestion golden
// --------------------------------------------------------------------------

fn etsi_ingest_snapshot(dir: &Path) -> Value {
    let pdf = fs::read(fixtures_dir().join("ir/etsi_sample.pdf")).expect("read ETSI PDF fixture");
    let db_path = dir.join("scas.db");
    let first = ingest_etsi_pdf(&db_path, &pdf, "029", "5.3.1").expect("first ETSI ingest");
    let second = ingest_etsi_pdf(&db_path, &pdf, "029", "5.3.1").expect("second ETSI ingest");
    let conn = Connection::open(&db_path).expect("open ETSI ingest database");

    json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Synthetic fixture replay generated by crates/glue-scas/tests/phase3_goldens.rs; no real or private ETSI document data.",
        "input": ETSI_FIXTURE,
        "spec": "029",
        "version": "5.3.1",
        "first_ingest": serde_json::to_value(&first).expect("serialize first ETSI outcome"),
        "second_ingest": serde_json::to_value(&second).expect("serialize second ETSI outcome"),
        "database": core_snapshot(&conn),
    })
}

// --------------------------------------------------------------------------
// AIS PDF ingest + linking + NESAS report + ais_report_update golden
// --------------------------------------------------------------------------

fn testcase(
    test_name: &str,
    purpose: &str,
    pre_conditions: &str,
    exec_steps: &str,
    exp_results: &str,
    evidence_form: &str,
) -> ScasTestcase {
    ScasTestcase {
        header: "Test Name: ".to_owned(),
        test_name: test_name.to_owned(),
        purpose: format!(" {purpose}"),
        pre_conditions: format!(" {pre_conditions}"),
        exec_steps: format!(" {exec_steps}"),
        exp_results: format!(" {exp_results}"),
        evidence_form: format!(" {evidence_form}"),
    }
}

fn section(section_nr: &str, section_title: &str, testcases: Vec<ScasTestcase>) -> ScasSection {
    ScasSection {
        section_nr: section_nr.to_owned(),
        section_title: section_title.to_owned(),
        req_name: "Synthetic requirement".to_owned(),
        req_ref: "TS 33.999 [1], clause 4.2".to_owned(),
        req_desc: "Synthetic requirement description.".to_owned(),
        threat_refs: "Synthetic threat".to_owned(),
        testcases,
    }
}

fn insert_synthetic_edition(
    conn: &Connection,
    doc_file: &str,
    fancy_purpose: &str,
    fancy_steps: &str,
) -> IngestOutcome {
    let document = ScasDocument {
        doc_file: doc_file.to_owned(),
        sections: vec![
            section(
                "4.2.9.1",
                "Fancy things",
                vec![testcase(
                    "TC_FANCY",
                    fancy_purpose,
                    "None.",
                    fancy_steps,
                    "It works.",
                    "Screenshot.",
                )],
            ),
            section(
                "4.2.9.2",
                "Other things",
                vec![testcase(
                    "TC_OTHER",
                    "Verify the other old thing.",
                    "None.",
                    "1) Do other step.",
                    "It works.",
                    "Screenshot.",
                )],
            ),
        ],
    };
    ingest_document(conn, &document, &DocMetadataInput::default())
        .expect("ingest synthetic edition")
}

fn seed_report_database(db_path: &Path) {
    let conn = Connection::open(db_path).expect("open report database");
    let old = insert_synthetic_edition(
        &conn,
        "33999-j10.md",
        "Verify the old thing works and the extra thing helps.",
        "1) Do the step.",
    );
    let new = insert_synthetic_edition(
        &conn,
        "33999-j20.md",
        "Verify the extra thing helps after refinement.",
        "1) Do the refined step.",
    );
    assert!(old.warnings.is_empty(), "old warnings={:?}", old.warnings);
    // TC_OTHER is unchanged across editions, so its MD5 test id already
    // exists and the writer reports the legacy duplicate-test warning while
    // still linking the shared row to the new edition.
    assert_eq!(new.new_tests, 1, "new warnings={:?}", new.warnings);
}

fn escape_pdf_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            _ => out.push(ch),
        }
    }
    out
}

fn push_pdf_text(content: &mut String, x: f64, baseline: f64, text: &str) {
    content.push_str(&format!(
        "BT /F3 11 Tf 1 0 0 1 {x} {baseline} Tm ({}) Tj ET\n",
        escape_pdf_text(text)
    ));
}

fn synthetic_ais_pdf_bytes() -> Vec<u8> {
    let mut content = String::new();
    let mut y = 810.0;
    for line in [
        "AIS-N2 Version 9.9 vom 01.01.2030",
        "2.3 SCAS refinements",
        "2.3.1 TS 33.999 (Fictional)",
        "2.3.1.1 Refinement ID R_33.999_4.2.9.1",
        "Section 4.2.9.1 Fancy things",
        "Valid as of SCAS version: 19.1.0",
        "Test Name: TC_FANCY",
        "Purpose:",
    ] {
        push_pdf_text(&mut content, 72.0, y, line);
        y -= 20.0;
    }
    let baseline = y;
    push_pdf_text(&mut content, 72.0, baseline, "Verify the ");
    push_pdf_text(&mut content, 132.5, baseline, "old thing");
    push_pdf_text(&mut content, 182.0, baseline, " works and the ");
    push_pdf_text(&mut content, 264.5, baseline, "extra thing");
    push_pdf_text(&mut content, 325.0, baseline, " helps.");
    let strike_y = baseline + 0.25 * 11.0;
    content.push_str(&format!("q 0 0 0 rg 132.5 {strike_y} 49.5 0.5 re f Q\n"));
    let underline_y = baseline - 0.1 * 11.0;
    content.push_str(&format!(
        "q 0 0 0 RG 0.5 w 264.5 {underline_y} m 325.0 {underline_y} l S Q\n"
    ));
    y -= 20.0;
    for line in [
        "Pre-Conditions: None.",
        "Execution Steps: 1) Do the step.",
        "Expected Results: It works.",
        "Expected format of evidence: Screenshot.",
        "2.4 Definitionen des Evaluierungsprozesses",
    ] {
        push_pdf_text(&mut content, 72.0, y, line);
        y -= 20.0;
    }
    ir_fixtures::raw_pdf_bytes(&[content])
}

fn synthetic_verzeichnisse_pdf_bytes() -> Vec<u8> {
    let mut content = String::new();
    push_pdf_text(
        &mut content,
        72.0,
        790.0,
        "3.1.2.5.5 Technische Spezifikationen",
    );
    let rows = [("TS 33.999", "19.1.0"), ("TS 33.117", "20.1.0")];
    let mut baseline = 750.0;
    for (spec, version) in rows {
        push_pdf_text(&mut content, 72.0, baseline, spec);
        push_pdf_text(&mut content, 260.0, baseline, version);
        baseline -= 20.0;
    }
    push_pdf_text(&mut content, 72.0, 600.0, "3.1.3 Verzeichnis");
    ir_fixtures::raw_pdf_bytes(&[content])
}

fn snapshot_summary(outcome: &PdfSnapshotOutcome) -> Value {
    json!({
        "label": outcome.label,
        "downloaded": outcome.downloaded,
        "changed": outcome.changed,
        "kept_existing": outcome.kept_existing,
        "sha256": outcome.sha256,
        "warning": outcome.warning,
    })
}

fn ais_report_snapshot(dir: &Path) -> (Value, String, String) {
    let db_path = dir.join("scas.db");
    seed_report_database(&db_path);

    let ais_dir = dir.join("ais");
    fs::create_dir_all(&ais_dir).expect("create ais directory");
    fs::write(ais_dir.join(AIS_PDF_FILENAME), synthetic_ais_pdf_bytes())
        .expect("write synthetic AIS PDF fixture");
    fs::write(
        ais_dir.join(VERZEICHNISSE_FILENAME),
        synthetic_verzeichnisse_pdf_bytes(),
    )
    .expect("write synthetic Verzeichnisse PDF fixture");

    let out_dir = dir.join("reports");
    let options = AisReportUpdateOptions {
        ais_dir: ais_dir.clone(),
        out_dir: out_dir.clone(),
        download: false,
        check_latest: false,
        generated_at: Some("test".to_owned()),
        ..AisReportUpdateOptions::default()
    };
    let outcome = ais_report_update(&db_path, &options).expect("ais_report_update");

    let replacements = path_replacements(Some(dir));
    let markdown = normalize_text(
        &fs::read_to_string(out_dir.join(LATEST_MARKDOWN_FILENAME)).expect("read latest.md"),
        &replacements,
    );
    let raw_json =
        fs::read_to_string(out_dir.join(LATEST_JSON_FILENAME)).expect("read latest.json");
    assert!(
        !raw_json.ends_with('\n'),
        "ais_report_update latest.json keeps legacy no-trailing-newline output"
    );
    let json_text = normalize_text(&raw_json, &replacements);
    let parsed_json: Value = serde_json::from_str(&json_text).expect("valid latest.json");

    let conn = Connection::open(&db_path).expect("open updated report database");
    let log_messages: Vec<Value> = outcome
        .logs
        .iter()
        .map(|log| {
            json!({
                "level": log.level,
                "message": normalize_text(&log.message, &replacements),
            })
        })
        .collect();

    let mut snapshot = json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Synthetic fixture replay generated by crates/glue-scas/tests/phase3_goldens.rs; no real or private AIS/Verzeichnisse/3GPP data.",
        "inputs": {
            "ais_pdf": AIS_FIXTURE_LABEL,
            "verzeichnisse_pdf": VERZ_FIXTURE_LABEL,
        },
        "outputs": {
            "markdown": format!("{GOLDEN_DIR}/ais_report_update.latest.md"),
            "json": format!("{GOLDEN_DIR}/ais_report_update.latest.json"),
        },
        "normalization": "Temporary directory paths are replaced with <TMP>; latest.json has no trailing newline by legacy contract.",
        "outcome": {
            "ais_version": outcome.ais_version,
            "refinement_count": outcome.refinement_count,
            "verdict_counts": outcome.verdict_counts,
            "warning_count": outcome.warning_count,
            "warnings": outcome.warnings,
            "download": outcome.download,
            "refresh_verzeichnisse": outcome.refresh_verzeichnisse,
            "ais_snapshot": snapshot_summary(&outcome.ais_snapshot),
            "verz_snapshot": snapshot_summary(&outcome.verz_snapshot),
            "logs": log_messages,
        },
        "latest_json": parsed_json,
        "database": ais_snapshot(&conn),
    });
    normalize_value(&mut snapshot, &replacements);
    (snapshot, markdown, json_text)
}

// --------------------------------------------------------------------------
// Tests and regeneration helper
// --------------------------------------------------------------------------

#[test]
fn zip_ingest_pipeline_golden() {
    let dir = tempdir().expect("tempdir");
    let actual = zip_ingest_snapshot(dir.path());
    assert_eq!(actual["first_ingest"]["doc_id"], "33129-1-020");
    assert_eq!(
        actual["first_ingest"]["document"]["sections"][0]["testcases"][0]["test_name"],
        "TC_INTEGRITY"
    );
    // The committed S2-11 DOCX sample uses Heading1 and a table, which
    // exercises the legacy parser's heading-level warning and table-cell
    // duplication; the golden pins those exact rows and logs.
    assert_eq!(actual["first_ingest"]["ingest_outcome"]["new_tests"], 2);
    assert_eq!(
        actual["second_ingest"]["ingest_outcome"]["existing_doc"],
        true
    );
    assert_eq!(actual["second_ingest"]["ingest_outcome"]["new_tests"], 0);
    assert_eq!(actual["database"]["doc"].as_array().unwrap().len(), 1);
    assert_eq!(actual["database"]["test"].as_array().unwrap().len(), 2);
    assert_eq!(
        actual["database"]["test_to_doc"].as_array().unwrap().len(),
        2
    );
    assert_json_golden("zip_ingest.golden.json", &actual);
}

#[test]
fn etsi_ingest_pipeline_golden() {
    let dir = tempdir().expect("tempdir");
    let actual = etsi_ingest_snapshot(dir.path());
    assert_eq!(
        actual["first_ingest"]["metadata"]["doc_id"],
        "NFV-SEC-029-5.3.1"
    );
    assert_eq!(actual["first_ingest"]["new_tests"], 1);
    assert_eq!(actual["second_ingest"]["existing_doc"], true);
    assert_eq!(actual["database"]["doc"].as_array().unwrap().len(), 1);
    assert_eq!(actual["database"]["test"].as_array().unwrap().len(), 1);
    assert_json_golden("etsi_ingest.golden.json", &actual);
}

#[test]
fn ais_report_update_pipeline_golden() {
    let dir = tempdir().expect("tempdir");
    let (actual, markdown, json_text) = ais_report_snapshot(dir.path());
    assert_eq!(actual["outcome"]["ais_version"], "9.9");
    assert_eq!(actual["outcome"]["refinement_count"], 1);
    assert_eq!(actual["outcome"]["warning_count"], 0);
    assert_eq!(
        actual["database"]["ais_refinement"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        actual["database"]["ais_refinement_link"][0]["doc_id"],
        "33999-j10"
    );
    assert_eq!(
        actual["database"]["ais_refinement_span"][0]["kind"],
        "strike"
    );
    assert_eq!(
        actual["database"]["ais_refinement_span"][1]["kind"],
        "underline"
    );
    assert_eq!(
        actual["latest_json"]["refinements"][0]["verdict"],
        "covered_identical"
    );
    assert_json_golden("ais_report_update.golden.json", &actual);

    let md_path = golden_dir().join("ais_report_update.latest.md");
    let expected_md = fs::read_to_string(&md_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", md_path.display()));
    assert_eq!(
        markdown, expected_md,
        "golden mismatch for {}; regenerate with: cargo test -p glue-scas --test phase3_goldens regenerate_phase3_goldens -- --ignored",
        md_path.display()
    );

    let json_path = golden_dir().join("ais_report_update.latest.json");
    let expected_json = fs::read_to_string(&json_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", json_path.display()));
    assert!(!expected_json.ends_with('\n'));
    assert_eq!(
        json_text, expected_json,
        "golden mismatch for {}; regenerate with: cargo test -p glue-scas --test phase3_goldens regenerate_phase3_goldens -- --ignored",
        json_path.display()
    );
}

#[test]
#[ignore = "regenerates committed phase 3 goldens; run with --ignored after reviewing behavior changes"]
fn regenerate_phase3_goldens() {
    fs::create_dir_all(golden_dir()).expect("create phase3 golden dir");

    let zip_dir = tempdir().expect("tempdir");
    write_json_golden(
        "zip_ingest.golden.json",
        &zip_ingest_snapshot(zip_dir.path()),
    )
    .expect("write zip golden");

    let etsi_dir = tempdir().expect("tempdir");
    write_json_golden(
        "etsi_ingest.golden.json",
        &etsi_ingest_snapshot(etsi_dir.path()),
    )
    .expect("write etsi golden");

    let ais_dir = tempdir().expect("tempdir");
    let (snapshot, markdown, json_text) = ais_report_snapshot(ais_dir.path());
    write_json_golden("ais_report_update.golden.json", &snapshot).expect("write ais golden");
    fs::write(golden_dir().join("ais_report_update.latest.md"), markdown)
        .expect("write ais markdown golden");
    fs::write(
        golden_dir().join("ais_report_update.latest.json"),
        json_text,
    )
    .expect("write ais json golden");
}
