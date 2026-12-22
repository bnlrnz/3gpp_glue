//! Parser and synthetic fixture tests for the policy-driven Mirko Excel
//! allocation workbook parser (S6-14). All TDocs/companies/meetings are
//! fictional fixture data; no network or real data is used.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};

use glue_3gpp::workbook::{Workbook, WorkbookError, WorkbookLimits};
use glue_meetings::ingest::agenda_html::{AgendaRow, LineageIssue};
use glue_meetings::ingest::agenda_lineage::{enrich_parsed_agenda, LineageEdge};
use glue_meetings::ingest::excel::{
    parse_allocation_excel_bytes, parse_allocation_excel_bytes_with_lineage,
    parse_allocation_excel_file, parse_allocation_excel_file_with_lineage,
    parse_allocation_workbook, parse_allocation_workbook_with_lineage, ExcelParseError,
};
use glue_meetings::policy::SessionPolicy;
use support::{
    allocation_workbook_bytes, build_xlsx_stored, fixture_path, read_fixture_bytes,
    read_fixture_json, XlsxSheet,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

fn sa3() -> SessionPolicy {
    SessionPolicy::sa3()
}

fn row_by_tdoc<'a>(rows: &'a [AgendaRow], tdoc: &str) -> &'a AgendaRow {
    rows.iter()
        .find(|row| row.tdoc == tdoc)
        .unwrap_or_else(|| panic!("missing row {tdoc}"))
}

fn raw_map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn edge(
    source: &str,
    target: &str,
    kind: &str,
    confidence: f64,
    verified: bool,
    reason: &str,
) -> LineageEdge {
    LineageEdge {
        source: source.to_owned(),
        target: target.to_owned(),
        kind: kind.to_owned(),
        confidence,
        verified,
        reason: reason.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Minimal raw-XML workbook builder for typed/sparse cells
// ---------------------------------------------------------------------------

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
</styleSheet>
"#;

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default());
        writer
            .start_file(name.as_str(), options)
            .expect("start deterministic zip member");
        writer
            .write_all(data)
            .expect("write deterministic zip member");
    }
    writer
        .finish()
        .expect("finish deterministic zip")
        .into_inner()
}

/// Build an `.xlsx` from ordered `(sheet_name, sheet_data_xml)` pairs.
fn build_raw_xlsx(sheets: &[(&str, &str)]) -> Vec<u8> {
    let mut content_types = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
"#,
    );
    for index in 0..sheets.len() {
        content_types.push_str(&format!(
            "  <Override PartName=\"/xl/worksheets/sheet{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\n",
            index + 1
        ));
    }
    content_types.push_str("</Types>\n");

    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;

    let mut workbook = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
"#,
    );
    let mut workbook_rels = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
"#,
    );
    for (index, (name, _)) in sheets.iter().enumerate() {
        let id = index + 1;
        workbook.push_str(&format!(
            "    <sheet name=\"{}\" sheetId=\"{id}\" r:id=\"rId{id}\"/>\n",
            xml_escape(name)
        ));
        workbook_rels.push_str(&format!(
            "  <Relationship Id=\"rId{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{id}.xml\"/>\n"
        ));
    }
    workbook.push_str("  </sheets>\n</workbook>\n");
    let styles_id = sheets.len() + 1;
    workbook_rels.push_str(&format!(
        "  <Relationship Id=\"rId{styles_id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\n</Relationships>\n"
    ));

    let mut entries: Vec<(String, Vec<u8>)> = vec![
        ("[Content_Types].xml".to_owned(), content_types.into_bytes()),
        ("_rels/.rels".to_owned(), package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml".to_owned(), workbook.into_bytes()),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_rels.into_bytes(),
        ),
        ("xl/styles.xml".to_owned(), STYLES_XML.as_bytes().to_vec()),
    ];
    for (index, (_, data)) in sheets.iter().enumerate() {
        let sheet_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\n  <sheetData>{data}</sheetData>\n</worksheet>\n"
        );
        entries.push((
            format!("xl/worksheets/sheet{}.xml", index + 1),
            sheet_xml.into_bytes(),
        ));
    }
    zip_entries(&entries)
}

fn inline_cell(reference: &str, text: &str) -> String {
    format!(
        r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
        xml_escape(text)
    )
}

fn simple_workbook(rows: &[Vec<&str>]) -> Vec<u8> {
    let rows = rows
        .iter()
        .map(|row| row.iter().map(|cell| (*cell).to_owned()).collect())
        .collect();
    build_xlsx_stored(&[XlsxSheet::new("TDoc_List", rows)])
}

// ---------------------------------------------------------------------------
// Committed synthetic fixture replay
// ---------------------------------------------------------------------------

