use glue_scas::ais::{
    ais_by_doc_number, ais_doc_summary, ais_field_html, ais_field_label, ais_field_labels,
    ais_field_tokens, ais_links_by_refinement, ais_only, ais_refinements_with_details,
    ais_refinements_with_details_for_doc, attach_ais_to_edition, attach_refinements_to_tests,
    build_ais_detail_field, has_ais, pair_has_ais, AisDetailField, AisSpan, AttachedAisRefinement,
    SpanKind, TokenSegment, AIS_FIELD_LABELS, AIS_FIELD_ORDER,
};
use glue_scas::{load_edition, ScasDb, ScasTest};
use rusqlite::{params, Connection};
use tempfile::TempDir;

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

fn setup_db<F>(ais_schema: &str, setup: F) -> (TempDir, ScasDb)
where
    F: FnOnce(&Connection),
{
    let dir = tempdir();
    let path = dir.path().join("scas.db");
    {
        let conn = Connection::open(&path).expect("open test database");
        conn.execute_batch(CORE_SCHEMA).expect("create core schema");
        if !ais_schema.is_empty() {
            conn.execute_batch(ais_schema).expect("create AIS schema");
        }
        setup(&conn);
    }
    let db = ScasDb::open(&path).expect("open read-only SCAS database");
    (dir, db)
}

fn tempdir() -> TempDir {
    tempfile::tempdir().expect("create temporary directory")
}

