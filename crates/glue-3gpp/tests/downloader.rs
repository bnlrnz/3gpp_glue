use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use glue_3gpp::downloader::{
    archive_document_dir, archive_series_dir, collect_selection, discover_pdf_source,
    discover_pdf_source_with, is_pdf_snapshot_dir, output_exists, parse_document_list,
    parse_documents_arg, parse_major_versions, parse_series_arg, select_downloads, select_versions,
    version_of, DocumentListError, DocumentRequest, PdfSource, SeriesSelection, ARCHIVE_ROOT,
    PDF_ROOT,
};
use glue_3gpp::{
    parse_release_dir_letter, DownloadOptions, DownloadOutcome, RemoteEntry, RemoteMetadata,
    RemoteTransport, TransportError,
};
use tempfile::tempdir;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn document_texts(documents: &[DocumentRequest]) -> Vec<&str> {
    documents.iter().map(DocumentRequest::as_str).collect()
}

fn lister(
    dirs: &HashMap<String, Vec<String>>,
) -> impl FnMut(&str) -> Result<Vec<String>, TransportError> + '_ {
    move |directory| {
        dirs.get(directory)
            .cloned()
            .ok_or_else(|| TransportError::PermanentStatus {
                protocol: "ftp",
                status: Some(550),
                message: format!("missing directory {directory}"),
            })
    }
}

fn dir_map(entries: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
    entries
        .iter()
        .map(|(directory, names)| ((*directory).to_string(), strings(names)))
        .collect()
}

#[test]
fn document_list_parses_comments_blanks_dedupe_and_multipart() {
    let text = "\
# full-line comment
   # indented comment

33.117
33.501  # trailing comment
33.117
38.101-2
33.129-1   # multipart document
";
    let documents = parse_document_list(text).unwrap();
    assert_eq!(
        document_texts(&documents),
        ["33.117", "33.501", "38.101-2", "33.129-1"]
    );
    assert_eq!(documents[0].series(), "33");
    assert_eq!(documents[0].document(), "117");
    assert_eq!(documents[2].series(), "38");
    assert_eq!(documents[2].document(), "101-2");
    assert_eq!(documents[3].to_string(), "33.129-1");
    assert_eq!(documents[3].spec().as_canonical(), "33.129-1");

    assert!(parse_document_list("").unwrap().is_empty());
    assert!(parse_document_list("  \n# only comments\n\n")
        .unwrap()
        .is_empty());
}

#[test]
fn document_list_reports_legacy_line_numbered_errors() {
    let cases = [
        (
            "33.117\nnot-a-document\n",
            2,
            "line 2: invalid document 'not-a-document', expected <series>.<number>, e.g. 33.117",
        ),
        (
            "\n# comment\n33.\n",
            3,
            "line 3: invalid document '33.', expected <series>.<number>, e.g. 33.117",
        ),
        (
            ".117\n",
            1,
            "line 1: invalid document '.117', expected <series>.<number>, e.g. 33.117",
        ),
        (
            "33\n",
            1,
            "line 1: invalid document '33', expected <series>.<number>, e.g. 33.117",
        ),
        (
            "x.117\n",
            1,
            "line 1: invalid series in 'x.117', expected a number, e.g. 33.117",
        ),
        (
            "x.\n",
            1,
            "line 1: invalid document 'x.', expected <series>.<number>, e.g. 33.117",
        ),
    ];
    for (text, expected_line, expected_message) in cases {
        let error = parse_document_list(text).unwrap_err();
        assert_eq!(error.to_string(), expected_message, "{text:?}");
        assert_eq!(error.line(), Some(expected_line), "{text:?}");
        assert!(matches!(
            error,
            DocumentListError::Line { line, .. } if line == expected_line
        ));
    }
}