#[test]
fn fixture_replay_sa3_exact_rows_header_counts_and_sheet_choice() {
    let fixture = read_fixture_json("agenda/allocation_rows.json");
    let bytes = read_fixture_bytes("agenda/allocation_synthetic.xlsx");
    let policy = sa3();

    let result = parse_allocation_excel_bytes(&bytes, &policy).expect("parse committed fixture");
    assert_eq!(result.source_timestamp, None);
    assert_eq!(
        result.header,
        [
            "AI",
            "Topic",
            "Temp Doc",
            "Document title",
            "Company",
            "Action",
            "Doc Type",
            "Availability",
            "Handled",
            "TDoc Status",
            "Withdrawn",
            "Superseded By",
            "Baseline",
        ]
    );
    assert_eq!(result.raw_row_count, 11);
    assert_eq!(
        result
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        [
            "S3-269001",
            "S3-269002",
            "S3-269003",
            "S3-269004",
            "S3-269005"
        ]
    );
    assert_eq!(
        result.issues,
        [LineageIssue::new(
            "inferred_open",
            Some("S3-269004".to_owned()),
            "Decision cell was empty; projected as 'open'",
        )]
    );

    // Fixture metadata: selected sheet, header canonical keys and alias table.
    let expected = &fixture["expected"];
    assert_eq!(
        expected["selected_sheet"],
        fixture["selected_sheet_preference"]["expected_selected_sheet"]
    );
    let canonical: Vec<String> = fixture["header_aliases"]
        .as_array()
        .expect("header_aliases")
        .iter()
        .map(|entry| {
            let header = entry["header"].as_str().expect("header");
            let expected = entry["canonical"].as_str().expect("canonical");
            let resolved = policy
                .agenda
                .resolve_column_key(header)
                .unwrap_or_else(|| panic!("header {header:?} must resolve"));
            assert_eq!(resolved, expected, "alias for {header:?}");
            resolved
        })
        .collect();
    assert_eq!(
        canonical,
        expected["header_canonical"]
            .as_array()
            .expect("header_canonical")
            .iter()
            .map(|value| value.as_str().expect("canonical").to_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(expected["header_row_number"], 2);
    assert_eq!(
        result
            .rows
            .iter()
            .map(|row| row.tdoc.clone())
            .collect::<Vec<_>>(),
        expected["data_tdoc_order"]
            .as_array()
            .expect("data_tdoc_order")
            .iter()
            .map(|value| value.as_str().expect("tdoc").to_owned())
            .collect::<Vec<_>>()
    );

    let first = row_by_tdoc(&result.rows, "S3-269001");
    assert_eq!(first.agenda_item.as_deref(), Some("5.1"));
    assert_eq!(first.topic.as_deref(), Some("Synthetic security topics"));
    assert_eq!(first.title, "Baseline CR on fictional interface");
    assert_eq!(first.source, "Firma Alpha");
    assert_eq!(first.r#type.as_deref(), Some("CR"));
    assert_eq!(first.for_action.as_deref(), Some("Approval"));
    assert_eq!(first.avail, Some(true));
    assert_eq!(first.treated, Some(true));
    assert_eq!(first.treated_note, None);
    assert_eq!(first.decision.as_deref(), Some("revised"));
    assert_eq!(first.withdrawn, Some(false));
    assert_eq!(first.replaced_by.as_deref(), Some("S3-269002"));
    assert_eq!(first.replaces, None);
    assert_eq!(first.zip_path, None);

    let second = row_by_tdoc(&result.rows, "S3-269002");
    assert_eq!(second.agenda_item.as_deref(), Some("5.1"));
    assert_eq!(second.topic.as_deref(), Some("Synthetic security topics"));
    assert_eq!(second.title, "Revision CR on fictional interface");
    assert_eq!(second.source, "Firma Beta");
    assert_eq!(second.r#type.as_deref(), Some("CR"));
    assert_eq!(second.for_action.as_deref(), Some("Decision"));
    assert_eq!(second.avail, Some(true));
    assert_eq!(second.treated, Some(true));
    assert_eq!(second.decision.as_deref(), Some("agreed"));
    assert_eq!(second.withdrawn, Some(false));
    assert_eq!(second.replaced_by, None);
    assert_eq!(second.replaces.as_deref(), Some("S3-269001"));

    let third = row_by_tdoc(&result.rows, "S3-269003");
    assert_eq!(third.agenda_item.as_deref(), Some("5.2"));
    assert_eq!(third.topic.as_deref(), Some("Synthetic withdrawn topic"));
    assert_eq!(third.decision.as_deref(), Some("not pursued"));
    assert_eq!(third.withdrawn, Some(true));
    assert_eq!(third.avail, Some(false));
    assert_eq!(third.treated, Some(false));

    let fourth = row_by_tdoc(&result.rows, "S3-269004");
    assert_eq!(fourth.decision.as_deref(), Some("open"));
    assert_eq!(fourth.withdrawn, Some(false));
    assert_eq!(
        result
            .issues
            .iter()
            .filter(|issue| issue.tdoc.as_deref() == Some("S3-269004"))
            .map(|issue| issue.kind.as_str())
            .collect::<Vec<_>>(),
        ["inferred_open"]
    );

    let fifth = row_by_tdoc(&result.rows, "S3-269005");
    assert_eq!(fifth.decision.as_deref(), Some("withdrawn"));
    assert_eq!(fifth.withdrawn, Some(true));
    assert_eq!(fifth.raw.get("wdrn").map(String::as_str), Some("Yes"));
    assert_eq!(
        fifth.raw.get("decision").map(String::as_str),
        Some("Withdrawn")
    );

    // Raw maps preserve normalized cell text and omit the treated column.
    assert_eq!(
        first.raw,
        raw_map(&[
            ("agenda", "5.1"),
            ("topic", "Synthetic security topics"),
            ("tdoc", "S3-269001"),
            ("title", "Baseline CR on fictional interface"),
            ("source", "Firma Alpha"),
            ("for_action", "Approval"),
            ("type", "CR"),
            ("avail", "Yes"),
            ("decision", "Revised"),
            ("wdrn", "No"),
            ("replaced_by", "S3-269002"),
            ("replaces", ""),
        ])
    );
    assert!(!first.raw.contains_key("treated"));

    // The committed workbook is byte-identical to the deterministic builder.
    assert_eq!(bytes, allocation_workbook_bytes());
    assert_eq!(
        parse_allocation_excel_bytes(allocation_workbook_bytes(), &policy).unwrap(),
        result
    );
}

#[test]
fn fixture_entry_points_agree_and_enrich_with_lineage() {
    let policy = sa3();
    let path = fixture_path("agenda/allocation_synthetic.xlsx");
    let bytes = fs::read(&path).expect("read fixture file");

    let parsed = parse_allocation_excel_file(&path, &policy).expect("parse fixture file");
    assert_eq!(
        parsed,
        parse_allocation_excel_bytes(&bytes, &policy).unwrap()
    );

    let mut workbook = Workbook::open(&path).expect("open fixture workbook");
    assert_eq!(
        parse_allocation_workbook(&mut workbook, &policy).unwrap(),
        parsed
    );

    let enriched = enrich_parsed_agenda(parsed.clone(), &policy);
    assert_eq!(
        enriched.edges,
        vec![edge("S3-269001", "S3-269002", "revision_of", 1.0, true, "")]
    );
    assert_eq!(
        enriched.issues,
        [LineageIssue::new(
            "inferred_open",
            Some("S3-269004".to_owned()),
            "Decision cell was empty; projected as 'open'",
        )]
    );
    assert_eq!(enriched.header, parsed.header);
    assert_eq!(enriched.raw_row_count, 11);

    assert_eq!(
        parse_allocation_excel_bytes_with_lineage(&bytes, &policy).unwrap(),
        enriched
    );
    assert_eq!(
        parse_allocation_excel_file_with_lineage(&path, &policy).unwrap(),
        enriched
    );
    let mut workbook = Workbook::open(&path).expect("open fixture workbook again");
    assert_eq!(
        parse_allocation_workbook_with_lineage(&mut workbook, &policy).unwrap(),
        enriched
    );
}

// ---------------------------------------------------------------------------
// Sheet preference, header detection and aliases
// ---------------------------------------------------------------------------

#[test]
fn selects_first_sheet_containing_marker_case_insensitively_then_first_sheet() {
    let policy = sa3();
    let header = ["TDoc", "Title", "Agenda", "Topic", "Decision"];
    let notes = XlsxSheet::new("Notes", vec![vec!["Not the allocation table".to_owned()]]);
    let allocation = XlsxSheet::new(
        "tdoc_allocation",
        vec![
            header.iter().map(|cell| (*cell).to_owned()).collect(),
            vec![
                "S3-269010".to_owned(),
                "Title".to_owned(),
                "1".to_owned(),
                "Topic".to_owned(),
                "Agreed".to_owned(),
            ],
        ],
    );
    let tail = XlsxSheet::new(
        "Another TDoc Sheet",
        vec![
            header.iter().map(|cell| (*cell).to_owned()).collect(),
            vec![
                "S3-269011".to_owned(),
                "Title".to_owned(),
                "1".to_owned(),
                "Topic".to_owned(),
                "Agreed".to_owned(),
            ],
        ],
    );
    let bytes = build_xlsx_stored(&[notes.clone(), allocation.clone(), tail]);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269010"]
    );

    // No marker sheet: fall back to the first worksheet.
    let fallback_bytes = build_xlsx_stored(&[
        XlsxSheet::new("Parameters", allocation.rows.clone()),
        XlsxSheet::new("Other", notes.rows.clone()),
    ]);
    let parsed = parse_allocation_excel_bytes(&fallback_bytes, &policy).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269010"]
    );

    // The marker itself is policy-driven.
    let mut custom = policy.clone();
    custom.agenda.excel.sheet_title_marker = "notes".to_owned();
    let fallback_bytes = build_xlsx_stored(&[
        XlsxSheet::new(
            "Notes",
            vec![
                header.iter().map(|cell| (*cell).to_owned()).collect(),
                vec![
                    "S3-269012".to_owned(),
                    "Title".to_owned(),
                    "1".to_owned(),
                    "Topic".to_owned(),
                    "Agreed".to_owned(),
                ],
            ],
        ),
        XlsxSheet::new("TDoc_List", allocation.rows.clone()),
    ]);
    let parsed = parse_allocation_excel_bytes(&fallback_bytes, &custom).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269012"]
    );
}

#[test]
fn header_must_be_within_configured_search_rows() {
    let policy = sa3();
    let header = ["TDoc", "Title", "Agenda", "Topic", "Decision"];

    let mut rows = vec![vec!["preamble".to_owned()]; 39];
    rows.push(header.iter().map(|cell| (*cell).to_owned()).collect());
    rows.push(vec![
        "S3-269020".to_owned(),
        "At row 40".to_owned(),
        "1".to_owned(),
        "Topic".to_owned(),
        "Agreed".to_owned(),
    ]);
    let bytes = build_xlsx_stored(&[XlsxSheet::new("TDoc_List", rows)]);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(parsed.rows.len(), 1);
    assert_eq!(parsed.rows[0].tdoc, "S3-269020");
    assert_eq!(
        parsed.header,
        header
            .iter()
            .map(|cell| (*cell).to_owned())
            .collect::<Vec<_>>()
    );

    let mut rows = vec![vec!["preamble".to_owned()]; 40];
    rows.push(header.iter().map(|cell| (*cell).to_owned()).collect());
    rows.push(vec![
        "S3-269021".to_owned(),
        "At row 41".to_owned(),
        "1".to_owned(),
        "Topic".to_owned(),
        "Agreed".to_owned(),
    ]);
    let bytes = build_xlsx_stored(&[XlsxSheet::new("TDoc_List", rows)]);
    assert!(matches!(
        parse_allocation_excel_bytes(&bytes, &policy),
        Err(ExcelParseError::HeaderNotFound)
    ));

    // A policy can shrink the search window.
    let mut custom = policy.clone();
    custom.agenda.excel.header_search_rows = 2;
    let bytes = build_xlsx_stored(&[XlsxSheet::new(
        "TDoc_List",
        vec![
            vec!["preamble".to_owned()],
            vec!["second preamble".to_owned()],
            header.iter().map(|cell| (*cell).to_owned()).collect(),
            vec![
                "S3-269022".to_owned(),
                "Too deep".to_owned(),
                "1".to_owned(),
                "Topic".to_owned(),
                "Agreed".to_owned(),
            ],
        ],
    )]);
    assert!(matches!(
        parse_allocation_excel_bytes(&bytes, &custom),
        Err(ExcelParseError::HeaderNotFound)
    ));
}

#[test]
fn header_requires_tdoc_and_agenda_topic_or_title() {
    let policy = sa3();

    for header in [
        vec!["Agenda", "Topic", "Title", "Decision"],
        vec!["TDoc", "Source", "Decision"],
    ] {
        let rows = vec![
            header.iter().map(|cell| (*cell).to_owned()).collect(),
            vec!["S3-269001".to_owned(); header.len()],
        ];
        let bytes = build_xlsx_stored(&[XlsxSheet::new("TDoc_List", rows)]);
        assert!(
            matches!(
                parse_allocation_excel_bytes(&bytes, &policy),
                Err(ExcelParseError::HeaderNotFound)
            ),
            "header {header:?} must not be detected"
        );
    }

    // TDoc + Title is sufficient without Agenda/Topic.
    let rows = vec![
        vec!["TDoc".to_owned(), "Title".to_owned(), "Decision".to_owned()],
        vec![
            "S3-269001".to_owned(),
            "Only title".to_owned(),
            "Agreed".to_owned(),
        ],
    ];
    let bytes = build_xlsx_stored(&[XlsxSheet::new("TDoc_List", rows)]);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(parsed.rows.len(), 1);
    assert_eq!(parsed.rows[0].title, "Only title");
    assert_eq!(parsed.rows[0].agenda_item, None);
    assert_eq!(parsed.rows[0].topic, None);
}

#[test]
fn aliases_reordered_duplicate_and_unknown_headers() {
    let policy = sa3();
    let rows = vec![
        vec![
            "Unknown column",
            "Revised to",
            "TDoc #",
            "Agenda item",
            "Agenda item description",
            "TDoc Status",
            "Is revision of",
            "Document title",
            "Source/company",
            "Document type",
            "For",
            "Available",
            "Treated",
            "Withdrawn",
        ],
        vec![
            "ignored value",
            "S3-269032",
            "S3-269031",
            "5.3.1.3.1",
            "Solutions (new/updates)",
            "Withdrawn",
            "S3-269030",
            "A#3 - KI#3.1 update",
            "Example Company",
            "pCR",
            "Approval",
            "Yes",
            "No",
            "No",
        ],
    ];
    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(parsed.rows.len(), 1);
    let row = &parsed.rows[0];
    assert_eq!(row.tdoc, "S3-269031");
    assert_eq!(row.agenda_item.as_deref(), Some("5.3.1.3.1"));
    assert_eq!(row.topic.as_deref(), Some("Solutions (new/updates)"));
    assert_eq!(row.title, "A#3 - KI#3.1 update");
    assert_eq!(row.source, "Example Company");
    assert_eq!(row.r#type.as_deref(), Some("pCR"));
    assert_eq!(row.for_action.as_deref(), Some("Approval"));
    assert_eq!(row.avail, Some(true));
    assert_eq!(row.treated, Some(false));
    assert_eq!(row.decision.as_deref(), Some("withdrawn"));
    assert_eq!(row.withdrawn, Some(true));
    assert_eq!(row.replaced_by.as_deref(), Some("S3-269032"));
    assert_eq!(row.replaces.as_deref(), Some("S3-269030"));
    assert!(!row.raw.contains_key("unknown_column"));
    assert_eq!(row.raw.get("wdrn").map(String::as_str), Some("Yes"));

    // Duplicate canonical headers: later column wins like legacy zip mapping.
    let duplicate_rows = vec![
        vec!["TDoc", "Title", "Temp Doc", "Agenda", "Topic", "Decision"],
        vec![
            "S3-269041",
            "Kept title",
            "S3-269042",
            "1",
            "Topic",
            "Agreed",
        ],
    ];
    let bytes = simple_workbook(&duplicate_rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(parsed.rows.len(), 1);
    assert_eq!(parsed.rows[0].tdoc, "S3-269042");
    assert_eq!(parsed.rows[0].title, "Kept title");
}

// ---------------------------------------------------------------------------
// Row scanning, blank stopping and limits
// ---------------------------------------------------------------------------

#[test]
fn blank_rows_in_middle_and_blank_run_stopping_rule() {
    let mut policy = sa3();
    policy.agenda.excel.consecutive_blank_rows = 3;

    let header = ["TDoc", "Title", "Agenda", "Topic", "Decision"];
    let blank = vec![""; 5];
    let mut rows: Vec<Vec<&str>> = vec![header.to_vec()];
    rows.push(vec!["S3-269051", "One", "1", "Topic", "Agreed"]);
    rows.push(blank.clone());
    rows.push(blank.clone());
    rows.push(vec!["S3-269052", "Two", "1", "Topic", "Agreed"]);
    // Three consecutive blank rows stop reading before S3-269053.
    rows.push(blank.clone());
    rows.push(blank.clone());
    rows.push(blank.clone());
    rows.push(vec!["S3-269053", "Three", "1", "Topic", "Agreed"]);
    rows.push(vec!["S3-269054", "Four", "1", "Topic", "Agreed"]);

    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269051", "S3-269052"]
    );
    // rows_read = header + data + blank + blank + data + 3 blanks = 8 rows;
    // body rows after header = 7.
    assert_eq!(parsed.raw_row_count, 7);

    // Blank rows below the limit are skipped and reading continues.
    policy.agenda.excel.consecutive_blank_rows = 4;
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269051", "S3-269052", "S3-269053", "S3-269054"]
    );
    assert_eq!(parsed.raw_row_count, 9);
}

#[test]
fn sparse_absent_rows_count_as_blanks_and_stop_reading() {
    let mut policy = sa3();
    policy.agenda.excel.consecutive_blank_rows = 2;

    let header = r#"<row r="1">"#.to_owned()
        + &inline_cell("A1", "TDoc")
        + &inline_cell("B1", "Title")
        + &inline_cell("C1", "Agenda")
        + &inline_cell("D1", "Topic")
        + &inline_cell("E1", "Decision")
        + "</row>";
    let data = |row: usize, tdoc: &str, title: &str| {
        format!(
            "<row r=\"{row}\">{}{}{}{}{}</row>",
            inline_cell(&format!("A{row}"), tdoc),
            inline_cell(&format!("B{row}"), title),
            inline_cell(&format!("C{row}"), "1"),
            inline_cell(&format!("D{row}"), "Topic"),
            inline_cell(&format!("E{row}"), "Agreed"),
        )
    };
    // Rows 1 header, 2 data, 3 absent, 4 data, 5/6 absent -> stop at row 6;
    // row 7 must not be read.
    let sheet_xml = format!(
        "{}{}{}{}",
        header,
        data(2, "S3-269061", "One"),
        data(4, "S3-269062", "Two"),
        data(7, "S3-269063", "Three"),
    );
    let bytes = build_raw_xlsx(&[("TDoc_List", &sheet_xml)]);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269061", "S3-269062"]
    );
    // Header at index 0; read through index 5 (row 6) -> 5 body rows.
    assert_eq!(parsed.raw_row_count, 5);

    policy.agenda.excel.consecutive_blank_rows = 3;
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269061", "S3-269062", "S3-269063"]
    );
    assert_eq!(parsed.raw_row_count, 6);
}

