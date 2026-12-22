#![forbid(unsafe_code)]

#[path = "support/compare_fixture.rs"]
mod fixture;

use fixture::Fixture;
use glue_scas::compare::{
    compare_docs, CompareOptions, CompareResult, CompareSummary, ComparedPair, ComparedTest,
    PairStatus,
};
use glue_scas::export::{
    compare_csv, compare_export_basename, compare_export_rows, compare_json, compare_markdown,
    document_csv, document_export, document_export_basename, document_json, document_markdown,
    export_compare, export_document, export_document_for_doc, export_document_with_specs_base,
    markdown_escape, plain, ExportFormat, ExportPayload, COMPARE_COLUMNS, DOCUMENT_MARKDOWN_FIELDS,
    TEST_COLUMNS,
};
use glue_scas::{Doc, EditionDetail, ScasDb, ScasTest};
use serde_json::Value;
use tempfile::tempdir;

fn raw_test(
    test_id: &str,
    section_nr: Option<&str>,
    section_title: Option<&str>,
    test_name: Option<&str>,
) -> ScasTest {
    ScasTest {
        test_id: Some(test_id.to_owned()),
        section_nr: section_nr.map(str::to_owned),
        section_title: section_title.map(str::to_owned),
        test_name: test_name.map(str::to_owned),
        ..ScasTest::default()
    }
}

fn doc(doc_id: &str, doc_number: Option<&str>, nf_name: Option<&str>, release: Option<i64>) -> Doc {
    Doc {
        doc_id: Some(doc_id.to_owned()),
        doc_number: doc_number.map(str::to_owned),
        nf_name: nf_name.map(str::to_owned),
        release,
        mid_v: Some(0),
        min_v: Some(0),
    }
}

fn edition(document: Doc) -> EditionDetail {
    EditionDetail {
        doc: document,
        family: Vec::new(),
        specs_search_link: None,
        tests: Vec::new(),
    }
}

fn compared_test(
    test_id: &str,
    section_nr: &str,
    section_title: &str,
    test_name: &str,
) -> ComparedTest {
    ComparedTest {
        test_id: test_id.to_owned(),
        section_nr: section_nr.to_owned(),
        section_nr_display: section_nr.to_owned(),
        section_title: section_title.to_owned(),
        test_name: test_name.to_owned(),
        ..ComparedTest::default()
    }
}

fn export_fixture() -> (tempfile::TempDir, ScasDb) {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc(
            "10000-a00",
            Some("10000"),
            Some("NF Alpha"),
            Some(17),
            Some(1),
            Some(2),
        );
        builder.test(
            "t1",
            "10000-a00",
            Some("4.2"),
            Some("Line1\nLine2, with \"quotes\""),
            Some("TC_A"),
        );
        builder.set_test_field("t1", "threat_refs", Some("TR 33.926"));
        builder.set_test_field("t1", "test_name", Some("TC_\"A\""));
        builder.set_test_field("t1", "req_name", Some("Req **name** <b>raw</b>"));
        builder.set_test_field("t1", "req_ref", Some("TS 33.501"));
        builder.set_test_field("t1", "req_desc", Some("Desc\r\nnext"));
        builder.set_test_field("t1", "purpose", Some(""));
        builder.set_test_field("t1", "pre_conditions", None);
        builder.set_test_field("t1", "exec_steps", Some("Step 1\nStep 2"));
        builder.set_test_field("t1", "exp_results", Some("OK"));
        builder.set_test_field("t1", "evidence_form", Some("Evidence, form"));

        builder.test("t2", "10000-a00", Some("5.0"), Some("Plain"), Some("TC_B"));
        for field in [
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
        ] {
            builder.set_test_field("t2", field, None);
        }
    }
    let db = ScasDb::open(&path).expect("open test database");
    (dir, db)
}

