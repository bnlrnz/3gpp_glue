//! S5-07 tests: SA3 contribution table selection, titles, sorting, grouping,
//! golden Markdown export and atomic file saving.

use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, FixedOffset, TimeZone};
use glue_core::fs::FsError;
use glue_sa3::config::Sa3Settings;
use glue_sa3::index::MeetingIndex;
use glue_sa3::model::Sa3Tdoc;
use glue_sa3::paths::Sa3Paths;
use glue_sa3::table::{
    build_contribution_table, build_contribution_table_from_index, default_table_filename,
    format_table_filename_timestamp, format_table_timestamp, render_contribution_markdown,
    save_contribution_table, save_markdown_table, ContributionTable, SortColumn, TableContext,
    TableError, TableOptions, TableSelection, APPENDED_COLUMNS, CONTRIBUTION_COLUMNS,
};
use glue_sa3::workbook::LEGACY_COLUMNS;
use serde_json::Value;
use tempfile::tempdir;

fn timestamp() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(2 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 12, 22, 23, 45, 9)
        .single()
        .unwrap()
}

fn full_headers() -> Vec<String> {
    LEGACY_COLUMNS.iter().map(|c| (*c).to_owned()).collect()
}

fn table_headers() -> Vec<String> {
    CONTRIBUTION_COLUMNS
        .iter()
        .map(|c| (*c).to_owned())
        .collect()
}

fn headers(names: &[&str]) -> Vec<String> {
    names.iter().map(|c| (*c).to_owned()).collect()
}

fn tdoc(tdoc: &str, agenda: &str, spec: &str, title: &str, source: &str) -> Sa3Tdoc {
    Sa3Tdoc {
        tdoc: tdoc.to_owned(),
        agenda_item: agenda.to_owned(),
        spec: spec.to_owned(),
        title: title.to_owned(),
        source: source.to_owned(),
        ..Sa3Tdoc::default()
    }
}

fn sample_rows() -> Vec<Sa3Tdoc> {
    vec![
        tdoc("S3-250001", "6.1", "33.501", "Alpha", "Nokia, BSI"),
        tdoc("S3-250002", "6.2", "33.501", "Beta", "Ericsson"),
        tdoc("S3-250003", "5.1", "33.128", "Gamma", ""),
        tdoc("S3-250004", "6.0", "33.501", "Delta", "bsi"),
        tdoc("S3-250005", "", "", "Epsilon", "Nokia"),
    ]
}

fn options_for(meeting: &str, selection: TableSelection) -> TableOptions {
    TableOptions::default()
        .with_meeting(meeting)
        .with_selection(selection)
}

fn build(
    rows: &[Sa3Tdoc],
    headers: Option<&[String]>,
    options: &TableOptions,
) -> Result<ContributionTable, TableError> {
    build_contribution_table(rows, headers, options, timestamp())
}

fn tdocs(table: &ContributionTable) -> Vec<&str> {
    table.rows.iter().map(|row| row.tdoc.as_str()).collect()
}

#[test]
fn selection_all_own_others_company_is_case_insensitive() {
    let h = full_headers();
    let rows = sample_rows();

    let all = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    assert_eq!(all.total_contributions, 5);
    assert_eq!(tdocs(&all).len(), 5);

    let own = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::Own),
    )
    .unwrap();
    assert_eq!(tdocs(&own), vec!["S3-250004", "S3-250001"]);

    let others = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::Others),
    )
    .unwrap();
    // Empty Source is not "own" and stays in others (legacy ~contains na=False).
    assert_eq!(tdocs(&others), vec!["S3-250003", "S3-250002", "S3-250005"]);

    let company = build(
        &rows,
        Some(&h),
        &options_for(
            "TSGS3_125_Dallas",
            TableSelection::Company("nokia".to_owned()),
        ),
    )
    .unwrap();
    assert_eq!(tdocs(&company), vec!["S3-250001", "S3-250005"]);
    assert!(company.rows.iter().all(|row| !row.source.is_empty()));

    // Missing/empty Source never matches positive filters.
    let mut custom = rows.clone();
    custom.push(tdoc("S3-250006", "7.1", "33.501", "Empty", ""));
    let company = build(
        &custom,
        Some(&h),
        &options_for(
            "TSGS3_125_Dallas",
            TableSelection::Company("nokia".to_owned()),
        ),
    )
    .unwrap();
    assert_eq!(tdocs(&company), vec!["S3-250001", "S3-250005"]);
}