#[test]
fn max_rows_cap_is_policy_driven_and_includes_header() {
    let mut policy = sa3();
    policy.agenda.excel.max_rows = 3;

    let header = ["TDoc", "Title", "Agenda", "Topic", "Decision"];
    let rows = vec![
        header.to_vec(),
        vec!["S3-269071", "One", "1", "Topic", "Agreed"],
        vec!["S3-269072", "Two", "1", "Topic", "Agreed"],
        vec!["S3-269073", "Three", "1", "Topic", "Agreed"],
    ];
    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269071", "S3-269072"]
    );
    assert_eq!(parsed.raw_row_count, 2);

    // Header beyond the cap is not searched.
    policy.agenda.excel.max_rows = 1;
    let bytes = build_xlsx_stored(&[XlsxSheet::new(
        "TDoc_List",
        vec![
            vec!["preamble".to_owned()],
            header.iter().map(|cell| (*cell).to_owned()).collect(),
            vec![
                "S3-269071".to_owned(),
                "One".to_owned(),
                "1".to_owned(),
                "Topic".to_owned(),
                "Agreed".to_owned(),
            ],
        ],
    )]);
    assert!(matches!(
        parse_allocation_excel_bytes(&bytes, &policy),
        Err(ExcelParseError::HeaderNotFound)
    ));
}