#[test]
fn format_parse_is_case_insensitive_exact_and_unknown_is_none() {
    assert_eq!(ExportFormat::parse("csv"), Some(ExportFormat::Csv));
    assert_eq!(ExportFormat::parse("CSV"), Some(ExportFormat::Csv));
    assert_eq!(ExportFormat::parse("Csv"), Some(ExportFormat::Csv));
    assert_eq!(ExportFormat::parse("json"), Some(ExportFormat::Json));
    assert_eq!(ExportFormat::parse("JSON"), Some(ExportFormat::Json));
    assert_eq!(
        ExportFormat::parse("markdown"),
        Some(ExportFormat::Markdown)
    );
    assert_eq!(
        ExportFormat::parse("MarkDown"),
        Some(ExportFormat::Markdown)
    );
    assert_eq!(ExportFormat::parse(""), None);
    assert_eq!(ExportFormat::parse(" markdown "), None);
    assert_eq!(ExportFormat::parse("md"), None);
    assert_eq!(ExportFormat::parse("html"), None);

    assert_eq!(ExportFormat::Csv.as_str(), "csv");
    assert_eq!(ExportFormat::Json.as_str(), "json");
    assert_eq!(ExportFormat::Markdown.as_str(), "markdown");
    assert_eq!(ExportFormat::Csv.extension(), "csv");
    assert_eq!(ExportFormat::Json.extension(), "json");
    assert_eq!(ExportFormat::Markdown.extension(), "md");
    assert_eq!(ExportFormat::Csv.content_type(), "text/csv");
    assert_eq!(ExportFormat::Json.content_type(), "application/json");
    assert_eq!(ExportFormat::Markdown.content_type(), "text/markdown");

    let payload = ExportPayload::new("text/csv", "a.csv", "x".to_owned());
    assert_eq!(
        payload.content_disposition(),
        "attachment; filename=\"a.csv\""
    );
}

#[test]
fn document_csv_exact_header_crlf_quoting_raw_values_and_null_empty() {
    let (_dir, db) = export_fixture();
    let payload = export_document(&db, "10000-a00", ExportFormat::Csv)
        .expect("export succeeds")
        .expect("document exists");

    assert_eq!(payload.content_type, "text/csv");
    assert_eq!(payload.filename, "NF_Alpha_10000-a00.csv");

    let expected = concat!(
        "test_id,section_nr,section_title,threat_refs,test_name,req_name,req_ref,req_desc,purpose,pre_conditions,exec_steps,exp_results,evidence_form\r\n",
        "t1,4.2,\"Line1\nLine2, with \"\"quotes\"\"\",TR 33.926,\"TC_\"\"A\"\"\",Req **name** <b>raw</b>,TS 33.501,\"Desc\r\nnext\",,,\"Step 1\nStep 2\",OK,\"Evidence, form\"\r\n",
        "t2,5.0,Plain,,,,,,,,,,\r\n",
    );
    assert_eq!(payload.body, expected);
    assert!(payload.body.contains("evidence_form"));
    // Raw values survive; no Markdown/HTML rendering is applied.
    assert!(payload.body.contains("Req **name** <b>raw</b>"));
    assert!(payload.body.contains("Line1\nLine2"));
    assert!(!payload.body.contains("href="));
}

