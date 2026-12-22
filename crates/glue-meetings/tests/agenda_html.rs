//! Parsing-table and synthetic fixture tests for the policy-driven agenda HTML
//! parser (S6-11).

mod support;

use std::collections::BTreeMap;
use std::fs;

use glue_meetings::ingest::agenda_html::{
    canonical_tdoc, extract_timestamp, interpret_rows, normalize_decision, normalize_for,
    normalize_note, normalize_text, normalize_type, parse_agenda_file,
    parse_agenda_file_with_encoding, parse_agenda_html_bytes, parse_agenda_html_str, parse_yes_no,
    timestamp_from_filename, AgendaAnchor, AgendaCell, AgendaHtmlError, AgendaRow, LineageIssue,
    ParsedAgendaHtml,
};
use glue_meetings::policy::SessionPolicy;

use support::{fixture_path, read_fixture_bytes};

fn cell(text: &str) -> AgendaCell {
    AgendaCell::from_text(text)
}

fn map(entries: &[(&str, AgendaCell)]) -> BTreeMap<String, AgendaCell> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn raw_map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

// ---------------------------------------------------------------------------
// Normalization helpers
// ---------------------------------------------------------------------------

#[test]
fn normalization_helpers_follow_legacy_rules() {
    assert_eq!(normalize_text(""), "");
    assert_eq!(normalize_text("\u{a0}S3\u{2011}269000\u{a0}"), "S3-269000");
    assert_eq!(
        normalize_text(" A\u{2010}B\u{2012}C\u{2013}D\u{2014}E\u{2015}F\u{2212}G "),
        "A-B-C-D-E-F-G"
    );
    assert_eq!(normalize_text("line one\r\nline\ttwo"), "line one line two");

    let note = normalize_note("Nokia: one.  \nHuawei: two.\n\n\nQualcomm: three.");
    assert_eq!(note, "Nokia: one.\nHuawei: two.\n\nQualcomm: three.");
    assert_eq!(
        normalize_note("  A\u{a0}\u{2011} B\r\n\r\nC\n"),
        "A - B\n\nC"
    );
    assert_eq!(normalize_note(""), "");

    let yes_no_cases: &[(&str, Option<bool>)] = &[
        ("Yes", Some(true)),
        (" y ", Some(true)),
        ("TRUE", Some(true)),
        ("No", Some(false)),
        ("n", Some(false)),
        ("false", Some(false)),
        ("maybe", None),
        ("", None),
        ("\u{a0}yes\u{a0}", Some(true)),
    ];
    for (input, expected) in yes_no_cases {
        assert_eq!(parse_yes_no(input), *expected, "parse_yes_no({input:?})");
    }

    assert_eq!(
        timestamp_from_filename("AgendaWithTdocAllocation_2026-10-16_14h37.htm"),
        Some("2026-10-16T14:37:00".to_owned())
    );
    assert_eq!(
        timestamp_from_filename("Agenda 2026-10-16 14:37.htm"),
        Some("2026-10-16T14:37:00".to_owned())
    );
    assert_eq!(timestamp_from_filename("Agenda_2026-10-16-14h37.htm"), None);
    assert_eq!(timestamp_from_filename("no timestamp here"), None);

    let text = "header 2026-10-16 14h37 body";
    assert_eq!(
        extract_timestamp(text),
        Some("2026-10-16T14:37:00".to_owned())
    );
    let far = format!("{}2026-10-16 14h37", "x".repeat(4000));
    assert_eq!(extract_timestamp(&far), None);
}

#[test]
fn canonical_tdoc_and_policy_vocabularies_are_policy_driven() {
    let sa3 = SessionPolicy::sa3();
    assert_eq!(
        canonical_tdoc("S3\u{2011}269000", &sa3),
        Some("S3-269000".to_owned())
    );
    assert_eq!(
        canonical_tdoc("S3_269000", &sa3),
        Some("S3-269000".to_owned())
    );
    assert_eq!(
        canonical_tdoc("S3 269000", &sa3),
        Some("S3-269000".to_owned())
    );
    assert_eq!(
        canonical_tdoc("S3269000", &sa3),
        Some("S3-269000".to_owned())
    );
    assert_eq!(
        canonical_tdoc("x S3-269000.zip", &sa3),
        Some("S3-269000".to_owned())
    );
    assert_eq!(canonical_tdoc("S3-26900", &sa3), None);
    assert_eq!(canonical_tdoc("S3-2690001", &sa3), None);
    assert_eq!(canonical_tdoc("S3-26abcd", &sa3), None);
    assert_eq!(canonical_tdoc("S2-2600001", &sa3), None);
    assert_eq!(
        canonical_tdoc("S3-240001", &sa3),
        Some("S3-240001".to_owned())
    );

    let sa2 = SessionPolicy::sa2();
    assert_eq!(
        canonical_tdoc("s2\u{2011}2600001", &sa2),
        Some("S2-2600001".to_owned())
    );
    assert_eq!(canonical_tdoc("S2-260001", &sa2), None);
    assert_eq!(canonical_tdoc("S3-269001", &sa2), None);

    assert_eq!(
        normalize_decision("Not-Treated", &sa3).as_deref(),
        Some("not treated")
    );
    assert_eq!(
        normalize_decision("email-approval", &sa3).as_deref(),
        Some("email approval")
    );
    assert_eq!(normalize_decision("-", &sa3), None);
    assert_eq!(normalize_type("draft cr", &sa3).as_deref(), Some("draftCR"));
    assert_eq!(
        normalize_type("WID revised", &sa3).as_deref(),
        Some("WID revised")
    );
    assert_eq!(normalize_for("approval", &sa3).as_deref(), Some("Approval"));
    assert_eq!(normalize_for("-", &sa3), None);

    // Generic dialect (SA2 template) has empty vocabularies: pass through
    // normalized raw values (decisions lowercased by the dialect method).
    assert_eq!(
        normalize_decision("Revised", &sa2).as_deref(),
        Some("revised")
    );
    assert_eq!(
        normalize_type("Draft CR", &sa2).as_deref(),
        Some("Draft CR")
    );
    assert_eq!(normalize_for("approval", &sa2).as_deref(), Some("approval"));

    // Custom policy vocabularies override the built-in tables.
    let mut custom = SessionPolicy::sa2();
    custom
        .agenda
        .decisions
        .aliases
        .insert("revised".to_owned(), "Accepted".to_owned());
    custom
        .agenda
        .types
        .aliases
        .insert("draft cr".to_owned(), "CR draft".to_owned());
    custom
        .agenda
        .for_actions
        .aliases
        .insert("approval".to_owned(), "Approve".to_owned());
    assert_eq!(
        normalize_decision("Revised", &custom).as_deref(),
        Some("Accepted")
    );
    assert_eq!(
        normalize_type("Draft CR", &custom).as_deref(),
        Some("CR draft")
    );
    assert_eq!(
        normalize_for("approval", &custom).as_deref(),
        Some("Approve")
    );
}