// ---------------------------------------------------------------------------
// Withdrawn preprocessing, missing/empty cells and skipped rows
// ---------------------------------------------------------------------------

#[test]
fn decision_withdrawn_maps_wdrn_yes_even_when_column_is_absent_or_no() {
    let policy = sa3();
    let rows = vec![
        vec!["TDoc", "Title", "Decision", "Wdrn"],
        vec!["S3-269081", "One", " Withdrawn ", "No"],
        vec!["S3-269082", "Two", "not pursued", "Yes"],
        vec!["S3-269083", "Three", "withdrawn", ""],
        vec!["S3-269084", "Four", "Agreed", "No"],
    ];
    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();

    let one = row_by_tdoc(&parsed.rows, "S3-269081");
    assert_eq!(one.decision.as_deref(), Some("withdrawn"));
    assert_eq!(one.withdrawn, Some(true));
    assert_eq!(one.raw.get("wdrn").map(String::as_str), Some("Yes"));

    let two = row_by_tdoc(&parsed.rows, "S3-269082");
    assert_eq!(two.decision.as_deref(), Some("not pursued"));
    assert_eq!(two.withdrawn, Some(true));
    assert_eq!(two.raw.get("wdrn").map(String::as_str), Some("Yes"));

    let three = row_by_tdoc(&parsed.rows, "S3-269083");
    assert_eq!(three.decision.as_deref(), Some("withdrawn"));
    assert_eq!(three.withdrawn, Some(true));
    assert_eq!(three.raw.get("wdrn").map(String::as_str), Some("Yes"));

    let four = row_by_tdoc(&parsed.rows, "S3-269084");
    assert_eq!(four.decision.as_deref(), Some("agreed"));
    assert_eq!(four.withdrawn, Some(false));
    assert_eq!(four.raw.get("wdrn").map(String::as_str), Some("No"));

    // Without a Wdrn column, the preprocessing still inserts the canonical key.
    let rows = vec![
        vec!["TDoc", "Title", "Decision"],
        vec!["S3-269085", "Five", "Withdrawn"],
    ];
    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    let five = row_by_tdoc(&parsed.rows, "S3-269085");
    assert_eq!(five.withdrawn, Some(true));
    assert_eq!(five.raw.get("wdrn").map(String::as_str), Some("Yes"));
}

