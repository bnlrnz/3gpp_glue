//! Focused offline tests for ETSI NFV-SEC listing/download/cache and PDF
//! ingestion (S3-06).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use glue_scas::etsi::*;
use glue_scas::ir::{
    DocumentIr, DocumentMetadata, IrBlock, IrRange, PositionedToken, IR_SCHEMA_VERSION,
};
use rusqlite::Connection;
use tempfile::tempdir;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir")
}

fn etsi_pdf_bytes() -> Vec<u8> {
    fs::read(fixtures_dir().join("etsi_sample.pdf")).expect("read etsi fixture PDF")
}

fn etsi_fixture_ir() -> DocumentIr {
    let text = fs::read_to_string(fixtures_dir().join("etsi_sample.ir.json"))
        .expect("read etsi fixture IR JSON");
    serde_json::from_str(&text).expect("parse etsi fixture IR JSON")
}

fn heading(level: u8, text: &str, page: u32) -> IrBlock {
    IrBlock::Heading {
        level,
        number: glue_scas::extract_heading_number(text),
        text: text.to_string(),
        range: IrRange {
            start: 0,
            end: 0,
            page,
        },
    }
}

fn paragraph(text: &str, page: u32) -> IrBlock {
    IrBlock::Paragraph {
        text: text.to_string(),
        style: None,
        label: None,
        value: None,
        runs: Vec::new(),
        range: IrRange {
            start: 0,
            end: 0,
            page,
        },
    }
}

fn ir_from_blocks(blocks: Vec<IrBlock>) -> DocumentIr {
    DocumentIr {
        schema_version: IR_SCHEMA_VERSION,
        metadata: DocumentMetadata {
            title: None,
            section_count: 0,
            page_count: 1,
        },
        blocks,
        tokens: Vec::new(),
        rulings: Vec::new(),
    }
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn version_directory_parsing_matches_legacy_cases() {
    assert_eq!(parse_version_dir("05.01.01_60").as_deref(), Some("5.1.1"));
    assert_eq!(
        parse_version_dir("/deliver/etsi_gs/NFV-SEC/001_099/028/04.05.01_60/").as_deref(),
        Some("4.5.1")
    );
    assert_eq!(parse_version_dir("04.05.01").as_deref(), Some("4.5.1"));
    assert_eq!(parse_version_dir("001_099"), None);
    assert_eq!(parse_version_dir("05.01.01_60.tmp"), None);
    assert_eq!(parse_version_dir("5.1.1"), None);
}

#[test]
fn constants_and_doc_metadata_are_exact() {
    assert_eq!(FETCH_TIMEOUT, 60);
    assert_eq!(FETCH_RETRIES, 3);
    assert_eq!(FETCH_BACKOFF, 1.0);
    assert_eq!(RETRYABLE_HTTP_CODES, &[408, 425, 429, 500, 502, 503, 504]);
    assert_eq!(NFV_SEC_SPECS[0], ("028", "Generic NFV-MANO"));
    assert_eq!(NFV_SEC_SPECS[1], ("029", "VIM"));
    assert_eq!(NFV_SEC_SPECS[2], ("030", "VNFM"));
    assert_eq!(NFV_SEC_SPECS[3], ("031", "NFVO"));

    let meta = doc_metadata("028", "5.1.1");
    assert_eq!(
        meta,
        EtsiDocMetadata {
            doc_number: "NFV-SEC-028".to_string(),
            doc_id: "NFV-SEC-028-5.1.1".to_string(),
            nf_name: "Generic NFV-MANO".to_string(),
            version: "5.1.1".to_string(),
        }
    );
    let meta = doc_metadata("029", "5.3.1");
    assert_eq!(meta.doc_number, "NFV-SEC-029");
    assert_eq!(meta.doc_id, "NFV-SEC-029-5.3.1");
    assert_eq!(meta.nf_name, "VIM");
    assert_eq!(meta.version, "5.3.1");
    assert_eq!(doc_metadata("999", "1.0.0").nf_name, "");
}

#[test]
fn deliver_listings_handle_uppercase_hrefs_numeric_sort_and_pdf_filter() {
    let listing = r#"
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/05.01.01_60/">05.01.01_60</A>
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/04.05.01_60/">04.05.01_60</A>
    <a href="/deliver/etsi_gs/NFV-SEC/001_099/028/04.05.01_60/">duplicate</a>
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/10.00.01_1/">10.00.01_1</A>
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/001_099/">001_099</A>
    "#;
    let mut urls = Vec::new();
    let versions = list_versions(
        "028",
        |url| {
            urls.push(url.to_string());
            Ok(listing.to_string())
        },
        DELIVER_BASE,
        DEFAULT_RANGE,
    )
    .unwrap();
    assert_eq!(
        versions,
        vec![
            ("04.05.01_60".to_string(), "4.5.1".to_string()),
            ("05.01.01_60".to_string(), "5.1.1".to_string()),
            ("10.00.01_1".to_string(), "10.0.1".to_string()),
        ]
    );
    assert_eq!(
        urls,
        vec!["https://www.etsi.org/deliver/etsi_gs/NFV-SEC/001_099/028/".to_string()]
    );

    let files_html = r#"
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/05.01.01_60/gs_nfv-sec028v050101p.PDF">pdf</A>
    <A HREF="/deliver/etsi_gs/NFV-SEC/001_099/028/05.01.01_60/readme.txt">txt</A>
    <a href="other.pdf">other</a>
    "#;
    let mut file_urls = Vec::new();
    let files = list_pdf_files(
        "028",
        "05.01.01_60",
        |url| {
            file_urls.push(url.to_string());
            Ok(files_html.to_string())
        },
        DELIVER_BASE,
        DEFAULT_RANGE,
    )
    .unwrap();
    assert_eq!(
        files,
        vec![
            "gs_nfv-sec028v050101p.PDF".to_string(),
            "other.pdf".to_string()
        ]
    );
    assert_eq!(
        file_urls,
        vec!["https://www.etsi.org/deliver/etsi_gs/NFV-SEC/001_099/028/05.01.01_60/".to_string()]
    );
}

struct FakeHttp {
    calls: RefCell<Vec<(String, Duration)>>,
    responses: RefCell<Vec<Result<Vec<u8>, FetchAttemptError>>>,
}

impl FakeHttp {
    fn new(responses: Vec<Result<Vec<u8>, FetchAttemptError>>) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            responses: RefCell::new(responses),
        }
    }
}