// ---------------------------------------------------------------------------
// Synthetic SA3 fixture replay
// ---------------------------------------------------------------------------

fn fixture_result() -> ParsedAgendaHtml {
    let bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    parse_agenda_html_bytes(&bytes, &SessionPolicy::sa3(), None)
        .expect("synthetic agenda fixture decodes and parses")
}

#[test]
fn fixture_replay_sa3_exact_header_and_counts() {
    let result = fixture_result();
    assert_eq!(
        result.header,
        [
            "Agenda item",
            "Agenda item description",
            "TDoc #",
            "Document title",
            "Source/company",
            "Document type",
            "For",
            "Available",
            "Treated",
            "TDoc Status",
            "Withdrawn",
            "Revised to",
            "Is revision of",
        ]
    );
    assert_eq!(result.raw_row_count, 23);
    assert_eq!(result.rows.len(), 22);
    assert_eq!(
        result.source_timestamp.as_deref(),
        Some("2026-10-16T14:37:00")
    );
    assert_eq!(
        result.issues,
        [LineageIssue::new(
            "inferred_open",
            Some("S3-269000".to_owned()),
            "Decision cell was empty; projected as 'open'",
        )]
    );
}

#[derive(Debug, PartialEq, Eq)]
struct ExpectedRow<'a> {
    tdoc: &'a str,
    agenda_item: Option<&'a str>,
    topic: Option<&'a str>,
    title: &'a str,
    source: &'a str,
    doc_type: Option<&'a str>,
    for_action: Option<&'a str>,
    avail: Option<bool>,
    treated: Option<bool>,
    treated_note: Option<&'a str>,
    decision: Option<&'a str>,
    withdrawn: Option<bool>,
    replaced_by: Option<&'a str>,
    replaces: Option<&'a str>,
    zip_path: Option<&'a str>,
}

macro_rules! expected_row {
    (
        $tdoc:expr, $agenda_item:expr, $topic:expr, $title:expr, $source:expr,
        $doc_type:expr, $for_action:expr, $avail:expr, $treated:expr, $treated_note:expr,
        $decision:expr, $withdrawn:expr, $replaced_by:expr, $replaces:expr, $zip_path:expr $(,)?
    ) => {
        ExpectedRow {
            tdoc: $tdoc,
            agenda_item: $agenda_item,
            topic: $topic,
            title: $title,
            source: $source,
            doc_type: $doc_type,
            for_action: $for_action,
            avail: $avail,
            treated: $treated,
            treated_note: $treated_note,
            decision: $decision,
            withdrawn: $withdrawn,
            replaced_by: $replaced_by,
            replaces: $replaces,
            zip_path: $zip_path,
        }
    };
}

