//! SA3 registry, workbook, selector, config and metric tests (P4-07).
//!
//! The metric cases port `gppstats/tests/test_metrics.py` and add explicit
//! coverage for the intentional uniform clean revision filtering of
//! `delegate` and `coop` (`G-STATS-EXPECTED-CHANGE`).

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use glue_stats::sa3::{
    compile_regex, compute_meeting, compute_meeting_with_regex, discover_meetings, label_from_file,
    load_meetings, merge_case_variants, number_from_filename, read_registry, resolve_meeting,
    resolve_meeting_entry, resolve_source, select_indices, select_range,
    sum_categories_keep_others, sum_dicts, validate_regex, MeetingEntry, MeetingMetrics,
    MeetingSelection, Sa3Error, SelectorError, TdocWorkbook, BSI_SOURCE_REGEX, COOP_GROUPING,
    DELEGATES, HUAWEI_SOURCE_REGEX, SCAS_CONTRIBUTORS, SCAS_WI_REGEX, SOURCE_PRESETS,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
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

fn column_letter(index: usize) -> String {
    let mut number = index + 1;
    let mut letters = String::new();
    while number > 0 {
        let remainder = (number - 1) % 26;
        letters.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    letters
}

fn sheet_row(row: usize, cells: &[Option<&str>]) -> String {
    let mut xml = format!(r#"<row r="{row}">"#);
    for (column, value) in cells.iter().enumerate() {
        if let Some(text) = value {
            let reference = format!("{}{}", column_letter(column), row);
            xml.push_str(&text_cell(&reference, text));
        }
    }
    xml.push_str("</row>");
    xml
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

fn write_xlsx(path: &Path, sheets: &[(&str, &str)]) {
    fs::write(path, build_xlsx(sheets)).expect("write synthetic xlsx");
}

const REQUIRED_HEADERS: [&str; 8] = [
    "Source",
    "Spec",
    "Type",
    "TDoc Status",
    "Related WIs",
    "Agenda item description",
    "Contact",
    "Title",
];

fn minimal_tdoc_sheet_data() -> String {
    let mut data = sheet_row(
        1,
        &[
            Some("Source"),
            Some("Spec"),
            Some("Type"),
            Some("TDoc Status"),
            Some("Related WIs"),
            Some("Agenda item description"),
            Some("Contact"),
            Some("Title"),
        ],
    );
    data.push_str(&sheet_row(
        2,
        &[
            Some("BSI (DE)"),
            Some("33.501"),
            Some("CR"),
            Some("approved"),
            Some("SCAS_5G"),
            Some("A"),
            Some("Ben Lorenz"),
            Some("x"),
        ],
    ));
    data
}

// --- registry and workbook loading --------------------------------------

#[test]
fn registry_toml_parses_defaults_order_and_explicit_registry() {
    let directory = tempdir().expect("tempdir");
    let data_dir = directory.path();
    fs::write(
        data_dir.join("meetings.toml"),
        r#"meetings = [
  { file = "TDoc_List_Meeting_SA3#110.xlsx", label = "SA3#110-Athens", date = "2023-02-20" },
  { file = "TDoc_List_Meeting_SA3#109-ad hoc-e.xlsx" },
  { file = "TDoc_List_Meeting_SA3#109.xlsx", label = "SA3#109-Toulouse", date = "2022-11-14" },
]
"#,
    )
    .expect("write registry");

    let entries = read_registry(data_dir, None).expect("read registry");
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0].file,
        PathBuf::from("TDoc_List_Meeting_SA3#110.xlsx")
    );
    assert_eq!(entries[0].label, "SA3#110-Athens");
    assert_eq!(entries[0].date.as_deref(), Some("2023-02-20"));
    assert_eq!(entries[0].number, Some(110));
    assert!(!entries[0].adhoc);

    // Default label from the filename stem; ad-hoc detected from filename;
    // registry order is preserved.
    assert_eq!(
        entries[1].file,
        PathBuf::from("TDoc_List_Meeting_SA3#109-ad hoc-e.xlsx")
    );
    assert_eq!(entries[1].label, "SA3#109-ad hoc-e");
    assert_eq!(entries[1].date, None);
    assert_eq!(entries[1].number, Some(109));
    assert!(entries[1].adhoc);

    assert_eq!(entries[2].label, "SA3#109-Toulouse");
    assert_eq!(entries[2].date.as_deref(), Some("2022-11-14"));
    assert_eq!(entries[2].number, Some(109));
    assert!(!entries[2].adhoc);

    // Explicit registry path overrides <data-dir>/meetings.toml.
    let custom = data_dir.join("custom.toml");
    fs::write(
        &custom,
        r#"meetings = [{ file = "TDoc_List_Meeting_SA3#200.xlsx" }]"#,
    )
    .expect("write custom registry");
    let custom_entries = read_registry(data_dir, Some(&custom)).expect("read custom registry");
    assert_eq!(custom_entries.len(), 1);
    assert_eq!(custom_entries[0].label, "SA3#200");
    assert_eq!(custom_entries[0].number, Some(200));
    assert!(!custom_entries[0].adhoc);
}

#[test]
fn registry_malformed_toml_is_typed_error() {
    let directory = tempdir().expect("tempdir");
    let data_dir = directory.path();
    let registry = data_dir.join("meetings.toml");

    fs::write(&registry, "meetings = [\n").expect("write malformed registry");
    let error = read_registry(data_dir, None).expect_err("malformed TOML must fail");
    assert!(matches!(error, Sa3Error::Registry { .. }));

    fs::write(&registry, "other = []\n").expect("write registry without meetings key");
    let error = read_registry(data_dir, None).expect_err("missing meetings key must fail");
    assert!(matches!(error, Sa3Error::Registry { .. }));
}

#[test]
fn fallback_discovery_sorts_by_number_then_filename() {
    let directory = tempdir().expect("tempdir");
    let data_dir = directory.path();
    for name in [
        "TDoc_List_Meeting_SA3#110.xlsx",
        "TDoc_List_Meeting_SA3#109.xlsx",
        "TDoc_List_Meeting_SA3#109-adhoc-e.xlsx",
        "TDoc_List_Meeting_SA3#114-Ad Hoc-e.xlsx",
        "TDoc_List_Meeting_SA3#abc.xlsx",
        "unrelated.xlsx",
    ] {
        fs::write(data_dir.join(name), b"placeholder").expect("write placeholder");
    }

    let entries = discover_meetings(data_dir).expect("discover meetings");
    let labels: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "SA3#abc",
            "SA3#109-adhoc-e",
            "SA3#109",
            "SA3#110",
            "SA3#114-Ad Hoc-e",
        ]
    );
    assert_eq!(entries[0].number, None);
    assert!(!entries[0].adhoc);
    assert_eq!(entries[1].number, Some(109));
    assert!(entries[1].adhoc);
    assert_eq!(entries[2].number, Some(109));
    assert!(!entries[2].adhoc);
    assert_eq!(entries[4].number, Some(114));
    assert!(entries[4].adhoc);

    // read_registry falls back to the same discovery when meetings.toml is
    // absent.
    let via_registry = read_registry(data_dir, None).expect("fallback registry");
    assert_eq!(via_registry, entries);
}