#[test]
fn document_json_exact_pretty_shape_key_order_unicode_and_null_vs_empty() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc(
            "10000-a00",
            Some("10000"),
            Some("Né \"NF\""),
            Some(17),
            Some(0),
            Some(0),
        );
        builder.test(
            "t1",
            "10000-a00",
            Some("1.1"),
            Some("Line\n\"Quoted\"\\"),
            Some("TC_é😀"),
        );
        for field in [
            "threat_refs",
            "req_name",
            "req_ref",
            "req_desc",
            "purpose",
            "pre_conditions",
            "exec_steps",
            "exp_results",
            "evidence_form",
        ] {
            builder.set_test_field("t1", field, None);
        }
        builder.set_test_field("t1", "purpose", Some(""));
    }
    let db = ScasDb::open(&path).expect("open test database");
    let payload = export_document(&db, "10000-a00", ExportFormat::Json)
        .expect("export succeeds")
        .expect("document exists");

    assert_eq!(payload.content_type, "application/json");
    assert_eq!(payload.filename, "N_NF__10000-a00.json");

    let expected = concat!(
        "{\n",
        "  \"document\": {\n",
        "    \"doc_id\": \"10000-a00\",\n",
        "    \"doc_number\": \"10000\",\n",
        "    \"nf_name\": \"Né \\\"NF\\\"\",\n",
        "    \"version\": \"17.0.0\"\n",
        "  },\n",
        "  \"tests\": [\n",
        "    {\n",
        "      \"test_id\": \"t1\",\n",
        "      \"section_nr\": \"1.1\",\n",
        "      \"section_title\": \"Line\\n\\\"Quoted\\\"\\\\\",\n",
        "      \"threat_refs\": null,\n",
        "      \"test_name\": \"TC_é😀\",\n",
        "      \"req_name\": null,\n",
        "      \"req_ref\": null,\n",
        "      \"req_desc\": null,\n",
        "      \"purpose\": \"\",\n",
        "      \"pre_conditions\": null,\n",
        "      \"exec_steps\": null,\n",
        "      \"exp_results\": null,\n",
        "      \"evidence_form\": null\n",
        "    }\n",
        "  ]\n",
        "}",
    );
    assert_eq!(payload.body, expected);

    let parsed: Value = serde_json::from_str(&payload.body).expect("valid JSON");
    assert_eq!(parsed["document"]["version"], "17.0.0");
    assert_eq!(parsed["tests"][0]["req_name"], Value::Null);
    assert_eq!(parsed["tests"][0]["purpose"], "");
    assert_eq!(parsed["tests"][0]["evidence_form"], Value::Null);

    // Deterministic key order matches legacy insertion order.
    let keys = [
        "doc_id",
        "doc_number",
        "nf_name",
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
    ];
    let mut previous = 0;
    for key in keys {
        let needle = format!("\"{key}\"");
        let position = payload.body.find(&needle).expect("key present");
        assert!(position >= previous, "key {key} out of order");
        previous = position;
    }
}

#[test]
fn document_markdown_exact_layout_unicode_omitted_fields_and_multiple_tests() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc(
            "33511-h00",
            Some("33511"),
            Some("NF É"),
            Some(17),
            Some(0),
            Some(0),
        );
        builder.test(
            "t1",
            "33511-h00",
            Some("4.1"),
            Some("Überprüfung"),
            Some("TC_A"),
        );
        for field in [
            "threat_refs",
            "req_name",
            "req_ref",
            "req_desc",
            "purpose",
            "pre_conditions",
            "exec_steps",
            "exp_results",
            "evidence_form",
        ] {
            builder.set_test_field("t1", field, None);
        }
        builder.set_test_field("t1", "threat_refs", Some(""));
        builder.set_test_field("t1", "req_name", Some("Req name"));
        builder.set_test_field("t1", "req_ref", Some("TS 33.501"));
        builder.set_test_field("t1", "req_desc", Some("Line 1\n  indented line 2"));
        builder.set_test_field("t1", "pre_conditions", Some(""));
        builder.set_test_field("t1", "exec_steps", Some("Step"));
        builder.set_test_field("t1", "evidence_form", Some("Evidence"));

        builder.test(
            "t2",
            "33511-h00",
            Some("4.2"),
            Some("Empty"),
            Some("TC_EMPTY"),
        );
        for field in [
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
        ] {
            builder.set_test_field("t2", field, None);
        }
    }
    let db = ScasDb::open(&path).expect("open test database");
    let payload = export_document(&db, "33511-h00", ExportFormat::Markdown)
        .expect("export succeeds")
        .expect("document exists");

    assert_eq!(payload.content_type, "text/markdown");
    assert_eq!(payload.filename, "NF__33511-h00.md");

    let expected = concat!(
        "# NF É 33511 17.0.0\n",
        "\n",
        "## 4.1 Überprüfung\n",
        "\n",
        "- **Test name:** TC_A\n",
        "- **Requirement name:** Req name\n",
        "- **Requirement reference:** TS 33.501\n",
        "- **Requirement description:** Line 1\n",
        "  indented line 2\n",
        "- **Execution steps:** Step\n",
        "- **Evidence format:** Evidence\n",
        "\n",
        "## 4.2 Empty\n",
        "\n",
    );
    assert_eq!(payload.body, expected);
    assert!(!payload.body.contains("Threat reference"));
    assert!(!payload.body.contains("Pre-conditions"));
    assert!(!payload.body.contains("Test purpose"));

    // Pure helper produces the same payload for raw tests and doc info.
    let raw_doc = doc("33511-h00", Some("33511"), Some("NF É"), Some(17));
    let raw_tests = db.tests_for_doc("33511-h00").expect("raw tests");
    assert_eq!(document_markdown(&raw_doc, &raw_tests), payload);
    assert_eq!(
        document_export(&raw_doc, &raw_tests, ExportFormat::Markdown),
        payload
    );
}

