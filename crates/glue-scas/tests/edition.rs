#[path = "support/edition_fixture.rs"]
mod fixture;

use fixture::Fixture;
use glue_scas::{
    build_version_chain, build_version_chain_from_family, family_tests_for_doc_number,
    load_edition, load_edition_for_doc, load_edition_for_doc_with_specs_base,
    load_edition_with_specs_base, match_rank, EditionDetail, RenderedFields, RenderedTest, ScasDb,
    ScasTest, VersionChain, VersionChainEntry, VersionChainGroup, CURRENT_TEST_RANK,
};
use tempfile::tempdir;

const BUTLER: &str = "http://butler.example";

fn test_identity(
    name: Option<&str>,
    section_nr: Option<&str>,
    section_title: Option<&str>,
) -> ScasTest {
    ScasTest {
        test_name: name.map(str::to_owned),
        section_nr: section_nr.map(str::to_owned),
        section_title: section_title.map(str::to_owned),
        ..ScasTest::default()
    }
}

fn raw_test(db: &ScasDb, doc_id: &str, test_id: &str) -> ScasTest {
    db.tests_for_doc(doc_id)
        .expect("load tests")
        .into_iter()
        .find(|test| test.test_id() == test_id)
        .expect("test exists")
}

fn link(major_minor: &str, base: &str) -> String {
    let digits = major_minor.replace('.', "");
    format!(
        "<a target='_blank' rel='noopener noreferrer' href='{base}?search_input={digits}'>{major_minor}</a>"
    )
}

#[test]
fn match_rank_name_rules_and_blocker() {
    // Equal normalized test names beat every section/title difference.
    assert_eq!(
        match_rank(
            &test_identity(Some("  TC_Alpha\n"), Some("1.1"), Some("First")),
            &test_identity(Some("tc_alpha"), Some("9.9"), Some("Second")),
        ),
        Some(4)
    );
    assert_eq!(
        match_rank(
            &test_identity(Some("ÄÖ"), None, None),
            &test_identity(Some("äö"), Some("1.1"), Some("Title")),
        ),
        Some(4)
    );
    // Both names present and different blocks section/title fallback.
    assert_eq!(
        match_rank(
            &test_identity(Some("TC_A"), Some("1.1"), Some("Same Title")),
            &test_identity(Some("TC_B"), Some("1.1"), Some("Same Title")),
        ),
        None
    );
    // Whitespace-only names normalize to empty and do not count as present.
    assert_eq!(
        match_rank(
            &test_identity(Some("   "), Some("1.1"), Some("Shared Title")),
            &test_identity(Some(""), Some("1.1"), Some("shared title")),
        ),
        Some(3)
    );
}

#[test]
fn match_rank_falls_back_when_one_or_both_names_are_missing() {
    // One side has a name, title is equal and raw section numbers match -> 3.
    assert_eq!(
        match_rank(
            &test_identity(Some("Only One"), Some("1.1"), Some("Shared Title")),
            &test_identity(None, Some("1.1"), Some(" shared title ")),
        ),
        Some(3)
    );
    // Title equal after normalization, raw section numbers differ -> 2.
    assert_eq!(
        match_rank(
            &test_identity(Some("Only One"), Some("1.1"), Some("Shared\nTitle")),
            &test_identity(Some(""), Some("1.2"), Some("sharedtitle")),
        ),
        Some(2)
    );
    // Title differs, raw section numbers equal and non-empty -> 1.
    assert_eq!(
        match_rank(
            &test_identity(Some("Only One"), Some("1.1"), Some("First")),
            &test_identity(None, Some("1.1"), Some("Second")),
        ),
        Some(1)
    );
    // Both names missing behaves the same way.
    assert_eq!(
        match_rank(
            &test_identity(None, Some("2.3"), Some("Same")),
            &test_identity(None, Some("2.3"), Some("same")),
        ),
        Some(3)
    );
    assert_eq!(
        match_rank(
            &test_identity(None, Some("2.3"), Some("Same")),
            &test_identity(None, Some("2.4"), Some("same")),
        ),
        Some(2)
    );
    assert_eq!(
        match_rank(
            &test_identity(None, Some("2.3"), Some("One")),
            &test_identity(None, Some("2.3"), Some("Two")),
        ),
        Some(1)
    );
}

