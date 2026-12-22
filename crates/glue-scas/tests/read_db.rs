mod common;

use std::fs;

use common::{create_core_db, create_full_ais_db, exec_sql, CORE_SCHEMA, FULL_AIS_SCHEMA};
use glue_scas::{status_snapshot, ScasDb, ScasError};
use tempfile::tempdir;

fn ids(tests: &[glue_scas::ScasTest]) -> Vec<String> {
    tests.iter().map(|test| test.test_id().to_owned()).collect()
}

fn refinement_ids(refinements: &[glue_scas::AisRefinement]) -> Vec<&str> {
    refinements
        .iter()
        .map(|refinement| refinement.refinement_id())
        .collect()
}

#[test]
fn core_queries_order_and_counts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    create_core_db(&path);

    let db = ScasDb::open(&path).unwrap();
    let capabilities = db.capabilities().unwrap();
    assert!(capabilities.has_core_tables());
    assert!(!capabilities.has_any_ais_tables());
    assert!(!capabilities.has_ais_doc);
    assert!(!capabilities.has_ais_refinement);

    let documents = db.documents().unwrap();
    let doc_ids: Vec<&str> = documents.iter().map(|doc| doc.doc_id()).collect();
    assert_eq!(
        doc_ids,
        vec![
            "10000-a00",
            "10000-b00",
            "10000-c00",
            "20000-a00",
            "30000-a00",
            "40000-a00",
        ]
    );

    let b00 = db.document("10000-b00").unwrap().expect("document b00");
    assert_eq!(b00.doc_number(), "10000");
    assert_eq!(b00.nf_name(), "NF Alpha");
    assert_eq!(b00.release, Some(18));
    assert_eq!(b00.version_string(), "18.1.2");
    assert_eq!(b00.release_column(), 18);
    assert_eq!(db.document("missing").unwrap(), None);

    let family_docs = db.documents_by_number("10000").unwrap();
    let family_ids: Vec<&str> = family_docs.iter().map(|doc| doc.doc_id()).collect();
    assert_eq!(family_ids, vec!["10000-a00", "10000-b00", "10000-c00"]);
    assert!(db.documents_by_number("99999").unwrap().is_empty());

    let families: Vec<(String, String)> = db
        .families()
        .unwrap()
        .into_iter()
        .map(|family| (family.doc_number().to_owned(), family.nf_name().to_owned()))
        .collect();
    assert_eq!(
        families,
        vec![
            ("10000".to_owned(), "NF Alpha".to_owned()),
            ("20000".to_owned(), "NF Beta".to_owned()),
            ("30000".to_owned(), "NF Gamma".to_owned()),
            ("40000".to_owned(), "NF Delta".to_owned()),
        ]
    );

    // Ordered by section_nr, then test_id as a stable tie-break.
    let a00_tests = db.tests_for_doc("10000-a00").unwrap();
    assert_eq!(ids(&a00_tests), vec!["test-2", "test-3", "test-1"]);
    assert_eq!(a00_tests[0].section_nr(), "1.1");
    assert_eq!(a00_tests[0].test_name(), "TC_TWO");
    assert_eq!(a00_tests[0].evidence_form.as_deref(), Some("Evidence"));
    assert_eq!(a00_tests[2].section_nr(), "1.2");
    assert_eq!(ids(&db.tests_for_doc("10000-b00").unwrap()), vec!["test-2"]);
    assert!(db.tests_for_doc("40000-a00").unwrap().is_empty());

    let combined = db.tests_for_docs(["10000-a00", "10000-b00"]).unwrap();
    assert_eq!(ids(&combined), vec!["test-2", "test-3", "test-1", "test-2"]);

    let counts = db.test_count_by_doc().unwrap();
    assert_eq!(counts.len(), 6);
    assert_eq!(counts.get("10000-a00"), Some(&3));
    assert_eq!(counts.get("10000-b00"), Some(&1));
    assert_eq!(counts.get("10000-c00"), Some(&1));
    assert_eq!(counts.get("20000-a00"), Some(&0));
    assert_eq!(counts.get("30000-a00"), Some(&0));
    assert_eq!(counts.get("40000-a00"), Some(&0));

    assert_eq!(db.document_count().unwrap(), 6);
    assert_eq!(db.test_count().unwrap(), 3);
    assert_eq!(db.link_count().unwrap(), 5);
    assert_eq!(db.ais_refinement_count().unwrap(), 0);
}