fn insert_ais_doc(conn: &Connection, version: &str, sha: &str, ingested_at: &str) {
    conn.execute(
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
fn insert_refinement(
    conn: &Connection,
    version: &str,
    sha: &str,
    id: &str,
    doc_number: Option<&str>,
    section_nr: &str,
    occurrence: Option<i64>,
    section_title: &str,
    valid_as_of: &str,
    test_name: &str,
) {
    conn.execute(
        "INSERT INTO ais_refinement VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            version,
            sha,
            id,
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

#[allow(clippy::too_many_arguments)]
fn insert_field(
    conn: &Connection,
    version: &str,
    sha: &str,
    refinement_id: &str,
    field: &str,
    baseline: Option<&str>,
    refined: Option<&str>,
    plain: Option<&str>,
) {
    conn.execute(
        "INSERT INTO ais_refinement_field VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![version, sha, refinement_id, field, baseline, refined, plain],
    )
    .expect("insert ais_refinement_field");
}

#[allow(clippy::too_many_arguments)]
fn insert_span(
    conn: &Connection,
    version: &str,
    sha: &str,
    refinement_id: &str,
    field: &str,
    kind: &str,
    text: &str,
    seq_no: i64,
    token_start: Option<i64>,
) {
    conn.execute(
        "INSERT INTO ais_refinement_span VALUES(?1,?2,?3,?4,?5,?6,0,0,?7,?8)",
        params![
            version,
            sha,
            refinement_id,
            field,
            kind,
            text,
            seq_no,
            token_start
        ],
    )
    .expect("insert ais_refinement_span");
}

fn insert_link(
    conn: &Connection,
    version: &str,
    sha: &str,
    refinement_id: &str,
    doc_id: Option<&str>,
) {
    conn.execute(
        "INSERT INTO ais_refinement_link VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            version,
            sha,
            refinement_id,
            doc_id,
            "test-id",
            "test_name",
            1.0,
            "{}"
        ],
    )
    .expect("insert ais_refinement_link");
}

fn span(kind: &str, text: &str, token_start: Option<i64>) -> AisSpan {
    AisSpan {
        kind: Some(kind.to_owned()),
        text: Some(text.to_owned()),
        token_start,
        ..AisSpan::default()
    }
}

fn raw_test(test_id: &str, section_nr: &str, test_name: &str) -> ScasTest {
    ScasTest {
        test_id: Some(test_id.to_owned()),
        section_nr: Some(section_nr.to_owned()),
        test_name: Some(test_name.to_owned()),
        ..ScasTest::default()
    }
}

#[test]
fn field_order_and_labels_match_legacy() {
    assert_eq!(
        AIS_FIELD_ORDER,
        [
            "test_name",
            "threat_refs",
            "req_name",
            "req_ref",
            "req_desc",
            "purpose",
            "pre_conditions",
            "exec_steps",
            "exp_results",
            "evidence_form",
            "evidence_for",
            "preamble",
        ]
    );
    let labels = ais_field_labels();
    assert_eq!(labels.len(), 12);
    assert_eq!(ais_field_label("test_name"), "Test name");
    assert_eq!(ais_field_label("threat_refs"), "Threat reference");
    assert_eq!(ais_field_label("req_name"), "Requirement name");
    assert_eq!(ais_field_label("req_ref"), "Requirement reference");
    assert_eq!(ais_field_label("req_desc"), "Requirement description");
    assert_eq!(ais_field_label("purpose"), "Test purpose");
    assert_eq!(ais_field_label("pre_conditions"), "Pre-conditions");
    assert_eq!(ais_field_label("exec_steps"), "Execution steps");
    assert_eq!(ais_field_label("exp_results"), "Expected results");
    assert_eq!(ais_field_label("evidence_form"), "Evidence format");
    assert_eq!(ais_field_label("evidence_for"), "Evidence format");
    assert_eq!(ais_field_label("preamble"), "Preamble");
    assert_eq!(ais_field_label("unknown_field"), "unknown_field");
    assert_eq!(AIS_FIELD_LABELS.len(), 12);
}

#[test]
fn detail_fields_order_unknown_fields_and_skip_empty() {
    let (_dir, db) = setup_db(FULL_AIS_SCHEMA, |conn| {
        insert_ais_doc(conn, "1.0.0", "sha-1", "2026-01-01 00:00:00");
        insert_refinement(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            Some("10000"),
            "1.1",
            None,
            "Title",
            "18.0.0",
            "TC_A",
        );

        // Insert known/unknown fields in a deliberately non-canonical order.
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "z_unknown",
            None,
            None,
            Some("z"),
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "preamble",
            None,
            None,
            Some("Pre"),
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "evidence_form",
            None,
            None,
            Some("Form"),
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "purpose",
            Some("Base purpose"),
            Some("Refined purpose"),
            Some("Base refined purpose"),
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "test_name",
            Some("TC_A"),
            Some("TC_A"),
            Some("TC_A"),
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "evidence_for",
            None,
            None,
            Some("For"),
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "a_unknown",
            None,
            None,
            Some("a"),
        );
        // Empty plain text and no spans: skipped even with baseline/refined.
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "threat_refs",
            Some("Baseline threat"),
            Some("Refined threat"),
            None,
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "req_name",
            Some("Baseline req"),
            Some("Refined req"),
            Some(""),
        );
        // Whitespace-only plain text is truthy in legacy and is kept.
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "whitespace_field",
            None,
            None,
            Some("   "),
        );
        // Empty plain text but spans present: kept with empty HTML/tokens.
        insert_field(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "no_plain_with_span",
            Some("B"),
            Some("R"),
            Some(""),
        );
        insert_span(
            conn,
            "1.0.0",
            "sha-1",
            "R1",
            "no_plain_with_span",
            "strike",
            "x",
            1,
            Some(0),
        );
    });

    let details = ais_refinements_with_details(&db, None).expect("load details");
    assert_eq!(details.len(), 1);
    let detail = &details[0];
    assert_eq!(detail.refinement_id, "R1");
    assert_eq!(detail.doc_number, "10000");
    assert_eq!(detail.valid_as_of, "18.0.0");
    assert_eq!(detail.test_name, "TC_A");
    assert_eq!(detail.section_title, "Title");

    let fields: Vec<&AisDetailField> = detail.fields.iter().collect();
    let names: Vec<&str> = fields.iter().map(|field| field.field.as_str()).collect();
    assert_eq!(
        names,
        [
            "test_name",
            "purpose",
            "evidence_form",
            "evidence_for",
            "preamble",
            "a_unknown",
            "no_plain_with_span",
            "whitespace_field",
            "z_unknown",
        ]
    );
    let labels: Vec<&str> = fields.iter().map(|field| field.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Test name",
            "Test purpose",
            "Evidence format",
            "Evidence format",
            "Preamble",
            "a_unknown",
            "no_plain_with_span",
            "whitespace_field",
            "z_unknown",
        ]
    );

    let purpose = fields
        .iter()
        .find(|field| field.field == "purpose")
        .expect("purpose field");
    assert_eq!(purpose.baseline_text, "Base purpose");
    assert_eq!(purpose.refined_text, "Refined purpose");
    assert_eq!(purpose.plain_text, "Base refined purpose");
    assert_eq!(purpose.html, "Base refined purpose");

    let no_plain = fields
        .iter()
        .find(|field| field.field == "no_plain_with_span")
        .expect("field with spans only");
    assert_eq!(no_plain.plain_text, "");
    assert_eq!(no_plain.baseline_text, "B");
    assert_eq!(no_plain.refined_text, "R");
    assert_eq!(no_plain.spans.len(), 1);
    assert!(no_plain.tokens.is_empty());
    assert_eq!(no_plain.html, "");

    let whitespace = fields
        .iter()
        .find(|field| field.field == "whitespace_field")
        .expect("whitespace field");
    assert_eq!(whitespace.html, "");
    assert!(whitespace.tokens.is_empty());
}

#[test]
fn build_detail_field_requires_plain_text_or_spans() {
    let empty_rows = glue_scas::AisField {
        refinement_id: Some("R".to_owned()),
        field: Some("purpose".to_owned()),
        baseline_text: Some("old".to_owned()),
        refined_text: Some("new".to_owned()),
        plain_text: None,
    };
    assert!(build_ais_detail_field(&empty_rows, Vec::new()).is_none());

    let with_span = build_ais_detail_field(&empty_rows, vec![span("strike", "old", None)])
        .expect("spans keep field");
    assert_eq!(with_span.plain_text, "");
    assert_eq!(with_span.html, "");
    assert_eq!(with_span.spans.len(), 1);
}

