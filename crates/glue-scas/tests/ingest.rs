//! Focused tests for the SCAS schema/metadata/writer layer (S3-02).

use rusqlite::types::Value;
use rusqlite::Connection;
use tempfile::tempdir;

use glue_scas::ingest::*;
use glue_scas::parser::{parse_text, ScasDocument, ScasSection, ScasTestcase};

const LEGACY_SCHEMA: &str = r#"
CREATE TABLE doc(doc_id PRIMARY KEY, doc_number, nf_name, release, mid_v, min_v, UNIQUE(doc_id));
CREATE TABLE test(test_id PRIMARY KEY, section_nr, section_title, threat_refs, test_name,
    req_name, req_ref, req_desc, purpose, pre_conditions, exec_steps, exp_results,
    evidence_form, UNIQUE(test_id));
CREATE TABLE test_to_doc(doc_id, test_id, UNIQUE(doc_id, test_id));
"#;

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    names
}

fn table_names(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    names
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn sample_testcase(test_name: &str) -> ScasTestcase {
    ScasTestcase {
        header: String::new(),
        test_name: test_name.to_owned(),
        purpose: format!("Purpose {test_name}"),
        pre_conditions: "Pre".to_owned(),
        exec_steps: "Steps".to_owned(),
        exp_results: "Results".to_owned(),
        evidence_form: "Evidence".to_owned(),
    }
}

fn sample_section(section_nr: &str, section_title: &str, test_name: &str) -> ScasSection {
    ScasSection {
        section_nr: section_nr.to_owned(),
        section_title: section_title.to_owned(),
        req_name: "Req".to_owned(),
        req_ref: "Ref".to_owned(),
        req_desc: "Desc".to_owned(),
        threat_refs: "Threat".to_owned(),
        testcases: vec![sample_testcase(test_name)],
    }
}

fn sample_document(doc_file: &str) -> ScasDocument {
    ScasDocument {
        doc_file: doc_file.to_owned(),
        sections: vec![sample_section("4.2.1", "Title", "TC_A")],
    }
}

#[test]
fn core_schema_is_created_idempotently_with_legacy_shape() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_core_schema(&conn).unwrap();
    ensure_core_schema(&conn).unwrap();

    assert_eq!(table_names(&conn), vec!["doc", "test", "test_to_doc"]);
    assert_eq!(
        table_columns(&conn, "doc"),
        vec![
            "doc_id",
            "doc_number",
            "nf_name",
            "release",
            "mid_v",
            "min_v"
        ]
    );
    assert_eq!(
        table_columns(&conn, "test"),
        vec![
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
        ]
    );
    assert_eq!(
        table_columns(&conn, "test_to_doc"),
        vec!["doc_id", "test_id"]
    );

    // UNIQUE constraints make INSERT OR IGNORE skip duplicates.
    conn.execute(
        "INSERT OR IGNORE INTO doc VALUES('33511-k10','33511','gNB',20,'1','0')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO doc VALUES('33511-k10','33511','gNB',20,'1','0')",
        [],
    )
    .unwrap();
    assert_eq!(count(&conn, "doc"), 1);
}