impl HttpFetch for FakeHttp {
    fn fetch(&self, url: &str, timeout: Duration) -> Result<Vec<u8>, FetchAttemptError> {
        self.calls.borrow_mut().push((url.to_string(), timeout));
        let mut responses = self.responses.borrow_mut();
        if responses.is_empty() {
            return Err(FetchAttemptError::non_retryable(
                "fake transport had no queued response",
            ));
        }
        responses.remove(0)
    }
}

#[test]
fn fetch_retries_transient_failures_with_exact_backoff_delays() {
    let fake = FakeHttp::new(vec![
        Err(FetchAttemptError::http_status(503, "Service Unavailable")),
        Err(FetchAttemptError::timeout(
            "TimeoutError: The read operation timed out",
        )),
        Ok(b"payload".to_vec()),
    ]);
    let delays = RefCell::new(Vec::new());
    let data = fetch_bytes_with(
        &fake,
        "https://example.test/listing",
        Duration::from_secs(7),
        3,
        0.5,
        |delay| delays.borrow_mut().push(delay),
    )
    .unwrap();
    assert_eq!(data, b"payload");
    let calls = fake.calls.borrow();
    assert_eq!(calls.len(), 3);
    assert!(calls
        .iter()
        .all(|(url, timeout)| url == "https://example.test/listing"
            && *timeout == Duration::from_secs(7)));
    assert_eq!(&*delays.borrow(), &[0.5, 1.0]);
}

#[test]
fn fetch_exhaustion_reports_url_attempts_and_last_error() {
    let timeout = || {
        Err(FetchAttemptError::timeout(
            "TimeoutError: The read operation timed out",
        ))
    };
    let fake = FakeHttp::new(vec![timeout(), timeout(), timeout()]);
    let delays = RefCell::new(Vec::new());
    let error = fetch_bytes_with(
        &fake,
        "https://example.test/listing",
        Duration::from_secs(5),
        2,
        0.5,
        |delay| delays.borrow_mut().push(delay),
    )
    .unwrap_err();
    assert_eq!(fake.calls.borrow().len(), 3);
    assert_eq!(&*delays.borrow(), &[0.5, 1.0]);
    let message = error.to_string();
    assert!(message.contains("https://example.test/listing"));
    assert!(message.contains("after 3 attempts"));
    assert!(message.contains("TimeoutError"));
    assert!(matches!(
        error,
        EtsiError::FetchExhausted { attempts: 3, .. }
    ));
}