#[test]
fn span_marking_strike_underline_structure_and_html() {
    let spans = vec![
        span("strike", "old", Some(0)),
        span("underline", "new", Some(2)),
    ];
    let html = ais_field_html("old stuff new", &spans);
    assert_eq!(
        html,
        r#"<del class="ais-del">old</del> stuff <ins class="ais-ins">new</ins>"#
    );
    assert_eq!(
        ais_field_tokens("old stuff new", &spans),
        vec![
            TokenSegment {
                text: "old".to_owned(),
                kind: Some(SpanKind::Strike),
            },
            TokenSegment {
                text: "stuff".to_owned(),
                kind: None,
            },
            TokenSegment {
                text: "new".to_owned(),
                kind: Some(SpanKind::Underline),
            },
        ]
    );

    assert_eq!(
        ais_field_html("only old", &[span("strike", "old", None)]),
        r#"only <del class="ais-del">old</del>"#
    );
    assert_eq!(
        ais_field_html("only new", &[span("underline", "new", None)]),
        r#"only <ins class="ais-ins">new</ins>"#
    );
    assert_eq!(SpanKind::from_db_kind(Some("strike")), SpanKind::Strike);
    assert_eq!(
        SpanKind::from_db_kind(Some("underline")),
        SpanKind::Underline
    );
    assert_eq!(SpanKind::from_db_kind(Some("other")), SpanKind::Other);
    assert_eq!(SpanKind::from_db_kind(None), SpanKind::Other);
    assert!(SpanKind::Strike.is_strike());
    assert!(!SpanKind::Underline.is_strike());
}

#[test]
fn span_marking_repeated_tokens_and_token_start() {
    let span_with_start = vec![span("strike", "foo", Some(2))];
    assert_eq!(
        ais_field_html("foo bar foo", &span_with_start),
        r#"foo bar <del class="ais-del">foo</del>"#
    );
    assert_eq!(
        ais_field_tokens("foo bar foo", &span_with_start),
        vec![
            TokenSegment {
                text: "foo bar".to_owned(),
                kind: None,
            },
            TokenSegment {
                text: "foo".to_owned(),
                kind: Some(SpanKind::Strike),
            },
        ]
    );

    // Missing token_start falls back to the first occurrence.
    let no_start = vec![span("strike", "foo", None)];
    assert_eq!(
        ais_field_html("foo bar foo", &no_start),
        r#"<del class="ais-del">foo</del> bar foo"#
    );

    // Out-of-range token_start also falls back to the first occurrence.
    for bad_start in [Some(99), Some(-1)] {
        let spans = vec![span("strike", "foo", bad_start)];
        assert_eq!(
            ais_field_html("foo bar foo", &spans),
            r#"<del class="ais-del">foo</del> bar foo"#
        );
    }

    // In-range token_start whose token does not match scans from zero.
    let wrong_start = vec![span("underline", "foo", Some(1))];
    assert_eq!(
        ais_field_html("foo bar foo", &wrong_start),
        r#"<ins class="ais-ins">foo</ins> bar foo"#
    );
}

#[test]
fn span_marking_overlap_first_wins_and_contiguous_runs() {
    let overlaps = vec![
        span("strike", "a b", Some(0)),
        span("underline", "b c", Some(1)),
        span("underline", "c", Some(2)),
    ];
    assert_eq!(
        ais_field_html("a b c", &overlaps),
        r#"<del class="ais-del">a b</del> <ins class="ais-ins">c</ins>"#
    );
    assert_eq!(
        ais_field_tokens("a b c", &overlaps),
        vec![
            TokenSegment {
                text: "a b".to_owned(),
                kind: Some(SpanKind::Strike),
            },
            TokenSegment {
                text: "c".to_owned(),
                kind: Some(SpanKind::Underline),
            },
        ]
    );

    // A later span cannot overwrite already marked tokens.
    let duplicate = vec![
        span("strike", "x", Some(0)),
        span("underline", "x", Some(0)),
    ];
    assert_eq!(
        ais_field_html("x y", &duplicate),
        r#"<del class="ais-del">x</del> y"#
    );

    // Adjacent strike spans merge into one <del> run.
    let adjacent = vec![
        span("strike", "a", Some(0)),
        span("strike", "b", Some(1)),
        span("underline", "c", Some(2)),
    ];
    assert_eq!(
        ais_field_html("a b c d", &adjacent),
        r#"<del class="ais-del">a b</del> <ins class="ais-ins">c</ins> d"#
    );

    // Adjacent different ins kinds still form one legacy <ins> run.
    let mixed_ins = vec![
        span("underline", "a", Some(0)),
        span("highlight", "b", Some(1)),
        span("underline", "c", Some(2)),
    ];
    assert_eq!(
        ais_field_html("a b c", &mixed_ins),
        r#"<ins class="ais-ins">a b c</ins>"#
    );
    assert_eq!(
        ais_field_tokens("a b c", &mixed_ins),
        vec![
            TokenSegment {
                text: "a".to_owned(),
                kind: Some(SpanKind::Underline),
            },
            TokenSegment {
                text: "b".to_owned(),
                kind: Some(SpanKind::Other),
            },
            TokenSegment {
                text: "c".to_owned(),
                kind: Some(SpanKind::Underline),
            },
        ]
    );
}