#[test]
fn fixture_replay_sa3_exact_rows() {
    let result = fixture_result();
    let expected: [ExpectedRow<'_>; 22] = [
        expected_row!(
            "S3-269000",
            Some("5.1"),
            Some("Synthetic security topics"),
            "Fictional open CR & notes",
            "Firma Alpha",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(false),
            None,
            Some("open"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269001",
            Some("5.1"),
            Some("Synthetic security topics"),
            "Baseline CR on fictional interface",
            "Firma Alpha",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(true),
            Some("Delegates to check the fictional LS."),
            Some("revised"),
            Some(false),
            Some("S3-269002"),
            None,
            Some("docs/S3-269001.zip"),
        ),
        expected_row!(
            "S3-269002",
            Some("5.1"),
            Some("Synthetic security topics"),
            "Revision CR on fictional interface",
            "Firma Beta",
            Some("CR"),
            Some("Decision"),
            Some(true),
            Some(true),
            None,
            Some("agreed"),
            Some(false),
            None,
            Some("S3-269001"),
            None,
        ),
        expected_row!(
            "S3-269003",
            Some("5.2"),
            Some("Synthetic merge topic"),
            "Merge source one",
            "Firma Gamma",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(false),
            None,
            Some("revised"),
            Some(false),
            Some("S3-269004"),
            None,
            None,
        ),
        expected_row!(
            "S3-269004",
            Some("5.2"),
            Some("Synthetic merge topic"),
            "Merged CR result",
            "Firma Gamma",
            Some("CR"),
            Some("Decision"),
            Some(true),
            Some(true),
            None,
            Some("agreed"),
            Some(false),
            None,
            Some("S3-269003"),
            None,
        ),
        expected_row!(
            "S3-269005",
            Some("5.2"),
            Some("Synthetic merge topic"),
            "Merge source two",
            "Firma Delta",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(false),
            None,
            Some("revised"),
            Some(false),
            Some("S3-269004"),
            None,
            None,
        ),
        expected_row!(
            "S3-269006",
            Some("5.3"),
            Some("Synthetic ambiguity topic"),
            "Ambiguous source one",
            "Firma Alpha",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(false),
            None,
            Some("revised"),
            Some(false),
            Some("S3-269007"),
            None,
            None,
        ),
        expected_row!(
            "S3-269007",
            Some("5.3"),
            Some("Synthetic ambiguity topic"),
            "Ambiguous result",
            "Firma Alpha",
            Some("CR"),
            Some("Decision"),
            Some(true),
            Some(true),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269008",
            Some("5.3"),
            Some("Synthetic ambiguity topic"),
            "Ambiguous source two",
            "Firma Beta",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(false),
            None,
            Some("revised"),
            Some(false),
            Some("S3-269007"),
            None,
            None,
        ),
        expected_row!(
            "S3-269009",
            Some("5.4"),
            Some("Synthetic missing target topic"),
            "Revision with absent target",
            "Firma Gamma",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(false),
            None,
            Some("revised"),
            Some(false),
            Some("S3-269999"),
            None,
            None,
        ),
        expected_row!(
            "S3-269010",
            Some("5.5"),
            Some("Synthetic standalone replaces topic"),
            "Standalone replaces row",
            "Firma Delta",
            Some("CR"),
            Some("Decision"),
            Some(true),
            Some(true),
            None,
            Some("agreed"),
            Some(false),
            None,
            Some("S3-269011"),
            None,
        ),
        expected_row!(
            "S3-269012",
            Some("5.6"),
            Some("Synthetic missing replaced-by topic"),
            "Merged without replaced-by",
            "Firma Gamma",
            Some("CR"),
            Some("Decision"),
            Some(true),
            Some(true),
            None,
            Some("merged"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269013",
            Some("6.1"),
            Some("Synthetic LS topic"),
            "[Draft] Reply LS in on fictional quantum key schedule",
            "Firma Alpha",
            Some("LS in"),
            Some("Information"),
            Some(true),
            Some(false),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269014",
            Some("6.1"),
            Some("Synthetic LS topic"),
            "Reply LS out: fictional quantum key schedule",
            "Firma Alpha",
            Some("LS out"),
            Some("Decision"),
            Some(true),
            Some(true),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269015",
            Some("6.2"),
            Some("Synthetic LS tie topic"),
            "[Draft] LS in fictional spectrum sharing",
            "Firma Beta",
            Some("LS in"),
            Some("Information"),
            Some(true),
            Some(false),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269016",
            Some("6.2"),
            Some("Synthetic LS tie topic"),
            "[Draft] LS in fictional spectrum sharing",
            "Firma Gamma",
            Some("LS in"),
            Some("Information"),
            Some(true),
            Some(false),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269017",
            Some("6.2"),
            Some("Synthetic LS tie topic"),
            "Reply LS out: fictional spectrum sharing",
            "Firma Gamma",
            Some("LS out"),
            Some("Decision"),
            Some(true),
            Some(true),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269018",
            Some("6.3"),
            Some("Synthetic duplicate topic"),
            "Duplicate row one",
            "Firma Delta",
            Some("other"),
            Some("Information"),
            Some(true),
            Some(false),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269018",
            Some("6.4"),
            Some("Synthetic duplicate topic two"),
            "Duplicate row two",
            "Firma Delta",
            Some("other"),
            Some("Information"),
            Some(true),
            Some(false),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269019",
            Some("6.5"),
            Some("Synthetic cross-agenda topic"),
            "Cross-agenda revision",
            "Firma Alpha",
            Some("CR"),
            Some("Approval"),
            Some(true),
            Some(false),
            None,
            Some("revised"),
            Some(false),
            Some("S3-269002"),
            None,
            None,
        ),
        expected_row!(
            "S3-269020",
            Some("6.6"),
            Some("Synthetic NBSP topic"),
            "NBSP and-dash quirks",
            "Firma Beta",
            Some("draftCR"),
            Some("Discussion"),
            Some(true),
            Some(false),
            None,
            Some("agreed"),
            Some(false),
            None,
            None,
            None,
        ),
        expected_row!(
            "S3-269021",
            Some("6.7"),
            Some("Synthetic withdrawn topic"),
            "Withdrawn fictional CR",
            "Firma Gamma",
            Some("CR"),
            Some("Approval"),
            Some(false),
            Some(false),
            None,
            Some("not pursued"),
            Some(true),
            None,
            None,
            None,
        ),
    ];

    assert_eq!(result.rows.len(), expected.len());
    for (row, item) in result.rows.iter().zip(expected.iter()) {
        let actual = ExpectedRow {
            tdoc: row.tdoc.as_str(),
            agenda_item: row.agenda_item.as_deref(),
            topic: row.topic.as_deref(),
            title: row.title.as_str(),
            source: row.source.as_str(),
            doc_type: row.r#type.as_deref(),
            for_action: row.for_action.as_deref(),
            avail: row.avail,
            treated: row.treated,
            treated_note: row.treated_note.as_deref(),
            decision: row.decision.as_deref(),
            withdrawn: row.withdrawn,
            replaced_by: row.replaced_by.as_deref(),
            replaces: row.replaces.as_deref(),
            zip_path: row.zip_path.as_deref(),
        };
        assert_eq!(&actual, item, "row {}", row.tdoc);
    }
}

#[test]
fn fixture_raw_maps_preserve_cell_text_and_exclude_treated() {
    let result = fixture_result();

    for row in &result.rows {
        assert!(
            !row.raw.contains_key("treated"),
            "raw must exclude treated cell for {}",
            row.tdoc
        );
        let expected_len = if row.tdoc == "S3-269001" { 13 } else { 12 };
        assert_eq!(row.raw.len(), expected_len, "raw keys for {}", row.tdoc);
        for key in [
            "agenda",
            "topic",
            "tdoc",
            "title",
            "source",
            "type",
            "for_action",
            "avail",
            "decision",
            "wdrn",
            "replaced_by",
            "replaces",
        ] {
            assert!(
                row.raw.contains_key(key),
                "raw missing {key} for {}",
                row.tdoc
            );
        }
    }

    assert_eq!(
        result.rows[0].raw,
        raw_map(&[
            ("agenda", ""),
            ("topic", ""),
            ("tdoc", "S3-269000"),
            ("title", "Fictional open CR & notes"),
            ("source", "Firma Alpha"),
            ("type", "CR"),
            ("for_action", "Approval"),
            ("avail", "Yes"),
            ("decision", ""),
            ("wdrn", "No"),
            ("replaced_by", ""),
            ("replaces", ""),
        ])
    );
    assert_eq!(
        result.rows[1].raw,
        raw_map(&[
            ("agenda", "5.1"),
            ("topic", "Synthetic security topics"),
            ("tdoc", "S3-269001"),
            ("title", "Baseline CR on fictional interface"),
            ("source", "Firma Alpha"),
            ("type", "CR"),
            ("for_action", "Approval"),
            ("avail", "Yes"),
            ("decision", "Revised"),
            ("wdrn", "No"),
            ("replaced_by", "S3-269002"),
            ("replaces", ""),
            ("treated_note", "Delegates to check the fictional LS."),
        ])
    );
    assert_eq!(
        result.rows[20].raw,
        raw_map(&[
            ("agenda", "6.6"),
            ("topic", "Synthetic NBSP topic"),
            ("tdoc", "S3-269020"),
            ("title", "NBSP and-dash quirks"),
            ("source", "Firma Beta"),
            ("type", "draft CR"),
            ("for_action", "Discussion"),
            ("avail", "Yes"),
            ("decision", "Agreed"),
            ("wdrn", "No"),
            ("replaced_by", ""),
            ("replaces", ""),
        ])
    );
}

#[test]
fn fixture_file_entry_point_matches_bytes_entry_point() {
    let policy = SessionPolicy::sa3();
    let path = fixture_path("agenda/agenda_synthetic.htm");
    let from_file = parse_agenda_file(&path, &policy).expect("fixture file parses");
    let from_file_override =
        parse_agenda_file_with_encoding(&path, &policy, Some("utf-8")).expect("explicit utf-8");
    let from_bytes = parse_agenda_html_bytes(&fs::read(&path).unwrap(), &policy, None).unwrap();
    let from_text = parse_agenda_html_str(&fs::read_to_string(&path).unwrap(), &policy);
    assert_eq!(from_file, from_bytes);
    assert_eq!(from_file_override, from_bytes);
    assert_eq!(from_text, from_bytes);

    let missing = fixture_path("agenda/does_not_exist.htm");
    let error = parse_agenda_file(&missing, &policy).expect_err("missing file is an IO error");
    assert!(matches!(error, AgendaHtmlError::Io { .. }));
}

// ---------------------------------------------------------------------------
// Encoding fallback and malformed markup
// ---------------------------------------------------------------------------

#[test]
fn bytes_decode_utf8_bom_meta_charset_cp1252_and_overrides() {
    let policy = SessionPolicy::sa3();
    let html = "<html><head><meta charset=\"utf-8\"></head><body><table>\
        <tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S3&#x2011;269001</td><td>Caf\u{e9}</td></tr>\
        </table></body></html>";

    // Valid UTF-8 with a BOM is stripped before parsing.
    let mut bom = vec![0xef, 0xbb, 0xbf];
    bom.extend_from_slice(html.as_bytes());
    let from_bom = parse_agenda_html_bytes(&bom, &policy, None).unwrap();
    assert_eq!(from_bom.rows.len(), 1);
    assert_eq!(from_bom.rows[0].title, "Café");
    assert_eq!(from_bom.rows[0].tdoc, "S3-269001");

    // Valid UTF-8 without meta declaration.
    let utf8 = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(utf8.rows[0].title, "Café");

    // cp1252 bytes with smart quotes, an em dash and é. Without a declaration
    // UTF-8 decoding fails, then Windows-1252 fallback decodes the bytes.
    let cp1252_html: &[u8] = b"<html><body><table>\
        <tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S3-269001</td><td>Caf\xe9 \x93quoted\x94 A\x97B</td></tr>\
        </table></body></html>";
    let fallback = parse_agenda_html_bytes(cp1252_html, &policy, None).unwrap();
    assert_eq!(fallback.rows.len(), 1);
    assert_eq!(fallback.rows[0].title, "Café “quoted” A-B");

    // Declared meta charset is consulted before the cp1252 fallback.
    let declared: &[u8] = b"<html><head><meta charset=\"windows-1252\"></head><body><table>\
        <tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S3-269001</td><td>\x80 \x99</td></tr>\
        </table></body></html>";
    let from_meta = parse_agenda_html_bytes(declared, &policy, None).unwrap();
    assert_eq!(from_meta.rows[0].title, "€ ™");

    // http-equiv meta form.
    let http_equiv: &[u8] = b"<html><head><meta http-equiv=\"Content-Type\" \
        content=\"text/html; charset=iso-8859-1\"></head><body><table>\
        <tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S3-269001</td><td>\xe9</td></tr>\
        </table></body></html>";
    let from_http_equiv = parse_agenda_html_bytes(http_equiv, &policy, None).unwrap();
    assert_eq!(from_http_equiv.rows[0].title, "é");

    // Explicit override is honored (latin1 alias decodes cp1252 bytes), and an
    // explicit utf-8 override decodes valid UTF-8 even when meta says cp1252.
    let latin1 = parse_agenda_html_bytes(cp1252_html, &policy, Some("latin1")).unwrap();
    assert_eq!(latin1.rows[0].title, "Café “quoted” A-B");
    let override_utf8 = parse_agenda_html_bytes(
        b"<table><tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
          <tr><td>1</td><td>T</td><td>S3-269001</td><td>\xc3\xa9</td></tr></table>",
        &policy,
        Some("utf-8"),
    )
    .unwrap();
    assert_eq!(override_utf8.rows[0].title, "é");
    let override_cp1252 = parse_agenda_html_bytes(
        b"<table><tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
          <tr><td>1</td><td>T</td><td>S3-269001</td><td>\xc3\xa9</td></tr></table>",
        &policy,
        Some("windows-1252"),
    )
    .unwrap();
    assert_eq!(override_cp1252.rows[0].title, "Ã©");

    let error = parse_agenda_html_bytes(b"<table></table>", &policy, Some("bogus-encoding"))
        .expect_err("unknown explicit encoding is rejected");
    assert!(
        matches!(error, AgendaHtmlError::UnsupportedEncoding(ref label) if label == "bogus-encoding")
    );
}

#[test]
fn malformed_markup_and_legacy_tag_soup_are_tolerated() {
    let policy = SessionPolicy::sa3();
    let html = "<!DOCTYPE html><html><head><style>.x{color:red}</style>\
        <script>var fake = '<table><tr><td>S3-269999</td></tr></table>';</script></head>\
        <body><!-- <td>S3-269998</td> --><table border=1>\
        <thead><th>Agenda item</th><th>Agenda item description</th><th>TDoc #</th>\
        <th>Document title</th><th>Source/company</th><th>Document type</th><th>For</th>\
        <th>Available</th><th>Treated</th><th>TDoc Status</th><th>Withdrawn</th>\
        <th>Revised to</th><th>Is revision of</th></thead>\
        <tr><td>5.1</td><td>Tag soup topic</td><TD>S3&#x2011;269001</TH>\
        <td>A &amp; B&#8211;C &lt; literal < D</td><td>Firma Alpha</td><td>draft CR</td>\
        <td>Approval</td><td>Yes</td><td>Yes<br>inline note</td><td>Agreed</td>\
        <td>No</td><td></td><td></td></tr>\
        <script>document.write('<td>S3-269997</td>');</script>\
        <tr><td>&nbsp;</td><td>&nbsp;</td><td><a href='docs\\S3-269002.zip' \
        name=\"ignored\"><span>S3-269002</span></a></td>\
        <td>Second</td><td>Firma Beta</td><td>CR</td><td>Decision</td><td>No</td>\
        <td><span class=\"tooltiptext\">Line one<br>Line two</span>Yes</td>\
        <td>&nbsp;</td><td>Yes</td><td><a href=\"docs/S3-269003.zip\">S3-269003</a></td>\
        <td>S3-269001</td></tr>\
        <tr><td>6.1</td><td>Heading only</td><td>&nbsp;</td><td>&nbsp;</td>\
        <td>&nbsp;</td><td>&nbsp;</td><td>&nbsp;</td><td>&nbsp;</td><td>&nbsp;</td>\
        <td>&nbsp;</td><td>&nbsp;</td><td>&nbsp;</td><td>&nbsp;</td></tr>\
        <tr><td>&nbsp;</td><td>&nbsp;</td><td>not-a-tdoc</td><td>Malformed</td>\
        <td>Firma Gamma</td><td>CR</td><td>Approval</td><td>Yes</td><td>No</td>\
        <td>Agreed</td><td>No</td><td></td><td></td></tr>\
        ";

    // No closing </table>, </body>, </html>, and the final row is truncated.
    let result = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.raw_row_count, 4);
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.issues.len(), 1);
    assert_eq!(result.issues[0].kind, "inferred_open");
    assert_eq!(result.issues[0].tdoc.as_deref(), Some("S3-269002"));

    let first = &result.rows[0];
    assert_eq!(first.tdoc, "S3-269001");
    assert_eq!(first.raw["title"].as_str(), "A & B-C < literal < D");
    assert_eq!(first.r#type.as_deref(), Some("draftCR"));
    assert_eq!(first.treated, Some(true));
    assert_eq!(first.treated_note.as_deref(), Some("inline note"));
    assert_eq!(first.decision.as_deref(), Some("agreed"));

    let second = &result.rows[1];
    assert_eq!(second.tdoc, "S3-269002");
    assert_eq!(second.agenda_item.as_deref(), Some("5.1"));
    assert_eq!(second.topic.as_deref(), Some("Tag soup topic"));
    assert_eq!(second.zip_path.as_deref(), Some("docs/S3-269002.zip"));
    assert_eq!(second.treated, Some(true));
    assert_eq!(second.treated_note.as_deref(), Some("Line one\nLine two"));
    assert_eq!(second.decision.as_deref(), Some("open"));
    assert_eq!(second.withdrawn, Some(true));
    assert_eq!(second.replaced_by.as_deref(), Some("S3-269003"));
    assert_eq!(second.replaces.as_deref(), Some("S3-269001"));
    assert_eq!(second.raw["tdoc"].as_str(), "S3-269002");
    assert_eq!(second.raw["title"].as_str(), "Second");
    assert_eq!(second.raw["decision"].as_str(), "");
    assert_eq!(second.raw["treated_note"].as_str(), "Line one\nLine two");
    assert!(!second.raw.contains_key("treated"));
}

#[test]
fn truncated_document_without_closing_tags_still_finishes_open_cell() {
    let policy = SessionPolicy::sa3();
    let html = "<table><tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S3-269001</td><td>Open title";
    let result = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].tdoc, "S3-269001");
    assert_eq!(result.rows[0].title, "Open title");

    // A trailing incomplete tag at EOF is ignored without polluting an open
    // cell or panicking.
    let truncated_tag = "<table><tr><th>agenda</th><th>topic</th><th>tdoc</th><th>title</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S3-269001</td><td>Title<td";
    let result = parse_agenda_html_bytes(truncated_tag.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].title, "Title");
}

