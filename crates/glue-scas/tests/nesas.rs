//! Verzeichnisse loaders and NESAS report core tests (S3-08).

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

use glue_scas::model::ScasTest;
use glue_scas::nesas::{
    analyse_refinement, baseline_pill, build_report, build_report_full, changed_token_ranges,
    classify_span, compare_docs, field_label, find_spec_file, find_subseq, load_refinements,
    load_verzeichnisse, match_rank, md_escape, nfv_sec_number, norm, pair_tests,
    parse_verzeichnisse_pdf, pill, snippet, spec_doc_number, status_pill, tokens, verdict_pill,
    NewSource, OneShotDiff, ReportOptions, TokenRange, FIELD_LABELS, TEST_FIELDS, VERDICT_ORDER,
};
use rusqlite::{params, Connection};
use serde_json::Value;
use tempfile::tempdir;

#[path = "support/ir_fixtures.rs"]
#[allow(dead_code)]
mod ir_fixtures;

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

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir")
}

fn create_db(path: &Path, extra_schema: Option<&str>) -> Connection {
    let conn = Connection::open(path).expect("open db");
    conn.execute_batch(CORE_SCHEMA).expect("core schema");
    if let Some(schema) = extra_schema {
        conn.execute_batch(schema).expect("extra schema");
    }
    conn
}

fn add_doc(conn: &Connection, doc_id: &str, doc_number: &str, release: i64, mid: i64, mini: i64) {
    conn.execute(
        "INSERT INTO doc VALUES(?1,?2,?3,?4,?5,?6)",
        params![doc_id, doc_number, "FictionalNF", release, mid, mini],
    )
    .expect("insert doc");
}

fn add_test(
    conn: &Connection,
    test_id: &str,
    doc_id: &str,
    section_nr: &str,
    test_name: &str,
    purpose: &str,
) {
    conn.execute(
        "INSERT INTO test VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        params![
            test_id,
            section_nr,
            "Title",
            "",
            test_name,
            "Req",
            "TS 33.999",
            "desc",
            purpose,
            "None.",
            "Do it.",
            "Works.",
            "Shot."
        ],
    )
    .expect("insert test");
    conn.execute(
        "INSERT INTO test_to_doc VALUES(?1,?2)",
        params![doc_id, test_id],
    )
    .expect("insert test_to_doc");
}

fn lexists(path: &Path) -> bool {
    path.exists()
}

// --------------------------------------------------------------------------
// Verzeichnisse loaders
// --------------------------------------------------------------------------

#[test]
fn verzeichnisse_csv_ordered_and_first_wins() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("v.csv");
    fs::write(
        &path,
        "Spec,Version,Title\n\"TS   33.117 \",20.1.0,Fictional\n,,\nNFV-SEC 028,5.1.1,X\nTS 33.117,19.0.0,Duplicate\nTS 33.501,,Missing version\n",
    )
    .expect("write csv");
    let rows = load_verzeichnisse(&path).expect("load csv");
    assert_eq!(
        rows,
        vec![
            ("TS 33.117".to_string(), "20.1.0".to_string()),
            ("NFV-SEC 028".to_string(), "5.1.1".to_string()),
        ]
    );
}

#[test]
fn verzeichnisse_json_preserves_order_and_stringifies() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("v.json");
    fs::write(
        &path,
        r#"{"TS 33.501": "20.3.0", "TS 33.117": "20.1.0", "TS 23.501": 20, "NFV-SEC 028": null, "TS 33.501": "19.0.0"}"#,
    )
    .expect("write json");
    let rows = load_verzeichnisse(&path).expect("load json");
    assert_eq!(
        rows,
        vec![
            ("TS 33.501".to_string(), "20.3.0".to_string()),
            ("TS 33.117".to_string(), "20.1.0".to_string()),
            ("TS 23.501".to_string(), "20".to_string()),
            ("NFV-SEC 028".to_string(), "None".to_string()),
        ]
    );
}

#[test]
fn verzeichnisse_unsupported_and_malformed_inputs() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("v.xlsx");
    fs::write(&path, "ignored").expect("write");
    let error = load_verzeichnisse(&path).expect_err("unsupported suffix");
    assert_eq!(
        error.to_string(),
        format!(
            "unsupported Verzeichnisse format: {} (pdf/csv/json)",
            path.display()
        )
    );

    let json_path = dir.path().join("bad.json");
    fs::write(&json_path, "[1, 2, 3]").expect("write");
    assert!(load_verzeichnisse(&json_path).is_err());

    let csv_path = dir.path().join("empty.csv");
    fs::write(&csv_path, "").expect("write");
    assert!(load_verzeichnisse(&csv_path).expect("empty csv").is_empty());
}

#[test]
fn verzeichnisse_pdf_sample_fixture() {
    let path = fixtures_dir().join("verzeichnisse_sample.pdf");
    let rows = load_verzeichnisse(&path).expect("load sample pdf");
    assert_eq!(
        rows,
        vec![
            ("TS 33.117".to_string(), "20.1.0".to_string()),
            ("TS 33.501".to_string(), "20.3.0".to_string()),
            ("NFV-SEC 028".to_string(), "5.1.1".to_string()),
            ("TR 33.926".to_string(), "19.0.0".to_string()),
        ]
    );
}

fn escape_pdf_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            _ => out.push(ch),
        }
    }
    out
}

fn push_text(content: &mut String, size: f64, x: f64, baseline: f64, text: &str) {
    content.push_str(&format!(
        "BT /F1 {size} Tf 1 0 0 1 {x} {baseline} Tm ({}) Tj ET\n",
        escape_pdf_text(text)
    ));
}

#[test]
fn verzeichnisse_pdf_legacy_chapter_selection_and_versions() {
    let dir = tempdir().expect("tempdir");
    let mut content = String::new();
    // First chapter occurrence (TOC-like) is cut early by a 3.1.3 marker and
    // contains fewer TS/TR rows than the real chapter.
    push_text(
        &mut content,
        11.0,
        72.0,
        800.0,
        "3.1.2.5.5 Technische Spezifikationen",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        780.0,
        "TS 33.900 1.0.0 https://example.invalid/decoy",
    );
    push_text(&mut content, 11.0, 72.0, 760.0, "3.1.3 Verzeichnis");
    push_text(
        &mut content,
        11.0,
        72.0,
        740.0,
        "3.1.2.5.5 Technische Spezifikationen",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        720.0,
        "TS 33.117 01.09.2026 https://example.invalid/date 20.1.0 https://example.invalid/33117",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        700.0,
        "TS 33.501 20.3.0 https://example.invalid/33501",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        680.0,
        "TS 33.117 19.0.0 https://example.invalid/old",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        660.0,
        "NFV-SEC 028 5.1.1 https://example.invalid/028",
    );
    push_text(&mut content, 11.0, 72.0, 640.0, "TR 33.926 19.0.0");
    push_text(&mut content, 11.0, 72.0, 620.0, "3.1.3 Verzeichnis");
    push_text(
        &mut content,
        11.0,
        72.0,
        600.0,
        "TS 33.888 88.8.8 https://example.invalid/after",
    );
    let pdf_path = dir.path().join("verz.pdf");
    fs::write(&pdf_path, ir_fixtures::raw_pdf_bytes(&[content])).expect("write pdf");
    let rows = load_verzeichnisse(&pdf_path).expect("load synthetic pdf");
    assert_eq!(
        rows,
        vec![
            ("TS 33.117".to_string(), "20.1.0".to_string()),
            ("TS 33.501".to_string(), "20.3.0".to_string()),
            ("NFV-SEC 028".to_string(), "5.1.1".to_string()),
            ("TR 33.926".to_string(), "19.0.0".to_string()),
        ]
    );

    let mut missing = String::new();
    push_text(&mut missing, 11.0, 72.0, 760.0, "Some other chapter");
    let missing_path = dir.path().join("missing.pdf");
    fs::write(&missing_path, ir_fixtures::raw_pdf_bytes(&[missing])).expect("write missing pdf");
    let error = parse_verzeichnisse_pdf(&missing_path).expect_err("chapter missing");
    assert!(error
        .to_string()
        .starts_with("chapter 3.1.2.5.5 table not found in "));
}

#[test]
fn spec_key_helpers() {
    assert_eq!(spec_doc_number("TS 33.117").as_deref(), Some("33.117"));
    assert_eq!(spec_doc_number("TR 33.926").as_deref(), Some("33.926"));
    assert_eq!(spec_doc_number("NFV-SEC 028"), None);
    assert_eq!(nfv_sec_number("NFV-SEC 028").as_deref(), Some("028"));
    assert_eq!(nfv_sec_number("TS 33.117"), None);
}

// --------------------------------------------------------------------------
// Token helpers, pairing and compare_docs
// --------------------------------------------------------------------------