#[test]
fn span_marking_escapes_html_like_python_html_escape() {
    let spans = vec![
        span("strike", "old", Some(0)),
        span("underline", "new", Some(5)),
    ];
    assert_eq!(
        ais_field_html(r#"old <tag> & "q" 's' new"#, &spans),
        r#"<del class="ais-del">old</del> &lt;tag&gt; &amp; &quot;q&quot; &#x27;s&#x27; <ins class="ais-ins">new</ins>"#
    );

    let marked_special = vec![span("strike", "<bad>", Some(0))];
    assert_eq!(
        ais_field_html("<bad> ok", &marked_special),
        r#"<del class="ais-del">&lt;bad&gt;</del> ok"#
    );

    let marked_multi = vec![span("underline", "<a> &", None)];
    assert_eq!(
        ais_field_html("<a> & <b>", &marked_multi),
        r#"<ins class="ais-ins">&lt;a&gt; &amp;</ins> &lt;b&gt;"#
    );
}

#[test]
fn span_marking_multiword_missing_text_and_unknown_kinds() {
    let multiword = vec![span("underline", "two   three", None)];
    assert_eq!(
        ais_field_html("one two three four", &multiword),
        r#"one <ins class="ais-ins">two three</ins> four"#
    );
    assert_eq!(
        ais_field_tokens("one two three four", &multiword),
        vec![
            TokenSegment {
                text: "one".to_owned(),
                kind: None,
            },
            TokenSegment {
                text: "two three".to_owned(),
                kind: Some(SpanKind::Underline),
            },
            TokenSegment {
                text: "four".to_owned(),
                kind: None,
            },
        ]
    );

    // Span text absent/empty or longer than the plain text is ignored.
    let empty_text = vec![span("strike", "", Some(0))];
    assert_eq!(ais_field_html("one two", &empty_text), "one two");
    let none_text = vec![AisSpan {
        kind: Some("strike".to_owned()),
        text: None,
        token_start: Some(0),
        ..AisSpan::default()
    }];
    assert_eq!(ais_field_html("one two", &none_text), "one two");
    let too_long = vec![span("strike", "one two three", Some(0))];
    assert_eq!(ais_field_html("one two", &too_long), "one two");

    // Unknown / missing kinds render as <ins>.
    for raw_kind in [Some("highlight"), Some(""), None] {
        let spans = vec![AisSpan {
            kind: raw_kind.map(str::to_owned),
            text: Some("a".to_owned()),
            token_start: Some(0),
            ..AisSpan::default()
        }];
        assert_eq!(
            ais_field_html("a b", &spans),
            r#"<ins class="ais-ins">a</ins> b"#
        );
        assert_eq!(
            ais_field_tokens("a b", &spans)[0].kind,
            Some(SpanKind::Other)
        );
    }

    // Empty/whitespace plain text always yields empty tokens/HTML.
    assert_eq!(ais_field_html("", &[span("strike", "x", None)]), "");
    assert_eq!(ais_field_html(" \t\n ", &[span("strike", "x", None)]), "");
    assert!(ais_field_tokens("   ", &[span("strike", "x", None)]).is_empty());
}

#[test]
fn latest_version_uses_ingested_at_then_sha_and_excludes_old_rows() {
    let (_dir, db) = setup_db(FULL_AIS_SCHEMA, |conn| {
        insert_ais_doc(conn, "1.0.0", "sha-old", "2020-01-01 00:00:00");
        insert_ais_doc(conn, "2.9.0", "sha-mid", "2026-02-01 00:00:00");
        // Lower version number but ingested later: wins by ingested_at DESC.
        insert_ais_doc(conn, "2.1.1", "sha-new", "2026-03-01 00:00:00");

        insert_refinement(
            conn,
            "2.1.1",
            "sha-new",
            "R1",
            Some("10000"),
            "1.1",
            None,
            "Title",
            "18.0.0",
            "TC_A",
        );
        insert_refinement(
            conn,
            "2.1.1",
            "sha-stale",
            "R_SHA_STALE",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC_A",
        );
        insert_refinement(
            conn,
            "2.9.0",
            "sha-mid",
            "R_MID",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC_A",
        );
        insert_refinement(
            conn,
            "1.0.0",
            "sha-old",
            "R1",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC_A",
        );

        insert_field(
            conn,
            "2.1.1",
            "sha-new",
            "R1",
            "purpose",
            None,
            None,
            Some("old new"),
        );
        insert_span(
            conn,
            "2.1.1",
            "sha-new",
            "R1",
            "purpose",
            "strike",
            "old",
            1,
            Some(0),
        );
        insert_field(
            conn,
            "1.0.0",
            "sha-old",
            "R1",
            "purpose",
            None,
            None,
            Some("old"),
        );
        insert_span(
            conn,
            "1.0.0",
            "sha-old",
            "R1",
            "purpose",
            "strike",
            "old",
            1,
            Some(0),
        );

        insert_link(conn, "2.1.1", "sha-new", "R1", Some("10000-b00"));
        insert_link(conn, "1.0.0", "sha-old", "R1", Some("10000-a00"));
        insert_link(conn, "2.9.0", "sha-mid", "R_MID", Some("10000-c00"));
        insert_link(conn, "2.1.1", "sha-stale", "R_SHA_STALE", Some("10000-b00"));
    });

    assert_eq!(
        db.latest_ais_version(),
        Some(("2.1.1".to_owned(), Some("sha-new".to_owned())))
    );

    let by_doc = ais_by_doc_number(&db).expect("by doc");
    assert_eq!(by_doc.len(), 1);
    let refinements = &by_doc["10000"];
    assert_eq!(refinements.len(), 1);
    assert_eq!(refinements[0].refinement_id(), "R1");
    assert_eq!(refinements[0].ais_version.as_deref(), Some("2.1.1"));
    assert_eq!(refinements[0].sha256.as_deref(), Some("sha-new"));

    let links = ais_links_by_refinement(&db).expect("links");
    assert_eq!(links.len(), 1);
    assert_eq!(links["R1"], "10000-b00");

    let details = ais_refinements_with_details(&db, None).expect("details");
    assert_eq!(details.len(), 1);
    assert_eq!(details[0].refinement_id, "R1");
    assert_eq!(details[0].link_doc_id.as_deref(), Some("10000-b00"));
    assert_eq!(details[0].fields.len(), 1);
    assert_eq!(
        details[0].fields[0].html,
        r#"<del class="ais-del">old</del> new"#
    );

    let summary = ais_doc_summary(&db, "10000").expect("summary");
    assert_eq!(summary.ais_version.as_deref(), Some("2.1.1"));
    assert_eq!(summary.sha256.as_deref(), Some("sha-new"));
    assert_eq!(summary.refinement_ids(), vec!["R1"]);
    assert!(!summary.is_empty());

    let dotted = ais_doc_summary(&db, "10.000").expect("dotted summary");
    assert_eq!(dotted.refinement_ids(), vec!["R1"]);

    let empty_summary = ais_doc_summary(&db, "20000").expect("empty summary");
    assert!(empty_summary.is_empty());
    assert_eq!(empty_summary.ais_version.as_deref(), Some("2.1.1"));

    // Explicit older version/sha selection still works.
    let old =
        ais_refinements_with_details(&db, Some(("1.0.0", Some("sha-old")))).expect("old details");
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].link_doc_id.as_deref(), Some("10000-a00"));
    assert_eq!(old[0].fields[0].html, r#"<del class="ais-del">old</del>"#);
}