#[test]
fn document_zero_tests_exports_header_and_document_shape() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc_release("10000-empty", "10000", "NF", 17);
    }
    let db = ScasDb::open(&path).expect("open test database");

    let csv = export_document(&db, "10000-empty", ExportFormat::Csv)
        .expect("csv succeeds")
        .expect("exists");
    assert_eq!(
        csv.body,
        "test_id,section_nr,section_title,threat_refs,test_name,req_name,req_ref,req_desc,purpose,pre_conditions,exec_steps,exp_results,evidence_form\r\n"
    );
    assert_eq!(csv.filename, "NF_10000-empty.csv");

    let json = export_document(&db, "10000-empty", ExportFormat::Json)
        .expect("json succeeds")
        .expect("exists");
    let parsed: Value = serde_json::from_str(&json.body).expect("valid JSON");
    assert_eq!(
        parsed["document"],
        serde_json::json!({
            "doc_id": "10000-empty",
            "doc_number": "10000",
            "nf_name": "NF",
            "version": "17.0.0"
        })
    );
    assert_eq!(parsed["tests"], serde_json::json!([]));
    assert!(json.body.contains("\"tests\": []"));
    assert_eq!(json.filename, "NF_10000-empty.json");

    let markdown = export_document(&db, "10000-empty", ExportFormat::Markdown)
        .expect("markdown succeeds")
        .expect("exists");
    assert_eq!(markdown.body, "# NF 10000 17.0.0\n");
    assert_eq!(markdown.filename, "NF_10000-empty.md");
}

#[test]
fn missing_document_none_route_validation_and_specs_base_variant() {
    let (_dir, db) = export_fixture();

    assert_eq!(
        export_document(&db, "missing", ExportFormat::Csv).expect("query succeeds"),
        None
    );
    assert_eq!(
        export_document_for_doc(&db, "99999", "10000-a00", ExportFormat::Json)
            .expect("query succeeds"),
        None
    );
    assert_eq!(
        export_document_for_doc(&db, "10000", "missing", ExportFormat::Markdown)
            .expect("query succeeds"),
        None
    );

    let listed = export_document_for_doc(&db, "10000", "10000-a00", ExportFormat::Json)
        .expect("query succeeds")
        .expect("document exists");
    let direct = export_document_with_specs_base(
        &db,
        "10000-a00",
        ExportFormat::Json,
        "http://butler.example",
    )
    .expect("query succeeds")
    .expect("document exists");
    assert_eq!(listed, direct);
}

#[test]
fn attachment_basenames_use_legacy_sanitization_and_extensions() {
    assert_eq!(
        document_export_basename(&doc(
            "10000-a00?",
            Some("10000"),
            Some("NF Alpha/1"),
            Some(17)
        )),
        "NF_Alpha_1_10000-a00"
    );
    assert_eq!(
        document_export_basename(&doc("__", None, Some("   "), Some(17))),
        "export"
    );
    assert_eq!(
        document_export_basename(&doc("draft", None, Some("__draft__"), Some(17))),
        "draft___draft"
    );

    let compare = manual_compare();
    assert_eq!(
        compare_export_basename(&compare),
        "compare_10000-h00_10000-j00"
    );
    let mut weird = compare.clone();
    weird.left_doc.doc.doc_id = Some("left/id".to_owned());
    weird.right_doc.doc.doc_id = Some("right id".to_owned());
    assert_eq!(compare_export_basename(&weird), "compare_left_id_right_id");
}

