#![forbid(unsafe_code)]

#[path = "support/search_fixture.rs"]
mod fixture;

use std::collections::BTreeSet;
use std::fs;

use fixture::{Fixture, TestRow};
use glue_scas::search::{search_tests, SearchHit, SearchResult};
use glue_scas::{ScasDb, ScasError};
use rusqlite::Connection;
use tempfile::tempdir;

fn ids(result: &SearchResult) -> Vec<&str> {
    result
        .results
        .iter()
        .map(|hit| hit.test_id.as_str())
        .collect()
}

#[test]
fn matches_section_title_test_name_req_name_and_section_nr_case_insensitively() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc_full(
            "d-a",
            Some("33511"),
            Some("TestNF"),
            Some(17),
            Some(2),
            Some(3),
        );
        fx.test_linked(
            "d-a",
            TestRow::new(
                "t-sec",
                Some("1.1"),
                Some("Integrity Protection"),
                Some("TC_ALPHA"),
            )
            .with_req_name(Some("Req One")),
        );
        fx.test_linked(
            "d-a",
            TestRow::new(
                "t-name",
                Some("2.1"),
                Some("Other Section"),
                Some("TC_Integrity_Check"),
            )
            .with_req_name(Some("Req Two")),
        );
        fx.test_linked(
            "d-a",
            TestRow::new("t-req", Some("3.1"), Some("Third"), Some("TC_BETA"))
                .with_req_name(Some("Integrity Requirement")),
        );
        fx.test_linked(
            "d-a",
            TestRow::new("t-num", Some("9.9"), Some("Numbered"), Some("TC_GAMMA"))
                .with_req_name(Some("Req Four")),
        );
    }
    let db = ScasDb::open(&path).unwrap();

    for (query, expected_query) in [
        ("integrity", "integrity"),
        ("INTEGRITY", "INTEGRITY"),
        ("  integrity  ", "integrity"),
    ] {
        let result = search_tests(&db, query, None).unwrap();
        assert_eq!(result.query, expected_query);
        assert_eq!(result.releases, vec![17]);
        assert_eq!(result.selected_release, None);
        assert_eq!(ids(&result), vec!["t-sec", "t-name", "t-req"]);
        for hit in &result.results {
            assert!(hit.ais_badge_ids.is_empty());
        }
    }

    let by_number = search_tests(&db, "9.9", None).unwrap();
    assert_eq!(ids(&by_number), vec!["t-num"]);
    let by_name = search_tests(&db, "tc_gamma", None).unwrap();
    assert_eq!(ids(&by_name), vec!["t-num"]);
    assert_eq!(by_name.results[0].section_nr(), "9.9");
    assert_eq!(by_name.results[0].section_title(), "Numbered");
    assert_eq!(by_name.results[0].test_name(), "TC_GAMMA");

    let detail = search_tests(&db, "TC_ALPHA", None).unwrap();
    assert_eq!(detail.results.len(), 1);
    let hit = &detail.results[0];
    assert_eq!(hit.doc_id, "d-a");
    assert_eq!(hit.doc_number, "33511");
    assert_eq!(hit.nf_name, "TestNF");
    assert_eq!(hit.release, Some(17));
    assert_eq!(hit.mid_v, Some(2));
    assert_eq!(hit.min_v, Some(3));
    assert_eq!(hit.version, "17.2.3");
    assert_eq!(hit.test_id, "t-sec");
    assert_eq!(hit.section_nr.as_deref(), Some("1.1"));
    assert_eq!(hit.section_title.as_deref(), Some("Integrity Protection"));
    assert_eq!(hit.test_name.as_deref(), Some("TC_ALPHA"));
    assert_eq!(hit.req_name.as_deref(), Some("Req One"));
    assert_eq!(hit.req_ref.as_deref(), Some("TS 33.501"));
    assert_eq!(hit.purpose.as_deref(), Some("Purpose"));
    assert_eq!(hit.evidence_form.as_deref(), Some("Evidence"));
}

