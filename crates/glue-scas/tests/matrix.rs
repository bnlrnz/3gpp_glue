#[path = "support/matrix_fixture.rs"]
mod fixture;

use fixture::Fixture;
use glue_scas::{
    family_detail, release_matrix, FamilyDetail, FamilyEdition, MatrixCell, MatrixFamily,
    ReleaseColumn, ReleaseMatrix, ScasDb,
};
use tempfile::tempdir;

fn names(matrix: &ReleaseMatrix) -> Vec<&str> {
    matrix
        .families
        .iter()
        .map(|family| family.doc_number.as_str())
        .collect()
}

#[test]
fn release_columns_group_legacy_releases_and_only_show_present_columns() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        // Releases 15/16/17 share a family; only 17 gets its own column.
        fx.doc("r15-a", "33001", "NF15", Some(15));
        fx.doc("r16-a", "33001", "NF15", Some(16));
        fx.doc("r17-a", "33001", "NF15", Some(17));
        fx.doc("r19-a", "33002", "NF19", Some(19));
        fx.doc("r20-a", "33003", "NF20", Some(20));
        fx.doc("rn-a", "33004", "NFNull", None);
        fx.doc("r0-a", "33005", "NF0", Some(0));
        fx.doc("r1-a", "33005", "NF0", Some(1));
        fx.doc("r4-a", "33006", "NF4", Some(4));
        fx.doc("r5-a", "33006", "NF4", Some(5));
    }

    let db = ScasDb::open(&path).unwrap();
    let matrix = release_matrix(&db, None).unwrap();
    assert_eq!(
        matrix.columns,
        vec![
            ReleaseColumn {
                key: 17,
                label: "Rel 17".to_owned()
            },
            ReleaseColumn {
                key: 19,
                label: "Rel 19".to_owned()
            },
            ReleaseColumn {
                key: 20,
                label: "Rel 20".to_owned()
            },
            ReleaseColumn {
                key: 0,
                label: "Other".to_owned()
            },
        ]
    );

    let family_33001 = matrix.family("33001").expect("family 33001");
    assert_eq!(family_33001.release_cells.len(), 2);
    let other = &family_33001.release_cells[&0];
    assert_eq!(other.count, 2);
    assert_eq!(other.latest_doc_id, "r16-a");
    assert_eq!(other.latest_release, Some(16));
    assert_eq!(other.latest_version, "16.0.0");
    let rel17 = &family_33001.release_cells[&17];
    assert_eq!(rel17.count, 1);
    assert_eq!(rel17.latest_doc_id, "r17-a");
    assert_eq!(rel17.latest_release, Some(17));

    // NULL, 0, 1, 4 and 5 all collapse into Other.
    let family_33004 = matrix.family("33004").unwrap();
    assert_eq!(
        family_33004
            .release_cells
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![0]
    );
    let null_cell = &family_33004.release_cells[&0];
    assert_eq!(null_cell.latest_release, None);
    assert_eq!(null_cell.latest_version, "0.0.0");
    assert_eq!(null_cell.count, 1);

    let family_33005 = matrix.family("33005").unwrap();
    assert_eq!(family_33005.release_cells.len(), 1);
    let legacy_cell = &family_33005.release_cells[&0];
    assert_eq!(legacy_cell.count, 2);
    // Latest is the lexicographically last doc_id, not the highest release.
    assert_eq!(legacy_cell.latest_doc_id, "r1-a");
    assert_eq!(legacy_cell.latest_release, Some(1));
    assert!(legacy_cell.ais_badge_ids.is_empty());

    let family_33006 = matrix.family("33006").unwrap();
    assert_eq!(family_33006.release_cells[&0].count, 2);
    assert_eq!(family_33006.release_cells[&0].latest_doc_id, "r5-a");

    // No AIS tables: every family and cell has an empty badge list.
    for family in &matrix.families {
        assert!(family.ais_badge_ids.is_empty());
        for cell in family.release_cells.values() {
            assert!(cell.ais_badge_ids.is_empty());
        }
    }
}