#[test]
fn plain_strips_tags_decodes_entities_collapses_whitespace_and_matches_legacy() {
    assert_eq!(plain(""), "");
    assert_eq!(plain("plain text"), "plain text");
    assert_eq!(plain("<b>bold</b>"), "bold");
    assert_eq!(plain("a<b>c</b>d"), "a c d");
    assert_eq!(
        plain("<div id='change_0' class='diff'><span>X</span></div>"),
        "X"
    );
    assert_eq!(plain("<a href='x'>link</a>"), "link");
    assert_eq!(
        plain("A &amp; B &lt; C &gt; D &quot;q&quot; &#x27;s&#x27; &#39;n&#39;"),
        "A & B < C > D \"q\" 's' 'n'"
    );
    assert_eq!(plain("&#x1F600;"), "😀");
    assert_eq!(plain("&#128;"), "€");
    assert_eq!(plain("&#0;"), "\u{FFFD}");
    assert_eq!(plain("&#xD800;"), "\u{FFFD}");
    assert_eq!(plain("&#x110000;"), "\u{FFFD}");
    assert_eq!(plain("&#11;"), "");
    assert_eq!(plain("a&#12;b"), "a b");
    assert_eq!(plain("a&nbsp;b"), "a b");
    assert_eq!(plain("&nbsp;"), "");
    assert_eq!(plain("A &amp;lt; B"), "A &lt; B");
    assert_eq!(plain("&unknown;"), "&unknown;");
    assert_eq!(plain("&ampx &notit; &notin;"), "&x ¬it; ∉");
    assert_eq!(plain("a\n\t b\r\n c "), "a b c");
    assert_eq!(plain("<p>one</p>\n<p>two</p>"), "one two");
    assert_eq!(plain("<>"), "<>");
    assert_eq!(plain("< >"), "");
    assert_eq!(
        plain("<div id='change_1' class='diff'>Beta &amp; <b>Bold</b></div>\n tail"),
        "Beta & Bold tail"
    );
}

#[test]
fn markdown_escape_escapes_pipes_and_newlines() {
    assert_eq!(markdown_escape("A | B\nC"), "A \\| B C");
    assert_eq!(markdown_escape("plain"), "plain");
    assert_eq!(markdown_escape("a|b|c"), "a\\|b\\|c");
}

fn manual_compare() -> CompareResult {
    let left_doc = edition(doc("10000-h00", Some("10000"), Some("TestNF"), Some(17)));
    let right_doc = edition(doc("10000-j00", Some("10000"), Some("TestNF"), Some(19)));

    let removed = ComparedPair {
        status: PairStatus::Removed,
        left: compared_test(
            "l2",
            "1.5",
            "<div id='change_1' class='diff-del'>Old, | Pipe\n2nd</div>",
            "TC_REM",
        ),
        right: ComparedTest::empty("1.5", "Does not exist in this document version"),
        changed_fields: Vec::new(),
    };
    let changed = ComparedPair {
        status: PairStatus::Changed,
        left: compared_test(
            "l1",
            "2.1",
            "<div id='change_0' class='diff'>Beta &amp; <b>Bold</b></div>\n tail",
            "TC &quot;One&quot;",
        ),
        right: compared_test("r1", "2.1", "Beta & Bold tail", "TC \"One\""),
        changed_fields: vec![
            "Section title".to_owned(),
            "Test purpose".to_owned(),
            "Evidence format".to_owned(),
        ],
    };
    let added = ComparedPair {
        status: PairStatus::Added,
        left: ComparedTest::empty("3.0", "Does not exist in this document version"),
        right: compared_test(
            "r3",
            "3.0",
            "<div id='change_2' class='diff-ins'>Added &lt;New&gt;</div>",
            "TC_ADD",
        ),
        changed_fields: Vec::new(),
    };
    let unchanged = ComparedPair {
        status: PairStatus::Unchanged,
        left: compared_test("same", "9.9", "Shared", "TC_SHARED"),
        right: compared_test("same", "9.9", "Shared", "TC_SHARED"),
        changed_fields: Vec::new(),
    };

    CompareResult {
        left_doc,
        right_doc,
        options: CompareOptions::default(),
        summary: CompareSummary {
            changed: 1,
            added: 1,
            removed: 1,
            unchanged: 2,
        },
        pairs: vec![
            removed.clone(),
            changed.clone(),
            added.clone(),
            unchanged.clone(),
        ],
        changed_pairs: vec![removed, changed, added],
        visible_pairs: vec![unchanged],
        anchors: Vec::new(),
        diff_count: 0,
    }
}