#[test]
fn selection_errors_match_legacy_messages() {
    let h = full_headers();

    let err = build(
        &[],
        Some(&headers(&["TDoc", "Title"])),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::NoDocumentData));
    assert_eq!(
        err.to_string(),
        "No document data available for table creation."
    );

    let rows = sample_rows();
    let err = build(
        &rows,
        Some(&headers(&["TDoc", "Title", "Spec"])),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::MissingSourceColumn));
    assert_eq!(
        err.to_string(),
        "No Source column found in document data - cannot filter by company"
    );

    let others_only = vec![tdoc("S3-1", "1", "33.501", "A", "Ericsson")];
    let err = build(
        &others_only,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::Own),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        TableError::NoDocumentsForCompany { ref company } if company == "BSI"
    ));
    assert_eq!(
        err.to_string(),
        "No documents found for company 'BSI' in current dataset"
    );

    let own_only = vec![tdoc("S3-1", "1", "33.501", "A", "BSI, Nokia")];
    let err = build(
        &own_only,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::Others),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        TableError::NoDocumentsExcluding { ref company } if company == "BSI"
    ));
    assert_eq!(
        err.to_string(),
        "No documents found excluding BSI contributions"
    );

    let err = build(
        &own_only,
        Some(&h),
        &options_for(
            "TSGS3_125_Dallas",
            TableSelection::Company("Acme".to_owned()),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        TableError::NoDocumentsForCompany { ref company } if company == "Acme"
    ));
    assert_eq!(
        err.to_string(),
        "No documents found for company 'Acme' in current dataset"
    );

    let err = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::Company(String::new())),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::InvalidOptions(_)));

    let mut opts = options_for("TSGS3_125_Dallas", TableSelection::Own);
    opts.my_company.clear();
    let err = build(&rows, Some(&h), &opts).unwrap_err();
    assert!(matches!(err, TableError::InvalidOptions(_)));

    let err = build(
        &rows,
        Some(&h),
        &TableOptions::default().with_selection(TableSelection::All),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::MissingMeeting));
}

#[test]
fn titles_match_legacy_base_context_and_override_rules() {
    let h = full_headers();
    let mixed_rows = vec![
        tdoc("S3-1", "1", "33.501", "A", "BSI"),
        tdoc("S3-2", "2", "33.501", "B", "Nokia"),
    ];

    let base = |selection: TableSelection| {
        build(
            &mixed_rows,
            Some(&h),
            &options_for("TSGS3_125_Dallas", selection),
        )
        .unwrap()
        .title
    };

    assert_eq!(base(TableSelection::All), "All Contributions");
    assert_eq!(base(TableSelection::Own), "BSI Contributions");
    assert_eq!(
        base(TableSelection::Others),
        "Other Contributions (excluding BSI)"
    );
    assert_eq!(
        base(TableSelection::Company("Nokia".to_owned())),
        "Nokia Contributions"
    );

    let contextual = |selection: TableSelection, context: TableContext| {
        build(
            &mixed_rows,
            Some(&h),
            &options_for("TSGS3_125_Dallas", selection).with_context(context),
        )
        .unwrap()
        .title
    };

    assert_eq!(
        contextual(TableSelection::All, TableContext::AllDocuments),
        "All Contributions"
    );
    assert_eq!(
        contextual(TableSelection::All, TableContext::Filtered),
        "Filtered Contributions"
    );
    assert_eq!(
        contextual(TableSelection::Own, TableContext::AllDocuments),
        "BSI Own Contributions (all documents)"
    );
    assert_eq!(
        contextual(TableSelection::Own, TableContext::Filtered),
        "BSI Own Contributions (from filtered results)"
    );
    assert_eq!(
        contextual(TableSelection::Others, TableContext::AllDocuments),
        "Other Companies' Contributions (all documents, excluding BSI)"
    );
    assert_eq!(
        contextual(TableSelection::Others, TableContext::Filtered),
        "Other Companies' Contributions (from filtered results, excluding BSI)"
    );
    // Company has no legacy context-specific wording.
    assert_eq!(
        contextual(
            TableSelection::Company("Nokia".to_owned()),
            TableContext::Filtered
        ),
        "Nokia Contributions"
    );

    let acme_rows = vec![tdoc("S3-2", "1", "33.501", "A", "Acme")];
    let mut opts = options_for("TSGS3_125_Dallas", TableSelection::Own);
    opts.my_company = "Acme".to_owned();
    opts.title = Some("Custom Title".to_owned());
    let table = build(&acme_rows, Some(&h), &opts).unwrap();
    assert_eq!(table.title, "Custom Title");

    opts.title = Some(String::new());
    let table = build(&acme_rows, Some(&h), &opts).unwrap();
    assert_eq!(table.title, "Acme Contributions");

    opts.title = Some(" ".to_owned());
    let table = build(&acme_rows, Some(&h), &opts).unwrap();
    assert_eq!(table.title, " ");

    let mut filtered = options_for("TSGS3_125_Dallas", TableSelection::Others)
        .with_context(TableContext::Filtered);
    filtered.my_company = "Acme".to_owned();
    let err = build(&acme_rows, Some(&h), &filtered).unwrap_err();
    assert!(matches!(
        err,
        TableError::NoDocumentsExcluding { ref company } if company == "Acme"
    ));
}

