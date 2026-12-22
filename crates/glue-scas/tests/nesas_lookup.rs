//! Latest-version lookup and one-shot non-DB diff tests (S3-09).
//!
//! All lookup tests use injected fake sources; no live network, LibreOffice or
//! external programs are invoked.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::time::Duration;

use glue_scas::nesas::{build_report_full, NewSource, OneShotDiffFn, ReportOptions};
use glue_scas::nesas_lookup::{
    etsi_deliver_url, extract_docx_change_history, extract_docx_tables, extract_docx_text,
    extract_text_from_bytes, find_spec_file, latest_etsi_version_from_listing,
    latest_version_from_filenames, latest_version_tuple_from_filenames,
    lookup_latest_published_version_with, lookup_with_default_source, nfv_sec_number,
    oneshot_diff_files, oneshot_text_diff, parse_archive_version, parse_dotted_version,
    parse_etsi_version_dir, version_in_range, LookupConfig, LookupError, LookupSource, ProbeError,
    ARCHIVE_HOST, ARCHIVE_RETRIES, ARCHIVE_RETRY_DELAY, ARCHIVE_TIMEOUT, DEFAULT_MAX_CHARS,
    DEFAULT_MAX_HUNKS, ETSI_DELIVER_BASE,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const CHANGE_HISTORY_ROWS: &[&[&str]] = &[
    &["Version", "Date", "Subject"],
    &["19.0.0", "2024-01-01", "Baseline subject"],
    &["19.1.0", "2024-06-01", "Middle subject"],
    &["20.0.0", "2025-01-01", "Latest subject"],
    &["20.1.0", "2025-06-01", "Future subject"],
];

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

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn make_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default());
        writer.start_file(*name, options).expect("start zip member");
        writer.write_all(data).expect("write zip member");
    }
    writer.finish().expect("finish zip").into_inner()
}

fn make_docx_bytes(paragraphs: &[&str], rows: &[&[&str]]) -> Vec<u8> {
    let mut body = String::new();
    for paragraph in paragraphs {
        body.push_str(&format!(
            "<w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
            xml_escape(paragraph)
        ));
    }
    if !rows.is_empty() {
        body.push_str("<w:tbl>");
        for row in rows {
            body.push_str("<w:tr>");
            for cell in *row {
                body.push_str(&format!(
                    "<w:tc><w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p></w:tc>",
                    xml_escape(cell)
                ));
            }
            body.push_str("</w:tr>");
        }
        body.push_str("</w:tbl>");
    }
    let xml = format!(
        "<?xml version=\"1.0\"?><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}</w:body></w:document>"
    );
    make_zip_bytes(&[("word/document.xml", xml.as_bytes())])
}

type ArchiveResult = Result<Option<Vec<String>>, ProbeError>;
type EtsiResult = Result<Option<String>, ProbeError>;

#[derive(Default)]
struct FakeSource {
    archive_results: RefCell<VecDeque<ArchiveResult>>,
    etsi_results: RefCell<VecDeque<EtsiResult>>,
    archive_calls: RefCell<Vec<(String, Duration, String)>>,
    etsi_calls: RefCell<Vec<(String, Duration)>>,
}

impl FakeSource {
    fn with_archive(results: Vec<ArchiveResult>) -> Self {
        Self {
            archive_results: RefCell::new(results.into()),
            ..Self::default()
        }
    }

    fn with_etsi(results: Vec<EtsiResult>) -> Self {
        Self {
            etsi_results: RefCell::new(results.into()),
            ..Self::default()
        }
    }
}

impl LookupSource for FakeSource {
    fn list_archive_dir(
        &self,
        host: &str,
        timeout: Duration,
        directory: &str,
    ) -> Result<Option<Vec<String>>, ProbeError> {
        self.archive_calls
            .borrow_mut()
            .push((host.to_owned(), timeout, directory.to_owned()));
        self.archive_results
            .borrow_mut()
            .pop_front()
            .expect("unexpected archive lookup call")
    }

