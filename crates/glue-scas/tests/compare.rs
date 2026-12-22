#[path = "support/compare_fixture.rs"]
mod fixture;

use fixture::Fixture;
use glue_scas::compare::{
    compare_docs, compare_docs_with_specs_base, compare_editions, diff_html, get_diff, get_opcodes,
    pair_tests, sequence_opcodes, CompareOptions, CompareResult, CompareSummary, DiffTag,
    PairStatus, MISSING_TEST_WARNING,
};
use glue_scas::{Doc, EditionDetail, RenderedFields, RenderedTest, ScasDb, ScasTest, VersionChain};
use serde_json::Value;
use tempfile::tempdir;

fn raw_test(test_id: &str, section_nr: &str, section_title: &str, test_name: &str) -> ScasTest {
    ScasTest {
        test_id: Some(test_id.to_owned()),
        section_nr: Some(section_nr.to_owned()),
        section_title: Some(section_title.to_owned()),
        threat_refs: Some("TR 33.926".to_owned()),
        test_name: Some(test_name.to_owned()),
        req_name: Some("Requirement".to_owned()),
        req_ref: Some("TS 33.501".to_owned()),
        req_desc: Some("Requirement description".to_owned()),
        purpose: Some("Purpose".to_owned()),
        pre_conditions: Some("Pre-condition".to_owned()),
        exec_steps: Some("Execution step".to_owned()),
        exp_results: Some("Expected result".to_owned()),
        evidence_form: Some("Evidence".to_owned()),
    }
}

fn identity_test(
    test_id: &str,
    test_name: Option<&str>,
    section_nr: Option<&str>,
    section_title: Option<&str>,
) -> ScasTest {
    ScasTest {
        test_id: Some(test_id.to_owned()),
        test_name: test_name.map(str::to_owned),
        section_nr: section_nr.map(str::to_owned),
        section_title: section_title.map(str::to_owned),
        ..ScasTest::default()
    }
}

fn rendered_test(raw: ScasTest) -> RenderedTest {
    let test_id = raw.test_id().to_owned();
    let rendered = RenderedFields::from_raw(&raw, "");
    RenderedTest {
        test_id,
        raw,
        rendered,
        version_chain: VersionChain::default(),
    }
}

fn edition(doc_id: &str, release: i64, tests: Vec<ScasTest>) -> EditionDetail {
    EditionDetail {
        doc: Doc {
            doc_id: Some(doc_id.to_owned()),
            doc_number: Some("10000".to_owned()),
            nf_name: Some("TestNF".to_owned()),
            release: Some(release),
            mid_v: Some(0),
            min_v: Some(0),
        },
        family: Vec::new(),
        specs_search_link: None,
        tests: tests.into_iter().map(rendered_test).collect(),
    }
}

fn setup_fixture(with_ais: bool) -> (tempfile::TempDir, ScasDb) {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        if with_ais {
            builder.add_ais_schema();
        }
        builder.doc_release("d1", "10000", "TestNF", 17);
        builder.doc_release("d2", "10000", "TestNF", 18);

        // Unchanged pair: same test row linked to both editions.
        builder.test("shared-1", "d1", Some("1.1"), Some("Alpha"), Some("TC_A"));
        builder.link("d2", "shared-1");

        // Removed pair (low section number to check final sorting).
        builder.test("rem-1", "d1", Some("0.5"), Some("Removed"), Some("TC_REM"));
        builder.set_test_field("rem-1", "purpose", Some("Gone"));

        // Changed pair matched by test name.
        builder.test(
            "chg-old",
            "d1",
            Some("2.1"),
            Some("Beta"),
            Some("TC_CHANGE"),
        );
        builder.set_test_field("chg-old", "purpose", Some("Old purpose"));
        builder.test(
            "chg-new",
            "d2",
            Some("2.1"),
            Some("Beta"),
            Some("TC_CHANGE"),
        );
        builder.set_test_field("chg-new", "purpose", Some("New purpose"));

        // Added pair.
        builder.test("add-1", "d2", Some("3.1"), Some("Added"), Some("TC_ADD"));

        if with_ais {
            builder.add_ais_doc("2.1.1", "sha-test", "2026-01-01 00:00:00");
            builder.add_ais_refinement(
                "2.1.1", "sha-test", "R_shared", "10000", "1.1", None, "", "", "TC_A",
            );
            builder.add_ais_refinement(
                "2.1.1",
                "sha-test",
                "R_changed",
                "10000",
                "2.1",
                None,
                "",
                "",
                "TC_CHANGE",
            );
            builder.add_ais_refinement(
                "2.1.1", "sha-test", "R_added", "10000", "3.1", None, "", "", "TC_ADD",
            );
        }
    }
    let db = ScasDb::open(&path).expect("open read-only database");
    (dir, db)
}

#[test]
fn diff_equal_insert_delete_replace_exact_html() {
    assert_eq!(get_diff("a\nb", "a\nb", 0), ("a\nb".to_owned(), 0));
    assert_eq!(get_diff("", "", 7), (String::new(), 7));

    assert_eq!(
        get_diff("a", "a\nb", 0),
        (
            "a\n<div id='change_0' class='diff-ins'><ins>\nb\n</ins></div>".to_owned(),
            1
        )
    );
    assert_eq!(
        get_diff("a", "a\nb\nc", 4),
        (
            "a\n<div id='change_4' class='diff-ins'><ins>\nb\nc\n</ins></div>".to_owned(),
            5
        )
    );
    assert_eq!(
        get_diff("a\nb", "a", 0),
        (
            "a\n<div id='change_0' class='diff-del'><del>\nb\n</del></div>".to_owned(),
            1
        )
    );
    assert_eq!(
        get_diff("a\nb\nc", "a", 2),
        (
            "a\n<div id='change_2' class='diff-del'><del>\nb\nc\n</del></div>".to_owned(),
            3
        )
    );
    assert_eq!(
        get_diff("a\nold", "a\nnew", 0),
        (
            "a\n<div id='change_0' class='diff'>\nnew\n</div>".to_owned(),
            1
        )
    );
    assert_eq!(
        get_diff("a\nold1\nold2", "a\nnew1\nnew2", 5),
        (
            "a\n<div id='change_5' class='diff'>\nnew1\nnew2\n</div>".to_owned(),
            6
        )
    );
    assert_eq!(
        get_diff("a\nb", "a\nx", 3),
        (
            "a\n<div id='change_3' class='diff'>\nx\n</div>".to_owned(),
            4
        )
    );

    // diff_html is the same legacy operation.
    let (html, next) = diff_html("left", "right", 9);
    assert_eq!(html, "<div id='change_9' class='diff'>\nright\n</div>");
    assert_eq!(next, 10);
}

