#![allow(dead_code)]

use std::path::Path;

use rusqlite::Connection;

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

pub fn exec_sql(path: &Path, sql: &str) {
    let conn = Connection::open(path).expect("open test database");
    conn.execute_batch(sql).expect("execute test SQL");
}

pub fn insert_test(
    conn: &Connection,
    test_id: &str,
    doc_id: &str,
    section_nr: &str,
    test_name: &str,
) {
    conn.execute(
        "INSERT INTO test VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![
            test_id,
            section_nr,
            format!("Section {section_nr}"),
            "TR 33.926",
            test_name,
            "Requirement",
            "TS 33.501",
            "Requirement description",
            format!("Purpose {test_name}"),
            "Pre-condition",
            "Execution step",
            "Expected result",
            "Evidence",
        ],
    )
    .expect("insert test");
    conn.execute(
        "INSERT INTO test_to_doc VALUES(?,?)",
        rusqlite::params![doc_id, test_id],
    )
    .expect("link test");
}

pub fn create_core_db(path: &Path) {
    exec_sql(path, CORE_SCHEMA);
    let conn = Connection::open(path).expect("open test database");
    conn.execute_batch(
        r#"
        INSERT INTO doc VALUES('10000-a00','10000','NF Alpha',17,0,0);
        INSERT INTO doc VALUES('10000-b00','10000','NF Alpha',18,1,2);
        INSERT INTO doc VALUES('10000-c00','10000','NF Alpha',19,0,0);
        INSERT INTO doc VALUES('20000-a00','20000','NF Beta',16,4,0);
        INSERT INTO doc VALUES('30000-a00','30000','NF Gamma',20,0,0);
        INSERT INTO doc VALUES('40000-a00','40000','NF Delta',17,0,0);
        "#,
    )
    .expect("insert docs");
    insert_test(&conn, "test-1", "10000-a00", "1.2", "TC_ONE");
    conn.execute("INSERT INTO test_to_doc VALUES('10000-c00','test-1')", [])
        .expect("link test-1 to c00");
    insert_test(&conn, "test-2", "10000-a00", "1.1", "TC_TWO");
    conn.execute("INSERT INTO test_to_doc VALUES('10000-b00','test-2')", [])
        .expect("link test-2 to b00");
    insert_test(&conn, "test-3", "10000-a00", "1.1", "TC_THREE");
}

pub fn create_full_ais_db(path: &Path) {
    create_core_db(path);
    exec_sql(path, FULL_AIS_SCHEMA);
    let conn = Connection::open(path).expect("open test database");
    conn.execute_batch(
        r#"
        INSERT INTO ais_doc VALUES('1.0.0','01.01.2020','old.pdf','sha-old','2026-01-01 00:00:00');
        INSERT INTO ais_doc VALUES('2.1.1','01.09.2026','AIS_N2.pdf','sha-new','2026-03-01 00:00:00');
        INSERT INTO ais_doc VALUES('2.9.0','01.02.2026','mid.pdf','sha-mid','2026-02-01 00:00:00');

        INSERT INTO ais_refinement VALUES('2.1.1','sha-new','R1','33.117','1.1',NULL,'','18.0.0','TC_ONE');
        INSERT INTO ais_refinement VALUES('2.1.1','sha-new','R2','33118','1.3',1,'','','TC_OTHER');
        INSERT INTO ais_refinement VALUES('2.9.0','sha-mid','R_stale','33117','1.1',NULL,'','','TC_ONE');
        INSERT INTO ais_refinement VALUES('1.0.0','sha-old','R_old','33117','1.1',NULL,'','','TC_ONE');

        INSERT INTO ais_refinement_field VALUES('2.1.1','sha-new','R1','test_name','TC_ONE','TC_ONE','TC_ONE');
        INSERT INTO ais_refinement_field VALUES('2.1.1','sha-new','R1','purpose','Purpose old','Purpose new','Purpose old new');
        INSERT INTO ais_refinement_field VALUES('2.1.1','sha-new','R2','purpose','Purpose D','Purpose D','Purpose D');
        INSERT INTO ais_refinement_field VALUES('2.9.0','sha-mid','R1','purpose','stale','stale','stale');

        INSERT INTO ais_refinement_span VALUES('2.1.1','sha-new','R1','purpose','strike','old',4,7,2,4);
        INSERT INTO ais_refinement_span VALUES('2.1.1','sha-new','R1','purpose','underline','new',8,11,1,2);
        INSERT INTO ais_refinement_span VALUES('2.9.0','sha-mid','R1','purpose','underline','stale',0,0,1,0);

        INSERT INTO ais_refinement_link VALUES('2.1.1','sha-new','R1','10000-b00','test-2','test_name',1.0,'{"purpose": 1.0}');
        INSERT INTO ais_refinement_link VALUES('2.1.1','sha-new','R2','10000-c00','test-4','section',0.8,'{"purpose": 0.8}');
        INSERT INTO ais_refinement_link VALUES('2.9.0','sha-mid','R_stale','10000-a00','test-1','test_name',0.5,'{}');
        "#,
    )
    .expect("insert AIS rows");
}