#[test]
fn release_columns_for_old_only_and_new_only_databases() {
    let old_dir = tempdir().unwrap();
    let old_path = old_dir.path().join("old.db");
    {
        let fx = Fixture::new(&old_path);
        fx.doc("old-1", "33500", "OldNF", Some(15));
        fx.doc("old-2", "33500", "OldNF", Some(16));
        fx.doc("old-3", "33501", "OldNF2", Some(5));
    }
    let old_db = ScasDb::open(&old_path).unwrap();
    let old_matrix = old_db.release_matrix(None).unwrap();
    assert_eq!(
        old_matrix.columns,
        vec![ReleaseColumn {
            key: 0,
            label: "Other".to_owned()
        }]
    );
    assert!(old_matrix
        .family("33500")
        .unwrap()
        .release_cells
        .contains_key(&0));

    let new_dir = tempdir().unwrap();
    let new_path = new_dir.path().join("new.db");
    {
        let fx = Fixture::new(&new_path);
        fx.doc("new-1", "33510", "NewNF", Some(17));
    }
    let new_db = ScasDb::open(&new_path).unwrap();
    let new_matrix = release_matrix(&new_db, None).unwrap();
    assert_eq!(
        new_matrix.columns,
        vec![ReleaseColumn {
            key: 17,
            label: "Rel 17".to_owned()
        }]
    );
    assert!(!new_matrix
        .family("33510")
        .unwrap()
        .release_cells
        .contains_key(&0));
}

#[test]
fn families_group_by_exact_doc_number_with_latest_and_display_number() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc_full(
            "33511-002",
            Some("33511"),
            Some("NF First"),
            Some(17),
            Some(1),
            Some(2),
        );
        fx.doc_full(
            "33511-001",
            Some("33511"),
            Some("NF Different"),
            Some(17),
            Some(0),
            Some(1),
        );
        fx.doc_full(
            "33511-003",
            Some("33511"),
            Some("NF Third"),
            Some(19),
            Some(4),
            Some(5),
        );
        fx.doc("33129-1-a00", "33129-1", "Multipart", Some(17));
        fx.doc("a00", "10000", "Plain", Some(17));
    }

    let db = ScasDb::open(&path).unwrap();
    let matrix = db.release_matrix(None).unwrap();
    assert_eq!(names(&matrix), vec!["10000", "33129-1", "33511"]);

    let family = matrix.family("33511").unwrap();
    assert_eq!(family.nf_name, "NF Different");
    assert_eq!(family.display_number, "33.511");
    assert_eq!(family.release_cells.len(), 2);

    let rel17 = &family.release_cells[&17];
    assert_eq!(rel17.latest_doc_id, "33511-002");
    assert_eq!(rel17.latest_version, "17.1.2");
    assert_eq!(rel17.latest_release, Some(17));
    assert_eq!(rel17.count, 2);

    let rel19 = &family.release_cells[&19];
    assert_eq!(rel19.latest_doc_id, "33511-003");
    assert_eq!(rel19.latest_version, "19.4.5");
    assert_eq!(rel19.count, 1);

    let multipart = matrix.family("33129-1").unwrap();
    assert_eq!(multipart.display_number, "33.129-1");
    assert_eq!(multipart.nf_name, "Multipart");

    let plain = matrix.family("10000").unwrap();
    assert_eq!(plain.display_number, "10000");
    assert_eq!(plain.nf_name, "Plain");
}

