//! AIS N2 extraction, schema migration, storage and linking tests (S3-07).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use glue_scas::ais_ingest::{
    db_doc_number, doc_exists, doc_id_to_version, dotted_doc_number, earliest_doc_id,
    ensure_ais_schema, field_ratios_json, find_test_in_doc, ingest_ais_ir, ingest_ais_pdf,
    is_truncated_refinement, latest_doc_id, link_refinement, normalise_for_compare, parse_ais_ir,
    parse_ais_pdf, parse_refinement_id, sequence_ratio, store_refinements, tests_in_doc,
    version_to_doc_id, version_tuple, AisExtractionSpan, AisFieldExtraction, AisIngestError,
    AisRefinementExtraction, IngestedAis, ParsedAis, StoredAisLink,
};
use glue_scas::{DocumentIr, PositionedToken, RulingLine, RulingMark};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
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

struct IrBuilder {
    tokens: Vec<PositionedToken>,
    rulings: Vec<RulingLine>,
    y: f64,
}

impl IrBuilder {
    fn new() -> Self {
        Self {
            tokens: Vec::new(),
            rulings: Vec::new(),
            y: 760.0,
        }
    }

    fn push_line(&mut self, segments: &[(&str, Option<RulingMark>)]) {
        let y = self.y;
        let height = 11.0;
        let mut x = 72.0;
        for (text, mark) in segments {
            if text.is_empty() {
                continue;
            }
            let width = text.chars().count() as f64 * 5.5;
            self.tokens.push(PositionedToken {
                text: (*text).to_owned(),
                x,
                y,
                width,
                height,
                page: 1,
                font: Some("Times-Roman".to_owned()),
                font_size: Some(11.0),
                mark: None,
            });
            if let Some(kind) = mark {
                let ruling_y = match kind {
                    RulingMark::Strike => y + 0.5 * height,
                    RulingMark::Underline => y + 0.1 * height,
                };
                self.rulings.push(RulingLine {
                    x1: x,
                    y1: ruling_y,
                    x2: x + width,
                    y2: ruling_y,
                    page: 1,
                });
            }
            x += width;
        }
        self.y -= 22.0;
    }

    fn plain(&mut self, text: &str) {
        self.push_line(&[(text, None)]);
    }

    fn build(self) -> DocumentIr {
        let mut ir = DocumentIr::new();
        ir.metadata.page_count = 1;
        ir.tokens = self.tokens;
        ir.rulings = self.rulings;
        ir
    }
}

/// Synthetic complete AIS N2 document mirroring the legacy `make_ais_pdf`
/// fixture: two refinements, struck/underlined preamble and purpose spans,
/// occurrence suffix and a truncated second refinement.
fn complete_ir() -> DocumentIr {
    let mut builder = IrBuilder::new();
    builder.plain("AIS-N2 Version 9.9 vom 01.01.2030");
    builder.plain("2.3 SCAS refinements");
    builder.plain("2.3.1 TS 33.999 (Fictional)");

    builder.plain("2.3.1.1 Refinement ID R_33.999_4.2.9.1");
    builder.plain("Section 4.2.9.1 Fancy things");
    builder.plain("Valid as of SCAS version: 19.1.0");
    builder.plain("Test case:");
    builder.push_line(&[
        ("NOTE: the ", None),
        ("original applicability note", Some(RulingMark::Strike)),
        (".", None),
    ]);
    builder.push_line(&[
        ("NOTE: the ", None),
        ("refined applicability note", Some(RulingMark::Underline)),
        (".", None),
    ]);
    builder.plain("Test Name: TC_FANCY");
    builder.plain("Purpose:");
    builder.push_line(&[
        ("Verify the ", None),
        ("old thing", Some(RulingMark::Strike)),
        (" works and the ", None),
        ("extra thing helps", Some(RulingMark::Underline)),
        (".", None),
    ]);
    builder.plain("Pre-Conditions: None.");
    builder.plain("Execution Steps: 1) Do the step.");
    builder.plain("Expected Results: It works.");
    builder.plain("Expected format of evidence: Screenshot.");

    builder.plain("2.3.1.2 Refinement ID R_33.999_4.2.9.2_2");
    builder.plain("Section 4.2.9.2 Other things");
    builder.plain("Valid as of SCAS version: 19.1.0");
    builder.plain("Test Name: TC_OTHER");
    builder.plain("Purpose:");
    builder.push_line(&[
        ("Verify the ", None),
        ("other old thing", Some(RulingMark::Strike)),
        (".", None),
    ]);
    builder.plain("Execution Steps:");
    builder.plain("1) Do other step.");

    builder.plain("2.4 Definitionen des Evaluierungsprozesses");
    // Content after the stop heading must be ignored.
    builder.plain("2.4.1 Refinement ID R_33.999_9.9.9");
    builder.plain("Section 9.9.9 Ignored");
    builder.plain("Valid as of SCAS version: 19.1.0");
    builder.plain("Test Name: TC_IGNORED");
    builder.build()
}

fn first_refinement(parsed: &ParsedAis) -> &AisRefinementExtraction {
    &parsed.refinements[0]
}

fn span<'a>(
    refinement: &'a AisRefinementExtraction,
    field: &str,
    kind: RulingMark,
) -> &'a AisExtractionSpan {
    refinement
        .spans
        .iter()
        .find(|span| span.field == field && span.kind == kind)
        .unwrap_or_else(|| panic!("missing {field} {kind:?} span"))
}

