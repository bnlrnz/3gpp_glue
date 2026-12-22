use std::borrow::Cow;
use std::fs;
use std::io::{Cursor, Write};

use glue_3gpp::{
    read_first_sheet, CellValue, Workbook, WorkbookError, WorkbookLimits,
    DEFAULT_MAX_CELL_TEXT_LEN, DEFAULT_MAX_COLUMNS, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_ROWS,
    DEFAULT_MAX_SHEETS,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="2">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="14" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
  </cellXfs>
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

fn text_cell(reference: &str, text: &str) -> String {
    format!(
        r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
        xml_escape(text)
    )
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default());
        writer
            .start_file(name.as_str(), options)
            .expect("start zip member");
        writer.write_all(data).expect("write zip member");
    }
    writer.finish().expect("finish zip").into_inner()
}

/// Build a minimal synthetic `.xlsx` from ordered `(sheet_name, sheet_data_xml)`.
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

fn main_sheet_data() -> String {
    let mut data = String::new();
    data.push_str(r#"<row r="1">"#);
    data.push_str(&text_cell("A1", "TDoc"));
    data.push_str(&text_cell("B1", "Title"));
    data.push_str(&text_cell("C1", "Spec"));
    data.push_str(&text_cell("D1", "Flag"));
    data.push_str(&text_cell("E1", "Note"));
    data.push_str(&text_cell("F1", "nan"));
    data.push_str(&text_cell("G1", "None"));
    data.push_str("</row>");

    data.push_str(r#"<row r="2">"#);
    data.push_str(&text_cell("A2", "S3-260001"));
    data.push_str(&text_cell("B2", "Unicode café 日本語 & <xml>"));
    data.push_str(r#"<c r="C2" t="n"><v>33.123</v></c>"#);
    data.push_str(r#"<c r="D2" t="b"><v>1</v></c>"#);
    data.push_str(r#"<c r="E2" t="e"><v>#DIV/0!</v></c>"#);
    // F2 is intentionally blank; G2 is a literal string "None".
    data.push_str(&text_cell("G2", "None"));
    data.push_str("</row>");

    // Row 3 is intentionally absent, and row 4 has a sparse layout.
    data.push_str(r#"<row r="4">"#);
    data.push_str(r#"<c r="A4" t="n"><v>42</v></c>"#);
    data.push_str(&text_cell("C4", "nan"));
    data.push_str(r#"<c r="D4"><f>1+2</f><v>3</v></c>"#);
    data.push_str(r#"<c r="E4" s="1"><v>45943.541</v></c>"#);
    data.push_str(r#"<c r="F4" t="d"><v>2025-10-13T12:59:02</v></c>"#);
    data.push_str(r#"<c r="G4" t="str"><f>"cached"</f><v>cached</v></c>"#);
    data.push_str(r#"<c r="H4"/>"#);
    data.push_str("</row>");

    // A trailing row containing only an empty cell is omitted.
    data.push_str(r#"<row r="6"><c r="A6"/></row>"#);
    data
}

fn two_sheet_bytes() -> Vec<u8> {
    let main = main_sheet_data();
    let second = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Value</t></is></c></row>
<row r="2"><c r="A2" t="n"><v>7</v></c></row>"#;
    build_xlsx(&[("TDoc List", &main), ("Second", second), ("Empty", "")])
}

#[test]
fn reads_values_sheets_sparse_rows_and_formulas() {
    let bytes = two_sheet_bytes();
    let mut workbook = Workbook::from_bytes(&bytes, "synthetic.xlsx").expect("open synthetic xlsx");
    assert_eq!(workbook.name(), "synthetic.xlsx");
    assert_eq!(workbook.sheet_names(), ["TDoc List", "Second", "Empty"]);
    assert!(workbook.contains_sheet("TDoc List"));
    assert!(!workbook.contains_sheet("tdoc list"));

    match workbook.sheet("tdoc list") {
        Err(WorkbookError::SheetNotFound { sheet, .. }) => assert_eq!(sheet, "tdoc list"),
        other => panic!("expected SheetNotFound, got {other:?}"),
    }

    let sheet = workbook.sheet("TDoc List").expect("read main sheet");
    assert_eq!(sheet.name(), "TDoc List");
    assert_eq!(sheet.len(), 3);
    assert!(!sheet.is_empty());
    assert_eq!(sheet.rows().count(), 3);
    assert_eq!(
        sheet.headers(),
        ["TDoc", "Title", "Spec", "Flag", "Note", "nan", "None"]
    );
    assert_eq!(sheet.column_index("TDoc"), Some(0));
    assert_eq!(sheet.column_index("tdoc"), None);
    assert_eq!(sheet.column_index("nan"), Some(5));
    assert_eq!(sheet.column_index(""), None);
    assert_eq!(sheet.data_rows().count(), 2);
    assert_eq!(sheet.header_row().map(|row| row.index()), Some(0));

    let rows: Vec<_> = sheet.rows().collect();
    assert_eq!(rows[0].index(), 0);
    assert_eq!(rows[1].index(), 1);
    assert_eq!(rows[2].index(), 3);
    assert_eq!(sheet.row(1).map(|row| row.index()), Some(1));
    assert_eq!(sheet.row_at_index(3).map(|row| row.index()), Some(3));
    assert!(sheet.row_at_index(2).is_none());

    let first_data = rows[1];
    assert_eq!(
        first_data.get(0),
        Some(&CellValue::Text("S3-260001".into()))
    );
    assert_eq!(
        first_data.get(1),
        Some(&CellValue::Text("Unicode café 日本語 & <xml>".into()))
    );
    assert_eq!(first_data.get(2), Some(&CellValue::Number(33.123)));
    assert_eq!(first_data.get(3), Some(&CellValue::Bool(true)));
    assert_eq!(first_data.get(4), Some(&CellValue::Error("#DIV/0!".into())));
    assert_eq!(first_data.get(5), None);
    assert_eq!(first_data.cell(5), &CellValue::Empty);
    assert_eq!(first_data.get(6), Some(&CellValue::Text("None".into())));
    assert_eq!(
        sheet.cell_by_header(first_data, "Title"),
        Some(&CellValue::Text("Unicode café 日本語 & <xml>".into()))
    );
    assert_eq!(sheet.cell_by_header(first_data, "nan"), None);
    assert_eq!(
        sheet.cell_by_header(first_data, "None"),
        Some(&CellValue::Text("None".into()))
    );
    assert_eq!(sheet.cell_by_header(first_data, "missing"), None);
    assert_eq!(first_data.cells().len(), 6);
    assert_eq!(
        first_data
            .iter()
            .map(|(column, _)| column)
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4, 6]
    );

    let sparse_row = rows[2];
    assert_eq!(sparse_row.index(), 3);
    assert_eq!(sparse_row.get(0), Some(&CellValue::Number(42.0)));
    assert_eq!(sparse_row.get(1), None);
    assert_eq!(sparse_row.get(2), Some(&CellValue::Text("nan".into())));
    assert_eq!(sparse_row.get(3), Some(&CellValue::Number(3.0)));
    assert_eq!(
        sparse_row.get(4),
        Some(&CellValue::DateTime("2025-10-13T12:59:02.400".into()))
    );
    assert_eq!(
        sparse_row.get(5),
        Some(&CellValue::DateTime("2025-10-13T12:59:02".into()))
    );
    assert_eq!(sparse_row.get(6), Some(&CellValue::Text("cached".into())));
    assert_eq!(sparse_row.get(7), None);
    assert_eq!(sparse_row.cells().len(), 6);

    let second = workbook.sheet_at(1).expect("read second sheet");
    assert_eq!(second.name(), "Second");
    assert_eq!(second.headers(), ["Value"]);
    assert_eq!(second.rows().count(), 2);
    assert_eq!(
        second.row(1).and_then(|row| row.get(0)),
        Some(&CellValue::Number(7.0))
    );

    let first = workbook.first_sheet().expect("read first sheet");
    assert_eq!(first.name(), "TDoc List");

    let empty = workbook.sheet("Empty").expect("read empty sheet");
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(empty.headers().is_empty());
    assert!(empty.header_row().is_none());
    assert_eq!(empty.data_rows().count(), 0);
    assert_eq!(empty.column_index("Value"), None);

    match workbook.sheet_at(99) {
        Err(WorkbookError::SheetIndexOutOfRange { index, count, .. }) => {
            assert_eq!(index, 99);
            assert_eq!(count, 3);
        }
        other => panic!("expected SheetIndexOutOfRange, got {other:?}"),
    }
}

#[test]
fn cell_value_helpers_keep_blank_and_string_sentinels_distinct() {
    let empty = CellValue::Empty;
    assert!(empty.is_empty());
    assert!(empty.is_missing());
    assert_eq!(empty.as_str(), None);
    assert_eq!(empty.as_str_lossy(), Cow::Borrowed(""));
    assert_eq!(empty.display_string(), "");
    assert_eq!(empty.as_f64(), None);

    let empty_string = CellValue::Text(String::new());
    assert!(!empty_string.is_empty());
    assert!(empty_string.is_missing());
    assert_eq!(empty_string.as_str(), Some(""));
    assert_eq!(empty_string.as_str_lossy(), Cow::Borrowed(""));

    for missing in ["nan", "NaN", " nan ", "None", "none", "   "] {
        assert!(
            CellValue::Text(missing.to_owned()).is_missing(),
            "{missing:?} should be missing"
        );
    }
    for present in ["0", "value", "NULL", "none-ish"] {
        assert!(
            !CellValue::Text(present.to_owned()).is_missing(),
            "{present:?} should not be missing"
        );
    }
    assert!(!CellValue::Number(0.0).is_missing());
    assert!(!CellValue::Bool(false).is_missing());
    assert!(!CellValue::Error("#N/A".into()).is_missing());

    let number = CellValue::Number(42.0);
    assert_eq!(number.display_string(), "42");
    assert_eq!(number.as_f64(), Some(42.0));
    assert_eq!(CellValue::Number(-0.0).display_string(), "0");
    assert_eq!(CellValue::Text(" 3.5 ".into()).as_f64(), Some(3.5));
    assert_eq!(CellValue::Bool(true).display_string(), "true");
    assert_eq!(CellValue::Bool(false).display_string(), "false");
    assert_eq!(
        CellValue::DateTime("2025-10-13T12:59:02.400".into()).display_string(),
        "2025-10-13T12:59:02.400"
    );
    assert_eq!(
        CellValue::Duration("PT1H2M3.004S".into()).display_string(),
        "PT1H2M3.004S"
    );
    assert_eq!(CellValue::Error("#REF!".into()).display_string(), "#REF!");
}

#[test]
fn opens_from_path_and_reads_first_sheet() {
    let dir = tempdir().expect("temp dir");
    let path = dir.path().join("synthetic.xlsx");
    fs::write(&path, two_sheet_bytes()).expect("write workbook");

    let mut workbook = Workbook::open(&path).expect("open workbook from path");
    assert_eq!(workbook.name(), path.display().to_string());
    assert_eq!(workbook.sheet_names().len(), 3);
    let second = workbook.sheet("Second").expect("read named sheet");
    assert_eq!(second.name(), "Second");

    let first = read_first_sheet(&path).expect("read first sheet helper");
    assert_eq!(first.name(), "TDoc List");
    assert_eq!(first.headers()[0], "TDoc");
}

#[test]
fn reports_missing_corrupt_and_unreadable_workbooks() {
    let dir = tempdir().expect("temp dir");
    let missing = dir.path().join("missing.xlsx");
    match Workbook::open(&missing) {
        Err(WorkbookError::NotFound { path }) => {
            assert_eq!(path, missing.display().to_string());
        }
        other => panic!("expected NotFound, got {other:?}"),
    }

    match Workbook::open(dir.path()) {
        Err(WorkbookError::Io { .. }) => {}
        other => panic!("expected Io for directory path, got {other:?}"),
    }

    match Workbook::from_bytes(b"this is not an xlsx archive", "bad.xlsx") {
        Err(WorkbookError::Corrupt { name, .. }) => assert_eq!(name, "bad.xlsx"),
        other => panic!("expected Corrupt for non-xlsx bytes, got {other:?}"),
    }

    let mut truncated = two_sheet_bytes();
    truncated.truncate(truncated.len() / 2);
    match Workbook::from_bytes(&truncated, "truncated.xlsx") {
        Err(WorkbookError::Corrupt { .. }) => {}
        other => panic!("expected Corrupt for truncated archive, got {other:?}"),
    }

    let empty_workbook = build_xlsx(&[]);
    let mut workbook =
        Workbook::from_bytes(&empty_workbook, "empty.xlsx").expect("open zero-sheet workbook");
    assert!(workbook.sheet_names().is_empty());
    match workbook.first_sheet() {
        Err(WorkbookError::NoSheets { name }) => assert_eq!(name, "empty.xlsx"),
        other => panic!("expected NoSheets, got {other:?}"),
    }
    match workbook.sheet_at(0) {
        Err(WorkbookError::SheetIndexOutOfRange { index, count, .. }) => {
            assert_eq!(index, 0);
            assert_eq!(count, 0);
        }
        other => panic!("expected SheetIndexOutOfRange, got {other:?}"),
    }
}

#[test]
fn enforces_configured_limits() {
    let bytes = two_sheet_bytes();
    let default_limits = WorkbookLimits::default();
    assert_eq!(default_limits.max_file_bytes, DEFAULT_MAX_FILE_BYTES);
    assert_eq!(default_limits.max_sheets, DEFAULT_MAX_SHEETS);
    assert_eq!(default_limits.max_rows, DEFAULT_MAX_ROWS);
    assert_eq!(default_limits.max_columns, DEFAULT_MAX_COLUMNS);
    assert_eq!(default_limits.max_cell_text_len, DEFAULT_MAX_CELL_TEXT_LEN);

    match Workbook::from_bytes_with_limits(
        &bytes,
        "small.xlsx",
        WorkbookLimits {
            max_file_bytes: 10,
            ..default_limits
        },
    ) {
        Err(WorkbookError::LimitExceeded {
            what,
            limit,
            actual,
            ..
        }) => {
            assert_eq!(what, "file bytes");
            assert_eq!(limit, 10);
            assert_eq!(actual, bytes.len() as u64);
        }
        other => panic!("expected file-bytes limit, got {other:?}"),
    }

    match Workbook::from_bytes_with_limits(
        &bytes,
        "many-sheets.xlsx",
        WorkbookLimits {
            max_sheets: 1,
            ..default_limits
        },
    ) {
        Err(WorkbookError::LimitExceeded { what, limit, .. }) => {
            assert_eq!(what, "sheets");
            assert_eq!(limit, 1);
        }
        other => panic!("expected sheets limit, got {other:?}"),
    }

    let row_limited = WorkbookLimits {
        max_rows: 3,
        ..default_limits
    };
    let mut workbook =
        Workbook::from_bytes_with_limits(&bytes, "rows.xlsx", row_limited).expect("open");
    match workbook.sheet("TDoc List") {
        Err(WorkbookError::LimitExceeded { what, limit, .. }) => {
            assert_eq!(what, "rows");
            assert_eq!(limit, 3);
        }
        other => panic!("expected rows limit, got {other:?}"),
    }

    let column_limited = WorkbookLimits {
        max_columns: 3,
        ..default_limits
    };
    let mut workbook =
        Workbook::from_bytes_with_limits(&bytes, "columns.xlsx", column_limited).expect("open");
    match workbook.sheet("TDoc List") {
        Err(WorkbookError::LimitExceeded { what, limit, .. }) => {
            assert_eq!(what, "columns");
            assert_eq!(limit, 3);
        }
        other => panic!("expected columns limit, got {other:?}"),
    }

    let text_limited = WorkbookLimits {
        max_cell_text_len: 4,
        ..default_limits
    };
    let mut workbook =
        Workbook::from_bytes_with_limits(&bytes, "text.xlsx", text_limited).expect("open");
    match workbook.sheet("TDoc List") {
        Err(WorkbookError::LimitExceeded { what, limit, .. }) => {
            assert_eq!(what, "cell text length");
            assert_eq!(limit, 4);
        }
        other => panic!("expected cell-text limit, got {other:?}"),
    }

    let dir = tempdir().expect("temp dir");
    let path = dir.path().join("limited.xlsx");
    fs::write(&path, &bytes).expect("write workbook");
    match Workbook::open_with_limits(
        &path,
        WorkbookLimits {
            max_file_bytes: 10,
            ..default_limits
        },
    ) {
        Err(WorkbookError::LimitExceeded { what, .. }) => assert_eq!(what, "file bytes"),
        other => panic!("expected file-bytes limit on open, got {other:?}"),
    }
}
