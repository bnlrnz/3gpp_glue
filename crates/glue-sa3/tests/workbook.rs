//! S5-03 tests: SA3 index workbook dialect/loading, legacy `Spec` repair,
//! index model and legacy filter-options extraction.

use std::fs;
use std::io::{Cursor, Write};

use glue_3gpp::workbook::{WorkbookError, WorkbookLimits};
use glue_sa3::index::{FilterOptions, MeetingIndex, Sa3Index, TITLE_FILTER_HINT};
use glue_sa3::model::Sa3Tdoc;
use glue_sa3::workbook::{
    load_index_workbook, load_index_workbook_bytes, load_index_workbook_bytes_with_limits,
    load_index_workbook_with_limits, LoadedWorkbook, Sa3IndexWorkbook, WorkbookIndexError,
    LEGACY_COLUMNS, OPTIONAL_COLUMNS, REQUIRED_COLUMNS, SPEC_REPAIR_PATTERN,
};
use serde_json::{json, Value};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
</styleSheet>
"#;

#[derive(Clone)]
enum Cell {
    Text(String),
    Number(String),
    Bool(bool),
    Error(String),
}

fn text(value: &str) -> Option<Cell> {
    Some(Cell::Text(value.to_owned()))
}

fn number(value: &str) -> Option<Cell> {
    Some(Cell::Number(value.to_owned()))
}

fn boolean(value: bool) -> Option<Cell> {
    Some(Cell::Bool(value))
}

fn error(value: &str) -> Option<Cell> {
    Some(Cell::Error(value.to_owned()))
}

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