#[test]
fn parses_complete_ir_fields_spans_and_truncation() {
    let parsed = parse_ais_ir(&complete_ir()).expect("parse complete AIS IR");
    assert_eq!(parsed.ais_version, "9.9");
    assert_eq!(parsed.ais_date, "01.01.2030");
    assert_eq!(parsed.refinements.len(), 2);

    let first = first_refinement(&parsed);
    assert_eq!(first.refinement_id, "R_33.999_4.2.9.1");
    assert_eq!(first.doc_number, "33.999");
    assert_eq!(first.section_nr, "4.2.9.1");
    assert_eq!(first.occurrence, None);
    assert_eq!(first.section_title, "Fancy things");
    assert_eq!(first.valid_as_of, "19.1.0");
    assert_eq!(first.test_name, "TC_FANCY");
    assert!(!first.truncated);
    assert!(!is_truncated_refinement(first));

    let preamble = &first.fields["preamble"];
    assert_eq!(
        preamble.plain,
        "NOTE: the original applicability note. NOTE: the refined applicability note."
    );
    assert_eq!(
        preamble.baseline,
        "NOTE: the original applicability note. NOTE: the ."
    );
    assert_eq!(
        preamble.refined,
        "NOTE: the . NOTE: the refined applicability note."
    );

    let purpose = &first.fields["purpose"];
    assert_eq!(
        purpose.plain,
        "Verify the old thing works and the extra thing helps."
    );
    assert_eq!(purpose.baseline, "Verify the old thing works and the .");
    assert_eq!(
        purpose.refined,
        "Verify the works and the extra thing helps."
    );
    assert_eq!(first.fields["test_name"].plain, "TC_FANCY");
    assert_eq!(first.fields["pre_conditions"].plain, "None.");
    assert_eq!(first.fields["exec_steps"].plain, "1) Do the step.");
    assert_eq!(first.fields["exp_results"].plain, "It works.");
    assert_eq!(first.fields["evidence_form"].plain, "Screenshot.");

    let preamble_strike = span(first, "preamble", RulingMark::Strike);
    assert_eq!(preamble_strike.text, "original applicability note");
    assert_eq!(preamble_strike.baseline_start, 10);
    assert_eq!(preamble_strike.baseline_end, 37);
    assert_eq!(preamble_strike.token_start, 2);
    assert_eq!(preamble_strike.token_end, 5);
    assert_eq!(preamble_strike.seq_no, 1);

    let preamble_underline = span(first, "preamble", RulingMark::Underline);
    assert_eq!(preamble_underline.text, "refined applicability note");
    assert_eq!(preamble_underline.baseline_start, 49);
    assert_eq!(preamble_underline.baseline_end, 49);
    assert_eq!(preamble_underline.token_start, 7);
    assert_eq!(preamble_underline.token_end, 7);
    assert_eq!(preamble_underline.seq_no, 2);

    let purpose_strike = span(first, "purpose", RulingMark::Strike);
    assert_eq!(purpose_strike.text, "old thing");
    assert_eq!(purpose_strike.baseline_start, 11);
    assert_eq!(purpose_strike.baseline_end, 20);
    assert_eq!(purpose_strike.token_start, 2);
    assert_eq!(purpose_strike.token_end, 4);
    assert_eq!(purpose_strike.seq_no, 1);

    let purpose_underline = span(first, "purpose", RulingMark::Underline);
    assert_eq!(purpose_underline.text, "extra thing helps");
    assert_eq!(purpose_underline.baseline_start, 35);
    assert_eq!(purpose_underline.baseline_end, 35);
    assert_eq!(purpose_underline.token_start, 7);
    assert_eq!(purpose_underline.token_end, 7);
    assert_eq!(purpose_underline.seq_no, 2);

    let second = &parsed.refinements[1];
    assert_eq!(second.refinement_id, "R_33.999_4.2.9.2_2");
    assert_eq!(second.doc_number, "33.999");
    assert_eq!(second.section_nr, "4.2.9.2");
    assert_eq!(second.occurrence, Some(2));
    assert_eq!(second.section_title, "Other things");
    assert_eq!(second.valid_as_of, "19.1.0");
    assert_eq!(second.test_name, "TC_OTHER");
    assert!(second.truncated);
    assert!(is_truncated_refinement(second));
    assert_eq!(
        second.fields.keys().cloned().collect::<Vec<_>>(),
        vec!["exec_steps", "purpose", "test_name"]
    );
    assert_eq!(
        second.fields["purpose"].baseline,
        "Verify the other old thing."
    );
    assert_eq!(second.fields["purpose"].refined, "Verify the .");
    let only_strike = span(second, "purpose", RulingMark::Strike);
    assert_eq!(only_strike.baseline_start, 11);
    assert_eq!(only_strike.baseline_end, 26);
    assert_eq!(only_strike.token_start, 2);
    assert_eq!(only_strike.token_end, 5);
}

#[test]
fn refinement_id_parsing_matches_legacy_forms() {
    assert_eq!(
        parse_refinement_id("R_33.117_4.3.3.1.2_3"),
        (Some("33.117".to_owned()), "4.3.3.1.2".to_owned(), Some(3))
    );
    assert_eq!(
        parse_refinement_id("R_33.117_4.3.3.1.2"),
        (Some("33.117".to_owned()), "4.3.3.1.2".to_owned(), None)
    );
    assert_eq!(
        parse_refinement_id("not-a-refinement"),
        (None, "not-a-refinement".to_owned(), None)
    );
}