#[test]
fn default_sort_uses_agenda_spec_tdoc_with_missing_last_and_stable_ties() {
    let h = full_headers();
    let mut rows = vec![
        tdoc("S3-3", "2", "b", "A", "Nokia"),
        tdoc("S3-2", "1", "z", "B", "Nokia"),
        tdoc("S3-9", "1", "a", "C", "Nokia"),
        tdoc("S3-1", "", "a", "D", "Nokia"),
        tdoc("S3-0", "1", "", "E", "Nokia"),
        tdoc("S3-5", "1", "a", "first", "Nokia"),
        tdoc("S3-5", "1", "a", "second", "Nokia"),
    ];
    let table = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    let ordered: Vec<&str> = table.rows.iter().map(|row| row.title.as_str()).collect();
    assert_eq!(ordered, vec!["first", "second", "C", "B", "E", "A", "D"]);

    // Stable tie: identical sort keys preserve original input order.
    let tied = vec![
        tdoc("S3-1", "1", "a", "one", "Nokia"),
        tdoc("S3-1", "1", "a", "two", "Nokia"),
        tdoc("S3-1", "1", "a", "three", "Nokia"),
    ];
    let table = build(
        &tied,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    assert_eq!(
        table
            .rows
            .iter()
            .map(|row| row.title.as_str())
            .collect::<Vec<_>>(),
        vec!["one", "two", "three"]
    );

    // Whitespace-only values are ordinary strings, not blank cells.
    rows.clear();
    rows.push(tdoc("S3-2", "  ", "a", "space", "Nokia"));
    rows.push(tdoc("S3-1", "1", "a", "digit", "Nokia"));
    let table = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    // " " sorts before "1" (ASCII space < '1').
    assert_eq!(tdocs(&table), vec!["S3-2", "S3-1"]);
}

#[test]
fn sort_uses_case_insensitive_headers_and_skips_unavailable_columns() {
    let rows = vec![
        tdoc("S3-2", "1", "z", "B", "Nokia"),
        tdoc("S3-1", "1", "a", "C", "Nokia"),
        tdoc("S3-3", "2", "a", "A", "Nokia"),
    ];

    // Lowercase headers still drive the default sort.
    let lower_headers = headers(&["TDoc", "Title", "Source", "agenda item", "spec"]);
    let table = build(
        &rows,
        Some(&lower_headers),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    assert_eq!(tdocs(&table), vec!["S3-1", "S3-2", "S3-3"]);
    // Table columns still use exact legacy header names.
    assert_eq!(
        table.columns,
        vec!["TDoc".to_owned(), "Title".to_owned(), "Source".to_owned()]
    );

    // Missing Spec column: sort falls back to Agenda item then TDoc.
    let no_spec = headers(&["TDoc", "Title", "Source", "Agenda item"]);
    let table = build(
        &rows,
        Some(&no_spec),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    assert_eq!(tdocs(&table), vec!["S3-1", "S3-2", "S3-3"]);

    // No available sort columns: preserve input order.
    let no_sort_cols = headers(&["Source", "Title"]);
    let table = build(
        &rows,
        Some(&no_sort_cols),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    assert_eq!(tdocs(&table), vec!["S3-2", "S3-1", "S3-3"]);
}

#[test]
fn custom_sort_supports_direction_and_keeps_missing_last() {
    let h = full_headers();
    let rows = vec![
        tdoc("S3-4", "1", "a", "A", "Nokia"),
        tdoc("S3-2", "1", "z", "Z", "Nokia"),
        tdoc("S3-1", "1", "", "Blank", "Nokia"),
        tdoc("S3-3", "1", "a", "B", "Nokia"),
    ];
    let options = options_for("TSGS3_125_Dallas", TableSelection::All)
        .with_sort(vec![SortColumn::desc("Spec"), SortColumn::asc("TDoc")]);
    let table = build(&rows, Some(&h), &options).unwrap();
    // Descending Spec: z, a, a; TDoc ties ascending; blank Spec stays last.
    assert_eq!(tdocs(&table), vec!["S3-2", "S3-3", "S3-4", "S3-1"]);

    let options = options_for("TSGS3_125_Dallas", TableSelection::All)
        .with_sort(vec![SortColumn::desc("Spec")]);
    let table = build(&rows, Some(&h), &options).unwrap();
    // Stable tie keeps original order for equal Spec values.
    assert_eq!(
        table
            .rows
            .iter()
            .map(|row| row.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Z", "A", "B", "Blank"]
    );

    let options = options_for("TSGS3_125_Dallas", TableSelection::All).with_sort(Vec::new());
    let table = build(&rows, Some(&h), &options).unwrap();
    assert_eq!(tdocs(&table), vec!["S3-4", "S3-2", "S3-1", "S3-3"]);

    let options = options_for("TSGS3_125_Dallas", TableSelection::All)
        .with_sort(vec![SortColumn::asc("No Such Column")]);
    let err = build(&rows, Some(&h), &options).unwrap_err();
    assert!(matches!(
        err,
        TableError::UnknownSortColumn(ref column) if column == "No Such Column"
    ));
}

#[test]
fn grouping_is_additive_ordered_and_default_none_stays_flat() {
    let h = headers(&["TDoc", "Title", "Source"]);
    let rows = vec![
        tdoc("S3-1", "1", "33.501", "A", "Nokia"),
        tdoc("S3-2", "2", "33.501", "B", ""),
        tdoc("S3-3", "3", "33.501", "C", "bsi"),
    ];

    let flat = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    assert!(flat.group_by.is_none());
    assert!(flat.groups.is_empty());
    assert!(!flat.render_markdown().contains("\n## "));

    let grouped = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All).with_group_by("source"),
    )
    .unwrap();
    assert_eq!(grouped.group_by.as_deref(), Some("Source"));
    assert_eq!(
        grouped
            .groups
            .iter()
            .map(|group| group.value.as_str())
            .collect::<Vec<_>>(),
        vec!["Nokia", "bsi", ""]
    );
    assert_eq!(
        grouped
            .groups
            .iter()
            .map(|group| group.rows.len())
            .collect::<Vec<_>>(),
        vec![1, 1, 1]
    );

    let expected = "\
# All Contributions - TSGS3_125_Dallas

Generated on: 2026-12-22 23:45:09
Data source: 3GPP FTP Server (ftp.3gpp.org)
Filter: None

Total contributions: 3

## Source: Nokia

| TDoc | Title | Source | Comment | Status |
|------|------|------|------|------|
| [S3-1](https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-1.zip) | A | Nokia |  |  |

## Source: bsi

| TDoc | Title | Source | Comment | Status |
|------|------|------|------|------|
| [S3-3](https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-3.zip) | C | bsi |  |  |

## Source: (blank)

| TDoc | Title | Source | Comment | Status |
|------|------|------|------|------|
| [S3-2](https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-2.zip) | B |  |  |  |
";
    assert_eq!(grouped.render_markdown(), expected);

    let err = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All).with_group_by("Bogus"),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::InvalidGroupColumn(_)));

    let no_release = headers(&["TDoc", "Title", "Source"]);
    let err = build(
        &rows,
        Some(&no_release),
        &options_for("TSGS3_125_Dallas", TableSelection::All).with_group_by("Release"),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::InvalidGroupColumn(_)));
}