#[test]
fn diff_multiline_empty_no_trailing_newline_and_multiple_anchors() {
    // Multiple hunks consume one change id each across the whole string.
    assert_eq!(
        get_diff("a\nb\nc\nd", "a\nx\nc\ny", 5),
        (
            "a\n<div id='change_5' class='diff'>\nx\n</div>\nc\n\
             <div id='change_6' class='diff'>\ny\n</div>"
                .to_owned(),
            7
        )
    );

    // Empty sides are one empty line under literal "\n" splitting, like Python
    // re.split; "" -> "x" is therefore a replacement.
    assert_eq!(
        get_diff("", "x", 0),
        ("<div id='change_0' class='diff'>\nx\n</div>".to_owned(), 1)
    );
    assert_eq!(
        get_diff("x", "", 0),
        ("<div id='change_0' class='diff'>\n\n</div>".to_owned(), 1)
    );
    assert_eq!(
        get_diff("", "x\ny", 0),
        (
            "<div id='change_0' class='diff'>\nx\ny\n</div>".to_owned(),
            1
        )
    );

    // Trailing newline differences are an extra empty line.
    assert_eq!(
        get_diff("a\nb", "a\nb\n", 0),
        (
            "a\nb\n<div id='change_0' class='diff-ins'><ins>\n\n</ins></div>".to_owned(),
            1
        )
    );
    assert_eq!(
        get_diff("a\nb\n", "a\nb", 0),
        (
            "a\nb\n<div id='change_0' class='diff-del'><del>\n\n</del></div>".to_owned(),
            1
        )
    );
}

#[test]
fn diff_opcodes_match_sequence_matcher_shapes() {
    let ops = sequence_opcodes(
        &["q", "a", "b", "x", "c", "d"],
        &["a", "b", "y", "c", "d", "f"],
    );
    assert_eq!(
        ops.iter()
            .map(|op| { (op.tag, op.a_start, op.a_end, op.b_start, op.b_end) })
            .collect::<Vec<_>>(),
        vec![
            (DiffTag::Delete, 0, 1, 0, 0),
            (DiffTag::Equal, 1, 3, 0, 2),
            (DiffTag::Replace, 3, 4, 2, 3),
            (DiffTag::Equal, 4, 6, 3, 5),
            (DiffTag::Insert, 6, 6, 5, 6),
        ]
    );
    assert_eq!(DiffTag::Replace.as_str(), "replace");

    // get_opcodes splits strings on literal newlines, not characters.
    let line_ops = get_opcodes("q\nab\nxcd", "ab\nycd");
    assert_eq!(
        line_ops.iter().map(|op| op.tag).collect::<Vec<_>>(),
        vec![DiffTag::Delete, DiffTag::Equal, DiffTag::Replace]
    );

    let left = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
    let right = vec!["a".to_owned(), "x".to_owned(), "c".to_owned()];
    let ops = sequence_opcodes(&left, &right);
    assert_eq!(
        ops.iter().map(|op| op.tag).collect::<Vec<_>>(),
        vec![DiffTag::Equal, DiffTag::Replace, DiffTag::Equal]
    );

    let ops = sequence_opcodes(&["a", "b"], &["b", "a"]);
    assert_eq!(
        ops.iter()
            .map(|op| (op.tag, op.a_start, op.a_end, op.b_start, op.b_end))
            .collect::<Vec<_>>(),
        vec![
            (DiffTag::Insert, 0, 0, 0, 1),
            (DiffTag::Equal, 0, 1, 1, 2),
            (DiffTag::Delete, 1, 2, 2, 2),
        ]
    );

    // Python SequenceMatcher's default autojunk removes right-side elements
    // that occur more than len(b)//100 + 1 times once len(b) >= 200.
    let left = vec!["A", "P", "A", "P"];
    let mut right = vec!["P"; 199];
    right.push("A");
    let ops = sequence_opcodes(&left, &right);
    assert_eq!(
        ops.iter()
            .map(|op| (op.tag, op.a_start, op.a_end, op.b_start, op.b_end))
            .collect::<Vec<_>>(),
        vec![
            (DiffTag::Insert, 0, 0, 0, 199),
            (DiffTag::Equal, 0, 1, 199, 200),
            (DiffTag::Delete, 1, 4, 200, 200),
        ]
    );
}

#[test]
fn pair_tests_greedy_rank_ties_and_unmatched_order() {
    let left = [
        identity_test("L1", None, Some("1.1"), Some("Shared")),
        identity_test("L2", Some("Solo"), Some("9.9"), Some("Other")),
    ];
    let right = [
        identity_test("R1", None, Some("1.1"), Some("Different")),
        identity_test("R2", None, Some("1.2"), Some("Shared")),
        identity_test("R3", None, Some("3.3"), Some("Unrelated")),
        identity_test("R4", Some("SOLO"), Some("4.4"), Some("Ignored")),
    ];
    let pairs = pair_tests(&left, &right);
    let ids: Vec<(Option<&str>, Option<&str>)> = pairs
        .iter()
        .map(|(l, r)| {
            (
                l.as_ref().map(ScasTest::test_id),
                r.as_ref().map(ScasTest::test_id),
            )
        })
        .collect();
    // L1 prefers rank 2 (R2) over rank 1 (R1); L2 matches R4 by name;
    // unmatched right tests keep their input order after all left tests.
    assert_eq!(
        ids,
        vec![
            (Some("L1"), Some("R2")),
            (Some("L2"), Some("R4")),
            (None, Some("R1")),
            (None, Some("R3")),
        ]
    );

    // Equal rank tie keeps the first unmatched right test in input order.
    let left_tie = [identity_test("L", Some("Same"), Some("1.1"), Some("T"))];
    let right_tie = [
        identity_test("First", Some("same"), None, None),
        identity_test("Second", Some("SAME"), None, None),
    ];
    let pairs = pair_tests(&left_tie, &right_tie);
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0.as_ref().map(ScasTest::test_id), Some("L"));
    assert_eq!(pairs[0].1.as_ref().map(ScasTest::test_id), Some("First"));
    assert_eq!(pairs[1].1.as_ref().map(ScasTest::test_id), Some("Second"));

    // Both sides have different names: no match, removed + added.
    let left_name = [identity_test("L", Some("A"), Some("1.1"), Some("Title"))];
    let right_name = [identity_test("R", Some("B"), Some("1.1"), Some("Title"))];
    let pairs = pair_tests(&left_name, &right_name);
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0.as_ref().map(ScasTest::test_id), Some("L"));
    assert!(pairs[0].1.is_none());
    assert!(pairs[1].0.is_none());
    assert_eq!(pairs[1].1.as_ref().map(ScasTest::test_id), Some("R"));
}