#[test]
fn missing_cells_and_missing_tdoc_rows_are_skipped_without_continuation() {
    let policy = sa3();
    let rows = vec![
        vec![
            "TDoc", "Title", "Agenda", "Topic", "Decision", "Avail", "Treated",
        ],
        vec!["", "", "5.1", "Heading without TDoc", "", "", ""],
        vec!["S3-269091", "One", "", "", "Agreed", "", ""],
        vec![
            "S3-269092",
            "",
            "5.2",
            "Heading with TDoc",
            "Agreed",
            "Yes",
            "No",
        ],
        vec!["S3-269093", "Three", "", "", "", "", ""],
        vec![
            "not-a-tdoc",
            "Wrong width",
            "9.9",
            "Ignored",
            "Agreed",
            "",
            "",
        ],
    ];
    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    // raw_row_count counts all non-header body rows, including skipped ones.
    assert_eq!(parsed.raw_row_count, 5);
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S3-269091", "S3-269092", "S3-269093"]
    );

    let one = row_by_tdoc(&parsed.rows, "S3-269091");
    // The heading row lacking a TDoc is skipped before interpretation, so the
    // first TDoc row has no inherited agenda/topic.
    assert_eq!(one.agenda_item, None);
    assert_eq!(one.topic, None);
    assert_eq!(one.title, "One");
    assert_eq!(one.source, "");
    assert_eq!(one.r#type, None);
    assert_eq!(one.for_action, None);
    assert_eq!(one.avail, None);
    assert_eq!(one.treated, None);
    assert_eq!(one.withdrawn, None);
    assert_eq!(one.decision.as_deref(), Some("agreed"));

    let two = row_by_tdoc(&parsed.rows, "S3-269092");
    assert_eq!(two.agenda_item.as_deref(), Some("5.2"));
    assert_eq!(two.topic.as_deref(), Some("Heading with TDoc"));
    assert_eq!(two.title, "");
    assert_eq!(two.avail, Some(true));
    assert_eq!(two.treated, Some(false));

    let three = row_by_tdoc(&parsed.rows, "S3-269093");
    // Continuation inherits agenda/topic from the previous interpreted row.
    assert_eq!(three.agenda_item.as_deref(), Some("5.2"));
    assert_eq!(three.topic.as_deref(), Some("Heading with TDoc"));
    assert_eq!(three.decision.as_deref(), Some("open"));
    assert_eq!(
        parsed.issues,
        [LineageIssue::new(
            "inferred_open",
            Some("S3-269093".to_owned()),
            "Decision cell was empty; projected as 'open'",
        )]
    );
}