#[test]
fn header_aliases_reordered_unknown_and_duplicate_mapping() {
    let policy = SessionPolicy::sa3();

    // All 13 SA3 aliases in deliberately non-fixed order.
    let html = "<table><tr>\
        <th>Document title</th><th>Temp Doc</th><th>Agenda item</th><th>Company</th>\
        <th>Agenda item description</th><th>Doc Type</th><th>Action</th><th>Availability</th>\
        <th>Handled</th><th>TDoc Status</th><th>Withdrawn</th><th>Superseded By</th>\
        <th>Baseline</th></tr>\
        <tr><td>Reordered title</td><td>S3-269001</td><td>7.1</td><td>Firma Alpha</td>\
        <td>Reordered topic</td><td>CR</td><td>approval</td><td>Y</td><td>No</td>\
        <td>Agreed</td><td>Yes</td><td>S3-269002</td><td>S3-269000</td></tr></table>";
    let result = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.rows.len(), 1);
    let row = &result.rows[0];
    assert_eq!(row.tdoc, "S3-269001");
    assert_eq!(row.title, "Reordered title");
    assert_eq!(row.agenda_item.as_deref(), Some("7.1"));
    assert_eq!(row.topic.as_deref(), Some("Reordered topic"));
    assert_eq!(row.source, "Firma Alpha");
    assert_eq!(row.r#type.as_deref(), Some("CR"));
    assert_eq!(row.for_action.as_deref(), Some("Approval"));
    assert_eq!(row.avail, Some(true));
    assert_eq!(row.treated, Some(false));
    assert_eq!(row.decision.as_deref(), Some("agreed"));
    assert_eq!(row.withdrawn, Some(true));
    assert_eq!(row.replaced_by.as_deref(), Some("S3-269002"));
    assert_eq!(row.replaces.as_deref(), Some("S3-269000"));

    // Unknown optional header is ignored when required columns resolve; a
    // duplicate canonical header uses the later column (legacy dict behavior).
    let html = "<table><tr><th>Agenda</th><th>Topic</th><th>TDoc</th><th>Unknown</th>\
        <th>TDoc</th><th>Title</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S3-269001</td><td>junk</td>\
        <td>S3-269002</td><td>Second wins</td></tr></table>";
    let result = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].tdoc, "S3-269002");
    assert_eq!(result.rows[0].title, "Second wins");
    assert!(!result.rows[0].raw.contains_key("unknown"));

    // Header length mismatch triggers the fixed-column fallback.
    let html = "<table><tr><th>Agenda</th><th>Topic</th><th>TDoc</th></tr>\
        <tr><td>1</td><td>Fallback topic</td><td>S3-269001</td><td>Fallback title</td>\
        <td>Firma Alpha</td><td>CR</td><td>Approval</td><td>Yes</td><td>No</td>\
        <td>Agreed</td><td>No</td><td></td><td></td></tr></table>";
    let result = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].tdoc, "S3-269001");
    assert_eq!(result.rows[0].title, "Fallback title");
    assert_eq!(result.rows[0].source, "Firma Alpha");
}