#[test]
fn compare_exports_exact_csv_json_markdown_and_exclude_unchanged() {
    let compare = manual_compare();

    let rows = compare_export_rows(&compare);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].status, "removed");
    assert_eq!(rows[0].section_nr, "1.5");
    assert_eq!(rows[0].section_title, "Old, | Pipe 2nd");
    assert_eq!(rows[0].test_name, "TC_REM");
    assert_eq!(rows[0].changed_fields, "");
    assert_eq!(rows[0].doc1_id, "10000-h00");
    assert_eq!(rows[0].doc2_id, "");

    assert_eq!(rows[1].status, "changed");
    assert_eq!(rows[1].section_title, "Beta & Bold tail");
    assert_eq!(rows[1].test_name, "TC \"One\"");
    assert_eq!(
        rows[1].changed_fields,
        "Section title, Test purpose, Evidence format"
    );
    assert_eq!(rows[1].doc1_id, "10000-h00");
    assert_eq!(rows[1].doc2_id, "10000-j00");

    assert_eq!(rows[2].status, "added");
    assert_eq!(rows[2].section_title, "Added <New>");
    assert_eq!(rows[2].test_name, "TC_ADD");
    assert_eq!(rows[2].changed_fields, "");
    assert_eq!(rows[2].doc1_id, "");
    assert_eq!(rows[2].doc2_id, "10000-j00");

    let expected_csv = concat!(
        "status,section_nr,section_title,test_name,changed_fields,doc1_id,doc2_id\r\n",
        "removed,1.5,\"Old, | Pipe 2nd\",TC_REM,,10000-h00,\r\n",
        "changed,2.1,Beta & Bold tail,\"TC \"\"One\"\"\",\"Section title, Test purpose, Evidence format\",10000-h00,10000-j00\r\n",
        "added,3.0,Added <New>,TC_ADD,,,10000-j00\r\n",
    );
    let csv = export_compare(&compare, ExportFormat::Csv);
    assert_eq!(csv.content_type, "text/csv");
    assert_eq!(csv.filename, "compare_10000-h00_10000-j00.csv");
    assert_eq!(csv.body, expected_csv);
    assert_eq!(compare_csv(&compare), csv);
    assert!(!csv.body.contains("same"));
    assert!(!csv.body.contains("Shared"));

    let json = export_compare(&compare, ExportFormat::Json);
    assert_eq!(json.content_type, "application/json");
    assert_eq!(json.filename, "compare_10000-h00_10000-j00.json");
    assert_eq!(compare_json(&compare), json);
    let parsed: Value = serde_json::from_str(&json.body).expect("valid JSON");
    assert_eq!(
        parsed["documents"],
        serde_json::json!({
            "left": {"doc_id": "10000-h00", "version": "17.0.0"},
            "right": {"doc_id": "10000-j00", "version": "19.0.0"}
        })
    );
    assert_eq!(
        parsed["summary"],
        serde_json::json!({
            "changed": 1,
            "added": 1,
            "removed": 1,
            "unchanged": 2
        })
    );
    let changes = parsed["changes"].as_array().expect("changes array");
    assert_eq!(changes.len(), 3);
    assert_eq!(
        changes[0],
        serde_json::json!({
            "status": "removed",
            "section_nr": "1.5",
            "section_title": "Old, | Pipe 2nd",
            "test_name": "TC_REM",
            "changed_fields": "",
            "doc1_id": "10000-h00",
            "doc2_id": ""
        })
    );
    assert_eq!(changes[1]["status"], "changed");
    assert_eq!(
        changes[1]["changed_fields"],
        "Section title, Test purpose, Evidence format"
    );
    assert_eq!(changes[2]["doc1_id"], "");
    assert_eq!(changes[2]["doc2_id"], "10000-j00");
    assert!(!json.body.contains("TC_SHARED"));
    assert!(!json.body.contains("\"unchanged_pairs\""));

    // Deterministic ordering: top-level and per-row keys follow legacy order.
    let top_order = [
        "\"documents\"",
        "\"left\"",
        "\"right\"",
        "\"summary\"",
        "\"changed\"",
        "\"added\"",
        "\"removed\"",
        "\"unchanged\"",
        "\"changes\"",
    ];
    let mut previous = 0;
    for needle in top_order {
        let position = json.body.find(needle).expect("top-level key present");
        assert!(position >= previous, "{needle} out of order");
        previous = position;
    }
    let row_start = json.body.find("\"changes\"").expect("changes key") + 1;
    let row_keys = [
        "\"status\"",
        "\"section_nr\"",
        "\"section_title\"",
        "\"test_name\"",
        "\"changed_fields\"",
        "\"doc1_id\"",
        "\"doc2_id\"",
    ];
    let first_row = &json.body[json.body[row_start..].find('{').expect("row object") + row_start..];
    let mut previous = 0;
    for needle in row_keys {
        let position = first_row.find(needle).expect("row key present");
        assert!(position >= previous, "{needle} out of order");
        previous = position;
    }

    let expected_markdown = concat!(
        "# Comparison: TestNF 17.0.0 → 19.0.0\n",
        "\n",
        "1 changed, 1 added, 1 removed, 2 unchanged\n",
        "\n",
        "| Status | Section | Title | Changed fields |\n",
        "|---|---|---|---|\n",
        "| removed | 1.5 | Old, \\| Pipe 2nd |  |\n",
        "| changed | 2.1 | Beta & Bold tail | Section title, Test purpose, Evidence format |\n",
        "| added | 3.0 | Added <New> |  |",
    );
    let markdown = export_compare(&compare, ExportFormat::Markdown);
    assert_eq!(markdown.content_type, "text/markdown");
    assert_eq!(markdown.filename, "compare_10000-h00_10000-j00.md");
    assert_eq!(markdown.body, expected_markdown);
    assert_eq!(compare_markdown(&compare), markdown);
}