#[test]
fn norm_tokens_and_find_subseq() {
    assert_eq!(norm("  A<br>B **bold** \\*x\\* _u_ "), "A B bold *x* _u_");
    assert_eq!(tokens("a <br> b"), vec!["a".to_string(), "b".to_string()]);
    let haystack = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    let needle = vec!["b".to_string(), "c".to_string()];
    assert_eq!(find_subseq(&haystack, &needle), Some(1));
    assert_eq!(find_subseq(&haystack, &[] as &[String]), None);
    assert_eq!(
        find_subseq(&haystack, &["z".to_string()] as &[String]),
        None
    );
}

#[test]
fn snippet_window_ellipses_and_width() {
    let text = (0..40)
        .map(|index| format!("t{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(snippet("", 0, 100), "");
    let middle = snippet(&text, 20, 1000);
    assert!(middle.starts_with("… t8 t9"));
    assert!(middle.ends_with("t37 …"));
    let narrow = snippet("one two three four five", 2, 8);
    assert_eq!(narrow, "one two …");
    assert_eq!(snippet("alpha beta gamma", 1, 1000), "alpha beta gamma");
}

#[test]
fn changed_token_ranges_and_autojunk_disabled() {
    let old = vec![
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        "d".to_string(),
    ];
    let new = vec![
        "a".to_string(),
        "x".to_string(),
        "y".to_string(),
        "d".to_string(),
    ];
    let ranges = changed_token_ranges(&old, &new);
    assert_eq!(
        ranges,
        vec![TokenRange {
            old_start: 1,
            old_end: 3,
            new_start: 1,
            new_end: 3,
        }]
    );

    // More than 200 identical tokens: Python's default autojunk would purge
    // the popular token; the report uses autojunk=False so only the tail diffs.
    let mut popular_old: Vec<String> = vec!["x".to_string(); 220];
    popular_old.push("tail-old".to_string());
    let mut popular_new: Vec<String> = vec!["x".to_string(); 220];
    popular_new.push("tail-new".to_string());
    let ranges = changed_token_ranges(&popular_old, &popular_new);
    assert_eq!(
        ranges,
        vec![TokenRange {
            old_start: 220,
            old_end: 221,
            new_start: 220,
            new_end: 221,
        }]
    );
}

fn test_row(test_name: &str, section_nr: &str, section_title: &str, purpose: &str) -> ScasTest {
    ScasTest {
        test_id: None,
        section_nr: Some(section_nr.to_string()),
        section_title: Some(section_title.to_string()),
        test_name: Some(test_name.to_string()),
        purpose: Some(purpose.to_string()),
        ..ScasTest::default()
    }
}

#[test]
fn match_rank_and_pair_tests() {
    let a = test_row("TC A", "4.1", "Threat A", "p");
    let b = test_row("tca", "9.9", "Other", "p");
    assert_eq!(match_rank(&a, &b), Some(4));
    let c = test_row("TC C", "4.1", "Threat A", "p");
    assert_eq!(match_rank(&a, &c), None);
    let d = test_row("", "4.1", "threat a", "p");
    assert_eq!(match_rank(&c, &d), Some(3));
    let e = test_row("", "9.9", "threat a", "p");
    assert_eq!(match_rank(&c, &e), Some(2));
    let f = test_row("", "4.1", "different", "p");
    assert_eq!(match_rank(&c, &f), Some(1));
    let g = test_row("", "7.7", "different", "p");
    assert_eq!(match_rank(&c, &g), None);

    let old = vec![
        test_row("TC_A", "1.1", "A", "old-a"),
        test_row("TC_B", "1.2", "B", "old-b"),
    ];
    let new = vec![
        test_row("TC_A", "1.1", "A", "new-a"),
        test_row("TC_A", "1.1", "A2", "new-a2"),
        test_row("TC_C", "1.3", "C", "new-c"),
    ];
    let pairs = pair_tests(&old, &new);
    assert_eq!(pairs.len(), 4);
    assert_eq!(
        pairs[0].0.as_ref().and_then(|t| t.test_name.as_deref()),
        Some("TC_A")
    );
    assert_eq!(
        pairs[0].1.as_ref().and_then(|t| t.purpose.as_deref()),
        Some("new-a")
    );
    assert_eq!(
        pairs[1].0.as_ref().and_then(|t| t.test_name.as_deref()),
        Some("TC_B")
    );
    assert!(pairs[1].1.is_none());
    assert!(pairs[2].0.is_none());
    assert_eq!(
        pairs[2].1.as_ref().and_then(|t| t.test_name.as_deref()),
        Some("TC_A")
    );
    assert!(pairs[3].0.is_none());
    assert_eq!(
        pairs[3].1.as_ref().and_then(|t| t.test_name.as_deref()),
        Some("TC_C")
    );
}

#[test]
fn compare_docs_reports_counts_and_field_diffs() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let conn = create_db(&db_path, None);
    add_doc(&conn, "10000-h00", "10000", 17, 0, 0);
    add_doc(&conn, "10000-h10", "10000", 17, 1, 0);
    add_test(
        &conn,
        "t-old-a",
        "10000-h00",
        "4.1",
        "TC_A",
        "Verify the old thing",
    );
    add_test(
        &conn,
        "t-new-a",
        "10000-h10",
        "4.1",
        "TC_A",
        "Verify the new thing",
    );
    add_test(&conn, "t-old-b", "10000-h00", "4.2", "TC_B", "Same purpose");
    add_test(&conn, "t-new-b", "10000-h10", "4.2", "TC_B", "Same purpose");
    add_test(
        &conn,
        "t-old-removed",
        "10000-h00",
        "4.3",
        "TC_REMOVED",
        "Gone",
    );
    add_test(
        &conn,
        "t-new-added",
        "10000-h10",
        "4.4",
        "TC_ADDED",
        "Added",
    );
    let (summary, rows) =
        compare_docs(&conn, Some("10000-h00"), Some("10000-h10")).expect("compare");
    assert_eq!(
        (
            summary.changed,
            summary.added,
            summary.removed,
            summary.unchanged
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(rows.len(), 4);
    let changed = rows
        .iter()
        .find(|row| row.status == "changed")
        .expect("changed row");
    assert_eq!(changed.diffs.len(), 1);
    let diff = &changed.diffs[0];
    assert_eq!(diff.field, "purpose");
    assert_eq!(diff.old, "Verify the old thing");
    assert_eq!(diff.new, "Verify the new thing");
    assert!(!diff.ranges.is_empty());
    assert!(diff.snippet_old.contains("old"));
    assert!(diff.snippet_new.contains("new"));
    assert!(rows.iter().any(|row| row.status == "added"));
    assert!(rows.iter().any(|row| row.status == "removed"));
    assert!(rows.iter().any(|row| row.status == "unchanged"));

    let (empty, no_rows) = compare_docs(&conn, None, None).expect("empty compare");
    assert_eq!((empty.changed, no_rows.len()), (0, 0));
}

// --------------------------------------------------------------------------
// Verdict classification and refinement analysis
// --------------------------------------------------------------------------

fn loaded_span(
    field: &str,
    kind: &str,
    text: &str,
    token_start: i64,
    seq_no: usize,
) -> glue_scas::nesas::LoadedSpan {
    glue_scas::nesas::LoadedSpan {
        field: field.to_string(),
        kind: kind.to_string(),
        text: text.to_string(),
        baseline_start: 0,
        baseline_end: 0,
        token_start,
        seq_no,
    }
}

fn toks(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn classify_span_matrix() {
    let old = toks(&["same", "old", "text"]);
    let new = toks(&["same", "new", "text"]);
    let changed = vec![TokenRange {
        old_start: 1,
        old_end: 2,
        new_start: 1,
        new_end: 2,
    }];

    // None old tokens -> test_missing.
    let strike = loaded_span("purpose", "strike", "old", 1, 1);
    assert_eq!(
        classify_span(std::slice::from_ref(&strike), 0, None, &new, &changed),
        "test_missing"
    );

    // Strike without change or still present in new -> still_open.
    assert_eq!(
        classify_span(std::slice::from_ref(&strike), 0, Some(&old), &new, &[]),
        "still_open"
    );
    let present_new = toks(&["same", "old", "text"]);
    assert_eq!(
        classify_span(
            std::slice::from_ref(&strike),
            0,
            Some(&old),
            &present_new,
            &changed
        ),
        "still_open"
    );
    // Strike gone, no underline partner -> covered_different.
    assert_eq!(
        classify_span(std::slice::from_ref(&strike), 0, Some(&old), &new, &changed),
        "covered_different"
    );
    // Strike gone, partner underline present in new -> covered_identical.
    let underline = loaded_span("purpose", "underline", "new", 1, 2);
    let spans = vec![strike.clone(), underline.clone()];
    assert_eq!(
        classify_span(&spans, 0, Some(&old), &new, &changed),
        "covered_identical"
    );
    // Partner must be in same field and later.
    let other_field = loaded_span("test_name", "underline", "new", 1, 2);
    let spans = vec![strike.clone(), other_field];
    assert_eq!(
        classify_span(&spans, 0, Some(&old), &new, &changed),
        "covered_different"
    );

    // Underline: not in old, present in new -> covered_identical.
    assert_eq!(
        classify_span(
            std::slice::from_ref(&underline),
            0,
            Some(&old),
            &new,
            &changed
        ),
        "covered_identical"
    );
    // Underline present in both -> unaffected.
    let same_tokens = toks(&["same", "new", "text"]);
    assert_eq!(
        classify_span(
            std::slice::from_ref(&underline),
            0,
            Some(&same_tokens),
            &new,
            &changed
        ),
        "unaffected"
    );
    // Underline absent from new and field unchanged -> still_open.
    let absent = toks(&["nothing", "here"]);
    assert_eq!(
        classify_span(
            std::slice::from_ref(&underline),
            0,
            Some(&old),
            &absent,
            &[]
        ),
        "still_open"
    );
    // Underline absent from new, field changed and insertion region touched.
    let touched = vec![TokenRange {
        old_start: 1,
        old_end: 2,
        new_start: 1,
        new_end: 2,
    }];
    assert_eq!(
        classify_span(
            std::slice::from_ref(&underline),
            0,
            Some(&old),
            &absent,
            &touched
        ),
        "covered_different"
    );
    // Underline absent from new, field changed elsewhere -> still_open.
    let elsewhere = vec![TokenRange {
        old_start: 4,
        old_end: 5,
        new_start: 4,
        new_end: 5,
    }];
    assert_eq!(
        classify_span(
            std::slice::from_ref(&underline),
            0,
            Some(&old),
            &absent,
            &elsewhere
        ),
        "still_open"
    );
}

fn refinement_fixture(
    refinement_id: &str,
    spans: Vec<glue_scas::nesas::LoadedSpan>,
    fields: Vec<(&str, &str, &str, &str)>,
) -> glue_scas::nesas::LoadedRefinement {
    use glue_scas::ais_ingest::AisFieldExtraction;
    let mut field_map = std::collections::BTreeMap::new();
    for (field, baseline, refined, plain) in fields {
        field_map.insert(
            field.to_string(),
            AisFieldExtraction {
                baseline: baseline.to_string(),
                refined: refined.to_string(),
                plain: plain.to_string(),
            },
        );
    }
    glue_scas::nesas::LoadedRefinement {
        refinement_id: refinement_id.to_string(),
        doc_number: "33.999".to_string(),
        section_nr: "4.2.9.1".to_string(),
        occurrence: None,
        section_title: "Fancy things".to_string(),
        valid_as_of: "19.1.0".to_string(),
        test_name: "TC_FANCY".to_string(),
        fields: field_map,
        spans,
        link: Default::default(),
        field_ratios: Default::default(),
        truncated: false,
    }
}

#[test]
fn analyse_refinement_rollup_preamble_and_missing_tests() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let conn = create_db(&db_path, None);
    add_doc(&conn, "33999-j10", "33999", 19, 1, 0);
    add_doc(&conn, "33999-j20", "33999", 19, 2, 0);
    add_test(
        &conn,
        "t-old-fancy",
        "33999-j10",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the old thing works",
    );
    add_test(
        &conn,
        "t-new-fancy",
        "33999-j20",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the new thing works",
    );

    // Covered identical strike with partner underline.
    let spans = vec![
        loaded_span("purpose", "strike", "old", 1, 1),
        loaded_span("purpose", "underline", "new", 2, 2),
    ];
    let refinement = refinement_fixture(
        "R_1",
        spans,
        vec![(
            "purpose",
            "Verify the old thing works",
            "Verify the new thing works",
            "Verify the old new thing works",
        )],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "",
        "",
    )
    .expect("analyse");
    assert!(analysis.baseline_changed);
    assert_eq!(analysis.changed_fields, vec!["purpose".to_string()]);
    assert_eq!(analysis.verdict, "covered_identical");
    assert_eq!(analysis.span_results.len(), 2);
    assert_eq!(analysis.span_results[0].verdict, "covered_identical");
    assert!(analysis.span_results[0].field_changed);
    assert_eq!(analysis.span_results[1].verdict, "covered_identical");

    // Rollup priority: covered_different beats still_open.
    let spans = vec![
        loaded_span("purpose", "strike", "old", 1, 1),
        loaded_span("purpose", "strike", "new", 2, 2),
    ];
    let refinement = refinement_fixture(
        "R_priority",
        spans,
        vec![("purpose", "old", "new", "old new")],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "",
        "",
    )
    .expect("analyse");
    assert_eq!(analysis.verdict, "covered_different");

    // Rollup priority: still_open beats covered_identical.
    let spans = vec![
        loaded_span("purpose", "strike", "new", 1, 1),
        loaded_span("purpose", "underline", "new", 2, 2),
    ];
    let refinement =
        refinement_fixture("R_still", spans, vec![("purpose", "old", "new", "old new")]);
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "",
        "",
    )
    .expect("analyse");
    assert_eq!(analysis.verdict, "still_open");

    // Preamble rules.
    let spans = vec![
        loaded_span("preamble", "strike", "beta", 0, 1),
        loaded_span("preamble", "underline", "delta", 0, 2),
    ];
    let refinement = refinement_fixture(
        "R_pre",
        spans,
        vec![(
            "purpose",
            "alpha beta gamma",
            "alpha delta gamma",
            "alpha beta delta gamma",
        )],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "alpha beta gamma",
        "alpha delta gamma",
    )
    .expect("analyse preamble");
    assert_eq!(analysis.verdict, "covered_identical");
    assert_eq!(analysis.span_results[0].verdict, "covered_identical");

    let spans = vec![loaded_span("preamble", "strike", "beta", 0, 1)];
    let refinement = refinement_fixture(
        "R_pre2",
        spans,
        vec![(
            "purpose",
            "alpha beta gamma",
            "alpha delta gamma",
            "alpha beta delta gamma",
        )],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "alpha beta gamma",
        "alpha delta gamma",
    )
    .expect("analyse preamble no partner");
    assert_eq!(analysis.verdict, "covered_different");

    let spans = vec![loaded_span("preamble", "strike", "alpha", 0, 1)];
    let refinement = refinement_fixture(
        "R_pre3",
        spans,
        vec![(
            "purpose",
            "alpha beta gamma",
            "alpha delta gamma",
            "alpha beta delta gamma",
        )],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "alpha beta gamma",
        "alpha delta gamma",
    )
    .expect("analyse preamble still");
    assert_eq!(analysis.verdict, "still_open");

    let spans = vec![loaded_span("preamble", "underline", "delta", 0, 1)];
    let refinement = refinement_fixture(
        "R_pre4",
        spans,
        vec![(
            "purpose",
            "alpha beta gamma",
            "alpha delta gamma",
            "alpha beta delta gamma",
        )],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "alpha beta gamma",
        "alpha delta gamma",
    )
    .expect("analyse preamble underline");
    assert_eq!(analysis.verdict, "covered_identical");

    let spans = vec![loaded_span("preamble", "underline", "alpha", 0, 1)];
    let refinement = refinement_fixture(
        "R_pre5",
        spans,
        vec![(
            "purpose",
            "alpha beta gamma",
            "alpha delta gamma",
            "alpha beta delta gamma",
        )],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "alpha beta gamma",
        "alpha delta gamma",
    )
    .expect("analyse preamble unaffected");
    assert_eq!(analysis.verdict, "unaffected");

    // No spans -> unaffected when both tests exist.
    let refinement = refinement_fixture(
        "R_none",
        Vec::new(),
        vec![("purpose", "old", "new", "old new")],
    );
    let analysis = analyse_refinement(
        &conn,
        &refinement,
        Some("33999-j10"),
        Some("33999-j20"),
        "",
        "",
    )
    .expect("analyse no spans");
    assert_eq!(analysis.verdict, "unaffected");
    assert!(analysis.span_results.is_empty());

    // Missing tests -> test_missing.
    let refinement = refinement_fixture("R_missing", Vec::new(), Vec::new());
    let analysis = analyse_refinement(&conn, &refinement, Some("33999-j10"), None, "", "")
        .expect("analyse missing");
    assert_eq!(analysis.verdict, "test_missing");
    assert!(analysis.new_test.is_none());
}

// --------------------------------------------------------------------------
// load_refinements
// --------------------------------------------------------------------------

#[test]
fn load_refinements_missing_table_returns_none_empty() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("empty.db");
    let conn = create_db(&db_path, None);
    let (version, refs) = load_refinements(&conn, None).expect("load empty");
    assert_eq!(version, None);
    assert!(refs.is_empty());
}

#[test]
fn load_refinements_orders_fields_spans_and_parses_links() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("ais.db");
    let conn = create_db(&db_path, Some(FULL_AIS_SCHEMA));
    conn.execute(
        "INSERT INTO ais_doc VALUES('9.8','01.01.2026','old.pdf','sha-old','2026-01-01 00:00:00')",
        [],
    )
    .expect("insert old doc");
    conn.execute(
        "INSERT INTO ais_doc VALUES('9.9','01.09.2026','new.pdf','sha-new','2026-09-01 00:00:00')",
        [],
    )
    .expect("insert new doc");
    conn.execute(
        "INSERT INTO ais_refinement VALUES('9.9','sha-new','R_2','33.999','4.2.9.2',NULL,'Other','','TC_OTHER')",
        [],
    )
    .expect("insert R_2");
    conn.execute(
        "INSERT INTO ais_refinement VALUES('9.9','sha-new','R_1','33.999','4.2.9.1',2,'Fancy','19.1.0','TC_FANCY')",
        [],
    )
    .expect("insert R_1");
    conn.execute(
        "INSERT INTO ais_refinement VALUES('9.8','sha-old','R_OLD','33.999','4.2.9.1',NULL,'Fancy','','TC_FANCY')",
        [],
    )
    .expect("insert old refinement");

    // R_1 fields: complete -> not truncated; R_2 only test_name/purpose/exec_steps -> truncated.
    for (ref_id, field, base, refined, plain) in [
        ("R_1", "test_name", "TC_FANCY", "TC_FANCY", "TC_FANCY"),
        ("R_1", "purpose", "baseline", "refined", "baseline refined"),
        ("R_1", "exec_steps", "step", "step", "step"),
        ("R_1", "exp_results", "works", "works", "works"),
        ("R_1", "evidence_form", "shot", "shot", "shot"),
        ("R_2", "test_name", "TC_OTHER", "TC_OTHER", "TC_OTHER"),
        ("R_2", "purpose", "old", "new", "old new"),
        ("R_2", "exec_steps", "step", "step", "step"),
    ] {
        conn.execute(
            "INSERT INTO ais_refinement_field VALUES('9.9','sha-new',?1,?2,?3,?4,?5)",
            params![ref_id, field, base, refined, plain],
        )
        .expect("insert field");
    }
    // R_1 spans inserted out of field order.
    for (ref_id, field, kind, text, seq, token_start) in [
        ("R_1", "purpose", "strike", "baseline", 1, 0),
        ("R_1", "purpose", "underline", "refined", 2, 2),
        ("R_1", "preamble", "strike", "note", 1, 0),
    ] {
        conn.execute(
            "INSERT INTO ais_refinement_span VALUES('9.9','sha-new',?1,?2,?3,?4,0,1,?5,?6)",
            params![ref_id, field, kind, text, seq, token_start],
        )
        .expect("insert span");
    }
    conn.execute(
        "INSERT INTO ais_refinement_link VALUES('9.9','sha-new','R_1','33999-j10','t-old','test_name',0.65,'{\"purpose\":0.5,\"test_name\":1.0}')",
        [],
    )
    .expect("insert link");
    conn.execute(
        "INSERT INTO ais_refinement_link VALUES('9.9','sha-new','R_2','33999-j10','t-old','section',0.75,'not json')",
        [],
    )
    .expect("insert bad link");

    let (version, refs) = load_refinements(&conn, None).expect("load latest");
    assert_eq!(version.as_deref(), Some("9.9"));
    // Ordered by doc_number, section_nr, refinement_id -> R_1 then R_2.
    assert_eq!(
        refs.iter()
            .map(|reference| reference.refinement_id.as_str())
            .collect::<Vec<_>>(),
        vec!["R_1", "R_2"]
    );
    let r1 = &refs[0];
    assert!(!r1.truncated);
    assert_eq!(r1.occurrence, Some(2));
    assert_eq!(r1.spans.len(), 3);
    // Ordered by field, seq_no and re-enumerated 1-based.
    assert_eq!(
        r1.spans
            .iter()
            .map(|span| (span.field.as_str(), span.kind.as_str(), span.seq_no))
            .collect::<Vec<_>>(),
        vec![
            ("preamble", "strike", 1),
            ("purpose", "strike", 2),
            ("purpose", "underline", 3),
        ]
    );
    assert_eq!(r1.spans[1].token_start, 0);
    assert_eq!(r1.spans[2].token_start, 2);
    assert_eq!(r1.link.test_id.as_deref(), Some("t-old"));
    assert_eq!(r1.link.ratio, Some(0.65));
    assert_eq!(r1.field_ratios.get("purpose"), Some(&0.5));
    assert_eq!(r1.link.field_ratios.get("test_name"), Some(&1.0));
    let r2 = &refs[1];
    assert!(r2.truncated);
    assert!(r2.field_ratios.is_empty());

    // Explicit older version.
    let (old_version, old_refs) = load_refinements(&conn, Some("9.8")).expect("load explicit");
    assert_eq!(old_version.as_deref(), Some("9.8"));
    assert_eq!(old_refs.len(), 1);
    assert_eq!(old_refs[0].refinement_id, "R_OLD");
}