#[test]
fn document_and_series_arguments_match_legacy_parsing() {
    let documents = parse_documents_arg("33.117, 33.501,33.117, 38.101-2").unwrap();
    assert_eq!(document_texts(&documents), ["33.117", "33.501", "38.101-2"]);

    for (value, expected) in [
        ("", "empty document in --document"),
        ("33.117,", "empty document in --document"),
        ("33.117,,33.501", "empty document in --document"),
        (
            "33",
            "invalid document '33', expected <series>.<number>, e.g. 33.117",
        ),
        (
            "x.117",
            "invalid series in 'x.117', expected a number, e.g. 33.117",
        ),
    ] {
        let error = parse_documents_arg(value).unwrap_err();
        assert_eq!(error.to_string(), expected, "{value:?}");
        assert_eq!(error.line(), None);
    }

    assert_eq!(
        parse_series_arg("33, 38,33").unwrap(),
        strings(&["33", "38"])
    );
    for (value, expected) in [
        ("", "empty series in --series"),
        ("33,", "empty series in --series"),
        ("33,x", "invalid series 'x', expected a number, e.g. 33"),
        ("33, x", "invalid series ' x', expected a number, e.g. 33"),
    ] {
        let error = parse_series_arg(value).unwrap_err();
        assert_eq!(error.to_string(), expected, "{value:?}");
    }
}

#[test]
fn major_version_argument_matches_legacy_parsing() {
    assert_eq!(parse_major_versions("").unwrap(), Vec::<String>::new());
    assert_eq!(parse_major_versions("g,H,g").unwrap(), strings(&["g", "h"]));
    for (value, expected) in [
        ("g,,h", "empty major version in --major-version"),
        (
            "gh",
            "invalid major version 'gh', expected a single character, e.g. g,h",
        ),
    ] {
        assert_eq!(
            parse_major_versions(value).unwrap_err().to_string(),
            expected,
            "{value:?}"
        );
    }
}

#[test]
fn series_selection_combines_documents_series_and_list_semantics() {
    let selection = collect_selection(Some("33.117, 38.101-2"), Some("33, 38"), None).unwrap();
    // An explicit document list restricts that series even when -s names it.
    assert_eq!(selection.get("33").unwrap(), ["117"]);
    assert_eq!(selection.get("38").unwrap(), ["101-2"]);

    let series_all = collect_selection(None, Some("33, 38"), None).unwrap();
    assert!(series_all.get("33").unwrap().is_empty());
    assert!(series_all.get("38").unwrap().is_empty());
    assert_eq!(series_all.len(), 2);

    // Legacy collect order processes the list after --series: adding a listed
    // document to an "all" series restricts it to that document.
    let list_over_series =
        collect_selection(None, Some("33,38"), Some("33.501\n# ignored\n")).unwrap();
    assert_eq!(list_over_series.get("33").unwrap(), ["501"]);
    assert!(list_over_series.get("38").unwrap().is_empty());

    let mut built = SeriesSelection::new();
    built.add_document("33.117".parse::<DocumentRequest>().unwrap());
    built.add_document("33.117".parse::<DocumentRequest>().unwrap());
    built.add_document("33.501".parse::<DocumentRequest>().unwrap());
    built.add_series("38");
    assert_eq!(built.get("33").unwrap(), ["117", "501"]);
    assert!(built.get("38").unwrap().is_empty());
    assert!(!built.is_empty());

    assert_eq!(
        collect_selection(None, None, None).unwrap_err().to_string(),
        "no documents selected"
    );
    assert_eq!(
        collect_selection(None, None, Some("33.117\nbad\n"))
            .unwrap_err()
            .to_string(),
        "line 2: invalid document 'bad', expected <series>.<number>, e.g. 33.117"
    );
}

#[test]
fn version_of_handles_multi_part_documents() {
    let cases = [
        ("33117-k20.zip", Some("k20")),
        ("33129-1-010.zip", Some("010")),
        ("23502-k40.pdf", Some("k40")),
        ("23700-39-k10.pdf", Some("k10")),
        ("33117-K20.ZIP", Some("K20")),
        ("README", None),
        ("-k20.zip", None),
        ("33117-.zip", None),
        ("33117", None),
    ];
    for (filename, expected) in cases {
        assert_eq!(version_of(filename), expected, "{filename}");
    }
}