#[test]
fn old_database_without_ais_tables_is_usable() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("old.db");
    create_core_db(&path);
    let db = ScasDb::open(&path).unwrap();

    assert!(!db.capabilities().unwrap().has_any_ais_tables());
    assert!(db.latest_ais_version().is_none());
    assert!(db.ais_refinements(None).unwrap().is_empty());
    assert!(db
        .ais_refinements_for_doc_number("10000")
        .unwrap()
        .is_empty());
    assert!(db.ais_fields("R1", None).unwrap().is_empty());
    assert!(db.ais_spans("R1", None).unwrap().is_empty());
    assert!(db.ais_links_for_version(None).unwrap().is_empty());
    assert!(db.ais_docs().unwrap().is_empty());
    assert_eq!(db.ais_refinement_count().unwrap(), 0);

    let update_log = dir.path().join("update.log");
    fs::write(&update_log, "updated\n").unwrap();
    let snapshot = status_snapshot(&path, &update_log);
    assert!(snapshot.health_ok);
    assert!(!snapshot.health_detail.is_empty());
    assert_eq!(snapshot.counts.documents, 6);
    assert_eq!(snapshot.counts.tests, 3);
    assert_eq!(snapshot.counts.links, 5);
    assert_eq!(snapshot.counts.ais_refinements, 0);
}