#[test]
fn ruling_filters_and_thresholds_match_legacy() {
    let mut builder = IrBuilder::new();
    builder.plain("AIS-N2 Version 9.9 vom 01.01.2030");
    builder.plain("2.3 SCAS refinements");
    builder.plain("2.3.1.1 Refinement ID R_33.999_4.2.9.1");
    builder.plain("Section 4.2.9.1 Thresholds");
    builder.plain("Valid as of SCAS version: 19.1.0");
    builder.plain("Test Name: TC_FILTER");
    builder.push_line(&[
        ("Purpose: keep ", None),
        ("struck", Some(RulingMark::Strike)),
        (" and ", None),
        ("under", Some(RulingMark::Underline)),
        (".", None),
    ]);
    builder.plain("Execution Steps: Do it.");
    let mut ir = builder.build();

    // Duplicate the valid rulings under geometry that the legacy filters reject:
    // too narrow, too wide, a non-thin vertical extent, and top/bottom bands.
    let valid_strike = ir
        .rulings
        .iter()
        .find(|line| line.y() > 500.0)
        .expect("strike ruling")
        .clone();
    let mut bad_narrow = valid_strike.clone();
    bad_narrow.x2 = bad_narrow.x1 + 3.0;
    let mut bad_wide = valid_strike.clone();
    bad_wide.x2 = bad_wide.x1 + 481.0;
    let mut bad_height = valid_strike.clone();
    bad_height.y2 = bad_height.y1 + 2.0;
    let mut bad_top = valid_strike.clone();
    bad_top.y1 = 0.95 * 842.0;
    bad_top.y2 = bad_top.y1;
    let mut bad_bottom = valid_strike.clone();
    bad_bottom.y1 = 0.05 * 842.0;
    bad_bottom.y2 = bad_bottom.y1;

    // Cover a separate token with only rejected rulings; it must stay unmarked.
    let rejected_token = PositionedToken {
        text: "rejected".to_owned(),
        x: 72.0,
        y: 300.0,
        width: 44.0,
        height: 11.0,
        page: 1,
        font: Some("Times-Roman".to_owned()),
        font_size: Some(11.0),
        mark: None,
    };
    ir.tokens.push(rejected_token);
    let rejected_rulings = [
        bad_narrow.clone(),
        bad_wide.clone(),
        bad_height.clone(),
        bad_top.clone(),
        bad_bottom.clone(),
    ];
    for mut ruling in rejected_rulings {
        ruling.page = 1;
        // Move rejected geometry over the rejected token's centre.
        let shift = 94.0 - (ruling.x1 + ruling.x2) / 2.0;
        ruling.x1 += shift;
        ruling.x2 += shift;
        if ruling.y1 < 100.0 || ruling.y1 > 700.0 {
            // Keep band-rejected rulings at their band coordinates; the token
            // itself is irrelevant for them, only the valid geometry check.
            ruling.x1 = 50.0;
            ruling.x2 = 94.0;
        }
        ir.rulings.push(ruling);
    }

    let parsed = parse_ais_ir(&ir).expect("parse filtered IR");
    let purpose = &parsed.refinements[0].fields["purpose"];
    assert_eq!(purpose.plain, "keep struck and under.");
    assert_eq!(purpose.baseline, "keep struck and .");
    assert_eq!(purpose.refined, "keep and under.");
    let texts: Vec<&str> = parsed.refinements[0]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert_eq!(texts, vec!["struck", "under"]);
}

#[test]
fn merges_repeated_field_chunks_and_label_variants() {
    let mut builder = IrBuilder::new();
    builder.plain("AIS-N2 Version 2.0 vom 01.02.2030");
    builder.plain("2.3 SCAS refinements");
    builder.plain("2.3.1 Refinement ID R_33.999_5.1");
    builder.plain("Section 5.1 Label variants");
    builder.plain("Valid as of SCAS version: 19.1.0");
    builder.plain("Procedure and execution steps:");
    builder.plain("Test Name/ID: TC_LABELS");
    builder.plain("Threat Reference: TR 1");
    builder.plain("Requirement Name: RN");
    builder.plain("Requirement References: TS 1");
    builder.plain("Requirement Description: RD");
    builder.plain("Purpose:");
    builder.push_line(&[
        ("First ", None),
        ("old", Some(RulingMark::Strike)),
        (" part.", None),
    ]);
    builder.plain("Purpose:");
    builder.push_line(&[
        ("Second ", None),
        ("under", Some(RulingMark::Underline)),
        (" part.", None),
    ]);
    builder.plain("Pre-Condition: PC");
    builder.plain("Execution Step: ES");
    builder.plain("Expected Results: ER");
    builder.plain("Expected Evidence: EV");
    builder.plain("Test case:");
    builder.plain("Preamble free text");
    builder.plain("Procedure and execution steps:");
    builder.plain("Expected format of evidence: EV2");

    let parsed = parse_ais_ir(&builder.build()).expect("parse label variants");
    assert_eq!(parsed.ais_version, "2.0");
    assert_eq!(parsed.ais_date, "01.02.2030");
    let refinement = first_refinement(&parsed);
    assert_eq!(refinement.fields["test_name"].plain, "TC_LABELS");
    assert_eq!(refinement.fields["threat_refs"].plain, "TR 1");
    assert_eq!(refinement.fields["req_name"].plain, "RN");
    assert_eq!(refinement.fields["req_ref"].plain, "TS 1");
    assert_eq!(refinement.fields["req_desc"].plain, "RD");
    assert_eq!(refinement.fields["pre_conditions"].plain, "PC");
    assert_eq!(refinement.fields["exec_steps"].plain, "ES");
    assert_eq!(refinement.fields["exp_results"].plain, "ER");
    // Repeated evidence field merges chunks instead of overwriting.
    assert_eq!(refinement.fields["evidence_form"].plain, "EV EV2");
    assert_eq!(refinement.fields["preamble"].plain, "Preamble free text");

    let purpose = &refinement.fields["purpose"];
    assert_eq!(purpose.plain, "First old part. Second under part.");
    assert_eq!(purpose.baseline, "First old part. Second part.");
    assert_eq!(purpose.refined, "First part. Second under part.");
    let strike = span(refinement, "purpose", RulingMark::Strike);
    let underline = span(refinement, "purpose", RulingMark::Underline);
    // First chunk baseline has tokens ["First", "old", "part."]; the second
    // chunk token indices shift by three.
    assert_eq!(strike.token_start, 1);
    assert_eq!(strike.token_end, 2);
    assert_eq!(strike.seq_no, 1);
    assert_eq!(strike.baseline_start, 6);
    assert_eq!(strike.baseline_end, 9);
    assert_eq!(underline.token_start, 4);
    assert_eq!(underline.token_end, 4);
    assert_eq!(underline.seq_no, 2);
    assert_eq!(
        underline.baseline_start,
        "First old part. Second part.".rfind("part.").expect("part")
    );
}