#[test]
fn select_versions_legacy_cases() {
    let all_versions = strings(&[
        "33117-h10.zip",
        "33117-g00.zip",
        "33117-h00.zip",
        "README.txt",
    ]);
    assert_eq!(
        select_versions(&all_versions, &[], false, Some(".zip")),
        strings(&["33117-g00.zip", "33117-h00.zip", "33117-h10.zip"])
    );

    let latest_input = strings(&["33117-g00.zip", "33117-h10.zip", "33117-k20.zip"]);
    assert_eq!(
        select_versions(&latest_input, &[], true, Some(".zip")),
        strings(&["33117-k20.zip"])
    );
    assert_eq!(
        select_versions(&[], &[], true, Some(".zip")),
        Vec::<String>::new()
    );

    let majors = strings(&["g", "h"]);
    let major_input = strings(&[
        "33117-g00.zip",
        "33117-g10.zip",
        "33117-h00.zip",
        "33117-k20.zip",
    ]);
    assert_eq!(
        select_versions(&major_input, &majors, true, Some(".zip")),
        strings(&["33117-g10.zip", "33117-h00.zip"])
    );
    assert_eq!(
        select_versions(&major_input, &strings(&["g"]), false, Some(".zip")),
        strings(&["33117-g00.zip", "33117-g10.zip"])
    );
    assert_eq!(
        select_versions(&major_input, &strings(&["h", "g"]), true, Some(".zip")),
        strings(&["33117-h00.zip", "33117-g10.zip"])
    );
    assert_eq!(
        select_versions(
            &major_input,
            &strings(&["h", "z", "g"]),
            false,
            Some(".zip")
        ),
        strings(&["33117-h00.zip", "33117-g00.zip", "33117-g10.zip"])
    );

    let multipart = strings(&[
        "33129-1-000.zip",
        "33129-1-010.zip",
        "33129-1-j00.zip",
        "33129-1-k10.zip",
    ]);
    assert_eq!(
        select_versions(&multipart, &strings(&["0"]), false, Some(".zip")),
        strings(&["33129-1-000.zip", "33129-1-010.zip"])
    );
    assert_eq!(
        select_versions(&multipart, &strings(&["0"]), true, Some(".zip")),
        strings(&["33129-1-010.zip"])
    );

    let mixed = strings(&["b.PDF", "a.zip", "c.ZIP", "README"]);
    assert_eq!(
        select_versions(&mixed, &[], false, None),
        strings(&["README", "a.zip", "b.PDF", "c.ZIP"])
    );
    assert_eq!(
        select_versions(&mixed, &[], false, Some(".pdf")),
        strings(&["b.PDF"])
    );
    assert_eq!(
        select_versions(&mixed, &[], false, Some(".zip")),
        strings(&["a.zip", "c.ZIP"])
    );
}