    fn fetch_etsi_listing(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<Option<String>, ProbeError> {
        self.etsi_calls.borrow_mut().push((url.to_owned(), timeout));
        self.etsi_results
            .borrow_mut()
            .pop_front()
            .expect("unexpected ETSI lookup call")
    }
}

// --------------------------------------------------------------------------
// Version parsing and latest-version selection
// --------------------------------------------------------------------------

#[test]
fn parse_archive_version_matches_legacy_cases() {
    assert_eq!(parse_archive_version("33501-k30.zip"), Some((20, 3, 0)));
    assert_eq!(parse_archive_version("33117-j20.zip"), Some((19, 2, 0)));
    assert_eq!(
        parse_archive_version("/Specs/archive/33_series/33.501/33501-k30.zip"),
        Some((20, 3, 0))
    );
    assert_eq!(parse_archive_version("33129-1-020.zip"), Some((0, 2, 0)));
    assert_eq!(parse_archive_version("33501-K30.ZIP"), Some((20, 3, 0)));
    assert_eq!(parse_archive_version("33501-a00.zip"), Some((10, 0, 0)));
    // Malformed aliases present on the server must not win.
    assert_eq!(parse_archive_version("33501-fk0.zip"), None);
    assert_eq!(parse_archive_version("33501-k3.zip"), None);
    assert_eq!(parse_archive_version("README.txt"), None);
    assert_eq!(parse_archive_version("33501-k30"), Some((20, 3, 0)));
}

#[test]
fn latest_version_from_filenames_picks_highest_release() {
    let names = [
        "33501-j70.zip",
        "33501-k20.zip",
        "33501-k30.zip",
        "33501-fk0.zip",
        "README.txt",
    ];
    assert_eq!(
        latest_version_from_filenames(names),
        Some("20.3.0".to_owned())
    );
    assert_eq!(latest_version_tuple_from_filenames(names), Some((20, 3, 0)));
    assert_eq!(latest_version_from_filenames(["README.txt"]), None);
    assert_eq!(latest_version_from_filenames(Vec::<String>::new()), None);
}

#[test]
fn parse_etsi_version_dir_and_listing_match_legacy() {
    assert_eq!(parse_etsi_version_dir("05.01.01_60"), Some((5, 1, 1)));
    assert_eq!(
        parse_etsi_version_dir("/deliver/etsi_gs/NFV-SEC/001_099/028/04.05.01_60/"),
        Some((4, 5, 1))
    );
    assert_eq!(parse_etsi_version_dir("001_099"), None);
    let listing = r#"
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/">[To Parent Directory]</A>
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/04.05.01_60/">04.05.01_60</A>
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/05.01.01_60/">05.01.01_60</A>
    "#;
    assert_eq!(
        latest_etsi_version_from_listing(listing),
        Some("5.1.1".to_owned())
    );
    assert_eq!(latest_etsi_version_from_listing("<html></html>"), None);
    // Legacy only reads double-quoted href attributes.
    assert_eq!(
        latest_etsi_version_from_listing("<a href='/x/05.01.01_60/'>x</a>"),
        None
    );
}

#[test]
fn etsi_deliver_url_uses_legacy_range_buckets() {
    assert_eq!(
        etsi_deliver_url("NFV-SEC 028"),
        Some("https://www.etsi.org/deliver/etsi_gs/NFV-SEC/001_099/028/".to_owned())
    );
    assert_eq!(
        etsi_deliver_url("NFV-SEC 031"),
        Some("https://www.etsi.org/deliver/etsi_gs/NFV-SEC/001_099/031/".to_owned())
    );
    assert_eq!(
        etsi_deliver_url("NFV-SEC 100"),
        Some("https://www.etsi.org/deliver/etsi_gs/NFV-SEC/100_199/100/".to_owned())
    );
    assert_eq!(etsi_deliver_url("NFV-SEC 1234"), None);
    assert_eq!(etsi_deliver_url("TS 33.501"), None);
    assert!(ETSI_DELIVER_BASE.contains("{range}"));
}

// --------------------------------------------------------------------------
// Injectable lookup seams
// --------------------------------------------------------------------------

#[test]
fn lookup_etsi_dispatches_and_parses_max_version() {
    let listing = r#"
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/04.05.01_60/">04.05.01_60</A>
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/05.01.01_60/">05.01.01_60</A>
    "#;
    let source = FakeSource::with_etsi(vec![Ok(Some(listing.to_owned()))]);
    let config = LookupConfig::default();
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let version =
        lookup_latest_published_version_with("NFV-SEC 028", &source, &config, &mut sleeper)
            .expect("ETSI lookup");
    assert_eq!(version, Some("5.1.1".to_owned()));
    assert_eq!(
        source.etsi_calls.borrow().as_slice(),
        &[(
            "https://www.etsi.org/deliver/etsi_gs/NFV-SEC/001_099/028/".to_owned(),
            Duration::from_secs(ARCHIVE_TIMEOUT),
        )]
    );
    assert!(source.archive_calls.borrow().is_empty());
    assert!(sleeps.is_empty());
}

#[test]
fn lookup_etsi_404_is_none() {
    let source = FakeSource::with_etsi(vec![Ok(None)]);
    let config = LookupConfig::default().with_retries(3);
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let version =
        lookup_latest_published_version_with("NFV-SEC 099", &source, &config, &mut sleeper)
            .expect("404 lookup");
    assert_eq!(version, None);
    assert_eq!(source.etsi_calls.borrow().len(), 1);
    assert!(sleeps.is_empty());
}

#[test]
fn lookup_etsi_retries_transient_with_exact_sleep_delays() {
    let listing = "<A HREF=\"/deliver/etsi_gs/NFV-SEC/001_099/028/05.01.01_60/\">x</A>";
    let source = FakeSource::with_etsi(vec![
        Err(ProbeError::transient("reset 1")),
        Err(ProbeError::transient("reset 2")),
        Ok(Some(listing.to_owned())),
    ]);
    let config = LookupConfig::default()
        .with_retries(4)
        .with_delay(Duration::from_secs(1));
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let version =
        lookup_latest_published_version_with("NFV-SEC 028", &source, &config, &mut sleeper)
            .expect("retry success");
    assert_eq!(version, Some("5.1.1".to_owned()));
    assert_eq!(source.etsi_calls.borrow().len(), 3);
    assert_eq!(sleeps, vec![Duration::from_secs(1), Duration::from_secs(2)]);
    assert_eq!(ARCHIVE_RETRY_DELAY, 1.0);
}

#[test]
fn lookup_etsi_retry_exhaustion_and_permanent_error() {
    let exhausted = FakeSource::with_etsi(vec![
        Err(ProbeError::transient("t1")),
        Err(ProbeError::transient("t2")),
        Err(ProbeError::transient("t3")),
    ]);
    let config = LookupConfig::default()
        .with_retries(ARCHIVE_RETRIES)
        .with_delay(Duration::from_secs(1));
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let error =
        lookup_latest_published_version_with("NFV-SEC 028", &exhausted, &config, &mut sleeper)
            .expect_err("exhausted lookup");
    assert_eq!(
        error,
        LookupError::Etsi {
            spec: "NFV-SEC 028".to_owned(),
            message: "t3".to_owned(),
        }
    );
    assert_eq!(
        error.to_string(),
        "ETSI deliver lookup failed for NFV-SEC 028: t3"
    );
    assert_eq!(exhausted.etsi_calls.borrow().len(), 3);
    assert_eq!(sleeps, vec![Duration::from_secs(1), Duration::from_secs(2)]);

    let permanent = FakeSource::with_etsi(vec![Err(ProbeError::permanent("HTTP 403"))]);
    let mut sleeps_permanent = Vec::new();
    let mut sleeper_permanent = |delay| sleeps_permanent.push(delay);
    let error = lookup_latest_published_version_with(
        "NFV-SEC 028",
        &permanent,
        &config,
        &mut sleeper_permanent,
    )
    .expect_err("permanent lookup");
    assert!(matches!(
        error,
        LookupError::Etsi { ref spec, ref message }
            if spec == "NFV-SEC 028" && message.contains("HTTP 403")
    ));
    assert_eq!(permanent.etsi_calls.borrow().len(), 1);
    assert!(sleeps_permanent.is_empty());
}

#[test]
fn lookup_archive_lists_expected_path_host_and_max_version() {
    let source = FakeSource::with_archive(vec![Ok(Some(vec![
        "33501-j70.zip".to_owned(),
        "33501-k30.zip".to_owned(),
        "33501-fk0.zip".to_owned(),
    ]))]);
    let config = LookupConfig::default();
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let version = lookup_latest_published_version_with("33.501", &source, &config, &mut sleeper)
        .expect("archive lookup");
    assert_eq!(version, Some("20.3.0".to_owned()));
    assert_eq!(
        source.archive_calls.borrow().as_slice(),
        &[(
            ARCHIVE_HOST.to_owned(),
            Duration::from_secs(ARCHIVE_TIMEOUT),
            "/Specs/archive/33_series/33.501".to_owned(),
        )]
    );
    assert!(source.etsi_calls.borrow().is_empty());
    assert!(sleeps.is_empty());
}

#[test]
fn lookup_archive_missing_directory_and_invalid_documents_are_none() {
    for result in [
        Ok(None),
        Err(ProbeError::permanent(
            "550 The system cannot find the file specified.",
        )),
    ] {
        let source = FakeSource::with_archive(vec![result]);
        let config = LookupConfig::default().with_retries(3);
        let mut sleeps = Vec::new();
        let mut sleeper = |delay| sleeps.push(delay);
        let version =
            lookup_latest_published_version_with("33.999", &source, &config, &mut sleeper)
                .expect("missing directory");
        assert_eq!(version, None);
        assert_eq!(source.archive_calls.borrow().len(), 1);
        assert!(sleeps.is_empty());
    }

    let source = FakeSource::default();
    let config = LookupConfig::default();
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    for doc_number in ["", "NFV-SEC-031", "TS 33.501", "README", "33."] {
        let version =
            lookup_latest_published_version_with(doc_number, &source, &config, &mut sleeper)
                .expect("invalid document");
        assert_eq!(version, None, "doc {doc_number:?}");
    }
    assert!(source.archive_calls.borrow().is_empty());
    assert!(source.etsi_calls.borrow().is_empty());
    assert!(sleeps.is_empty());
}

#[test]
fn lookup_archive_retries_transient_and_raises_permanent_or_exhausted() {
    let source = FakeSource::with_archive(vec![
        Err(ProbeError::transient("connection reset 1")),
        Ok(Some(vec!["33501-k30.zip".to_owned()])),
    ]);
    let config = LookupConfig::default()
        .with_retries(3)
        .with_delay(Duration::from_secs(1));
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let version = lookup_latest_published_version_with("33.501", &source, &config, &mut sleeper)
        .expect("archive retry success");
    assert_eq!(version, Some("20.3.0".to_owned()));
    assert_eq!(source.archive_calls.borrow().len(), 2);
    assert_eq!(sleeps, vec![Duration::from_secs(1)]);

    let exhausted = FakeSource::with_archive(vec![
        Err(ProbeError::transient("reset 1")),
        Err(ProbeError::transient("reset 2")),
    ]);
    let exhausted_config = LookupConfig::default()
        .with_retries(2)
        .with_delay(Duration::from_secs(1));
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let error =
        lookup_latest_published_version_with("33.501", &exhausted, &exhausted_config, &mut sleeper)
            .expect_err("exhausted archive lookup");
    assert_eq!(
        error.to_string(),
        "3GPP archive lookup failed for 33.501: reset 2"
    );
    assert_eq!(exhausted.archive_calls.borrow().len(), 2);
    assert_eq!(sleeps, vec![Duration::from_secs(1)]);

    let permanent =
        FakeSource::with_archive(vec![Err(ProbeError::permanent("530 Login incorrect"))]);
    let mut sleeps = Vec::new();
    let mut sleeper = |delay| sleeps.push(delay);
    let error = lookup_latest_published_version_with("33.501", &permanent, &config, &mut sleeper)
        .expect_err("permanent archive error");
    assert_eq!(
        error.to_string(),
        "3GPP archive lookup failed for 33.501: 530 Login incorrect"
    );
    assert_eq!(permanent.archive_calls.borrow().len(), 1);
    assert!(sleeps.is_empty());
}

#[test]
fn lookup_dispatches_nfv_sec_to_etsi_only() {
    let listing = "<A HREF=\"/deliver/etsi_gs/NFV-SEC/001_099/031/05.02.01_60/\">x</A>";
    let source = FakeSource::with_etsi(vec![Ok(Some(listing.to_owned()))]);
    let config = LookupConfig::default();
    let mut sleep = |_delay| {};
    let version = lookup_latest_published_version_with("NFV-SEC 031", &source, &config, &mut sleep)
        .expect("dispatch ETSI");
    assert_eq!(version, Some("5.2.1".to_owned()));
    assert!(source.archive_calls.borrow().is_empty());
    assert_eq!(source.etsi_calls.borrow().len(), 1);
}

// --------------------------------------------------------------------------
// DOCX tables, change history and extraction
// --------------------------------------------------------------------------

#[test]
fn docx_text_tables_and_change_history_extraction() {
    let simple = make_docx_bytes(&["alpha", "bravo"], &[]);
    assert_eq!(
        extract_docx_text(&simple).expect("docx text"),
        "alpha\nbravo"
    );
    assert!(extract_docx_tables(&simple).is_empty());
    assert!(extract_docx_change_history(&simple).is_empty());

    let with_history = make_docx_bytes(&["alpha"], CHANGE_HISTORY_ROWS);
    let tables = extract_docx_tables(&with_history);
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].len(), 5);
    assert_eq!(
        tables[0][0],
        vec![
            "Version".to_owned(),
            "Date".to_owned(),
            "Subject".to_owned()
        ]
    );
    assert_eq!(
        tables[0][2],
        vec![
            "19.1.0".to_owned(),
            "2024-06-01".to_owned(),
            "Middle subject".to_owned()
        ]
    );
    let history = extract_docx_change_history(&with_history);
    assert_eq!(
        history[0],
        vec![
            "Version".to_owned(),
            "Date".to_owned(),
            "Subject".to_owned()
        ]
    );
    let versions: Vec<&str> = history.iter().skip(1).map(|row| row[0].as_str()).collect();
    assert_eq!(versions, vec!["19.0.0", "19.1.0", "20.0.0", "20.1.0"]);
    assert_eq!(history.len(), 5);

    // Empty trailing rows are filtered; Windows/Unicode whitespace collapses.
    let rows: &[&[&str]] = &[
        &["Version", "Date", "Subject"],
        &["19.1.0", "2024-06-01", "Mixed   \n spaces"],
        &["", "", ""],
    ];
    let history = extract_docx_change_history(&make_docx_bytes(&[], rows));
    assert_eq!(history.len(), 2);
    assert_eq!(history[1][2], "Mixed spaces");
}