#[test]
fn match_rank_raw_section_number_exactness_and_empty_fallback() {
    // Section numbers are compared raw (no trimming/case normalization).
    assert_eq!(
        match_rank(
            &test_identity(None, Some(" 1.1"), Some("Title")),
            &test_identity(None, Some("1.1"), Some("Title")),
        ),
        Some(2)
    );
    assert_eq!(
        match_rank(
            &test_identity(None, Some(" 1.1"), Some("Title A")),
            &test_identity(None, Some("1.1"), Some("Title B")),
        ),
        None
    );
    // Missing/empty titles and sections never fabricate a match.
    assert_eq!(
        match_rank(
            &test_identity(None, None, None),
            &test_identity(None, None, None),
        ),
        None
    );
    assert_eq!(
        match_rank(
            &test_identity(None, Some(""), Some("   ")),
            &test_identity(None, Some(""), Some("")),
        ),
        None
    );
    // Both empty section strings are falsy in legacy Python and do not match.
    assert_eq!(
        match_rank(
            &test_identity(None, Some(""), Some("Title")),
            &test_identity(None, Some(""), Some("Title")),
        ),
        Some(2)
    );
    // A non-empty whitespace section is truthy and compares raw-equal.
    assert_eq!(
        match_rank(
            &test_identity(None, Some(" "), Some("Title A")),
            &test_identity(None, Some(" "), Some("Title B")),
        ),
        Some(1)
    );
    // None and Some("") are both treated as missing, not equal.
    assert_eq!(
        match_rank(
            &test_identity(None, None, Some("Title")),
            &test_identity(None, Some(""), Some("Title")),
        ),
        Some(2)
    );
}