#[test]
fn compare_visibility_flags_do_not_change_exports_and_summary_stays_full() {
    let base = manual_compare();
    let mut flagged = base.clone();
    flagged.options = CompareOptions {
        only_changed: true,
        ais_only: true,
    };
    flagged.visible_pairs.clear();

    for format in [
        ExportFormat::Csv,
        ExportFormat::Json,
        ExportFormat::Markdown,
    ] {
        assert_eq!(
            export_compare(&base, format),
            export_compare(&flagged, format)
        );
    }

    let empty = CompareResult {
        changed_pairs: Vec::new(),
        visible_pairs: Vec::new(),
        pairs: Vec::new(),
        summary: CompareSummary {
            changed: 0,
            added: 0,
            removed: 0,
            unchanged: 3,
        },
        ..manual_compare()
    };

    let csv = export_compare(&empty, ExportFormat::Csv);
    assert_eq!(
        csv.body,
        "status,section_nr,section_title,test_name,changed_fields,doc1_id,doc2_id\r\n"
    );

    let json = export_compare(&empty, ExportFormat::Json);
    let parsed: Value = serde_json::from_str(&json.body).expect("valid JSON");
    assert_eq!(parsed["changes"], serde_json::json!([]));
    assert_eq!(parsed["summary"]["unchanged"], 3);
    assert!(json.body.contains("\"changes\": []"));

    let markdown = export_compare(&empty, ExportFormat::Markdown);
    assert_eq!(
        markdown.body,
        concat!(
            "# Comparison: TestNF 17.0.0 → 19.0.0\n",
            "\n",
            "0 changed, 0 added, 0 removed, 3 unchanged\n",
            "\n",
            "| Status | Section | Title | Changed fields |\n",
            "|---|---|---|---|",
        )
    );
}