#[test]
fn parse_errors_are_typed_for_missing_section_and_invalid_pdf() {
    let fixture_ir_path = fixtures_dir().join("ais_sample.ir.json");
    let fixture_ir: DocumentIr =
        serde_json::from_str(&fs::read_to_string(fixture_ir_path).expect("read fixture IR"))
            .expect("parse fixture IR");
    assert!(matches!(
        parse_ais_ir(&fixture_ir),
        Err(AisIngestError::MissingSection)
    ));

    let fixture_pdf = fixtures_dir().join("ais_sample.pdf");
    assert!(matches!(
        parse_ais_pdf(&fixture_pdf),
        Err(AisIngestError::MissingSection)
    ));

    let dir = tempdir().expect("temp dir");
    let invalid = dir.path().join("invalid.pdf");
    fs::write(&invalid, b"not a pdf").expect("write invalid pdf");
    let error = parse_ais_pdf(&invalid).expect_err("invalid PDF must error");
    assert!(matches!(error, AisIngestError::Ir(_)));

    let mut invalid_ir = DocumentIr::new();
    invalid_ir.metadata.page_count = 1;
    invalid_ir.tokens.push(PositionedToken {
        text: "bad".to_owned(),
        x: f64::NAN,
        y: 100.0,
        width: 10.0,
        height: 11.0,
        page: 1,
        font: None,
        font_size: None,
        mark: None,
    });
    assert!(matches!(
        parse_ais_ir(&invalid_ir),
        Err(AisIngestError::InvalidInput(_))
    ));
}

#[test]
fn schema_creation_and_old_table_migration() {
    let conn = Connection::open_in_memory().expect("memory db");
    ensure_ais_schema(&conn).expect("create schema");
    ensure_ais_schema(&conn).expect("schema creation idempotent");

    for table in [
        "ais_doc",
        "ais_refinement",
        "ais_refinement_field",
        "ais_refinement_span",
        "ais_refinement_link",
    ] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )
            .expect("query sqlite_master");
        assert_eq!(count, 1, "missing table {table}");
    }
    let doc_columns = table_columns(&conn, "ais_doc");
    assert_eq!(
        doc_columns,
        vec![
            "ais_version",
            "ais_date",
            "source_file",
            "sha256",
            "ingested_at"
        ]
    );
    let ingested_default: Option<String> = conn
        .query_row(
            "SELECT dflt_value FROM pragma_table_info('ais_doc') WHERE name='ingested_at'",
            [],
            |row| row.get(0),
        )
        .expect("ingested_at default");
    assert!(ingested_default
        .unwrap_or_default()
        .contains("datetime('now')"));
    assert_eq!(
        table_columns(&conn, "ais_refinement_span"),
        vec![
            "ais_version",
            "sha256",
            "refinement_id",
            "field",
            "kind",
            "text",
            "baseline_start",
            "baseline_end",
            "seq_no",
            "token_start"
        ]
    );
    assert_eq!(
        table_columns(&conn, "ais_refinement_link"),
        vec![
            "ais_version",
            "sha256",
            "refinement_id",
            "doc_id",
            "test_id",
            "match_method",
            "match_ratio",
            "field_ratios"
        ]
    );

    // Older campaign schema: missing token_start/field_ratios; existing rows
    // must survive the additive migration.
    let old = Connection::open_in_memory().expect("memory db");
    old.execute_batch(PARTIAL_AIS_SCHEMA).expect("old schema");
    old.execute(
        "INSERT INTO ais_refinement_span VALUES('1.0','sha','R_1','purpose','strike',\
         'old',0,3,1)",
        [],
    )
    .expect("old span row");
    old.execute(
        "INSERT INTO ais_refinement_link VALUES('1.0','sha','R_1','d1','t1',\
         'test_name',0.5)",
        [],
    )
    .expect("old link row");
    ensure_ais_schema(&old).expect("migrate old schema");
    assert!(table_columns(&old, "ais_refinement_span").contains(&"token_start".to_owned()));
    assert!(table_columns(&old, "ais_refinement_link").contains(&"field_ratios".to_owned()));
    let old_span_text: String = old
        .query_row("SELECT text FROM ais_refinement_span", [], |row| row.get(0))
        .expect("old span readable");
    assert_eq!(old_span_text, "old");
    let new_cols: Option<String> = old
        .query_row("SELECT field_ratios FROM ais_refinement_link", [], |row| {
            row.get(0)
        })
        .expect("old link migrated");
    assert_eq!(new_cols, None);
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("prepare table_info");
    statement
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query table_info")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect table_info")
}

fn insert_doc(conn: &Connection, doc_id: &str, doc_number: &str, release: i64, mid: i64) {
    conn.execute(
        "INSERT INTO doc VALUES(?1,?2,'NF Test',?3,?4,0)",
        params![doc_id, doc_number, release, mid],
    )
    .expect("insert doc");
}

#[allow(clippy::too_many_arguments)]
fn insert_test(
    conn: &Connection,
    test_id: &str,
    doc_id: &str,
    section_nr: &str,
    test_name: &str,
    purpose: &str,
) {
    conn.execute(
        "INSERT INTO test VALUES(?1,?2,'Title','TR 33.926',?3,'Req','TS 33.999',\
         'Desc',?4,'None.','1) Do the step.','It works.','Screenshot.')",
        params![test_id, section_nr, test_name, purpose],
    )
    .expect("insert test");
    conn.execute(
        "INSERT INTO test_to_doc VALUES(?1,?2)",
        params![doc_id, test_id],
    )
    .expect("link test");
}

fn link_conn() -> Connection {
    let conn = Connection::open_in_memory().expect("memory db");
    conn.execute_batch(CORE_SCHEMA).expect("core schema");
    insert_doc(&conn, "33999-h10", "33999", 17, 1);
    insert_doc(&conn, "33999-j10", "33999", 19, 1);
    insert_doc(&conn, "33999-j20", "33999", 19, 2);
    insert_test(
        &conn,
        "t-old-fancy",
        "33999-j10",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the old thing works and the .",
    );
    insert_test(
        &conn,
        "t-new-fancy",
        "33999-j20",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the extra thing helps.",
    );
    insert_test(
        &conn,
        "t-old-other",
        "33999-j10",
        "4.2.9.2",
        "TC_OTHER",
        "Verify the other old thing.",
    );
    insert_test(
        &conn,
        "t-new-other",
        "33999-j20",
        "4.2.9.2",
        "TC_OTHER",
        "Verify the other old thing.",
    );
    conn
}