#[test]
fn version_chain_groups_same_test_ids_splits_changes_and_sorts_docs() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = {
        let fx = Fixture::new(&path);
        // Insert docs out of doc_id order to verify lexicographic ordering.
        fx.doc_release("10000-c00", "10000", "NF", 19);
        fx.doc_release("10000-a00", "10000", "NF", 17);
        fx.doc_release("10000-b00", "10000", "NF", 18);
        fx.doc_release("10000-d00", "10000", "NF", 20);
        fx.doc_release("20000-a00", "20000", "Other NF", 17);

        // One test row linked to all four editions: same matched test_id.
        fx.test("test-shared", "10000-a00", "1.1", "Alpha", "TC_A");
        fx.link("10000-b00", "test-shared");
        fx.link("10000-c00", "test-shared");
        fx.link("10000-d00", "test-shared");

        // Changed test: old row in a/b, new row in c/d (same test name).
        fx.test("test-b-old", "10000-a00", "1.2", "Beta", "TC_B");
        fx.link("10000-b00", "test-b-old");
        fx.test("test-b-new", "10000-c00", "1.2", "Beta", "TC_B");
        fx.link("10000-d00", "test-b-new");

        // Added test present only in the latest edition.
        fx.test("test-added", "10000-d00", "1.3", "Gamma", "TC_NEW");

        // Same test name in another document family must be ignored.
        fx.test("other-shared", "20000-a00", "1.1", "Alpha", "TC_A");
        ScasDb::open(&path).unwrap()
    };

    let shared = raw_test(&db, "10000-d00", "test-shared");
    let chain = build_version_chain(&db, &shared, "10000-d00").unwrap();
    assert_eq!(
        chain,
        VersionChain {
            entries: vec![
                VersionChainEntry {
                    doc_id: "10000-a00".to_owned(),
                    test_id: "test-shared".to_owned(),
                    rank: 4,
                    is_current: false,
                },
                VersionChainEntry {
                    doc_id: "10000-b00".to_owned(),
                    test_id: "test-shared".to_owned(),
                    rank: 4,
                    is_current: false,
                },
                VersionChainEntry {
                    doc_id: "10000-c00".to_owned(),
                    test_id: "test-shared".to_owned(),
                    rank: 4,
                    is_current: false,
                },
                VersionChainEntry {
                    doc_id: "10000-d00".to_owned(),
                    test_id: "test-shared".to_owned(),
                    rank: CURRENT_TEST_RANK,
                    is_current: true,
                },
            ],
            groups: vec![VersionChainGroup {
                group: 0,
                test_id: "test-shared".to_owned(),
                doc_ids: vec![
                    "10000-a00".to_owned(),
                    "10000-b00".to_owned(),
                    "10000-c00".to_owned(),
                    "10000-d00".to_owned(),
                ],
            }],
        }
    );
    assert_eq!(
        chain.doc_ids(),
        vec!["10000-a00", "10000-b00", "10000-c00", "10000-d00"]
    );
    assert_eq!(chain.current().unwrap().test_id, "test-shared");
    assert_eq!(
        chain.same_version_docs().get(&0).unwrap(),
        &vec![
            "10000-a00".to_owned(),
            "10000-b00".to_owned(),
            "10000-c00".to_owned(),
            "10000-d00".to_owned(),
        ]
    );

    // Changed test splits into two consecutive same-test_id groups.
    let changed = raw_test(&db, "10000-d00", "test-b-new");
    let changed_chain = build_version_chain(&db, &changed, "10000-d00").unwrap();
    assert_eq!(
        changed_chain,
        VersionChain {
            entries: vec![
                VersionChainEntry {
                    doc_id: "10000-a00".to_owned(),
                    test_id: "test-b-old".to_owned(),
                    rank: 4,
                    is_current: false,
                },
                VersionChainEntry {
                    doc_id: "10000-b00".to_owned(),
                    test_id: "test-b-old".to_owned(),
                    rank: 4,
                    is_current: false,
                },
                VersionChainEntry {
                    doc_id: "10000-c00".to_owned(),
                    test_id: "test-b-new".to_owned(),
                    rank: 4,
                    is_current: false,
                },
                VersionChainEntry {
                    doc_id: "10000-d00".to_owned(),
                    test_id: "test-b-new".to_owned(),
                    rank: CURRENT_TEST_RANK,
                    is_current: true,
                },
            ],
            groups: vec![
                VersionChainGroup {
                    group: 0,
                    test_id: "test-b-old".to_owned(),
                    doc_ids: vec!["10000-a00".to_owned(), "10000-b00".to_owned()],
                },
                VersionChainGroup {
                    group: 1,
                    test_id: "test-b-new".to_owned(),
                    doc_ids: vec!["10000-c00".to_owned(), "10000-d00".to_owned()],
                },
            ],
        }
    );

    // Rendering from an earlier edition still forces that edition's test id.
    let changed_c = raw_test(&db, "10000-c00", "test-b-new");
    let from_c = build_version_chain(&db, &changed_c, "10000-c00").unwrap();
    assert_eq!(
        from_c.doc_ids(),
        vec!["10000-a00", "10000-b00", "10000-c00", "10000-d00"]
    );
    let current = from_c.current().unwrap();
    assert_eq!(current.doc_id, "10000-c00");
    assert_eq!(current.test_id, "test-b-new");
    assert_eq!(current.rank, CURRENT_TEST_RANK);

    // Added test with no matches in any other edition still includes current.
    let added = raw_test(&db, "10000-d00", "test-added");
    let added_chain = build_version_chain(&db, &added, "10000-d00").unwrap();
    assert_eq!(
        added_chain,
        VersionChain {
            entries: vec![VersionChainEntry {
                doc_id: "10000-d00".to_owned(),
                test_id: "test-added".to_owned(),
                rank: CURRENT_TEST_RANK,
                is_current: true,
            }],
            groups: vec![VersionChainGroup {
                group: 0,
                test_id: "test-added".to_owned(),
                doc_ids: vec!["10000-d00".to_owned()],
            }],
        }
    );

    // Family identity rows include every edition once and exclude other families.
    let family = family_tests_for_doc_number(&db, "10000").unwrap();
    assert!(family
        .iter()
        .all(|candidate| candidate.doc_id.starts_with("10000-")));
    assert_eq!(
        family
            .iter()
            .filter(|candidate| candidate.test_id == "test-shared")
            .map(|candidate| candidate.doc_id.as_str())
            .collect::<Vec<_>>(),
        vec!["10000-a00", "10000-b00", "10000-c00", "10000-d00"]
    );
    assert!(family
        .iter()
        .all(|candidate| candidate.test_id != "other-shared"));
}