#[test]
fn fetch_does_not_retry_non_retryable_http_404() {
    let fake = FakeHttp::new(vec![Err(FetchAttemptError::http_status(404, "Not Found"))]);
    let delays = RefCell::new(Vec::new());
    let error = fetch_bytes_with(
        &fake,
        "https://example.test/missing",
        Duration::from_secs(5),
        3,
        0.5,
        |delay| delays.borrow_mut().push(delay),
    )
    .unwrap_err();
    assert_eq!(fake.calls.borrow().len(), 1);
    assert!(delays.borrow().is_empty());
    let message = error.to_string();
    assert!(message.contains("https://example.test/missing"));
    assert!(message.contains("404"));
    assert!(matches!(error, EtsiError::Fetch { .. }));
}

#[test]
fn etsi_fixture_pdf_parses_headings_fields_tests_and_stops_at_annex() {
    let pdf = etsi_pdf_bytes();
    let filtered = etsi_pdf_to_parser_ir(&pdf).expect("PDF -> parser IR");
    let headings: Vec<(u8, &str)> = filtered
        .blocks
        .iter()
        .filter_map(|block| match block {
            IrBlock::Heading { level, text, .. } => Some((*level, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        headings,
        vec![
            (1, "4 Catalogue of security requirements"),
            (2, "4.1 Introduction"),
            (3, "4.2.2 Security functional requirements"),
            (4, "4.2.2.1 Verification of image integrity"),
            (5, "Annex A (informative): Generic VIM class description"),
        ]
    );
    let plain = filtered.plain_text();
    assert!(!plain.contains("ETSI GS NFV-SEC 029 V5.3.1 (2025-08)"));
    assert!(!plain.contains("Test case:"));
    assert!(!plain.contains("Procedure and execution steps:"));
    assert!(plain.contains(
        "Requirement Name: Verification of VM software image integrity and authenticity"
    ));
    assert!(plain.contains("Test Name: TC_VERIFY_IMAGE"));
    assert!(plain.contains("Execution Steps: 1) Execution of the verification tool."));

    let parsed = parse_etsi_pdf(&pdf, "NFV-SEC-029-5.3.1.md").expect("parse ETSI PDF");
    assert!(
        parsed.warnings.is_empty(),
        "unexpected parse warnings: {:?}",
        parsed.warnings
    );
    assert_eq!(parsed.document.sections.len(), 2);
    assert_eq!(parsed.document.sections[0].section_nr, "4.2.2");
    assert!(parsed.document.sections[0].testcases.is_empty());
    let section = &parsed.document.sections[1];
    assert_eq!(section.section_nr, "4.2.2.1");
    assert_eq!(section.section_title, "Verification of image integrity");
    assert_eq!(
        section.req_name,
        "Verification of VM software image integrity and authenticity"
    );
    assert_eq!(
        section.req_ref.trim(),
        "ETSI GS NFV-IFA 010 [2], clause 8.5"
    );
    assert_eq!(
        section.threat_refs.trim(),
        "ETSI GS NFV-SEC 028 [1], clause B.3.4.1"
    );
    assert_eq!(section.testcases.len(), 1);
    let testcase = &section.testcases[0];
    assert_eq!(testcase.test_name, "TC_VERIFY_IMAGE");
    assert_eq!(testcase.purpose.trim(), "To test image verification.");
    assert_eq!(
        testcase.exec_steps.trim(),
        "1) Execution of the verification tool."
    );
    assert_eq!(testcase.exp_results.trim(), "The image is verified.");
    assert_eq!(testcase.evidence_form.trim(), "Screenshot.");
}

#[test]
fn ingest_fixture_pdf_into_database_and_skip_existing_doc() {
    let pdf = etsi_pdf_bytes();
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");

    let first = ingest_etsi_pdf(&db, &pdf, "029", "5.3.1").expect("first ingest");
    assert_eq!(first.metadata, doc_metadata("029", "5.3.1"));
    assert_eq!(first.new_tests, 1);
    assert_eq!(first.parsed_tests, 1);
    assert!(!first.existing_doc);
    assert_eq!(first.outcome.total_tests, 1);
    assert!(first.logs.iter().any(|line| line.contains("New Document")));

    let conn = Connection::open(&db).expect("open db");
    let doc_row: (String, String, String, i64, i64, i64) = conn
        .query_row(
            "SELECT doc_id, doc_number, nf_name, release, mid_v, min_v FROM doc",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        doc_row,
        (
            "NFV-SEC-029-5.3.1".to_string(),
            "NFV-SEC-029".to_string(),
            "VIM".to_string(),
            5,
            3,
            1
        )
    );
    let test_row: (String, String, String, String, String, String, String) = conn
        .query_row(
            "SELECT test_name, section_nr, req_name, threat_refs, exec_steps, exp_results, evidence_form FROM test",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(test_row.0, "TC_VERIFY_IMAGE");
    assert_eq!(test_row.1, "4.2.2.1");
    assert_eq!(
        test_row.2,
        "Verification of VM software image integrity and authenticity"
    );
    assert_eq!(test_row.3.trim(), "ETSI GS NFV-SEC 028 [1], clause B.3.4.1");
    assert_eq!(test_row.4.trim(), "1) Execution of the verification tool.");
    assert_eq!(test_row.5.trim(), "The image is verified.");
    assert_eq!(test_row.6.trim(), "Screenshot.");
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 1);
    drop(conn);

    let second = ingest_etsi_pdf(&db, &pdf, "029", "5.3.1").expect("second ingest");
    assert!(second.existing_doc);
    assert_eq!(second.new_tests, 0);
    assert_eq!(second.outcome.new_tests, 0);
    let conn = Connection::open(&db).expect("reopen db");
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 1);
}

#[test]
fn ingest_accepts_connection_targets_and_rejects_invalid_metadata_or_pdf() {
    let pdf = etsi_pdf_bytes();
    let conn = glue_core::db::open_in_memory().expect("memory db");
    let outcome = ingest_etsi_pdf(&conn, &pdf, "029", "5.3.1").expect("conn ingest");
    assert_eq!(outcome.new_tests, 1);
    assert_eq!(count(&conn, "doc"), 1);

    let mut mutable = glue_core::db::open_in_memory().expect("memory db");
    let outcome = ingest_etsi_pdf(&mut mutable, &pdf, "030", "5.1.1").expect("mut conn ingest");
    assert_eq!(outcome.metadata.doc_number, "NFV-SEC-030");
    assert_eq!(outcome.metadata.nf_name, "VNFM");
    assert_eq!(count(&mutable, "doc"), 1);

    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");
    assert!(matches!(
        ingest_etsi_pdf(&db, &pdf, "999", "5.3.1"),
        Err(EtsiError::UnknownSpec(spec)) if spec == "999"
    ));
    assert!(matches!(
        ingest_etsi_pdf(&db, &pdf, "029", "5.3"),
        Err(EtsiError::InvalidVersion(version)) if version == "5.3"
    ));
    assert!(matches!(
        ingest_etsi_pdf(&db, b"not a pdf", "029", "5.3.1"),
        Err(EtsiError::Ir(_))
    ));
    assert!(!db.exists());
}

#[test]
fn etsi_ir_transform_handles_direct_ir_golden_and_legacy_layout_rules() {
    let golden = etsi_fixture_ir();
    let filtered = etsi_ir_to_parser_ir(&golden);
    let parsed = parse_etsi_ir(&golden, "NFV-SEC-029-5.3.1.md");
    assert!(parsed.warnings.is_empty());
    assert_eq!(parsed.document.sections.len(), 2);
    let section = &parsed.document.sections[1];
    assert_eq!(section.section_nr, "4.2.2.1");
    assert_eq!(
        section.req_name,
        "Verification of VM software image integrity and authenticity"
    );
    assert_eq!(section.testcases[0].test_name, "TC_VERIFY_IMAGE");
    assert_eq!(section.testcases[0].evidence_form.trim(), "Screenshot.");
    assert!(filtered
        .blocks
        .iter()
        .any(|block| matches!(block, IrBlock::Heading { level: 5, text, .. } if text.starts_with("Annex"))));

    let mut ir = ir_from_blocks(vec![
        paragraph("ETSI GS NFV-SEC 029 V5.3.1 (2025-08)", 1),
        heading(1, "4", 1),
        IrBlock::PageBreak { page: 2 },
        heading(1, "Catalogue of security requirements", 2),
        heading(2, "4.1 Introduction", 2),
        paragraph("ETSI GS NFV-SEC 029 V5.3.1 (2025-08)", 2),
        heading(4, "4.2.2.1 Verification of image integrity", 2),
        paragraph("Requirement Name: Verification of VM software image", 2),
        paragraph("integrity and authenticity", 2),
        paragraph(
            "Requirement Reference: ETSI GS NFV-IFA 010 [2], clause 8.5",
            2,
        ),
        paragraph(
            "Threat Reference: ETSI GS NFV-SEC 028 [1], clause B.3.4.1",
            2,
        ),
        paragraph("Test case:", 2),
        paragraph("Test Name: TC_SYNTH", 2),
        paragraph("Purpose: To test synthetic ingestion.", 2),
        paragraph("Procedure and execution steps:", 2),
        paragraph("Pre-Conditions: A valid image is available.", 2),
        paragraph("Execution Steps: 1)", 2),
        paragraph("Execution of the verification tool.", 2),
        paragraph("Expected Results: The image is verified.", 2),
        paragraph("Expected format of evidence: Screenshot.", 2),
        heading(2, "Annex A (informative): Generic VIM class description", 2),
        paragraph("Annex body must not be parsed.", 2),
    ]);
    ir.tokens.push(PositionedToken {
        text: "ETSI GS NFV-SEC 029 V5.3.1 (2025-08)".to_string(),
        x: 72.0,
        y: 798.2,
        width: 162.0,
        height: 9.0,
        page: 2,
        font: Some("Helvetica-Bold".to_string()),
        font_size: Some(9.0),
        mark: None,
    });

    let filtered = etsi_ir_to_parser_ir(&ir);
    let headings: Vec<(u8, &str)> = filtered
        .blocks
        .iter()
        .filter_map(|block| match block {
            IrBlock::Heading { level, text, .. } => Some((*level, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        headings,
        vec![
            (1, "4 Catalogue of security requirements"),
            (2, "4.1 Introduction"),
            (4, "4.2.2.1 Verification of image integrity"),
            (5, "Annex A (informative): Generic VIM class description"),
        ]
    );
    let plain = filtered.plain_text();
    assert!(!plain.contains("ETSI GS NFV-SEC 029 V5.3.1"));
    assert!(!plain.contains("Test case:"));
    assert!(!plain.contains("Procedure and execution steps:"));
    assert!(!plain.contains("Annex body must not be parsed."));
    assert!(plain.contains(
        "Requirement Name: Verification of VM software image integrity and authenticity"
    ));
    assert!(plain.contains("Test Name: TC_SYNTH"));
    assert!(plain.contains("Execution Steps: 1) Execution of the verification tool."));
    assert!(matches!(
        filtered.blocks.last(),
        Some(IrBlock::Heading { level: 5, text, .. })
            if text.starts_with("Annex A (informative)")
    ));

    let parsed = parse_etsi_ir(&ir, "NFV-SEC-029-5.3.1.md");
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    assert_eq!(parsed.document.sections.len(), 1);
    let section = &parsed.document.sections[0];
    assert_eq!(section.section_nr, "4.2.2.1");
    assert_eq!(
        section.req_name,
        "Verification of VM software image integrity and authenticity"
    );
    let testcase = &section.testcases[0];
    assert_eq!(testcase.test_name, "TC_SYNTH");
    assert_eq!(
        testcase.exec_steps.trim(),
        "1) Execution of the verification tool."
    );
    assert_eq!(testcase.evidence_form.trim(), "Screenshot.");

    let labels_ir = ir_from_blocks(vec![
        heading(4, "4.2.1 Title", 1),
        paragraph("requirement name: Lower case label", 1),
        paragraph("purpose Without colon value", 1),
    ]);
    let filtered_labels = etsi_ir_to_parser_ir(&labels_ir);
    let texts: Vec<&str> = filtered_labels
        .blocks
        .iter()
        .filter_map(|block| match block {
            IrBlock::Paragraph { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            "requirement name: Lower case label",
            "purpose: Without colon value"
        ]
    );
}

#[derive(Clone, Default)]
struct FakeNet {
    listings: Rc<RefCell<HashMap<String, String>>>,
    pdfs: Rc<RefCell<HashMap<String, Vec<u8>>>>,
    text_calls: Rc<RefCell<Vec<String>>>,
    pdf_calls: Rc<RefCell<Vec<String>>>,
}

impl FakeNet {
    fn set_listing(&self, url: impl Into<String>, html: impl Into<String>) {
        self.listings.borrow_mut().insert(url.into(), html.into());
    }

    fn set_pdf(&self, url: impl Into<String>, bytes: impl Into<Vec<u8>>) {
        self.pdfs.borrow_mut().insert(url.into(), bytes.into());
    }

    fn text_fetcher(&self) -> impl FnMut(&str) -> Result<String, EtsiError> {
        let listings = self.listings.clone();
        let calls = self.text_calls.clone();
        move |url| {
            calls.borrow_mut().push(url.to_string());
            listings
                .borrow()
                .get(url)
                .cloned()
                .ok_or_else(|| EtsiError::Fetch {
                    url: url.to_string(),
                    reason: "unexpected listing URL in fake".to_string(),
                })
        }
    }

    fn bytes_fetcher(&self) -> impl FnMut(&str) -> Result<Vec<u8>, EtsiError> {
        let pdfs = self.pdfs.clone();
        let calls = self.pdf_calls.clone();
        move |url| {
            calls.borrow_mut().push(url.to_string());
            pdfs.borrow()
                .get(url)
                .cloned()
                .ok_or_else(|| EtsiError::Fetch {
                    url: url.to_string(),
                    reason: "unexpected PDF URL in fake".to_string(),
                })
        }
    }
}

fn spec_base(spec: &str) -> String {
    DELIVER_BASE
        .replace("{rng}", DEFAULT_RANGE)
        .replace("{number}", spec)
}

fn version_url(spec: &str, version_dir: &str) -> String {
    format!("{}{version_dir}/", spec_base(spec))
}

fn pdf_url(spec: &str, version_dir: &str, pdf_name: &str) -> String {
    format!("{}{version_dir}/{pdf_name}", spec_base(spec))
}

fn fixture_net_029() -> FakeNet {
    let net = FakeNet::default();
    let pdf = etsi_pdf_bytes();
    net.set_listing(
        spec_base("029"),
        r#"
        <A HREF="05.03.01_60/">05.03.01_60</A>
        <A HREF="04.05.01_60/">04.05.01_60</A>
        "#,
    );
    net.set_listing(
        version_url("029", "04.05.01_60"),
        r#"
        <A HREF="aaa.pdf">fallback</A>
        <A HREF="gs nfv-sec029v040501p.pdf">preferred with space</A>
        "#,
    );
    net.set_listing(
        version_url("029", "05.03.01_60"),
        r#"
        <A HREF="zzz.pdf">fallback</A>
        <A HREF="GS_NFV-SEC029V050301P.PDF">preferred uppercase</A>
        "#,
    );
    net.set_pdf(
        pdf_url("029", "04.05.01_60", "gs nfv-sec029v040501p.pdf"),
        pdf.clone(),
    );
    net.set_pdf(
        pdf_url("029", "05.03.01_60", "GS_NFV-SEC029V050301P.PDF"),
        pdf,
    );
    net
}

#[test]
fn batch_ingest_caches_pdf_and_reuses_latest_only_selection() {
    let net = fixture_net_029();
    let dir = tempdir().expect("tempdir");
    let cache = dir.path().join("cache");
    let db = dir.path().join("scas.db");

    let first = ingest_spec(
        &db,
        "029",
        net.text_fetcher(),
        net.bytes_fetcher(),
        Some(&cache),
        true,
    )
    .expect("latest ingest");
    assert_eq!(first.versions_found, 2);
    assert_eq!(first.editions.len(), 1);
    let edition = &first.editions[0];
    assert_eq!(edition.version, "5.3.1");
    assert_eq!(edition.version_dir, "05.03.01_60");
    assert_eq!(
        edition.pdf_name.as_deref(),
        Some("GS_NFV-SEC029V050301P.PDF")
    );
    assert_eq!(edition.status, EtsiEditionStatus::Ingested);
    assert!(edition.downloaded);
    assert!(!edition.cached);
    assert_eq!(edition.new_tests, 1);
    assert!(!edition.existing_doc);
    assert_eq!(first.new_tests, 1);
    assert!(first.errors.is_empty());
    assert_eq!(net.pdf_calls.borrow().len(), 1);
    assert_eq!(
        net.pdf_calls.borrow()[0],
        pdf_url("029", "05.03.01_60", "GS_NFV-SEC029V050301P.PDF")
    );

    let cache_file = cache.join("GS_NFV-SEC029V050301P.PDF");
    assert_eq!(fs::read(&cache_file).unwrap(), etsi_pdf_bytes());
    assert!(!cache.join("GS_NFV-SEC029V050301P.PDF.tmp").exists());
    assert!(!cache.join("zzz.pdf").exists());

    let second = ingest_spec(
        &db,
        "029",
        net.text_fetcher(),
        net.bytes_fetcher(),
        Some(&cache),
        true,
    )
    .expect("cached ingest");
    assert_eq!(second.editions.len(), 1);
    let edition = &second.editions[0];
    assert!(edition.cached);
    assert!(!edition.downloaded);
    assert_eq!(edition.status, EtsiEditionStatus::Ingested);
    assert!(edition.existing_doc);
    assert_eq!(edition.new_tests, 0);
    assert_eq!(second.new_tests, 0);
    assert_eq!(net.pdf_calls.borrow().len(), 1, "cache should avoid fetch");

    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "doc"), 1);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 1);
}

#[test]
fn batch_ingest_all_versions_selects_preferred_pdfs_and_empty_cache_refetches() {
    let net = fixture_net_029();
    let dir = tempdir().expect("tempdir");
    let cache = dir.path().join("cache");
    let db = dir.path().join("scas.db");

    let outcome = ingest_spec(
        &db,
        "029",
        net.text_fetcher(),
        net.bytes_fetcher(),
        Some(&cache),
        false,
    )
    .expect("all versions ingest");
    let versions: Vec<&str> = outcome
        .editions
        .iter()
        .map(|edition| edition.version.as_str())
        .collect();
    assert_eq!(versions, vec!["4.5.1", "5.3.1"]);
    let pdf_names: Vec<&str> = outcome
        .editions
        .iter()
        .filter_map(|edition| edition.pdf_name.as_deref())
        .collect();
    assert_eq!(
        pdf_names,
        vec!["gs nfv-sec029v040501p.pdf", "GS_NFV-SEC029V050301P.PDF"]
    );
    assert!(outcome
        .editions
        .iter()
        .all(|edition| edition.status == EtsiEditionStatus::Ingested));
    // Both editions share identical fixture test content, so S3-02's MD5
    // test id deduplication keeps one test row while linking both documents.
    assert_eq!(outcome.new_tests, 1);
    assert_eq!(net.pdf_calls.borrow().len(), 2);
    assert_eq!(
        fs::read(cache.join("gs nfv-sec029v040501p.pdf")).unwrap(),
        etsi_pdf_bytes()
    );

    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "doc"), 2);
    assert_eq!(count(&conn, "test"), 1);
    assert_eq!(count(&conn, "test_to_doc"), 2);
    drop(conn);

    // An existing but empty cache file is ignored and refetched.
    let empty_cache = tempdir().expect("empty cache dir");
    let empty_file = empty_cache.path().join("GS_NFV-SEC029V050301P.PDF");
    fs::write(&empty_file, b"").unwrap();
    let fresh_db = empty_cache.path().join("scas.db");
    let before = net.pdf_calls.borrow().len();
    let outcome = ingest_spec(
        &fresh_db,
        "029",
        net.text_fetcher(),
        net.bytes_fetcher(),
        Some(empty_cache.path()),
        true,
    )
    .expect("refetch empty cache");
    assert!(outcome.editions[0].downloaded);
    assert!(!outcome.editions[0].cached);
    assert_eq!(net.pdf_calls.borrow().len(), before + 1);
    assert_eq!(fs::read(&empty_file).unwrap(), etsi_pdf_bytes());
}

#[test]
fn batch_ingest_collects_missing_versions_and_missing_pdf_warnings() {
    let net = FakeNet::default();
    net.set_listing(spec_base("028"), "<A HREF=\"001_099/\">range</A>");
    net.set_listing(spec_base("030"), "<A HREF=\"05.01.01_60/\">05.01.01_60</A>");
    net.set_listing(
        version_url("030", "05.01.01_60"),
        "<A HREF=\"readme.txt\">no pdf</A>",
    );
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");

    let missing_versions = ingest_spec(
        &db,
        "028",
        net.text_fetcher(),
        net.bytes_fetcher(),
        None,
        false,
    )
    .expect("no versions");
    assert_eq!(missing_versions.versions_found, 0);
    assert!(missing_versions.editions.is_empty());
    assert!(missing_versions
        .warnings
        .iter()
        .any(|warning| warning == "NFV-SEC 028: no versions found on the deliver server"));

    let missing_pdf = ingest_spec(
        &db,
        "030",
        net.text_fetcher(),
        net.bytes_fetcher(),
        None,
        false,
    )
    .expect("no pdf");
    assert_eq!(missing_pdf.versions_found, 1);
    assert_eq!(missing_pdf.editions.len(), 1);
    assert_eq!(
        missing_pdf.editions[0].status,
        EtsiEditionStatus::MissingPdf
    );
    assert_eq!(missing_pdf.editions[0].pdf_name, None);
    assert!(missing_pdf.editions[0]
        .warnings
        .iter()
        .any(|warning| warning == "NFV-SEC 030 5.1.1: no PDF found"));
    assert!(missing_pdf.editions[0].error.is_none());
    assert!(net.pdf_calls.borrow().is_empty());
}

#[test]
fn batch_ingest_logs_per_edition_failure_and_continues() {
    let net = FakeNet::default();
    let pdf = etsi_pdf_bytes();
    net.set_listing(
        spec_base("031"),
        r#"
        <A HREF="04.01.01_60/">04.01.01_60</A>
        <A HREF="05.01.01_60/">05.01.01_60</A>
        "#,
    );
    net.set_listing(
        version_url("031", "04.01.01_60"),
        "<A HREF=\"gs_nfv-sec031v040101p.pdf\">04</A>",
    );
    net.set_listing(
        version_url("031", "05.01.01_60"),
        "<A HREF=\"gs_nfv-sec031v050101p.pdf\">05</A>",
    );
    net.set_pdf(
        pdf_url("031", "04.01.01_60", "gs_nfv-sec031v040101p.pdf"),
        b"not a pdf".to_vec(),
    );
    net.set_pdf(
        pdf_url("031", "05.01.01_60", "gs_nfv-sec031v050101p.pdf"),
        pdf,
    );
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");

    let outcome = ingest_spec(
        &db,
        "031",
        net.text_fetcher(),
        net.bytes_fetcher(),
        None,
        false,
    )
    .expect("batch with bad edition");
    assert_eq!(outcome.editions.len(), 2);
    let failed = &outcome.editions[0];
    assert_eq!(failed.version, "4.1.1");
    assert_eq!(failed.status, EtsiEditionStatus::Failed);
    assert!(failed.outcome.is_none());
    assert_eq!(failed.new_tests, 0);
    let error = failed.error.as_deref().expect("failure error");
    assert!(error.contains("NFV-SEC 031 4.1.1: ingestion failed"));
    assert!(failed.logs.iter().any(|line| line == error));

    let succeeded = &outcome.editions[1];
    assert_eq!(succeeded.version, "5.1.1");
    assert_eq!(succeeded.status, EtsiEditionStatus::Ingested);
    assert_eq!(succeeded.new_tests, 1);
    assert_eq!(outcome.new_tests, 1);
    assert_eq!(outcome.errors.len(), 1);
    assert_eq!(outcome.errors[0], error.to_string());
    assert!(outcome
        .logs
        .iter()
        .any(|line| line.contains("NFV-SEC 031 5.1.1 -> NFV-SEC-031-5.1.1")));

    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "doc"), 1);
    let doc_number: String = conn
        .query_row("SELECT doc_number FROM doc", [], |row| row.get(0))
        .unwrap();
    assert_eq!(doc_number, "NFV-SEC-031");
}