#[test]
fn store_refinements_and_link_to_valid_as_of_edition() {
    let conn = link_conn();
    let parsed = parse_ais_ir(&complete_ir()).expect("parse complete IR");
    let links = store_refinements(
        &conn,
        "9.9",
        "01.01.2030",
        "AIS_N2.pdf",
        "sha-999",
        &parsed.refinements,
    )
    .expect("store refinements");

    assert_eq!(links.len(), 2);
    assert_eq!(links[0].refinement_id, "R_33.999_4.2.9.1");
    assert_eq!(links[0].doc_id.as_deref(), Some("33999-j10"));
    assert_eq!(links[0].test_id.as_deref(), Some("t-old-fancy"));
    assert_eq!(links[0].match_method, "valid_as_of=19.1.0; test_name");
    assert!((links[0].match_ratio - 1.0).abs() < 1e-12);
    assert_eq!(links[1].doc_id.as_deref(), Some("33999-j10"));
    assert_eq!(links[1].test_id.as_deref(), Some("t-old-other"));
    assert_eq!(links[1].match_method, "valid_as_of=19.1.0; test_name");

    // Fields/spans stored with 1-based per-field seq_no.
    let field_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ais_refinement_field WHERE refinement_id='R_33.999_4.2.9.1'",
            [],
            |row| row.get(0),
        )
        .expect("field count");
    assert_eq!(field_count, 7);
    let spans: Vec<(String, String, String, i64, i64)> = {
        let mut statement = conn
            .prepare(
                "SELECT field, kind, text, seq_no, token_start FROM ais_refinement_span \
                 WHERE refinement_id='R_33.999_4.2.9.1' ORDER BY field, seq_no",
            )
            .expect("prepare spans");
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .expect("query spans")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect spans")
    };
    assert_eq!(
        spans,
        vec![
            (
                "preamble".to_owned(),
                "strike".to_owned(),
                "original applicability note".to_owned(),
                1,
                2
            ),
            (
                "preamble".to_owned(),
                "underline".to_owned(),
                "refined applicability note".to_owned(),
                2,
                7
            ),
            (
                "purpose".to_owned(),
                "strike".to_owned(),
                "old thing".to_owned(),
                1,
                2
            ),
            (
                "purpose".to_owned(),
                "underline".to_owned(),
                "extra thing helps".to_owned(),
                2,
                7
            ),
        ]
    );

    let ratios: BTreeMap<String, f64> = links[0].field_ratios.clone();
    assert_eq!(
        ratios.keys().cloned().collect::<Vec<_>>(),
        vec![
            "evidence_form",
            "exec_steps",
            "exp_results",
            "pre_conditions",
            "purpose",
            "test_name"
        ]
    );
    assert!(ratios.values().all(|value| (*value - 1.0).abs() < 1e-12));
    assert!(!ratios.contains_key("preamble"));

    let (doc_id, test_id, method, match_ratio, field_ratios_json): (
        String,
        String,
        String,
        f64,
        String,
    ) = conn
        .query_row(
            "SELECT doc_id, test_id, match_method, match_ratio, field_ratios \
             FROM ais_refinement_link WHERE refinement_id='R_33.999_4.2.9.1'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("link row");
    assert_eq!(doc_id, "33999-j10");
    assert_eq!(test_id, "t-old-fancy");
    assert_eq!(method, "valid_as_of=19.1.0; test_name");
    assert_eq!(match_ratio, 1.0);
    assert_eq!(
        field_ratios_json,
        "{\"evidence_form\": 1.0, \"exec_steps\": 1.0, \"exp_results\": 1.0, \
         \"pre_conditions\": 1.0, \"purpose\": 1.0, \"test_name\": 1.0}"
    );
    let decoded: BTreeMap<String, f64> =
        serde_json::from_str(&field_ratios_json).expect("parse field_ratios JSON");
    assert_eq!(decoded, ratios);

    // AIS document row uses legacy column defaults and insert-or-ignore.
    let (date, source, sha): (String, String, String) = conn
        .query_row(
            "SELECT ais_date, source_file, sha256 FROM ais_doc WHERE ais_version='9.9'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("ais_doc row");
    assert_eq!(date, "01.01.2030");
    assert_eq!(source, "AIS_N2.pdf");
    assert_eq!(sha, "sha-999");
    let ingested_at: Option<String> = conn
        .query_row(
            "SELECT ingested_at FROM ais_doc WHERE ais_version='9.9'",
            [],
            |row| row.get(0),
        )
        .expect("ingested_at");
    assert!(ingested_at.is_some());

    // Re-storing replaces fields/spans and does not duplicate rows.
    store_refinements(
        &conn,
        "9.9",
        "01.01.2030",
        "AIS_N2.pdf",
        "sha-999",
        &parsed.refinements,
    )
    .expect("restore refinements");
    let span_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM ais_refinement_span", [], |row| {
            row.get(0)
        })
        .expect("span count");
    assert_eq!(span_count, 5);
}