#[test]
fn select_downloads_legacy_cases() {
    // Same version available as PDF: PDF replaces the archive in the merge.
    assert_eq!(
        select_downloads(
            &strings(&["23502-k30.zip", "23502-k40.zip"]),
            &strings(&["23502-k30.pdf"]),
            &[],
            true,
            false,
        ),
        strings(&["23502-k40.zip"])
    );
    assert_eq!(
        select_downloads(
            &strings(&["23502-k30.zip"]),
            &strings(&["23502-k30.pdf"]),
            &[],
            true,
            false,
        ),
        strings(&["23502-k30.pdf"])
    );

    // Newer archive is preserved over an older PDF by default.
    assert_eq!(
        select_downloads(
            &strings(&["23502-k30.zip", "23502-k40.zip"]),
            &strings(&["23502-k30.pdf"]),
            &[],
            true,
            false,
        ),
        strings(&["23502-k40.zip"])
    );

    // prefer_pdf accepts an older PDF snapshot when it matches filters.
    assert_eq!(
        select_downloads(
            &strings(&["23502-k30.zip", "23502-k40.zip"]),
            &strings(&["23502-k30.pdf"]),
            &[],
            true,
            true,
        ),
        strings(&["23502-k30.pdf"])
    );

    // prefer_pdf falls back to the merged set when no PDF matches filters.
    assert_eq!(
        select_downloads(
            &strings(&["23502-j90.zip", "23502-k40.zip"]),
            &strings(&["23502-k30.pdf"]),
            &strings(&["j"]),
            true,
            true,
        ),
        strings(&["23502-j90.zip"])
    );

    // Multipart basenames share slots by exact stem (last four chars only).
    assert_eq!(
        select_downloads(
            &strings(&["33129-1-000.zip", "33129-1-010.zip"]),
            &strings(&["33129-1-010.pdf"]),
            &[],
            true,
            false,
        ),
        strings(&["33129-1-010.pdf"])
    );
    assert_eq!(
        select_downloads(
            &strings(&["33129-1-000.zip", "33129-1-010.zip"]),
            &strings(&["33129-1-000.pdf", "33129-1-010.pdf"]),
            &[],
            false,
            false,
        ),
        strings(&["33129-1-000.pdf", "33129-1-010.pdf"])
    );
}

#[test]
fn release_letter_maps_pdf_release_dirs() {
    for (directory, expected) in [
        ("Rel-14", Some('e')),
        ("Rel-20", Some('k')),
        ("Rel-21", Some('l')),
        ("Rel-10", Some('a')),
        ("Rel-35", Some('z')),
        ("Rel-9", None),
        ("Rel-36", None),
        ("other", None),
        ("rel-20", None),
    ] {
        assert_eq!(parse_release_dir_letter(directory), expected, "{directory}");
    }
}

#[test]
fn output_exists_matches_legacy_artifact_rules() {
    let base = "33117-k20";
    let cases: &[(&[&str], bool, bool, bool)] = &[
        (&[], false, false, false),
        (&[], true, false, false),
        (&[], false, true, false),
        (&[], true, true, false),
        (&["33117-k20.zip"], false, false, true),
        (&["33117-k20.zip"], true, false, false),
        (&["33117-k20.zip"], false, true, false),
        (&["33117-k20.zip"], true, true, false),
        (&["33117-k20.doc"], true, false, true),
        (&["33117-k20.doc"], false, false, false),
        (&["33117-k20.doc"], false, true, false),
        (&["33117-k20.docx"], true, false, true),
        (&["33117-k20.docx"], false, false, false),
        (&["33117-k20.pdf"], false, true, true),
        (&["33117-k20.pdf"], true, true, true),
        (&["33117-k20.pdf"], true, false, false),
        (&["33117-k20.pdf"], false, false, false),
        (&["33117-k20.pdf", "33117-k20.zip"], true, true, true),
        (&["33117-k20.pdf", "33117-k20.docx"], true, true, true),
        (&["33117-k20.document"], true, false, false),
        (&["33117-k20.doc.pdf"], true, false, false),
        (&["33117-k20.docx.bak"], true, false, false),
        (&["33117-k20.DOCX"], true, false, false),
        (&["33117-k200.docx"], true, false, false),
        (&["other.docx", "33117-k20-annex.docx"], true, false, false),
        (&["other.docx", "33117-k20.docx"], true, false, true),
    ];
    for (files, extract, pdf, expected) in cases {
        let temp = tempdir().unwrap();
        for name in *files {
            fs::write(temp.path().join(name), b"content").unwrap();
        }
        assert_eq!(
            output_exists(base, temp.path(), *extract, *pdf),
            *expected,
            "files={files:?} extract={extract} pdf={pdf}"
        );
    }

    let temp = tempdir().unwrap();
    assert!(!output_exists(
        base,
        &temp.path().join("missing"),
        false,
        false
    ));
    assert!(!output_exists(
        base,
        &temp.path().join("missing"),
        true,
        false
    ));
    assert!(!output_exists(
        base,
        &temp.path().join("missing"),
        false,
        true
    ));

    // The legacy glob matches directories with a document suffix too.
    let temp = tempdir().unwrap();
    fs::create_dir(temp.path().join("33117-k20.docx")).unwrap();
    assert!(output_exists(base, temp.path(), true, false));
}