#[test]
fn ais_full_schema_latest_selection_filters_and_rows() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ais.db");
    create_full_ais_db(&path);
    let db = ScasDb::open(&path).unwrap();

    let capabilities = db.capabilities().unwrap();
    assert!(capabilities.has_ais_doc);
    assert!(capabilities.has_ais_refinement);
    assert!(capabilities.has_ais_refinement_field);
    assert!(capabilities.has_ais_refinement_span);
    assert!(capabilities.has_ais_refinement_link);
    assert!(capabilities.has_ais_doc_ingested_at);
    assert!(capabilities.has_ais_span_token_start);
    assert!(capabilities.has_field_ratios);
    assert!(capabilities.has_sha256_columns);

    // ingested_at wins over lexicographically newer ais_version.
    assert_eq!(
        db.latest_ais_version(),
        Some(("2.1.1".to_owned(), Some("sha-new".to_owned())))
    );

    let docs = db.ais_docs().unwrap();
    let versions: Vec<&str> = docs
        .iter()
        .map(|doc| doc.ais_version.as_deref().unwrap())
        .collect();
    assert_eq!(versions, vec!["2.1.1", "2.9.0", "1.0.0"]);
    assert_eq!(docs[0].sha256.as_deref(), Some("sha-new"));
    assert_eq!(docs[0].ingested_at.as_deref(), Some("2026-03-01 00:00:00"));

    let refinements = db.ais_refinements(None).unwrap();
    assert_eq!(refinement_ids(&refinements), vec!["R1", "R2"]);
    let r1 = &refinements[0];
    assert_eq!(r1.ais_version.as_deref(), Some("2.1.1"));
    assert_eq!(r1.sha256.as_deref(), Some("sha-new"));
    assert_eq!(r1.doc_number(), "33.117");
    assert_eq!(r1.section_nr(), "1.1");
    assert_eq!(r1.occurrence, None);
    assert_eq!(r1.valid_as_of.as_deref(), Some("18.0.0"));
    assert_eq!(r1.test_name(), "TC_ONE");
    assert_eq!(refinements[1].occurrence, Some(1));

    // Explicit version and version+sha filtering.
    let stale = db
        .ais_refinements(Some(("2.9.0", Some("sha-mid"))))
        .unwrap();
    assert_eq!(refinement_ids(&stale), vec!["R_stale"]);
    assert!(db
        .ais_refinements(Some(("2.9.0", Some("wrong-sha"))))
        .unwrap()
        .is_empty());
    let version_only = db.ais_refinements(Some(("2.9.0", None))).unwrap();
    assert_eq!(refinement_ids(&version_only), vec!["R_stale"]);

    // Dot/space-stripped document number lookup uses latest version only.
    for key in ["33117", "33.117", " 33 . 117 "] {
        let matched = db.ais_refinements_for_doc_number(key).unwrap();
        assert_eq!(refinement_ids(&matched), vec!["R1"]);
    }
    let matched_other = db.ais_refinements_for_doc_number("33118").unwrap();
    assert_eq!(refinement_ids(&matched_other), vec!["R2"]);
    assert!(db
        .ais_refinements_for_doc_number("99999")
        .unwrap()
        .is_empty());

    let fields = db.ais_fields("R1", None).unwrap();
    assert_eq!(fields.len(), 2);
    let field_names: Vec<&str> = fields
        .iter()
        .map(|field| field.field.as_deref().unwrap())
        .collect();
    assert_eq!(field_names, vec!["purpose", "test_name"]);
    assert_eq!(fields[0].baseline_text.as_deref(), Some("Purpose old"));
    assert_eq!(fields[0].refined_text.as_deref(), Some("Purpose new"));
    assert_eq!(fields[0].plain_text.as_deref(), Some("Purpose old new"));
    assert_eq!(fields[1].plain_text.as_deref(), Some("TC_ONE"));

    let stale_fields = db
        .ais_fields("R1", Some(("2.9.0", Some("sha-mid"))))
        .unwrap();
    assert_eq!(stale_fields.len(), 1);
    assert_eq!(stale_fields[0].plain_text.as_deref(), Some("stale"));
    assert!(db
        .ais_fields("R1", Some(("2.1.1", Some("wrong-sha"))))
        .unwrap()
        .is_empty());

    let spans = db.ais_spans("R1", None).unwrap();
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].kind.as_deref(), Some("underline"));
    assert_eq!(spans[0].text.as_deref(), Some("new"));
    assert_eq!(spans[0].seq_no, Some(1));
    assert_eq!(spans[0].token_start, Some(2));
    assert_eq!(spans[0].baseline_start, Some(8));
    assert_eq!(spans[0].baseline_end, Some(11));
    assert_eq!(spans[1].kind.as_deref(), Some("strike"));
    assert_eq!(spans[1].text.as_deref(), Some("old"));
    assert_eq!(spans[1].seq_no, Some(2));
    assert_eq!(spans[1].token_start, Some(4));

    let stale_spans = db
        .ais_spans("R1", Some(("2.9.0", Some("sha-mid"))))
        .unwrap();
    assert_eq!(stale_spans.len(), 1);
    assert_eq!(stale_spans[0].text.as_deref(), Some("stale"));

    let links = db.ais_links_for_version(None).unwrap();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].refinement_id.as_deref(), Some("R1"));
    assert_eq!(links[0].doc_id.as_deref(), Some("10000-b00"));
    assert_eq!(links[0].test_id.as_deref(), Some("test-2"));
    assert_eq!(links[0].match_method.as_deref(), Some("test_name"));
    assert_eq!(links[0].match_ratio, Some(1.0));
    assert_eq!(links[0].field_ratios.as_deref(), Some("{\"purpose\": 1.0}"));
    assert_eq!(links[1].refinement_id.as_deref(), Some("R2"));
    let ratio = links[1].match_ratio.expect("ratio");
    assert!((ratio - 0.8).abs() < 1e-9);

    let stale_links = db
        .ais_links_for_version(Some(("2.9.0", Some("sha-mid"))))
        .unwrap();
    assert_eq!(stale_links.len(), 1);
    assert_eq!(stale_links[0].refinement_id.as_deref(), Some("R_stale"));
    assert!(db
        .ais_links_for_version(Some(("2.9.0", Some("wrong-sha"))))
        .unwrap()
        .is_empty());

    // Status counts every AIS version.
    assert_eq!(db.ais_refinement_count().unwrap(), 4);
    let update_log = dir.path().join("update.log");
    fs::write(&update_log, "updated\n").unwrap();
    let snapshot = status_snapshot(&path, &update_log);
    assert!(snapshot.health_ok);
    assert_eq!(snapshot.counts.ais_refinements, 4);
    assert_eq!(snapshot.counts.documents, 6);
    assert_eq!(snapshot.counts.tests, 3);
    assert_eq!(snapshot.counts.links, 5);
}