#[test]
fn golden_markdown_matches_legacy_header_escaping_links_and_blanks() {
    let h = full_headers();
    let rows = vec![
        Sa3Tdoc {
            tdoc: "S3-250001".to_owned(),
            agenda_item: "6.1".to_owned(),
            spec: "33.501".to_owned(),
            title: "Pipe | title".to_owned(),
            source: "Nokia, Ericsson".to_owned(),
            doc_type: "CR".to_owned(),
            agenda_description: "Line one\nLine two".to_owned(),
            release: "Rel-19".to_owned(),
            current_version: "1.0".to_owned(),
            related_wis: "SCAS_5G".to_owned(),
            tdoc_status: "Agreed".to_owned(),
            comment: "ignored comment".to_owned(),
            status: "ignored status".to_owned(),
        },
        Sa3Tdoc {
            tdoc: "S3-250002".to_owned(),
            agenda_item: "5.2".to_owned(),
            spec: String::new(),
            title: String::new(),
            source: "BSI".to_owned(),
            doc_type: String::new(),
            agenda_description: String::new(),
            release: "Rel-18".to_owned(),
            current_version: String::new(),
            related_wis: String::new(),
            tdoc_status: "Noted".to_owned(),
            comment: String::new(),
            status: String::new(),
        },
    ];

    let options = TableOptions::default()
        .with_meeting("TSGS3_125_Dallas")
        .with_selection(TableSelection::All)
        .with_context(TableContext::Filtered)
        .with_filter_params("title=SCAS & source=\"Nokia | Ericsson\"")
        .with_meeting_https_path("https://docs.example.test/custom/TSGS3_125_Dallas/Docs/");
    let mut options = options;
    options.ftp_server = "ftp.example.org".to_owned();

    let table = build(&rows, Some(&h), &options).unwrap();
    let expected = "\
# Filtered Contributions - TSGS3_125_Dallas

Generated on: 2026-12-22 23:45:09
Data source: 3GPP FTP Server (ftp.example.org)
Filter: title=SCAS & source=\"Nokia | Ericsson\"

Total contributions: 2

| TDoc | Agenda item | Spec | Title | Source | Type | Agenda item description | Release | Current Version | Related WIs | TDoc Status | Comment | Status |
|------|------|------|------|------|------|------|------|------|------|------|------|------|
| [S3-250002](https://docs.example.test/custom/TSGS3_125_Dallas/Docs/S3-250002.zip) | 5.2 |  |  | BSI |  |  | Rel-18 |  |  | Noted |  |  |
| [S3-250001](https://docs.example.test/custom/TSGS3_125_Dallas/Docs/S3-250001.zip) | 6.1 | 33.501 | Pipe \\| title | Nokia, Ericsson | CR | Line one
Line two | Rel-19 | 1.0 | SCAS_5G | Agreed |  |  |
";
    assert_eq!(table.render_markdown(), expected);
    assert_eq!(
        render_contribution_markdown(&rows, Some(&h), &options, timestamp()).unwrap(),
        expected
    );

    // Comment/Status header columns are always exactly the appended pair.
    assert_eq!(table.columns.len(), 11);
    assert_eq!(APPENDED_COLUMNS, &["Comment", "Status"]);
}

#[test]
fn golden_markdown_with_column_subset_none_filter_and_custom_title() {
    let h = headers(&["TDoc", "Title", "Source"]);
    let rows = vec![tdoc("S3-1", "1", "33.501", "T", "BSI")];
    let options = TableOptions::default()
        .with_meeting("TSGS3_124_Wuhan")
        .with_selection(TableSelection::All)
        .with_title("Custom");
    let table = build(&rows, Some(&h), &options).unwrap();

    let expected = "\
# Custom - TSGS3_124_Wuhan

Generated on: 2026-12-22 23:45:09
Data source: 3GPP FTP Server (ftp.3gpp.org)
Filter: None

Total contributions: 1

| TDoc | Title | Source | Comment | Status |
|------|------|------|------|------|
| [S3-1](https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_124_Wuhan/Docs/S3-1.zip) | T | BSI |  |  |
";
    assert_eq!(table.render_markdown(), expected);
    assert_eq!(table.title, "Custom");
    assert_eq!(format_table_timestamp(timestamp()), "2026-12-22 23:45:09");
    assert_eq!(
        format_table_filename_timestamp(timestamp()),
        "20261222_234509"
    );
}

#[test]
fn meeting_https_path_comes_from_settings_override_or_base_path() {
    let h = full_headers();
    let rows = vec![tdoc("S3-1", "1", "33.501", "T", "Acme")];

    let derived = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();
    assert_eq!(
        derived.meeting_https_path,
        "https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );

    let settings = Sa3Settings {
        paths: Sa3Paths {
            state_dir: PathBuf::from("/tmp/sa3-state"),
            workbooks_dir: PathBuf::from("/tmp/sa3-state/workbooks"),
            downloads_dir: PathBuf::from("/tmp/sa3-state/downloads"),
            control_db_path: PathBuf::from("/tmp/sa3-state/operations.db"),
            lock_dir: PathBuf::from("/tmp/sa3-state/locks"),
        },
        ftp_server: "ftp.example.org".to_owned(),
        ftp_port: 21,
        base_path: "/tsg_sa/WG3_Security".to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: "Acme".to_owned(),
        timeout_secs: 30,
    };
    let mut options = TableOptions::from_settings(&settings)
        .with_meeting("TSGS3_125_Dallas")
        .with_selection(TableSelection::Company("acme".to_owned()));
    assert_eq!(options.my_company, "Acme");
    assert_eq!(options.ftp_server, "ftp.example.org");
    assert_eq!(options.base_path, "/tsg_sa/WG3_Security");
    let table = build(&rows, Some(&h), &options).unwrap();
    assert_eq!(table.ftp_server, "ftp.example.org");
    assert_eq!(
        table.meeting_https_path,
        "https://ftp.example.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );

    options.base_path = "/custom///".to_owned();
    let table = build(&rows, Some(&h), &options).unwrap();
    assert_eq!(
        table.meeting_https_path,
        "https://ftp.example.org/custom/TSGS3_125_Dallas/Docs"
    );

    options.base_path = "/".to_owned();
    let table = build(&rows, Some(&h), &options).unwrap();
    assert_eq!(
        table.meeting_https_path,
        "https://ftp.example.org/TSGS3_125_Dallas/Docs"
    );

    // Explicit path wins and trailing slashes are normalized.
    let table = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All)
            .with_meeting_https_path("https://mirror.example/Docs///"),
    )
    .unwrap();
    assert_eq!(table.meeting_https_path, "https://mirror.example/Docs");

    let err = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All).with_meeting_https_path("///"),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::InvalidOptions(_)));
}