#[test]
fn empty_and_whitespace_queries_return_no_results_but_load_releases() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("d17", "10000", "NF17", Some(17));
        fx.doc("d18", "10001", "NF18", Some(18));
        fx.test_linked(
            "d17",
            TestRow::new("t1", Some("1.1"), Some("Alpha"), Some("TC_A")),
        );
        fx.test_linked(
            "d18",
            TestRow::new("t2", Some("1.1"), Some("Alpha"), Some("TC_B")),
        );
    }
    let db = ScasDb::open(&path).unwrap();

    let empty = search_tests(&db, "", None).unwrap();
    assert_eq!(empty.query, "");
    assert_eq!(empty.releases, vec![17, 18]);
    assert_eq!(empty.selected_release, None);
    assert!(empty.results.is_empty());

    let whitespace = search_tests(&db, " \t\n ", Some("17")).unwrap();
    assert_eq!(whitespace.query, "");
    assert_eq!(whitespace.releases, vec![17, 18]);
    // The valid release remains selected for the form, but without a query
    // the release filter is not applied and no rows are returned.
    assert_eq!(whitespace.selected_release, Some(17));
    assert!(whitespace.results.is_empty());

    let no_match = search_tests(&db, "not-a-real-test", None).unwrap();
    assert_eq!(no_match.query, "not-a-real-test");
    assert_eq!(no_match.releases, vec![17, 18]);
    assert_eq!(no_match.selected_release, None);
    assert!(no_match.results.is_empty());
}

#[test]
fn releases_are_sorted_and_release_filter_is_validated_and_ignored_when_invalid() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("d17", "10000", "NF17", Some(17));
        fx.doc("d18", "10001", "NF18", Some(18));
        fx.doc("d20", "10002", "NF20", Some(20));
        fx.doc("d0", "10003", "NF0", Some(0));
        fx.doc_full("dnull", Some("10004"), Some("NFNull"), None, None, None);
        for (doc_id, test_id) in [
            ("d17", "t17"),
            ("d18", "t18"),
            ("d20", "t20"),
            ("d0", "t0"),
            ("dnull", "tnull"),
        ] {
            fx.test_linked(
                doc_id,
                TestRow::new(test_id, Some("1.1"), Some("mixed token"), Some("TC")),
            );
        }
    }
    let db = ScasDb::open(&path).unwrap();

    let all = search_tests(&db, "mixed", None).unwrap();
    assert_eq!(all.releases, vec![0, 17, 18, 20]);
    assert_eq!(all.selected_release, None);
    assert_eq!(
        all.results
            .iter()
            .map(|hit| hit.doc_id.as_str())
            .collect::<Vec<_>>(),
        vec!["d17", "d18", "d20", "d0", "dnull"]
    );

    let rel17 = search_tests(&db, "mixed", Some("17")).unwrap();
    assert_eq!(rel17.selected_release, Some(17));
    assert_eq!(rel17.releases, vec![0, 17, 18, 20]);
    assert_eq!(
        rel17
            .results
            .iter()
            .map(|hit| hit.doc_id.as_str())
            .collect::<Vec<_>>(),
        vec!["d17"]
    );

    let trimmed = search_tests(&db, "mixed", Some(" 17 ")).unwrap();
    assert_eq!(trimmed.selected_release, Some(17));
    assert_eq!(trimmed.results, rel17.results);

    let plus = search_tests(&db, "mixed", Some("+17")).unwrap();
    assert_eq!(plus.selected_release, Some(17));
    assert_eq!(plus.results, rel17.results);

    let rel_zero = search_tests(&db, "mixed", Some("0")).unwrap();
    assert_eq!(rel_zero.selected_release, Some(0));
    assert_eq!(
        rel_zero
            .results
            .iter()
            .map(|hit| hit.doc_id.as_str())
            .collect::<Vec<_>>(),
        vec!["d0"]
    );

    for invalid in [Some("abc"), Some("99"), Some("17.0"), Some(""), Some("   ")] {
        let result = search_tests(&db, "mixed", invalid).unwrap();
        assert_eq!(result.selected_release, None, "release {invalid:?}");
        assert_eq!(
            result.results, all.results,
            "release {invalid:?} should leave results unfiltered"
        );
    }

    let no_query_valid_release = search_tests(&db, "", Some("18")).unwrap();
    assert_eq!(no_query_valid_release.selected_release, Some(18));
    assert!(no_query_valid_release.results.is_empty());
}