#[test]
fn families_are_ordered_case_insensitively_by_doc_number_then_nf_name() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("id-1", "b200", "Beta", Some(17));
        fx.doc("id-2", "A100", "alpha", Some(17));
        // Case-variant doc numbers stay separate families; nf_name breaks
        // the casefolded doc_number tie.
        fx.doc("id-3", "abc", "Zeta", Some(17));
        fx.doc("id-4", "ABC", "alpha", Some(17));
    }

    let db = ScasDb::open(&path).unwrap();
    let matrix = release_matrix(&db, None).unwrap();
    assert_eq!(names(&matrix), vec!["A100", "ABC", "abc", "b200"]);
    assert_eq!(matrix.rows().len(), 4);
}

#[test]
fn q_filter_is_case_insensitive_substring_and_recomputes_columns() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc("33511-a", "33511", "TestNF", Some(17));
        fx.doc("33511-b", "33511", "TestNF", Some(20));
        fx.doc("33117-a", "33117", "OtherNF", Some(19));
        fx.doc("33200-a", "33200", "Alpha Beta", Some(15));
        // nf_name of a family comes from the first doc_id remaining after the
        // q filter.
        fx.doc("33512-0", "33512", "OldName", Some(17));
        fx.doc("33512-1", "33512", "TestNF", Some(17));
    }

    let db = ScasDb::open(&path).unwrap();

    let all = release_matrix(&db, None).unwrap();
    assert_eq!(
        all.columns
            .iter()
            .map(|column| column.key)
            .collect::<Vec<_>>(),
        vec![17, 19, 20, 0]
    );
    assert_eq!(all.family("33512").unwrap().nf_name, "OldName");

    // Empty and whitespace-only queries behave like no filter.
    for query in [Some(""), Some("   ")] {
        let matrix = release_matrix(&db, query).unwrap();
        assert_eq!(matrix, all);
    }

    let testnf = release_matrix(&db, Some("  TeStNf  ")).unwrap();
    assert_eq!(names(&testnf), vec!["33511", "33512"]);
    assert_eq!(
        testnf.columns,
        vec![
            ReleaseColumn {
                key: 17,
                label: "Rel 17".to_owned()
            },
            ReleaseColumn {
                key: 20,
                label: "Rel 20".to_owned()
            },
        ]
    );
    assert_eq!(testnf.family("33511").unwrap().nf_name, "TestNF");
    assert_eq!(testnf.family("33512").unwrap().nf_name, "TestNF");
    assert_eq!(
        testnf
            .family("33511")
            .unwrap()
            .release_cells
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![17, 20]
    );

    // Matches doc_number as well as nf_name, and matches by substring.
    let number = release_matrix(&db, Some("331")).unwrap();
    assert_eq!(names(&number), vec!["33117"]);
    assert_eq!(
        number.columns,
        vec![ReleaseColumn {
            key: 19,
            label: "Rel 19".to_owned()
        }]
    );

    // Single-character queries are allowed (legacy has no minimum length).
    let short = release_matrix(&db, Some("o")).unwrap();
    assert_eq!(names(&short), vec!["33117", "33512"]);
    assert_eq!(
        short
            .columns
            .iter()
            .map(|column| column.key)
            .collect::<Vec<_>>(),
        vec![17, 19]
    );
    assert_eq!(short.family("33512").unwrap().nf_name, "OldName");

    // Internal whitespace is preserved, matching legacy substring semantics.
    let spaced = release_matrix(&db, Some("alpha beta")).unwrap();
    assert_eq!(names(&spaced), vec!["33200"]);
    assert_eq!(
        spaced.columns,
        vec![ReleaseColumn {
            key: 0,
            label: "Other".to_owned()
        }]
    );
    assert!(release_matrix(&db, Some("alpha  beta"))
        .unwrap()
        .families
        .is_empty());

    let no_match = release_matrix(&db, Some("not-a-real-family")).unwrap();
    assert!(no_match.families.is_empty());
    assert!(no_match.columns.is_empty());

    assert_eq!(db.release_matrix(Some("33117")).unwrap(), number);
}