fn column_name(index: usize) -> String {
    let mut name = String::new();
    let mut number = index + 1;
    while number > 0 {
        let remainder = (number - 1) % 26;
        name.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    name
}

fn cell_xml(reference: &str, cell: Option<&Cell>) -> String {
    match cell {
        None => String::new(),
        Some(Cell::Text(value)) => format!(
            r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
            xml_escape(value)
        ),
        Some(Cell::Number(value)) => {
            format!(r#"<c r="{reference}" t="n"><v>{value}</v></c>"#)
        }
        Some(Cell::Bool(value)) => {
            format!(
                r#"<c r="{reference}" t="b"><v>{}</v></c>"#,
                u8::from(*value)
            )
        }
        Some(Cell::Error(value)) => {
            format!(
                r#"<c r="{reference}" t="e"><v>{}</v></c>"#,
                xml_escape(value)
            )
        }
    }
}

fn row_xml(row_number: usize, cells: &[Option<Cell>]) -> String {
    let Some(last) = cells.iter().rposition(Option::is_some) else {
        return String::new();
    };
    let mut row = format!(r#"<row r="{row_number}">"#);
    for (column, cell) in cells.iter().take(last + 1).enumerate() {
        let reference = format!("{}{}", column_name(column), row_number);
        row.push_str(&cell_xml(&reference, cell.as_ref()));
    }
    row.push_str("</row>");
    row
}

fn text_row(cells: &[&str]) -> Vec<Option<Cell>> {
    cells.iter().map(|cell| text(cell)).collect()
}

fn sheet_data(rows: &[Vec<Option<Cell>>]) -> String {
    let mut data = String::new();
    for (index, cells) in rows.iter().enumerate() {
        data.push_str(&row_xml(index + 1, cells));
    }
    data
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default());
        writer.start_file(name.as_str(), options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn build_xlsx(sheets: &[(&str, &str)]) -> Vec<u8> {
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
            r#"  <Override PartName="/xl/worksheets/sheet{}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
"#,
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
            r#"    <sheet name="{}" sheetId="{id}" r:id="rId{id}"/>
"#,
            xml_escape(name)
        ));
        workbook_rels.push_str(&format!(
            r#"  <Relationship Id="rId{id}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet{id}.xml"/>
"#,
        ));
    }
    workbook.push_str("  </sheets>\n</workbook>\n");
    let styles_id = sheets.len() + 1;
    workbook_rels.push_str(&format!(
        r#"  <Relationship Id="rId{styles_id}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#,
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
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{data}</sheetData>
</worksheet>
"#
        );
        entries.push((
            format!("xl/worksheets/sheet{}.xml", index + 1),
            sheet_xml.into_bytes(),
        ));
    }
    zip_entries(&entries)
}

fn sheet_workbook(sheets: &[(&str, &[Vec<Option<Cell>>])]) -> Vec<u8> {
    let data: Vec<String> = sheets.iter().map(|(_, rows)| sheet_data(rows)).collect();
    let refs: Vec<(&str, &str)> = sheets
        .iter()
        .zip(data.iter())
        .map(|((name, _), data)| (*name, data.as_str()))
        .collect();
    build_xlsx(&refs)
}

fn single_sheet_workbook(headers: &[&str], rows: &[Vec<Option<Cell>>]) -> Vec<u8> {
    let mut all = Vec::with_capacity(rows.len() + 1);
    all.push(text_row(headers));
    all.extend(rows.iter().cloned());
    sheet_workbook(&[("TDoc_List", &all)])
}

const FULL_HEADERS: &[&str] = &[
    "TDoc",
    "Agenda item",
    "Spec",
    "Title",
    "Source",
    "Type",
    "Agenda item description",
    "Release",
    "Current Version",
    "Related WIs",
    "TDoc Status",
    "Comment",
    "Status",
    "Contact",
];

fn full_sheet_rows() -> Vec<Vec<Option<Cell>>> {
    vec![
        vec![
            text("S3-260001"),
            number("6.1"),
            None,
            text("TS 33.328 title"),
            text("Nokia, Ericsson"),
            text("CR"),
            text("Security"),
            text("Rel-18"),
            text("18.0.0"),
            text("WI1,WI2"),
            text("available"),
            None,
            None,
            text("ignored extra column"),
        ],
        vec![
            text("S3-260002"),
            text("7"),
            text(" TR 33.128 "),
            text("Other title"),
            text("BSI"),
            boolean(true),
            None,
            None,
            None,
            None,
            None,
            text("note"),
            text("table"),
            None,
        ],
    ]
}

#[test]
fn default_limits_accept_real_excel_trailing_styled_row() {
    let headers = text_row(&["TDoc", "Title", "Spec"]);
    let row = text_row(&["S3-1", "Synthetic title", "33.328"]);
    let mut data = String::new();
    data.push_str(&row_xml(1, &headers));
    data.push_str(&row_xml(2, &row));
    data.push_str(r#"<row r="1048550"><c r="A1048550" s="0"/></row>"#);
    let bytes = build_xlsx(&[("TDoc_List", data.as_str())]);
    let workbook = load_index_workbook_bytes(&bytes, "trailing-row.xlsx")
        .expect("default SA3 limits accept Excel trailing styled row");
    assert_eq!(workbook.rows.len(), 1);
    assert_eq!(workbook.rows[0].tdoc, "S3-1");
}

#[test]
fn loads_legacy_headers_rows_path_bytes_and_first_sheet_only() {
    let mut headers = vec![text_row(FULL_HEADERS)];
    headers.extend(full_sheet_rows());
    let second_rows = vec![
        text_row(&["TDoc", "Title", "Spec"]),
        vec![text("S3-FROM-SECOND"), text("second title"), text("99.999")],
    ];
    let bytes = sheet_workbook(&[
        ("TDoc_List", headers.as_slice()),
        ("Second", second_rows.as_slice()),
    ]);

    let loaded: LoadedWorkbook =
        load_index_workbook_bytes(&bytes, "synthetic.xlsx").expect("load synthetic workbook");
    assert_eq!(loaded.source, "synthetic.xlsx");
    assert_eq!(loaded.sheet_name, "TDoc_List");
    assert_eq!(loaded.headers, FULL_HEADERS);
    assert_eq!(loaded.headers(), FULL_HEADERS);
    assert_eq!(loaded.len(), 2);
    assert!(!loaded.is_empty());
    assert_eq!(loaded.rows().len(), 2);
    assert_eq!(loaded.row(0), Some(&loaded.rows[0]));
    assert!(loaded.row(2).is_none());
    assert!(loaded.has_column("TDoc"));
    assert!(loaded.has_column("Contact"));
    assert!(!loaded.has_column("contact"));
    assert_eq!(loaded.column_index("Release"), Some(7));
    assert_eq!(loaded.column_index("Unknown"), None);
    assert_eq!(loaded.column_index(""), None);

    let first = &loaded.rows[0];
    assert_eq!(first.tdoc, "S3-260001");
    assert_eq!(first.agenda_item, "6.1");
    assert_eq!(first.spec, "TS 33.328");
    assert_eq!(first.title, "TS 33.328 title");
    assert_eq!(first.source, "Nokia, Ericsson");
    assert_eq!(first.doc_type, "CR");
    assert_eq!(first.agenda_description, "Security");
    assert_eq!(first.release, "Rel-18");
    assert_eq!(first.current_version, "18.0.0");
    assert_eq!(first.related_wis, "WI1,WI2");
    assert_eq!(first.tdoc_status, "available");
    assert_eq!(first.comment, "");
    assert_eq!(first.status, "");

    let second = &loaded.rows[1];
    assert_eq!(second.tdoc, "S3-260002");
    assert_eq!(second.agenda_item, "7");
    assert_eq!(second.spec, " TR 33.128 ");
    assert_eq!(second.title, "Other title");
    assert_eq!(second.source, "BSI");
    assert_eq!(second.doc_type, "true");
    assert_eq!(second.agenda_description, "");
    assert_eq!(second.release, "");
    assert_eq!(second.current_version, "");
    assert_eq!(second.related_wis, "");
    assert_eq!(second.tdoc_status, "");
    assert_eq!(second.comment, "note");
    assert_eq!(second.status, "table");

    let dir = tempdir().unwrap();
    let path = dir.path().join("meeting_index_TSGS3_125_Dallas.xlsx");
    fs::write(&path, &bytes).unwrap();
    let from_path = load_index_workbook(&path).expect("load from path");
    assert_eq!(from_path.source, path.display().to_string());
    assert_eq!(from_path.sheet_name, "TDoc_List");
    assert_eq!(from_path.headers, loaded.headers);
    assert_eq!(from_path.rows, loaded.rows);

    let with_limits = load_index_workbook_with_limits(&path, WorkbookLimits::default())
        .expect("load with limits");
    assert_eq!(with_limits, from_path);
    assert_eq!(
        Sa3IndexWorkbook::load_path(&path).unwrap(),
        from_path,
        "associated load_path must match free function"
    );
    let associated: Sa3IndexWorkbook =
        Sa3IndexWorkbook::load_bytes(&bytes, "synthetic.xlsx").expect("associated load_bytes");
    assert_eq!(associated, loaded);
}

#[test]
fn missing_optional_columns_become_empty_and_required_headers_are_exact() {
    assert_eq!(REQUIRED_COLUMNS, &["TDoc", "Title", "Spec"]);
    assert_eq!(
        LEGACY_COLUMNS.len(),
        REQUIRED_COLUMNS.len() + OPTIONAL_COLUMNS.len()
    );
    for column in LEGACY_COLUMNS {
        assert!(
            REQUIRED_COLUMNS.contains(column) || OPTIONAL_COLUMNS.contains(column),
            "legacy column {column:?} must be required or optional"
        );
    }

    let headers = ["TDoc", "Title", "Spec", "Unknown", "Release "];
    let rows = vec![vec![
        text("S3-1"),
        text("title"),
        text("33.328"),
        text("ignored"),
        text("Rel-18"),
    ]];
    let bytes = single_sheet_workbook(&headers, &rows);
    let workbook = load_index_workbook_bytes(&bytes, "minimal.xlsx").unwrap();
    assert_eq!(workbook.headers, headers);
    assert_eq!(workbook.rows.len(), 1);
    let row = &workbook.rows[0];
    assert_eq!(row.tdoc, "S3-1");
    assert_eq!(row.title, "title");
    assert_eq!(row.spec, "33.328");
    assert_eq!(row.agenda_item, "");
    assert_eq!(row.source, "");
    assert_eq!(row.doc_type, "");
    assert_eq!(row.agenda_description, "");
    assert_eq!(row.release, "", "header whitespace must not be trimmed");
    assert_eq!(row.current_version, "");
    assert_eq!(row.related_wis, "");
    assert_eq!(row.tdoc_status, "");
    assert_eq!(row.comment, "");
    assert_eq!(row.status, "");

    let expected_options = FilterOptions {
        spec: vec!["33.328".to_owned()],
        ..FilterOptions::default()
    };
    assert_eq!(FilterOptions::from_workbook(&workbook), expected_options);
    let index = MeetingIndex::from_workbook(workbook);
    assert_eq!(index.headers, headers);
    assert_eq!(index.rows.len(), 1);
    assert_eq!(index.filter_options(), expected_options);
    assert!(index.has_column("Release "));
    assert!(!index.has_column("Release"));
}

#[test]
fn missing_required_columns_return_typed_errors() {
    let cases: [(&[&str], &str); 3] = [
        (&["tdoc", "Title", "Spec"], "TDoc"),
        (&["TDoc", "Spec"], "Title"),
        (&["TDoc", "Title"], "Spec"),
    ];
    for (headers, missing) in cases {
        let bytes = single_sheet_workbook(headers, &[text_row(&["x", "y", "z"])]);
        let error = load_index_workbook_bytes(&bytes, "missing.xlsx").unwrap_err();
        match error {
            WorkbookIndexError::MissingRequiredColumn {
                workbook,
                sheet,
                column,
            } => {
                assert_eq!(workbook, "missing.xlsx");
                assert_eq!(sheet, "TDoc_List");
                assert_eq!(column, missing);
            }
            other => panic!("expected MissingRequiredColumn({missing:?}), got {other:?}"),
        }
    }
}

#[test]
fn empty_sheets_headers_only_and_malformed_inputs_are_typed() {
    let empty_bytes = sheet_workbook(&[("Empty", &[])]);
    let empty = load_index_workbook_bytes(&empty_bytes, "empty.xlsx").unwrap();
    assert_eq!(empty.sheet_name, "Empty");
    assert!(empty.headers.is_empty());
    assert!(empty.rows.is_empty());
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);

    let header_only = load_index_workbook_bytes(
        single_sheet_workbook(&["TDoc", "Title", "Spec"], &[]),
        "header-only.xlsx",
    )
    .unwrap();
    assert_eq!(header_only.headers, ["TDoc", "Title", "Spec"]);
    assert!(header_only.rows.is_empty());
    assert!(header_only.is_empty());

    let error = load_index_workbook_bytes(b"not an xlsx zip container", "broken.xlsx").unwrap_err();
    assert!(
        matches!(
            error,
            WorkbookIndexError::Workbook(WorkbookError::Corrupt { .. })
        ),
        "malformed container must be wrapped as Workbook(Corrupt), got {error:?}"
    );

    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing.xlsx");
    let error = load_index_workbook(&missing).unwrap_err();
    match error {
        WorkbookIndexError::Io { path, source } => {
            assert_eq!(path, missing);
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected Io NotFound for missing path, got {other:?}"),
    }

    let bytes = single_sheet_workbook(
        &["TDoc", "Title", "Spec"],
        &[vec![text("S3-1"), text("Title"), text("33.328")]],
    );
    let limits = WorkbookLimits {
        max_rows: 1,
        ..WorkbookLimits::default()
    };
    let error = load_index_workbook_bytes_with_limits(&bytes, "limited.xlsx", limits).unwrap_err();
    match error {
        WorkbookIndexError::Workbook(WorkbookError::LimitExceeded {
            what,
            limit,
            actual,
            ..
        }) => {
            assert_eq!(what, "rows");
            assert_eq!(limit, 1);
            assert_eq!(actual, 2);
        }
        other => panic!("expected row limit error, got {other:?}"),
    }

    let path = dir.path().join("limited.xlsx");
    fs::write(&path, &bytes).unwrap();
    let error = load_index_workbook_with_limits(&path, limits).unwrap_err();
    assert!(matches!(
        error,
        WorkbookIndexError::Workbook(WorkbookError::LimitExceeded { .. })
    ));
}

#[test]
fn spec_repair_matches_legacy_regex_and_rules() {
    assert_eq!(SPEC_REPAIR_PATTERN, r"((TR)?|(TS)?)( )?\d{2}\.\d{3}");

    let cases: [(&str, Option<Cell>, &str); 18] = [
        ("TS 33.328", None, "TS 33.328"),
        ("TR 33.128", None, "TR 33.128"),
        ("33.328", None, "33.328"),
        ("  TS 33.328  ", None, "TS 33.328"),
        ("TS33.328", None, "TS33.328"),
        ("TR 33.128 review", None, "TR 33.128"),
        ("see 33.328 in title", None, " 33.328"),
        ("TS  33.328", None, " 33.328"),
        (" 33.328 ", None, " 33.328"),
        ("no spec match", None, ""),
        ("3.328 too short", None, ""),
        ("TS 33.328", number("33.328"), "TS 33.328"),
        ("no match", number("33.328"), "33.328"),
        ("TS 33.328", number("7"), "TS 33.328"),
        ("TS 33.328", text("TR 33.128"), "TR 33.128"),
        ("TS 33.328", text("  keep  "), "  keep  "),
        ("TS 33.328", text(""), "TS 33.328"),
        ("TS 33.328", text("nan"), "nan"),
    ];
    let rows: Vec<Vec<Option<Cell>>> = cases
        .iter()
        .enumerate()
        .map(|(index, (title, spec, _))| {
            vec![text(&format!("S3-{index}")), text(title), spec.clone()]
        })
        .collect();
    let bytes = single_sheet_workbook(&["TDoc", "Title", "Spec"], &rows);
    let workbook = load_index_workbook_bytes(&bytes, "spec-repair.xlsx").unwrap();
    assert_eq!(workbook.rows.len(), cases.len());
    for (index, ((title, _, expected), row)) in cases.iter().zip(&workbook.rows).enumerate() {
        assert_eq!(row.tdoc, format!("S3-{index}"));
        assert_eq!(row.title, *title);
        assert_eq!(
            row.spec, *expected,
            "Spec repair mismatch for title {title:?}"
        );
    }

    // Missing Title column is rejected as a required column, while a blank
    // Title cell with a blank/numeric Spec simply finds no match.
    let missing_title = single_sheet_workbook(&["TDoc", "Spec"], &[]);
    let error = load_index_workbook_bytes(&missing_title, "no-title.xlsx").unwrap_err();
    assert!(matches!(
        error,
        WorkbookIndexError::MissingRequiredColumn { column, .. } if column == "Title"
    ));

    let missing_title_cell = single_sheet_workbook(
        &["TDoc", "Title", "Spec"],
        &[
            vec![text("S3-A"), None, None],
            vec![text("S3-B"), None, number("33.328")],
        ],
    );
    let workbook = load_index_workbook_bytes(&missing_title_cell, "blank-title.xlsx").unwrap();
    assert_eq!(workbook.rows[0].title, "");
    assert_eq!(workbook.rows[0].spec, "");
    assert_eq!(workbook.rows[1].title, "");
    assert_eq!(workbook.rows[1].spec, "33.328");
}

#[test]
fn cell_conversion_handles_numbers_booleans_blanks_whitespace_and_literals() {
    let headers = [
        "TDoc",
        "Title",
        "Spec",
        "Agenda item",
        "Source",
        "Type",
        "Current Version",
        "Agenda item description",
        "Related WIs",
        "TDoc Status",
    ];
    let rows = vec![
        vec![
            number("123"),
            text("TS 33.328"),
            text("33.328"),
            number("6.1"),
            text("  spaced  "),
            boolean(true),
            number("0"),
            error("#DIV/0!"),
            text("None"),
            text("nan"),
        ],
        vec![
            text("S3-2"),
            text("title"),
            text("33.329"),
            number("7"),
            None,
            boolean(false),
            None,
            None,
            None,
            None,
        ],
    ];
    let bytes = single_sheet_workbook(&headers, &rows);
    let workbook = load_index_workbook_bytes(&bytes, "cells.xlsx").unwrap();
    let first = &workbook.rows[0];
    assert_eq!(first.tdoc, "123");
    assert_eq!(first.agenda_item, "6.1");
    assert_eq!(first.source, "  spaced  ");
    assert_eq!(first.doc_type, "true");
    assert_eq!(first.current_version, "0");
    assert_eq!(first.agenda_description, "#DIV/0!");
    assert_eq!(first.related_wis, "None");
    assert_eq!(first.tdoc_status, "nan");

    let second = &workbook.rows[1];
    assert_eq!(second.agenda_item, "7");
    assert_eq!(second.source, "");
    assert_eq!(second.doc_type, "false");
    assert_eq!(second.current_version, "");
}

fn sample_tdoc(tdoc: &str) -> Sa3Tdoc {
    Sa3Tdoc {
        tdoc: tdoc.to_owned(),
        ..Sa3Tdoc::default()
    }
}

#[test]
fn meeting_index_helpers_and_filter_options_follow_legacy_rules() {
    let rows = vec![
        Sa3Tdoc {
            tdoc: "S3-1".to_owned(),
            agenda_item: "2.1".to_owned(),
            agenda_description: "Security".to_owned(),
            spec: "33.328".to_owned(),
            title: "first".to_owned(),
            source: "Nokia, Ericsson".to_owned(),
            doc_type: "CR".to_owned(),
            release: "Rel-18".to_owned(),
            related_wis: "WI1,WI2".to_owned(),
            tdoc_status: "available".to_owned(),
            comment: "ignored".to_owned(),
            status: "table-only".to_owned(),
            current_version: "18".to_owned(),
        },
        Sa3Tdoc {
            tdoc: "S3-2".to_owned(),
            agenda_item: "10".to_owned(),
            agenda_description: String::new(),
            spec: "33.328".to_owned(),
            title: "second".to_owned(),
            source: "BSI".to_owned(),
            doc_type: "report".to_owned(),
            release: "Rel-17".to_owned(),
            related_wis: "WI1".to_owned(),
            tdoc_status: "revised".to_owned(),
            comment: String::new(),
            status: "table-only".to_owned(),
            current_version: String::new(),
        },
        Sa3Tdoc {
            tdoc: "S3-3".to_owned(),
            agenda_item: "6.1".to_owned(),
            agenda_description: "Procedures".to_owned(),
            spec: String::new(),
            title: "third".to_owned(),
            source: "Nokia".to_owned(),
            doc_type: "other".to_owned(),
            release: "Rel-19".to_owned(),
            related_wis: String::new(),
            tdoc_status: "withdrawn".to_owned(),
            comment: String::new(),
            status: String::new(),
            current_version: String::new(),
        },
        sample_tdoc("S3-4"),
    ];
    let headers: Vec<String> = [
        "TDoc",
        "Agenda item",
        "Agenda item description",
        "Spec",
        "Title",
        "Source",
        "Type",
        "Release",
        "Related WIs",
        "TDoc Status",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let index = MeetingIndex::new(headers.clone(), rows.clone())
        .with_meeting("TSGS3_125_Dallas")
        .with_name("SA3#125 Dallas")
        .with_filename("meeting_index_TSGS3_125_Dallas.xlsx");
    assert_eq!(index.meeting.as_deref(), Some("TSGS3_125_Dallas"));
    assert_eq!(index.name.as_deref(), Some("SA3#125 Dallas"));
    assert_eq!(
        index.filename.as_deref(),
        Some("meeting_index_TSGS3_125_Dallas.xlsx")
    );
    assert_eq!(index.headers(), headers.as_slice());
    assert_eq!(index.rows(), rows.as_slice());
    assert_eq!(index.len(), 4);
    assert!(!index.is_empty());
    assert_eq!(index.row(1), Some(&rows[1]));
    assert!(index.row(4).is_none());
    assert_eq!(index.column_index("Release"), Some(7));
    assert!(index.has_column("TDoc Status"));
    assert!(!index.has_column("Comment"));
    assert!(!index.has_column("tdoc status"));
    assert_eq!(index.column_index(""), None);

    let expected = FilterOptions {
        agenda: vec!["10".to_owned(), "2.1".to_owned(), "6.1".to_owned()],
        agenda_desc: vec!["Procedures".to_owned(), "Security".to_owned()],
        source: vec![
            "BSI".to_owned(),
            "Nokia".to_owned(),
            "Nokia, Ericsson".to_owned(),
        ],
        doc_type: vec!["CR".to_owned(), "other".to_owned(), "report".to_owned()],
        release: vec![
            "Rel-17".to_owned(),
            "Rel-18".to_owned(),
            "Rel-19".to_owned(),
        ],
        spec: vec!["33.328".to_owned()],
        status: vec![
            "available".to_owned(),
            "revised".to_owned(),
            "withdrawn".to_owned(),
        ],
        wi: vec!["WI1".to_owned(), "WI1,WI2".to_owned()],
        title: vec![TITLE_FILTER_HINT.to_owned()],
    };
    assert_eq!(index.filter_options(), expected);
    assert_eq!(FilterOptions::from_rows(&rows), expected);
    assert_eq!(FilterOptions::from_index(&index), expected);

    let alias: Sa3Index = index.clone();
    assert_eq!(alias.filter_options(), expected);

    assert_eq!(
        MeetingIndex::default().filter_options(),
        FilterOptions::default()
    );
    let empty = FilterOptions::default();
    assert!(empty.agenda.is_empty());
    assert!(empty.agenda_desc.is_empty());
    assert!(empty.source.is_empty());
    assert!(empty.doc_type.is_empty());
    assert!(empty.release.is_empty());
    assert!(empty.spec.is_empty());
    assert!(empty.status.is_empty());
    assert!(empty.wi.is_empty());
    assert_eq!(empty.title, [TITLE_FILTER_HINT]);
}

#[test]
fn filter_options_match_legacy_json_shape_key_order_and_roundtrip() {
    let options = FilterOptions {
        agenda: vec!["6.1".to_owned()],
        agenda_desc: vec!["Security".to_owned()],
        source: vec!["Nokia, Ericsson".to_owned()],
        doc_type: vec!["CR".to_owned()],
        release: vec!["Rel-18".to_owned()],
        spec: vec!["33.328".to_owned()],
        status: vec!["available".to_owned()],
        wi: vec!["WI1".to_owned()],
        title: vec![TITLE_FILTER_HINT.to_owned()],
    };
    let encoded = serde_json::to_string(&options).unwrap();
    assert_eq!(
        encoded,
        r#"{"agenda":["6.1"],"agenda_desc":["Security"],"source":["Nokia, Ericsson"],"type":["CR"],"release":["Rel-18"],"spec":["33.328"],"status":["available"],"wi":["WI1"],"title":["Use: title=keyword1,keyword2 or title=\"multi word keyword\""]}"#
    );

    let parsed: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        parsed,
        json!({
            "agenda": ["6.1"],
            "agenda_desc": ["Security"],
            "source": ["Nokia, Ericsson"],
            "type": ["CR"],
            "release": ["Rel-18"],
            "spec": ["33.328"],
            "status": ["available"],
            "wi": ["WI1"],
            "title": ["Use: title=keyword1,keyword2 or title=\"multi word keyword\""],
        })
    );
    assert_eq!(parsed.as_object().unwrap().len(), 9);
    assert!(parsed.get("type").is_some());
    assert!(parsed.get("doc_type").is_none());

    let decoded: FilterOptions = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, options);
    assert_eq!(
        serde_json::from_str::<FilterOptions>("{}").unwrap(),
        FilterOptions::default()
    );
}