#[test]
fn change_history_header_detection_matches_legacy() {
    let cr_header: &[&[&str]] = &[
        &["Version", "CR", "Date"],
        &["19.1.0", "CR123", "2024-06-01"],
    ];
    let history = extract_docx_change_history(&make_docx_bytes(&[], cr_header));
    assert_eq!(history.len(), 2);
    assert_eq!(history[0], vec!["Version", "CR", "Date"]);

    let no_marker: &[&[&str]] = &[&["Version", "Author"], &["1.0.0", "A"]];
    assert!(extract_docx_change_history(&make_docx_bytes(&[], no_marker)).is_empty());

    let no_version: &[&[&str]] = &[&["Revision", "Date"], &["1.0.0", "2024"]];
    assert!(extract_docx_change_history(&make_docx_bytes(&[], no_version)).is_empty());
}

#[test]
fn version_range_is_old_exclusive_new_inclusive_with_padding() {
    assert_eq!(
        parse_dotted_version("Version 19.1.0x"),
        Some(vec![19, 1, 0])
    );
    assert_eq!(parse_dotted_version("draft"), None);

    assert!(!version_in_range("19.0.0", Some("19.0.0"), Some("20.0.0")));
    assert!(version_in_range("19.1.0", Some("19.0.0"), Some("20.0.0")));
    assert!(version_in_range("20.0.0", Some("19.0.0"), Some("20.0.0")));
    assert!(!version_in_range("20.1.0", Some("19.0.0"), Some("20.0.0")));
    assert!(version_in_range(
        "unparseable",
        Some("19.0.0"),
        Some("20.0.0")
    ));

    // Zero padding to the longest tuple.
    assert!(!version_in_range("19.0", Some("19.0.0"), Some("20.0.0")));
    assert!(version_in_range("19.0.1", Some("19.0.0"), Some("20.0.0")));
    assert!(version_in_range("19.0.0.1", Some("19.0.0"), Some("20.0.0")));

    assert!(version_in_range("19.0.0", None, Some("19.0.0")));
    assert!(!version_in_range("19.0.1", None, Some("19.0.0")));
    assert!(!version_in_range("19.0.0", Some("19.0.0"), None));
    assert!(version_in_range("19.0.1", Some("19.0.0"), None));
    assert!(version_in_range("1.0.0", None, None));
}

