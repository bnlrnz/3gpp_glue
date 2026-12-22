//! Test-only synthetic SCAS database builder for compare tests.

#![allow(dead_code)]

use std::path::Path;

use rusqlite::{params, Connection};

pub const CORE_SCHEMA: &str = r#"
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

pub const AIS_SCHEMA: &str = r#"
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

pub struct Fixture {
    conn: Connection,
}

impl Fixture {
    pub fn new(path: &Path) -> Self {
        let conn = Connection::open(path).expect("open test database");
        conn.execute_batch(CORE_SCHEMA).expect("create core schema");
        Self { conn }
    }

    pub fn add_ais_schema(&self) {
        self.conn
            .execute_batch(AIS_SCHEMA)
            .expect("create AIS schema");
    }

    #[allow(clippy::too_many_arguments)]
    pub fn doc(
        &self,
        doc_id: &str,
        doc_number: Option<&str>,
        nf_name: Option<&str>,
        release: Option<i64>,
        mid_v: Option<i64>,
        min_v: Option<i64>,
    ) {
        self.conn
            .execute(
                "INSERT INTO doc VALUES(?1,?2,?3,?4,?5,?6)",
                params![doc_id, doc_number, nf_name, release, mid_v, min_v],
            )
            .expect("insert doc");
    }

    pub fn doc_release(&self, doc_id: &str, doc_number: &str, nf_name: &str, release: i64) {
        self.doc(
            doc_id,
            Some(doc_number),
            Some(nf_name),
            Some(release),
            Some(0),
            Some(0),
        );
    }

    pub fn test(
        &self,
        test_id: &str,
        doc_id: &str,
        section_nr: Option<&str>,
        section_title: Option<&str>,
        test_name: Option<&str>,
    ) {
        self.conn
            .execute(
                "INSERT INTO test VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    test_id,
                    section_nr,
                    section_title,
                    "TR 33.926",
                    test_name,
                    "Requirement",
                    "TS 33.501",
                    "Requirement description",
                    "Purpose",
                    "Pre-condition",
                    "Execution step",
                    "Expected result",
                    "Evidence",
                ],
            )
            .expect("insert test");
        self.link(doc_id, test_id);
    }

    pub fn link(&self, doc_id: &str, test_id: &str) {
        self.conn
            .execute(
                "INSERT INTO test_to_doc VALUES(?1,?2)",
                params![doc_id, test_id],
            )
            .expect("link test");
    }

    pub fn set_test_field(&self, test_id: &str, field: &str, value: Option<&str>) {
        let column = match field {
            "section_nr" | "section_title" | "threat_refs" | "test_name" | "req_name"
            | "req_ref" | "req_desc" | "purpose" | "pre_conditions" | "exec_steps"
            | "exp_results" | "evidence_form" => field,
            other => panic!("unknown test field {other}"),
        };
        self.conn
            .execute(
                &format!("UPDATE test SET {column} = ?1 WHERE test_id = ?2"),
                params![value, test_id],
            )
            .expect("update test field");
    }

    pub fn add_ais_doc(&self, version: &str, sha: &str, ingested_at: &str) {
        self.conn
            .execute(
                "INSERT INTO ais_doc VALUES(?1,?2,?3,?4,?5)",
                params![
                    version,
                    "01.01.2026",
                    format!("AIS_{version}.pdf"),
                    sha,
                    ingested_at
                ],
            )
            .expect("insert ais_doc");
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_ais_refinement(
        &self,
        version: &str,
        sha: &str,
        refinement_id: &str,
        doc_number: &str,
        section_nr: &str,
        occurrence: Option<i64>,
        section_title: &str,
        valid_as_of: &str,
        test_name: &str,
    ) {
        self.conn
            .execute(
                "INSERT INTO ais_refinement VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    version,
                    sha,
                    refinement_id,
                    doc_number,
                    section_nr,
                    occurrence,
                    section_title,
                    valid_as_of,
                    test_name
                ],
            )
            .expect("insert ais_refinement");
    }
}