#[test]
fn version_chain_forces_current_doc_and_handles_single_or_missing_family() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = {
        let fx = Fixture::new(&path);
        fx.doc_release("10000-a00", "10000", "NF", 17);
        fx.doc_release("10000-b00", "10000", "NF", 18);
        fx.test("a-cand", "10000-a00", "1.1", "Alpha", "TC_A");
        // Same name appears twice in the current edition with different ids.
        fx.test("b-candidate", "10000-b00", "9.9", "Omega", "TC_A");
        fx.test("b-current", "10000-b00", "2.2", "Zeta", "TC_A");

        // Single-edition family.
        fx.doc_release("30000-a00", "30000", "Solo", 17);
        fx.test("solo", "30000-a00", "1.1", "Solo", "TC_SOLO");

        // Family documents with no tests in other editions.
        fx.doc_release("40000-a00", "40000", "Empty", 17);
        fx.doc_release("40000-b00", "40000", "Empty", 18);
        fx.test("lonely", "40000-b00", "1.1", "Lonely", "TC_LONELY");
        ScasDb::open(&path).unwrap()
    };

    // The current doc entry overrides any same-doc candidate match.
    let current = raw_test(&db, "10000-b00", "b-current");
    let chain = build_version_chain(&db, &current, "10000-b00").unwrap();
    assert_eq!(
        chain.entries,
        vec![
            VersionChainEntry {
                doc_id: "10000-a00".to_owned(),
                test_id: "a-cand".to_owned(),
                rank: 4,
                is_current: false,
            },
            VersionChainEntry {
                doc_id: "10000-b00".to_owned(),
                test_id: "b-current".to_owned(),
                rank: CURRENT_TEST_RANK,
                is_current: true,
            },
        ]
    );
    assert_eq!(chain.groups.len(), 2);
    // Candidate for the same doc_id ("b-candidate") never wins.
    assert!(chain
        .entries
        .iter()
        .all(|entry| entry.test_id != "b-candidate"));

    // A document that is the only edition in its family still has one entry.
    let solo = raw_test(&db, "30000-a00", "solo");
    let solo_chain = build_version_chain(&db, &solo, "30000-a00").unwrap();
    assert_eq!(
        solo_chain,
        VersionChain {
            entries: vec![VersionChainEntry {
                doc_id: "30000-a00".to_owned(),
                test_id: "solo".to_owned(),
                rank: CURRENT_TEST_RANK,
                is_current: true,
            }],
            groups: vec![VersionChainGroup {
                group: 0,
                test_id: "solo".to_owned(),
                doc_ids: vec!["30000-a00".to_owned()],
            }],
        }
    );

    // Other docs in the family have no tests to match, but current is included.
    let lonely = raw_test(&db, "40000-b00", "lonely");
    let lonely_chain = build_version_chain(&db, &lonely, "40000-b00").unwrap();
    assert_eq!(lonely_chain.doc_ids(), vec!["40000-b00"]);
    assert_eq!(lonely_chain.entries[0].rank, CURRENT_TEST_RANK);
    assert!(lonely_chain.entries[0].is_current);

    // A missing document still yields a current-only chain for the supplied id.
    let synthetic = test_identity(Some("TC_A"), Some("1.1"), Some("Alpha"));
    let missing_chain = build_version_chain(&db, &synthetic, "missing-a00").unwrap();
    assert_eq!(missing_chain.doc_ids(), vec!["missing-a00"]);
    assert_eq!(missing_chain.entries[0].test_id, "");
    assert_eq!(missing_chain.entries[0].rank, CURRENT_TEST_RANK);
    assert!(missing_chain.entries[0].is_current);
}