#[test]
fn extract_text_from_bytes_handles_pdf_zip_and_lossy_text() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir/ais_sample.pdf");
    let pdf = fs::read(fixture).expect("read synthetic PDF fixture");
    let text = extract_text_from_bytes(&pdf, ".pdf").expect("PDF text");
    assert!(text.contains("AIS-N2 Version 9.9"), "text={text:?}");
    assert!(text.contains("Verify the old thing works"), "text={text:?}");
    assert!(text.contains("Purpose:"), "text={text:?}");

    let zip = make_zip_bytes(&[
        ("image.png", b"ignored"),
        ("spec.txt", b"hello zip"),
        ("ignored.md", b"second"),
    ]);
    assert_eq!(
        extract_text_from_bytes(&zip, ".zip").expect("zip text"),
        "hello zip"
    );

    let nested = make_docx_bytes(&["inside docx"], &[]);
    let zip_with_docx = make_zip_bytes(&[("notes.bin", b"skip"), ("nested/spec.docx", &nested)]);
    assert_eq!(
        extract_text_from_bytes(&zip_with_docx, ".ZIP").expect("zip docx"),
        "inside docx"
    );

    let missing = make_zip_bytes(&[("image.png", b"ignored")]);
    assert_eq!(
        extract_text_from_bytes(&missing, ".zip").unwrap_err(),
        "no document found in zip"
    );
    assert!(extract_text_from_bytes(b"not a zip", ".zip").is_err());

    let lossy = extract_text_from_bytes(b"alpha\xffbeta", ".txt").expect("lossy text");
    assert!(lossy.contains('\u{fffd}'));
    assert_eq!(
        extract_text_from_bytes(b"plain", ".md").expect("markdown text"),
        "plain"
    );
}