#[test]
fn ais_badges_use_latest_version_dot_stripped_keys_and_refinement_order() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new_with_ais(&path);
        fx.doc("33511-a", "33511", "TestNF", Some(17));
        fx.doc("33117-a", "33117", "DottedNF", Some(18));
        fx.doc("33118-a", "33.118", "Dotted2NF", Some(18));
        fx.doc("40000-a", "40000", "NoAisNF", Some(17));

        fx.ais_doc("1.0.0", "sha-old", "2020-01-01 00:00:00");
        fx.ais_doc("3.0.0", "sha-mid", "2026-02-01 00:00:00");
        fx.ais_doc("2.0.0", "sha-new", "2026-03-01 00:00:00");

        // Latest ingested version is 2.0.0 despite lower version string.
        fx.ais_refinement("2.0.0", "sha-new", "R2", "33117");
        fx.ais_refinement("2.0.0", "sha-new", "R1", "33.117");
        fx.ais_refinement("2.0.0", "sha-new", "R10", "33.118");
        fx.ais_refinement("2.0.0", "sha-wrong", "R_wrong_sha", "33117");
        // Older/newer non-latest versions must not appear.
        fx.ais_refinement("1.0.0", "sha-old", "R_old", "33511");
        fx.ais_refinement("3.0.0", "sha-mid", "R_stale", "33117");
    }

    let db = ScasDb::open(&path).unwrap();
    let matrix = release_matrix(&db, None).unwrap();

    let dotted = matrix.family("33117").unwrap();
    assert_eq!(dotted.ais_badge_ids, vec!["R1", "R2"]);
    for cell in dotted.release_cells.values() {
        assert_eq!(cell.ais_badge_ids, vec!["R1", "R2"]);
    }

    // Dots are stripped on both sides of the match.
    let dotted2 = matrix.family("33.118").unwrap();
    assert_eq!(dotted2.ais_badge_ids, vec!["R10"]);

    for doc_number in ["33511", "40000"] {
        let family = matrix.family(doc_number).unwrap();
        assert!(family.ais_badge_ids.is_empty());
        for cell in family.release_cells.values() {
            assert!(cell.ais_badge_ids.is_empty());
        }
    }

    let detail = family_detail(&db, "33117").unwrap().unwrap();
    assert_eq!(detail.editions.len(), 1);
    assert_eq!(detail.editions[0].ais_badge_ids, vec!["R1", "R2"]);
    let no_badges = db.family_detail("40000").unwrap().unwrap();
    assert!(no_badges.editions[0].ais_badge_ids.is_empty());
}