#[test]
fn load_refinements_partial_schema_fallback() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("partial.db");
    let conn = create_db(&db_path, Some(PARTIAL_AIS_SCHEMA));
    conn.execute(
        "INSERT INTO ais_doc VALUES('9.8','old','old.pdf','sha-old')",
        [],
    )
    .expect("insert old");
    conn.execute(
        "INSERT INTO ais_doc VALUES('9.9','new','new.pdf','sha-new')",
        [],
    )
    .expect("insert new");
    conn.execute(
        "INSERT INTO ais_refinement VALUES('9.9','sha-new','R_1','33.999','4.2.9.1',NULL,'Title','19.1.0','TC')",
        [],
    )
    .expect("insert ref");
    conn.execute(
        "INSERT INTO ais_refinement_span VALUES('9.9','sha-new','R_1','purpose','strike','old',0,3,1)",
        [],
    )
    .expect("insert span");
    conn.execute(
        "INSERT INTO ais_refinement_link VALUES('9.9','sha-new','R_1','33999-j10','t-old','test_name',0.9)",
        [],
    )
    .expect("insert link");
    let (version, refs) = load_refinements(&conn, None).expect("load partial");
    assert_eq!(version.as_deref(), Some("9.9"));
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].spans[0].token_start, 0);
    assert_eq!(refs[0].spans[0].seq_no, 1);
    assert!(refs[0].field_ratios.is_empty());
    assert_eq!(refs[0].link.ratio, Some(0.9));
}