#[test]
fn link_uses_legacy_edition_fallbacks_and_scoring() {
    let conn = link_conn();
    // Earliest edition test for earliest fallback and latest-edition fallback.
    insert_test(
        &conn,
        "t-earliest",
        "33999-h10",
        "5.1.1",
        "TC_EARLIEST",
        "Purpose",
    );
    insert_test(
        &conn,
        "t-latest",
        "33999-j20",
        "5.1.2",
        "TC_LATEST",
        "Purpose",
    );

    // Missing valid_as_of -> latest edition.
    let mut refinement = empty_refinement("R_missing_valid", "4.2.9.1", "TC_FANCY");
    let link = link_refinement(&conn, &refinement).expect("link missing valid_as_of");
    assert_eq!(link.doc_id.as_deref(), Some("33999-j20"));
    assert_eq!(link.test_id.as_deref(), Some("t-new-fancy"));
    assert_eq!(link.match_method, "valid_as_of=missing; latest; test_name");

    // Valid_as_of edition missing -> earliest fallback.
    refinement = empty_refinement("R_old_valid", "5.1.1", "TC_EARLIEST");
    refinement.valid_as_of = "18.1.0".to_owned();
    let link = link_refinement(&conn, &refinement).expect("link earliest fallback");
    assert_eq!(link.doc_id.as_deref(), Some("33999-h10"));
    assert_eq!(link.test_id.as_deref(), Some("t-earliest"));
    assert_eq!(
        link.match_method,
        "valid_as_of=18.1.0; doc_missing:33.999 18.1.0 fallback_earliest=33999-h10; test_name"
    );

    // Valid_as_of edition exists but section/test only exists in latest edition.
    refinement = empty_refinement("R_latest_fallback", "5.1.2", "TC_LATEST");
    refinement.valid_as_of = "19.1.0".to_owned();
    let link = link_refinement(&conn, &refinement).expect("link latest edition fallback");
    assert_eq!(link.doc_id.as_deref(), Some("33999-j20"));
    assert_eq!(link.test_id.as_deref(), Some("t-latest"));
    assert_eq!(
        link.match_method,
        "valid_as_of=19.1.0; test_name; fallback_latest"
    );

    // Missing doc family entries.
    refinement = empty_refinement("R_no_docs", "4.2.9.1", "TC_FANCY");
    refinement.doc_number = "99.999".to_owned();
    let link = link_refinement(&conn, &refinement).expect("link no docs");
    assert_eq!(link.doc_id, None);
    assert_eq!(link.test_id, None);
    assert_eq!(
        link.match_method,
        "valid_as_of=missing; latest; doc_missing"
    );
    assert_eq!(link.match_ratio, 0.0);
    assert!(link.field_ratios.is_empty());

    refinement = empty_refinement("R_no_valid_doc", "4.2.9.1", "TC_FANCY");
    refinement.doc_number = "99.999".to_owned();
    refinement.valid_as_of = "19.1.0".to_owned();
    let link = link_refinement(&conn, &refinement).expect("link missing valid doc");
    assert_eq!(link.doc_id, None);
    assert_eq!(link.test_id, None);
    assert_eq!(
        link.match_method,
        "valid_as_of=19.1.0; doc_missing:99999-j10"
    );

    // Edition exists but section missing everywhere -> doc_id retained.
    refinement = empty_refinement("R_not_found", "8.8.8", "TC_NONE");
    refinement.valid_as_of = "19.1.0".to_owned();
    let link = link_refinement(&conn, &refinement).expect("link not found");
    assert_eq!(link.doc_id.as_deref(), Some("33999-j10"));
    assert_eq!(link.test_id, None);
    assert_eq!(link.match_method, "valid_as_of=19.1.0; not_found");

    // Scoring: exact test_name + occurrence beats test_name alone.
    insert_test(&conn, "t-score-a", "33999-j10", "7.3", "TC_SCORE", "P");
    insert_test(&conn, "t-score-b", "33999-j10", "7.3(2)", "TC_SCORE", "P");
    let matched = find_test_in_doc(&conn, "33999-j10", "7.3", Some(2), "tc_score")
        .expect("find test")
        .expect("candidate");
    assert_eq!(matched.test.test_id(), "t-score-b");
    assert_eq!(matched.method, "test_name+occurrence");
    assert_eq!(matched.score, 6);

    // Occurrence-only score and section_only tie fallback.
    insert_test(&conn, "t-occ-1", "33999-j10", "7.4", "OTHER", "P");
    insert_test(&conn, "t-occ-2", "33999-j10", "7.4(2)", "OTHER", "P");
    let matched = find_test_in_doc(&conn, "33999-j10", "7.4", Some(2), "NO_NAME")
        .expect("find occurrence")
        .expect("candidate");
    assert_eq!(matched.test.test_id(), "t-occ-2");
    assert_eq!(matched.method, "occurrence");
    assert_eq!(matched.score, 2);

    let matched = find_test_in_doc(&conn, "33999-j10", "7.4", None, "")
        .expect("find section only")
        .expect("candidate");
    assert_eq!(matched.test.test_id(), "t-occ-1");
    assert_eq!(matched.method, "section_only");
    assert_eq!(matched.score, 0);

    // Field ratios only include present non-empty DB/baseline fields and mean
    // only over those fields.
    refinement = empty_refinement("R_ratios", "4.2.9.1", "TC_FANCY");
    refinement.valid_as_of = "19.1.0".to_owned();
    refinement.fields.insert(
        "purpose".to_owned(),
        AisFieldExtraction {
            baseline: "Verify the old thing works.".to_owned(),
            refined: String::new(),
            plain: String::new(),
        },
    );
    refinement.fields.insert(
        "test_name".to_owned(),
        AisFieldExtraction {
            baseline: "TC_FANCY".to_owned(),
            refined: String::new(),
            plain: "TC_FANCY".to_owned(),
        },
    );
    refinement.fields.insert(
        "preamble".to_owned(),
        AisFieldExtraction {
            baseline: "ignored no db column".to_owned(),
            refined: String::new(),
            plain: String::new(),
        },
    );
    let link = link_refinement(&conn, &refinement).expect("link ratios");
    assert_eq!(
        link.field_ratios.keys().cloned().collect::<Vec<_>>(),
        vec!["purpose", "test_name"]
    );
    assert!((link.field_ratios["test_name"] - 1.0).abs() < 1e-12);
    assert!(link.field_ratios["purpose"] < 1.0);
    let expected_mean = (link.field_ratios["test_name"] + link.field_ratios["purpose"]) / 2.0;
    assert!((link.match_ratio - expected_mean).abs() < 1e-12);

    // Storing rounds DB match_ratio to 3 decimals and writes baseline tolerances.
    store_refinements(
        &conn,
        "9.9",
        "01.01.2030",
        "ratios.pdf",
        "sha-ratios",
        std::slice::from_ref(&refinement),
    )
    .expect("store ratios refinement");
    let stored_ratio: f64 = conn
        .query_row(
            "SELECT match_ratio FROM ais_refinement_link WHERE refinement_id='R_ratios'",
            [],
            |row| row.get(0),
        )
        .expect("stored ratio");
    assert_eq!(stored_ratio, (expected_mean * 1000.0).round() / 1000.0);
}

fn empty_refinement(
    refinement_id: &str,
    section_nr: &str,
    test_name: &str,
) -> AisRefinementExtraction {
    AisRefinementExtraction {
        refinement_id: refinement_id.to_owned(),
        doc_number: "33.999".to_owned(),
        section_nr: section_nr.to_owned(),
        occurrence: None,
        section_title: String::new(),
        valid_as_of: String::new(),
        test_name: test_name.to_owned(),
        fields: BTreeMap::new(),
        spans: Vec::new(),
        truncated: false,
    }
}