#[test]
fn pdf_constants_and_snapshot_names() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PdfSource>();
    assert_eq!(PDF_ROOT, "/Specs/PDF");
    assert_eq!(ARCHIVE_ROOT, "/Specs/archive");
    assert_eq!(archive_series_dir("33"), "/Specs/archive/33_series");
    assert_eq!(
        archive_document_dir("33", "33", "129-1"),
        "/Specs/archive/33_series/33.129-1"
    );
    for (entry, expected) in [
        ("2026-09", true),
        ("2026-12", true),
        ("0000-00", true),
        ("2026-9", false),
        ("26-09", false),
        ("2026-09a", false),
        ("a2026-09", false),
        ("Rel-20", false),
        ("", false),
    ] {
        assert_eq!(is_pdf_snapshot_dir(entry), expected, "{entry:?}");
    }
}

#[test]
fn pdf_source_lists_pdfs_across_release_dirs() {
    let dirs = dir_map(&[
        (
            "/Specs/PDF/2026-09/Rel-19/23_series",
            &["23502-j90.pdf", "23501-j80.pdf"],
        ),
        ("/Specs/PDF/2026-09/Rel-20/23_series", &["23502-k30.pdf"]),
    ]);
    let source = PdfSource::new("/Specs/PDF/2026-09", strings(&["Rel-19", "Rel-20"]));
    assert_eq!(source.snapshot_path(), "/Specs/PDF/2026-09");
    assert_eq!(source.snapshot_name(), "2026-09");
    assert_eq!(source.release_dirs(), ["Rel-19", "Rel-20"]);
    assert_eq!(
        source.series_dirs("23"),
        strings(&[
            "/Specs/PDF/2026-09/Rel-19/23_series",
            "/Specs/PDF/2026-09/Rel-20/23_series"
        ])
    );
    assert_eq!(
        source
            .for_document_with(lister(&dirs), "23", "23", "502")
            .unwrap(),
        BTreeMap::from([
            (
                "23502-j90.pdf".to_string(),
                "/Specs/PDF/2026-09/Rel-19/23_series/23502-j90.pdf".to_string(),
            ),
            (
                "23502-k30.pdf".to_string(),
                "/Specs/PDF/2026-09/Rel-20/23_series/23502-k30.pdf".to_string(),
            ),
        ])
    );
}

#[test]
fn pdf_source_handles_multipart_prefix_case_and_missing_release_dirs() {
    let dirs = dir_map(&[(
        "/Specs/PDF/2026-09/Rel-20/33_series",
        &[
            "33129-1-000.pdf",
            "33129-1-010.PDF",
            "33129-2-000.pdf",
            "33101-2-000.pdf",
            "33129-1-010.pdf.tmp",
            "notes.txt",
        ],
    )]);
    let source = PdfSource::new("/Specs/PDF/2026-09", strings(&["Rel-19", "Rel-20"]));
    assert_eq!(
        source
            .for_document_with(lister(&dirs), "33", "33", "129-1")
            .unwrap(),
        BTreeMap::from([
            (
                "33129-1-000.pdf".to_string(),
                "/Specs/PDF/2026-09/Rel-20/33_series/33129-1-000.pdf".to_string(),
            ),
            (
                "33129-1-010.PDF".to_string(),
                "/Specs/PDF/2026-09/Rel-20/33_series/33129-1-010.PDF".to_string(),
            ),
        ])
    );
    assert_eq!(
        source
            .for_document_with(lister(&dirs), "33", "33", "101-2")
            .unwrap(),
        BTreeMap::from([(
            "33101-2-000.pdf".to_string(),
            "/Specs/PDF/2026-09/Rel-20/33_series/33101-2-000.pdf".to_string(),
        )])
    );
}

