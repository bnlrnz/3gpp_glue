//! Test-only builder for the synthetic SCAS fixture database.
//!
//! Loaded with `#[path = "support/fixture.rs"] mod fixture;` by SCAS golden
//! tests. The dataset is synthetic; see `fixtures/scas/README.md`.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::Value;

pub const DATASET_JSON: &str = include_str!("../../../../fixtures/scas/dataset.json");

/// Fixed update.log mtime used for deterministic status snapshots:
/// 2026-12-22T00:00:00Z.
pub const UPDATE_LOG_MTIME_SECONDS: u64 = 1_797_897_600;

const CORE_SCHEMA: &str = r#"
CREATE TABLE doc(
    doc_id PRIMARY KEY,
    doc_number,
    nf_name,
    release,
    mid_v,
    min_v,
    UNIQUE(doc_id)
);
CREATE TABLE test(
    test_id PRIMARY KEY,
    section_nr,
    section_title,
    threat_refs,
    test_name,
    req_name,
    req_ref,
    req_desc,
    purpose,
    pre_conditions,
    exec_steps,
    exp_results,
    evidence_form,
    UNIQUE(test_id)
);
CREATE TABLE test_to_doc(doc_id, test_id, UNIQUE(doc_id, test_id));
"#;

const FULL_AIS_SCHEMA: &str = r#"
CREATE TABLE ais_doc(
    ais_version, ais_date, source_file, sha256, ingested_at
);
CREATE TABLE ais_refinement(
    ais_version, sha256, refinement_id, doc_number, section_nr, occurrence,
    section_title, valid_as_of, test_name
);
CREATE TABLE ais_refinement_field(
    ais_version, sha256, refinement_id, field, baseline_text, refined_text,
    plain_text
);
CREATE TABLE ais_refinement_span(
    ais_version, sha256, refinement_id, field, kind, text, baseline_start,
    baseline_end, seq_no, token_start
);
CREATE TABLE ais_refinement_link(
    ais_version, sha256, refinement_id, doc_id, test_id, match_method,
    match_ratio, field_ratios
);
"#;

/// Older/partial AIS schema: missing `ais_doc.ingested_at`,
/// `ais_refinement_span.token_start` and `ais_refinement_link.field_ratios`.
const PARTIAL_AIS_SCHEMA: &str = r#"
CREATE TABLE ais_doc(
    ais_version, ais_date, source_file, sha256
);
CREATE TABLE ais_refinement(
    ais_version, sha256, refinement_id, doc_number, section_nr, occurrence,
    section_title, valid_as_of, test_name
);
CREATE TABLE ais_refinement_field(
    ais_version, sha256, refinement_id, field, baseline_text, refined_text,
    plain_text
);
CREATE TABLE ais_refinement_span(
    ais_version, sha256, refinement_id, field, kind, text, baseline_start,
    baseline_end, seq_no
);
CREATE TABLE ais_refinement_link(
    ais_version, sha256, refinement_id, doc_id, test_id, match_method,
    match_ratio
);
"#;

#[derive(Debug, Deserialize)]
struct Dataset {
    #[allow(dead_code)]
    schema_version: u32,
    #[allow(dead_code)]
    synthetic: bool,
    #[allow(dead_code)]
    provenance: String,
    docs: Vec<DocRow>,
    tests: Vec<TestRow>,
    test_to_doc: Vec<LinkRow>,
    ais_docs: Vec<AisDocRow>,
    ais_refinements: Vec<AisRefinementRow>,
    ais_refinement_fields: Vec<AisFieldRow>,
    ais_refinement_spans: Vec<AisSpanRow>,
    ais_refinement_links: Vec<AisLinkRow>,
}

#[derive(Debug, Deserialize)]
struct DocRow {
    doc_id: String,
    doc_number: String,
    nf_name: String,
    release: i64,
    mid_v: i64,
    min_v: i64,
}