#[test]
fn ais_latest_tie_break_fallback_and_missing_ingested_at() {
    let dir = tempdir().unwrap();

    // Same ingested_at: ais_version descending breaks the tie.
    let tie_path = dir.path().join("tie.db");
    exec_sql(&tie_path, CORE_SCHEMA);
    exec_sql(&tie_path, FULL_AIS_SCHEMA);
    exec_sql(
        &tie_path,
        r#"
        INSERT INTO ais_doc VALUES('1.0.0','','','sha1','2026-03-01 00:00:00');
        INSERT INTO ais_doc VALUES('2.0.0','','','sha2','2026-03-01 00:00:00');
        "#,
    );
    let tie_db = ScasDb::new(&tie_path);
    assert_eq!(
        tie_db.latest_ais_version(),
        Some(("2.0.0".to_owned(), Some("sha2".to_owned())))
    );

    // No ais_doc table: fall back to ais_refinement ordered by version.
    let fallback_path = dir.path().join("fallback.db");
    exec_sql(&fallback_path, CORE_SCHEMA);
    exec_sql(
        &fallback_path,
        r#"
        CREATE TABLE ais_refinement(
            ais_version, sha256, refinement_id, doc_number, section_nr,
            occurrence, section_title, valid_as_of, test_name
        );
        INSERT INTO ais_refinement VALUES('1.0.0','sha1','R1','33117','1.1',NULL,'','','TC');
        INSERT INTO ais_refinement VALUES('2.0.0','sha2','R2','33117','1.1',NULL,'','','TC');
        "#,
    );
    let fallback_db = ScasDb::new(&fallback_path);
    assert_eq!(
        fallback_db.latest_ais_version(),
        Some(("2.0.0".to_owned(), Some("sha2".to_owned())))
    );
    assert_eq!(
        refinement_ids(&fallback_db.ais_refinements(None).unwrap()),
        vec!["R2"]
    );
    assert_eq!(fallback_db.ais_refinement_count().unwrap(), 2);

    // ais_doc without ingested_at orders by ais_version.
    let no_ingested_path = dir.path().join("no_ingested.db");
    exec_sql(&no_ingested_path, CORE_SCHEMA);
    exec_sql(
        &no_ingested_path,
        r#"
        CREATE TABLE ais_doc(ais_version, ais_date, source_file, sha256);
        INSERT INTO ais_doc VALUES('1.0.0','','','sha1');
        INSERT INTO ais_doc VALUES('2.0.0','','','sha2');
        "#,
    );
    let no_ingested_db = ScasDb::new(&no_ingested_path);
    assert_eq!(
        no_ingested_db.latest_ais_version(),
        Some(("2.0.0".to_owned(), Some("sha2".to_owned())))
    );
}