#[test]
fn partial_schema_without_optional_columns_still_works() {
    let (_dir, db) = setup_db(PARTIAL_AIS_SCHEMA, |conn| {
        // No ingested_at column: legacy orders by ais_version DESC.
        conn.execute(
            "INSERT INTO ais_doc VALUES(?1,?2,?3,?4)",
            params!["1.0", "01.01.2026", "old.pdf", "sha-1"],
        )
        .expect("insert old ais_doc");
        conn.execute(
            "INSERT INTO ais_doc VALUES(?1,?2,?3,?4)",
            params!["2.0", "01.09.2026", "new.pdf", "sha-2"],
        )
        .expect("insert new ais_doc");

        insert_refinement(
            conn,
            "2.0",
            "sha-2",
            "R2",
            Some("10.000"),
            "1.1",
            None,
            "",
            "",
            "TC_A",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha-1",
            "R1",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC_A",
        );

        insert_field(
            conn,
            "2.0",
            "sha-2",
            "R2",
            "purpose",
            None,
            None,
            Some("alpha beta alpha"),
        );
        // token_start column absent in the partial schema.
        conn.execute(
            "INSERT INTO ais_refinement_span(ais_version, sha256, refinement_id, field, \
             kind, text, baseline_start, baseline_end, seq_no) VALUES(?1,?2,?3,?4,?5,?6,0,0,?7)",
            params!["2.0", "sha-2", "R2", "purpose", "strike", "alpha", 1],
        )
        .expect("insert partial span");
        // field_ratios column absent in the partial schema.
        conn.execute(
            "INSERT INTO ais_refinement_link(ais_version, sha256, refinement_id, doc_id, \
             test_id, match_method, match_ratio) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params!["2.0", "sha-2", "R2", "10000-b00", "test-id", "section", 0.8],
        )
        .expect("insert partial link");
    });

    assert_eq!(
        db.latest_ais_version(),
        Some(("2.0".to_owned(), Some("sha-2".to_owned())))
    );
    let details = ais_refinements_with_details(&db, None).expect("partial details");
    assert_eq!(details.len(), 1);
    let detail = &details[0];
    assert_eq!(detail.refinement_id, "R2");
    assert_eq!(detail.doc_number, "10.000");
    assert_eq!(detail.link_doc_id.as_deref(), Some("10000-b00"));
    let purpose = &detail.fields[0];
    assert_eq!(purpose.spans.len(), 1);
    assert_eq!(purpose.spans[0].token_start, None);
    assert_eq!(
        purpose.html,
        r#"<del class="ais-del">alpha</del> beta alpha"#
    );

    let links = ais_links_by_refinement(&db).expect("partial links");
    assert_eq!(links["R2"], "10000-b00");

    let attached = attach_refinements_to_tests(&[raw_test("test-a", "1.1", "TC_A")], "10000", &db)
        .expect("partial attach");
    assert_eq!(attached["test-a"].len(), 1);
    assert_eq!(attached["test-a"][0].refinement_id, "R2");
}

#[test]
fn refinement_table_only_database_falls_back_for_latest_version() {
    let schema = r#"
CREATE TABLE ais_refinement(
    ais_version, sha256, refinement_id, doc_number, section_nr, occurrence,
    section_title, valid_as_of, test_name
);
CREATE TABLE ais_refinement_field(
    ais_version, sha256, refinement_id, field, baseline_text, refined_text,
    plain_text
);
"#;
    let (_dir, db) = setup_db(schema, |conn| {
        insert_refinement(
            conn,
            "1.0",
            "sha-1",
            "R1",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC",
        );
        insert_refinement(
            conn,
            "2.0",
            "sha-2",
            "R2",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC",
        );
        conn.execute(
            "INSERT INTO ais_refinement_field VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                "2.0",
                "sha-2",
                "R2",
                "purpose",
                None::<&str>,
                None::<&str>,
                "latest"
            ],
        )
        .expect("insert field");
    });

    assert_eq!(
        db.latest_ais_version(),
        Some(("2.0".to_owned(), Some("sha-2".to_owned())))
    );
    let details = ais_refinements_with_details(&db, None).expect("details");
    assert_eq!(details.len(), 1);
    assert_eq!(details[0].refinement_id, "R2");
    assert_eq!(details[0].fields[0].html, "latest");
}