#[test]
fn pdf_source_skips_missing_release_dirs_propagates_transient_errors_and_caches() {
    let missing = PdfSource::new("/Specs/PDF/2026-09", strings(&["Rel-19", "Rel-20"]));
    let mut list = |directory: &str| -> Result<Vec<String>, TransportError> {
        if directory.ends_with("Rel-19/23_series") {
            Err(TransportError::PermanentStatus {
                protocol: "ftp",
                status: Some(550),
                message: "missing".to_string(),
            })
        } else {
            Ok(strings(&["23502-k30.pdf"]))
        }
    };
    assert_eq!(
        missing.for_series_with(&mut list, "23").unwrap(),
        BTreeMap::from([(
            "23502-k30.pdf".to_string(),
            "/Specs/PDF/2026-09/Rel-20/23_series/23502-k30.pdf".to_string(),
        )])
    );

    let transient = PdfSource::new("/Specs/PDF/2026-09", strings(&["Rel-19"]));
    let error = transient
        .for_series_with(
            |_| {
                Err(TransportError::TransientStatus {
                    protocol: "ftp",
                    status: Some(421),
                    message: "try later".to_string(),
                })
            },
            "23",
        )
        .unwrap_err();
    assert!(matches!(error, TransportError::TransientStatus { .. }));

    let dirs = dir_map(&[
        ("/Specs/PDF/2026-09/Rel-19/23_series", &["23502-j90.pdf"]),
        ("/Specs/PDF/2026-09/Rel-20/23_series", &["23502-k30.pdf"]),
    ]);
    let source = PdfSource::new("/Specs/PDF/2026-09", strings(&["Rel-19", "Rel-20"]));
    let calls = Cell::new(0);
    let mut counting = |directory: &str| -> Result<Vec<String>, TransportError> {
        calls.set(calls.get() + 1);
        lister(&dirs)(directory)
    };
    let first = source
        .for_document_with(&mut counting, "23", "23", "502")
        .unwrap();
    assert_eq!(calls.get(), 2);
    let second = source
        .for_document_with(&mut counting, "23", "23", "502")
        .unwrap();
    assert_eq!(calls.get(), 2);
    assert_eq!(first, second);
    assert_eq!(first.len(), 2);
}

#[test]
fn discover_pdf_source_picks_newest_snapshot_and_filters_releases() {
    let dirs = dir_map(&[
        (
            PDF_ROOT,
            &["2026-06", "2026-09", "2026-9", "Readme.txt", "9999"],
        ),
        (
            "/Specs/PDF/2026-09",
            &[
                "Rel-19",
                "Rel-20",
                "Rel-21",
                "Readme.txt",
                "Rel-9",
                "Rel-36",
            ],
        ),
    ]);
    let source = discover_pdf_source_with(lister(&dirs), &strings(&["k"])).expect("PDF source");
    assert_eq!(source.snapshot_path(), "/Specs/PDF/2026-09");
    assert_eq!(source.release_dirs(), ["Rel-20"]);

    let unfiltered = discover_pdf_source_with(lister(&dirs), &[]).expect("unfiltered PDF source");
    assert_eq!(unfiltered.release_dirs(), ["Rel-19", "Rel-20", "Rel-21"]);

    let multiple =
        discover_pdf_source_with(lister(&dirs), &strings(&["l", "k"])).expect("multiple majors");
    assert_eq!(multiple.release_dirs(), ["Rel-20", "Rel-21"]);

    let no_match = discover_pdf_source_with(lister(&dirs), &strings(&["j"])).expect("no match");
    assert_eq!(no_match.release_dirs(), ["Rel-19"]);
}