#[test]
fn ordering_matches_legacy_doc_number_doc_id_section_nr_and_nulls_first() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("10000-b", "10000", "NF", Some(17));
        fx.doc("10000-a", "10000", "NF", Some(17));
        fx.doc("20000-a", "20000", "NF", Some(17));
        fx.test_linked(
            "10000-a",
            TestRow::new("t-a-2", Some("2.0"), Some("matchme 2"), Some("TC")),
        );
        fx.test_linked(
            "10000-a",
            TestRow::new("t-a-10", Some("10.0"), Some("matchme 10"), Some("TC")),
        );
        fx.test_linked(
            "10000-a",
            TestRow::new("t-a-null", None, Some("matchme null"), Some("TC")),
        );
        fx.test_linked(
            "10000-b",
            TestRow::new("t-b-1", Some("1.0"), Some("matchme b"), Some("TC")),
        );
        fx.test_linked(
            "20000-a",
            TestRow::new("t-20", Some("1.0"), Some("matchme 20"), Some("TC")),
        );
    }
    let db = ScasDb::open(&path).unwrap();
    let result = search_tests(&db, "MATCHME", None).unwrap();
    assert_eq!(
        result
            .results
            .iter()
            .map(|hit| (hit.doc_id.as_str(), hit.section_nr.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("10000-a", None),
            ("10000-a", Some("10.0")),
            ("10000-a", Some("2.0")),
            ("10000-b", Some("1.0")),
            ("20000-a", Some("1.0")),
        ]
    );
    assert_eq!(
        ids(&result),
        vec!["t-a-null", "t-a-10", "t-a-2", "t-b-1", "t-20"]
    );
}

#[test]
fn shared_test_linked_to_two_docs_returns_one_hit_per_doc() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("doc-1", "10000", "NF", Some(17));
        fx.doc("doc-2", "10001", "NF", Some(17));
        fx.insert_test(TestRow::new(
            "shared",
            Some("1.1"),
            Some("shared token"),
            Some("TC_SHARED"),
        ));
        fx.link("doc-1", "shared");
        fx.link("doc-2", "shared");
    }
    let db = ScasDb::open(&path).unwrap();
    let result = search_tests(&db, "shared", None).unwrap();
    assert_eq!(result.results.len(), 2);
    assert_eq!(ids(&result), vec!["shared", "shared"]);
    assert_eq!(
        result
            .results
            .iter()
            .map(|hit| hit.doc_id.as_str())
            .collect::<Vec<_>>(),
        vec!["doc-1", "doc-2"]
    );
}

#[test]
fn results_are_limited_to_200_rows() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("bulk-doc", "10000", "Bulk", Some(17));
        for index in 0..205 {
            let test_id = format!("bulk-{index:03}");
            let section_nr = format!("0.{index:03}");
            fx.test_linked(
                "bulk-doc",
                TestRow::new(
                    &test_id,
                    Some(&section_nr),
                    Some("bulk match"),
                    Some("TC_BULK"),
                ),
            );
        }
    }
    let db = ScasDb::open(&path).unwrap();
    let result = search_tests(&db, "bulk", None).unwrap();
    assert_eq!(result.results.len(), 200);
    assert_eq!(result.results.first().unwrap().test_id, "bulk-000");
    assert_eq!(
        result.results.first().unwrap().section_nr.as_deref(),
        Some("0.000")
    );
    assert_eq!(result.results.last().unwrap().test_id, "bulk-199");
    assert_eq!(
        result.results.last().unwrap().section_nr.as_deref(),
        Some("0.199")
    );
}

#[test]
fn sqlite_like_wildcards_are_not_escaped() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("doc", "10000", "NF", Some(17));
        fx.test_linked(
            "doc",
            TestRow::new("wild-under", Some("1.1"), Some("underscore"), Some("TC_A")),
        );
        fx.test_linked(
            "doc",
            TestRow::new("wild-x", Some("1.2"), Some("x row"), Some("TCXA")),
        );
        fx.test_linked(
            "doc",
            TestRow::new("wild-percent", Some("1.3"), Some("percent"), Some("TCZZX")),
        );
        fx.test_linked(
            "doc",
            TestRow {
                section_nr: None,
                section_title: None,
                test_name: None,
                req_name: None,
                ..TestRow::new("wild-null", None, None, None)
            },
        );
    }
    let db = ScasDb::open(&path).unwrap();

    // `_` matches any single character, including a literal underscore.
    let underscore = search_tests(&db, "TC_A", None).unwrap();
    assert_eq!(ids(&underscore), vec!["wild-under", "wild-x"]);

    // `%` is a wildcard, not a literal percent sign. NULL searchable fields
    // never match LIKE, so the all-NULL row is excluded.
    let percent = search_tests(&db, "%", None).unwrap();
    assert_eq!(ids(&percent), vec!["wild-under", "wild-x", "wild-percent"]);

    let single = search_tests(&db, "_", None).unwrap();
    assert_eq!(ids(&single), vec!["wild-under", "wild-x", "wild-percent"]);
}