#[test]
fn no_ais_tables_return_empty_results() {
    let (_dir, db) = setup_db("", |conn| {
        conn.execute(
            "INSERT INTO doc VALUES('10000-a00','10000','TestNF',17,0,0)",
            [],
        )
        .expect("insert doc");
        conn.execute(
            "INSERT INTO test VALUES('test-a','1.1','Alpha','TR 33.926','TC_A',\
             'Req','TS 33.501','Desc','Purpose','Pre','Steps','Expected','Evidence')",
            [],
        )
        .expect("insert test");
        conn.execute("INSERT INTO test_to_doc VALUES('10000-a00','test-a')", [])
            .expect("link test");
    });

    assert!(db.latest_ais_version().is_none());
    assert!(ais_by_doc_number(&db).expect("by doc").is_empty());
    assert!(ais_links_by_refinement(&db).expect("links").is_empty());
    assert!(ais_refinements_with_details(&db, None)
        .expect("details")
        .is_empty());
    assert!(ais_refinements_with_details(&db, Some(("1.0", None)))
        .expect("explicit details")
        .is_empty());
    assert!(ais_refinements_with_details_for_doc(&db, "10000")
        .expect("doc details")
        .is_empty());

    let summary = ais_doc_summary(&db, "10000").expect("summary");
    assert!(summary.is_empty());
    assert_eq!(summary.ais_version, None);
    assert_eq!(summary.sha256, None);

    let attached = attach_refinements_to_tests(&[raw_test("test-a", "1.1", "TC_A")], "10000", &db)
        .expect("attach");
    assert_eq!(attached.len(), 1);
    assert!(attached["test-a"].is_empty());

    let empty = &attached["test-a"];
    assert!(!has_ais(empty));
    assert!(!ais_only(empty, empty));
    assert!(!pair_has_ais(empty, empty));

    // Empty doc number is handled without error.
    assert!(ais_doc_summary(&db, "").expect("empty doc").is_empty());
    let attached_empty_doc =
        attach_refinements_to_tests(&[raw_test("test-a", "1.1", "TC_A")], "", &db)
            .expect("attach empty doc");
    assert!(attached_empty_doc["test-a"].is_empty());

    // Edition wrapper also yields empty attachment lists.
    let edition = load_edition(&db, "10000-a00")
        .expect("load edition")
        .expect("edition exists");
    let with_ais = attach_ais_to_edition(&edition, &db).expect("edition AIS");
    assert!(!with_ais.has_ais());
    assert!(with_ais.refinements_for_test("test-a").is_empty());
}

#[test]
fn details_ordering_links_missing_fields_and_summary() {
    let (_dir, db) = setup_db(FULL_AIS_SCHEMA, |conn| {
        insert_ais_doc(conn, "1.0", "sha", "2026-01-01 00:00:00");
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_b",
            Some("10000"),
            "1.2",
            None,
            "",
            "",
            "TC_B",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_a",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC_A",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_empty",
            Some("10000"),
            "1.3",
            None,
            "",
            "",
            "TC_C",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_other_doc",
            Some("20000"),
            "2.1",
            None,
            "",
            "",
            "TC_D",
        );

        insert_field(
            conn,
            "1.0",
            "sha",
            "R_a",
            "purpose",
            Some("base"),
            Some("refined"),
            Some("a b c"),
        );
        // Insert spans out of seq_no order: details must return seq_no order.
        insert_span(
            conn,
            "1.0",
            "sha",
            "R_a",
            "purpose",
            "underline",
            "c",
            2,
            Some(2),
        );
        insert_span(
            conn,
            "1.0",
            "sha",
            "R_a",
            "purpose",
            "strike",
            "a",
            1,
            Some(0),
        );

        insert_link(conn, "1.0", "sha", "R_a", Some("10000-b00"));
        insert_link(conn, "1.0", "sha", "R_b", None);
        insert_link(conn, "1.0", "sha", "", Some("10000-a00"));
    });

    let details = ais_refinements_with_details(&db, None).expect("details");
    let ids: Vec<&str> = details
        .iter()
        .map(|detail| detail.refinement_id.as_str())
        .collect();
    assert_eq!(ids, vec!["R_a", "R_b", "R_empty", "R_other_doc"]);

    let r_a = &details[0];
    assert_eq!(r_a.link_doc_id.as_deref(), Some("10000-b00"));
    assert_eq!(r_a.fields.len(), 1);
    let field = &r_a.fields[0];
    assert_eq!(field.baseline_text, "base");
    assert_eq!(field.refined_text, "refined");
    assert_eq!(field.plain_text, "a b c");
    let span_kinds: Vec<Option<&str>> = field
        .spans
        .iter()
        .map(|span| span.kind.as_deref())
        .collect();
    assert_eq!(span_kinds, vec![Some("strike"), Some("underline")]);
    assert_eq!(
        field.html,
        r#"<del class="ais-del">a</del> b <ins class="ais-ins">c</ins>"#
    );

    let r_b = &details[1];
    assert_eq!(r_b.link_doc_id, None);
    assert!(r_b.fields.is_empty());

    let r_empty = &details[2];
    assert_eq!(r_empty.link_doc_id, None);
    assert!(r_empty.fields.is_empty());

    let links = ais_links_by_refinement(&db).expect("links");
    assert_eq!(links.get("R_a").map(String::as_str), Some("10000-b00"));
    assert_eq!(links.get("R_b").map(String::as_str), Some(""));
    assert!(!links.contains_key(""));
    assert!(!links.contains_key("R_empty"));

    let summary = ais_doc_summary(&db, "10000").expect("summary");
    assert_eq!(summary.refinement_ids(), vec!["R_a", "R_b", "R_empty"]);

    let by_doc = ais_by_doc_number(&db).expect("by doc");
    assert_eq!(by_doc.len(), 2);
    let doc_ids: Vec<&str> = by_doc["10000"]
        .iter()
        .map(|refinement| refinement.refinement_id())
        .collect();
    assert_eq!(doc_ids, vec!["R_a", "R_b", "R_empty"]);
    assert_eq!(by_doc["20000"][0].refinement_id(), "R_other_doc");
}