// --------------------------------------------------------------------------
// One-shot diffs
// --------------------------------------------------------------------------

#[test]
fn oneshot_text_diff_markdown_added_removed_identical() {
    let dir = tempdir().expect("tempdir");
    let old = dir.path().join("old.md");
    let new = dir.path().join("new.md");
    fs::write(&old, "alpha\nbravo\n").expect("write old");
    fs::write(&new, "alpha\ncharlie\n").expect("write new");
    let diff = oneshot_text_diff(&old, &new, None, None, 8, 6000).expect("diff");
    assert_eq!(diff.added_lines, 1);
    assert_eq!(diff.removed_lines, 1);
    assert!(!diff.identical);
    assert_eq!(diff.diff_text, "@@ -1,2 +1,2 @@\n alpha\n-bravo\n+charlie");
    assert!(diff.change_history.is_empty());

    let identical = oneshot_text_diff(&old, &old, None, None, 8, 6000).expect("identical diff");
    assert_eq!(identical.added_lines, 0);
    assert_eq!(identical.removed_lines, 0);
    assert!(identical.identical);
    assert_eq!(identical.diff_text, "");

    let empty = dir.path().join("empty.md");
    fs::write(&empty, "").expect("write empty");
    let insertion = oneshot_text_diff(&empty, &new, None, None, 8, 6000).expect("insertion diff");
    assert_eq!(insertion.added_lines, 2);
    assert_eq!(insertion.removed_lines, 0);
    assert_eq!(insertion.diff_text, "@@ -0,0 +1,2 @@\n+alpha\n+charlie");
}