// ---------------------------------------------------------------------------
// Policy behavior (SA2/generic + custom dialect)
// ---------------------------------------------------------------------------

#[test]
fn sa2_generic_policy_accepts_only_its_family_and_width() {
    let policy = SessionPolicy::sa2();
    let html = "<table><tr>\
        <th>agenda</th><th>topic</th><th>tdoc</th><th>title</th><th>type</th>\
        <th>for_action</th><th>avail</th><th>treated</th><th>decision</th>\
        <th>wdrn</th><th>replaced_by</th><th>replaces</th></tr>\
        <tr><td>4.1</td><td>S2 topic</td><td>S2-2600001</td><td>SA2 revision</td>\
        <td>Draft CR</td><td>approval</td><td>Y</td><td>Yes</td><td>Revised</td>\
        <td>no</td><td>S2-2600002</td><td>S2-2600000</td></tr>\
        <tr><td></td><td></td><td>S3-269001</td><td>Cross group ignored</td>\
        <td>CR</td><td>Approval</td><td>Yes</td><td>No</td><td>Agreed</td>\
        <td>No</td><td></td><td></td></tr>\
        <tr><td></td><td></td><td>S2-260001</td><td>Wrong width ignored</td>\
        <td>CR</td><td>Approval</td><td>Yes</td><td>No</td><td>Agreed</td>\
        <td>No</td><td></td><td></td></tr>\
        <tr><td>4.2</td><td>Second topic</td><td>S2-2600003</td><td>Inferred open</td>\
        <td>CR</td><td>Decision</td><td>Yes</td><td>No</td><td></td>\
        <td>No</td><td></td><td></td></tr></table>";
    let result = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.rows.len(), 2);
    assert_eq!(
        result
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S2-2600001", "S2-2600003"]
    );

    let first = &result.rows[0];
    assert_eq!(first.agenda_item.as_deref(), Some("4.1"));
    assert_eq!(first.topic.as_deref(), Some("S2 topic"));
    assert_eq!(first.title, "SA2 revision");
    // Generic dialect has empty vocabularies: normalized pass-through.
    assert_eq!(first.r#type.as_deref(), Some("Draft CR"));
    assert_eq!(first.for_action.as_deref(), Some("approval"));
    assert_eq!(first.decision.as_deref(), Some("revised"));
    assert_eq!(first.avail, Some(true));
    assert_eq!(first.treated, Some(true));
    assert_eq!(first.withdrawn, Some(false));
    assert_eq!(first.replaced_by.as_deref(), Some("S2-2600002"));
    assert_eq!(first.replaces.as_deref(), Some("S2-2600000"));

    let second = &result.rows[1];
    assert_eq!(second.agenda_item.as_deref(), Some("4.2"));
    assert_eq!(second.topic.as_deref(), Some("Second topic"));
    assert_eq!(second.decision.as_deref(), Some("open"));
    assert_eq!(
        result.issues,
        [LineageIssue::new(
            "inferred_open",
            Some("S2-2600003".to_owned()),
            "Decision cell was empty; projected as 'open'",
        )]
    );
}