#[test]
fn attach_name_match_precedes_section_and_is_normalized() {
    let (_dir, db) = setup_db(FULL_AIS_SCHEMA, |conn| {
        insert_ais_doc(conn, "1.0", "sha", "2026-01-01 00:00:00");
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_name_b",
            Some("10000"),
            "9.9",
            None,
            "",
            "",
            "TC_ALPHA",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_name_a",
            Some("10000"),
            "9.8",
            None,
            "",
            "",
            " t c _ alpha ",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_sec",
            Some("10000"),
            "1.1",
            None,
            "",
            "",
            "TC_OTHER",
        );
        insert_field(
            conn,
            "1.0",
            "sha",
            "R_name_a",
            "purpose",
            None,
            None,
            Some("old new"),
        );
        insert_span(
            conn,
            "1.0",
            "sha",
            "R_name_a",
            "purpose",
            "strike",
            "old",
            1,
            Some(0),
        );
        insert_link(conn, "1.0", "sha", "R_name_a", Some("10000-b00"));
    });

    let tests = vec![
        raw_test("t1", "1.1", " tc_alpha "),
        raw_test("t2", "9.9", "TC_OTHER"),
        raw_test("t3", "9.9", "TC_UNKNOWN"),
        raw_test("t4", "1.1", ""),
        raw_test("t5", "1.1", "   "),
    ];
    let attached = attach_refinements_to_tests(&tests, "10000", &db).expect("attach");

    // Name matches win and ignore the section candidate R_sec.
    let t1: Vec<&str> = attached["t1"]
        .iter()
        .map(|refinement| refinement.refinement_id.as_str())
        .collect();
    assert_eq!(t1, vec!["R_name_a", "R_name_b"]);
    let first = &attached["t1"][0];
    assert_eq!(first.link_doc_id.as_deref(), Some("10000-b00"));
    assert_eq!(first.fields.len(), 1);
    assert_eq!(
        first.fields[0].html,
        r#"<del class="ais-del">old</del> new"#
    );

    // A matching name (R_sec) suppresses section candidates (R_name_b).
    let t2: Vec<&str> = attached["t2"]
        .iter()
        .map(|refinement| refinement.refinement_id.as_str())
        .collect();
    assert_eq!(t2, vec!["R_sec"]);

    // A differing test_name falls back to section matching.
    let t3: Vec<&str> = attached["t3"]
        .iter()
        .map(|refinement| refinement.refinement_id.as_str())
        .collect();
    assert_eq!(t3, vec!["R_name_b"]);

    for test_id in ["t4", "t5"] {
        let ids: Vec<&str> = attached[test_id]
            .iter()
            .map(|refinement| refinement.refinement_id.as_str())
            .collect();
        assert_eq!(ids, vec!["R_sec"]);
    }
}

#[test]
fn attach_section_occurrence_rules() {
    let (_dir, db) = setup_db(FULL_AIS_SCHEMA, |conn| {
        insert_ais_doc(conn, "1.0", "sha", "2026-01-01 00:00:00");
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_occ_none",
            Some("10000"),
            "4.1",
            None,
            "",
            "",
            "OTHER1",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_occ_two",
            Some("10000"),
            "4.1",
            Some(2),
            "",
            "",
            "OTHER2",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_occ_one",
            Some("10000"),
            "4.1",
            Some(1),
            "",
            "",
            "OTHER3",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_suffix_two",
            Some("10000"),
            "4.1(2)",
            None,
            "",
            "",
            "OTHER4",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_suffix_one",
            Some("10000"),
            "4.1(1)",
            None,
            "",
            "",
            "OTHER5",
        );
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_override",
            Some("10000"),
            "4.2(1)",
            Some(3),
            "",
            "",
            "OTHER6",
        );
    });

    let tests = vec![
        raw_test("plain", "4.1", "TC_X"),
        raw_test("two", "4.1(2)", "TC_X"),
        raw_test("one", "4.1(1)", "TC_X"),
        raw_test("override_three", "4.2(3)", "TC_X"),
        raw_test("override_one", "4.2(1)", "TC_X"),
    ];
    let attached = attach_refinements_to_tests(&tests, "10000", &db).expect("attach");

    let ids = |test_id: &str| -> Vec<String> {
        attached[test_id]
            .iter()
            .map(|refinement| refinement.refinement_id.clone())
            .collect()
    };

    // Plain test section matches missing occurrence, explicit 1, and suffix (1).
    assert_eq!(
        ids("plain"),
        vec!["R_occ_none", "R_occ_one", "R_suffix_one"]
    );
    // 4.1(2) matches only occurrence 2; missing occurrence means first, not 2.
    assert_eq!(ids("two"), vec!["R_occ_two", "R_suffix_two"]);
    // 4.1(1) also matches missing occurrence (missing denotes first).
    assert_eq!(ids("one"), vec!["R_occ_none", "R_occ_one", "R_suffix_one"]);
    // Explicit refinement occurrence overrides a suffix in section_nr.
    assert_eq!(ids("override_three"), vec!["R_override"]);
    assert!(ids("override_one").is_empty());
}