#[test]
fn oneshot_docx_diff_matches_expected_hunks() {
    let dir = tempdir().expect("tempdir");
    let old = dir.path().join("23501-old.docx");
    let new = dir.path().join("23501-new.docx");
    fs::write(&old, make_docx_bytes(&["alpha", "bravo"], &[])).expect("write old");
    fs::write(&new, make_docx_bytes(&["alpha", "charlie"], &[])).expect("write new");
    let diff = oneshot_text_diff(&old, &new, None, None, 8, 6000).expect("docx diff");
    assert_eq!(diff.added_lines, 1);
    assert_eq!(diff.removed_lines, 1);
    assert!(!diff.identical);
    assert_eq!(diff.diff_text, "@@ -1,2 +1,2 @@\n alpha\n-bravo\n+charlie");
    assert!(diff.change_history.is_empty());
}

#[test]
fn oneshot_docx_change_history_range_and_new_file_only() {
    let dir = tempdir().expect("tempdir");
    let old = dir.path().join("23501-old.docx");
    let new = dir.path().join("23501-new.docx");
    fs::write(&old, make_docx_bytes(&["alpha"], CHANGE_HISTORY_ROWS)).expect("write old");
    fs::write(
        &new,
        make_docx_bytes(&["alpha", "bravo"], CHANGE_HISTORY_ROWS),
    )
    .expect("write new");
    let diff = oneshot_text_diff(&old, &new, Some("19.0.0"), Some("20.0.0"), 8, 6000)
        .expect("docx change-history diff");
    assert_eq!(diff.added_lines, 1);
    assert_eq!(diff.removed_lines, 0);
    assert_eq!(
        diff.change_history[0],
        vec![
            "Version".to_owned(),
            "Date".to_owned(),
            "Subject".to_owned()
        ]
    );
    let versions: Vec<&str> = diff
        .change_history
        .iter()
        .skip(1)
        .map(|row| row[0].as_str())
        .collect();
    assert_eq!(versions, vec!["19.1.0", "20.0.0"]);

    // Without version bounds every non-empty row from the NEW file is included.
    let all = oneshot_text_diff(&old, &new, None, None, 8, 6000).expect("all history");
    assert_eq!(all.change_history.len(), 5);

    // Rows come from the NEW file only.
    let old_rows: &[&[&str]] = &[
        &["Version", "Date", "Subject"],
        &["19.1.0", "2024-06-01", "OLD subject"],
        &["20.0.0", "2025-01-01", "OLD latest"],
    ];
    let old = dir.path().join("old-only.docx");
    fs::write(&old, make_docx_bytes(&["alpha"], old_rows)).expect("write old-only");
    let diff = oneshot_text_diff(&old, &new, Some("19.0.0"), Some("20.0.0"), 8, 6000)
        .expect("new-only history");
    assert!(diff
        .change_history
        .iter()
        .skip(1)
        .all(|row| !row[2].starts_with("OLD")));
}