#[test]
fn precreated_legacy_schema_is_compatible() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(LEGACY_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO doc VALUES('10000-a00','10000','Old',17,0,0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO test VALUES('old-test','1.1','Old','Threat','TC_OLD','Req','Ref','Desc','Purpose','Pre','Steps','Res','Ev')",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO test_to_doc VALUES('10000-a00','old-test')", [])
        .unwrap();

    let outcome = ingest_document(
        &conn,
        &sample_document("33524-100.md"),
        &DocMetadataInput::default(),
    )
    .unwrap();
    assert!(!outcome.existing_doc);
    assert_eq!(outcome.new_tests, 1);
    assert_eq!(count(&conn, "doc"), 2);
    assert_eq!(count(&conn, "test"), 2);
    assert_eq!(count(&conn, "test_to_doc"), 2);
    let old_nf: String = conn
        .query_row(
            "SELECT nf_name FROM doc WHERE doc_id='10000-a00'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_nf, "Old");
}

#[test]
fn metadata_derivation_matches_legacy_3gpp_rules() {
    let meta = derive_doc_metadata("33511-k10.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.doc_id, "33511-k10");
    assert_eq!(meta.doc_number, "33511");
    assert_eq!(meta.nf_name, "gNB");
    assert_eq!(meta.release, 20);
    assert_eq!(meta.mid_v, SqlValue::Text("1".to_owned()));
    assert_eq!(meta.min_v, SqlValue::Text("0".to_owned()));
    assert_eq!(meta.version, "k10");

    let meta = derive_doc_metadata("33524-100.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(
        (meta.doc_id.as_str(), meta.doc_number.as_str(), meta.release),
        ("33524-100", "33524", 1)
    );
    assert_eq!(meta.mid_v, SqlValue::Text("0".to_owned()));
    assert_eq!(meta.min_v, SqlValue::Text("0".to_owned()));
    assert_eq!(meta.nf_name, "Container");

    let meta = derive_doc_metadata("33524-020.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.release, 0);
    assert_eq!(meta.mid_v, SqlValue::Text("2".to_owned()));
    assert_eq!(meta.min_v, SqlValue::Text("0".to_owned()));

    let meta = derive_doc_metadata("33524-000.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.release, 0);
    assert_eq!(meta.mid_v, SqlValue::Text("0".to_owned()));
    assert_eq!(meta.min_v, SqlValue::Text("0".to_owned()));
}

#[test]
fn nf_name_map_contains_all_legacy_entries() {
    assert_eq!(NF_NAME_MAP.len(), 33);
    assert_eq!(nf_name_for("33524"), "Container");
    assert_eq!(nf_name_for("33531"), "CAPIF");
    assert_eq!(nf_name_for("33546"), "NR Femto");
    assert_eq!(nf_name_for("33250"), "PGW");
    assert_eq!(nf_name_for("33547"), "NR Femto SeGW");
    assert_eq!(nf_name_for("33129-1"), "LI baseline");
    assert_eq!(nf_name_for("33129-2"), "LI embedded");
    assert_eq!(nf_name_for("33116"), "MME");
    assert_eq!(nf_name_for("33818"), "VirtNP");
    assert_eq!(nf_name_for("99999"), "");

    let meta = derive_doc_metadata("33531-k00.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.nf_name, "CAPIF");
    let meta = derive_doc_metadata("33546-k00.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.nf_name, "NR Femto");
    let meta = derive_doc_metadata("33250-k00.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.nf_name, "PGW");
}

#[test]
fn metadata_derivation_handles_multipart_dotted_and_overrides() {
    let meta = derive_doc_metadata("33129-1-020.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.doc_id, "33129-1-020");
    assert_eq!(meta.doc_number, "33129-1");
    assert_eq!(meta.nf_name, "LI baseline");
    assert_eq!(meta.version, "020");
    assert_eq!(meta.release, 0);
    assert_eq!(meta.mid_v, SqlValue::Text("2".to_owned()));
    assert_eq!(meta.min_v, SqlValue::Text("0".to_owned()));

    let etsi_input = DocMetadataInput {
        doc_number: Some("NFV-SEC-029".to_owned()),
        nf_name: Some("VIM".to_owned()),
        doc_id: None,
        version: Some("5.3.1".to_owned()),
    };
    let meta = derive_doc_metadata("NFV-SEC-029-5.3.1.md", &etsi_input).unwrap();
    assert_eq!(meta.doc_id, "NFV-SEC-029-5.3.1");
    assert_eq!(meta.doc_number, "NFV-SEC-029");
    assert_eq!(meta.nf_name, "VIM");
    assert_eq!(meta.version, "5.3.1");
    assert_eq!(meta.release, 5);
    assert_eq!(meta.mid_v, SqlValue::Integer(3));
    assert_eq!(meta.min_v, SqlValue::Integer(1));

    // Without explicit overrides the dotted version still derives from the
    // last dash component and the doc number from the leading components.
    let meta = derive_doc_metadata("NFV-SEC-029-5.3.1.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.doc_number, "NFV-SEC-029");
    assert_eq!(meta.nf_name, "");
    assert_eq!(meta.release, 5);
    assert_eq!(meta.mid_v, SqlValue::Integer(3));
    assert_eq!(meta.min_v, SqlValue::Integer(1));

    // Non-digit dotted components become 0, including missing/trailing parts.
    let meta = derive_doc_metadata("NFV-SEC-028-5.x.3.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.release, 5);
    assert_eq!(meta.mid_v, SqlValue::Integer(0));
    assert_eq!(meta.min_v, SqlValue::Integer(3));
    let meta = derive_doc_metadata("NFV-SEC-028-5.3.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.mid_v, SqlValue::Integer(3));
    assert_eq!(meta.min_v, SqlValue::Integer(0));

    // Custom overrides win; the nf_name map is not consulted.
    let overrides = DocMetadataInput {
        doc_number: Some("99999".to_owned()),
        nf_name: Some("Custom NF".to_owned()),
        doc_id: Some("custom-id".to_owned()),
        version: Some("j30".to_owned()),
    };
    let meta = derive_doc_metadata("33524-100.md", &overrides).unwrap();
    assert_eq!(meta.doc_id, "custom-id");
    assert_eq!(meta.doc_number, "99999");
    assert_eq!(meta.nf_name, "Custom NF");
    assert_eq!(meta.version, "j30");
    assert_eq!(meta.release, 19);
    assert_eq!(meta.mid_v, SqlValue::Text("3".to_owned()));
    assert_eq!(meta.min_v, SqlValue::Text("0".to_owned()));

    // Python truthiness: empty version/doc_number/doc_id fall back, while an
    // explicit empty nf_name suppresses the map lookup.
    let empty_overrides = DocMetadataInput {
        doc_number: Some(String::new()),
        nf_name: Some(String::new()),
        doc_id: Some(String::new()),
        version: Some(String::new()),
    };
    let meta = derive_doc_metadata("33524-100.md", &empty_overrides).unwrap();
    assert_eq!(meta.doc_id, "33524-100");
    assert_eq!(meta.doc_number, "33524");
    assert_eq!(meta.nf_name, "");
    assert_eq!(meta.version, "100");
    assert_eq!(meta.release, 1);
}

#[test]
fn metadata_derivation_edge_names_and_malformed_versions() {
    // Only the first ".md" marker is stripped.
    let meta = derive_doc_metadata("33511-k10.md.extra.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.doc_id, "33511-k10");
    assert_eq!(meta.version, "k10");

    // A name without ".md" keeps the full filename and any other extension.
    let meta = derive_doc_metadata("33511-k10", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.doc_id, "33511-k10");
    assert_eq!(meta.doc_number, "33511");
    assert_eq!(meta.release, 20);

    let meta = derive_doc_metadata("33511-k10.docx", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.doc_id, "33511-k10.docx");
    assert_eq!(meta.version, "k10.docx");
    assert_eq!(meta.release, 0);
    assert_eq!(meta.mid_v, SqlValue::Integer(0));
    assert_eq!(meta.min_v, SqlValue::Integer(0));

    // Uppercase letters follow ord(ch) - 87 and clamp to 0.
    let meta = derive_doc_metadata("33511-K10.md", &DocMetadataInput::default()).unwrap();
    assert_eq!(meta.release, 0);
    assert_eq!(meta.mid_v, SqlValue::Text("1".to_owned()));
    assert_eq!(meta.min_v, SqlValue::Text("0".to_owned()));

    // Empty/short non-dotted tokens return a typed error rather than panic.
    for source in ["a.md", "x-y.md", ""] {
        let error = derive_doc_metadata(source, &DocMetadataInput::default()).unwrap_err();
        assert!(matches!(error, IngestError::InvalidVersion { .. }));
    }
}

#[test]
fn stored_mid_v_and_min_v_preserve_legacy_sqlite_types() {
    let conn = Connection::open_in_memory().unwrap();

    ingest_document(
        &conn,
        &ScasDocument {
            doc_file: "33524-100.md".to_owned(),
            sections: Vec::new(),
        },
        &DocMetadataInput::default(),
    )
    .unwrap();

    let etsi_input = DocMetadataInput {
        doc_number: Some("NFV-SEC-029".to_owned()),
        nf_name: Some("VIM".to_owned()),
        doc_id: None,
        version: Some("5.3.1".to_owned()),
    };
    ingest_document(
        &conn,
        &ScasDocument {
            doc_file: "NFV-SEC-029-5.3.1.md".to_owned(),
            sections: Vec::new(),
        },
        &etsi_input,
    )
    .unwrap();

    let (release, mid_v, min_v): (Value, Value, Value) = conn
        .query_row(
            "SELECT release, mid_v, min_v FROM doc WHERE doc_id='33524-100'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(release, Value::Integer(1));
    assert_eq!(mid_v, Value::Text("0".to_owned()));
    assert_eq!(min_v, Value::Text("0".to_owned()));
    let types: (String, String, String) = conn
        .query_row(
            "SELECT typeof(release), typeof(mid_v), typeof(min_v) FROM doc WHERE doc_id='33524-100'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        types,
        ("integer".to_owned(), "text".to_owned(), "text".to_owned())
    );

    let (release, mid_v, min_v): (Value, Value, Value) = conn
        .query_row(
            "SELECT release, mid_v, min_v FROM doc WHERE doc_id='NFV-SEC-029-5.3.1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(release, Value::Integer(5));
    assert_eq!(mid_v, Value::Integer(3));
    assert_eq!(min_v, Value::Integer(1));
    let types: (String, String, String) = conn
        .query_row(
            "SELECT typeof(release), typeof(mid_v), typeof(min_v) FROM doc WHERE doc_id='NFV-SEC-029-5.3.1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        types,
        (
            "integer".to_owned(),
            "integer".to_owned(),
            "integer".to_owned()
        )
    );
}

#[test]
fn append_only_ingestion_skips_existing_doc_and_refreshes_only_metadata() {
    let conn = Connection::open_in_memory().unwrap();
    let doc = sample_document("33511-k10.md");
    let first = ingest_document(&conn, &doc, &DocMetadataInput::default()).unwrap();
    assert!(!first.existing_doc);
    assert!(!first.metadata_updated);
    assert_eq!(first.new_tests, 1);
    assert_eq!(first.total_tests, 1);
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 1);
    let snapshot = |conn: &Connection| -> Vec<(String, String, String)> {
        let mut stmt = conn
            .prepare("SELECT test_id, section_nr, test_name FROM test ORDER BY test_id")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let tests_before = snapshot(&conn);

    // Exact re-ingest does nothing.
    let second = ingest_document(&conn, &doc, &DocMetadataInput::default()).unwrap();
    assert!(second.existing_doc);
    assert!(!second.metadata_updated);
    assert_eq!(second.new_tests, 0);
    assert_eq!(second.total_tests, 0);
    assert!(second.info_logs.is_empty());
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 1);
    assert_eq!(snapshot(&conn), tests_before);

    // Changed document content for the same doc_id is ignored.
    let mut changed_doc = doc.clone();
    changed_doc
        .sections
        .push(sample_section("5.1.1", "New", "TC_NEW"));
    changed_doc.sections[0].testcases[0].purpose = "Changed purpose".to_owned();
    let third = ingest_document(&conn, &changed_doc, &DocMetadataInput::default()).unwrap();
    assert!(third.existing_doc);
    assert!(!third.metadata_updated);
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(snapshot(&conn), tests_before);

    // Metadata-only change updates the doc row; tests stay untouched.
    let metadata_update = DocMetadataInput {
        nf_name: Some("Changed NF".to_owned()),
        ..DocMetadataInput::default()
    };
    let fourth = ingest_document(&conn, &changed_doc, &metadata_update).unwrap();
    assert!(fourth.existing_doc);
    assert!(fourth.metadata_updated);
    assert_eq!(fourth.new_tests, 0);
    assert_eq!(fourth.total_tests, 0);
    assert_eq!(fourth.info_logs.len(), 1);
    assert!(fourth.info_logs[0].contains("updating document metadata"));
    assert!(fourth.info_logs[0].contains("'Changed NF'"));
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 1);
    assert_eq!(snapshot(&conn), tests_before);
    let nf_name: String = conn
        .query_row(
            "SELECT nf_name FROM doc WHERE doc_id='33511-k10'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(nf_name, "Changed NF");

    // Repeating with the same refreshed metadata is a no-op again.
    let fifth = ingest_document(&conn, &doc, &metadata_update).unwrap();
    assert!(fifth.existing_doc);
    assert!(!fifth.metadata_updated);
}

#[test]
fn existing_document_metadata_is_refreshed_like_legacy_test() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(LEGACY_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO doc VALUES('33524-100', '33524', '', 0, '0', '0')",
        [],
    )
    .unwrap();

    let outcome = ingest_document(
        &conn,
        &sample_document("33524-100.md"),
        &DocMetadataInput::default(),
    )
    .unwrap();
    assert!(outcome.existing_doc);
    assert!(outcome.metadata_updated);
    assert_eq!(outcome.new_tests, 0);
    assert_eq!(outcome.total_tests, 0);
    assert_eq!(
        outcome.info_logs,
        vec![
            "Container: 33524-100: updating document metadata ('33524', '', 0, '0', '0') -> ('33524', 'Container', 1, '0', '0')"
                .to_owned()
        ]
    );

    let (doc_id, doc_number, nf_name, release, mid_v, min_v): (
        String,
        String,
        String,
        Value,
        Value,
        Value,
    ) = conn
        .query_row(
            "SELECT doc_id, doc_number, nf_name, release, mid_v, min_v FROM doc",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(doc_id, "33524-100");
    assert_eq!(doc_number, "33524");
    assert_eq!(nf_name, "Container");
    assert_eq!(release, Value::Integer(1));
    assert_eq!(mid_v, Value::Text("0".to_owned()));
    assert_eq!(min_v, Value::Text("0".to_owned()));
    // Tests are untouched and no new tests are appended for an existing doc.
    assert_eq!(count(&conn, "test"), 0);
    assert_eq!(count(&conn, "test_to_doc"), 0);
}

#[test]
fn parser_roundtrip_ingests_sections_occurrence_suffixes_and_logs() {
    let markdown = "\
#### 4.1.1 First section
Requirement Name: Req One
Requirement Reference: Ref One
Requirement Description: Desc One
Threat Reference: Threat One
Test Name: TC_ONE
Purpose: Purpose One
Pre-Conditions: Pre One
Execution Steps: Step One
Expected Results: Result One
Expected format of evidence: Evidence One
Test Name: TC_TWO
Purpose: Purpose Two
Pre-Conditions: Pre Two
Execution Steps: Step Two
Expected Results: Result Two
Expected format of evidence: Evidence Two
#### 4.2.1 Second section
Requirement Name: Req Two
Requirement Reference: Ref Two
Requirement Description: Desc Two
Threat Reference: Threat Two
Test Name: TC_THREE
Purpose: Purpose Three
Pre-Conditions: Pre Three
Execution Steps: Step Three
Expected Results: Result Three
Expected format of evidence: Evidence Three
Test Name: TC_FOUR
Purpose: Purpose Four
Pre-Conditions: Pre Four
Execution Steps: Step Four
Expected Results: Result Four
Expected format of evidence: Evidence Four
##### Annex A
";
    let parsed = parse_text(markdown, "33511-k10.md");
    assert_eq!(parsed.document.sections.len(), 2);
    assert_eq!(parsed.document.sections[0].testcases.len(), 2);
    assert_eq!(parsed.document.sections[1].testcases.len(), 2);

    let conn = Connection::open_in_memory().unwrap();
    let outcome = ingest_document(&conn, &parsed.document, &DocMetadataInput::default()).unwrap();
    assert!(!outcome.existing_doc);
    assert_eq!(outcome.new_tests, 4);
    assert_eq!(outcome.total_tests, 4);
    assert_eq!(outcome.skipped_sections, 0);
    assert!(
        outcome.warnings.is_empty(),
        "warnings: {:?}",
        outcome.warnings
    );
    assert_eq!(
        outcome.info_logs[0],
        "gNB: 33511-k10: New Document (4 new/modified tests of 4 total tests)"
    );
    assert_eq!(
        outcome.info_logs[1..],
        [
            "gNB: 33511-k10: [4.1.1] First section",
            "gNB: 33511-k10: [4.1.1(2)] First section",
            "gNB: 33511-k10: [4.2.1] Second section",
            "gNB: 33511-k10: [4.2.1(2)] Second section",
        ]
    );

    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 4);
    assert_eq!(count(&conn, "test_to_doc"), 4);

    let mut stmt = conn
        .prepare(
            "SELECT test_id, section_nr, section_title, threat_refs, test_name, req_name, \
             req_ref, req_desc, purpose, pre_conditions, exec_steps, exp_results, evidence_form \
             FROM test ORDER BY rowid",
        )
        .unwrap();
    let rows: Vec<TestRow> = stmt
        .query_map([], |row| {
            Ok(TestRow {
                test_id: row.get(0)?,
                section_nr: row.get(1)?,
                section_title: row.get(2)?,
                threat_refs: row.get(3)?,
                test_name: row.get(4)?,
                req_name: row.get(5)?,
                req_ref: row.get(6)?,
                req_desc: row.get(7)?,
                purpose: row.get(8)?,
                pre_conditions: row.get(9)?,
                exec_steps: row.get(10)?,
                exp_results: row.get(11)?,
                evidence_form: row.get(12)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter()
            .map(|row| row.section_nr.as_str())
            .collect::<Vec<_>>(),
        vec!["4.1.1", "4.1.1(2)", "4.2.1", "4.2.1(2)"]
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.test_name.as_str())
            .collect::<Vec<_>>(),
        vec!["TC_ONE", "TC_TWO", "TC_THREE", "TC_FOUR"]
    );
    assert_eq!(rows[0].req_ref, "Ref One");
    assert_eq!(rows[0].purpose, "Purpose One");
    assert_eq!(rows[1].evidence_form, "Evidence Two");
    assert_eq!(rows[3].section_title, "Second section");
    for row in &rows {
        assert_eq!(row.test_id, legacy_test_id(row));
    }
    let link_doc_ids: Vec<String> = conn
        .prepare("SELECT doc_id FROM test_to_doc")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(link_doc_ids.len(), 4);
    assert!(link_doc_ids.iter().all(|doc_id| doc_id == "33511-k10"));
}

#[test]
fn md5_test_id_and_md_unescape_match_legacy_behavior() {
    let conn = Connection::open_in_memory().unwrap();
    let document = ScasDocument {
        doc_file: "33511-k10.md".to_owned(),
        sections: vec![
            ScasSection {
                section_nr: "4.2.1".to_owned(),
                section_title: "Title".to_owned(),
                req_name: "Req".to_owned(),
                req_ref: "Ref".to_owned(),
                req_desc: "Desc".to_owned(),
                threat_refs: "Threat".to_owned(),
                testcases: vec![ScasTestcase {
                    header: String::new(),
                    test_name: "**TC_A**".to_owned(),
                    purpose: "Purpose".to_owned(),
                    pre_conditions: "Pre".to_owned(),
                    exec_steps: "Steps".to_owned(),
                    exp_results: "Results".to_owned(),
                    evidence_form: "Evidence".to_owned(),
                }],
            },
            ScasSection {
                section_nr: "4.2.2".to_owned(),
                section_title: "Second\\_Title".to_owned(),
                req_name: "Req".to_owned(),
                req_ref: "Ref".to_owned(),
                req_desc: "Desc".to_owned(),
                threat_refs: "Threat".to_owned(),
                testcases: vec![ScasTestcase {
                    header: String::new(),
                    test_name: "**TC\\_A**".to_owned(),
                    purpose: "line<br>two \\- ok".to_owned(),
                    pre_conditions: "Pre".to_owned(),
                    exec_steps: "Steps".to_owned(),
                    exp_results: "Results".to_owned(),
                    evidence_form: "Evidence".to_owned(),
                }],
            },
        ],
    };

    let row = TestRow {
        test_id: String::new(),
        section_nr: "4.2.1".to_owned(),
        section_title: "Title".to_owned(),
        threat_refs: "Threat".to_owned(),
        test_name: "TC_A".to_owned(),
        req_name: "Req".to_owned(),
        req_ref: "Ref".to_owned(),
        req_desc: "Desc".to_owned(),
        purpose: "Purpose".to_owned(),
        pre_conditions: "Pre".to_owned(),
        exec_steps: "Steps".to_owned(),
        exp_results: "Results".to_owned(),
        evidence_form: "Evidence".to_owned(),
    };
    // Independently computed MD5 of the 13-field concatenation:
    // "" + "4.2.1" + "Title" + "Threat" + "TC_A" + "Req" + "Ref" + "Desc"
    // + "Purpose" + "Pre" + "Steps" + "Results" + "Evidence".
    let expected_md5 = "1ba7805ff25293dfdcf09c87f6fa3119";
    assert_eq!(legacy_test_id(&row), expected_md5);

    let outcome = ingest_document(&conn, &document, &DocMetadataInput::default()).unwrap();
    assert_eq!(outcome.new_tests, 2);
    assert_eq!(outcome.total_tests, 2);

    let (test_id, test_name): (String, String) = conn
        .query_row(
            "SELECT test_id, test_name FROM test WHERE section_nr='4.2.1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(test_id, expected_md5);
    assert_eq!(test_name, "TC_A");

    let (section_title, test_name, purpose): (String, String, String) = conn
        .query_row(
            "SELECT section_title, test_name, purpose FROM test WHERE section_nr='4.2.2'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(section_title, "Second_Title");
    assert_eq!(test_name, "TC_A");
    assert_eq!(purpose, "line\ntwo - ok");
}

#[test]
fn skips_short_sections_empty_tests_and_reports_warnings() {
    let conn = Connection::open_in_memory().unwrap();
    let document = ScasDocument {
        doc_file: "33524-100.md".to_owned(),
        sections: vec![
            ScasSection {
                section_nr: "1".to_owned(),
                section_title: "Short".to_owned(),
                req_name: "Req".to_owned(),
                req_ref: "Ref".to_owned(),
                req_desc: "Desc".to_owned(),
                threat_refs: "Threat".to_owned(),
                testcases: vec![sample_testcase("TC_SHORT")],
            },
            ScasSection {
                section_nr: "2.1.1".to_owned(),
                section_title: "Mixed".to_owned(),
                req_name: "Req".to_owned(),
                req_ref: "Ref".to_owned(),
                req_desc: String::new(),
                threat_refs: "Threat".to_owned(),
                testcases: vec![
                    ScasTestcase {
                        header: String::new(),
                        test_name: "TC_EMPTY".to_owned(),
                        purpose: String::new(),
                        pre_conditions: String::new(),
                        exec_steps: String::new(),
                        exp_results: String::new(),
                        evidence_form: String::new(),
                    },
                    ScasTestcase {
                        header: String::new(),
                        test_name: "X".to_owned(),
                        purpose: "Purpose".to_owned(),
                        pre_conditions: "Pre".to_owned(),
                        exec_steps: "Steps".to_owned(),
                        exp_results: "Results".to_owned(),
                        evidence_form: String::new(),
                    },
                ],
            },
            ScasSection {
                section_nr: "3.1.1".to_owned(),
                section_title: "Good".to_owned(),
                req_name: "Req".to_owned(),
                req_ref: "Ref".to_owned(),
                req_desc: "Desc".to_owned(),
                threat_refs: "Threat".to_owned(),
                testcases: vec![sample_testcase("TC_OK")],
            },
        ],
    };

    let outcome = ingest_document(&conn, &document, &DocMetadataInput::default()).unwrap();
    assert!(!outcome.existing_doc);
    assert_eq!(outcome.new_tests, 2);
    assert_eq!(outcome.total_tests, 4);
    assert_eq!(outcome.skipped_sections, 1);
    assert_eq!(
        outcome.info_logs,
        vec![
            "Container: 33524-100: New Document (2 new/modified tests of 4 total tests)".to_owned(),
            "Container: 33524-100: [2.1.1(2)] Mixed".to_owned(),
            "Container: 33524-100: [3.1.1] Good".to_owned(),
        ]
    );

    assert_eq!(count(&conn, "test"), 2);
    assert_eq!(count(&conn, "test_to_doc"), 2);
    let section_nrs: Vec<String> = conn
        .prepare("SELECT section_nr FROM test ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(section_nrs, vec!["2.1.1(2)", "3.1.1"]);

    assert_eq!(
        outcome
            .warnings
            .iter()
            .filter(|warning| matches!(warning, IngestWarning::SectionMissing { .. }))
            .count(),
        1
    );
    let section_missing = outcome
        .warnings
        .iter()
        .find(|warning| matches!(warning, IngestWarning::SectionMissing { .. }))
        .unwrap();
    assert_eq!(
        section_missing.to_string(),
        "Container: 33524-100: [1] Short: section number missing or wrong, skipping..."
    );

    let weird: Vec<&IngestWarning> = outcome
        .warnings
        .iter()
        .filter(|warning| matches!(warning, IngestWarning::TestNameWeird { .. }))
        .collect();
    assert_eq!(weird.len(), 1);
    assert_eq!(
        weird[0].to_string(),
        "Container: 33524-100: [2.1.1(2)] Mixed: test name is weird [X]"
    );

    let empty_fields: Vec<EmptyField> = outcome
        .warnings
        .iter()
        .filter_map(|warning| match warning {
            IngestWarning::EmptyField { field, .. } => Some(*field),
            _ => None,
        })
        .collect();
    assert_eq!(empty_fields.len(), 8);
    assert_eq!(
        empty_fields
            .iter()
            .filter(|field| **field == EmptyField::RequirementDescription)
            .count(),
        2
    );
    assert_eq!(
        empty_fields
            .iter()
            .filter(|field| **field == EmptyField::EvidenceForm)
            .count(),
        2
    );
    assert_eq!(
        empty_fields
            .iter()
            .filter(|field| **field == EmptyField::Purpose)
            .count(),
        1
    );

    let all_empty: Vec<&IngestWarning> = outcome
        .warnings
        .iter()
        .filter(|warning| matches!(warning, IngestWarning::AllFieldsEmpty { .. }))
        .collect();
    assert_eq!(all_empty.len(), 1);
    assert_eq!(
        all_empty[0].to_string(),
        "Container: 33524-100: [2.1.1] Mixed seems to be empty, skipping..."
    );
    assert!(outcome.warnings.iter().any(|warning| warning.to_string()
        == "Container: 33524-100: [2.1.1(2)] Mixed: empty format of evidence."));
}

#[test]
fn duplicate_test_ids_are_ignored_but_links_are_attempted_per_doc() {
    let conn = Connection::open_in_memory().unwrap();
    let first = ingest_document(
        &conn,
        &sample_document("33524-100.md"),
        &DocMetadataInput::default(),
    )
    .unwrap();
    assert_eq!(first.new_tests, 1);
    let test_id: String = conn
        .query_row("SELECT test_id FROM test", [], |row| row.get(0))
        .unwrap();

    // Different doc_id, identical test fields -> same MD5 test_id.
    let second = ingest_document(
        &conn,
        &sample_document("33524-020.md"),
        &DocMetadataInput::default(),
    )
    .unwrap();
    assert!(!second.existing_doc);
    assert_eq!(second.new_tests, 0);
    assert_eq!(second.total_tests, 1);
    assert_eq!(
        second.info_logs,
        vec![
            "Container: 33524-020: New Document (0 new/modified tests of 1 total tests)".to_owned()
        ]
    );
    assert_eq!(
        second.warnings,
        vec![IngestWarning::DuplicateTest {
            section_nr: "4.2.1".to_owned(),
            section_title: "Title".to_owned(),
            test_id: test_id.clone(),
        }]
    );
    assert_eq!(
        second.warnings[0].to_string(),
        "Test [4.2.1] Title already in database, skipping..."
    );

    assert_eq!(count(&conn, "doc"), 2);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 2);
    let linked_docs: Vec<String> = conn
        .prepare("SELECT doc_id FROM test_to_doc WHERE test_id=? ORDER BY doc_id")
        .unwrap()
        .query_map([&test_id], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(linked_docs, vec!["33524-020", "33524-100"]);
}

#[test]
fn ingest_document_file_convenience_writes_to_disk() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let outcome = ingest_document_file(
        &path,
        &sample_document("33511-k10.md"),
        &DocMetadataInput::default(),
    )
    .unwrap();
    assert_eq!(outcome.new_tests, 1);
    let conn = Connection::open(&path).unwrap();
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 1);
}

#[test]
fn ingest_document_participates_in_caller_transaction() {
    let mut conn = Connection::open_in_memory().unwrap();
    let tx = conn.transaction().unwrap();
    let outcome = ingest_document(
        &tx,
        &sample_document("33511-k10.md"),
        &DocMetadataInput::default(),
    )
    .unwrap();
    assert_eq!(outcome.new_tests, 1);
    tx.rollback().unwrap();

    // Schema creation and writes were part of the caller's transaction.
    assert!(table_names(&conn).is_empty());
}