#[test]
fn ais_badges_use_latest_version_normalized_doc_number_and_sorted_ids() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.add_ais_schema();
        fx.doc("d17", "33117", "NF1", Some(17));
        fx.doc("d18", "33118", "NF2", Some(18));
        fx.doc("d19", "99999", "NF3", Some(19));
        for (doc_id, test_id) in [("d17", "t1"), ("d18", "t2"), ("d19", "t3")] {
            fx.test_linked(
                doc_id,
                TestRow::new(test_id, Some("1.1"), Some("alpha n2"), Some("TC")),
            );
        }

        fx.ais_doc("2.1.1", "sha-new", "2026-03-01 00:00:00");
        fx.ais_doc("2.9.0", "sha-mid", "2026-02-01 00:00:00");
        fx.ais_doc("1.0.0", "sha-old", "2026-01-01 00:00:00");

        // Latest version: dotted and undotted doc numbers normalize to the
        // same key; refinement ids are returned sorted.
        fx.ais_refinement("2.1.1", "sha-new", "R2", "33.117", "1.1", None, "TC");
        fx.ais_refinement("2.1.1", "sha-new", "R1", "33117", "1.1", None, "TC");
        fx.ais_refinement("2.1.1", "sha-new", "R3", "33.118", "1.1", None, "TC");
        // Stale and old versions must be ignored even if ingested_at is
        // lexicographically newer than the latest row.
        fx.ais_refinement("2.9.0", "sha-mid", "R_stale", "33117", "1.1", None, "TC");
        fx.ais_refinement("1.0.0", "sha-old", "R_old", "33117", "1.1", None, "TC");
    }
    let db = ScasDb::open(&path).unwrap();
    let result = search_tests(&db, "ALPHA", None).unwrap();
    assert_eq!(
        result
            .results
            .iter()
            .map(|hit| (hit.doc_number.as_str(), hit.ais_badge_ids.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("33117", vec!["R1".to_owned(), "R2".to_owned()]),
            ("33118", vec!["R3".to_owned()]),
            ("99999", Vec::new()),
        ]
    );

    // Without AIS tables badges are empty and search still succeeds.
    let no_ais_dir = tempdir().unwrap();
    let no_ais_path = no_ais_dir.path().join("scas.db");
    {
        let fx = Fixture::new(&no_ais_path);
        fx.doc("d", "33117", "NF", Some(17));
        fx.test_linked(
            "d",
            TestRow::new("t", Some("1.1"), Some("alpha"), Some("TC")),
        );
    }
    let no_ais_db = ScasDb::open(&no_ais_path).unwrap();
    let no_ais = search_tests(&no_ais_db, "alpha", None).unwrap();
    assert_eq!(no_ais.results.len(), 1);
    assert!(no_ais.results[0].ais_badge_ids.is_empty());

    // Malformed/non-conforming AIS tables degrade to empty badges.
    let malformed_dir = tempdir().unwrap();
    let malformed_path = malformed_dir.path().join("scas.db");
    {
        let fx = Fixture::new(&malformed_path);
        fx.doc("d", "33117", "NF", Some(17));
        fx.test_linked(
            "d",
            TestRow::new("t", Some("1.1"), Some("alpha"), Some("TC")),
        );
        let conn = Connection::open(&malformed_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ais_refinement(foo); INSERT INTO ais_refinement VALUES('x');",
        )
        .unwrap();
    }
    let malformed_db = ScasDb::open(&malformed_path).unwrap();
    let malformed = search_tests(&malformed_db, "alpha", None).unwrap();
    assert_eq!(malformed.results.len(), 1);
    assert!(malformed.results[0].ais_badge_ids.is_empty());
}