#[test]
fn version_chain_candidate_tie_first_wins_and_section_fallback_ranks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = {
        let fx = Fixture::new(&path);
        fx.doc_release("50000-a00", "50000", "NF", 17);
        fx.doc_release("50000-b00", "50000", "NF", 18);
        fx.doc_release("50000-c00", "50000", "NF", 19);
        fx.doc_release("50000-d00", "50000", "NF", 20);

        // Current test has no name; matching falls back to title/section.
        fx.test("b-current", "50000-b00", "9.9", " Shared ", "");
        fx.set_test_field_opt("b-current", "test_name", None);

        // Two rank-2 tie candidates in the same doc; first by section_nr wins.
        fx.test("a-first", "50000-a00", "1.1", "Shared", "Cand_A");
        fx.test("a-second", "50000-a00", "1.2", "Shared", "Cand_B");
        // Lower-rank candidate in the same doc must not replace the tie winner.
        fx.test("a-lower", "50000-a00", "9.9", "Different", "Cand_C");
        // Rank 3: title equal and raw section_nr equal.
        fx.test("c-rank3", "50000-c00", "9.9", "Shared", "Cand_D");
        // No matching name/title/section in this doc -> excluded entirely.
        fx.test("d-unmatched", "50000-d00", "8.8", "Different", "Other_Name");
        ScasDb::open(&path).unwrap()
    };

    let current = raw_test(&db, "50000-b00", "b-current");
    let family = family_tests_for_doc_number(&db, "50000").unwrap();
    let chain = build_version_chain_from_family(&current, &family, "50000-b00");
    assert_eq!(
        chain.entries,
        vec![
            VersionChainEntry {
                doc_id: "50000-a00".to_owned(),
                test_id: "a-first".to_owned(),
                rank: 2,
                is_current: false,
            },
            VersionChainEntry {
                doc_id: "50000-b00".to_owned(),
                test_id: "b-current".to_owned(),
                rank: CURRENT_TEST_RANK,
                is_current: true,
            },
            VersionChainEntry {
                doc_id: "50000-c00".to_owned(),
                test_id: "c-rank3".to_owned(),
                rank: 3,
                is_current: false,
            },
        ]
    );
    assert_eq!(chain.doc_ids(), vec!["50000-a00", "50000-b00", "50000-c00"]);
    // Each matched test id is a different group, numbered sequentially.
    assert_eq!(
        chain
            .groups
            .iter()
            .map(|group| (
                group.group,
                group.test_id.as_str(),
                group.doc_ids.as_slice()
            ))
            .collect::<Vec<_>>(),
        vec![
            (0, "a-first", ["50000-a00".to_owned()].as_slice()),
            (1, "b-current", ["50000-b00".to_owned()].as_slice()),
            (2, "c-rank3", ["50000-c00".to_owned()].as_slice()),
        ]
    );
    assert!(chain
        .entries
        .iter()
        .all(|entry| entry.test_id != "a-second"));
    assert!(chain.entries.iter().all(|entry| entry.test_id != "a-lower"));
    assert!(chain
        .entries
        .iter()
        .all(|entry| entry.test_id != "d-unmatched"));

    // Rank 1 fallback alone also enters the chain.
    let rank1_current = test_identity(None, Some("9.9"), Some("Other"));
    let rank1_family = vec![glue_scas::FamilyTest {
        doc_id: "x-doc".to_owned(),
        test_id: "x-test".to_owned(),
        section_nr: Some("9.9".to_owned()),
        section_title: Some("Unrelated".to_owned()),
        test_name: None,
    }];
    let rank1 = build_version_chain_from_family(&rank1_current, &rank1_family, "mix-doc");
    assert_eq!(
        rank1.entries,
        vec![
            VersionChainEntry {
                doc_id: "mix-doc".to_owned(),
                test_id: String::new(),
                rank: CURRENT_TEST_RANK,
                is_current: true,
            },
            VersionChainEntry {
                doc_id: "x-doc".to_owned(),
                test_id: "x-test".to_owned(),
                rank: 1,
                is_current: false,
            },
        ]
    );

    // Both sides having present but different names blocks section/title ties.
    let named_current = test_identity(Some("TC_CURRENT"), Some("9.9"), Some("Shared"));
    let named_family = vec![
        glue_scas::FamilyTest {
            doc_id: "x-blocked".to_owned(),
            test_id: "x-blocked-test".to_owned(),
            section_nr: Some("9.9".to_owned()),
            section_title: Some("Shared".to_owned()),
            test_name: Some("TC_OTHER".to_owned()),
        },
        glue_scas::FamilyTest {
            doc_id: "x-same".to_owned(),
            test_id: "x-same-test".to_owned(),
            section_nr: Some("1.1".to_owned()),
            section_title: Some("Different".to_owned()),
            test_name: Some("TC_CURRENT".to_owned()),
        },
    ];
    let blocked = build_version_chain_from_family(&named_current, &named_family, "named-doc");
    assert_eq!(blocked.doc_ids(), vec!["named-doc", "x-same"]);
    assert!(blocked
        .entries
        .iter()
        .all(|entry| entry.test_id != "x-blocked-test"));
}