#[test]
fn compare_from_database_integration_excludes_unchanged_and_diffs_labels() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("scas.db");
    {
        let builder = Fixture::new(&path);
        builder.doc_release("left", "10000", "TestNF", 17);
        builder.doc_release("right", "10000", "TestNF", 18);

        builder.test("shared", "left", Some("1.1"), Some("Alpha"), Some("TC_A"));
        builder.link("right", "shared");

        builder.test(
            "chg-old",
            "left",
            Some("2.1"),
            Some("Beta"),
            Some("TC_CHANGE"),
        );
        builder.set_test_field("chg-old", "purpose", Some("Old purpose"));
        builder.set_test_field("chg-old", "evidence_form", Some("Old evidence"));
        builder.test(
            "chg-new",
            "right",
            Some("2.1"),
            Some("Beta"),
            Some("TC_CHANGE"),
        );
        builder.set_test_field("chg-new", "purpose", Some("New purpose"));
        builder.set_test_field("chg-new", "evidence_form", Some("New evidence"));

        builder.test("rem", "left", Some("0.5"), Some("Removed"), Some("TC_REM"));
        builder.test("add", "right", Some("3.1"), Some("Added"), Some("TC_ADD"));
    }
    let db = ScasDb::open(&path).expect("open test database");

    let base = compare_docs(&db, "10000", "left", "right", CompareOptions::default())
        .expect("compare succeeds")
        .expect("documents exist");
    let flagged = compare_docs(
        &db,
        "10000",
        "left",
        "right",
        CompareOptions {
            only_changed: true,
            ais_only: true,
        },
    )
    .expect("compare succeeds")
    .expect("documents exist");

    assert_eq!(base.summary.changed, 1);
    assert_eq!(base.summary.added, 1);
    assert_eq!(base.summary.removed, 1);
    assert_eq!(base.summary.unchanged, 1);
    assert_eq!(base.changed_pairs.len(), 3);
    assert_eq!(base.changed_pairs.len(), flagged.changed_pairs.len());

    for format in [
        ExportFormat::Csv,
        ExportFormat::Json,
        ExportFormat::Markdown,
    ] {
        assert_eq!(
            export_compare(&base, format),
            export_compare(&flagged, format)
        );
    }

    let csv = export_compare(&base, ExportFormat::Csv);
    assert_eq!(
        csv.body,
        concat!(
            "status,section_nr,section_title,test_name,changed_fields,doc1_id,doc2_id\r\n",
            "removed,0.5,Removed,TC_REM,,left,\r\n",
            "changed,2.1,Beta,TC_CHANGE,\"Test purpose, Evidence format\",left,right\r\n",
            "added,3.1,Added,TC_ADD,,,right\r\n",
        )
    );
    assert!(!csv.body.contains("Alpha"));
    let markdown = export_compare(&base, ExportFormat::Markdown);
    assert!(markdown
        .body
        .contains("1 changed, 1 added, 1 removed, 1 unchanged"));
    assert!(!markdown.body.contains("Alpha"));
}

#[test]
fn compare_columns_and_markdown_fields_constants_match_legacy_order() {
    assert_eq!(
        TEST_COLUMNS,
        [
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
        COMPARE_COLUMNS,
        [
            "status",
            "section_nr",
            "section_title",
            "test_name",
            "changed_fields",
            "doc1_id",
            "doc2_id",
        ]
    );
    assert_eq!(
        DOCUMENT_MARKDOWN_FIELDS
            .iter()
            .map(|(field, _)| *field)
            .collect::<Vec<_>>(),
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
        ]
    );

    // Pure helpers also work with in-memory raw rows.
    let document = doc("d1", Some("10000"), Some("NF"), Some(17));
    let tests = vec![raw_test("t1", Some("1.0"), Some("Sec"), Some("TC"))];
    let payload = document_csv(&document, &tests);
    assert_eq!(payload.content_type, "text/csv");
    assert_eq!(payload.filename, "NF_d1.csv");
    assert_eq!(document_json(&document, &[]).filename, "NF_d1.json");
    assert_eq!(
        document_markdown(&document, &tests).body,
        "# NF 10000 17.0.0\n\n## 1.0 Sec\n\n- **Test name:** TC\n"
    );
}