// --------------------------------------------------------------------------
// Markdown helper tests
// --------------------------------------------------------------------------

#[test]
fn markdown_helpers_and_constants() {
    assert_eq!(TEST_FIELDS.len(), 12);
    assert_eq!(field_label("purpose"), "Test purpose");
    assert_eq!(field_label("preamble"), "Preamble note (AIS only)");
    assert_eq!(field_label("unknown"), "unknown");
    assert_eq!(FIELD_LABELS.len(), 13);
    assert_eq!(
        VERDICT_ORDER,
        [
            "test_missing",
            "covered_different",
            "still_open",
            "covered_identical",
            "unaffected"
        ]
    );
    assert_eq!(md_escape("a|b\nc"), "a\\|b c");
    assert_eq!(
        pill("x|y", "warn"),
        "<span class=\"pill warn\">x\\|y</span>"
    );
    assert_eq!(pill("plain", ""), "<span class=\"pill\">plain</span>");
    assert_eq!(
        verdict_pill("still_open"),
        "<span class=\"pill ok\">KEEP_AS_IS</span>"
    );
    assert_eq!(
        verdict_pill("covered_identical"),
        "<span class=\"pill warn\">covered_identical</span>"
    );
    assert_eq!(
        verdict_pill("test_missing"),
        "<span class=\"pill\">test_missing</span>"
    );
    assert_eq!(baseline_pill(true), "<span class=\"pill warn\">yes</span>");
    assert_eq!(baseline_pill(false), "<span class=\"pill ok\">no</span>");
    assert_eq!(
        status_pill("unchanged"),
        "<span class=\"pill ok\">unchanged</span>"
    );
    assert_eq!(
        status_pill("updated"),
        "<span class=\"pill warn\">updated</span>"
    );
    assert_eq!(
        status_pill("no DB ingestion (version only)"),
        "no DB ingestion (version only)"
    );
    assert_eq!(NewSource::default(), NewSource::Latest);
    assert_eq!(
        "verzeichnisse".parse::<NewSource>().expect("parse"),
        NewSource::Verzeichnisse
    );
    assert!("invalid".parse::<NewSource>().is_err());
}

// --------------------------------------------------------------------------
// End-to-end report
// --------------------------------------------------------------------------

struct ReportFixture {
    db_path: PathBuf,
    old_verz: PathBuf,
}