#[test]
fn oneshot_zip_docx_diff_and_change_history() {
    let dir = tempdir().expect("tempdir");
    let old_docx = make_docx_bytes(&["alpha"], CHANGE_HISTORY_ROWS);
    let new_docx = make_docx_bytes(&["beta"], CHANGE_HISTORY_ROWS);
    let old = dir.path().join("old.zip");
    let new = dir.path().join("new.zip");
    fs::write(&old, make_zip_bytes(&[("spec.docx", &old_docx)])).expect("write old zip");
    fs::write(&new, make_zip_bytes(&[("spec.docx", &new_docx)])).expect("write new zip");
    let diff = oneshot_text_diff(&old, &new, Some("19.0.0"), Some("20.0.0"), 8, 6000)
        .expect("zip docx diff");
    assert_eq!(diff.added_lines, 1);
    assert_eq!(diff.removed_lines, 1);
    assert!(!diff.identical);
    let versions: Vec<&str> = diff
        .change_history
        .iter()
        .skip(1)
        .map(|row| row[0].as_str())
        .collect();
    assert_eq!(versions, vec!["19.1.0", "20.0.0"]);
}

#[test]
fn oneshot_hunk_and_character_truncation_match_legacy() {
    let dir = tempdir().expect("tempdir");
    let old = dir.path().join("old.md");
    let new = dir.path().join("new.md");
    let mut old_lines: Vec<String> = (0..24).map(|index| format!("line{index}")).collect();
    let mut new_lines = old_lines.clone();
    new_lines[1] = "changed1".to_owned();
    new_lines[20] = "changed20".to_owned();
    old_lines.push(String::new());
    new_lines.push(String::new());
    fs::write(&old, old_lines.join("\n")).expect("write old");
    fs::write(&new, new_lines.join("\n")).expect("write new");

    let full = oneshot_text_diff(&old, &new, None, None, 8, 6000).expect("full diff");
    let hunk_count = full
        .diff_text
        .lines()
        .filter(|line| line.starts_with("@@"))
        .count();
    assert_eq!(hunk_count, 2);
    assert!(full.diff_text.contains("-line1"));
    assert!(full.diff_text.contains("+changed1"));
    assert!(full.diff_text.contains("-line20"));
    assert!(full.diff_text.contains("+changed20"));

    let first_hunk = oneshot_text_diff(&old, &new, None, None, 1, 6000).expect("first hunk");
    assert_eq!(
        first_hunk
            .diff_text
            .lines()
            .filter(|line| line.starts_with("@@"))
            .count(),
        1
    );
    assert!(first_hunk.diff_text.contains("-line1"));
    assert!(!first_hunk.diff_text.contains("+changed20"));

    let max_chars = 12;
    let chars = oneshot_text_diff(&old, &new, None, None, 8, max_chars).expect("char truncation");
    let expected_prefix: String = full.diff_text.chars().take(max_chars).collect();
    assert_eq!(chars.diff_text, format!("{expected_prefix}\n… (truncated)"));

    // Unicode truncation slices by code points, not UTF-8 bytes, and never panics.
    let unicode_old = dir.path().join("unicode-old.md");
    let unicode_new = dir.path().join("unicode-new.md");
    fs::write(&unicode_old, "alpha\néééé\n").expect("write unicode old");
    fs::write(&unicode_new, "alpha\nèèèè\n").expect("write unicode new");
    let unicode_full = oneshot_text_diff(&unicode_old, &unicode_new, None, None, 8, 10000)
        .expect("unicode full diff");
    let ascii_prefix = unicode_full
        .diff_text
        .chars()
        .take_while(char::is_ascii)
        .count();
    let unicode_limit = ascii_prefix + 2;
    let unicode_truncated =
        oneshot_text_diff(&unicode_old, &unicode_new, None, None, 8, unicode_limit)
            .expect("unicode truncated diff");
    let expected: String = unicode_full.diff_text.chars().take(unicode_limit).collect();
    assert_eq!(
        unicode_truncated.diff_text,
        format!("{expected}\n… (truncated)")
    );
}