// ---------------------------------------------------------------------------
// Typed cells, formulas, dates and numbers
// ---------------------------------------------------------------------------

#[test]
fn formula_date_numeric_boolean_and_error_cells_convert_like_legacy() {
    let policy = sa3();
    let header = r#"<row r="1">"#.to_owned()
        + &inline_cell("A1", "TDoc")
        + &inline_cell("B1", "Agenda")
        + &inline_cell("C1", "Topic")
        + &inline_cell("D1", "Title")
        + &inline_cell("E1", "Source")
        + &inline_cell("F1", "Type")
        + &inline_cell("G1", "For")
        + &inline_cell("H1", "Avail")
        + &inline_cell("I1", "Treated")
        + &inline_cell("J1", "Decision")
        + &inline_cell("K1", "Wdrn")
        + "</row>";
    let row2 = [
        r#"<row r="2">"#,
        &inline_cell("A2", "S3-269101"),
        r#"<c r="B2" t="n"><v>5.3</v></c>"#,
        r#"<c r="C2" t="d"><v>2025-10-13T12:59:02</v></c>"#,
        r#"<c r="D2" t="str"><f>"Cached formula title"</f><v>Cached formula title</v></c>"#,
        &inline_cell("E2", "Firma Alpha"),
        &inline_cell("F2", "CR"),
        &inline_cell("G2", "Approval"),
        r#"<c r="H2" t="b"><v>1</v></c>"#,
        r#"<c r="I2" t="b"><v>0</v></c>"#,
        &inline_cell("J2", "Agreed"),
        r#"<c r="K2" t="b"><v>0</v></c>"#,
        "</row>",
    ]
    .concat();
    let row3 = [
        r#"<row r="3">"#,
        &inline_cell("A3", "S3-269102"),
        r#"<c r="B3"><f>40+2</f><v>42</v></c>"#,
        r#"<c r="C3" t="e"><v>#N/A</v></c>"#,
        r#"<c r="D3" t="n"><v>33.123</v></c>"#,
        r#"<c r="E3" t="b"><v>1</v></c>"#,
        &inline_cell("F3", "CR"),
        &inline_cell("G3", "Information"),
        &inline_cell("H3", "No"),
        &inline_cell("I3", "Yes"),
        &inline_cell("J3", "Agreed"),
        &inline_cell("K3", "No"),
        "</row>",
    ]
    .concat();
    let sheet = format!("{header}{row2}{row3}");
    let bytes = build_raw_xlsx(&[("TDoc_List", &sheet)]);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(parsed.rows.len(), 2);

    let first = row_by_tdoc(&parsed.rows, "S3-269101");
    assert_eq!(first.agenda_item.as_deref(), Some("5.3"));
    assert_eq!(first.topic.as_deref(), Some("2025-10-13T12:59:02"));
    assert_eq!(first.title, "Cached formula title");
    assert_eq!(first.avail, Some(true));
    assert_eq!(first.treated, Some(false));
    assert_eq!(first.withdrawn, Some(false));
    assert_eq!(first.decision.as_deref(), Some("agreed"));
    assert_eq!(first.raw.get("agenda").map(String::as_str), Some("5.3"));
    assert_eq!(first.raw.get("avail").map(String::as_str), Some("Yes"));

    let second = row_by_tdoc(&parsed.rows, "S3-269102");
    assert_eq!(second.agenda_item.as_deref(), Some("42"));
    assert_eq!(second.topic.as_deref(), Some("#N/A"));
    assert_eq!(second.title, "33.123");
    assert_eq!(second.source, "Yes");
    assert_eq!(second.avail, Some(false));
    assert_eq!(second.treated, Some(true));
    assert_eq!(second.raw.get("agenda").map(String::as_str), Some("42"));
    assert_eq!(second.raw.get("title").map(String::as_str), Some("33.123"));
}