#[test]
fn build_from_meeting_index_uses_headers_rows_and_meeting_metadata() {
    let index = MeetingIndex::new(
        headers(&["TDoc", "Title", "Source"]),
        vec![
            tdoc("S3-2", "2", "33.501", "B", "BSI"),
            tdoc("S3-1", "1", "33.501", "A", "BSI"),
        ],
    )
    .with_meeting("TSGS3_125_Dallas");
    let table =
        build_contribution_table_from_index(&index, &TableOptions::default(), timestamp()).unwrap();
    assert_eq!(table.meeting, "TSGS3_125_Dallas");
    assert_eq!(tdocs(&table), vec!["S3-1", "S3-2"]);
    assert_eq!(table.columns, vec!["TDoc", "Title", "Source"]);

    let index_without_meeting = MeetingIndex::new(
        table_headers(),
        vec![tdoc("S3-1", "1", "33.501", "A", "BSI")],
    );
    let err = build_contribution_table_from_index(
        &index_without_meeting,
        &TableOptions::default(),
        timestamp(),
    )
    .unwrap_err();
    assert!(matches!(err, TableError::MissingMeeting));

    let bad_index = MeetingIndex::new(
        headers(&["TDoc", "Title"]),
        vec![tdoc("S3-1", "1", "", "A", "BSI")],
    )
    .with_meeting("TSGS3_125_Dallas");
    let err =
        build_contribution_table_from_index(&bad_index, &TableOptions::default(), timestamp())
            .unwrap_err();
    assert!(matches!(err, TableError::MissingSourceColumn));
}