#[test]
fn oneshot_pdf_identical_and_find_spec_file() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir/ais_sample.pdf");
    let dir = tempdir().expect("tempdir");
    let old = dir.path().join("old.pdf");
    let new = dir.path().join("new.pdf");
    fs::copy(&fixture, &old).expect("copy old pdf");
    fs::copy(&fixture, &new).expect("copy new pdf");
    let diff = oneshot_text_diff(&old, &new, None, None, 8, 6000).expect("pdf diff");
    assert!(diff.identical);
    assert_eq!(diff.added_lines, 0);
    assert_eq!(diff.removed_lines, 0);
    assert_eq!(diff.diff_text, "");

    let files = tempdir().expect("tempdir");
    fs::write(files.path().join("ts-23501-old.docx"), b"x").expect("write");
    fs::write(files.path().join("ts-33501-new.pdf"), b"x").expect("write");
    fs::write(files.path().join("nfvsec-028.pdf"), b"x").expect("write");
    fs::write(files.path().join("README.md"), b"x").expect("write");
    assert_eq!(
        find_spec_file(files.path(), "TS 23.501"),
        Some(files.path().join("ts-23501-old.docx"))
    );
    assert_eq!(
        find_spec_file(files.path(), "TS 33.501"),
        Some(files.path().join("ts-33501-new.pdf"))
    );
    assert_eq!(
        find_spec_file(files.path(), "NFV-SEC 028"),
        Some(files.path().join("nfvsec-028.pdf"))
    );
    assert_eq!(find_spec_file(files.path(), "TS 99.999"), None);
}

#[test]
fn oneshot_diff_files_renders_in_nesas_report() {
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");
    let conn = rusqlite::Connection::open(&db).expect("open db");
    conn.execute_batch(CORE_SCHEMA).expect("core schema");
    drop(conn);

    let old_csv = dir.path().join("verz-old.csv");
    let new_csv = dir.path().join("verz-new.csv");
    fs::write(&old_csv, "spec,version\nTS 23.501,19.0.0\n").expect("write old CSV");
    fs::write(&new_csv, "spec,version\nTS 23.501,20.0.0\n").expect("write new CSV");
    let old_dir = dir.path().join("old");
    let new_dir = dir.path().join("new");
    fs::create_dir_all(&old_dir).expect("old dir");
    fs::create_dir_all(&new_dir).expect("new dir");
    fs::write(
        old_dir.join("ts-23501-old.docx"),
        make_docx_bytes(&["alpha"], CHANGE_HISTORY_ROWS),
    )
    .expect("write old docx");
    fs::write(
        new_dir.join("ts-23501-new.docx"),
        make_docx_bytes(&["beta"], CHANGE_HISTORY_ROWS),
    )
    .expect("write new docx");

    let options = ReportOptions {
        verz_old_path: old_csv,
        verz_new_path: Some(new_csv),
        extra_old_dir: Some(old_dir),
        extra_new_dir: Some(new_dir),
        generated_at: Some("test".to_owned()),
        new_source: NewSource::Latest,
        ..ReportOptions::default()
    };
    let oneshot: &OneShotDiffFn<'_> = &oneshot_diff_files;
    let output = build_report_full(&db, &options, None, Some(oneshot)).expect("report build");
    assert!(output.markdown.contains("| Version | Date | Subject |"));
    assert!(output.markdown.contains("| 19.1.0 |"));
    assert!(output.markdown.contains("| 20.0.0 |"));
    assert!(!output.markdown.contains("Baseline subject"));
    let entry = output
        .data
        .non_scas
        .iter()
        .find(|entry| entry.key == "TS 23.501")
        .expect("non-SCAS entry");
    let versions: Vec<&str> = entry
        .change_history
        .iter()
        .skip(1)
        .map(|row| row[0].as_str())
        .collect();
    assert_eq!(versions, vec!["19.1.0", "20.0.0"]);
    let diff = entry.diff.as_ref().expect("report diff");
    assert_eq!(diff.added_lines, 1);
    assert_eq!(diff.removed_lines, 1);
    assert!(!diff.identical);

    assert_eq!(nfv_sec_number("NFV-SEC 031").as_deref(), Some("031"));
    let _: fn(&str) -> Result<Option<String>, String> = lookup_with_default_source;

    assert_eq!(DEFAULT_MAX_HUNKS, 8);
    assert_eq!(DEFAULT_MAX_CHARS, 6000);
}