#[test]
fn partial_ais_schema_missing_optional_columns_still_works() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("partial.db");
    create_core_db(&path);
    exec_sql(
        &path,
        r#"
        CREATE TABLE ais_doc(ais_version, ais_date, source_file, sha256);
        CREATE TABLE ais_refinement(
            ais_version, sha256, refinement_id, doc_number, section_nr,
            occurrence, section_title, valid_as_of, test_name
        );
        CREATE TABLE ais_refinement_field(
            ais_version, sha256, refinement_id, field, baseline_text,
            refined_text, plain_text
        );
        CREATE TABLE ais_refinement_span(
            ais_version, sha256, refinement_id, field, kind, text,
            baseline_start, baseline_end, seq_no
        );
        CREATE TABLE ais_refinement_link(
            ais_version, sha256, refinement_id, doc_id, test_id,
            match_method, match_ratio
        );
        INSERT INTO ais_doc VALUES('1.0.0','01.01.2026','AIS.pdf','sha-one');
        INSERT INTO ais_refinement VALUES('1.0.0','sha-one','R_partial','33117','1.1',NULL,'','18.0.0','TC');
        INSERT INTO ais_refinement_field VALUES('1.0.0','sha-one','R_partial','purpose','base','refined','plain');
        INSERT INTO ais_refinement_span VALUES('1.0.0','sha-one','R_partial','purpose','strike','old',1,4,2);
        INSERT INTO ais_refinement_span VALUES('1.0.0','sha-one','R_partial','purpose','underline','new',5,8,1);
        INSERT INTO ais_refinement_link VALUES('1.0.0','sha-one','R_partial','10000-b00','test-2','test_name',0.5);
        "#,
    );

    let db = ScasDb::open(&path).unwrap();
    let capabilities = db.capabilities().unwrap();
    assert!(capabilities.has_core_tables());
    assert!(capabilities.has_ais_doc);
    assert!(!capabilities.has_ais_doc_ingested_at);
    assert!(!capabilities.has_ais_span_token_start);
    assert!(!capabilities.has_field_ratios);

    assert_eq!(
        db.latest_ais_version(),
        Some(("1.0.0".to_owned(), Some("sha-one".to_owned())))
    );
    let docs = db.ais_docs().unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].ingested_at, None);
    assert_eq!(
        refinement_ids(&db.ais_refinements(None).unwrap()),
        vec!["R_partial"]
    );

    let fields = db.ais_fields("R_partial", None).unwrap();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].plain_text.as_deref(), Some("plain"));

    let spans = db.ais_spans("R_partial", None).unwrap();
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].seq_no, Some(1));
    assert_eq!(spans[0].text.as_deref(), Some("new"));
    assert_eq!(spans[0].token_start, None);
    assert_eq!(spans[1].seq_no, Some(2));

    let links = db.ais_links_for_version(None).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].field_ratios, None);
    assert_eq!(links[0].test_id.as_deref(), Some("test-2"));

    let update_log = dir.path().join("update.log");
    fs::write(&update_log, "updated\n").unwrap();
    let snapshot = status_snapshot(&path, &update_log);
    assert!(snapshot.health_ok);
    assert_eq!(snapshot.counts.ais_refinements, 1);
}

#[test]
fn read_only_queries_do_not_modify_database_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    create_core_db(&path);

    // Force the default rollback journal mode used by legacy databases.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
    }
    let update_log = dir.path().join("update.log");
    let entries_before = sorted_entries(dir.path());
    let bytes_before = fs::read(&path).unwrap();

    let db = ScasDb::open(&path).unwrap();
    assert_eq!(db.documents().unwrap().len(), 6);
    assert_eq!(db.tests_for_doc("10000-a00").unwrap().len(), 3);
    assert!(db.ais_refinements(None).unwrap().is_empty());
    assert_eq!(db.test_count_by_doc().unwrap().len(), 6);
    let snapshot = status_snapshot(&path, &update_log);
    assert!(snapshot.health_ok);

    let conn = db.connect_read_only().unwrap();
    assert!(conn
        .execute("INSERT INTO doc VALUES('x','x','x',17,0,0)", [])
        .is_err());
    assert!(conn
        .execute(
            "UPDATE doc SET nf_name = 'changed' WHERE doc_id = '10000-a00'",
            []
        )
        .is_err());
    assert!(conn
        .execute("DELETE FROM doc WHERE doc_id = '10000-a00'", [])
        .is_err());
    assert!(conn.execute_batch("CREATE TABLE should_fail(x)").is_err());
    drop(conn);

    let bytes_after = fs::read(&path).unwrap();
    assert_eq!(bytes_before, bytes_after);
    assert_eq!(entries_before, sorted_entries(dir.path()));
    assert!(!dir.path().join("scas.db-wal").exists());
    assert!(!dir.path().join("scas.db-shm").exists());
    assert!(!dir.path().join("scas.db-journal").exists());
}

#[test]
fn open_reports_missing_garbage_and_non_file_paths() {
    let dir = tempdir().unwrap();

    let missing = dir.path().join("missing.db");
    assert!(matches!(
        ScasDb::open(&missing),
        Err(ScasError::NotFound(_))
    ));

    let garbage = dir.path().join("garbage.db");
    fs::write(&garbage, b"this is definitely not a sqlite database").unwrap();
    assert!(matches!(
        ScasDb::open(&garbage),
        Err(ScasError::Unreadable(_))
    ));

    let directory = dir.path().join("a-directory");
    fs::create_dir(&directory).unwrap();
    assert!(matches!(
        ScasDb::open(&directory),
        Err(ScasError::Unreadable(_))
    ));
}

fn sorted_entries(path: &std::path::Path) -> Vec<String> {
    let mut entries: Vec<String> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    entries
}