#[test]
fn custom_policy_aliases_drive_headers_and_vocabularies() {
    let mut policy = SessionPolicy::sa2();
    policy
        .agenda
        .column_aliases
        .entry("title".to_owned())
        .or_default()
        .push("my_heading".to_owned());
    policy
        .agenda
        .decisions
        .aliases
        .insert("revised".to_owned(), "Accepted".to_owned());
    policy
        .agenda
        .types
        .aliases
        .insert("draft cr".to_owned(), "CR draft".to_owned());
    policy
        .agenda
        .for_actions
        .aliases
        .insert("approval".to_owned(), "Approve".to_owned());

    let html = "<table><tr><th>Agenda</th><th>Topic</th><th>TDoc</th><th>My Heading</th>\
        <th>Type</th><th>For Action</th><th>Decision</th></tr>\
        <tr><td>1</td><td>Topic</td><td>S2-2600001</td><td>Custom title</td>\
        <td>Draft CR</td><td>approval</td><td>Revised</td></tr></table>";
    let result = parse_agenda_html_bytes(html.as_bytes(), &policy, None).unwrap();
    assert_eq!(result.rows.len(), 1);
    let row = &result.rows[0];
    assert_eq!(row.title, "Custom title");
    assert_eq!(row.r#type.as_deref(), Some("CR draft"));
    assert_eq!(row.for_action.as_deref(), Some("Approve"));
    assert_eq!(row.decision.as_deref(), Some("Accepted"));
}

// ---------------------------------------------------------------------------
// Shared interpret_rows/cell API for S6-14
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn lineaged_row(
    agenda: &str,
    topic: &str,
    tdoc: AgendaCell,
    title: &str,
    decision: &str,
    treated: AgendaCell,
    replaced_by: AgendaCell,
    replaces: AgendaCell,
) -> BTreeMap<String, AgendaCell> {
    map(&[
        ("agenda", cell(agenda)),
        ("topic", cell(topic)),
        ("tdoc", tdoc),
        ("title", cell(title)),
        ("source", cell("Firma Alpha")),
        ("type", cell("draft cr")),
        ("for_action", cell("approval")),
        ("avail", cell("Yes")),
        ("treated", treated),
        ("decision", cell(decision)),
        ("wdrn", cell("No")),
        ("replaced_by", replaced_by),
        ("replaces", replaces),
    ])
}

#[test]
fn shared_interpret_rows_handles_excel_style_cells_and_anchors() {
    let policy = SessionPolicy::sa3();

    let rows = vec![
        // Heading row: sets continuation state but produces no row.
        map(&[
            ("agenda", cell("5.1")),
            ("topic", cell("Topic A")),
            ("tdoc", cell("\u{a0}")),
        ]),
        // Continuation row inherits agenda/topic; inline treated remainder note;
        // empty decision is inferred open.
        lineaged_row(
            "",
            "",
            cell(" S3-269001 "),
            " Title one ",
            "",
            cell("Yes delegates to check"),
            cell("S3-269002"),
            cell("S3-269000"),
        ),
        // Topic override, anchor-name TDoc wins over href while the zip path
        // comes from the normalized href; replaced_by checks href then name.
        lineaged_row(
            "",
            "Topic B",
            AgendaCell {
                text: String::new(),
                note: String::new(),
                anchors: vec![AgendaAnchor {
                    href: Some("docs\\S3-269004.zip".to_owned()),
                    name: Some("S3-269003".to_owned()),
                }],
            },
            "Title two",
            "Agreed",
            cell("Yes").with_note("Tooltip line\nline two"),
            AgendaCell {
                text: String::new(),
                note: String::new(),
                anchors: vec![AgendaAnchor {
                    href: Some("docs/whatever.zip".to_owned()),
                    name: Some("S3-269005".to_owned()),
                }],
            },
            cell("S3-269006"),
        ),
        // Invalid width and cross-group cells are ignored like heading rows.
        lineaged_row(
            "5.2",
            "Ignored",
            cell("S3-26901"),
            "Wrong width ignored",
            "Agreed",
            cell("No"),
            cell(""),
            cell(""),
        ),
        lineaged_row(
            "5.2",
            "Ignored",
            cell("S2-2600001"),
            "Cross group ignored",
            "Agreed",
            cell("No"),
            cell(""),
            cell(""),
        ),
        // Missing tdoc key entirely: heading row.
        map(&[
            ("agenda", cell("5.3")),
            ("topic", cell("Topic C")),
            ("title", cell("No TDoc key")),
        ]),
    ];

    let (parsed, issues) = interpret_rows(&rows, &policy);
    assert_eq!(parsed.len(), 2);
    assert_eq!(
        issues,
        [LineageIssue::new(
            "inferred_open",
            Some("S3-269001".to_owned()),
            "Decision cell was empty; projected as 'open'",
        )]
    );

    let first = &parsed[0];
    assert_eq!(
        first,
        &AgendaRow {
            tdoc: "S3-269001".to_owned(),
            agenda_item: Some("5.1".to_owned()),
            topic: Some("Topic A".to_owned()),
            title: "Title one".to_owned(),
            source: "Firma Alpha".to_owned(),
            r#type: Some("draftCR".to_owned()),
            for_action: Some("Approval".to_owned()),
            avail: Some(true),
            treated: Some(true),
            treated_note: Some("delegates to check".to_owned()),
            decision: Some("open".to_owned()),
            withdrawn: Some(false),
            replaced_by: Some("S3-269002".to_owned()),
            replaces: Some("S3-269000".to_owned()),
            zip_path: None,
            raw: raw_map(&[
                ("agenda", ""),
                ("topic", ""),
                ("tdoc", "S3-269001"),
                ("title", "Title one"),
                ("source", "Firma Alpha"),
                ("type", "draft cr"),
                ("for_action", "approval"),
                ("avail", "Yes"),
                ("decision", ""),
                ("wdrn", "No"),
                ("replaced_by", "S3-269002"),
                ("replaces", "S3-269000"),
                ("treated_note", "delegates to check"),
            ]),
        }
    );

    let second = &parsed[1];
    assert_eq!(second.tdoc, "S3-269003");
    assert_eq!(second.agenda_item.as_deref(), Some("5.1"));
    assert_eq!(second.topic.as_deref(), Some("Topic B"));
    assert_eq!(second.title, "Title two");
    assert_eq!(second.treated, Some(true));
    assert_eq!(
        second.treated_note.as_deref(),
        Some("Tooltip line\nline two")
    );
    assert_eq!(second.decision.as_deref(), Some("agreed"));
    assert_eq!(second.zip_path.as_deref(), Some("docs/S3-269004.zip"));
    assert_eq!(second.replaced_by.as_deref(), Some("S3-269005"));
    assert_eq!(second.replaces.as_deref(), Some("S3-269006"));
    assert_eq!(second.raw["tdoc"].as_str(), "");
    assert_eq!(second.raw["replaced_by"].as_str(), "");
    assert_eq!(
        second.raw["treated_note"].as_str(),
        "Tooltip line\nline two"
    );
    assert!(!second.raw.contains_key("treated"));
}

#[test]
fn treated_cell_parsing_and_anchor_extraction_edge_cases() {
    let policy = SessionPolicy::sa3();

    // Inline notes, tooltip precedence, "No" prefix and unrecognized values.
    let rows = vec![
        lineaged_row(
            "1",
            "T",
            cell("S3-269001"),
            "Inline note",
            "Agreed",
            cell("Yes inline note"),
            cell(""),
            cell(""),
        ),
        lineaged_row(
            "",
            "",
            AgendaCell {
                text: "S3-269002".to_owned(),
                note: String::new(),
                anchors: vec![AgendaAnchor {
                    href: Some("docs\\S3-269002.zip".to_owned()),
                    name: None,
                }],
            },
            "Tooltip beats inline",
            "Agreed",
            cell("Yes inline loses").with_note("Tooltip wins"),
            cell(""),
            cell(""),
        ),
        lineaged_row(
            "",
            "",
            cell("S3-269003"),
            "No prefix",
            "Agreed",
            cell("No because reasons"),
            cell(""),
            cell(""),
        ),
        lineaged_row(
            "",
            "",
            cell("S3-269004"),
            "Unrecognized treated value",
            "Agreed",
            cell("Maybe"),
            cell(""),
            cell(""),
        ),
        lineaged_row(
            "",
            "",
            cell("S3-269005"),
            "Anchored replaces via name fallback",
            "Agreed",
            cell("No"),
            cell(""),
            AgendaCell {
                text: String::new(),
                note: String::new(),
                anchors: vec![AgendaAnchor {
                    href: Some("docs/no-tdoc-here.zip".to_owned()),
                    name: Some("S3-269006".to_owned()),
                }],
            },
        ),
    ];

    let (parsed, issues) = interpret_rows(&rows, &policy);
    assert!(issues.is_empty());
    assert_eq!(parsed.len(), 5);

    assert_eq!(parsed[0].treated, Some(true));
    assert_eq!(parsed[0].treated_note.as_deref(), Some("inline note"));
    assert_eq!(parsed[1].treated, Some(true));
    assert_eq!(parsed[1].treated_note.as_deref(), Some("Tooltip wins"));
    assert_eq!(parsed[1].zip_path.as_deref(), Some("docs/S3-269002.zip"));
    assert_eq!(parsed[2].treated, Some(false));
    assert_eq!(parsed[2].treated_note.as_deref(), Some("because reasons"));
    assert_eq!(parsed[3].treated, None);
    assert_eq!(parsed[3].treated_note, None);
    assert_eq!(parsed[4].replaces.as_deref(), Some("S3-269006"));
    assert_eq!(parsed[4].treated, Some(false));
}