// ---------------------------------------------------------------------------
// Policy behavior (SA2/generic TDoc and vocabularies) and error cases
// ---------------------------------------------------------------------------

#[test]
fn sa2_generic_policy_uses_canonical_headers_and_seven_digit_tdocs() {
    let policy = SessionPolicy::sa2();
    assert_eq!(policy.tdoc.total_digits(), 7);

    let rows = vec![
        vec!["TDoc", "Title", "Agenda", "Topic", "Decision", "Type"],
        vec!["S2-2690001", "Valid SA2", "1", "Topic", "Agreed", "CR"],
        vec!["S3-269001", "Cross group", "1", "Topic", "Agreed", "CR"],
        vec!["S2-260001", "Wrong width", "1", "Topic", "Agreed", "CR"],
    ];
    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &policy).unwrap();
    assert_eq!(parsed.rows.len(), 1);
    let row = &parsed.rows[0];
    assert_eq!(row.tdoc, "S2-2690001");
    assert_eq!(row.title, "Valid SA2");
    assert_eq!(row.decision.as_deref(), Some("agreed"));
    assert_eq!(row.r#type.as_deref(), Some("CR"));

    // Generic dialect only accepts canonical header keys, not SA3 aliases.
    let alias_rows = vec![
        vec!["Temp Doc", "Title", "AI", "Topic", "Decision"],
        vec!["S2-2690001", "Aliased", "1", "Topic", "Agreed"],
    ];
    let bytes = simple_workbook(&alias_rows);
    assert!(matches!(
        parse_allocation_excel_bytes(&bytes, &policy),
        Err(ExcelParseError::HeaderNotFound)
    ));

    // A custom dialect can opt into aliases and custom vocabularies.
    let mut custom = SessionPolicy::sa2();
    custom
        .agenda
        .column_aliases
        .get_mut("tdoc")
        .expect("tdoc aliases")
        .push("temp_doc".to_owned());
    custom
        .agenda
        .decisions
        .aliases
        .insert("agreed".to_owned(), "Accepted".to_owned());
    let bytes = simple_workbook(&alias_rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &custom).unwrap();
    assert_eq!(parsed.rows.len(), 1);
    assert_eq!(parsed.rows[0].decision.as_deref(), Some("Accepted"));
}