fn report_fixture(dir: &Path, with_ais: bool) -> ReportFixture {
    let db_path = dir.join("scas.db");
    let conn = create_db(
        &db_path,
        if with_ais {
            Some(FULL_AIS_SCHEMA)
        } else {
            None
        },
    );
    add_doc(&conn, "33999-j10", "33999", 19, 1, 0);
    add_doc(&conn, "33999-j20", "33999", 19, 2, 0);
    add_test(
        &conn,
        "t-old-fancy",
        "33999-j10",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the old thing works and the",
    );
    add_test(
        &conn,
        "t-new-fancy",
        "33999-j20",
        "4.2.9.1",
        "TC_FANCY",
        "NOTE: the refined applicability note. Verify the extra thing helps.",
    );
    add_test(
        &conn,
        "t-old-other",
        "33999-j10",
        "4.2.9.2",
        "TC_OTHER",
        "Verify the other old thing.",
    );
    add_test(
        &conn,
        "t-new-other",
        "33999-j20",
        "4.2.9.2",
        "TC_OTHER",
        "Verify the other old thing.",
    );
    if with_ais {
        conn.execute(
            "INSERT INTO ais_doc VALUES('9.9','01.09.2026','AIS_N2.pdf','sha-9','2026-09-01 00:00:00')",
            [],
        )
        .expect("insert ais_doc");
        for (ref_id, section, test_name, valid_as_of) in [
            ("R_33.999_4.2.9.1", "4.2.9.1", "TC_FANCY", "19.1.0"),
            ("R_33.999_4.2.9.2", "4.2.9.2", "TC_OTHER", "19.1.0"),
        ] {
            conn.execute(
                "INSERT INTO ais_refinement VALUES('9.9','sha-9',?1,'33.999',?2,NULL,'Title',?3,?4)",
                params![ref_id, section, valid_as_of, test_name],
            )
            .expect("insert refinement");
        }
        // R_1 complete with preamble spans and changed purpose.
        for (field, base, refined, plain) in [
            ("test_name", "TC_FANCY", "TC_FANCY", "TC_FANCY"),
            (
                "purpose",
                "Verify the old thing works",
                "Verify the extra thing helps",
                "Verify the old thing works extra thing helps",
            ),
            ("exp_results", "Works.", "Works.", "Works."),
            ("evidence_form", "Screenshot.", "Screenshot.", "Screenshot."),
        ] {
            conn.execute(
                "INSERT INTO ais_refinement_field VALUES('9.9','sha-9','R_33.999_4.2.9.1',?1,?2,?3,?4)",
                params![field, base, refined, plain],
            )
            .expect("insert R1 field");
        }
        for (ref_id, field, kind, text, seq, token_start) in [
            ("R_33.999_4.2.9.1", "purpose", "strike", "old thing", 1, 1),
            (
                "R_33.999_4.2.9.1",
                "purpose",
                "underline",
                "extra thing helps",
                2,
                2,
            ),
            (
                "R_33.999_4.2.9.1",
                "preamble",
                "strike",
                "original note",
                1,
                0,
            ),
        ] {
            conn.execute(
                "INSERT INTO ais_refinement_span VALUES('9.9','sha-9',?1,?2,?3,?4,0,1,?5,?6)",
                params![ref_id, field, kind, text, seq, token_start],
            )
            .expect("insert R1 span");
        }
        conn.execute(
            "INSERT INTO ais_refinement_link VALUES('9.9','sha-9','R_33.999_4.2.9.1','33999-j10','t-old-fancy','test_name',0.65,'{\"purpose\":0.5,\"test_name\":0.9}')",
            [],
        )
        .expect("insert R1 link");
        // R_2 truncated: only purpose/exec_steps, no exp_results/evidence_form.
        for (field, base, refined, plain) in [
            ("test_name", "TC_OTHER", "TC_OTHER", "TC_OTHER"),
            (
                "purpose",
                "Verify the other old thing.",
                "Verify the other old thing.",
                "Verify the other old thing.",
            ),
            ("exec_steps", "Do it.", "Do it.", "Do it."),
        ] {
            conn.execute(
                "INSERT INTO ais_refinement_field VALUES('9.9','sha-9','R_33.999_4.2.9.2',?1,?2,?3,?4)",
                params![field, base, refined, plain],
            )
            .expect("insert R2 field");
        }
        conn.execute(
            "INSERT INTO ais_refinement_span VALUES('9.9','sha-9','R_33.999_4.2.9.2','purpose','strike','other old thing',0,16,1,1)",
            [],
        )
        .expect("insert R2 span");
        conn.execute(
            "INSERT INTO ais_refinement_link VALUES('9.9','sha-9','R_33.999_4.2.9.2','33999-j10','t-old-other','test_name',0.95,'{\"purpose\":0.95}')",
            [],
        )
        .expect("insert R2 link");
    }
    let old_verz = dir.join("verz-old.csv");
    fs::write(
        &old_verz,
        "spec,version\nTS 33.999,19.1.0\nTS 23.501,20.2.0\nNFV-SEC 028,5.1.1\n",
    )
    .expect("write old verz");
    ReportFixture { db_path, old_verz }
}