#[test]
fn discover_pdf_source_returns_none_on_errors_and_invalid_layouts() {
    let root_error = dir_map(&[]);
    assert!(discover_pdf_source_with(lister(&root_error), &[]).is_none());

    let no_snapshots = dir_map(&[(PDF_ROOT, &["Readme.txt", "2026-9", "26-09"])]);
    assert!(discover_pdf_source_with(lister(&no_snapshots), &[]).is_none());

    // Newest snapshot failing listing does not fall back to an older one.
    let snapshot_error = dir_map(&[(PDF_ROOT, &["2026-06", "2026-09"])]);
    assert!(discover_pdf_source_with(lister(&snapshot_error), &[]).is_none());

    let no_releases = dir_map(&[
        (PDF_ROOT, &["2026-09"]),
        ("/Specs/PDF/2026-09", &["Rel-9", "Rel-36", "Readme.txt"]),
    ]);
    assert!(discover_pdf_source_with(lister(&no_releases), &[]).is_none());
    assert!(discover_pdf_source_with(lister(&no_releases), &strings(&["k"])).is_none());

    let releases_without_major = dir_map(&[
        (PDF_ROOT, &["2026-09"]),
        ("/Specs/PDF/2026-09", &["Rel-19"]),
    ]);
    assert!(discover_pdf_source_with(lister(&releases_without_major), &strings(&["k"])).is_none());

    // Invalid snapshot-like and release dirs are skipped.
    let invalid_dirs = dir_map(&[
        (PDF_ROOT, &["2026-09", "zzzz-zz"]),
        (
            "/Specs/PDF/2026-09",
            &["Rel-9", "Rel-36", "Rel-14", "other"],
        ),
    ]);
    let source = discover_pdf_source_with(lister(&invalid_dirs), &strings(&["e"]))
        .expect("valid release survives");
    assert_eq!(source.release_dirs(), ["Rel-14"]);
}

struct FakeTransport {
    dirs: HashMap<String, Vec<String>>,
    calls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn new(entries: &[(&str, &[&str])]) -> Self {
        Self {
            dirs: dir_map(entries),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.calls.lock().unwrap().push(remote_dir.to_string());
        self.dirs
            .get(remote_dir)
            .map(|names| {
                names
                    .iter()
                    .map(|name| RemoteEntry {
                        name: name.clone(),
                        size: None,
                        modified: None,
                        is_dir: false,
                    })
                    .collect()
            })
            .ok_or_else(|| TransportError::PermanentStatus {
                protocol: "ftp",
                status: Some(550),
                message: format!("missing directory {remote_dir}"),
            })
    }

    fn metadata(&self, _remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        Err(TransportError::Protocol("not used in test".to_string()))
    }

    fn download(
        &self,
        _remote_path: &str,
        _dest: &Path,
        _options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        Err(TransportError::Protocol("not used in test".to_string()))
    }
}

#[test]
fn pdf_discovery_and_document_lookup_use_remote_transport_listings() {
    let transport = FakeTransport::new(&[
        (PDF_ROOT, &["2026-06", "2026-09"]),
        ("/Specs/PDF/2026-09", &["Rel-19", "Rel-20"]),
        ("/Specs/PDF/2026-09/Rel-19/23_series", &["23502-j90.pdf"]),
        ("/Specs/PDF/2026-09/Rel-20/23_series", &["23502-k40.pdf"]),
    ]);
    let source = discover_pdf_source(&transport, &strings(&["k"])).expect("PDF source");
    assert_eq!(source.snapshot_path(), "/Specs/PDF/2026-09");
    assert_eq!(source.release_dirs(), ["Rel-20"]);
    assert_eq!(
        transport.calls(),
        strings(&["/Specs/PDF", "/Specs/PDF/2026-09"])
    );

    let files = source.for_document(&transport, "23", "23", "502").unwrap();
    assert_eq!(
        files,
        BTreeMap::from([(
            "23502-k40.pdf".to_string(),
            "/Specs/PDF/2026-09/Rel-20/23_series/23502-k40.pdf".to_string(),
        )])
    );
    assert_eq!(
        transport.calls(),
        strings(&[
            "/Specs/PDF",
            "/Specs/PDF/2026-09",
            "/Specs/PDF/2026-09/Rel-20/23_series",
        ])
    );

    // Cached series lookup avoids another transport listing.
    source.for_document(&transport, "23", "23", "502").unwrap();
    assert_eq!(transport.calls().len(), 3);
}