#[test]
fn version_helpers_and_doc_queries_match_legacy() {
    assert_eq!(dotted_doc_number("33117"), "33.117");
    assert_eq!(dotted_doc_number("33129-1"), "33.129-1");
    assert_eq!(dotted_doc_number("33.117"), "33.117");
    assert_eq!(dotted_doc_number("1234"), "1234");
    assert_eq!(db_doc_number("33.117"), "33117");
    assert_eq!(db_doc_number("33117"), "33117");
    assert_eq!(db_doc_number("33.117-1"), "33.117-1");

    assert_eq!(version_tuple("20.1.0"), (20, 1, 0));
    assert_eq!(version_tuple("20.1"), (20, 1, 0));
    assert_eq!(version_tuple("20"), (20, 0, 0));
    assert_eq!(version_tuple("20.1.0.9"), (20, 1, 0));
    assert_eq!(
        version_to_doc_id("33.117", "20.1.0").expect("doc id"),
        "33117-k10"
    );
    assert_eq!(
        version_to_doc_id("33117", "19.1.0").expect("doc id"),
        "33117-j10"
    );
    assert_eq!(doc_id_to_version("33117-k10"), Some((20, 1, 0)));
    assert_eq!(doc_id_to_version("33117-j10"), Some((19, 1, 0)));
    assert_eq!(doc_id_to_version("bad"), None);

    let conn = link_conn();
    assert_eq!(
        latest_doc_id(&conn, "33999").expect("latest"),
        Some("33999-j20".to_owned())
    );
    assert_eq!(
        latest_doc_id(&conn, "33.999").expect("latest dotted"),
        Some("33999-j20".to_owned())
    );
    assert_eq!(
        earliest_doc_id(&conn, "33999").expect("earliest"),
        Some("33999-h10".to_owned())
    );
    assert_eq!(latest_doc_id(&conn, "99999").expect("absent"), None);
    assert!(doc_exists(&conn, "33999-j10").expect("exists"));
    assert!(!doc_exists(&conn, "33999-z99").expect("absent"));
    assert_eq!(tests_in_doc(&conn, "33999-j10").expect("tests").len(), 2);
}

#[test]
fn normalization_json_and_sequence_ratio_match_python() {
    assert_eq!(
        normalise_for_compare("a<br>b  **c** \\_x\\[1\\] \\q"),
        "a b c _x[1] \\q"
    );
    assert_eq!(normalise_for_compare("  spaced\ttext\n"), "spaced text");

    assert_eq!(sequence_ratio("abcd", "bcde"), 0.75);
    assert_eq!(sequence_ratio("", ""), 1.0);
    assert_eq!(sequence_ratio("abc", ""), 0.0);
    assert_eq!(sequence_ratio("TC_FANCY", "TC_FANCY"), 1.0);
    assert!(
        (sequence_ratio("hello world", "hello there world") - 0.7857142857142857).abs() < 1e-15
    );
    // Autojunk parity for right-hand sequences >= 200 characters.
    assert!(
        (sequence_ratio(&"a".repeat(300), &format!("{}b", "a".repeat(300))) - 0.9983361064891847)
            .abs()
            < 1e-15
    );
    assert!(
        (sequence_ratio(&"ab".repeat(150), &format!("{}ac", "ab".repeat(140)))
            - 0.9656357388316151)
            .abs()
            < 1e-15
    );

    let mut ratios = BTreeMap::new();
    ratios.insert("purpose".to_owned(), 0.5);
    ratios.insert("test_name".to_owned(), 1.0);
    ratios.insert("café".to_owned(), 0.25);
    let json = field_ratios_json(&ratios).expect("json");
    // Sorted keys, Python json.dumps spacing, non-ASCII unescaped.
    assert_eq!(
        json,
        "{\"café\": 0.25, \"purpose\": 0.5, \"test_name\": 1.0}"
    );
    assert!(!json.contains("\\u"));
    let decoded: BTreeMap<String, f64> = serde_json::from_str(&json).expect("decode json");
    assert_eq!(decoded, ratios);
    assert_eq!(field_ratios_json(&BTreeMap::new()).expect("empty"), "{}");
}

fn pdf_text(content: &mut String, x: f64, baseline: f64, text: &str) {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    content.push_str(&format!(
        "BT /F3 11 Tf 1 0 0 1 {x} {baseline} Tm ({escaped}) Tj ET\n"
    ));
}

fn generated_ais_pdf() -> Vec<u8> {
    let mut content = String::new();
    pdf_text(
        &mut content,
        72.0,
        780.0,
        "AIS-N2 Version 3.2.1 vom 05.05.2031",
    );
    pdf_text(&mut content, 72.0, 750.0, "2.3 SCAS refinements");
    pdf_text(
        &mut content,
        72.0,
        720.0,
        "2.3.1.1 Refinement ID R_33.999_4.2.9.1",
    );
    pdf_text(&mut content, 72.0, 700.0, "Section 4.2.9.1 PDF test");
    pdf_text(
        &mut content,
        72.0,
        680.0,
        "Valid as of SCAS version: 19.1.0",
    );
    pdf_text(&mut content, 72.0, 660.0, "Test Name: TC_PDF");
    pdf_text(&mut content, 72.0, 640.0, "Purpose:");
    pdf_text(&mut content, 72.0, 620.0, "Verify the old thing works.");
    pdf_text(&mut content, 72.0, 600.0, "Expected Results:");
    pdf_text(&mut content, 72.0, 580.0, "It works.");
    pdf_text(
        &mut content,
        72.0,
        550.0,
        "2.4 Definitionen des Evaluierungsprozesses",
    );
    ir_fixtures::raw_pdf_bytes(&[content])
}