#[test]
fn corrupt_empty_and_missing_workbooks_return_typed_errors() {
    let policy = sa3();

    for bytes in [b"this is not an xlsx archive".to_vec(), Vec::new()] {
        match parse_allocation_excel_bytes(&bytes, &policy) {
            Err(ExcelParseError::Workbook(WorkbookError::Corrupt { .. })) => {}
            other => panic!("expected Corrupt workbook error, got {other:?}"),
        }
    }

    // Truncated archive.
    let bytes = allocation_workbook_bytes();
    let truncated = &bytes[..bytes.len() / 2];
    assert!(matches!(
        parse_allocation_excel_bytes(truncated, &policy),
        Err(ExcelParseError::Workbook(WorkbookError::Corrupt { .. }))
    ));

    // Zero-sheet workbook.
    let empty_workbook = build_xlsx_stored(&[]);
    match parse_allocation_excel_bytes(&empty_workbook, &policy) {
        Err(ExcelParseError::Workbook(WorkbookError::NoSheets { .. })) => {}
        other => panic!("expected NoSheets error, got {other:?}"),
    }

    // Missing file path.
    let dir = tempdir().expect("temp dir");
    let missing = dir.path().join("missing.xlsx");
    match parse_allocation_excel_file(&missing, &policy) {
        Err(ExcelParseError::Workbook(WorkbookError::NotFound { path })) => {
            assert_eq!(path, missing.display().to_string());
        }
        other => panic!("expected NotFound error, got {other:?}"),
    }

    // Empty selected sheet and sheet without a suitable header.
    let bytes = build_xlsx_stored(&[XlsxSheet::new("TDoc_List", Vec::new())]);
    assert!(matches!(
        parse_allocation_excel_bytes(&bytes, &policy),
        Err(ExcelParseError::HeaderNotFound)
    ));
    let bytes = build_xlsx_stored(&[XlsxSheet::new(
        "TDoc_List",
        vec![vec![
            "just".to_owned(),
            "some".to_owned(),
            "data".to_owned(),
        ]],
    )]);
    assert!(matches!(
        parse_allocation_excel_bytes(&bytes, &policy),
        Err(ExcelParseError::HeaderNotFound)
    ));
}

#[test]
fn workbook_reader_limits_are_enforced_through_parser() {
    let policy = sa3();
    let bytes = allocation_workbook_bytes();
    let limits = WorkbookLimits {
        max_rows: 2,
        ..WorkbookLimits::default()
    };
    let mut workbook =
        Workbook::from_bytes_with_limits(&bytes, "limited.xlsx", limits).expect("open limited");
    match parse_allocation_workbook(&mut workbook, &policy) {
        Err(ExcelParseError::Workbook(WorkbookError::LimitExceeded { what, .. })) => {
            assert_eq!(what, "rows");
        }
        other => panic!("expected rows limit error, got {other:?}"),
    }

    let mut small = sa3();
    small.agenda.excel.header_search_rows = 1;
    let bytes = allocation_workbook_bytes();
    // Header is on worksheet row 2, outside the configured search window.
    assert!(matches!(
        parse_allocation_excel_bytes(&bytes, &small),
        Err(ExcelParseError::HeaderNotFound)
    ));

    // Shared interpret_rows canonicalization still applies to workbook TDocs.
    let rows = vec![
        vec!["TDoc", "Title", "Agenda", "Topic", "Decision"],
        vec!["S2-2690001", "Plain", "1", "Topic", "Agreed"],
        vec!["S2\u{2011}2690002", "Unicode dash", "1", "Topic", "Agreed"],
    ];
    let bytes = simple_workbook(&rows);
    let parsed = parse_allocation_excel_bytes(&bytes, &SessionPolicy::sa2()).unwrap();
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        ["S2-2690001", "S2-2690002"]
    );
}
