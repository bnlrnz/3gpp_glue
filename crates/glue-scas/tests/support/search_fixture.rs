//! Test-only synthetic database builder for SCAS search tests.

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

pub const FULL_AIS_SCHEMA: &str = r#"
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

#[derive(Debug, Clone, Copy)]
pub struct TestRow<'a> {
    pub test_id: &'a str,
    pub section_nr: Option<&'a str>,
    pub section_title: Option<&'a str>,
    pub threat_refs: Option<&'a str>,
    pub test_name: Option<&'a str>,
    pub req_name: Option<&'a str>,
    pub req_ref: Option<&'a str>,
    pub req_desc: Option<&'a str>,
    pub purpose: Option<&'a str>,
    pub pre_conditions: Option<&'a str>,
    pub exec_steps: Option<&'a str>,
    pub exp_results: Option<&'a str>,
    pub evidence_form: Option<&'a str>,
}

impl<'a> TestRow<'a> {
    pub fn new(
        test_id: &'a str,
        section_nr: Option<&'a str>,
        section_title: Option<&'a str>,
        test_name: Option<&'a str>,
    ) -> Self {
        Self {
            test_id,
            section_nr,
            section_title,
            threat_refs: Some("TR 33.926"),
            test_name,
            req_name: Some("Requirement"),
            req_ref: Some("TS 33.501"),
            req_desc: Some("Requirement description"),
            purpose: Some("Purpose"),
            pre_conditions: Some("Pre-condition"),
            exec_steps: Some("Execution step"),
            exp_results: Some("Expected result"),
            evidence_form: Some("Evidence"),
        }
    }

    pub fn with_req_name(mut self, req_name: Option<&'a str>) -> Self {
        self.req_name = req_name;
        self
    }
}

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
            .execute_batch(FULL_AIS_SCHEMA)
            .expect("create AIS schema");
    }

    pub fn doc(&self, doc_id: &str, doc_number: &str, nf_name: &str, release: Option<i64>) {
        self.doc_full(
            doc_id,
            Some(doc_number),
            Some(nf_name),
            release,
            Some(0),
            Some(0),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn doc_full(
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

    pub fn insert_test(&self, row: TestRow<'_>) {
        self.conn
            .execute(
                "INSERT INTO test VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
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
                    row.evidence_form
                ],
            )
            .expect("insert test");
    }

    pub fn test_linked(&self, doc_id: &str, row: TestRow<'_>) {
        self.insert_test(row);
        self.link(doc_id, row.test_id);
    }

    pub fn link(&self, doc_id: &str, test_id: &str) {
        self.conn
            .execute(
                "INSERT INTO test_to_doc VALUES(?1,?2)",
                params![doc_id, test_id],
            )
            .expect("link test to doc");
    }

    pub fn ais_doc(&self, ais_version: &str, sha256: &str, ingested_at: &str) {
        self.conn
            .execute(
                "INSERT INTO ais_doc VALUES(?1,?2,?3,?4,?5)",
                params![ais_version, "", "AIS_N2.pdf", sha256, ingested_at],
            )
            .expect("insert ais_doc");
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ais_refinement(
        &self,
        ais_version: &str,
        sha256: &str,
        refinement_id: &str,
        doc_number: &str,
        section_nr: &str,
        occurrence: Option<i64>,
        test_name: &str,
    ) {
        self.conn
            .execute(
                "INSERT INTO ais_refinement VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    ais_version,
                    sha256,
                    refinement_id,
                    doc_number,
                    section_nr,
                    occurrence,
                    "",
                    "",
                    test_name
                ],
            )
            .expect("insert ais_refinement");
    }
}