#[test]
fn batch_ingest_selected_specs_and_unknown_spec_error() {
    let net = FakeNet::default();
    for spec in ["028", "029", "030", "031"] {
        net.set_listing(spec_base(spec), "");
    }
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");

    let subset = ingest_etsi(
        &db,
        &["029"],
        net.text_fetcher(),
        net.bytes_fetcher(),
        None,
        false,
    )
    .expect("subset ingest");
    assert_eq!(subset.results.len(), 1);
    assert_eq!(subset.results[0].spec, "029");
    assert_eq!(net.text_calls.borrow().len(), 1);
    assert!(net.text_calls.borrow()[0].contains("/029/"));

    let before_calls = net.text_calls.borrow().len();
    let unknown = ingest_etsi(
        &db,
        &["029", "999"],
        net.text_fetcher(),
        net.bytes_fetcher(),
        None,
        false,
    );
    assert!(matches!(
        unknown,
        Err(EtsiError::UnknownSpec(spec)) if spec == "999"
    ));
    assert_eq!(net.text_calls.borrow().len(), before_calls);
    assert!(matches!(
        ingest_spec(
            &db,
            "999",
            net.text_fetcher(),
            net.bytes_fetcher(),
            None,
            false
        ),
        Err(EtsiError::UnknownSpec(_))
    ));

    let all = ingest_etsi(
        &db,
        &[],
        net.text_fetcher(),
        net.bytes_fetcher(),
        None,
        false,
    )
    .expect("default all specs");
    let specs: Vec<&str> = all
        .results
        .iter()
        .map(|result| result.spec.as_str())
        .collect();
    assert_eq!(specs, vec!["028", "029", "030", "031"]);
    assert!(all.warnings.len() == 4);
    assert!(all.errors.is_empty());
    assert_eq!(all.new_tests, 0);
    assert!(net.pdf_calls.borrow().is_empty());
}