#[test]
fn compare_editions_statuses_summary_sorting_anchors_and_wrappers() {
    let mut removed = raw_test("rem-1", "0.5", "Removed", "TC_REM");
    removed.purpose = Some("Gone".to_owned());
    let shared = raw_test("shared-1", "1.1", "Alpha", "TC_A");
    let mut changed_old = raw_test("chg-old", "2.1", "Beta", "TC_CHANGE");
    changed_old.purpose = Some("Old purpose".to_owned());

    let shared_right = raw_test("shared-1", "1.1", "Alpha", "TC_A");
    let mut changed_new = raw_test("chg-new", "2.1", "Beta", "TC_CHANGE");
    changed_new.purpose = Some("New purpose".to_owned());
    let added = raw_test("add-1", "3.1", "Added", "TC_ADD");

    let left = edition("d1", 17, vec![removed, shared, changed_old]);
    let right = edition("d2", 18, vec![shared_right, changed_new, added]);

    let result = compare_editions(&left, &right, CompareOptions::default());
    assert_eq!(
        result.summary,
        CompareSummary {
            changed: 1,
            added: 1,
            removed: 1,
            unchanged: 1,
        }
    );
    assert_eq!(result.summary.total(), 4);
    assert_eq!(result.diff_count, 3);
    assert_eq!(result.pairs.len(), 4);

    let statuses: Vec<PairStatus> = result.pairs.iter().map(|pair| pair.status).collect();
    assert_eq!(
        statuses,
        vec![
            PairStatus::Removed,
            PairStatus::Unchanged,
            PairStatus::Changed,
            PairStatus::Added,
        ]
    );
    assert_eq!(
        result
            .pairs
            .iter()
            .map(|pair| pair.right.section_nr.as_str())
            .collect::<Vec<_>>(),
        vec!["0.5", "1.1", "2.1", "3.1"]
    );
    assert_eq!(
        result
            .changed_pairs
            .iter()
            .map(|pair| pair.status)
            .collect::<Vec<_>>(),
        vec![PairStatus::Removed, PairStatus::Changed, PairStatus::Added]
    );

    // Anchors stay in legacy processing order (left test order, then unmatched
    // right tests), independent of the final right-section sort.
    assert_eq!(result.anchors.len(), 3);
    assert_eq!(
        result
            .anchors
            .iter()
            .map(|anchor| (anchor.index, anchor.id.as_str(), anchor.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (0, "change_0", "0.5 Removed: only in 17.0.0"),
            (1, "change_1", "2.1 Beta: Test purpose"),
            (2, "change_2", "3.1 Added: only in 18.0.0"),
        ]
    );

    let removed_pair = &result.pairs[0];
    assert_eq!(removed_pair.status, PairStatus::Removed);
    assert!(removed_pair.changed_fields.is_empty());
    assert_eq!(removed_pair.left.test_id, "rem-1");
    assert_eq!(
        removed_pair.left.section_title,
        "<div id='change_0' class='diff-del'>Removed</div>"
    );
    assert_eq!(removed_pair.left.original.section_title, "Removed");
    assert_eq!(
        removed_pair.left.raw.section_title.as_deref(),
        Some("Removed")
    );
    assert_eq!(removed_pair.left.section_nr_display, "0.5");
    assert_eq!(
        removed_pair.left.field("section_title"),
        Some("<div id='change_0' class='diff-del'>Removed</div>")
    );
    assert_eq!(
        removed_pair.left.original_field("section_title"),
        Some("Removed")
    );
    assert!(removed_pair.right.is_synthetic());
    assert_eq!(removed_pair.right.test_id, "");
    assert_eq!(removed_pair.right.section_nr, "0.5");
    assert_eq!(removed_pair.right.section_nr_display, "");
    assert_eq!(removed_pair.right.display_section_nr(), "0.5");
    assert_eq!(removed_pair.right.section_title, MISSING_TEST_WARNING);
    assert!(removed_pair.right.section_title.contains(
        "BEWARE: This could be caused by a parsing error. Please check original document!"
    ));
    assert_eq!(removed_pair.representative().test_name, "TC_REM");

    let unchanged_pair = &result.pairs[1];
    assert_eq!(unchanged_pair.status, PairStatus::Unchanged);
    assert_eq!(unchanged_pair.left.test_id, "shared-1");
    assert_eq!(unchanged_pair.right.test_id, "shared-1");
    assert!(unchanged_pair.changed_fields.is_empty());
    assert_eq!(unchanged_pair.left.section_title, "Alpha");
    assert_eq!(unchanged_pair.right.section_title, "Alpha");
    assert_eq!(unchanged_pair.left.purpose, "<p>Purpose</p>");
    assert_eq!(unchanged_pair.right.purpose, "<p>Purpose</p>");

    let changed_pair = &result.pairs[2];
    assert_eq!(changed_pair.status, PairStatus::Changed);
    assert_eq!(changed_pair.changed_fields, vec!["Test purpose"]);
    assert_eq!(changed_pair.left.test_id, "chg-old");
    assert_eq!(changed_pair.right.test_id, "chg-new");
    assert_eq!(changed_pair.left.purpose, "<p>Old purpose</p>");
    assert_eq!(
        changed_pair.right.purpose,
        "<div id='change_1' class='diff'>\n<p>New purpose</p>\n</div>"
    );
    assert_eq!(changed_pair.right.original.purpose, "<p>New purpose</p>");
    assert_eq!(
        changed_pair.right.raw.purpose.as_deref(),
        Some("New purpose")
    );
    assert_eq!(
        changed_pair.right.field("purpose"),
        Some("<div id='change_1' class='diff'>\n<p>New purpose</p>\n</div>")
    );
    assert_eq!(
        changed_pair.right.original_field("purpose"),
        Some("<p>New purpose</p>")
    );
    assert_eq!(changed_pair.right.section_nr, "2.1");
    assert_eq!(changed_pair.right.section_nr_display, "2.1");
    assert_eq!(changed_pair.right.section_title, "Beta");
    assert_eq!(changed_pair.representative().test_name, "TC_CHANGE");

    let added_pair = &result.pairs[3];
    assert_eq!(added_pair.status, PairStatus::Added);
    assert!(added_pair.changed_fields.is_empty());
    assert!(added_pair.left.is_synthetic());
    assert_eq!(added_pair.left.test_id, "");
    assert_eq!(added_pair.left.section_nr, "3.1");
    assert_eq!(added_pair.left.section_nr_display, "");
    assert_eq!(added_pair.left.display_section_nr(), "3.1");
    assert_eq!(added_pair.left.section_title, MISSING_TEST_WARNING);
    assert_eq!(
        added_pair.right.section_title,
        "<div id='change_2' class='diff-ins'>Added</div>"
    );
    assert_eq!(added_pair.right.original.section_title, "Added");
    assert_eq!(added_pair.right.section_nr_display, "3.1");
    assert_eq!(added_pair.representative().test_name, "TC_ADD");
}

#[test]
fn compare_editions_changed_fields_labels_and_all_field_diffs() {
    let mut left_raw = raw_test("left", "1.1", "Old Title", "TC");
    left_raw.purpose = Some("Old purpose".to_owned());
    left_raw.exp_results = Some("Old result".to_owned());
    left_raw.evidence_form = Some("Old evidence".to_owned());
    let mut right_raw = raw_test("right", "1.2", "New Title", "TC");
    right_raw.req_ref = Some("TS 33.502".to_owned());
    right_raw.purpose = Some("New purpose".to_owned());
    right_raw.exp_results = Some("New result".to_owned());
    right_raw.evidence_form = Some("New evidence".to_owned());

    let left = edition("d1", 17, vec![left_raw]);
    let right = edition("d2", 18, vec![right_raw]);
    let result = compare_editions(&left, &right, CompareOptions::default());
    let pair = &result.pairs[0];
    assert_eq!(pair.status, PairStatus::Changed);
    assert_eq!(
        pair.changed_fields,
        vec![
            "Section number",
            "Section title",
            "Requirement reference",
            "Test purpose",
            "Expected results",
            "Evidence format",
        ]
    );
    assert_eq!(
        result
            .anchors
            .iter()
            .map(|anchor| (anchor.index, anchor.id.as_str(), anchor.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (0, "change_0", "1.1 Old Title: Section number"),
            (1, "change_1", "1.1 Old Title: Section title"),
            (2, "change_2", "1.1 Old Title: Requirement reference"),
            (3, "change_3", "1.1 Old Title: Test purpose"),
            (4, "change_4", "1.1 Old Title: Expected results"),
            (5, "change_5", "1.1 Old Title: Evidence format"),
        ]
    );
    assert_eq!(result.diff_count, 6);

    // section_nr diff writes section_nr_display, raw section_nr stays the new
    // side's raw value.
    assert_eq!(pair.right.section_nr, "1.2");
    assert_eq!(
        pair.right.section_nr_display,
        "<div id='change_0' class='diff'>\n1.2\n</div>"
    );
    assert_eq!(
        pair.right.section_title,
        "<div id='change_1' class='diff'>\nNew Title\n</div>"
    );
    assert_eq!(pair.right.original.section_title, "New Title");
    assert_eq!(pair.left.section_title, "Old Title");
    assert_eq!(
        pair.right.req_ref,
        "<div id='change_2' class='diff'>\n<p>TS 33.502</p>\n</div>"
    );
    assert_eq!(pair.right.original.req_ref, "<p>TS 33.502</p>");
    assert_eq!(
        pair.right.purpose,
        "<div id='change_3' class='diff'>\n<p>New purpose</p>\n</div>"
    );
    assert_eq!(
        pair.right.exp_results,
        "<div id='change_4' class='diff'>\n<p>New result</p>\n</div>"
    );
    assert_eq!(
        pair.right.evidence_for,
        "<div id='change_5' class='diff'>\n<p>New evidence</p>\n</div>"
    );
}

#[test]
fn compare_editions_multiple_hunks_in_one_field_create_multiple_anchors() {
    let mut left_raw = raw_test("left", "1.1", "T", "TC");
    left_raw.purpose = Some("A\n\nB\n\nC".to_owned());
    let mut right_raw = raw_test("right", "1.1", "T", "TC");
    right_raw.purpose = Some("X\n\nB\n\nY".to_owned());

    let left = edition("d1", 17, vec![left_raw]);
    let right = edition("d2", 18, vec![right_raw]);
    let result = compare_editions(&left, &right, CompareOptions::default());
    let pair = &result.pairs[0];
    assert_eq!(pair.changed_fields, vec!["Test purpose"]);
    assert_eq!(result.diff_count, 2);
    assert_eq!(result.anchors.len(), 2);
    assert_eq!(result.anchors[0].index, 0);
    assert_eq!(result.anchors[0].id, "change_0");
    assert_eq!(result.anchors[0].label, "1.1 T: Test purpose");
    assert_eq!(result.anchors[1].index, 1);
    assert_eq!(result.anchors[1].id, "change_1");
    assert_eq!(result.anchors[1].label, "1.1 T: Test purpose");
    assert_eq!(
        pair.right.purpose,
        "<div id='change_0' class='diff'>\n<p>X</p>\n</div>\n<p>B</p>\n\
         <div id='change_1' class='diff'>\n<p>Y</p>\n</div>"
    );
    assert_eq!(pair.right.original.purpose, "<p>X</p>\n<p>B</p>\n<p>Y</p>");
}

#[test]
fn compare_editions_different_test_id_with_identical_rendered_values_is_changed() {
    let left = edition(
        "d1",
        17,
        vec![raw_test("old-id", "1.1", "Same Title", "TC_SAME")],
    );
    let right = edition(
        "d2",
        18,
        vec![raw_test("new-id", "1.1", "Same Title", "TC_SAME")],
    );
    let result = compare_editions(&left, &right, CompareOptions::default());
    assert_eq!(
        result.summary,
        CompareSummary {
            changed: 1,
            added: 0,
            removed: 0,
            unchanged: 0,
        }
    );
    let pair = &result.pairs[0];
    assert_eq!(pair.status, PairStatus::Changed);
    assert!(pair.changed_fields.is_empty());
    assert!(result.anchors.is_empty());
    assert_eq!(result.diff_count, 0);
    assert_eq!(pair.right.section_nr_display, "1.1");
    assert_eq!(pair.right.original, pair.left.original);
    assert_eq!(pair.right.purpose, pair.left.purpose);
}

#[test]
fn compare_editions_visibility_flags_without_ais() {
    let mut left_old = raw_test("l-old", "1.1", "Alpha", "TC_A");
    left_old.purpose = Some("Old".to_owned());
    let left = edition("d1", 17, vec![left_old]);
    let mut right_new = raw_test("r-new", "1.1", "Alpha", "TC_A");
    right_new.purpose = Some("New".to_owned());
    let right = edition("d2", 18, vec![right_new]);

    let default = compare_editions(&left, &right, CompareOptions::default());
    assert_eq!(default.pairs.len(), 1);
    assert_eq!(default.changed_pairs.len(), 1);
    assert_eq!(default.visible_pairs.len(), 1);
    assert_eq!(default.summary.changed, 1);

    let only_changed = compare_editions(
        &left,
        &right,
        CompareOptions {
            only_changed: true,
            ais_only: false,
        },
    );
    assert_eq!(only_changed.visible_pairs.len(), 1);

    let ais_only = compare_editions(
        &left,
        &right,
        CompareOptions {
            only_changed: false,
            ais_only: true,
        },
    );
    assert_eq!(ais_only.visible_pairs.len(), 0);
    assert_eq!(ais_only.pairs.len(), 1);
    assert_eq!(ais_only.changed_pairs.len(), 1);
    assert_eq!(ais_only.summary.changed, 1);

    let both = compare_editions(
        &left,
        &right,
        CompareOptions {
            only_changed: true,
            ais_only: true,
        },
    );
    assert_eq!(both.visible_pairs.len(), 0);
    assert_eq!(both.changed_pairs.len(), 1);
    assert_eq!(both.summary.changed, 1);
}

#[test]
fn compare_docs_valid_pair_details_summary_anchors_and_no_ais() {
    let (_dir, db) = setup_fixture(false);
    let result: CompareResult = compare_docs(&db, "10000", "d1", "d2", CompareOptions::default())
        .expect("compare query")
        .expect("both editions exist");

    assert_eq!(result.left_document().doc_id(), "d1");
    assert_eq!(result.right_document().doc_id(), "d2");
    assert_eq!(result.left_doc.version(), "17.0.0");
    assert_eq!(result.right_doc.version(), "18.0.0");
    assert_eq!(result.left_doc.tests.len(), 3);
    assert_eq!(result.right_doc.tests.len(), 3);
    assert_eq!(result.options, CompareOptions::default());
    assert_eq!(
        result.summary,
        CompareSummary {
            changed: 1,
            added: 1,
            removed: 1,
            unchanged: 1,
        }
    );
    assert_eq!(result.pairs.len(), 4);
    assert_eq!(result.changed_pairs.len(), 3);
    assert_eq!(result.visible_pairs.len(), 4);
    assert_eq!(result.diff_count, 3);
    assert_eq!(
        result
            .pairs
            .iter()
            .map(|pair| pair.status)
            .collect::<Vec<_>>(),
        vec![
            PairStatus::Removed,
            PairStatus::Unchanged,
            PairStatus::Changed,
            PairStatus::Added,
        ]
    );
    assert_eq!(
        result
            .pairs
            .iter()
            .map(|pair| pair.right.section_nr.as_str())
            .collect::<Vec<_>>(),
        vec!["0.5", "1.1", "2.1", "3.1"]
    );
    assert_eq!(
        result
            .anchors
            .iter()
            .map(|anchor| (anchor.index, anchor.id.as_str(), anchor.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (0, "change_0", "0.5 Removed: only in 17.0.0"),
            (1, "change_1", "2.1 Beta: Test purpose"),
            (2, "change_2", "3.1 Added: only in 18.0.0"),
        ]
    );

    let removed = &result.pairs[0];
    assert_eq!(removed.left.test_id, "rem-1");
    assert_eq!(
        removed.left.section_title,
        "<div id='change_0' class='diff-del'>Removed</div>"
    );
    assert_eq!(removed.left.original.section_title, "Removed");
    assert!(removed.right.is_synthetic());
    assert_eq!(removed.right.section_nr, "0.5");
    assert_eq!(removed.right.section_nr_display, "");
    assert_eq!(removed.right.section_title, MISSING_TEST_WARNING);

    let unchanged = &result.pairs[1];
    assert_eq!(unchanged.status, PairStatus::Unchanged);
    assert_eq!(unchanged.left.test_id, "shared-1");
    assert_eq!(unchanged.right.test_id, "shared-1");
    assert!(unchanged.changed_fields.is_empty());

    let changed = &result.pairs[2];
    assert_eq!(changed.status, PairStatus::Changed);
    assert_eq!(changed.changed_fields, vec!["Test purpose"]);
    assert_eq!(
        changed.right.purpose,
        "<div id='change_1' class='diff'>\n<p>New purpose</p>\n</div>"
    );
    assert_eq!(changed.right.original.purpose, "<p>New purpose</p>");
    assert_eq!(changed.right.section_nr_display, "2.1");
    assert_eq!(changed.right.raw.purpose.as_deref(), Some("New purpose"));

    let added = &result.pairs[3];
    assert_eq!(added.status, PairStatus::Added);
    assert!(added.left.is_synthetic());
    assert_eq!(added.left.section_nr, "3.1");
    assert_eq!(added.left.section_title, MISSING_TEST_WARNING);
    assert_eq!(
        added.right.section_title,
        "<div id='change_2' class='diff-ins'>Added</div>"
    );
    assert_eq!(added.right.original.section_title, "Added");
    assert_eq!(added.representative().test_id, "add-1");

    // No AIS tables: attachments are empty and ais_only hides everything, but
    // summary/changed_pairs remain unaffected.
    assert!(result
        .pairs
        .iter()
        .all(|pair| pair.left.ais_refinements.is_empty() && pair.right.ais_refinements.is_empty()));
    let only_changed = compare_docs(
        &db,
        "10000",
        "d1",
        "d2",
        CompareOptions {
            only_changed: true,
            ais_only: false,
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(only_changed.visible_pairs.len(), 3);
    assert_eq!(only_changed.changed_pairs.len(), 3);
    assert_eq!(only_changed.pairs.len(), 4);
    assert_eq!(only_changed.summary, result.summary);
    assert_eq!(only_changed.anchors, result.anchors);
    assert!(only_changed
        .visible_pairs
        .iter()
        .all(|pair| pair.status != PairStatus::Unchanged));

    let ais_only = compare_docs(
        &db,
        "10000",
        "d1",
        "d2",
        CompareOptions {
            only_changed: false,
            ais_only: true,
        },
    )
    .unwrap()
    .unwrap();
    assert!(ais_only.visible_pairs.is_empty());
    assert_eq!(ais_only.pairs.len(), 4);
    assert_eq!(ais_only.changed_pairs.len(), 3);
    assert_eq!(ais_only.summary, result.summary);

    let both = compare_docs(
        &db,
        "10000",
        "d1",
        "d2",
        CompareOptions {
            only_changed: true,
            ais_only: true,
        },
    )
    .unwrap()
    .unwrap();
    assert!(both.visible_pairs.is_empty());
    assert_eq!(both.pairs.len(), 4);
    assert_eq!(both.changed_pairs.len(), 3);
    assert_eq!(both.summary, result.summary);
}

#[test]
fn compare_docs_section_number_diff_writes_display_and_changed_labels() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc_release("d1", "10000", "TestNF", 17);
        builder.doc_release("d2", "10000", "TestNF", 18);
        builder.test("l1", "d1", Some("1.1"), Some("Title"), Some("TC_ONE"));
        builder.test("r1", "d2", Some("1.2"), Some("Title"), Some("TC_ONE"));
        builder.test("l2", "d1", Some("2.1"), Some("Old Title"), Some("TC_TWO"));
        builder.test("r2", "d2", Some("2.1"), Some("New Title"), Some("TC_TWO"));
    }
    let db = ScasDb::open(&path).expect("open read-only database");
    let result = compare_docs(&db, "10000", "d1", "d2", CompareOptions::default())
        .expect("compare query")
        .expect("both editions exist");

    assert_eq!(
        result.summary,
        CompareSummary {
            changed: 2,
            added: 0,
            removed: 0,
            unchanged: 0,
        }
    );
    let first = &result.pairs[0];
    assert_eq!(first.status, PairStatus::Changed);
    assert_eq!(first.changed_fields, vec!["Section number"]);
    assert_eq!(first.left.section_nr, "1.1");
    assert_eq!(first.right.section_nr, "1.2");
    assert_eq!(
        first.right.section_nr_display,
        "<div id='change_0' class='diff'>\n1.2\n</div>"
    );
    assert_eq!(first.right.original.section_nr, "1.2");
    assert_eq!(first.right.section_title, "Title");

    let second = &result.pairs[1];
    assert_eq!(second.changed_fields, vec!["Section title"]);
    assert_eq!(second.left.section_nr, "2.1");
    assert_eq!(second.right.section_nr, "2.1");
    assert_eq!(
        second.right.section_title,
        "<div id='change_1' class='diff'>\nNew Title\n</div>"
    );
    assert_eq!(second.right.original.section_title, "New Title");
    assert_eq!(
        result
            .anchors
            .iter()
            .map(|anchor| (anchor.index, anchor.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (0, "1.1 Title: Section number"),
            (1, "2.1 Old Title: Section title"),
        ]
    );
}

#[test]
fn compare_docs_visibility_table_with_ais_attachments() {
    let (_dir, db) = setup_fixture(true);
    let forward_default = compare_docs(&db, "10000", "d1", "d2", CompareOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(forward_default.pairs.len(), 4);
    assert_eq!(forward_default.changed_pairs.len(), 3);
    assert_eq!(
        forward_default.summary,
        CompareSummary {
            changed: 1,
            added: 1,
            removed: 1,
            unchanged: 1,
        }
    );

    // Attachments are available per side.
    let removed = &forward_default.pairs[0];
    assert_eq!(removed.status, PairStatus::Removed);
    assert!(removed.left.ais_refinements.is_empty());
    assert!(removed.right.ais_refinements.is_empty());
    assert!(!removed.has_ais());

    let unchanged = &forward_default.pairs[1];
    assert_eq!(unchanged.status, PairStatus::Unchanged);
    assert_eq!(unchanged.left.ais_refinements[0].refinement_id, "R_shared");
    assert_eq!(unchanged.right.ais_refinements[0].refinement_id, "R_shared");
    assert!(unchanged.has_ais());

    let changed = &forward_default.pairs[2];
    assert_eq!(changed.status, PairStatus::Changed);
    assert_eq!(changed.left.ais_refinements[0].refinement_id, "R_changed");
    assert_eq!(changed.right.ais_refinements[0].refinement_id, "R_changed");

    let added = &forward_default.pairs[3];
    assert_eq!(added.status, PairStatus::Added);
    assert!(added.left.ais_refinements.is_empty());
    assert_eq!(added.right.ais_refinements[0].refinement_id, "R_added");
    assert!(added.has_ais());

    // Default: all four pairs, including unchanged.
    assert_eq!(forward_default.visible_pairs.len(), 4);
    assert_eq!(
        forward_default
            .visible_pairs
            .iter()
            .map(|pair| pair.status)
            .collect::<Vec<_>>(),
        vec![
            PairStatus::Removed,
            PairStatus::Unchanged,
            PairStatus::Changed,
            PairStatus::Added,
        ]
    );

    // only_changed: changed pairs only.
    let forward_only_changed = compare_docs(
        &db,
        "10000",
        "d1",
        "d2",
        CompareOptions {
            only_changed: true,
            ais_only: false,
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        forward_only_changed
            .visible_pairs
            .iter()
            .map(|pair| pair.status)
            .collect::<Vec<_>>(),
        vec![PairStatus::Removed, PairStatus::Changed, PairStatus::Added]
    );
    assert_eq!(
        forward_only_changed.changed_pairs,
        forward_default.changed_pairs
    );
    assert_eq!(forward_only_changed.summary, forward_default.summary);

    // ais_only: filters the visible set by attached refinements. Unchanged
    // pairs with AIS stay visible; the removed pair has no AIS so is hidden.
    let forward_ais = compare_docs(
        &db,
        "10000",
        "d1",
        "d2",
        CompareOptions {
            only_changed: false,
            ais_only: true,
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        forward_ais
            .visible_pairs
            .iter()
            .map(|pair| pair.status)
            .collect::<Vec<_>>(),
        vec![
            PairStatus::Unchanged,
            PairStatus::Changed,
            PairStatus::Added
        ]
    );
    assert_eq!(forward_ais.pairs.len(), 4);
    assert_eq!(forward_ais.changed_pairs, forward_default.changed_pairs);
    assert_eq!(forward_ais.summary, forward_default.summary);

    // both: changed + AIS predicate.
    let forward_both = compare_docs(
        &db,
        "10000",
        "d1",
        "d2",
        CompareOptions {
            only_changed: true,
            ais_only: true,
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        forward_both
            .visible_pairs
            .iter()
            .map(|pair| pair.status)
            .collect::<Vec<_>>(),
        vec![PairStatus::Changed, PairStatus::Added]
    );
    assert_eq!(forward_both.pairs.len(), 4);
    assert_eq!(forward_both.changed_pairs, forward_default.changed_pairs);
    assert_eq!(forward_both.summary, forward_default.summary);

    // Reversed comparison checks removed-left attachment availability: add-1
    // becomes a removed pair whose left side has AIS and synthetic right side
    // is empty.
    let reversed = compare_docs(
        &db,
        "10000",
        "d2",
        "d1",
        CompareOptions {
            only_changed: false,
            ais_only: true,
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        reversed
            .visible_pairs
            .iter()
            .map(|pair| pair.status)
            .collect::<Vec<_>>(),
        vec![
            PairStatus::Unchanged,
            PairStatus::Changed,
            PairStatus::Removed
        ]
    );
    let reversed_removed = &reversed.visible_pairs[2];
    assert_eq!(reversed_removed.status, PairStatus::Removed);
    assert_eq!(reversed_removed.left.test_id, "add-1");
    assert_eq!(
        reversed_removed.left.ais_refinements[0].refinement_id,
        "R_added"
    );
    assert!(reversed_removed.right.is_synthetic());
    assert!(reversed_removed.right.ais_refinements.is_empty());
    assert!(reversed_removed.has_ais());
}

#[test]
fn compare_docs_same_document_is_all_unchanged() {
    let (_dir, db) = setup_fixture(false);
    let result = compare_docs(&db, "10000", "d2", "d2", CompareOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(result.left_document().doc_id(), "d2");
    assert_eq!(result.right_document().doc_id(), "d2");
    assert_eq!(result.pairs.len(), 3);
    assert!(result
        .pairs
        .iter()
        .all(|pair| pair.status == PairStatus::Unchanged));
    assert!(result.changed_pairs.is_empty());
    assert!(result.anchors.is_empty());
    assert_eq!(result.diff_count, 0);
    assert_eq!(
        result.summary,
        CompareSummary {
            changed: 0,
            added: 0,
            removed: 0,
            unchanged: 3,
        }
    );
    assert_eq!(result.visible_pairs.len(), 3);

    let only_changed = compare_docs(
        &db,
        "10000",
        "d2",
        "d2",
        CompareOptions {
            only_changed: true,
            ais_only: false,
        },
    )
    .unwrap()
    .unwrap();
    assert!(only_changed.visible_pairs.is_empty());
    assert_eq!(only_changed.summary.unchanged, 3);
}

#[test]
fn compare_docs_returns_none_for_missing_or_mismatched_documents() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc_release("d1", "10000", "TestNF", 17);
        builder.doc_release("d2", "10000", "TestNF", 18);
        builder.doc_release("other", "20000", "OtherNF", 17);
        builder.doc("null-doc", None, Some("TestNF"), Some(17), Some(0), Some(0));
    }
    let db = ScasDb::open(&path).expect("open read-only database");

    assert!(
        compare_docs(&db, "10000", "d1", "missing", CompareOptions::default())
            .unwrap()
            .is_none()
    );
    assert!(
        compare_docs(&db, "10000", "missing", "d2", CompareOptions::default())
            .unwrap()
            .is_none()
    );
    assert!(
        compare_docs(&db, "99999", "d1", "d2", CompareOptions::default())
            .unwrap()
            .is_none()
    );
    assert!(
        compare_docs(&db, "20000", "d1", "other", CompareOptions::default())
            .unwrap()
            .is_none()
    );
    assert!(
        compare_docs(&db, "10000", "d1", "other", CompareOptions::default())
            .unwrap()
            .is_none()
    );
    assert!(
        compare_docs(&db, "10000", "d1", "null-doc", CompareOptions::default())
            .unwrap()
            .is_none()
    );
    assert!(
        compare_docs(&db, "", "d1", "null-doc", CompareOptions::default())
            .unwrap()
            .is_none()
    );
}

#[test]
fn compare_docs_handles_null_fields_and_markdown_rendering() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc_release("d1", "10000", "TestNF", 17);
        builder.doc_release("d2", "10000", "TestNF", 18);
        builder.test("null-left", "d1", None, None, Some("TC_NULL"));
        builder.set_test_field("null-left", "purpose", None);
        builder.set_test_field("null-left", "req_ref", None);
        builder.set_test_field("null-left", "evidence_form", None);
        builder.test(
            "null-right",
            "d2",
            Some("1.1"),
            Some("Title"),
            Some("TC_NULL"),
        );
        builder.set_test_field("null-right", "purpose", Some("Purpose new"));
        builder.set_test_field("null-right", "req_ref", Some("TS 33.501"));
        builder.set_test_field("null-right", "evidence_form", Some("Evidence new"));
    }
    let db = ScasDb::open(&path).expect("open read-only database");
    let result =
        compare_docs_with_specs_base(&db, "10000", "d1", "d2", CompareOptions::default(), "")
            .unwrap()
            .unwrap();
    assert_eq!(result.summary.changed, 1);
    let pair = &result.pairs[0];
    assert_eq!(pair.status, PairStatus::Changed);
    assert_eq!(pair.left.section_nr, "");
    assert_eq!(pair.left.section_title, "");
    assert_eq!(
        pair.changed_fields,
        vec![
            "Section number",
            "Section title",
            "Requirement reference",
            "Test purpose",
            "Evidence format",
        ]
    );
    assert_eq!(pair.left.purpose, "");
    assert_eq!(pair.left.evidence_for, "");
    assert_eq!(pair.left.req_ref, "");
    assert_eq!(
        pair.right.section_nr_display,
        "<div id='change_0' class='diff'>\n1.1\n</div>"
    );
    assert_eq!(
        pair.right.section_title,
        "<div id='change_1' class='diff'>\nTitle\n</div>"
    );
    assert_eq!(pair.right.original.req_ref, "<p>TS 33.501</p>");
    assert_eq!(pair.right.original.purpose, "<p>Purpose new</p>");
    assert_eq!(pair.right.original.evidence_for, "<p>Evidence new</p>");
    assert_eq!(result.diff_count, 5);
    // Legacy label formatting with empty left section number/title.
    assert_eq!(result.anchors[0].label, " : Section number");
}

#[test]
fn compare_docs_specs_base_links_in_rendered_fields() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc_release("d1", "10000", "TestNF", 17);
        builder.doc_release("d2", "10000", "TestNF", 18);
        builder.test("l", "d1", Some("1.1"), Some("Title"), Some("TC"));
        builder.set_test_field("l", "req_ref", Some("TS 33.501"));
        builder.test("r", "d2", Some("1.1"), Some("Title"), Some("TC"));
        builder.set_test_field("r", "req_ref", Some("TS 33.502"));
    }
    let db = ScasDb::open(&path).expect("open read-only database");

    let custom = compare_docs_with_specs_base(
        &db,
        "10000",
        "d1",
        "d2",
        CompareOptions::default(),
        "http://butler.example",
    )
    .unwrap()
    .unwrap();
    let pair = &custom.pairs[0];
    assert_eq!(pair.changed_fields, vec!["Requirement reference"]);
    assert!(pair
        .left
        .req_ref
        .contains("href='http://butler.example?search_input=33501'"));
    assert!(pair
        .right
        .original
        .req_ref
        .contains("href='http://butler.example?search_input=33502'"));
    assert_eq!(
        pair.right.req_ref,
        "<div id='change_0' class='diff'>\n<p>TS \
         <a target='_blank' rel='noopener noreferrer' \
         href='http://butler.example?search_input=33502'>33.502</a></p>\n</div>"
    );
    assert_eq!(custom.anchors[0].label, "1.1 Title: Requirement reference");

    let default = compare_docs(&db, "10000", "d1", "d2", CompareOptions::default())
        .unwrap()
        .unwrap();
    assert!(default.pairs[0]
        .left
        .req_ref
        .contains("href='/?search_input=33501'"));

    let disabled =
        compare_docs_with_specs_base(&db, "10000", "d1", "d2", CompareOptions::default(), "")
            .unwrap()
            .unwrap();
    assert!(!disabled.pairs[0].left.req_ref.contains("<a"));
    assert_eq!(disabled.pairs[0].left.req_ref, "<p>TS 33.501</p>");
    assert_eq!(disabled.pairs[0].right.original.req_ref, "<p>TS 33.502</p>");
}

#[test]
fn serialization_shapes_and_defaults() {
    let options = CompareOptions::default();
    assert!(!options.only_changed);
    assert!(!options.ais_only);
    let value = serde_json::to_value(options).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"only_changed": false, "ais_only": false})
    );
    let parsed: CompareOptions =
        serde_json::from_value(serde_json::json!({"only_changed": true})).unwrap();
    assert!(parsed.only_changed);
    assert!(!parsed.ais_only);

    for (status, expected) in [
        (PairStatus::Changed, "changed"),
        (PairStatus::Added, "added"),
        (PairStatus::Removed, "removed"),
        (PairStatus::Unchanged, "unchanged"),
    ] {
        assert_eq!(status.as_str(), expected);
        assert_eq!(status.to_string(), expected);
        assert_eq!(serde_json::to_value(status).unwrap(), expected);
    }
    for (tag, expected) in [
        (DiffTag::Equal, "equal"),
        (DiffTag::Insert, "insert"),
        (DiffTag::Delete, "delete"),
        (DiffTag::Replace, "replace"),
    ] {
        assert_eq!(tag.as_str(), expected);
        assert_eq!(serde_json::to_value(tag).unwrap(), expected);
    }

    let mut left_raw = raw_test("old-id", "1.1", "Title", "TC");
    left_raw.purpose = Some("Old".to_owned());
    let mut right_raw = raw_test("new-id", "1.1", "Title", "TC");
    right_raw.purpose = Some("New".to_owned());
    let left = edition("d1", 17, vec![left_raw]);
    let right = edition("d2", 18, vec![right_raw]);
    let result = compare_editions(&left, &right, CompareOptions::default());
    let json: Value = serde_json::to_value(&result).unwrap();
    assert_eq!(json["summary"]["changed"], 1);
    assert_eq!(json["summary"]["added"], 0);
    assert_eq!(json["summary"]["removed"], 0);
    assert_eq!(json["summary"]["unchanged"], 0);
    assert_eq!(json["options"]["only_changed"], false);
    assert_eq!(json["options"]["ais_only"], false);
    assert_eq!(json["pairs"][0]["status"], "changed");
    assert_eq!(
        json["changed_pairs"][0]["changed_fields"][0],
        "Test purpose"
    );
    assert_eq!(json["anchors"][0]["index"], 0);
    assert_eq!(json["anchors"][0]["id"], "change_0");
    assert_eq!(json["anchors"][0]["label"], "1.1 Title: Test purpose");
    assert_eq!(json["pairs"][0]["left"]["test_id"], "old-id");
    assert_eq!(json["pairs"][0]["right"]["test_id"], "new-id");
    assert_eq!(json["pairs"][0]["right"]["section_nr_display"], "1.1");
    assert_eq!(json["visible_pairs"].as_array().unwrap().len(), 1);
    assert_eq!(json["diff_count"], 1);
    assert_eq!(json["left_doc"]["doc"]["doc_id"], "d1");
    assert_eq!(json["right_doc"]["doc"]["doc_id"], "d2");
    assert_eq!(
        json["pairs"][0]["right"]["original"]["purpose"],
        "<p>New</p>"
    );
    assert!(json["pairs"][0]["right"]["raw"]["purpose"].is_string());
}