#[test]
fn attach_normalizes_doc_number_and_handles_null_doc_number() {
    let (_dir, db) = setup_db(FULL_AIS_SCHEMA, |conn| {
        insert_ais_doc(conn, "1.0", "sha", "2026-01-01 00:00:00");
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R_dotted",
            Some("33.117"),
            "1.1",
            None,
            "",
            "",
            "TC_A",
        );
        insert_refinement(
            conn, "1.0", "sha", "R_orphan", None, "1.1", None, "", "", "TC_A",
        );
    });

    let by_doc = ais_by_doc_number(&db).expect("by doc");
    assert_eq!(by_doc.len(), 2);
    assert_eq!(by_doc["33117"][0].refinement_id(), "R_dotted");
    assert_eq!(by_doc[""][0].refinement_id(), "R_orphan");

    for doc_number in ["33117", "33.117", " 33.117 "] {
        let attached =
            attach_refinements_to_tests(&[raw_test("test-a", "1.1", "TC_A")], doc_number, &db)
                .expect("attach");
        let ids: Vec<&str> = attached["test-a"]
            .iter()
            .map(|refinement| refinement.refinement_id.as_str())
            .collect();
        assert_eq!(ids, vec!["R_dotted"], "doc_number={doc_number:?}");
    }

    let no_match = attach_refinements_to_tests(&[raw_test("test-a", "1.1", "TC_A")], "20000", &db)
        .expect("attach no match");
    assert_eq!(no_match.len(), 1);
    assert!(no_match["test-a"].is_empty());

    let dotted_summary = ais_doc_summary(&db, "33117").expect("dotted summary");
    assert_eq!(dotted_summary.refinement_ids(), vec!["R_dotted"]);
    assert!(ais_doc_summary(&db, "20000")
        .expect("no match summary")
        .is_empty());
}

#[test]
fn attach_to_edition_and_ais_only_predicate() {
    let (_dir, db) = setup_db(FULL_AIS_SCHEMA, |conn| {
        conn.execute(
            "INSERT INTO doc VALUES('10000-a00','10000','TestNF',17,0,0)",
            [],
        )
        .expect("insert doc");
        conn.execute(
            "INSERT INTO test VALUES('test-a','1.1','Alpha','TR 33.926','TC_A',\
             'Req','TS 33.501','Desc','Purpose','Pre','Steps','Expected','Evidence')",
            [],
        )
        .expect("insert test");
        conn.execute("INSERT INTO test_to_doc VALUES('10000-a00','test-a')", [])
            .expect("link test");

        insert_ais_doc(conn, "1.0", "sha", "2026-01-01 00:00:00");
        insert_refinement(
            conn,
            "1.0",
            "sha",
            "R1",
            Some("10.000"),
            "1.1",
            None,
            "Alpha",
            "18.0.0",
            "TC_A",
        );
        insert_field(
            conn,
            "1.0",
            "sha",
            "R1",
            "purpose",
            None,
            None,
            Some("old new"),
        );
        insert_span(
            conn,
            "1.0",
            "sha",
            "R1",
            "purpose",
            "strike",
            "old",
            1,
            Some(0),
        );
        insert_span(
            conn,
            "1.0",
            "sha",
            "R1",
            "purpose",
            "underline",
            "new",
            2,
            Some(1),
        );
        insert_link(conn, "1.0", "sha", "R1", Some("10000-a00"));
    });

    let edition = load_edition(&db, "10000-a00")
        .expect("load edition")
        .expect("edition exists");
    let with_ais = attach_ais_to_edition(&edition, &db).expect("attach edition");
    assert_eq!(with_ais.edition.doc_id(), "10000-a00");
    assert!(with_ais.has_ais());
    assert_eq!(with_ais.refinements_by_test_id.len(), 1);

    let attached = with_ais.refinements_for_test("test-a");
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].refinement_id, "R1");
    assert_eq!(attached[0].valid_as_of, "18.0.0");
    assert_eq!(attached[0].link_doc_id.as_deref(), Some("10000-a00"));
    assert_eq!(
        attached[0].fields[0].html,
        r#"<del class="ais-del">old</del> <ins class="ais-ins">new</ins>"#
    );
    assert!(with_ais.refinements_for_test("missing-test").is_empty());

    let empty: &[AttachedAisRefinement] = &[];
    assert!(has_ais(attached));
    assert!(!has_ais(empty));
    assert!(ais_only(empty, attached));
    assert!(ais_only(attached, empty));
    assert!(!ais_only(empty, empty));
    assert!(pair_has_ais(empty, attached));
    assert!(!pair_has_ais(empty, empty));
}