#[test]
fn family_detail_orders_editions_and_reports_test_counts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new(&path);
        fx.doc_full(
            "33511-a00",
            Some("33511"),
            Some("NF First"),
            Some(17),
            Some(0),
            Some(1),
        );
        fx.doc_full(
            "33511-b00",
            Some("33511"),
            Some("NF Second"),
            Some(17),
            Some(0),
            Some(2),
        );
        fx.doc_full(
            "33511-c00",
            Some("33511"),
            Some("NF Third"),
            Some(20),
            Some(1),
            Some(0),
        );
        fx.doc_full(
            "33511-d00",
            Some("33511"),
            Some("NF Fourth"),
            Some(16),
            Some(3),
            Some(4),
        );
        fx.doc_full(
            "33511-e00",
            Some("33511"),
            Some("NF Fifth"),
            Some(0),
            Some(0),
            Some(0),
        );
        fx.doc_full(
            "33511-f00",
            Some("33511"),
            Some("NF Sixth"),
            None,
            None,
            None,
        );
        fx.doc_full(
            "33511-g00",
            Some("33511"),
            Some("NF Seventh"),
            Some(15),
            Some(2),
            Some(1),
        );
        fx.doc("33129-1-a00", "33129-1", "Multipart", Some(17));

        fx.test("test-1", "33511-a00", "1.1", "TC_A");
        fx.test("test-2", "33511-a00", "1.2", "TC_B");
        fx.test("test-3", "33511-c00", "1.1", "TC_C");
    }

    let db = ScasDb::open(&path).unwrap();
    let detail = family_detail(&db, "33511").unwrap().expect("detail");
    assert_eq!(
        detail,
        FamilyDetail {
            doc_number: "33511".to_owned(),
            nf_name: "NF First".to_owned(),
            display_number: "33.511".to_owned(),
            editions: vec![
                FamilyEdition {
                    doc_id: "33511-a00".to_owned(),
                    nf_name: "NF First".to_owned(),
                    release: Some(17),
                    release_key: 17,
                    release_label: "Rel 17".to_owned(),
                    version: "17.0.1".to_owned(),
                    test_count: 2,
                    ais_badge_ids: Vec::new(),
                },
                FamilyEdition {
                    doc_id: "33511-b00".to_owned(),
                    nf_name: "NF Second".to_owned(),
                    release: Some(17),
                    release_key: 17,
                    release_label: "Rel 17".to_owned(),
                    version: "17.0.2".to_owned(),
                    test_count: 0,
                    ais_badge_ids: Vec::new(),
                },
                FamilyEdition {
                    doc_id: "33511-c00".to_owned(),
                    nf_name: "NF Third".to_owned(),
                    release: Some(20),
                    release_key: 20,
                    release_label: "Rel 20".to_owned(),
                    version: "20.1.0".to_owned(),
                    test_count: 1,
                    ais_badge_ids: Vec::new(),
                },
                FamilyEdition {
                    doc_id: "33511-d00".to_owned(),
                    nf_name: "NF Fourth".to_owned(),
                    release: Some(16),
                    release_key: 0,
                    release_label: "Other".to_owned(),
                    version: "16.3.4".to_owned(),
                    test_count: 0,
                    ais_badge_ids: Vec::new(),
                },
                FamilyEdition {
                    doc_id: "33511-e00".to_owned(),
                    nf_name: "NF Fifth".to_owned(),
                    release: Some(0),
                    release_key: 0,
                    release_label: "Other".to_owned(),
                    version: "0.0.0".to_owned(),
                    test_count: 0,
                    ais_badge_ids: Vec::new(),
                },
                FamilyEdition {
                    doc_id: "33511-f00".to_owned(),
                    nf_name: "NF Sixth".to_owned(),
                    release: None,
                    release_key: 0,
                    release_label: "Other".to_owned(),
                    version: "0.0.0".to_owned(),
                    test_count: 0,
                    ais_badge_ids: Vec::new(),
                },
                FamilyEdition {
                    doc_id: "33511-g00".to_owned(),
                    nf_name: "NF Seventh".to_owned(),
                    release: Some(15),
                    release_key: 0,
                    release_label: "Other".to_owned(),
                    version: "15.2.1".to_owned(),
                    test_count: 0,
                    ais_badge_ids: Vec::new(),
                },
            ],
        }
    );

    let multipart = db.family_detail("33129-1").unwrap().unwrap();
    assert_eq!(multipart.display_number, "33.129-1");
    assert_eq!(multipart.editions.len(), 1);
    assert_eq!(multipart.editions[0].test_count, 0);

    // Exact match: the prefix and unknown numbers are missing.
    assert_eq!(family_detail(&db, "33129").unwrap(), None);
    assert_eq!(db.family_detail("99999").unwrap(), None);
}

#[test]
fn empty_database_has_empty_matrix_and_no_family_detail() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("empty.db");
    {
        let _fx = Fixture::new(&path);
    }
    let db = ScasDb::open(&path).unwrap();
    let matrix = release_matrix(&db, None).unwrap();
    assert_eq!(
        matrix,
        ReleaseMatrix {
            columns: Vec::new(),
            families: Vec::new(),
        }
    );
    assert!(matrix.rows().is_empty());
    assert_eq!(family_detail(&db, "33511").unwrap(), None);
}