#[test]
fn ingest_ir_and_pdf_hash_source_overrides_and_store() {
    let dir = tempdir().expect("temp dir");
    let pdf_path = dir.path().join("ais_complete.pdf");
    let pdf_bytes = generated_ais_pdf();
    fs::write(&pdf_path, &pdf_bytes).expect("write generated pdf");
    let expected_sha: String = Sha256::digest(&pdf_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    let conn = link_conn();
    let ingested: IngestedAis =
        ingest_ais_pdf(&conn, &pdf_path, None, None).expect("ingest generated PDF");
    assert_eq!(ingested.ais_version, "3.2.1");
    assert_eq!(ingested.ais_date, "05.05.2031");
    assert_eq!(ingested.sha256, expected_sha);
    assert_eq!(ingested.source_file, pdf_path.display().to_string());
    assert_eq!(ingested.refinements.len(), 1);
    assert_eq!(ingested.refinements[0].test_name, "TC_PDF");
    assert_eq!(
        ingested.refinements[0].fields["purpose"].plain,
        "Verify the old thing works."
    );
    assert_eq!(ingested.links[0].doc_id.as_deref(), Some("33999-j10"));
    assert_eq!(ingested.links[0].test_id.as_deref(), Some("t-old-fancy"));
    assert_eq!(
        ingested.links[0].match_method,
        "valid_as_of=19.1.0; section_only"
    );

    let stored_sha: String = conn
        .query_row(
            "SELECT sha256 FROM ais_doc WHERE ais_version='3.2.1'",
            [],
            |row| row.get(0),
        )
        .expect("stored sha");
    assert_eq!(stored_sha, expected_sha);
    let stored_source: String = conn
        .query_row(
            "SELECT source_file FROM ais_doc WHERE ais_version='3.2.1'",
            [],
            |row| row.get(0),
        )
        .expect("stored source");
    assert_eq!(stored_source, pdf_path.display().to_string());

    // Version/date overrides follow legacy truthy `or` semantics.
    let overridden = ingest_ais_pdf(&conn, &pdf_path, Some("9.8.7"), Some("09.09.2032"))
        .expect("ingest overridden");
    assert_eq!(overridden.ais_version, "9.8.7");
    assert_eq!(overridden.ais_date, "09.09.2032");
    let override_row: (String, String) = conn
        .query_row(
            "SELECT ais_version, ais_date FROM ais_doc WHERE ais_version='9.8.7'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("override row");
    assert_eq!(override_row, ("9.8.7".to_owned(), "09.09.2032".to_owned()));

    // Pre-parsed IR ingest path accepts explicit source/hash and override.
    let parsed = parse_ais_ir(&complete_ir()).expect("parse complete IR");
    let ir = complete_ir();
    let ingested_ir = ingest_ais_ir(
        &conn,
        &ir,
        "complete.ir.json",
        "sha-ir",
        Some(""),
        Some("ignored-empty-does-not-override"),
    )
    .expect("ingest IR");
    assert_eq!(ingested_ir.ais_version, "9.9");
    assert_eq!(ingested_ir.ais_date, "ignored-empty-does-not-override");
    assert_eq!(ingested_ir.refinements, parsed.refinements);
    assert_eq!(ingested_ir.links.len(), 2);
}

#[test]
fn store_refinements_migrates_old_campaign_schema() {
    let old = Connection::open_in_memory().expect("memory db");
    old.execute_batch(CORE_SCHEMA).expect("core schema");
    old.execute_batch(PARTIAL_AIS_SCHEMA)
        .expect("old AIS schema");
    insert_doc(&old, "33999-j10", "33999", 19, 1);
    insert_test(
        &old,
        "t-old-fancy",
        "33999-j10",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the old thing works and the .",
    );
    old.execute(
        "INSERT INTO ais_doc(ais_version, ais_date, source_file, sha256) \
         VALUES('8.0','01.01.2029','old.pdf','old-sha')",
        [],
    )
    .expect("seed old ais_doc");
    old.execute(
        "INSERT INTO ais_refinement_span VALUES('8.0','old-sha','R_old','purpose',\
         'strike','old',0,3,1)",
        [],
    )
    .expect("seed old span");
    old.execute(
        "INSERT INTO ais_refinement_link VALUES('8.0','old-sha','R_old',\
         '33999-j10','t-old-fancy','test_name',0.5)",
        [],
    )
    .expect("seed old link");

    let parsed = parse_ais_ir(&complete_ir()).expect("parse complete IR");
    let links = store_refinements(
        &old,
        "9.9",
        "01.01.2030",
        "AIS_N2.pdf",
        "sha-new",
        &parsed.refinements,
    )
    .expect("store into migrated schema");
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].test_id.as_deref(), Some("t-old-fancy"));

    // Legacy rows remain intact after additive migrations and new spans carry
    // token_start.
    let old_text: String = old
        .query_row(
            "SELECT text FROM ais_refinement_span WHERE sha256='old-sha'",
            [],
            |row| row.get(0),
        )
        .expect("old span");
    assert_eq!(old_text, "old");
    let token_start: i64 = old
        .query_row(
            "SELECT token_start FROM ais_refinement_span \
             WHERE sha256='sha-new' AND field='purpose' AND seq_no=1",
            [],
            |row| row.get(0),
        )
        .expect("new token_start");
    assert_eq!(token_start, 2);
    let ratios_json: String = old
        .query_row(
            "SELECT field_ratios FROM ais_refinement_link \
             WHERE sha256='sha-new' AND refinement_id='R_33.999_4.2.9.1'",
            [],
            |row| row.get(0),
        )
        .expect("new field_ratios");
    assert!(ratios_json.contains("\"purpose\": 1.0"));
}

#[test]
fn parsed_models_roundtrip_json() {
    let parsed = parse_ais_ir(&complete_ir()).expect("parse complete IR");
    let json = serde_json::to_string(&parsed).expect("serialize parsed");
    let roundtrip: ParsedAis = serde_json::from_str(&json).expect("deserialize parsed");
    assert_eq!(roundtrip, parsed);
    let link = StoredAisLink {
        refinement_id: "R".to_owned(),
        doc_id: Some("d".to_owned()),
        test_id: Some("t".to_owned()),
        match_method: "method".to_owned(),
        match_ratio: 0.5,
        field_ratios: BTreeMap::from([("purpose".to_owned(), 0.5)]),
    };
    let json = serde_json::to_string(&link).expect("serialize link");
    let decoded: StoredAisLink = serde_json::from_str(&json).expect("deserialize link");
    assert_eq!(decoded, link);
}