#[test]
fn mixed_null_fields_are_preserved_and_follow_sqlite_like_semantics() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc_full("d-meta", None, None, None, None, None);
        fx.doc_full(
            "10000-a",
            Some("10000"),
            Some("TestNF"),
            Some(17),
            Some(1),
            Some(2),
        );
        fx.test_linked(
            "d-meta",
            TestRow {
                section_nr: None,
                section_title: Some("mixed needle"),
                threat_refs: None,
                test_name: None,
                req_name: None,
                req_ref: None,
                req_desc: None,
                purpose: None,
                pre_conditions: None,
                exec_steps: None,
                exp_results: None,
                evidence_form: None,
                ..TestRow::new("null-meta-test", None, None, None)
            },
        );
        fx.test_linked(
            "10000-a",
            TestRow {
                section_nr: None,
                section_title: None,
                threat_refs: None,
                test_name: None,
                req_name: Some("needle req"),
                req_ref: None,
                req_desc: None,
                purpose: None,
                pre_conditions: None,
                exec_steps: None,
                exp_results: None,
                evidence_form: None,
                ..TestRow::new("req-only", None, None, None)
            },
        );
        fx.test_linked(
            "10000-a",
            TestRow {
                section_nr: None,
                section_title: None,
                test_name: None,
                req_name: None,
                purpose: Some("needle in purpose"),
                ..TestRow::new("all-null", None, None, None)
            },
        );
        fx.test_linked(
            "10000-a",
            TestRow::new(
                "full-test",
                Some("1.1"),
                Some("mixed needle full"),
                Some("TC_FULL"),
            ),
        );
    }
    let db = ScasDb::open(&path).unwrap();
    let result = search_tests(&db, "needle", None).unwrap();
    // NULL doc_number sorts first in SQLite ORDER BY; within the same doc,
    // NULL section_nr sorts before "1.1". The all-NULL row matches only its
    // non-searchable purpose field and is not returned.
    assert_eq!(
        ids(&result),
        vec!["null-meta-test", "req-only", "full-test"]
    );

    let meta = &result.results[0];
    assert_eq!(meta.doc_id, "d-meta");
    assert_eq!(meta.doc_number, "");
    assert_eq!(meta.nf_name, "");
    assert_eq!(meta.release, None);
    assert_eq!(meta.mid_v, None);
    assert_eq!(meta.min_v, None);
    assert_eq!(meta.version, "0.0.0");
    assert_eq!(meta.section_nr, None);
    assert_eq!(meta.section_title.as_deref(), Some("mixed needle"));
    assert_eq!(meta.test_name, None);
    assert_eq!(meta.req_name, None);
    assert_eq!(meta.threat_refs, None);
    assert_eq!(meta.req_ref, None);
    assert_eq!(meta.req_desc, None);
    assert_eq!(meta.purpose, None);
    assert_eq!(meta.pre_conditions, None);
    assert_eq!(meta.exec_steps, None);
    assert_eq!(meta.exp_results, None);
    assert_eq!(meta.evidence_form, None);

    let req_only = &result.results[1];
    assert_eq!(req_only.section_nr, None);
    assert_eq!(req_only.section_title, None);
    assert_eq!(req_only.test_name, None);
    assert_eq!(req_only.req_name.as_deref(), Some("needle req"));

    let full = &result.results[2];
    assert_eq!(full.doc_number, "10000");
    assert_eq!(full.release, Some(17));
    assert_eq!(full.version, "17.1.2");
    assert_eq!(full.section_nr.as_deref(), Some("1.1"));
}

#[test]
fn missing_unreadable_and_incomplete_databases_return_typed_errors() {
    let dir = tempdir().unwrap();

    let missing_path = dir.path().join("missing.db");
    let missing = ScasDb::new(&missing_path);
    assert!(matches!(
        search_tests(&missing, "alpha", None),
        Err(ScasError::NotFound(_))
    ));

    let garbage_path = dir.path().join("garbage.db");
    fs::write(
        &garbage_path,
        b"this is definitely not a sqlite database file, only garbage bytes",
    )
    .unwrap();
    let garbage = ScasDb::new(&garbage_path);
    assert!(matches!(
        search_tests(&garbage, "alpha", None),
        Err(ScasError::Unreadable(_))
    ));

    let missing_table_path = dir.path().join("missing_table.db");
    {
        let conn = Connection::open(&missing_table_path).unwrap();
        conn.execute_batch("CREATE TABLE doc(doc_id, doc_number, nf_name, release);")
            .unwrap();
    }
    let missing_table = ScasDb::new(&missing_table_path);
    match search_tests(&missing_table, "alpha", None) {
        Err(ScasError::Shape(message)) => {
            assert!(message.contains("test"), "{message}");
            assert!(message.contains("test_to_doc"), "{message}");
        }
        other => panic!("expected Shape error, got {other:?}"),
    }
    assert!(matches!(
        search_tests(&missing_table, "", None),
        Err(ScasError::Shape(_))
    ));

    let missing_column_path = dir.path().join("missing_column.db");
    {
        let conn = Connection::open(&missing_column_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE doc(doc_id, doc_number, nf_name, release, mid_v, min_v); \
             CREATE TABLE test(test_id, section_nr, section_title, test_name); \
             CREATE TABLE test_to_doc(doc_id, test_id);",
        )
        .unwrap();
    }
    let missing_column = ScasDb::new(&missing_column_path);
    assert!(matches!(
        search_tests(&missing_column, "alpha", None),
        Err(ScasError::Sqlite(_))
    ));
}