#[test]
fn serialization_shape_is_deterministic_and_roundtrips() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    {
        let fx = Fixture::new_with_ais(&path);
        fx.doc_full(
            "33511-a00",
            Some("33511"),
            Some("NF Alpha"),
            Some(17),
            Some(1),
            Some(2),
        );
        fx.doc_full(
            "33511-b00",
            Some("33511"),
            Some("NF Alpha"),
            Some(15),
            Some(0),
            Some(0),
        );
        fx.test("test-1", "33511-a00", "1.1", "TC_A");
        fx.ais_doc("2.0.0", "sha-new", "2026-03-01 00:00:00");
        fx.ais_refinement("2.0.0", "sha-new", "R1", "33511");
    }

    let db = ScasDb::open(&path).unwrap();
    let matrix = release_matrix(&db, None).unwrap();
    let detail = family_detail(&db, "33511").unwrap().unwrap();

    let matrix_json = serde_json::to_string(&matrix).unwrap();
    assert_eq!(matrix_json, serde_json::to_string(&matrix).unwrap());
    let detail_json = serde_json::to_string(&detail).unwrap();
    assert_eq!(detail_json, serde_json::to_string(&detail).unwrap());

    let value: serde_json::Value = serde_json::from_str(&matrix_json).unwrap();
    let top = value.as_object().unwrap();
    assert_eq!(
        top.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["columns", "families"]
    );
    assert_eq!(top["columns"][0]["key"], 17);
    assert_eq!(top["columns"][0]["label"], "Rel 17");
    assert_eq!(top["columns"][1]["key"], 0);
    assert_eq!(top["columns"][1]["label"], "Other");

    let family = &top["families"][0];
    let family_keys: Vec<&str> = family
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        family_keys,
        vec![
            "ais_badge_ids",
            "display_number",
            "doc_number",
            "nf_name",
            "release_cells",
        ]
    );
    assert_eq!(family["doc_number"], "33511");
    assert_eq!(family["display_number"], "33.511");
    assert_eq!(family["ais_badge_ids"], serde_json::json!(["R1"]));

    let cell = &family["release_cells"]["17"];
    let cell_keys: Vec<&str> = cell
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        cell_keys,
        vec![
            "ais_badge_ids",
            "count",
            "latest_doc_id",
            "latest_release",
            "latest_version",
        ]
    );
    assert_eq!(cell["latest_doc_id"], "33511-a00");
    assert_eq!(cell["latest_version"], "17.1.2");
    assert_eq!(cell["latest_release"], 17);
    assert_eq!(cell["count"], 1);

    let detail_value: serde_json::Value = serde_json::from_str(&detail_json).unwrap();
    assert_eq!(
        detail_value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["display_number", "doc_number", "editions", "nf_name"]
    );
    let edition = &detail_value["editions"][0];
    assert_eq!(
        edition
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "ais_badge_ids",
            "doc_id",
            "nf_name",
            "release",
            "release_key",
            "release_label",
            "test_count",
            "version",
        ]
    );
    assert_eq!(edition["release"], 17);
    assert_eq!(edition["release_key"], 17);
    assert_eq!(edition["release_label"], "Rel 17");
    assert_eq!(edition["test_count"], 1);

    let decoded_matrix: ReleaseMatrix = serde_json::from_str(&matrix_json).unwrap();
    assert_eq!(decoded_matrix, matrix);
    let decoded_detail: FamilyDetail = serde_json::from_str(&detail_json).unwrap();
    assert_eq!(decoded_detail, detail);

    // The strict key lists above rely on serde_json's sorted map keys; keep
    // the model types referenced directly so this test also covers public
    // struct construction.
    let _: &[ReleaseColumn] = &matrix.columns;
    let _: &[MatrixFamily] = &matrix.families;
    let _: Option<&MatrixCell> = matrix.families[0].release_cells.get(&17);
}