#[test]
fn fallback_discovery_without_files_is_typed_error() {
    let directory = tempdir().expect("tempdir");
    let error = read_registry(directory.path(), None).expect_err("no files must fail");
    assert!(matches!(error, Sa3Error::NoMeetings { .. }));
    let error = discover_meetings(&directory.path().join("missing"))
        .expect_err("missing directory must fail like legacy");
    assert!(matches!(error, Sa3Error::NoMeetings { .. }));
}

#[test]
fn filename_helpers_match_legacy() {
    assert_eq!(label_from_file("TDoc_List_Meeting_SA3#109.xlsx"), "SA3#109");
    assert_eq!(
        label_from_file("dir/TDoc_List_Meeting_SA3#109-ad hoc-e.xlsx"),
        "SA3#109-ad hoc-e"
    );
    assert_eq!(label_from_file("Other.xlsx"), "Other");
    assert_eq!(
        number_from_filename("TDoc_List_Meeting_SA3#109-ad hoc-e.xlsx"),
        Some(109)
    );
    assert_eq!(number_from_filename("TDoc_List_Meeting_SA3#abc.xlsx"), None);
    assert_eq!(
        number_from_filename("TDoc_List_Meeting_SA3#109.xlsx"),
        Some(109)
    );
}

#[test]
fn workbook_load_converts_cells_and_headers() {
    let directory = tempdir().expect("tempdir");
    let path = directory.path().join("TDoc_List_Meeting_SA3#150.xlsx");

    let headers = [
        Some("Source"),
        Some("Spec"),
        Some("Type"),
        Some("TDoc Status"),
        Some("Related WIs"),
        Some("Agenda item description"),
        Some("Contact"),
        Some("Title"),
        Some("Contact ID"),
        Some("Extra"),
    ];
    let mut data = sheet_row(1, &headers);

    // Numeric integer Spec 42 -> "42"; missing Contact ID -> ""; Extra present.
    data.push_str(r#"<row r="2">"#);
    data.push_str(&text_cell("A2", "BSI (DE)"));
    data.push_str(r#"<c r="B2" t="n"><v>42</v></c>"#);
    data.push_str(&text_cell("C2", "CR"));
    data.push_str(&text_cell("D2", "approved"));
    data.push_str(&text_cell("E2", "SCAS_5G"));
    data.push_str(&text_cell("F2", "A"));
    data.push_str(&text_cell("G2", "Ben Lorenz"));
    data.push_str(&text_cell("H2", "x"));
    data.push_str(&text_cell("J2", "extra value"));
    data.push_str("</row>");

    // Numeric decimal Spec 33.501 -> "33.501"; Contact ID present.
    data.push_str(r#"<row r="3">"#);
    data.push_str(&text_cell("A3", "Huawei"));
    data.push_str(r#"<c r="B3" t="n"><v>33.501</v></c>"#);
    data.push_str(&text_cell("C3", "CR"));
    data.push_str(&text_cell("D3", "revised"));
    data.push_str(&text_cell("E3", "SCAS_5G"));
    data.push_str(&text_cell("F3", "A"));
    data.push_str(&text_cell("G3", "Other"));
    data.push_str(&text_cell("H3", "x"));
    data.push_str(&text_cell("I3", "C123"));
    data.push_str("</row>");

    write_xlsx(&path, &[("TDoc List", &data)]);

    let workbook = TdocWorkbook::load(&path).expect("load workbook");
    assert_eq!(workbook.workbook_name(), path.display().to_string());
    assert_eq!(workbook.sheet_name(), "TDoc List");
    assert_eq!(workbook.headers().len(), 10);
    assert_eq!(workbook.headers()[0], "Source");
    assert_eq!(workbook.headers()[9], "Extra");
    assert_eq!(workbook.len(), 2);
    assert!(!workbook.is_empty());

    assert_eq!(workbook.cell(0, "Source"), Some("BSI (DE)"));
    assert_eq!(workbook.cell(0, "Spec"), Some("42"));
    assert_eq!(workbook.cell(0, "Contact ID"), Some(""));
    assert_eq!(workbook.cell(0, "Extra"), Some("extra value"));
    assert_eq!(workbook.cell(1, "Spec"), Some("33.501"));
    assert_eq!(workbook.cell(1, "Contact ID"), Some("C123"));
    assert_eq!(workbook.cell(0, "No Such Header"), None);
    assert_eq!(workbook.cell(99, "Source"), None);
    assert_eq!(workbook.rows()[0].cells().len(), 10);
    assert_eq!(workbook.rows()[0].iter().count(), 10);
    assert_eq!(
        workbook.column_values("Source"),
        Some(vec!["BSI (DE)", "Huawei"])
    );
    assert_eq!(workbook.row(1).map(|row| row.get(0)), Some("Huawei"));

    let clean = compute_meeting(&workbook, BSI_SOURCE_REGEX, false).expect("metrics");
    assert_eq!(clean.bsi_total, 1);
    assert_eq!(clean.bsi_clean, 1);
    assert_eq!(clean.bsi_count, 1);
    assert_eq!(clean.bsi_positive, 1);
    assert_eq!(count(&clean.scas, "BSI (DE)"), 1);
    assert_eq!(count(&clean.scas, "Huawei"), 0);

    let compiled = compile_regex(BSI_SOURCE_REGEX).expect("compile source regex");
    let unclean = compute_meeting_with_regex(&workbook, &compiled, true).expect("unclean metrics");
    assert_eq!(count(&unclean.scas, "BSI (DE)"), 1);
    assert_eq!(count(&unclean.scas, "Huawei"), 1);
}

#[test]
fn workbook_missing_required_column_is_typed_error_naming_sheet_and_column() {
    let directory = tempdir().expect("tempdir");
    let path = directory.path().join("missing-contact.xlsx");
    let mut data = sheet_row(
        1,
        &[
            Some("Source"),
            Some("Spec"),
            Some("Type"),
            Some("TDoc Status"),
            Some("Related WIs"),
            Some("Agenda item description"),
            Some("Title"),
        ],
    );
    data.push_str(&sheet_row(
        2,
        &[
            Some("BSI (DE)"),
            Some("33.501"),
            Some("CR"),
            Some("approved"),
            Some("SCAS_5G"),
            Some("A"),
            Some("x"),
        ],
    ));
    write_xlsx(&path, &[("TDoc List", &data)]);

    let error = TdocWorkbook::load(&path).expect_err("missing Contact column must fail");
    match error {
        Sa3Error::MissingRequiredColumn {
            workbook,
            sheet,
            column,
        } => {
            assert!(workbook.contains("missing-contact.xlsx"));
            assert_eq!(sheet, "TDoc List");
            assert_eq!(column, "Contact");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let error = TdocWorkbook::from_rows(["Source", "Spec"], Vec::<Vec<String>>::new())
        .expect_err("from_rows must validate required columns");
    match error {
        Sa3Error::MissingRequiredColumn { column, .. } => assert_eq!(column, "Type"),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn workbook_allows_trailing_empty_styled_row_at_excel_max() {
    let directory = tempdir().expect("tempdir");
    let path = directory.path().join("trailing-empty-row.xlsx");
    let mut data = minimal_tdoc_sheet_data();
    // Real TDoc exports contain a styled empty row at Excel row 1,048,550.
    data.push_str(r#"<row r="1048550" ht="15" customHeight="1"><c r="M1048550"/></row>"#);
    write_xlsx(&path, &[("Sheet1", &data)]);

    let workbook = TdocWorkbook::load(&path).expect("trailing empty row must be ignored");
    assert_eq!(workbook.len(), 1);
}

#[test]
fn load_meetings_loads_in_order_and_reports_missing_workbook() {
    let directory = tempdir().expect("tempdir");
    let data_dir = directory.path();
    let path = data_dir.join("TDoc_List_Meeting_SA3#150.xlsx");
    write_xlsx(&path, &[("Sheet1", &minimal_tdoc_sheet_data())]);
    fs::write(
        data_dir.join("meetings.toml"),
        r#"meetings = [
  { file = "TDoc_List_Meeting_SA3#150.xlsx", date = "2025-01-01" },
  { file = "TDoc_List_Meeting_SA3#151.xlsx" },
]"#,
    )
    .expect("write registry");

    let entries = read_registry(data_dir, None).expect("read registry");
    assert_eq!(entries[0].label, "SA3#150");
    assert_eq!(entries[1].label, "SA3#151");

    let error = load_meetings(&entries, data_dir).expect_err("missing #151 must fail");
    match error {
        Sa3Error::MeetingNotFound { path } => {
            assert_eq!(path, data_dir.join("TDoc_List_Meeting_SA3#151.xlsx"));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let loaded = load_meetings(&entries[..1], data_dir).expect("load existing workbook");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].entry.label, "SA3#150");
    assert_eq!(loaded[0].entry.date.as_deref(), Some("2025-01-01"));
    assert_eq!(loaded[0].workbook.len(), 1);
    assert_eq!(loaded[0].workbook.cell(0, "Contact"), Some("Ben Lorenz"));
}

// --- selectors -----------------------------------------------------------

fn meeting(file: &str, label: &str) -> MeetingEntry {
    MeetingEntry::from_file(file, Some(label.to_owned()), None)
}

fn selector_entries() -> Vec<MeetingEntry> {
    vec![
        meeting("TDoc_List_Meeting_SA3#109.xlsx", "SA3#109-Toulouse"),
        meeting("TDoc_List_Meeting_SA3#109-ad hoc-e.xlsx", "SA3#109-adhoc-e"),
        meeting("TDoc_List_Meeting_SA3#110.xlsx", "SA3#110-Athens"),
        meeting("TDoc_List_Meeting_SA3#111.xlsx", "SA3#111-Berlin"),
    ]
}

#[test]
fn resolve_meeting_exact_number_substring_and_adhoc_preference() {
    let entries = selector_entries();

    // Exact case-insensitive label, basename and stem.
    assert_eq!(resolve_meeting(&entries, "sa3#110-athens").unwrap(), 2);
    assert_eq!(resolve_meeting(&entries, "SA3#110-Athens").unwrap(), 2);
    assert_eq!(
        resolve_meeting(&entries, "tdoc_list_meeting_sa3#110.xlsx").unwrap(),
        2
    );
    assert_eq!(
        resolve_meeting(&entries, "TDoc_List_Meeting_SA3#110").unwrap(),
        2
    );

    // Number forms; `109` matches main + ad-hoc and prefers the unique main.
    for token in ["109", "SA3#109", "#109", "sa3#109", "  #109  "] {
        assert_eq!(
            resolve_meeting(&entries, token).unwrap(),
            0,
            "token={token}"
        );
    }

    // Explicit ad-hoc filename/stem/fragment picks the ad-hoc entry.
    assert_eq!(
        resolve_meeting(&entries, "TDoc_List_Meeting_SA3#109-ad hoc-e.xlsx").unwrap(),
        1
    );
    assert_eq!(
        resolve_meeting(&entries, "TDoc_List_Meeting_SA3#109-ad hoc-e").unwrap(),
        1
    );
    assert_eq!(resolve_meeting(&entries, "adhoc").unwrap(), 1);
    assert_eq!(resolve_meeting(&entries, "ad hoc").unwrap(), 1);

    // Substring in label/basename.
    assert_eq!(resolve_meeting(&entries, "athens").unwrap(), 2);
    assert_eq!(resolve_meeting(&entries, "toulouse").unwrap(), 0);
    assert_eq!(resolve_meeting(&entries, "berlin").unwrap(), 3);

    assert_eq!(
        resolve_meeting_entry(&entries, "#110").unwrap().label,
        "SA3#110-Athens"
    );
}

#[test]
fn resolve_meeting_unknown_and_ambiguous_errors() {
    let entries = selector_entries();

    let error = resolve_meeting(&entries, "nope").expect_err("unknown token must fail");
    assert!(matches!(
        &error,
        SelectorError::UnknownMeeting { token } if token == "nope"
    ));
    assert!(error.to_string().contains("unknown meeting"));

    // Two non-ad-hoc entries share number 109 alongside the ad-hoc one, so the
    // unique-main preference does not resolve it.
    let ambiguous = vec![
        meeting("TDoc_List_Meeting_SA3#109.xlsx", "SA3#109-Toulouse"),
        meeting("TDoc_List_Meeting_SA3#109-adhoc-e.xlsx", "SA3#109-adhoc-e"),
        meeting("TDoc_List_Meeting_SA3#109-extra.xlsx", "SA3#109-extra"),
    ];
    let error = resolve_meeting(&ambiguous, "109").expect_err("ambiguous number must fail");
    match &error {
        SelectorError::Ambiguous { token, labels } => {
            assert_eq!(token, "109");
            assert_eq!(
                labels,
                &vec![
                    "SA3#109-Toulouse".to_owned(),
                    "SA3#109-adhoc-e".to_owned(),
                    "SA3#109-extra".to_owned()
                ]
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(error.to_string().contains("matches multiple meetings"));
    assert!(error.to_string().contains("SA3#109-Toulouse"));
}

#[test]
fn select_range_from_to_last_step_and_errors() {
    let entries = selector_entries();
    let labels = |selection: &MeetingSelection| -> Vec<String> {
        select_range(&entries, selection)
            .expect("valid selection")
            .into_iter()
            .map(|entry| entry.label.clone())
            .collect()
    };
    let all = vec![
        "SA3#109-Toulouse".to_owned(),
        "SA3#109-adhoc-e".to_owned(),
        "SA3#110-Athens".to_owned(),
        "SA3#111-Berlin".to_owned(),
    ];

    assert_eq!(labels(&MeetingSelection::default()), all);
    assert_eq!(
        labels(&MeetingSelection::new().with_from("109").with_to("110")),
        all[..=2].to_vec()
    );
    assert_eq!(
        labels(&MeetingSelection::new().with_from("110")),
        all[2..].to_vec()
    );
    assert_eq!(
        labels(&MeetingSelection::new().with_to("#110")),
        all[..=2].to_vec()
    );
    assert_eq!(
        labels(&MeetingSelection::new().with_last(2)),
        all[2..].to_vec()
    );
    assert_eq!(labels(&MeetingSelection::new().with_last(99)), all);
    assert_eq!(
        labels(&MeetingSelection::new().with_step(2)),
        vec!["SA3#109-Toulouse".to_owned(), "SA3#110-Athens".to_owned()]
    );
    assert_eq!(
        labels(&MeetingSelection::new().with_last(3).with_step(2)),
        vec!["SA3#109-adhoc-e".to_owned(), "SA3#111-Berlin".to_owned()]
    );
    assert_eq!(
        select_indices(&entries, &MeetingSelection::new().with_step(2)).unwrap(),
        vec![0, 2]
    );

    assert_eq!(
        select_range(&entries, &MeetingSelection::new().with_step(0)).unwrap_err(),
        SelectorError::InvalidStep
    );
    assert_eq!(
        select_range(&entries, &MeetingSelection::new().with_last(0)).unwrap_err(),
        SelectorError::InvalidLast
    );
    assert_eq!(
        select_range(
            &entries,
            &MeetingSelection::new().with_last(2).with_from("109")
        )
        .unwrap_err(),
        SelectorError::LastWithRange
    );
    assert_eq!(
        select_range(
            &entries,
            &MeetingSelection::new().with_last(2).with_to("110")
        )
        .unwrap_err(),
        SelectorError::LastWithRange
    );
    assert_eq!(
        select_range(
            &entries,
            &MeetingSelection::new().with_from("111").with_to("109")
        )
        .unwrap_err(),
        SelectorError::FromAfterTo
    );
    assert!(matches!(
        select_range(&entries, &MeetingSelection::new().with_from("nope")).unwrap_err(),
        SelectorError::UnknownMeeting { token } if token == "nope"
    ));
    assert!(matches!(
        select_range(&entries, &MeetingSelection::new().with_to("nope")).unwrap_err(),
        SelectorError::UnknownMeeting { .. }
    ));

    let empty: Vec<MeetingEntry> = Vec::new();
    assert_eq!(
        select_range(&empty, &MeetingSelection::new()).unwrap_err(),
        SelectorError::FromAfterTo
    );
    assert!(select_range(&empty, &MeetingSelection::new().with_last(3))
        .unwrap()
        .is_empty());
}

// --- config --------------------------------------------------------------

#[test]
fn config_constants_match_legacy_exactly() {
    assert_eq!(
        BSI_SOURCE_REGEX,
        r"BSI \(DE\)|BSI\(DE\)|Federal Office for Information Security \(BSI\)|BSI \(Germany\)|BSI"
    );
    assert_eq!(
        SOURCE_PRESETS,
        &[("bsi", BSI_SOURCE_REGEX), ("huawei", HUAWEI_SOURCE_REGEX)]
    );
    assert_eq!(SCAS_WI_REGEX, "SCAS");
    assert_eq!(
        DELEGATES,
        &[
            "Joerg Andreas",
            "Ben Lorenz",
            "Michael Doubrava",
            "Andreas Pashalidis",
            "Lisanne Gebhardt",
        ]
    );

    let expected_contributors: &[(&str, &str)] = &[
        ("TELUS", r"TELUS|Telus"),
        ("Nokia", r"Nokia"),
        ("Hisilicon", r"Hisilicon|HiSilicon"),
        (
            "Qualcomm",
            r"Qualcomm|Qualcomm Incoporated|Qualcomm Incorporated",
        ),
        ("Huawei", r"Huawei"),
        (
            "T-Mobile USA",
            r"T-Mobile USA Inc.T-Mobile US|T-Mobile USA Inc.|T-Mobile US|T-mobile|T-Mobile USA",
        ),
        ("CAICT", r"CAICT"),
        ("IIT Bombay", r"IIT Bombay"),
        ("ZTE", r"ZTE|ZTE Corporation"),
        (
            "Deutsche Telekom",
            r"Deutsche Telekom AG|Deutsche Telekom|Deutsche Telecom",
        ),
        (
            "Keysight Technologies",
            r"Keysight Technologies UK Ltd|Keysight Technologies|Keysight Technologies UK",
        ),
        (
            "China Mobile",
            r"China Mobile|China Mobile \(Suzhou\) Software|China Mobile Com. Corporation",
        ),
        (
            "BSI (DE)",
            r"BSI \(DE\)|BSI\(DE\)|BSI \(Germany\)|Federal Office for Information Security \(BSI\)|BSI",
        ),
        ("Samsung", r"Samsung"),
        ("Telecom Italia Mobile", r"Telecom Italia Mobile"),
        ("MITRE", r"MITRE|MITRE Corporation"),
        ("China Telecom", r"China Telecom"),
        ("Ericsson", r"Ericsson|Ericson"),
        ("China Unicom", r"China Unicom"),
        ("ISSDU", r"ISSDU"),
        ("Nokia Shanghai Bell", r"Nokia Shanghai Bell"),
    ];
    assert_eq!(SCAS_CONTRIBUTORS, expected_contributors);

    assert_eq!(COOP_GROUPING.len(), 17);
    let group_names: Vec<&str> = COOP_GROUPING.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        group_names,
        vec![
            "Nokia",
            "Deutsche Telekom",
            "MITRE",
            "Ericsson",
            "Keysight",
            "T-Mobile",
            "Montsecure",
            "Qualcomm",
            "Rakuten Mobile",
            "Philips",
            "Home Office",
            "ZTE",
            "Telecom Italia",
            "NTT Docomo",
            "UK Gov (NCSC,NPL,NTAC,..)",
            "US Gov (NIST,NSA,FBI,...)",
            "Comcast",
        ]
    );
    assert_eq!(
        COOP_GROUPING
            .iter()
            .find(|(name, _)| *name == "Rakuten Mobile")
            .expect("Rakuten group")
            .1,
        &[
            "Rakuten Mobile",
            "Rakuten Mobile Inc.",
            "Rakuten Mobile, Inc",
            "Rakuten Mobile, Inc, Inc",
        ]
    );
}

#[test]
fn source_presets_and_regex_validation_errors() {
    let bsi = resolve_source("bsi").expect("bsi preset");
    assert_eq!(bsi.pattern, BSI_SOURCE_REGEX);
    assert_eq!(bsi.label, "BSI");
    assert!(bsi.regex.is_match("BSI (DE)"));

    let bsi_upper = resolve_source("BSI").expect("uppercase bsi preset");
    assert_eq!(bsi_upper.pattern, BSI_SOURCE_REGEX);
    assert_eq!(bsi_upper.label, "BSI");

    let huawei = resolve_source("HuaWei").expect("huawei preset");
    assert_eq!(huawei.pattern, HUAWEI_SOURCE_REGEX);
    assert_eq!(huawei.label, "Huawei");
    assert!(huawei.regex.is_match("HiSilicon"));

    let custom = resolve_source("Acme|Foo").expect("custom regex");
    assert_eq!(custom.pattern, "Acme|Foo");
    assert_eq!(custom.label, "Acme|Foo");
    assert!(custom.regex.is_match("Foo"));
    assert!(!custom.regex.is_match("foo"));

    validate_regex("bsi").expect("valid regex");

    let error = resolve_source("(").expect_err("invalid regex must fail");
    assert!(matches!(
        &error,
        Sa3Error::InvalidRegex { pattern, .. } if pattern == "("
    ));
    assert!(error.to_string().contains("invalid source regex"));

    let lookahead = resolve_source("(?=BSI)").expect_err("lookahead is unsupported");
    match lookahead {
        Sa3Error::InvalidRegex { message, .. } => {
            assert!(message.contains("not supported"), "message={message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let backreference = resolve_source(r"(BSI)\1").expect_err("backreference is unsupported");
    match backreference {
        Sa3Error::InvalidRegex { message, .. } => {
            assert!(message.contains("not supported"), "message={message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    validate_regex("[").expect_err("invalid regex must fail validation");
}

// --- metrics -------------------------------------------------------------

fn row(
    source: &str,
    spec: &str,
    status: &str,
    wis: &str,
    agenda: &str,
    contact: &str,
    title: &str,
) -> Vec<String> {
    vec![
        source.to_owned(),
        spec.to_owned(),
        "CR".to_owned(),
        status.to_owned(),
        wis.to_owned(),
        agenda.to_owned(),
        contact.to_owned(),
        title.to_owned(),
    ]
}

fn workbook(rows: Vec<Vec<String>>) -> TdocWorkbook {
    TdocWorkbook::from_rows(REQUIRED_HEADERS, rows).expect("valid synthetic workbook")
}

fn count(entries: &[(String, i64)], key: &str) -> i64 {
    entries
        .iter()
        .find(|(existing, _)| existing == key)
        .map(|(_, value)| *value)
        .unwrap_or(0)
}

fn assert_counts(entries: &[(String, i64)], expected: &[(&str, i64)]) {
    let actual: Vec<(&str, i64)> = entries
        .iter()
        .map(|(key, value)| (key.as_str(), *value))
        .collect();
    assert_eq!(actual, expected);
}

fn legacy_fixture() -> TdocWorkbook {
    workbook(vec![
        row(
            "BSI (DE)",
            "33.501",
            "approved",
            "SCAS_5G",
            "A",
            "Ben Lorenz",
            "x",
        ),
        row(
            "BSI (DE)",
            "33.501",
            "revised",
            "SCAS_5G",
            "A",
            "Ben Lorenz",
            "x",
        ),
        row("Huawei", "33.501", "agreed", "SCAS_5G", "A", "Other", "x"),
    ])
}

#[test]
fn revision_filter_metrics() {
    let fixture = legacy_fixture();
    let clean = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    let dirty = compute_meeting(&fixture, BSI_SOURCE_REGEX, true).unwrap();

    assert_eq!(clean.bsi_total, 2);
    assert_eq!(clean.bsi_clean, 1);
    assert_eq!(clean.bsi_count, 1);
    assert_eq!(dirty.bsi_total, 2);
    assert_eq!(dirty.bsi_clean, 1);
    assert_eq!(dirty.bsi_count, 2);
    assert_eq!(clean.bsi_positive, 1);
    assert_eq!(dirty.bsi_positive, 1);
}

#[test]
fn scas_counts_all_sources_in_fixed_order() {
    let fixture = legacy_fixture();
    let metrics = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    assert_eq!(count(&metrics.scas, "BSI (DE)"), 1);
    assert_eq!(count(&metrics.scas, "Huawei"), 1);
    assert_eq!(count(&metrics.scas, "Nokia"), 0);
    assert_eq!(metrics.scas.len(), SCAS_CONTRIBUTORS.len());
    let actual_order: Vec<&str> = metrics.scas.iter().map(|(key, _)| key.as_str()).collect();
    let expected_order: Vec<&str> = SCAS_CONTRIBUTORS.iter().map(|(name, _)| *name).collect();
    assert_eq!(actual_order, expected_order);

    let dirty = compute_meeting(&fixture, BSI_SOURCE_REGEX, true).unwrap();
    assert_eq!(count(&dirty.scas, "BSI (DE)"), 2);
    assert_eq!(count(&dirty.scas, "Huawei"), 1);
}

#[test]
fn agenda_counts_all_sources_clean_vs_unclean() {
    let fixture = legacy_fixture();
    let clean = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    let dirty = compute_meeting(&fixture, BSI_SOURCE_REGEX, true).unwrap();
    assert_counts(&clean.agenda, &[("A", 2)]);
    assert_counts(&dirty.agenda, &[("A", 3)]);
}

#[test]
fn removed_roaming_status_and_type_metrics_are_absent() {
    // Exhaustive struct literal pins the public field set: legacy removed
    // fields `roaming`, `status_bsi`, `status_huawei` and `type` do not exist.
    let metrics = MeetingMetrics {
        bsi_total: 0,
        bsi_clean: 0,
        bsi_count: 0,
        bsi_positive: 0,
        spec: Vec::new(),
        wi: Vec::new(),
        agenda: Vec::new(),
        scas: Vec::new(),
        delegate: Vec::new(),
        coop: Vec::new(),
    };
    assert_eq!(metrics, MeetingMetrics::default());
}

#[test]
fn coop_parsing_artifacts_absent() {
    let fixture = workbook(vec![
        row(
            "Rakuten Mobile, Inc, BSI(DE)",
            "33.501",
            "approved",
            "-",
            "A",
            "x",
            "x",
        ),
        row(
            "Vaan Megam, BSI (DE)",
            "33.501",
            "approved",
            "-",
            "A",
            "x",
            "x",
        ),
        row("BSI, Vaan Megam", "33.501", "approved", "-", "A", "x", "x"),
        row(
            "Federal Office for Information Security (BSI), Vaan Megam",
            "33.501",
            "approved",
            "-",
            "A",
            "x",
            "x",
        ),
    ]);
    let metrics = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    assert_counts(&metrics.coop, &[("Rakuten Mobile", 1), ("Vaan Megam", 3)]);
}

#[test]
fn coop_consolidates_duplicate_companies() {
    let sources = [
        "BSI (DE), Vivo",
        "BSI (DE), Vivo",
        "BSI (DE), vivo",
        "BSI (DE), Qualcomm",
        "BSI (DE), Qualcomm",
        "BSI (DE), Qualcomm Incorporated",
        "BSI (DE), Telus",
        "BSI (DE), Telus",
        "BSI (DE), TELUS",
    ];
    let fixture = workbook(
        sources
            .iter()
            .map(|source| row(source, "33.501", "approved", "-", "A", "x", "x"))
            .collect(),
    );
    let metrics = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    assert_eq!(count(&metrics.coop, "Vivo"), 3);
    assert_eq!(count(&metrics.coop, "vivo"), 0);
    assert_eq!(count(&metrics.coop, "Qualcomm"), 3);
    assert_eq!(count(&metrics.coop, "Qualcomm Incorporated"), 0);
    assert_eq!(count(&metrics.coop, "Telus"), 3);
    assert_eq!(count(&metrics.coop, "TELUS"), 0);
    assert_eq!(metrics.coop.len(), 3);
    assert_counts(&metrics.coop, &[("Qualcomm", 3), ("Vivo", 3), ("Telus", 3)]);
}

#[test]
fn sum_dicts_and_helpers() {
    let first = vec![("a".to_owned(), 1)];
    let second = vec![("a".to_owned(), 2), ("b".to_owned(), 3)];
    assert_eq!(
        sum_dicts([&first, &second]),
        vec![("a".to_owned(), 3), ("b".to_owned(), 3)]
    );

    // Mixed case is preferred deterministically, then alphabetical.
    assert_eq!(
        merge_case_variants(&[
            ("ORANGE".to_owned(), 1),
            ("Orange".to_owned(), 2),
            ("orange".to_owned(), 3),
        ]),
        vec![("Orange".to_owned(), 6)]
    );
    assert_eq!(
        merge_case_variants(&[("apple".to_owned(), 1), ("Apple".to_owned(), 2)]),
        vec![("Apple".to_owned(), 3)]
    );

    let data = vec![
        ("Vivo".to_owned(), 2),
        ("Nokia Shanghai Bell".to_owned(), 1),
        ("OtherCo".to_owned(), 4),
        ("Nokia".to_owned(), 3),
    ];
    let grouped = sum_categories_keep_others(&data, COOP_GROUPING);
    assert_eq!(count(&grouped, "Nokia"), 4);
    assert_eq!(count(&grouped, "Vivo"), 2);
    assert_eq!(count(&grouped, "OtherCo"), 4);
    let nonzero: Vec<(&str, i64)> = grouped
        .iter()
        .filter(|(_, value)| *value != 0)
        .map(|(key, value)| (key.as_str(), *value))
        .collect();
    assert_eq!(nonzero, vec![("Nokia", 4), ("Vivo", 2), ("OtherCo", 4)]);
}

#[test]
fn spec_wi_agenda_normalization_and_positive_counts() {
    let fixture = workbook(vec![
        row(
            "BSI (DE)",
            "33.50",
            "approved",
            "WI_A, WI_B",
            "Item 1",
            "Ben Lorenz",
            "doc one",
        ),
        row(
            "BSI (DE)",
            "33.501",
            "revised",
            "WI_A",
            "Item 1",
            "Ben Lorenz",
            "about 33.500 maybe",
        ),
        row(
            "Huawei",
            "33.501",
            "agreed",
            "WI_A",
            "Item 2",
            "Other",
            "mentions 33.500 spec",
        ),
        row(
            "BSI (DE)",
            "33.501",
            "merged",
            "WI_B",
            "Item 2",
            "Joerg Andreas",
            "work on 33x500",
        ),
        row(
            "BSI (DE)",
            "33.501",
            "endorsed",
            "WI_A",
            "Item 3",
            "Michael Doubrava",
            "plain",
        ),
        row(
            "BSI (DE)",
            "33.501",
            "Revised",
            "WI_A",
            "Item 3",
            "Ben Lorenz",
            "plain",
        ),
        row(
            "BSI (DE)",
            "33.5[",
            "approved",
            "-",
            "Item 4",
            "Andreas Pashalidis",
            "literal 33.5[ title",
        ),
    ]);

    let clean = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    let dirty = compute_meeting(&fixture, BSI_SOURCE_REGEX, true).unwrap();

    // Source rows: 0,1,3,4,5,6. Clean excludes lowercase "revised" row 1;
    // "Revised" (capital R) is not matched by the case-sensitive legacy regex.
    assert_eq!(clean.bsi_total, 6);
    assert_eq!(clean.bsi_clean, 5);
    assert_eq!(clean.bsi_count, 5);
    assert_eq!(dirty.bsi_total, 6);
    assert_eq!(dirty.bsi_clean, 5);
    assert_eq!(dirty.bsi_count, 6);
    assert_eq!(clean.bsi_positive, 4);
    assert_eq!(dirty.bsi_positive, 4);

    // 33.50 -> 33.500; title regex "33.500" matches "33x500" (dot is regex);
    // invalid spec regex "33.5[" falls back to escaped literal matching.
    assert_counts(&clean.spec, &[("33.500", 1), ("33.501", 3), ("33.5[", 1)]);
    assert_counts(&dirty.spec, &[("33.500", 2), ("33.501", 4), ("33.5[", 1)]);

    // Legacy WI quirk: whole-cell equality against each fragment; duplicate
    // fragments from distinct unique cells accumulate.
    assert_counts(&clean.wi, &[("WI_A", 4), ("WI_B", 2), ("-", 1)]);
    assert_counts(&dirty.wi, &[("WI_A", 6), ("WI_B", 2), ("-", 1)]);

    assert_counts(
        &clean.agenda,
        &[("Item 1", 1), ("Item 2", 2), ("Item 3", 2), ("Item 4", 1)],
    );
    assert_counts(
        &dirty.agenda,
        &[("Item 1", 2), ("Item 2", 2), ("Item 3", 2), ("Item 4", 1)],
    );
}

#[test]
fn status_revision_and_positive_semantics() {
    let fixture = workbook(vec![
        row(
            "BSI (DE)",
            "33.501",
            "approved revised",
            "SCAS",
            "A",
            "Ben Lorenz",
            "x",
        ),
        row(
            "BSI (DE)",
            "33.501",
            "Revised",
            "SCAS",
            "A",
            "Ben Lorenz",
            "x",
        ),
    ]);
    let clean = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    let dirty = compute_meeting(&fixture, BSI_SOURCE_REGEX, true).unwrap();

    assert_eq!(clean.bsi_total, 2);
    assert_eq!(clean.bsi_clean, 1);
    assert_eq!(clean.bsi_count, 1);
    // Positive status is not revision filtered: "approved revised" counts.
    assert_eq!(clean.bsi_positive, 1);
    assert_eq!(dirty.bsi_count, 2);
    assert_eq!(dirty.bsi_positive, 1);
    assert_eq!(count(&clean.scas, "BSI (DE)"), 1);
    assert_eq!(count(&dirty.scas, "BSI (DE)"), 2);
}

#[test]
fn wi_skips_nan_and_missing_cells() {
    let fixture = workbook(vec![
        row("BSI (DE)", "33.501", "approved", "nan", "A", "x", "x"),
        row("BSI (DE)", "33.501", "approved", "", "A", "x", "x"),
        row("BSI (DE)", "33.501", "approved", "SCAS_WI", "A", "x", "x"),
    ]);
    let metrics = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    assert_eq!(metrics.wi, vec![("SCAS_WI".to_owned(), 1)]);
    assert!(!metrics
        .wi
        .iter()
        .any(|(key, _)| key == "nan" || key.is_empty()));
}

#[test]
fn delegate_fixed_order_and_intentional_clean_revision_filtering() {
    let fixture = workbook(vec![
        row(
            "BSI (DE)",
            "33.501",
            "approved",
            "-",
            "A",
            "Ben Lorenz",
            "x",
        ),
        row("BSI (DE)", "33.501", "revised", "-", "A", "Ben Lorenz", "x"),
        row("Huawei", "33.501", "approved", "-", "A", "Ben Lorenz", "x"),
        row(
            "BSI (DE)",
            "33.501",
            "revised",
            "-",
            "A",
            "Joerg Andreas",
            "x",
        ),
        row(
            "BSI (DE)",
            "33.501",
            "approved",
            "-",
            "A",
            "Lisanne Gebhardt",
            "x",
        ),
        row("BSI (DE)", "33.501", "approved", "-", "A", "Nobody", "x"),
    ]);

    let clean = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    let dirty = compute_meeting(&fixture, BSI_SOURCE_REGEX, true).unwrap();

    // G-STATS-EXPECTED-CHANGE: legacy clean counted revised rows for delegate
    // (Ben 3, Joerg 1). New clean excludes revised rows everywhere while
    // still ignoring the selected-source filter (Huawei row counts).
    assert_counts(
        &clean.delegate,
        &[
            ("Joerg Andreas", 0),
            ("Ben Lorenz", 2),
            ("Michael Doubrava", 0),
            ("Andreas Pashalidis", 0),
            ("Lisanne Gebhardt", 1),
        ],
    );
    // Unclean keeps revised rows and has no revision filter.
    assert_counts(
        &dirty.delegate,
        &[
            ("Joerg Andreas", 1),
            ("Ben Lorenz", 3),
            ("Michael Doubrava", 0),
            ("Andreas Pashalidis", 0),
            ("Lisanne Gebhardt", 1),
        ],
    );
}

#[test]
fn coop_intentional_clean_revision_filtering() {
    let fixture = workbook(vec![
        row(
            "BSI (DE), Vaan Megam",
            "33.501",
            "approved",
            "-",
            "A",
            "x",
            "x",
        ),
        row(
            "BSI (DE), Vaan Megam",
            "33.501",
            "revised",
            "-",
            "A",
            "x",
            "x",
        ),
        row("BSI (DE), Nokia", "33.501", "approved", "-", "A", "x", "x"),
        row(
            "BSI (DE), Nokia Shanghai Bell",
            "33.501",
            "revised",
            "-",
            "A",
            "x",
            "x",
        ),
        row("Huawei, Nokia", "33.501", "approved", "-", "A", "x", "x"),
    ]);

    let clean = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    let dirty = compute_meeting(&fixture, BSI_SOURCE_REGEX, true).unwrap();

    // G-STATS-EXPECTED-CHANGE: legacy clean included revised rows for coop
    // (Nokia 2, Vaan Megam 2, same as unclean). New clean excludes them;
    // unclean still includes them and still ignores non-selected sources.
    assert_counts(&clean.coop, &[("Nokia", 1), ("Vaan Megam", 1)]);
    assert_counts(&dirty.coop, &[("Nokia", 2), ("Vaan Megam", 2)]);
}

#[test]
fn coop_nokia_replacement_and_bsi_stripping() {
    let fixture = workbook(vec![
        row(
            "BSI (DE), Nokia, Nokia Shanghai Bell",
            "33.501",
            "approved",
            "-",
            "A",
            "x",
            "x",
        ),
        row("BSI (DE), Nokia", "33.501", "approved", "-", "A", "x", "x"),
        row(
            "BSI (DE), BSI (Germany)",
            "33.501",
            "approved",
            "-",
            "A",
            "x",
            "x",
        ),
    ]);
    let metrics = compute_meeting(&fixture, BSI_SOURCE_REGEX, false).unwrap();
    // Exact "Nokia, Nokia Shanghai Bell" -> "Nokia" replacement before split,
    // and every BSI spelling strips to no partner.
    assert_counts(&metrics.coop, &[("Nokia", 2)]);
}

#[test]
fn compute_meeting_rejects_invalid_source_regex() {
    let fixture = workbook(vec![row(
        "BSI (DE)", "33.501", "approved", "-", "A", "x", "x",
    )]);
    let error = compute_meeting(&fixture, "(", false).expect_err("invalid regex must fail");
    assert!(matches!(
        &error,
        Sa3Error::InvalidRegex { pattern, .. } if pattern == "("
    ));
}