#[test]
fn serialization_shape_and_db_method_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc_full(
            "d1",
            Some("33511"),
            Some("TestNF"),
            Some(17),
            Some(2),
            Some(3),
        );
        fx.test_linked(
            "d1",
            TestRow::new("t-json", Some("1.1"), Some("JSON Section"), Some("TC_JSON"))
                .with_req_name(Some("Req JSON")),
        );
        fx.test_linked(
            "d1",
            TestRow {
                section_nr: None,
                section_title: Some("JSON Null"),
                threat_refs: None,
                test_name: None,
                req_name: None,
                req_ref: None,
                req_desc: None,
                purpose: None,
                pre_conditions: None,
                exec_steps: None,
                exp_results: None,
                evidence_form: None,
                ..TestRow::new("t-null", None, None, None)
            },
        );
    }
    let db = ScasDb::open(&path).unwrap();

    let result = db.search_tests("json", None).unwrap();
    let value = serde_json::to_value(&result).unwrap();
    let top_keys: BTreeSet<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        top_keys,
        BTreeSet::from(["query", "releases", "selected_release", "results"])
    );
    assert_eq!(value["query"], "json");
    assert_eq!(value["releases"], serde_json::json!([17]));
    assert!(value["selected_release"].is_null());
    assert_eq!(value["results"].as_array().unwrap().len(), 2);

    let hit_value = value["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["test_id"] == "t-json")
        .unwrap();
    let hit_keys: BTreeSet<&str> = hit_value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        hit_keys,
        BTreeSet::from([
            "doc_id",
            "doc_number",
            "nf_name",
            "release",
            "mid_v",
            "min_v",
            "version",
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
            "ais_badge_ids",
        ])
    );
    assert_eq!(hit_value["doc_id"], "d1");
    assert_eq!(hit_value["doc_number"], "33511");
    assert_eq!(hit_value["nf_name"], "TestNF");
    assert_eq!(hit_value["release"], 17);
    assert_eq!(hit_value["mid_v"], 2);
    assert_eq!(hit_value["min_v"], 3);
    assert_eq!(hit_value["version"], "17.2.3");
    assert_eq!(hit_value["test_id"], "t-json");
    assert_eq!(hit_value["section_nr"], "1.1");
    assert_eq!(hit_value["section_title"], "JSON Section");
    assert_eq!(hit_value["test_name"], "TC_JSON");
    assert_eq!(hit_value["req_name"], "Req JSON");
    assert_eq!(hit_value["req_ref"], "TS 33.501");
    assert_eq!(hit_value["req_desc"], "Requirement description");
    assert_eq!(hit_value["purpose"], "Purpose");
    assert_eq!(hit_value["pre_conditions"], "Pre-condition");
    assert_eq!(hit_value["exec_steps"], "Execution step");
    assert_eq!(hit_value["exp_results"], "Expected result");
    assert_eq!(hit_value["evidence_form"], "Evidence");
    assert_eq!(hit_value["ais_badge_ids"], serde_json::json!([]));

    let round_trip: SearchResult = serde_json::from_value(value).unwrap();
    assert_eq!(round_trip, result);

    let null_result = search_tests(&db, "JSON Null", None).unwrap();
    let null_value = serde_json::to_value(&null_result).unwrap();
    let null_hit = &null_value["results"][0];
    assert_eq!(null_hit["test_id"], "t-null");
    assert!(null_hit["section_nr"].is_null());
    assert!(null_hit["test_name"].is_null());
    assert!(null_hit["req_name"].is_null());
    assert_eq!(null_hit["section_title"], "JSON Null");
    let round_trip_nulls: SearchResult = serde_json::from_value(null_value).unwrap();
    assert_eq!(round_trip_nulls, null_result);

    // Public type fields remain directly constructible for callers/tests.
    let hit = SearchHit {
        doc_id: "d1".to_owned(),
        ..SearchHit::default()
    };
    assert_eq!(hit.doc_id, "d1");
    assert!(hit.section_nr().is_empty());
}