#[test]
fn default_filename_and_save_are_atomic_and_contained() {
    let h = headers(&["TDoc", "Title", "Source"]);
    let rows = vec![tdoc("S3-1", "1", "33.501", "T", "BSI")];
    let table = build(
        &rows,
        Some(&h),
        &options_for("TSGS3_125_Dallas", TableSelection::All),
    )
    .unwrap();

    assert_eq!(
        default_table_filename("TSGS3_125_Dallas", timestamp()).unwrap(),
        "TSGS3_125_Dallas_table_20261222_234509.md"
    );
    assert_eq!(
        table.default_filename().unwrap(),
        "TSGS3_125_Dallas_table_20261222_234509.md"
    );
    assert_eq!(
        default_table_filename("..", timestamp())
            .unwrap_err()
            .to_string(),
        "invalid SA3 meeting identifier \"..\""
    );

    let dir = tempdir().unwrap();
    let nested = dir.path().join("nested").join("tables");
    let path = save_contribution_table(&table, &nested).unwrap();
    assert_eq!(
        path,
        nested.join("TSGS3_125_Dallas_table_20261222_234509.md")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), table.render_markdown());
    let entries: Vec<_> = fs::read_dir(&nested)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0], "TSGS3_125_Dallas_table_20261222_234509.md");

    // Explicit relative filenames work (including nested parents), and
    // overwriting replaces the destination without temp leftovers.
    let custom = table.save_as(dir.path(), "exports/custom.md").unwrap();
    assert_eq!(custom, dir.path().join("exports").join("custom.md"));
    assert_eq!(
        fs::read_to_string(&custom).unwrap(),
        table.render_markdown()
    );
    let overwritten = save_markdown_table(
        dir.path(),
        "replacement\n",
        "TSGS3_125_Dallas",
        Some("exports/custom.md"),
        timestamp(),
    )
    .unwrap();
    assert_eq!(overwritten, custom);
    assert_eq!(fs::read_to_string(&custom).unwrap(), "replacement\n");
    let entries: Vec<_> = fs::read_dir(dir.path().join("exports"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0], "custom.md");

    // Existing directory destination yields a typed Fs error, no temp files.
    let blocked_dir = dir.path().join("blocked");
    fs::create_dir_all(blocked_dir.join("taken.md")).unwrap();
    let err = save_markdown_table(
        &blocked_dir,
        "data",
        "TSGS3_125_Dallas",
        Some("taken.md"),
        timestamp(),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        TableError::Fs(FsError::DestinationIsDirectory { .. })
    ));
    let blocked_entries: Vec<_> = fs::read_dir(&blocked_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(blocked_entries, vec!["taken.md"]);
}