#[test]
fn version_chain_group_numbering_for_three_consecutive_runs() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = {
        let fx = Fixture::new(&path);
        for doc_id in [
            "60000-a00",
            "60000-b00",
            "60000-c00",
            "60000-d00",
            "60000-e00",
        ] {
            fx.doc_release(doc_id, "60000", "NF", 17);
        }
        fx.test("t1", "60000-a00", "1.1", "One", "TC_X");
        fx.link("60000-b00", "t1");
        fx.test("t2", "60000-c00", "1.1", "One", "TC_X");
        fx.link("60000-d00", "t2");
        fx.test("t3", "60000-e00", "1.1", "One", "TC_X");
        ScasDb::open(&path).unwrap()
    };

    let current = raw_test(&db, "60000-e00", "t3");
    let chain = build_version_chain(&db, &current, "60000-e00").unwrap();
    assert_eq!(
        chain.doc_ids(),
        vec![
            "60000-a00",
            "60000-b00",
            "60000-c00",
            "60000-d00",
            "60000-e00"
        ]
    );
    let shape: Vec<(usize, &str, Vec<&str>)> = chain
        .groups
        .iter()
        .map(|group| {
            (
                group.group,
                group.test_id.as_str(),
                group.doc_ids.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            (0, "t1", vec!["60000-a00", "60000-b00"]),
            (1, "t2", vec!["60000-c00", "60000-d00"]),
            (2, "t3", vec!["60000-e00"]),
        ]
    );
    assert_eq!(
        chain
            .same_version_docs()
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

fn build_edition_fixture(path: &std::path::Path) -> ScasDb {
    let fx = Fixture::new(path);
    fx.doc(
        "33511-a00",
        Some("33511"),
        Some("NF Alpha"),
        Some(17),
        Some(1),
        Some(2),
    );
    fx.doc(
        "33511-b00",
        Some("33511"),
        Some("NF Alpha"),
        Some(18),
        Some(0),
        Some(1),
    );
    fx.doc(
        "33511-c00",
        Some("33511"),
        Some("NF Alpha"),
        Some(19),
        Some(3),
        Some(4),
    );
    fx.doc(
        "33600-a00",
        Some("33600"),
        Some("NF Beta"),
        Some(17),
        Some(0),
        Some(0),
    );
    fx.doc(
        "null-doc",
        None,
        Some("NF Null"),
        Some(17),
        Some(0),
        Some(0),
    );

    // Shared test linked to two editions so the version chain groups them.
    fx.test(
        "test-shared",
        "33511-a00",
        "1.2",
        "Section 1.2",
        "TC_SHARED",
    );
    fx.link("33511-b00", "test-shared");

    // Second test in b00 sorts before the shared test by section_nr.
    fx.test(
        "test-second",
        "33511-b00",
        "1.1",
        "Section 1.1",
        "TC_SECOND",
    );

    fx.test("test-other", "33600-a00", "1.1", "Section 1.1", "TC_SHARED");

    fx.set_test_field("test-shared", "threat_refs", "TR 33.926 and 33.117");
    fx.set_test_field("test-shared", "req_name", "Req *name*");
    fx.set_test_field("test-shared", "req_ref", "TS 33.501");
    fx.set_test_field("test-shared", "req_desc", "Desc with **bold**");
    fx.set_test_field(
        "test-shared",
        "purpose",
        "Purpose line\n\n- step 33.116\n- two",
    );
    fx.set_test_field("test-shared", "pre_conditions", "Pre with `code`");
    fx.set_test_field("test-shared", "exec_steps", "Run 33.118");
    fx.set_test_field("test-shared", "exp_results", "Expected **result**");
    fx.set_test_field("test-shared", "evidence_form", "Log file 33.119");

    drop(fx);
    ScasDb::open(path).unwrap()
}

#[test]
fn load_edition_orders_tests_renders_fields_and_keeps_raw_values() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = build_edition_fixture(&path);

    let detail = load_edition(&db, "33511-b00").unwrap().expect("edition");
    assert_eq!(detail.doc_id(), "33511-b00");
    assert_eq!(detail.doc_number(), "33511");
    assert_eq!(detail.display_number(), "33.511");
    assert_eq!(detail.nf_name(), "NF Alpha");
    assert_eq!(detail.version(), "18.0.1");
    assert_eq!(detail.test_count(), 2);
    assert_eq!(
        detail
            .family
            .iter()
            .map(|doc| doc.doc_id())
            .collect::<Vec<_>>(),
        vec!["33511-a00", "33511-b00", "33511-c00"]
    );
    // Default base URL is `/`.
    assert_eq!(
        detail.specs_search_link,
        Some("/?search_input=33511".to_owned())
    );

    assert_eq!(
        detail
            .tests
            .iter()
            .map(|test| (
                test.test_id.as_str(),
                test.section_nr(),
                test.section_title(),
                test.test_name()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("test-second", "1.1", "Section 1.1", "TC_SECOND"),
            ("test-shared", "1.2", "Section 1.2", "TC_SHARED"),
        ]
    );

    let shared = detail
        .tests
        .iter()
        .find(|test| test.test_id == "test-shared")
        .unwrap();
    assert_eq!(shared.raw.test_id.as_deref(), Some("test-shared"));
    // Raw values keep DB column naming and original Markdown text.
    assert_eq!(shared.raw.section_nr.as_deref(), Some("1.2"));
    assert_eq!(
        shared.raw.threat_refs.as_deref(),
        Some("TR 33.926 and 33.117")
    );
    assert_eq!(
        shared.raw.purpose.as_deref(),
        Some("Purpose line\n\n- step 33.116\n- two")
    );
    assert_eq!(shared.raw.evidence_form.as_deref(), Some("Log file 33.119"));
    assert_eq!(shared.rendered.get("evidence_form"), None);
    let default_evidence = format!("<p>Log file {}</p>", link("33.119", "/"));
    assert_eq!(
        shared.rendered.get("evidence_for"),
        Some(default_evidence.as_str())
    );
    // Default base links spec references to `/?search_input=...`.
    assert!(shared.rendered.purpose.contains("<ul>"));
    assert!(shared
        .rendered
        .purpose
        .contains("href='/?search_input=33116'"));
    assert!(!shared.rendered.threat_refs.contains("<em>"));
    assert!(shared
        .rendered
        .threat_refs
        .contains("href='/?search_input=33926'"));
    assert_eq!(shared.rendered.req_name, "<p>Req <em>name</em></p>");

    // Shared test version chain includes both editions in one group.
    assert_eq!(
        shared.version_chain,
        VersionChain {
            entries: vec![
                VersionChainEntry {
                    doc_id: "33511-a00".to_owned(),
                    test_id: "test-shared".to_owned(),
                    rank: 4,
                    is_current: false,
                },
                VersionChainEntry {
                    doc_id: "33511-b00".to_owned(),
                    test_id: "test-shared".to_owned(),
                    rank: CURRENT_TEST_RANK,
                    is_current: true,
                },
            ],
            groups: vec![VersionChainGroup {
                group: 0,
                test_id: "test-shared".to_owned(),
                doc_ids: vec!["33511-a00".to_owned(), "33511-b00".to_owned()],
            }],
        }
    );
    assert_eq!(shared.same_version_docs().get(&0).unwrap().len(), 2);

    let second = detail
        .tests
        .iter()
        .find(|test| test.test_id == "test-second")
        .unwrap();
    assert_eq!(second.version_chain.doc_ids(), vec!["33511-b00"]);
    assert_eq!(second.version_chain.entries[0].rank, CURRENT_TEST_RANK);
    assert!(second.version_chain.entries[0].is_current);
    assert_eq!(second.rendered.evidence_for, "<p>Evidence</p>");
}

#[test]
fn load_edition_custom_specs_base_propagates_to_fields_and_family_link() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = build_edition_fixture(&path);

    let detail = load_edition_with_specs_base(&db, "33511-b00", BUTLER)
        .unwrap()
        .expect("edition");
    assert_eq!(
        detail.specs_search_link,
        Some("http://butler.example?search_input=33511".to_owned())
    );
    let shared = detail
        .tests
        .iter()
        .find(|test| test.test_id == "test-shared")
        .unwrap();
    assert_eq!(
        shared.rendered.threat_refs,
        format!(
            "<p>TR {} and {}</p>",
            link("33.926", BUTLER),
            link("33.117", BUTLER)
        )
    );
    assert_eq!(shared.rendered.req_name, "<p>Req <em>name</em></p>");
    assert_eq!(
        shared.rendered.req_ref,
        format!("<p>TS {}</p>", link("33.501", BUTLER))
    );
    assert_eq!(
        shared.rendered.req_desc,
        "<p>Desc with <strong>bold</strong></p>"
    );
    assert_eq!(
        shared.rendered.purpose,
        format!(
            "<p>Purpose line</p>\n<ul>\n<li>step {}</li>\n<li>two</li>\n</ul>",
            link("33.116", BUTLER)
        )
    );
    assert_eq!(
        shared.rendered.pre_conditions,
        "<p>Pre with <code>code</code></p>"
    );
    assert_eq!(
        shared.rendered.exec_steps,
        format!("<p>Run {}</p>", link("33.118", BUTLER))
    );
    assert_eq!(
        shared.rendered.exp_results,
        "<p>Expected <strong>result</strong></p>"
    );
    assert_eq!(
        shared.rendered.evidence_for,
        format!("<p>Log file {}</p>", link("33.119", BUTLER))
    );
    // Raw model fields are never overwritten with rendered HTML.
    assert_eq!(shared.raw.req_name.as_deref(), Some("Req *name*"));
    assert_eq!(shared.raw.evidence_form.as_deref(), Some("Log file 33.119"));
    assert_eq!(
        shared.rendered.get("evidence_for"),
        Some(shared.rendered.evidence_for.as_str())
    );

    // Empty base disables both doc-reference links and the PDFs link.
    let plain = load_edition_with_specs_base(&db, "33511-b00", "")
        .unwrap()
        .expect("edition");
    assert_eq!(plain.specs_search_link, None);
    let plain_shared = plain
        .tests
        .iter()
        .find(|test| test.test_id == "test-shared")
        .unwrap();
    assert_eq!(
        plain_shared.rendered.threat_refs,
        "<p>TR 33.926 and 33.117</p>"
    );
    assert_eq!(
        plain_shared.rendered.purpose,
        "<p>Purpose line</p>\n<ul>\n<li>step 33.116</li>\n<li>two</li>\n</ul>"
    );

    assert_eq!(
        load_edition_for_doc_with_specs_base(&db, "33511", "33511-b00", BUTLER)
            .unwrap()
            .unwrap(),
        detail
    );
}

#[test]
fn load_edition_missing_docs_doc_number_validation_and_empty_tests() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = build_edition_fixture(&path);

    // Missing doc ids return None.
    assert_eq!(load_edition(&db, "does-not-exist").unwrap(), None);
    assert_eq!(
        load_edition_for_doc(&db, "33511", "does-not-exist").unwrap(),
        None
    );
    assert_eq!(db.edition("does-not-exist").unwrap(), None);

    // Validation helper mirrors legacy exact raw doc_number compare.
    let validated = load_edition_for_doc(&db, "33511", "33511-b00")
        .unwrap()
        .expect("matching doc_number");
    assert_eq!(validated, load_edition(&db, "33511-b00").unwrap().unwrap());
    assert_eq!(
        load_edition_for_doc(&db, "33600", "33511-b00").unwrap(),
        None
    );
    assert_eq!(
        load_edition_for_doc(&db, "33.511", "33511-b00").unwrap(),
        None
    );
    assert_eq!(
        load_edition_for_doc(&db, "33511", "33600-a00").unwrap(),
        None
    );
    // NULL doc_number can never equal a route doc_number string.
    assert_eq!(
        load_edition_for_doc(&db, "33511", "null-doc").unwrap(),
        None
    );
    assert_eq!(load_edition_for_doc(&db, "", "null-doc").unwrap(), None);

    // Empty-tests edition still loads with family info and Specs link.
    let empty = load_edition(&db, "33511-c00")
        .unwrap()
        .expect("empty tests edition");
    assert_eq!(empty.test_count(), 0);
    assert!(empty.tests.is_empty());
    assert_eq!(empty.version(), "19.3.4");
    assert_eq!(
        empty
            .family
            .iter()
            .map(|doc| doc.doc_id())
            .collect::<Vec<_>>(),
        vec!["33511-a00", "33511-b00", "33511-c00"]
    );
    assert_eq!(
        empty.specs_search_link,
        Some("/?search_input=33511".to_owned())
    );
    assert_eq!(
        db.edition_for_doc("33511", "33511-c00").unwrap().unwrap(),
        empty
    );

    // Edition with NULL doc_number only has itself in the family.
    let null_doc = load_edition(&db, "null-doc").unwrap().expect("null doc");
    assert_eq!(null_doc.family.len(), 1);
    assert_eq!(null_doc.family[0].doc_id(), "null-doc");
    assert!(null_doc.tests.is_empty());
}