#[derive(Debug, Deserialize)]
struct TestRow {
    test_id: Option<String>,
    section_nr: Option<String>,
    section_title: Option<String>,
    threat_refs: Option<String>,
    test_name: Option<String>,
    req_name: Option<String>,
    req_ref: Option<String>,
    req_desc: Option<String>,
    purpose: Option<String>,
    pre_conditions: Option<String>,
    exec_steps: Option<String>,
    exp_results: Option<String>,
    evidence_form: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LinkRow {
    doc_id: String,
    test_id: String,
}

#[derive(Debug, Deserialize)]
struct AisDocRow {
    ais_version: Option<String>,
    ais_date: Option<String>,
    source_file: Option<String>,
    sha256: Option<String>,
    ingested_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AisRefinementRow {
    ais_version: Option<String>,
    sha256: Option<String>,
    refinement_id: Option<String>,
    doc_number: Option<String>,
    section_nr: Option<String>,
    occurrence: Option<i64>,
    section_title: Option<String>,
    valid_as_of: Option<String>,
    test_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AisFieldRow {
    ais_version: Option<String>,
    sha256: Option<String>,
    refinement_id: Option<String>,
    field: Option<String>,
    baseline_text: Option<String>,
    refined_text: Option<String>,
    plain_text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AisSpanRow {
    ais_version: Option<String>,
    sha256: Option<String>,
    refinement_id: Option<String>,
    field: Option<String>,
    kind: Option<String>,
    text: Option<String>,
    baseline_start: Option<i64>,
    baseline_end: Option<i64>,
    seq_no: Option<i64>,
    token_start: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct AisLinkRow {
    ais_version: Option<String>,
    sha256: Option<String>,
    refinement_id: Option<String>,
    doc_id: Option<String>,
    test_id: Option<String>,
    match_method: Option<String>,
    match_ratio: Option<f64>,
    field_ratios: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AisMode {
    None,
    Full,
    Partial,
}

fn parsed_dataset() -> Dataset {
    serde_json::from_str(DATASET_JSON).expect("synthetic SCAS dataset is valid JSON")
}

/// Raw dataset JSON as a `serde_json::Value` for validation tests.
pub fn load_dataset() -> Value {
    serde_json::from_str(DATASET_JSON).expect("synthetic SCAS dataset is valid JSON")
}

/// Full legacy SCAS schema with every AIS table and optional column.
pub fn build_full_db(dir: &Path) -> PathBuf {
    build_db(dir, AisMode::Full)
}

/// Core tables only, matching an old SCAS database without any AIS tables.
pub fn build_no_ais_db(dir: &Path) -> PathBuf {
    build_db(dir, AisMode::None)
}

/// Alias for [`build_no_ais_db`]: core `doc`/`test`/`test_to_doc` only.
pub fn build_core_only_without_ais(dir: &Path) -> PathBuf {
    build_no_ais_db(dir)
}

/// AIS tables with optional columns omitted: no `ais_doc.ingested_at`, no
/// `ais_refinement_span.token_start` and no
/// `ais_refinement_link.field_ratios`.
pub fn build_partial_ais_db(dir: &Path) -> PathBuf {
    build_db(dir, AisMode::Partial)
}

/// Write a synthetic update log with a fixed mtime so status snapshots are
/// deterministic.
pub fn write_update_log(dir: &Path) -> PathBuf {
    let path = dir.join("update.log");
    fs::write(
        &path,
        "<script>alert('synthetic fixture')</script>\n2026-12-22 synthetic refresh\n",
    )
    .expect("write fixture update log");
    let file = fs::File::options()
        .write(true)
        .open(&path)
        .expect("open fixture update log");
    file.set_modified(UNIX_EPOCH + Duration::from_secs(UPDATE_LOG_MTIME_SECONDS))
        .expect("set fixture update log mtime");
    path
}

fn build_db(dir: &Path, mode: AisMode) -> PathBuf {
    let data = parsed_dataset();
    let path = dir.join("scas.db");
    if path.exists() {
        fs::remove_file(&path).expect("remove existing fixture database");
    }
    let mut conn = Connection::open(&path).expect("create fixture database");
    conn.execute_batch(CORE_SCHEMA)
        .expect("create SCAS core tables");
    match mode {
        AisMode::None => {}
        AisMode::Full => conn
            .execute_batch(FULL_AIS_SCHEMA)
            .expect("create full AIS tables"),
        AisMode::Partial => conn
            .execute_batch(PARTIAL_AIS_SCHEMA)
            .expect("create partial AIS tables"),
    }

    let tx = conn.transaction().expect("start fixture transaction");
    for doc in &data.docs {
        tx.execute(
            "INSERT INTO doc VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                doc.doc_id,
                doc.doc_number,
                doc.nf_name,
                doc.release,
                doc.mid_v,
                doc.min_v
            ],
        )
        .expect("insert fixture doc");
    }
    for test in &data.tests {
        tx.execute(
            "INSERT INTO test VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                test.test_id,
                test.section_nr,
                test.section_title,
                test.threat_refs,
                test.test_name,
                test.req_name,
                test.req_ref,
                test.req_desc,
                test.purpose,
                test.pre_conditions,
                test.exec_steps,
                test.exp_results,
                test.evidence_form
            ],
        )
        .expect("insert fixture test");
    }
    for link in &data.test_to_doc {
        tx.execute(
            "INSERT INTO test_to_doc VALUES(?1,?2)",
            params![link.doc_id, link.test_id],
        )
        .expect("insert fixture test_to_doc link");
    }

    if mode != AisMode::None {
        insert_ais_rows(&tx, &data, mode).expect("insert fixture AIS rows");
    }
    tx.commit().expect("commit fixture database");
    path
}

fn insert_ais_rows(conn: &Connection, data: &Dataset, mode: AisMode) -> rusqlite::Result<()> {
    for doc in &data.ais_docs {
        match mode {
            AisMode::Full => conn.execute(
                "INSERT INTO ais_doc VALUES(?1,?2,?3,?4,?5)",
                params![
                    doc.ais_version,
                    doc.ais_date,
                    doc.source_file,
                    doc.sha256,
                    doc.ingested_at
                ],
            )?,
            AisMode::Partial => conn.execute(
                "INSERT INTO ais_doc(ais_version, ais_date, source_file, sha256) \
                 VALUES(?1,?2,?3,?4)",
                params![doc.ais_version, doc.ais_date, doc.source_file, doc.sha256],
            )?,
            AisMode::None => unreachable!("AIS rows are not inserted without AIS tables"),
        };
    }
    for refinement in &data.ais_refinements {
        conn.execute(
            "INSERT INTO ais_refinement VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                refinement.ais_version,
                refinement.sha256,
                refinement.refinement_id,
                refinement.doc_number,
                refinement.section_nr,
                refinement.occurrence,
                refinement.section_title,
                refinement.valid_as_of,
                refinement.test_name
            ],
        )?;
    }
    for field in &data.ais_refinement_fields {
        conn.execute(
            "INSERT INTO ais_refinement_field VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                field.ais_version,
                field.sha256,
                field.refinement_id,
                field.field,
                field.baseline_text,
                field.refined_text,
                field.plain_text
            ],
        )?;
    }
    for span in &data.ais_refinement_spans {
        match mode {
            AisMode::Full => conn.execute(
                "INSERT INTO ais_refinement_span VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    span.ais_version,
                    span.sha256,
                    span.refinement_id,
                    span.field,
                    span.kind,
                    span.text,
                    span.baseline_start,
                    span.baseline_end,
                    span.seq_no,
                    span.token_start
                ],
            )?,
            AisMode::Partial => conn.execute(
                "INSERT INTO ais_refinement_span(\
                     ais_version, sha256, refinement_id, field, kind, text, \
                     baseline_start, baseline_end, seq_no\
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    span.ais_version,
                    span.sha256,
                    span.refinement_id,
                    span.field,
                    span.kind,
                    span.text,
                    span.baseline_start,
                    span.baseline_end,
                    span.seq_no
                ],
            )?,
            AisMode::None => unreachable!("AIS rows are not inserted without AIS tables"),
        };
    }
    for link in &data.ais_refinement_links {
        match mode {
            AisMode::Full => conn.execute(
                "INSERT INTO ais_refinement_link VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    link.ais_version,
                    link.sha256,
                    link.refinement_id,
                    link.doc_id,
                    link.test_id,
                    link.match_method,
                    link.match_ratio,
                    link.field_ratios
                ],
            )?,
            AisMode::Partial => conn.execute(
                "INSERT INTO ais_refinement_link(\
                     ais_version, sha256, refinement_id, doc_id, test_id, \
                     match_method, match_ratio\
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    link.ais_version,
                    link.sha256,
                    link.refinement_id,
                    link.doc_id,
                    link.test_id,
                    link.match_method,
                    link.match_ratio
                ],
            )?,
            AisMode::None => unreachable!("AIS rows are not inserted without AIS tables"),
        };
    }
    Ok(())
}