#[test]
fn save_rejects_traversal_absolute_and_unsafe_names() {
    let dir = tempdir().unwrap();
    let ts = timestamp();

    for bad_meeting in [
        "",
        "..",
        "../evil",
        "/absolute",
        "a/b",
        "a\\b",
        "space name",
    ] {
        let err = default_table_filename(bad_meeting, ts).unwrap_err();
        assert!(
            matches!(err, TableError::InvalidMeeting(_)),
            "{bad_meeting:?}"
        );
        let err = save_markdown_table(dir.path(), "x", bad_meeting, None, ts).unwrap_err();
        assert!(
            matches!(err, TableError::InvalidMeeting(_)),
            "{bad_meeting:?}"
        );
    }

    // Even with an explicit filename the meeting is validated.
    let err = save_markdown_table(dir.path(), "x", "../evil", Some("safe.md"), ts).unwrap_err();
    assert!(matches!(err, TableError::InvalidMeeting(_)));
    assert!(!dir.path().join("safe.md").exists());

    for bad_name in [
        "",
        ".",
        "..",
        "../escape.md",
        "sub/../../escape.md",
        "/tmp/escape.md",
        "sub/",
        "./file.md",
    ] {
        let err = save_markdown_table(dir.path(), "x", "TSGS3_125_Dallas", Some(bad_name), ts)
            .unwrap_err();
        assert!(
            matches!(err, TableError::InvalidPath(_) | TableError::Path(_)),
            "{bad_name:?}"
        );
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    assert!(!dir.path().parent().unwrap().join("escape.md").exists());
}

#[test]
fn table_and_options_round_trip_through_json() {
    let h = full_headers();
    let rows = sample_rows();
    let options = options_for(
        "TSGS3_125_Dallas",
        TableSelection::Company("Nokia".to_owned()),
    )
    .with_context(TableContext::Filtered)
    .with_filter_params("source=nokia")
    .with_group_by("spec")
    .with_sort(vec![SortColumn::desc("Spec"), SortColumn::asc("TDoc")]);

    let options_json = serde_json::to_value(&options).unwrap();
    assert_eq!(
        options_json["selection"],
        serde_json::json!({"company": "Nokia"})
    );
    assert_eq!(options_json["context"], serde_json::json!("filtered"));
    let decoded: TableOptions = serde_json::from_value(options_json).unwrap();
    assert_eq!(decoded, options);

    let table = build(&rows, Some(&h), &options).unwrap();
    let value = serde_json::to_value(&table).unwrap();
    assert_eq!(value["title"], "Nokia Contributions");
    assert_eq!(value["meeting"], "TSGS3_125_Dallas");
    assert_eq!(value["total_contributions"], 2);
    assert_eq!(value["generated_at"], "2026-12-22T23:45:09+02:00");
    assert_eq!(value["rows"][0]["TDoc"], "S3-250001");
    assert_eq!(value["groups"][0].as_object().unwrap().len(), 2);
    let decoded: ContributionTable = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, table);
    assert_eq!(decoded.render_markdown(), table.render_markdown());

    // Selection/context serde vocabulary.
    assert_eq!(
        serde_json::to_value(TableSelection::All).unwrap(),
        serde_json::json!("all")
    );
    assert_eq!(
        serde_json::to_value(TableSelection::Own).unwrap(),
        serde_json::json!("own")
    );
    assert_eq!(
        serde_json::to_value(TableContext::AllDocuments).unwrap(),
        serde_json::json!("all_documents")
    );
    let roundtrip: TableSelection =
        serde_json::from_value(serde_json::json!({"company": "Nokia"})).unwrap();
    assert_eq!(roundtrip, TableSelection::Company("Nokia".to_owned()));

    // Options with missing fields deserialize with legacy defaults.
    let partial: TableOptions = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(partial, TableOptions::default());
    assert_eq!(partial.selection, TableSelection::All);
    assert_eq!(partial.my_company, "BSI");
    assert_eq!(partial.ftp_server, "ftp.3gpp.org");
    assert_eq!(partial.sort.len(), 3);
    assert_eq!(partial.sort[0].column, "Agenda item");
    assert!(!partial.sort[0].descending);

    // A table JSON value remains an object with stable expected fields.
    let map = match serde_json::to_value(&table).unwrap() {
        Value::Object(map) => map,
        other => panic!("expected object, got {other}"),
    };
    for key in [
        "title",
        "meeting",
        "generated_at",
        "filter_params",
        "ftp_server",
        "meeting_https_path",
        "total_contributions",
        "columns",
        "rows",
        "group_by",
        "groups",
    ] {
        assert!(map.contains_key(key), "missing key {key}");
    }
}