fn assert_key_set(value: &Value, expected: &[&str]) {
    let object = value.as_object().expect("json object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut expected: Vec<&str> = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(keys, expected, "keys of {value}");
}

#[test]
fn report_end_to_end_markdown_and_json() {
    let dir = tempdir().expect("tempdir");
    let fixture = report_fixture(dir.path(), true);
    let options = ReportOptions {
        verz_old_path: fixture.old_verz.clone(),
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output = build_report_full(&fixture.db_path, &options, None, None).expect("build report");
    let markdown = &output.markdown;
    assert!(markdown.ends_with('\n'));
    assert!(markdown.starts_with("# BSI NESAS SCAS baseline update report\n"));
    assert!(markdown.contains("- Generated: test\n"));
    assert!(markdown.contains(&format!(
        "- Verzeichnisse (old): `{}`",
        fixture.old_verz.display()
    )));
    assert!(markdown.contains("- Verzeichnisse (new): not yet released — new versions taken from latest editions in scas.db / 3GPP archive"));
    assert!(markdown.contains("- New-version source: latest 3GPP edition in DB\n"));
    assert!(markdown.contains("- AIS N2: version 9.9\n"));
    assert!(markdown.contains("| TS 33.999 | 19.1.0 | 19.2.0 | <span class=\"pill warn\">updated</span> | 1 | 0 | 0 | 1 |"));
    assert!(markdown
        .contains("| NFV-SEC 028 | 5.1.1 | - | no DB ingestion (version only) | 0 | 0 | 0 | 0 |"));
    assert!(markdown.contains("### TS 33.999: 19.1.0 → 19.2.0"));
    assert!(markdown.contains("1 changed, 0 added, 0 removed, 1 unchanged."));
    assert!(markdown.contains("| changed | 4.2.9.1 | TC_FANCY | Test purpose |"));
    assert!(markdown.contains("#### 4.2.9.1 Title (TC_FANCY)"));
    assert!(markdown.contains("  - old: Verify the old thing works and the"));
    assert!(markdown
        .contains("  - new: NOTE: the refined applicability note. Verify the extra thing helps."));
    assert!(markdown.contains("| R_33.999_4.2.9.1 | TC_FANCY | 19.1.0 | 19.1.0 → 19.2.0 | <span class=\"pill warn\">yes</span> | <span class=\"pill warn\">covered_different</span> | 3/3 |"));
    assert!(markdown.contains("| R_33.999_4.2.9.2 | TC_OTHER | 19.1.0 | 19.1.0 → 19.2.0 | <span class=\"pill ok\">no</span> | <span class=\"pill ok\">KEEP_AS_IS</span> | 1/1 |"));
    assert!(markdown.contains("### R_33.999_4.2.9.1 — TC_FANCY"));
    assert!(markdown.contains("- Baseline: 33999-j10 → 33999-j20; changed fields: Test purpose"));
    assert!(markdown.contains("- Verdict: <span class=\"pill warn\">covered_different</span>"));
    assert!(markdown.contains("- [strike] (Test purpose) “old thing” → <span class=\"pill warn\">covered_different</span>"));
    assert!(markdown.contains("### TS 23.501: 20.2.0 → -"));
    assert!(markdown.contains(
        "- Version change only (no local files supplied via --extra-old-dir/--extra-new-dir)."
    ));
    assert!(markdown.contains("## 5. Warnings"));
    assert!(markdown.contains("- R_33.999_4.2.9.1: low baseline reconstruction ratio 0.65 (test_name); worst field: purpose=0.50 -- check extraction/matching manually."));
    assert!(markdown.contains("- R_33.999_4.2.9.2: refinement appears truncated in AIS N2 (missing Expected Results/Evidence); missing fields assumed to match the AIS baseline."));
    assert!(!markdown.contains("still_open"));

    let rebuilt = build_report(&fixture.db_path, &options, None, None).expect("build md");
    assert_eq!(markdown, &rebuilt);

    let data_json = serde_json::to_value(&output.data).expect("serialize data");
    assert_key_set(
        &data_json,
        &[
            "generated_at",
            "inputs",
            "specs",
            "refinements",
            "non_scas",
            "warnings",
        ],
    );
    assert_eq!(data_json["generated_at"], "test");
    assert_key_set(
        &data_json["inputs"],
        &["verz_old", "verz_new", "new_source", "ais_version"],
    );
    assert_eq!(
        data_json["inputs"]["verz_old"],
        fixture.old_verz.display().to_string()
    );
    assert!(data_json["inputs"]["verz_new"].is_null());
    assert_eq!(data_json["inputs"]["new_source"], "latest");
    assert_eq!(data_json["inputs"]["ais_version"], "9.9");

    let specs = data_json["specs"].as_array().expect("specs array");
    assert_eq!(specs.len(), 3);
    for spec in specs {
        assert_key_set(
            spec,
            &[
                "key",
                "doc_number",
                "db_doc_number",
                "old_ver",
                "new_ver",
                "old_doc",
                "new_doc",
                "status",
                "changed",
                "added",
                "removed",
                "unchanged",
            ],
        );
    }
    let by_key: std::collections::BTreeMap<&str, &Value> = specs
        .iter()
        .map(|spec| (spec["key"].as_str().expect("key"), spec))
        .collect();
    let scas = by_key["TS 33.999"];
    assert_eq!(scas["doc_number"], "33.999");
    assert_eq!(scas["db_doc_number"], "33999");
    assert_eq!(scas["old_doc"], "33999-j10");
    assert_eq!(scas["new_doc"], "33999-j20");
    assert_eq!(scas["status"], "updated");
    assert_eq!(scas["changed"], 1);
    assert_eq!(scas["unchanged"], 1);
    let nfv = by_key["NFV-SEC 028"];
    assert!(nfv["doc_number"].is_null());
    assert!(nfv["db_doc_number"].is_null());
    assert_eq!(nfv["status"], "no DB ingestion (version only)");

    let refinements = data_json["refinements"]
        .as_array()
        .expect("refinements array");
    assert_eq!(refinements.len(), 2);
    for refinement in refinements {
        assert_key_set(
            refinement,
            &[
                "refinement_id",
                "doc_number",
                "db_doc_number",
                "section_nr",
                "test_name",
                "valid_as_of",
                "old_ver",
                "new_ver",
                "old_doc",
                "new_doc",
                "baseline_changed",
                "changed_fields",
                "verdict",
                "truncated",
                "spans",
            ],
        );
        for span in refinement["spans"].as_array().expect("spans") {
            assert_key_set(span, &["field", "kind", "text", "verdict"]);
        }
    }
    let first = &refinements[0];
    assert_eq!(first["refinement_id"], "R_33.999_4.2.9.1");
    assert_eq!(first["doc_number"], "33.999");
    assert_eq!(first["db_doc_number"], "33999");
    assert_eq!(first["old_doc"], "33999-j10");
    assert_eq!(first["new_doc"], "33999-j20");
    assert_eq!(first["baseline_changed"], true);
    assert_eq!(first["verdict"], "covered_different");
    assert_eq!(first["truncated"], false);
    assert_eq!(first["spans"].as_array().expect("spans").len(), 3);
    assert_eq!(first["spans"][0]["field"], "preamble");
    assert_eq!(first["spans"][0]["verdict"], "covered_different");
    let second = &refinements[1];
    assert_eq!(second["truncated"], true);
    assert_eq!(second["verdict"], "still_open");

    let non_scas = data_json["non_scas"].as_array().expect("non_scas array");
    assert_eq!(non_scas.len(), 2);
    for entry in non_scas {
        assert_key_set(
            entry,
            &["key", "old_ver", "new_ver", "change_history", "diff"],
        );
    }
    let ts23501 = non_scas
        .iter()
        .find(|entry| entry["key"] == "TS 23.501")
        .expect("TS 23.501");
    assert_eq!(ts23501["old_ver"], "20.2.0");
    assert_eq!(ts23501["new_ver"], "");
    assert_eq!(ts23501["change_history"], Value::Array(Vec::new()));
    assert!(ts23501["diff"].is_null());

    let warnings = data_json["warnings"].as_array().expect("warnings");
    assert!(warnings.iter().all(Value::is_string));
    assert!(warnings.iter().any(|warning| warning
        .as_str()
        .expect("warning")
        .contains("worst field: purpose=0.50")));
    assert!(warnings.iter().any(|warning| warning
        .as_str()
        .expect("warning")
        .contains("truncated in AIS N2")));

    // Exact JSON round trip of ReportData.
    let roundtrip: glue_scas::nesas::ReportData =
        serde_json::from_value(data_json).expect("deserialize report data");
    assert_eq!(roundtrip, output.data);
}

#[test]
fn report_without_ais_tables_warns_and_handles_missing_docs() {
    let dir = tempdir().expect("tempdir");
    let fixture = report_fixture(dir.path(), false);
    let options = ReportOptions {
        verz_old_path: fixture.old_verz.clone(),
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output = build_report_full(&fixture.db_path, &options, None, None).expect("build report");
    assert!(output
        .markdown
        .contains("No AIS N2 refinements ingested (run ais_extractor.py with --ais-pdf)."));
    assert!(output.markdown.contains("- AIS N2: not ingested"));
    assert!(output
        .markdown
        .contains("No AIS refinements available for analysis."));
    assert!(output.data.inputs.ais_version.is_none());
    assert!(output.data.refinements.is_empty());
    assert!(!output
        .markdown
        .contains("- R_33.999_4.2.9.1: no strike/underline spans detected."));
}

#[test]
fn report_warnings_for_missing_old_new_editions_and_synthesized_ais_specs() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let conn = create_db(&db_path, Some(FULL_AIS_SCHEMA));
    // TS 33.999 has only a new edition, so the old approved 19.1.0 is missing.
    add_doc(&conn, "33999-j20", "33999", 19, 2, 0);
    conn.execute(
        "INSERT INTO ais_doc VALUES('9.9','01.09.2026','AIS_N2.pdf','sha-9','2026-09-01 00:00:00')",
        [],
    )
    .expect("insert ais_doc");
    // TS 55.555 has an old DB edition but the new Verzeichnisse version is
    // not ingested into the DB.
    add_doc(&conn, "55555-h00", "55555", 17, 0, 0);
    add_test(
        &conn,
        "t-removed",
        "55555-h00",
        "1.1",
        "TC_OLD",
        "Old purpose.",
    );
    // AIS refinement references TS 44.111 which is not in Verzeichnisse-old.
    conn.execute(
        "INSERT INTO ais_refinement VALUES('9.9','sha-9','R_synth','44.111','5.1',NULL,'Synth','','TC_SYNTH')",
        [],
    )
    .expect("insert ref");
    conn.execute(
        "INSERT INTO ais_refinement_span VALUES('9.9','sha-9','R_synth','preamble','strike','note',0,1,1,0)",
        [],
    )
    .expect("insert span");
    conn.execute(
        "INSERT INTO ais_refinement_link VALUES('9.9','sha-9','R_synth','','','',0.0,'{}')",
        [],
    )
    .expect("insert link");

    let old_verz = dir.path().join("old.csv");
    fs::write(
        &old_verz,
        "spec,version\nTS 33.999,19.1.0\nTS 55.555,17.0.0\n",
    )
    .expect("write old");
    let new_verz = dir.path().join("new.csv");
    fs::write(
        &new_verz,
        "spec,version\nTS 44.222,20.0.0\nTS 55.555,20.0.0\n",
    )
    .expect("write new");
    let new_dir = dir.path().join("new-dir");
    let old_dir = dir.path().join("old-dir");
    fs::create_dir_all(&new_dir).expect("new dir");
    fs::create_dir_all(&old_dir).expect("old dir");
    // Old dir exists but no files match; tests missing-pair message.
    let options = ReportOptions {
        verz_old_path: old_verz,
        verz_new_path: Some(new_verz.clone()),
        new_source: NewSource::Verzeichnisse,
        extra_old_dir: Some(old_dir),
        extra_new_dir: Some(new_dir),
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output = build_report_full(&db_path, &options, None, None).expect("build report");
    let markdown = &output.markdown;
    assert!(markdown.contains("- R_synth: test not found in old approved edition None (section 5.1, test_name 'TC_SYNTH')."));
    assert!(markdown.contains("- TS 33.999: approved old edition 33999-j10 not in DB (old=19.1.0); treating as no baseline."));
    assert!(markdown.contains(
        "- TS 44.111: referenced by AIS refinements but missing from Verzeichnisse-old."
    ));
    assert!(markdown.contains("| TS 44.222 | - | 20.0.0 | no DB ingestion (version only) |"));
    assert!(markdown.contains("| TS 33.999 | 19.1.0 | 19.2.0 | no old baseline in DB |"));
    assert!(markdown.contains("- New-version source: new Verzeichnisse"));
    assert!(markdown.contains("### TS 44.222: - → 20.0.0"));
    assert!(markdown.contains("### TS 44.111: (not in Verzeichnisse-old) → -"));
    assert!(markdown.contains("- No matching local file pair found (filenames must contain the spec number). Version change only."));
    let specs = output
        .data
        .specs
        .iter()
        .map(|spec| (spec.key.as_str(), spec))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        specs["TS 33.999"].new_ver, "19.2.0",
        "non-DB new version comes from chosen DB latest"
    );
    assert_eq!(specs["TS 44.111"].old_ver, "(not in Verzeichnisse-old)");
    assert_eq!(specs["TS 44.111"].status, "no DB ingestion (version only)");
    assert!(output.data.refinements[0].verdict == "test_missing");
}

#[test]
fn report_lookup_injected_failing_disabled_and_new_source_verzeichnisse() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let conn = create_db(&db_path, None);
    // TS 33.501 is DB-backed and must not be looked up.
    add_doc(&conn, "33501-k20", "33501", 20, 2, 0);
    let old_verz = dir.path().join("old.csv");
    fs::write(
        &old_verz,
        "spec,version\nTS 33.501,20.2.0\nTS 23.501,19.0.0\nNFV-SEC 028,5.0.1\n",
    )
    .expect("write old");
    let new_verz = dir.path().join("new.csv");
    fs::write(
        &new_verz,
        "spec,version\nTS 33.501,20.4.0\nTS 23.501,20.4.0\nNFV-SEC 028,5.4.1\n",
    )
    .expect("write new");

    let calls = RefCell::new(Vec::new());
    let lookup = |spec: &str| -> Result<Option<String>, String> {
        calls.borrow_mut().push(spec.to_string());
        Ok(match spec {
            "23.501" => Some("20.3.0".to_string()),
            "NFV-SEC 028" => Some("5.1.1".to_string()),
            _ => None,
        })
    };
    let options = ReportOptions {
        verz_old_path: old_verz.clone(),
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output = build_report_full(&db_path, &options, Some(&lookup), None).expect("build report");
    assert_eq!(
        calls.borrow().as_slice(),
        ["23.501", "NFV-SEC 028"],
        "DB-backed spec must not be looked up; one lookup per non-DB spec"
    );
    assert!(output
        .markdown
        .contains("- New-version source: latest 3GPP edition in DB (SCAS); latest published 3GPP archive/ETSI deliver edition (no DB ingestion)"));
    assert!(output
        .markdown
        .contains("| TS 33.501 | 20.2.0 | 20.2.0 | <span class=\"pill ok\">unchanged</span> |"));
    assert!(output
        .markdown
        .contains("| TS 23.501 | 19.0.0 | 20.3.0 | no DB ingestion (version only) |"));
    assert!(output
        .markdown
        .contains("| NFV-SEC 028 | 5.0.1 | 5.1.1 | no DB ingestion (version only) |"));
    assert!(output.markdown.contains("### TS 23.501: 19.0.0 → 20.3.0"));
    assert!(output.markdown.contains("### NFV-SEC 028: 5.0.1 → 5.1.1"));
    assert_eq!(output.data.specs[2].new_ver, "5.1.1");
    assert!(output.data.specs[2].doc_number.is_none());
    assert!(output.data.specs[2].db_doc_number.is_none());

    // Cache: lookup failure adds both warnings and falls back to supplied
    // new_ver (or empty).
    let fail = |spec: &str| -> Result<Option<String>, String> { Err(format!("boom {spec}")) };
    let output = build_report_full(&db_path, &options, Some(&fail), None).expect("fail report");
    assert!(output
        .data
        .warnings
        .iter()
        .any(|warning| warning == "23.501: latest published version lookup failed: boom 23.501"));
    assert!(output
        .data
        .warnings
        .iter()
        .any(|warning| warning == "23.501: latest published version not found in archive."));
    assert_eq!(output.data.specs[1].new_ver, "");
    assert!(output
        .markdown
        .contains("| TS 23.501 | 19.0.0 | - | no DB ingestion (version only) |"));

    // Disabled lookup: no archive warnings and no lookup line in docs.
    let output = build_report_full(&db_path, &options, None, None).expect("disabled report");
    assert_eq!(output.data.specs[1].new_ver, "");
    assert!(output
        .markdown
        .contains("- New-version source: latest 3GPP edition in DB"));
    assert!(!output
        .data
        .warnings
        .iter()
        .any(|warning| warning.contains("latest published version")));

    // new_source=verzeichnisse skips the lookup entirely and uses new CSV.
    let calls = RefCell::new(Vec::new());
    let unexpected_lookup = |spec: &str| -> Result<Option<String>, String> {
        calls.borrow_mut().push(spec.to_string());
        Ok(Some("20.9.0".to_string()))
    };
    let options_new = ReportOptions {
        verz_old_path: old_verz,
        verz_new_path: Some(new_verz.clone()),
        new_source: NewSource::Verzeichnisse,
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output = build_report_full(&db_path, &options_new, Some(&unexpected_lookup), None)
        .expect("verzeichnisse report");
    assert!(calls.borrow().is_empty());
    assert!(output
        .markdown
        .contains("- New-version source: new Verzeichnisse"));
    assert!(output.markdown.contains("- Verzeichnisse (new): `"));
    assert_eq!(output.data.inputs.new_source, NewSource::Verzeichnisse);
    assert_eq!(
        output.data.inputs.verz_new,
        Some(new_verz.display().to_string())
    );
    let specs = output
        .data
        .specs
        .iter()
        .map(|spec| (spec.key.as_str(), spec))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(specs["TS 23.501"].new_ver, "20.4.0");
    assert_eq!(specs["NFV-SEC 028"].new_ver, "5.4.1");
    // DB-backed spec also uses the new Verzeichnisse version.
    assert_eq!(specs["TS 33.501"].new_ver, "20.4.0");
}

#[test]
fn report_one_shot_diff_change_history_truncation_and_errors() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let _conn = create_db(&db_path, None);
    let old_verz = dir.path().join("old.csv");
    fs::write(&old_verz, "spec,version\nTS 23.501,19.0.0\n").expect("write old");
    let new_verz = dir.path().join("new.csv");
    fs::write(&new_verz, "spec,version\nTS 23.501,20.0.0\n").expect("write new");
    let old_dir = dir.path().join("old");
    let new_dir = dir.path().join("new");
    fs::create_dir_all(&old_dir).expect("old dir");
    fs::create_dir_all(&new_dir).expect("new dir");
    fs::write(old_dir.join("ts-23501-old.docx"), "old").expect("write old file");
    fs::write(new_dir.join("ignored-23.501-new.txt.bak"), "bak").expect("write ignored");
    fs::write(new_dir.join("ts-23501-new.docx"), "new").expect("write new file");

    let mut history = vec![vec![
        "Version".to_string(),
        "Date".to_string(),
        "Subject|Notes".to_string(),
    ]];
    for index in 0..82 {
        history.push(vec![
            format!("20.{index}.0"),
            "2026-01-01".to_string(),
            format!("row|{index}"),
        ]);
    }
    let seen = RefCell::new(Vec::new());
    let oneshot = |old_file: &Path,
                   new_file: &Path,
                   old_ver: Option<&str>,
                   new_ver: Option<&str>|
     -> Result<OneShotDiff, String> {
        seen.borrow_mut().push((
            old_file.file_name().unwrap().to_string_lossy().into_owned(),
            new_file.file_name().unwrap().to_string_lossy().into_owned(),
            old_ver.map(str::to_owned),
            new_ver.map(str::to_owned),
        ));
        Ok(OneShotDiff {
            added_lines: 2,
            removed_lines: 1,
            identical: false,
            diff_text: "@@ -1 +1 @@\n-old line\n+new line".to_string(),
            change_history: history.clone(),
        })
    };
    let options = ReportOptions {
        verz_old_path: old_verz.clone(),
        verz_new_path: Some(new_verz.clone()),
        extra_old_dir: Some(old_dir.clone()),
        extra_new_dir: Some(new_dir.clone()),
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output = build_report_full(&db_path, &options, None, Some(&oneshot)).expect("report");
    assert_eq!(
        seen.borrow().as_slice(),
        [(
            "ts-23501-old.docx".to_string(),
            "ts-23501-new.docx".to_string(),
            Some("19.0.0".to_string()),
            Some("20.0.0".to_string())
        )]
    );
    let markdown = &output.markdown;
    assert!(markdown.contains("- Files: `ts-23501-old.docx` vs `ts-23501-new.docx`"));
    assert!(markdown.contains("- Text diff: 1 lines removed, 2 added"));
    assert!(markdown.contains("**Change history (new file)**"));
    assert!(markdown.contains("| Version | Date | Subject\\|Notes |"));
    assert!(markdown.contains("|---|---|---|"));
    assert!(markdown.contains("| 20.0.0 | 2026-01-01 | row\\|0 |"));
    assert!(markdown.contains("| 20.79.0 | 2026-01-01 | row\\|79 |"));
    assert!(!markdown.contains("row\\|80"));
    assert!(markdown.contains("… (truncated, showing first 80 of 82 change-history rows)"));
    assert!(markdown.contains("```diff\n@@ -1 +1 @@\n-old line\n+new line\n```"));
    assert_eq!(output.data.non_scas.len(), 1);
    let entry = &output.data.non_scas[0];
    assert_eq!(entry.change_history.len(), 83);
    let diff = entry.diff.as_ref().expect("diff");
    let diff_json = serde_json::to_value(diff).expect("serialize diff");
    assert_key_set(
        &diff_json,
        &["added_lines", "removed_lines", "identical", "diff_text"],
    );
    assert_eq!(diff_json["added_lines"], 2);
    assert_eq!(diff_json["removed_lines"], 1);
    assert_eq!(diff_json["identical"], false);

    // Identical diff renders the identical marker and no diff text block.
    let identical =
        |_: &Path, _: &Path, _: Option<&str>, _: Option<&str>| -> Result<OneShotDiff, String> {
            Ok(OneShotDiff {
                added_lines: 0,
                removed_lines: 0,
                identical: true,
                diff_text: String::new(),
                change_history: Vec::new(),
            })
        };
    let output = build_report_full(&db_path, &options, None, Some(&identical)).expect("report");
    assert!(output
        .markdown
        .contains("- Text diff: 0 lines removed, 0 added — **identical text**"));
    assert!(!output.markdown.contains("```diff"));

    // Callback failure becomes a warning and a markdown line; data diff stays null.
    let failing =
        |_: &Path, _: &Path, _: Option<&str>, _: Option<&str>| -> Result<OneShotDiff, String> {
            Err("boom".to_string())
        };
    let output = build_report_full(&db_path, &options, None, Some(&failing)).expect("report");
    assert!(output.markdown.contains("- Text diff failed: boom"));
    assert!(output
        .data
        .warnings
        .iter()
        .any(|warning| warning == "TS 23.501: one-shot text diff failed: boom"));
    assert!(output.data.non_scas[0].diff.is_none());
    assert!(output.data.non_scas[0].change_history.is_empty());
}

#[test]
fn find_spec_file_scans_sorted_entries_and_suffixes() {
    let dir = tempdir().expect("tempdir");
    fs::write(dir.path().join("z-23501-old.pdf"), "z").expect("write z");
    fs::write(dir.path().join("a-23501-new.PDF"), "a").expect("write a");
    fs::write(dir.path().join("b-23501-ignored.bak"), "b").expect("write b");
    fs::write(dir.path().join("nfvsec_028_v5.txt"), "n").expect("write nfv");
    let found = find_spec_file(dir.path(), "TS 23.501").expect("find 23501");
    assert_eq!(
        found.file_name().and_then(|n| n.to_str()),
        Some("a-23501-new.PDF")
    );
    let found_nfv = find_spec_file(dir.path(), "NFV-SEC 028").expect("find nfv");
    assert_eq!(
        found_nfv.file_name().and_then(|n| n.to_str()),
        Some("nfvsec_028_v5.txt")
    );
    assert!(find_spec_file(dir.path(), "TS 99.999").is_none());
    assert!(find_spec_file(dir.path().join("missing"), "TS 23.501").is_none());
    assert!(find_spec_file(dir.path(), "").is_none());
}

#[test]
fn report_ais_pdf_ingests_before_read_only_analysis() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let conn = create_db(&db_path, None);
    add_doc(&conn, "33999-j10", "33999", 19, 1, 0);
    add_doc(&conn, "33999-j20", "33999", 19, 2, 0);
    add_test(
        &conn,
        "t-old-fancy",
        "33999-j10",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the old thing works.",
    );
    add_test(
        &conn,
        "t-new-fancy",
        "33999-j20",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the new thing works.",
    );
    drop(conn);

    let mut content = String::new();
    push_text(
        &mut content,
        11.0,
        72.0,
        800.0,
        "AIS-N2 Version 8.8 vom 01.01.2030",
    );
    push_text(&mut content, 11.0, 72.0, 780.0, "2.3 SCAS refinements");
    push_text(
        &mut content,
        11.0,
        72.0,
        760.0,
        "2.3.1 TS 33.999 (Fictional)",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        740.0,
        "2.3.1.1 Refinement ID R_33.999_4.2.9.1",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        720.0,
        "Section 4.2.9.1 Fancy things",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        700.0,
        "Valid as of SCAS version: 19.1.0",
    );
    push_text(&mut content, 11.0, 72.0, 680.0, "Test Name: TC_FANCY");
    push_text(&mut content, 11.0, 72.0, 660.0, "Purpose:");
    push_text(
        &mut content,
        11.0,
        72.0,
        640.0,
        "Verify the old thing works.",
    );
    push_text(&mut content, 11.0, 72.0, 620.0, "Pre-Conditions: None.");
    push_text(&mut content, 11.0, 72.0, 600.0, "Execution Steps: Do it.");
    push_text(&mut content, 11.0, 72.0, 580.0, "Expected Results: Works.");
    push_text(
        &mut content,
        11.0,
        72.0,
        560.0,
        "Expected format of evidence: Screenshot.",
    );
    push_text(
        &mut content,
        11.0,
        72.0,
        540.0,
        "2.4 Definitionen des Evaluierungsprozesses",
    );
    let pdf_path = dir.path().join("ais.pdf");
    fs::write(&pdf_path, ir_fixtures::raw_pdf_bytes(&[content])).expect("write ais pdf");
    assert!(lexists(&pdf_path));

    let old_verz = dir.path().join("old.csv");
    fs::write(&old_verz, "spec,version\nTS 33.999,19.1.0\n").expect("write old");
    let options = ReportOptions {
        verz_old_path: old_verz,
        ais_pdf: Some(pdf_path),
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output = build_report_full(&db_path, &options, None, None).expect("ingest and report");
    assert_eq!(output.data.inputs.ais_version.as_deref(), Some("8.8"));
    assert!(output.markdown.contains("- AIS N2: version 8.8"));
    assert_eq!(output.data.refinements.len(), 1);
    let refinement = &output.data.refinements[0];
    assert_eq!(refinement.refinement_id, "R_33.999_4.2.9.1");
    assert_eq!(refinement.old_ver, "19.1.0");
    assert_eq!(refinement.new_ver, "19.2.0");
    assert_eq!(refinement.old_doc.as_deref(), Some("33999-j10"));
    assert_eq!(refinement.new_doc.as_deref(), Some("33999-j20"));
    assert_eq!(refinement.doc_number, "33.999");
    // No strike/underline spans in this synthetic PDF.
    assert!(output
        .data
        .warnings
        .iter()
        .any(|warning| warning.contains("no strike/underline spans detected")));

    // The writable ingest created the AIS schema; a read-only re-run using the
    // stored version sees the same refinement.
    let read_only_options = ReportOptions {
        verz_old_path: dir.path().join("old.csv"),
        ais_version: Some("8.8".to_string()),
        generated_at: Some("test".to_string()),
        ..ReportOptions::default()
    };
    let output =
        build_report_full(&db_path, &read_only_options, None, None).expect("read-only report");
    assert_eq!(output.data.refinements.len(), 1);
    assert_eq!(output.data.refinements[0].refinement_id, "R_33.999_4.2.9.1");
}

#[test]
fn report_default_generated_at_is_utc_minute_format() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let conn = create_db(&db_path, None);
    add_doc(&conn, "33999-j10", "33999", 19, 1, 0);
    drop(conn);
    let old_verz = dir.path().join("old.csv");
    fs::write(&old_verz, "spec,version\nTS 33.999,19.1.0\n").expect("write old");
    let options = ReportOptions {
        verz_old_path: old_verz,
        ..ReportOptions::default()
    };
    let output = build_report_full(&db_path, &options, None, None).expect("report");
    let pattern = regex::Regex::new(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2} UTC$").expect("regex");
    assert!(
        pattern.is_match(&output.data.generated_at),
        "unexpected generated_at {:?}",
        output.data.generated_at
    );
    assert!(output
        .markdown
        .contains(&format!("- Generated: {}\n", output.data.generated_at)));
}

#[test]
fn one_shot_diff_serde_field_names() {
    let diff = OneShotDiff {
        added_lines: 2,
        removed_lines: 1,
        identical: false,
        diff_text: "diff".to_string(),
        change_history: vec![vec!["Version".to_string()]],
    };
    let value = serde_json::to_value(&diff).expect("serialize");
    assert_key_set(
        &value,
        &[
            "added_lines",
            "removed_lines",
            "identical",
            "diff_text",
            "change_history",
        ],
    );
    let roundtrip: OneShotDiff = serde_json::from_value(value).expect("deserialize");
    assert_eq!(roundtrip, diff);
}