#[test]
fn edition_detail_and_rendered_test_serialization_is_deterministic() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scas.db");
    let db = build_edition_fixture(&path);
    let detail: EditionDetail = load_edition_with_specs_base(&db, "33511-b00", BUTLER)
        .unwrap()
        .unwrap();

    let json = serde_json::to_string(&detail).unwrap();
    assert_eq!(json, serde_json::to_string(&detail).unwrap());
    let decoded: EditionDetail = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, detail);

    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let shared = value["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|test| test["test_id"] == "test-shared")
        .unwrap();
    let raw_keys: Vec<&str> = shared["raw"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert!(raw_keys.contains(&"evidence_form"));
    assert!(!raw_keys.contains(&"evidence_for"));
    let rendered = shared["rendered"].as_object().unwrap();
    assert!(rendered.contains_key("evidence_for"));
    assert!(!rendered.contains_key("evidence_form"));
    assert_eq!(rendered.len(), 9);

    let _: &[RenderedTest] = &detail.tests;
    let _: &RenderedFields = &shared_fields(&detail);
}

fn shared_fields(detail: &EditionDetail) -> RenderedFields {
    detail
        .tests
        .iter()
        .find(|test| test.test_id == "test-shared")
        .unwrap()
        .rendered
        .clone()
}
