//! Offline tests for SCAS typed operations, AIS report update, archive
//! download helper and runtime submission (S3-10).

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glue_core::task::SubmitOutcome;
use glue_core::ResourceLock;
use glue_scas::control::{LogLevel, ScasControlStore};
use glue_scas::doc_convert::{DocConvertError, DocxConverter};
use glue_scas::etsi::EtsiError;
use glue_scas::nesas::{NewSource, ReportOptions};
use glue_scas::operations::{
    ais_report_update, append_operation_logs, blob_variant_url, download_pdf_with,
    download_scas_archives, ensure_pdf_with, run_etsi_ingest, run_report, run_scas_update,
    run_zip_ingest, run_zip_ingest_dir, AisReportUpdateOptions, ArchiveDownloadOptions,
    ArchiveFetchStatus, EtsiFetchSource, EtsiRunOptions, OperationLog, PdfFetchError, PdfFetcher,
    ReportRunOptions, ScasArchiveSource, ScasOpsError, ScasRuntime, ScasUpdateOptions,
    ZipIngestTarget, ZipRunOptions, AIS_PDF_FILENAME, AIS_URL, LATEST_JSON_FILENAME,
    LATEST_MARKDOWN_FILENAME, SCAS_DATABASE_RESOURCE, VERZEICHNISSE_FILENAME, VERZ_URL,
};
use glue_scas::status::ScasPaths;
use rusqlite::{params, Connection};
use serde_json::Value;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

#[path = "support/ir_fixtures.rs"]
#[allow(dead_code)]
mod ir_fixtures;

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

// --------------------------------------------------------------------------
// Synthetic document/DB helpers
// --------------------------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir")
}

fn create_db(path: &Path) -> Connection {
    let conn = Connection::open(path).expect("open db");
    conn.execute_batch(CORE_SCHEMA).expect("core schema");
    conn
}

fn add_doc(conn: &Connection, doc_id: &str, doc_number: &str, release: i64, mid: i64, mini: i64) {
    conn.execute(
        "INSERT INTO doc VALUES(?1,?2,?3,?4,?5,?6)",
        params![doc_id, doc_number, "FictionalNF", release, mid, mini],
    )
    .expect("insert doc");
}

fn add_test(
    conn: &Connection,
    test_id: &str,
    doc_id: &str,
    section_nr: &str,
    test_name: &str,
    purpose: &str,
) {
    conn.execute(
        "INSERT INTO test VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        params![
            test_id,
            section_nr,
            "Title",
            "",
            test_name,
            "Req",
            "TS 33.999",
            "desc",
            purpose,
            "None.",
            "Do it.",
            "Works.",
            "Shot."
        ],
    )
    .expect("insert test");
    conn.execute(
        "INSERT INTO test_to_doc VALUES(?1,?2)",
        params![doc_id, test_id],
    )
    .expect("insert test_to_doc");
}

fn create_report_db(path: &Path) {
    let conn = create_db(path);
    add_doc(&conn, "33999-j10", "33999", 19, 1, 0);
    add_doc(&conn, "33999-j20", "33999", 19, 2, 0);
    add_test(
        &conn,
        "t-old-fancy",
        "33999-j10",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the old thing works and the",
    );
    add_test(
        &conn,
        "t-new-fancy",
        "33999-j20",
        "4.2.9.1",
        "TC_FANCY",
        "Verify the extra thing helps.",
    );
    add_test(
        &conn,
        "t-old-other",
        "33999-j10",
        "4.2.9.2",
        "TC_OTHER",
        "Verify the other old thing.",
    );
    add_test(
        &conn,
        "t-new-other",
        "33999-j20",
        "4.2.9.2",
        "TC_OTHER",
        "Verify the other old thing.",
    );
}

fn pdf_text(y: f64, text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    format!("BT /F3 11 Tf 1 0 0 1 72 {y} Tm ({escaped}) Tj ET\n")
}

fn filler_pages(label: &str) -> Vec<String> {
    let mut pages = Vec::new();
    for page in 0..28 {
        let mut content = String::new();
        for line in 0..4 {
            content.push_str(&pdf_text(
                800.0 - (line as f64) * 40.0,
                &format!(
                    "{label} filler page {page}-{line} lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor incididunt ut labore"
                ),
            ));
        }
        pages.push(content);
    }
    pages
}

fn raise_pdf_size(pages: &mut Vec<String>) {
    let mut extra = filler_pages("padding");
    pages.append(&mut extra);
}

fn ais_pdf_bytes() -> Vec<u8> {
    let mut content = String::new();
    let lines = [
        "AIS-N2 Version 9.9 vom 01.01.2030",
        "2.3 SCAS refinements",
        "2.3.1 TS 33.999 (Fictional)",
        "2.3.1.1 Refinement ID R_33.999_4.2.9.1",
        "Section 4.2.9.1 Fancy things",
        "Valid as of SCAS version: 19.1.0",
        "Test Name: TC_FANCY",
        "Purpose:",
        "Verify the old thing works and the extra thing helps.",
        "Pre-Conditions: None.",
        "Execution Steps: 1) Do the step.",
        "Expected Results: It works.",
        "Expected format of evidence: Screenshot.",
        "2.3.1.2 Refinement ID R_33.999_4.2.9.2",
        "Section 4.2.9.2 Other things",
        "Valid as of SCAS version: 19.1.0",
        "Test Name: TC_OTHER",
        "Purpose:",
        "Verify the other old thing.",
        "Execution Steps: 1) Do other step.",
        "2.4 Definitionen des Evaluierungsprozesses",
    ];
    let mut y = 800.0;
    for line in lines {
        content.push_str(&pdf_text(y, line));
        y -= 18.0;
    }
    let mut pages = vec![content];
    raise_pdf_size(&mut pages);
    ir_fixtures::raw_pdf_bytes(&pages)
}

fn verz_pdf_bytes() -> Vec<u8> {
    let mut content = String::new();
    let lines = [
        "3.1.2.5.5 VB-Produkte.PD Technische Spezifikationen, SCAS-Tests",
        "TS 33.999 Fictional SCAS 19.1.0 https://www.3gpp.org/ftp/Specs/archive/33_series/33.999",
        "3.1.3 Verzeichnis",
    ];
    let mut y = 790.0;
    for line in lines {
        content.push_str(&pdf_text(y, line));
        y -= 24.0;
    }
    let mut pages = vec![content];
    raise_pdf_size(&mut pages);
    ir_fixtures::raw_pdf_bytes(&pages)
}

fn padded_marker_pdf(tag: &str) -> Vec<u8> {
    let mut bytes = format!("%PDF-1.4\n{tag}\n").into_bytes();
    bytes.resize(10_500, b'x');
    bytes
}

fn zip_options() -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(DateTime::default())
}

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        writer
            .start_file(*name, zip_options())
            .expect("start zip member");
        writer.write_all(data).expect("write zip member");
    }
    writer.finish().expect("finish zip").into_inner()
}

fn synthetic_docx(test_name: &str) -> Vec<u8> {
    let document_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading3"/></w:pPr>
      <w:r><w:t>4.2.1 Integrity verification</w:t></w:r>
    </w:p>
    <w:p><w:r><w:t>Requirement Name: Integrity verification</w:t></w:r></w:p>
    <w:p><w:r><w:t>Requirement Reference: TS 33.117 [1], clause 4.2</w:t></w:r></w:p>
    <w:p><w:r><w:t>Requirement Description: Verify integrity.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Threat References: Threat A</w:t></w:r></w:p>
    <w:p><w:r><w:t>Test Name: {test_name}</w:t></w:r></w:p>
    <w:p><w:r><w:t>Purpose: Verify the check.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Pre-Conditions: Device ready.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Execution Steps: 1) Run the check.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Expected Results: The check passes.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Expected format of evidence: Screenshot</w:t></w:r></w:p>
    <w:p><w:r><w:t>## End</w:t></w:r></w:p>
  </w:body>
</w:document>
"#
    );
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
</Types>
"#;
    zip_bytes(&[
        ("[Content_Types].xml", content_types.as_bytes()),
        ("word/document.xml", document_xml.as_bytes()),
    ])
}

fn write_synthetic_zip(path: &Path) {
    let docx = synthetic_docx("TC_INTEGRITY");
    fs::write(path, zip_bytes(&[("s3i260772.docx", docx.as_slice())]))
        .expect("write synthetic zip");
}

fn assert_no_tmp(path: &Path) {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    assert!(
        !PathBuf::from(name).exists(),
        "unexpected temp file next to {}",
        path.display()
    );
}

// --------------------------------------------------------------------------
// Report operation
// --------------------------------------------------------------------------

#[test]
fn report_operation_writes_markdown_and_json_with_trailing_newline() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    create_report_db(&db_path);
    let old_verz = dir.path().join("old.csv");
    fs::write(
        &old_verz,
        "spec,version\nTS 33.999,19.1.0\nTS 23.501,19.0.0\n",
    )
    .expect("write old verz");

    let out = dir.path().join("out").join("report.md");
    let json_path = dir.path().join("out").join("report.json");
    let lookup_calls = Arc::new(Mutex::new(Vec::new()));
    let calls_clone = Arc::clone(&lookup_calls);
    let lookup = Arc::new(move |spec: &str| -> Result<Option<String>, String> {
        calls_clone.lock().unwrap().push(spec.to_owned());
        Ok(if spec == "23.501" {
            Some("20.3.0".to_owned())
        } else {
            None
        })
    });
    let options = ReportRunOptions {
        report: ReportOptions {
            verz_old_path: old_verz,
            generated_at: Some("test".to_owned()),
            ..ReportOptions::default()
        },
        out_path: out.clone(),
        json_path: Some(json_path.clone()),
        check_latest: true,
        latest_lookup: Some(lookup),
        oneshot: None,
    };
    let outcome = run_report(&db_path, &options).expect("run report");
    assert_eq!(outcome.markdown_path, out);
    assert_eq!(outcome.json_path.as_deref(), Some(json_path.as_path()));
    assert_eq!(outcome.refinement_count, 0);
    assert_eq!(outcome.spec_count, 2);
    assert_eq!(
        lookup_calls.lock().unwrap().as_slice(),
        ["23.501"],
        "DB-backed TS 33.999 must not be looked up"
    );
    assert_eq!(outcome.warning_count, outcome.warnings.len());
    assert!(outcome
        .logs
        .iter()
        .any(|log| log.level == LogLevel::Info && log.message.contains("wrote")));

    let markdown = fs::read_to_string(&out).expect("read markdown");
    assert!(markdown.contains("# BSI NESAS SCAS baseline update report"));
    assert!(markdown.contains("TS 23.501") && markdown.contains("20.3.0"));
    assert!(markdown.contains("TS 33.999"));

    let json_text = fs::read_to_string(&json_path).expect("read json");
    assert!(
        json_text.ends_with('\n'),
        "CLI JSON must end with a newline"
    );
    assert!(json_text.contains("\n  \"generated_at\": \"test\""));
    let data: Value = serde_json::from_str(&json_text).expect("parse json");
    assert_eq!(data["generated_at"], "test");
    let specs = data["specs"].as_array().expect("specs array");
    let non_db = specs
        .iter()
        .find(|spec| spec["key"] == "TS 23.501")
        .expect("TS 23.501 row");
    assert_eq!(non_db["new_ver"], "20.3.0");

    // check_latest disabled: injected lookup must not be called and no
    // archive warning appears.
    let calls_clone = Arc::clone(&lookup_calls);
    let timeout_lookup = Arc::new(move |spec: &str| -> Result<Option<String>, String> {
        calls_clone.lock().unwrap().push(spec.to_owned());
        Err("must not be called".to_owned())
    });
    let disabled = ReportRunOptions {
        report: ReportOptions {
            verz_old_path: dir.path().join("old.csv"),
            generated_at: Some("test".to_owned()),
            ..ReportOptions::default()
        },
        out_path: dir.path().join("disabled.md"),
        json_path: None,
        check_latest: false,
        latest_lookup: Some(timeout_lookup),
        oneshot: None,
    };
    let outcome = run_report(&db_path, &disabled).expect("report without lookup");
    assert_eq!(lookup_calls.lock().unwrap().as_slice(), ["23.501"]);
    assert_eq!(outcome.warning_count, 1);
    assert!(outcome
        .warnings
        .iter()
        .any(|warning| warning.contains("No AIS N2 refinements ingested")));
    let markdown = fs::read_to_string(&disabled.out_path).expect("read disabled markdown");
    assert!(markdown.contains("| TS 23.501 | 19.0.0 | - |"));
    assert!(!markdown.contains("latest published version"));
}

// --------------------------------------------------------------------------
// AIS PDF download / snapshot semantics
// --------------------------------------------------------------------------

struct FakePdfFetcher {
    responses: HashMap<String, Result<Vec<u8>, String>>,
    calls: Mutex<Vec<String>>,
}

impl FakePdfFetcher {
    fn new(responses: impl IntoIterator<Item = (String, Result<Vec<u8>, String>)>) -> Self {
        Self {
            responses: responses.into_iter().collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl PdfFetcher for FakePdfFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, PdfFetchError> {
        self.calls.lock().unwrap().push(url.to_owned());
        match self.responses.get(url) {
            Some(Ok(bytes)) => Ok(bytes.clone()),
            Some(Err(message)) => Err(PdfFetchError::message(message.clone())),
            None => Err(PdfFetchError::message(format!("unexpected URL {url}"))),
        }
    }
}

#[test]
fn download_pdf_hashes_changes_destination_and_removes_temp_without_changes() {
    let dir = tempdir().expect("tempdir");
    let dest = dir.path().join("ais").join(AIS_PDF_FILENAME);
    let pdf_a = padded_marker_pdf("A");
    let pdf_b = padded_marker_pdf("B");
    let fetcher = FakePdfFetcher::new([
        ("https://example.test/a.pdf".to_owned(), Ok(pdf_a.clone())),
        ("https://example.test/b.pdf".to_owned(), Ok(pdf_b.clone())),
    ]);

    let first = download_pdf_with(&fetcher, "https://example.test/a.pdf", &dest).expect("download");
    assert!(first.changed);
    assert_eq!(fs::read(&dest).unwrap(), pdf_a);
    assert_eq!(first.sha256.len(), 64);
    assert_eq!(first.used_url, "https://example.test/a.pdf");
    assert_no_tmp(&dest);

    let second =
        download_pdf_with(&fetcher, "https://example.test/a.pdf", &dest).expect("unchanged");
    assert!(!second.changed);
    assert_eq!(second.sha256, first.sha256);
    assert_eq!(fs::read(&dest).unwrap(), pdf_a);
    assert_no_tmp(&dest);

    let third = download_pdf_with(&fetcher, "https://example.test/b.pdf", &dest).expect("changed");
    assert!(third.changed);
    assert_ne!(third.sha256, first.sha256);
    assert_eq!(fs::read(&dest).unwrap(), pdf_b);
    assert_no_tmp(&dest);
}

#[test]
fn default_pdf_fetcher_supports_absolute_file_urls() {
    let dir = tempdir().expect("tempdir");
    let source = dir.path().join("source.pdf");
    let bytes = padded_marker_pdf("file-url");
    fs::write(&source, &bytes).expect("write source");
    let dest = dir.path().join("dest.pdf");
    let url = format!("file://{}", source.display());
    let outcome = glue_scas::operations::download_pdf(&url, &dest).expect("file url download");
    assert!(outcome.changed);
    assert_eq!(fs::read(&dest).unwrap(), bytes);

    let missing_url = format!("file://{}", dir.path().join("missing.pdf").display());
    let error = glue_scas::operations::download_pdf(&missing_url, dir.path().join("out.pdf"))
        .expect_err("missing file url");
    assert!(error.to_string().contains("failed"));
}

#[test]
fn download_pdf_blob_fallback_and_validation_errors() {
    let dir = tempdir().expect("tempdir");
    let bare_url = "https://example.test/SharedDocs/doc.pdf";
    let retry_url = blob_variant_url(bare_url);
    assert_eq!(
        retry_url,
        "https://example.test/SharedDocs/doc.pdf?__blob=publicationFile"
    );
    assert_eq!(
        blob_variant_url("https://example.test/doc?x=1"),
        "https://example.test/doc?x=1&__blob=publicationFile"
    );
    let pdf = padded_marker_pdf("fallback");
    let fetcher = FakePdfFetcher::new([
        (bare_url.to_owned(), Ok(b"<html>not a pdf</html>".to_vec())),
        (retry_url.clone(), Ok(pdf.clone())),
    ]);
    let dest = dir.path().join("fallback.pdf");
    let outcome = download_pdf_with(&fetcher, bare_url, &dest).expect("blob fallback");
    assert!(outcome.changed);
    assert_eq!(outcome.used_url, retry_url);
    assert_eq!(fs::read(&dest).unwrap(), pdf);
    assert!(outcome
        .logs
        .iter()
        .any(|line| line.contains("retrying with blob URL")));
    assert_eq!(
        fetcher.calls(),
        vec![bare_url.to_owned(), retry_url.clone()]
    );

    // A URL that already contains __blob is not retried.
    let blob_url = "https://example.test/doc.pdf?__blob=publicationFile";
    let html = b"<html>landing page</html>".to_vec();
    let fetcher = FakePdfFetcher::new([(blob_url.to_owned(), Ok(html))]);
    let error = download_pdf_with(&fetcher, blob_url, dir.path().join("invalid.pdf"))
        .expect_err("HTML must fail");
    assert_eq!(
        error.to_string(),
        format!(
            "download from {blob_url} does not look like a PDF ({} bytes)",
            25
        )
    );
    assert_eq!(fetcher.calls().len(), 1);

    // Too short PDF-looking response fails the 10_000 byte check.
    let short = b"%PDF-1.4\nshort".to_vec();
    let short_url = "https://example.test/short.pdf?__blob=publicationFile";
    let expected_len = short.len();
    let fetcher = FakePdfFetcher::new([(short_url.to_owned(), Ok(short))]);
    let error = download_pdf_with(&fetcher, short_url, dir.path().join("short.pdf"))
        .expect_err("short PDF must fail");
    assert_eq!(
        error.to_string(),
        format!("download from {short_url} does not look like a PDF ({expected_len} bytes)")
    );
    assert!(!dir.path().join("short.pdf").exists());
}

#[test]
fn ensure_pdf_snapshot_refresh_and_failure_semantics() {
    let dir = tempdir().expect("tempdir");
    let dest = dir.path().join(AIS_PDF_FILENAME);
    let url = "https://example.test/snapshot.pdf";
    let first = padded_marker_pdf("first");
    let second = padded_marker_pdf("second");

    let fetcher = FakePdfFetcher::new([(url.to_owned(), Ok(first.clone()))]);
    let downloaded = ensure_pdf_with(&fetcher, url, &dest, true, "test").expect("download");
    assert!(downloaded.downloaded);
    assert_eq!(downloaded.changed, Some(true));
    assert!(downloaded.logs[0]
        .message
        .starts_with("test: downloaded https://example.test/snapshot.pdf ->"));
    let first_sha = downloaded.sha256.expect("sha");
    assert_eq!(fs::read(&dest).unwrap(), first);

    // refresh=false keeps the existing snapshot without fetching.
    let other_url = "https://example.test/other.pdf";
    let fetcher_other = FakePdfFetcher::new([(other_url.to_owned(), Ok(second.clone()))]);
    let kept = ensure_pdf_with(&fetcher_other, other_url, &dest, false, "test").expect("keep");
    assert!(kept.kept_existing);
    assert!(!kept.downloaded);
    assert_eq!(kept.sha256.as_deref(), Some(first_sha.as_str()));
    assert!(fetcher_other.calls().is_empty());
    assert_eq!(
        kept.logs[0].message,
        format!(
            "test: keeping existing snapshot {} (sha256={})",
            dest.display(),
            &first_sha[..12]
        )
    );
    assert_eq!(fs::read(&dest).unwrap(), first);

    // refresh=true replaces the snapshot.
    let replaced =
        ensure_pdf_with(&fetcher_other, other_url, &dest, true, "test").expect("refresh");
    assert!(replaced.downloaded);
    assert_eq!(replaced.changed, Some(true));
    assert_eq!(fs::read(&dest).unwrap(), second);
    assert_eq!(fetcher_other.calls(), vec![other_url.to_owned()]);

    // A failed refresh keeps the existing snapshot with a warning.
    let failing_url = "https://example.test/failing.pdf";
    let failing = FakePdfFetcher::new([(failing_url.to_owned(), Err("network down".to_owned()))]);
    let kept =
        ensure_pdf_with(&failing, failing_url, &dest, true, "test").expect("keep on failure");
    assert!(kept.kept_existing);
    assert!(!kept.downloaded);
    let warning = kept.warning.expect("warning");
    assert_eq!(
        warning,
        format!(
            "test: download failed (download from {failing_url} failed: network down); keeping existing {}",
            dest.display()
        )
    );
    assert_eq!(kept.logs[0].level, LogLevel::Warn);
    assert_eq!(fs::read(&dest).unwrap(), second);

    // A failed download with no existing snapshot is a typed error.
    let missing_dest = dir.path().join("nested").join("missing.pdf");
    let error = ensure_pdf_with(&failing, failing_url, &missing_dest, true, "test")
        .expect_err("missing destination must fail");
    assert_eq!(
        error.to_string(),
        format!(
            "test: download failed and no existing file at {}: download from {failing_url} failed: network down",
            missing_dest.display()
        )
    );
    assert!(!missing_dest.exists());
}

#[test]
fn ais_report_update_no_download_end_to_end_writes_markdown_and_json_without_newline() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    create_report_db(&db_path);
    let ais_dir = dir.path().join("ais");
    fs::create_dir_all(&ais_dir).expect("ais dir");
    fs::write(ais_dir.join(AIS_PDF_FILENAME), ais_pdf_bytes()).expect("write AIS PDF");
    fs::write(ais_dir.join(VERZEICHNISSE_FILENAME), verz_pdf_bytes())
        .expect("write Verzeichnisse PDF");
    let out_dir = dir.path().join("reports");

    let fetcher = FakePdfFetcher::new([]);
    let options = AisReportUpdateOptions {
        ais_dir: ais_dir.clone(),
        out_dir: out_dir.clone(),
        download: false,
        check_latest: false,
        generated_at: Some("test".to_owned()),
        fetcher: Some(Arc::new(fetcher)),
        ..AisReportUpdateOptions::default()
    };
    let outcome = ais_report_update(&db_path, &options).expect("ais report update");
    let md_path = out_dir.join(LATEST_MARKDOWN_FILENAME);
    let json_path = out_dir.join(LATEST_JSON_FILENAME);
    assert_eq!(outcome.markdown_path, md_path);
    assert_eq!(outcome.json_path, json_path);
    assert!(md_path.is_file());
    assert!(json_path.is_file());
    assert!(!outcome.ais_snapshot.downloaded);
    assert!(outcome.ais_snapshot.kept_existing);
    assert!(!outcome.verz_snapshot.downloaded);
    assert!(outcome.verz_snapshot.kept_existing);

    let json_text = fs::read_to_string(&json_path).expect("read latest.json");
    assert!(
        !json_text.ends_with('\n'),
        "ais_report_update latest.json has no trailing newline"
    );
    assert!(json_text.contains("\n  \"generated_at\": \"test\""));
    let data: Value = serde_json::from_str(&json_text).expect("parse json");
    assert_eq!(data["inputs"]["ais_version"], "9.9");
    assert_eq!(outcome.ais_version.as_deref(), Some("9.9"));
    let ids: Vec<&str> = data["refinements"]
        .as_array()
        .expect("refinements")
        .iter()
        .map(|row| row["refinement_id"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(ids, vec!["R_33.999_4.2.9.1", "R_33.999_4.2.9.2"]);
    assert_eq!(outcome.refinement_count, 2);
    assert_eq!(
        outcome.verdict_counts.values().sum::<usize>(),
        2,
        "verdicts={:?}",
        outcome.verdict_counts
    );
    assert_eq!(outcome.warning_count, outcome.warnings.len());
    assert!(outcome
        .logs
        .iter()
        .any(|log| log.message.starts_with("report: ")));
    assert!(outcome
        .logs
        .iter()
        .any(|log| log.message.starts_with("AIS 9.9 ")));
    let markdown = fs::read_to_string(&md_path).expect("read latest.md");
    assert!(markdown.contains("R_33.999_4.2.9.1"));

    // --no-download with a missing file reports the legacy error.
    let missing_ais = dir.path().join("missing-ais");
    fs::create_dir_all(&missing_ais).expect("missing ais dir");
    let missing_options = AisReportUpdateOptions {
        ais_dir: missing_ais.clone(),
        out_dir: out_dir.clone(),
        download: false,
        check_latest: false,
        generated_at: Some("test".to_owned()),
        ..AisReportUpdateOptions::default()
    };
    let error = ais_report_update(&db_path, &missing_options).expect_err("missing input");
    assert_eq!(
        error.to_string(),
        format!(
            "missing {} (and --no-download given)",
            missing_ais.join(AIS_PDF_FILENAME).display()
        )
    );
}

#[test]
fn ais_report_update_download_refreshes_ais_but_keeps_verzeichnisse_snapshot() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    create_report_db(&db_path);
    let ais_dir = dir.path().join("ais");
    let out_dir = dir.path().join("reports");
    let ais_url = "https://example.test/AIS_N2.pdf?__blob=publicationFile";
    let verz_url = "https://example.test/Verzeichnisse.pdf?__blob=publicationFile";
    let fetcher = FakePdfFetcher::new([
        (ais_url.to_owned(), Ok(ais_pdf_bytes())),
        (verz_url.to_owned(), Ok(verz_pdf_bytes())),
    ]);
    let options = AisReportUpdateOptions {
        ais_dir: ais_dir.clone(),
        out_dir: out_dir.clone(),
        ais_url: ais_url.to_owned(),
        verz_url: verz_url.to_owned(),
        refresh_verzeichnisse: false,
        download: true,
        check_latest: false,
        generated_at: Some("test".to_owned()),
        fetcher: Some(Arc::new(fetcher)),
        ..AisReportUpdateOptions::default()
    };
    let first = ais_report_update(&db_path, &options).expect("first download run");
    assert!(first.ais_snapshot.downloaded);
    assert_eq!(first.ais_snapshot.changed, Some(true));
    assert!(first.verz_snapshot.downloaded);
    assert_eq!(first.verz_snapshot.changed, Some(true));
    assert!(ais_dir.join(AIS_PDF_FILENAME).is_file());
    assert!(ais_dir.join(VERZEICHNISSE_FILENAME).is_file());
    assert!(out_dir.join(LATEST_JSON_FILENAME).is_file());

    let second = ais_report_update(&db_path, &options).expect("second download run");
    assert!(second.ais_snapshot.downloaded);
    assert_eq!(second.ais_snapshot.changed, Some(false));
    assert!(!second.verz_snapshot.downloaded);
    assert!(second.verz_snapshot.kept_existing);
    assert!(second.logs.iter().any(|log| log
        .message
        .starts_with("Verzeichnisse: keeping existing snapshot")));

    let refresh_options = AisReportUpdateOptions {
        refresh_verzeichnisse: true,
        ..options.clone()
    };
    let third = ais_report_update(&db_path, &refresh_options).expect("refresh Verzeichnisse");
    assert!(third.verz_snapshot.downloaded);
    assert_eq!(third.verz_snapshot.changed, Some(false));
}

// --------------------------------------------------------------------------
// ZIP / update pipeline
// --------------------------------------------------------------------------

#[test]
fn zip_ingest_wrappers_collect_logs_and_append_update_log() {
    let dir = tempdir().expect("tempdir");
    let archive = dir.path().join("33129-1-020.zip");
    write_synthetic_zip(&archive);
    let db_path = dir.path().join("scas.db");
    let log_path = dir.path().join("logs").join("update.log");
    let options = ZipRunOptions {
        update_log_path: Some(log_path.clone()),
        converter: None,
        discover_soffice: false,
        ..ZipRunOptions::default()
    };
    let outcome = run_zip_ingest(&archive, &db_path, &options).expect("ingest single");
    assert_eq!(outcome.processed, 1);
    assert_eq!(outcome.succeeded, 1);
    assert_eq!(outcome.failed, 0);
    assert_eq!(outcome.results.len(), 1);
    let summary = &outcome.results[0];
    assert_eq!(summary.doc_id.as_deref(), Some("33129-1-020"));
    assert_eq!(summary.doc_number.as_deref(), Some("33129-1"));
    assert_eq!(summary.version.as_deref(), Some("020"));
    assert_eq!(summary.new_tests, 1);
    assert!(!summary.existing_doc);

    let log_text = fs::read_to_string(&log_path).expect("read log");
    assert!(log_text.contains("[INFO ]"));
    assert!(log_text.contains("ingested"));
    assert!(log_text.lines().all(|line| line.starts_with("20")));

    // Directory mode continues over all zips and records parseable summary.
    let dir_path = dir.path().join("zips");
    fs::create_dir_all(&dir_path).expect("zips dir");
    write_synthetic_zip(&dir_path.join("33129-1-020.zip"));
    fs::write(dir_path.join("ignore.txt"), b"ignored").unwrap();
    let dir_db = dir.path().join("dir.db");
    let outcome = run_zip_ingest_dir(
        &dir_path,
        &dir_db,
        &ZipRunOptions {
            discover_soffice: false,
            ..ZipRunOptions::default()
        },
    )
    .expect("ingest dir");
    assert_eq!(outcome.processed, 1);
    assert_eq!(outcome.succeeded, 1);
}

struct FakeDocConverter;

impl DocxConverter for FakeDocConverter {
    fn convert(&self, doc_path: &Path, _timeout: Duration) -> Result<PathBuf, DocConvertError> {
        let output = doc_path.with_extension("docx");
        fs::write(&output, synthetic_docx("TC_FROM_DOC")).map_err(|source| {
            DocConvertError::Io {
                path: output.clone(),
                source,
            }
        })?;
        Ok(output)
    }
}

#[test]
fn zip_ingest_converter_injection_and_warning_logs() {
    let dir = tempdir().expect("tempdir");
    let archive = dir.path().join("33129-1-020.zip");
    fs::write(
        &archive,
        zip_bytes(&[
            ("legacy.doc", b"fake legacy doc bytes"),
            ("notes.txt", b"extra file"),
        ]),
    )
    .expect("write doc zip");
    let db_path = dir.path().join("scas.db");
    let log_path = dir.path().join("update.log");
    let options = ZipRunOptions {
        update_log_path: Some(log_path.clone()),
        converter: Some(Arc::new(FakeDocConverter)),
        discover_soffice: false,
        ..ZipRunOptions::default()
    };
    let outcome = run_zip_ingest(&archive, &db_path, &options).expect("ingest .doc");
    assert_eq!(outcome.succeeded, 1);
    let summary = &outcome.results[0];
    assert_eq!(summary.doc_id.as_deref(), Some("33129-1-020"));
    assert!(
        summary
            .warnings
            .iter()
            .any(|warning| warning.contains("Invalid file [notes.txt]")),
        "warnings={:?}",
        summary.warnings
    );
    let log_text = fs::read_to_string(&log_path).expect("read log");
    assert!(log_text.contains("[WARN ]"));
    assert!(log_text.contains("Invalid file [notes.txt]"));

    // Without an injected converter and without discovery, `.doc` fails.
    let doc_zip = dir.path().join("33129-1-021.zip");
    fs::write(
        &doc_zip,
        zip_bytes(&[("legacy.doc", b"fake legacy doc bytes")]),
    )
    .expect("write doc zip");
    let error = run_zip_ingest(
        &doc_zip,
        dir.path().join("other.db"),
        &ZipRunOptions {
            discover_soffice: false,
            ..ZipRunOptions::default()
        },
    )
    .expect_err("missing converter");
    assert!(matches!(error, ScasOpsError::Zip(_)));
}

#[test]
fn update_pipeline_creates_database_backup_and_appends_logs() {
    let dir = tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archive");
    fs::create_dir_all(&archive_dir).expect("archive dir");
    write_synthetic_zip(&archive_dir.join("33129-1-020.zip"));
    let db_path = dir.path().join("scas.db");
    let log_path = dir.path().join("update.log");
    let options = ScasUpdateOptions {
        archive_dir: archive_dir.clone(),
        update_log_path: Some(log_path.clone()),
        discover_soffice: false,
        ..ScasUpdateOptions::default()
    };

    let first = run_scas_update(&db_path, &options).expect("first update");
    assert_eq!(first.validation.doc_count, 1);
    assert_eq!(first.validation.test_count, 1);
    assert_eq!(first.validation.test_to_doc_count, 1);
    assert_eq!(first.zip_processed, 1);
    assert_eq!(first.zip_succeeded, 1);
    assert_eq!(first.zip_failed, 0);
    assert!(first.backup_path.is_none());
    assert!(db_path.is_file());
    assert!(!dir.path().join("scas.db.bak").exists());
    assert!(first.warnings.is_empty());
    let first_log = fs::read_to_string(&log_path).expect("read update log");
    assert!(first_log.contains("[INFO ]"));
    assert!(first_log.contains("SCAS database rebuilt at"));

    let second = run_scas_update(&db_path, &options).expect("second update");
    assert_eq!(second.validation.doc_count, 1);
    assert_eq!(second.zip_succeeded, 1);
    let backup = dir.path().join("scas.db.bak");
    assert_eq!(second.backup_path.as_deref(), Some(backup.as_path()));
    assert!(backup.is_file());
    let second_log = fs::read_to_string(&log_path).expect("read update log");
    assert!(second_log.len() > first_log.len());
    assert_eq!(
        second_log.matches("SCAS database rebuilt at").count(),
        2,
        "update log is append-only"
    );
    assert!(second
        .logs
        .iter()
        .any(|log| log.message.contains("ingested") && log.message.contains("33129-1-020")));
}

#[test]
fn update_pipeline_bad_archive_or_etsi_failure_leaves_canonical_database_untouched() {
    let dir = tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archive");
    fs::create_dir_all(&archive_dir).expect("archive dir");
    write_synthetic_zip(&archive_dir.join("33129-1-020.zip"));
    let db_path = dir.path().join("scas.db");
    let log_path = dir.path().join("update.log");
    let options = ScasUpdateOptions {
        archive_dir: archive_dir.clone(),
        update_log_path: Some(log_path.clone()),
        discover_soffice: false,
        ..ScasUpdateOptions::default()
    };
    run_scas_update(&db_path, &options).expect("initial update");
    run_scas_update(&db_path, &options).expect("second update creates backup");
    let original_db = fs::read(&db_path).unwrap();
    let original_backup = dir.path().join("scas.db.bak");
    let original_backup_bytes = fs::read(&original_backup).unwrap();

    // Corrupt ZIP archive: staging fails, canonical stays byte-identical.
    let bad_zip = archive_dir.join("99999-z00.zip");
    fs::write(&bad_zip, b"definitely not a zip archive").unwrap();
    let error = run_scas_update(&db_path, &options).expect_err("bad archive must fail");
    assert!(
        error.to_string().contains("ZIP ingestion failed"),
        "{error}"
    );
    assert_eq!(fs::read(&db_path).unwrap(), original_db);
    assert_eq!(fs::read(&original_backup).unwrap(), original_backup_bytes);
    let log_text = fs::read_to_string(&log_path).expect("read log");
    assert!(log_text.contains("[ERROR]"));
    assert!(log_text.contains("SCAS update failed"));
    fs::remove_file(&bad_zip).unwrap();

    // ETSI failure (fatal fetch error) leaves canonical untouched.
    let failing_etsi = FakeEtsi {
        text: HashMap::new(),
        bytes: HashMap::new(),
        fail_text: true,
    };
    let etsi_options = ScasUpdateOptions {
        run_etsi: true,
        etsi_specs: vec!["029".to_owned()],
        etsi_latest_only: true,
        etsi_fetcher: Some(Arc::new(failing_etsi)),
        ..options.clone()
    };
    let error = run_scas_update(&db_path, &etsi_options).expect_err("ETSI failure must fail");
    assert!(
        error.to_string().contains("ETSI ingestion failed"),
        "{error}"
    );
    assert_eq!(fs::read(&db_path).unwrap(), original_db);
    assert_eq!(fs::read(&original_backup).unwrap(), original_backup_bytes);
}

struct FakeEtsi {
    text: HashMap<String, String>,
    bytes: HashMap<String, Vec<u8>>,
    fail_text: bool,
}

impl EtsiFetchSource for FakeEtsi {
    fn fetch_text(&self, url: &str) -> Result<String, EtsiError> {
        if self.fail_text {
            return Err(EtsiError::Fetch {
                url: url.to_owned(),
                reason: "synthetic failure".to_owned(),
            });
        }
        self.text.get(url).cloned().ok_or_else(|| EtsiError::Fetch {
            url: url.to_owned(),
            reason: "missing listing".to_owned(),
        })
    }

    fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>, EtsiError> {
        self.bytes
            .get(url)
            .cloned()
            .ok_or_else(|| EtsiError::Fetch {
                url: url.to_owned(),
                reason: "missing PDF".to_owned(),
            })
    }
}

fn fake_etsi_029() -> FakeEtsi {
    let mut text = HashMap::new();
    let mut bytes = HashMap::new();
    let base = "https://www.etsi.org/deliver/etsi_gs/NFV-SEC/001_099/029/";
    text.insert(
        base.to_owned(),
        r#"<a href="05.03.01_60/">05.03.01_60</a>"#.to_owned(),
    );
    let version = format!("{base}05.03.01_60/");
    text.insert(
        version.clone(),
        r#"<a href="gs_nfv-sec029v050301p.pdf">pdf</a>"#.to_owned(),
    );
    let pdf_url = format!("{version}gs_nfv-sec029v050301p.pdf");
    bytes.insert(
        pdf_url,
        fs::read(fixtures_dir().join("etsi_sample.pdf")).expect("read ETSI PDF fixture"),
    );
    FakeEtsi {
        text,
        bytes,
        fail_text: false,
    }
}

#[test]
fn update_pipeline_combined_etsi_and_zip_into_staging_database() {
    let dir = tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archive");
    fs::create_dir_all(&archive_dir).expect("archive dir");
    write_synthetic_zip(&archive_dir.join("33129-1-020.zip"));
    let db_path = dir.path().join("scas.db");
    let cache_dir = dir.path().join("etsi-cache");
    let options = ScasUpdateOptions {
        archive_dir,
        run_etsi: true,
        etsi_specs: vec!["029".to_owned()],
        etsi_latest_only: true,
        etsi_cache_dir: Some(cache_dir.clone()),
        etsi_fetcher: Some(Arc::new(fake_etsi_029())),
        discover_soffice: false,
        ..ScasUpdateOptions::default()
    };
    let outcome = run_scas_update(&db_path, &options).expect("combined update");
    let etsi = outcome.etsi.as_ref().expect("etsi outcome");
    assert_eq!(etsi.specs, vec!["029".to_owned()]);
    assert_eq!(etsi.editions_ingested, 1);
    assert_eq!(etsi.editions_failed, 0);
    assert_eq!(etsi.new_tests, 1);
    assert!(etsi.errors.is_empty());
    assert_eq!(outcome.validation.doc_count, 2);
    assert_eq!(outcome.validation.test_count, 2);
    assert_eq!(outcome.validation.test_to_doc_count, 2);
    assert!(cache_dir.join("gs_nfv-sec029v050301p.pdf").is_file());

    let conn = Connection::open(&db_path).expect("open updated db");
    let mut statement = conn
        .prepare("SELECT doc_number FROM doc ORDER BY doc_number")
        .unwrap();
    let doc_numbers: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(doc_numbers, vec!["33129-1", "NFV-SEC-029"]);

    // Standalone ETSI wrapper returns structured warnings/errors as well.
    let standalone_db = dir.path().join("etsi.db");
    let outcome = run_etsi_ingest(
        &standalone_db,
        &EtsiRunOptions {
            specs: vec!["029".to_owned()],
            latest_only: true,
            fetcher: Some(Arc::new(fake_etsi_029())),
            ..EtsiRunOptions::default()
        },
    )
    .expect("standalone etsi");
    assert_eq!(outcome.editions_ingested, 1);
    assert_eq!(outcome.new_tests, 1);
    assert!(outcome.batch.results.len() == 1);
}

// --------------------------------------------------------------------------
// Archive download helper
// --------------------------------------------------------------------------

struct FakeArchiveSource {
    dirs: HashMap<String, Vec<String>>,
    files: HashMap<String, Vec<u8>>,
    downloads: Mutex<Vec<String>>,
    fail_dir: Option<String>,
}

impl FakeArchiveSource {
    fn new(
        dirs: impl IntoIterator<Item = (String, Vec<String>)>,
        files: impl IntoIterator<Item = (String, Vec<u8>)>,
    ) -> Self {
        Self {
            dirs: dirs.into_iter().collect(),
            files: files.into_iter().collect(),
            downloads: Mutex::new(Vec::new()),
            fail_dir: None,
        }
    }

    fn downloads(&self) -> Vec<String> {
        self.downloads.lock().unwrap().clone()
    }
}

impl ScasArchiveSource for FakeArchiveSource {
    fn list_zip_names(&self, remote_dir: &str) -> Result<Vec<String>, ScasOpsError> {
        if self.fail_dir.as_deref() == Some(remote_dir) {
            return Err(ScasOpsError::ArchiveSource(format!(
                "listing failed for {remote_dir}"
            )));
        }
        self.dirs
            .get(remote_dir)
            .cloned()
            .ok_or_else(|| ScasOpsError::ArchiveSource(format!("missing dir {remote_dir}")))
    }

    fn fetch_archive(
        &self,
        remote_path: &str,
        dest: &Path,
    ) -> Result<ArchiveFetchStatus, ScasOpsError> {
        self.downloads.lock().unwrap().push(remote_path.to_owned());
        let bytes = self.files.get(remote_path).ok_or_else(|| {
            ScasOpsError::ArchiveSource(format!("missing remote file {remote_path}"))
        })?;
        if let Ok(existing) = fs::read(dest) {
            if existing == *bytes {
                return Ok(ArchiveFetchStatus::Unchanged);
            }
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| ScasOpsError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        fs::write(dest, bytes).map_err(|source| ScasOpsError::Io {
            path: dest.to_path_buf(),
            source,
        })?;
        Ok(ArchiveFetchStatus::Downloaded)
    }
}

fn archive_fixture() -> (FakeArchiveSource, tempfile::TempDir, PathBuf) {
    let dir = tempdir().expect("tempdir");
    let list_path = dir.path().join("scas_list.txt");
    fs::write(
        &list_path,
        "# SCAS document list\n33.117\n\n33.129-1 # multipart\n33.117\n",
    )
    .expect("write list");
    let dir_117 = "/Specs/archive/33_series/33.117";
    let dir_129 = "/Specs/archive/33_series/33.129-1";
    let source = FakeArchiveSource::new(
        [
            (
                dir_117.to_owned(),
                vec![
                    "33117-h00.zip".to_owned(),
                    "33117-i70.zip".to_owned(),
                    "readme.txt".to_owned(),
                    "33117-bad.zip".to_owned(),
                ],
            ),
            (
                dir_129.to_owned(),
                vec![
                    "33129-1-j10.zip".to_owned(),
                    "33129-1-j20.zip".to_owned(),
                    "33129-1-j30.zip".to_owned(),
                ],
            ),
        ],
        [
            (
                format!("{dir_117}/33117-i70.zip"),
                b"zip-33117-i70".to_vec(),
            ),
            (
                format!("{dir_117}/33117-h00.zip"),
                b"zip-33117-h00".to_vec(),
            ),
            (
                format!("{dir_129}/33129-1-j30.zip"),
                b"zip-33129-1-j30".to_vec(),
            ),
        ],
    );
    (source, dir, list_path)
}

#[test]
fn archive_download_parses_list_selects_latest_and_skips_unchanged() {
    let (source, dir, list_path) = archive_fixture();
    let source = Arc::new(source);
    let archive_dir = dir.path().join("archive");
    let options = ArchiveDownloadOptions {
        list_path: list_path.clone(),
        archive_dir: archive_dir.clone(),
        latest_only: true,
        source: Arc::clone(&source) as Arc<dyn ScasArchiveSource>,
    };
    let first = download_scas_archives(&options).expect("download latest");
    assert_eq!(first.documents.len(), 2);
    assert_eq!(first.downloaded, 2);
    assert_eq!(first.unchanged, 0);
    let selected: Vec<(&str, &str)> = first
        .documents
        .iter()
        .map(|entry| (entry.doc_number.as_str(), entry.filename.as_str()))
        .collect();
    assert_eq!(
        selected,
        vec![("33.117", "33117-i70.zip"), ("33.129-1", "33129-1-j30.zip")]
    );
    assert_eq!(
        first.documents[1].directory,
        "/Specs/archive/33_series/33.129-1"
    );
    assert_eq!(
        first.documents[0].remote_path,
        "/Specs/archive/33_series/33.117/33117-i70.zip"
    );
    assert_eq!(
        source.downloads(),
        vec![
            "/Specs/archive/33_series/33.117/33117-i70.zip".to_owned(),
            "/Specs/archive/33_series/33.129-1/33129-1-j30.zip".to_owned(),
        ]
    );
    assert_eq!(
        fs::read(archive_dir.join("33117-i70.zip")).unwrap(),
        b"zip-33117-i70"
    );
    assert_eq!(
        fs::read(archive_dir.join("33129-1-j30.zip")).unwrap(),
        b"zip-33129-1-j30"
    );

    let second = download_scas_archives(&options).expect("second download");
    assert_eq!(second.documents.len(), 2);
    assert_eq!(second.downloaded, 0);
    assert_eq!(second.unchanged, 2);
    assert!(second
        .documents
        .iter()
        .all(|entry| entry.status == ArchiveFetchStatus::Unchanged));
}

#[test]
fn archive_download_propagates_listing_and_download_failures() {
    let (mut source, dir, list_path) = archive_fixture();
    source.fail_dir = Some("/Specs/archive/33_series/33.117".to_owned());
    let source = Arc::new(source);
    let options = ArchiveDownloadOptions {
        list_path: list_path.clone(),
        archive_dir: dir.path().join("archive"),
        latest_only: true,
        source: Arc::clone(&source) as Arc<dyn ScasArchiveSource>,
    };
    let error = download_scas_archives(&options).expect_err("listing failure");
    assert!(error.to_string().contains("listing failed"));
    assert!(dir.path().join("archive").is_dir());

    // Missing remote file failure propagates from fetch_archive.
    let (source, dir, list_path) = archive_fixture();
    let missing_source = FakeArchiveSource {
        dirs: source.dirs,
        files: HashMap::new(),
        downloads: Mutex::new(Vec::new()),
        fail_dir: None,
    };
    let options = ArchiveDownloadOptions {
        list_path,
        archive_dir: dir.path().join("archive"),
        latest_only: true,
        source: Arc::new(missing_source),
    };
    let error = download_scas_archives(&options).expect_err("download failure");
    assert!(error.to_string().contains("missing remote file"));
}

// --------------------------------------------------------------------------
// Runtime submissions, events, logs and locks
// --------------------------------------------------------------------------

fn runtime_paths(state: &Path) -> ScasPaths {
    ScasPaths {
        state_dir: state.to_path_buf(),
        archive_dir: state.join("archive"),
        database_path: state.join("scas.db"),
        update_log_path: state.join("update.log"),
        reports_dir: state.join("reports"),
    }
}

#[test]
fn runtime_submits_report_persists_operation_event_and_update_log() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let paths = runtime_paths(&state);
    create_report_db(&paths.database_path);
    let old_verz = dir.path().join("old.csv");
    fs::write(&old_verz, "spec,version\nTS 33.999,19.1.0\n").expect("write old verz");
    let runtime = ScasRuntime::new(paths.clone(), state.join("ais"), 1).expect("runtime");
    assert_eq!(runtime.state_dir(), state.as_path());
    assert_eq!(runtime.ais_dir(), state.join("ais"));
    assert_eq!(runtime.max_concurrency(), 1);

    let out = state.join("reports").join("latest.md");
    let json = state.join("reports").join("latest.json");
    let submitted = runtime
        .submit_report(
            ReportRunOptions {
                report: ReportOptions {
                    verz_old_path: old_verz,
                    generated_at: Some("test".to_owned()),
                    ..ReportOptions::default()
                },
                out_path: out.clone(),
                json_path: Some(json.clone()),
                check_latest: false,
                latest_lookup: None,
                oneshot: None,
            },
            Some("tester"),
        )
        .expect("submit report");
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    };
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    assert_eq!(finished.requested_by.as_deref(), Some("tester"));
    let result: Value =
        serde_json::from_str(finished.result.as_deref().expect("result")).expect("result json");
    assert_eq!(result["markdown_path"], out.to_string_lossy().as_ref());
    assert_eq!(result["refinement_count"], 0);
    assert!(out.is_file() && json.is_file());

    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    let role_event = events
        .iter()
        .find(|event| event.kind == "scas.report.succeeded")
        .expect("role success event");
    assert_eq!(role_event.severity, glue_core::Severity::Warning);
    assert_eq!(role_event.payload["warning_count"], 1);
    assert_eq!(role_event.source, "scas");
    assert_eq!(role_event.operation_id, Some(operation.id));
    assert_eq!(role_event.key.as_deref(), Some(SCAS_DATABASE_RESOURCE));
    assert_eq!(role_event.payload["operation_id"], operation.id);
    assert!(events.iter().any(|event| event.kind == "operation.queued"));
    assert!(events
        .iter()
        .any(|event| event.kind == "operation.succeeded"));

    let log_text = fs::read_to_string(&paths.update_log_path).expect("read update log");
    assert!(log_text.contains("[INFO ]"));
    assert!(log_text.contains("wrote"));
    assert!(!log_text.contains("password"));
    runtime.shutdown();
}

#[test]
fn runtime_submits_update_and_serializes_on_database_resource_lock() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(state.join("archive")).unwrap();
    write_synthetic_zip(&state.join("archive").join("33129-1-020.zip"));
    let paths = runtime_paths(&state);
    let runtime = ScasRuntime::new(paths.clone(), state.join("ais"), 2).expect("runtime");

    // A held cross-process resource lock makes submission report Busy.
    let held = ResourceLock::acquire(state.join("locks"), SCAS_DATABASE_RESOURCE)
        .expect("hold database lock");
    let busy = runtime
        .submit_update(
            ScasUpdateOptions {
                archive_dir: paths.archive_dir.clone(),
                discover_soffice: false,
                ..ScasUpdateOptions::default()
            },
            Some("tester"),
        )
        .expect("submit while busy");
    assert!(matches!(busy, SubmitOutcome::Busy { .. }));
    drop(held);

    let submitted = runtime
        .submit_update(
            ScasUpdateOptions {
                archive_dir: paths.archive_dir.clone(),
                discover_soffice: false,
                ..ScasUpdateOptions::default()
            },
            Some("tester"),
        )
        .expect("submit update");
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    };
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    let result: Value = serde_json::from_str(finished.result.as_deref().expect("result")).unwrap();
    assert_eq!(result["validation"]["doc_count"], 1);
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.update.succeeded"
            && event.operation_id == Some(operation.id)));
    let log_text = fs::read_to_string(&paths.update_log_path).expect("read log");
    assert!(log_text.contains("SCAS database rebuilt at"));
    runtime.shutdown();
}

#[test]
fn runtime_reconciles_orphaned_operation_on_startup() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    let paths = runtime_paths(&state);
    let store = ScasControlStore::open(ScasControlStore::path_for_state_dir(&state))
        .expect("control store");
    let orphan = store
        .operation_store()
        .unwrap()
        .create(
            "scas.update",
            Some(SCAS_DATABASE_RESOURCE),
            Some("{}"),
            Some("tester"),
        )
        .unwrap();
    store
        .operation_store()
        .unwrap()
        .start(orphan.id, i64::from(i32::MAX))
        .unwrap();
    drop(store);

    let runtime = ScasRuntime::from_paths(paths).expect("runtime");
    let reconciled = runtime
        .operation(orphan.id)
        .expect("operation")
        .expect("row retained");
    assert_eq!(reconciled.status, glue_core::OperationStatus::Interrupted);
    let events = runtime.events_for_operation(orphan.id, 20).expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "operation.interrupted"));
    runtime.shutdown();
}

#[test]
fn runtime_submits_zip_ingest_and_etsi_operations() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let paths = runtime_paths(&state);
    let runtime = ScasRuntime::new(paths.clone(), state.join("ais"), 1).expect("runtime");
    let archive = dir.path().join("33129-1-020.zip");
    write_synthetic_zip(&archive);

    let submitted = runtime
        .submit_zip_ingest(
            ZipIngestTarget::Archive(archive),
            ZipRunOptions {
                discover_soffice: false,
                ..ZipRunOptions::default()
            },
            Some("tester"),
        )
        .expect("submit zip");
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    };
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ingest.succeeded"));

    let submitted = runtime
        .submit_etsi_ingest(
            EtsiRunOptions {
                specs: vec!["029".to_owned()],
                latest_only: true,
                fetcher: Some(Arc::new(fake_etsi_029())),
                ..EtsiRunOptions::default()
            },
            Some("tester"),
        )
        .expect("submit etsi");
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    };
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.etsi.succeeded"));
    runtime.shutdown();
}

#[test]
fn runtime_submits_ais_report_update_event() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(state.join("ais")).unwrap();
    let paths = runtime_paths(&state);
    create_report_db(&paths.database_path);
    fs::write(state.join("ais").join(AIS_PDF_FILENAME), ais_pdf_bytes()).unwrap();
    fs::write(
        state.join("ais").join(VERZEICHNISSE_FILENAME),
        verz_pdf_bytes(),
    )
    .unwrap();
    let runtime = ScasRuntime::new(paths.clone(), state.join("ais"), 1).expect("runtime");
    let submitted = runtime
        .submit_ais_report_update(
            AisReportUpdateOptions {
                ais_dir: state.join("ais"),
                out_dir: state.join("reports"),
                download: false,
                check_latest: false,
                generated_at: Some("test".to_owned()),
                ..AisReportUpdateOptions::default()
            },
            Some("tester"),
        )
        .expect("submit ais report update");
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    };
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    assert_eq!(finished.kind, "scas.ais_report_update");
    let result: Value = serde_json::from_str(finished.result.as_deref().expect("result")).unwrap();
    assert_eq!(result["inputs"], Value::Null);
    assert_eq!(result["ais_version"], "9.9");
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ais_report.succeeded"
            && event.operation_id == Some(operation.id)));
    assert!(state
        .join("reports")
        .join(LATEST_MARKDOWN_FILENAME)
        .is_file());
    assert!(state.join("reports").join(LATEST_JSON_FILENAME).is_file());
    runtime.shutdown();
}

#[test]
fn operation_log_helper_accepts_explicit_timestamps_and_levels() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("update.log");
    let timestamp = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let logs = vec![
        OperationLog::at(timestamp, LogLevel::Info, "first"),
        OperationLog::at(timestamp, LogLevel::Warn, "second"),
    ];
    append_operation_logs(&path, &logs).expect("append logs");
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(
        text,
        "2026-01-02 03:04:05 [INFO ] first\n2026-01-02 03:04:05 [WARN ] second\n"
    );
}

#[test]
fn runtime_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ScasRuntime>();
}

#[test]
fn constants_match_legacy_urls_and_defaults() {
    assert!(AIS_URL.contains("2-AIS_N2.pdf?__blob=publicationFile"));
    assert!(VERZ_URL.contains("Verzeichnisse_Nachschlagewerk.pdf?__blob=publicationFile"));
    assert_eq!(AisReportUpdateOptions::default().ais_url, AIS_URL);
    assert_eq!(AisReportUpdateOptions::default().verz_url, VERZ_URL);
    assert_eq!(NewSource::default(), NewSource::Latest);
    // Ensure the public types stay constructible/serializable for S3-11.
    let report = ReportRunOptions::default();
    assert!(report.check_latest);
}

// --------------------------------------------------------------------------
// New document events for the Hub feed/digest (HUB-09)
// --------------------------------------------------------------------------

fn accept_operation(submitted: SubmitOutcome) -> glue_core::Operation {
    match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    }
}

/// Minimal mirror of the Hub's `normalize_spec` rules used to verify that the
/// emitted `subject` normalizes to the legacy dotted spec number.
fn hub_normalize_spec(value: &str) -> String {
    let text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    let mut name = text.rsplit(['/', '\\']).next().unwrap_or(text);
    for suffix in [".pdf", ".docx", ".doc"] {
        if name.len() >= suffix.len()
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            name = &name[..name.len() - suffix.len()];
            break;
        }
    }
    if name.contains('.') {
        let mut parts = Vec::new();
        let mut start = None;
        for (index, ch) in name.char_indices() {
            if ch.is_ascii_digit() {
                if start.is_none() {
                    start = Some(index);
                }
            } else if let Some(begin) = start.take() {
                parts.push(&name[begin..index]);
            }
        }
        if let Some(begin) = start {
            parts.push(&name[begin..]);
        }
        if parts.len() >= 2 {
            return format!("{}.{}", parts[0], parts[1]);
        }
        return name.to_owned();
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 5
        && bytes[..5].iter().all(u8::is_ascii_digit)
        && (bytes.len() == 5 || matches!(bytes[5], b'-' | b'_'))
    {
        return format!("{}.{}", &name[..2], &name[2..5]);
    }
    name.to_owned()
}

#[test]
fn runtime_update_emits_new_document_event_once_and_skips_existing_docs() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(state.join("archive")).unwrap();
    write_synthetic_zip(&state.join("archive").join("33511-k00.zip"));
    let paths = runtime_paths(&state);
    let runtime = ScasRuntime::new(paths.clone(), state.join("ais"), 1).expect("runtime");

    let submit_update = || {
        runtime
            .submit_update(
                ScasUpdateOptions {
                    archive_dir: paths.archive_dir.clone(),
                    discover_soffice: false,
                    ..ScasUpdateOptions::default()
                },
                Some("tester"),
            )
            .expect("submit update")
    };

    let operation = accept_operation(submit_update());
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    let new_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "scas.new_document")
        .collect();
    assert_eq!(new_events.len(), 1, "events: {events:?}");
    let event = new_events[0];
    assert_eq!(event.source, "scas");
    assert_eq!(event.severity, glue_core::Severity::Info);
    assert_eq!(event.operation_id, Some(operation.id));
    assert_eq!(event.key.as_deref(), Some("scas.new_document:33511-k00"));
    assert_eq!(event.payload["document"], "33511-k00");
    assert_eq!(event.payload["subject"], "33511");
    assert_eq!(
        hub_normalize_spec(event.payload["subject"].as_str().unwrap()),
        "33.511"
    );
    assert_eq!(hub_normalize_spec("33511-k00"), "33.511");
    assert_eq!(event.payload["title"], "New SCAS document 33511-k00");
    assert_eq!(event.payload["doc_number"], "33511");
    assert_eq!(event.payload["version"], "k00");
    assert!(event.payload["archive"]
        .as_str()
        .is_some_and(|archive| archive.ends_with("33511-k00.zip")));
    assert!(event.payload["detail"]
        .as_str()
        .is_some_and(|detail| !detail.is_empty()));
    assert_eq!(event.payload["operation_id"], operation.id);

    // New document events precede the operation success event.
    let new_position = events
        .iter()
        .position(|candidate| candidate.kind == "scas.new_document")
        .unwrap();
    let success_position = events
        .iter()
        .position(|candidate| candidate.kind == "scas.update.succeeded")
        .unwrap();
    assert!(new_position < success_position);

    // Rebuilding with the same archive sees the document as existing and
    // emits no new-document event.
    let second = accept_operation(submit_update());
    let finished = runtime
        .wait(second.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    let second_events = runtime
        .events_for_operation(second.id, 100)
        .expect("events");
    assert!(second_events
        .iter()
        .any(|event| event.kind == "scas.update.succeeded"));
    assert!(!second_events
        .iter()
        .any(|event| event.kind == "scas.new_document"));
    let all_events = runtime
        .control_store()
        .list_events_after(0, 1000)
        .expect("all events");
    assert_eq!(
        all_events
            .iter()
            .filter(|event| event.kind == "scas.new_document")
            .count(),
        1
    );
    runtime.shutdown();
}

#[test]
fn runtime_zip_ingest_emits_new_document_events_for_archive_and_directory() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let paths = runtime_paths(&state);
    let runtime = ScasRuntime::new(paths.clone(), state.join("ais"), 1).expect("runtime");

    let archive = dir.path().join("33512-k01.zip");
    write_synthetic_zip(&archive);
    let options = || ZipRunOptions {
        discover_soffice: false,
        ..ZipRunOptions::default()
    };
    let operation = accept_operation(
        runtime
            .submit_zip_ingest(
                ZipIngestTarget::Archive(archive.clone()),
                options(),
                Some("tester"),
            )
            .expect("submit zip"),
    );
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    let new_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "scas.new_document")
        .collect();
    assert_eq!(new_events.len(), 1, "events: {events:?}");
    assert_eq!(
        new_events[0].key.as_deref(),
        Some("scas.new_document:33512-k01")
    );
    assert_eq!(new_events[0].payload["document"], "33512-k01");
    assert_eq!(new_events[0].payload["subject"], "33512");
    assert_eq!(new_events[0].payload["operation_id"], operation.id);

    // Same archive again: existing document -> no event.
    let again = accept_operation(
        runtime
            .submit_zip_ingest(ZipIngestTarget::Archive(archive), options(), Some("tester"))
            .expect("submit zip again"),
    );
    let finished = runtime
        .wait(again.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    assert!(!runtime
        .events_for_operation(again.id, 100)
        .expect("events")
        .iter()
        .any(|event| event.kind == "scas.new_document"));

    // Directory ingest with two new archives and one failing archive: sorted
    // new-document events only for the successful new archives.
    let dir_archive = dir.path().join("dir-archives");
    fs::create_dir_all(&dir_archive).unwrap();
    write_synthetic_zip(&dir_archive.join("33514-k00.zip"));
    write_synthetic_zip(&dir_archive.join("33513-k00.zip"));
    fs::write(dir_archive.join("33515-k00.zip"), b"not a zip archive").unwrap();
    let op = accept_operation(
        runtime
            .submit_zip_ingest(
                ZipIngestTarget::Directory(dir_archive),
                options(),
                Some("tester"),
            )
            .expect("submit zip dir"),
    );
    let finished = runtime
        .wait(op.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Succeeded);
    let events = runtime.events_for_operation(op.id, 100).expect("events");
    let keys: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "scas.new_document")
        .filter_map(|event| event.key.as_deref())
        .collect();
    assert_eq!(
        keys,
        vec!["scas.new_document:33513-k00", "scas.new_document:33514-k00",]
    );
    assert!(events.iter().all(|event| event.source == "scas"));
    runtime.shutdown();
}

#[test]
fn runtime_failed_operations_emit_no_new_document_events() {
    let dir = tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(state.join("archive")).unwrap();
    fs::write(
        state.join("archive").join("33511-k00.zip"),
        b"not a zip archive",
    )
    .unwrap();
    let paths = runtime_paths(&state);
    let runtime = ScasRuntime::new(paths.clone(), state.join("ais"), 1).expect("runtime");

    let operation = accept_operation(
        runtime
            .submit_update(
                ScasUpdateOptions {
                    archive_dir: paths.archive_dir.clone(),
                    discover_soffice: false,
                    ..ScasUpdateOptions::default()
                },
                Some("tester"),
            )
            .expect("submit update"),
    );
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Failed);
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.update.failed"));
    assert!(!events.iter().any(|event| event.kind == "scas.new_document"));

    let missing = dir.path().join("missing.zip");
    let operation = accept_operation(
        runtime
            .submit_zip_ingest(
                ZipIngestTarget::Archive(missing),
                ZipRunOptions {
                    discover_soffice: false,
                    ..ZipRunOptions::default()
                },
                Some("tester"),
            )
            .expect("submit zip"),
    );
    let finished = runtime
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, glue_core::OperationStatus::Failed);
    let events = runtime
        .events_for_operation(operation.id, 100)
        .expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ingest.failed"));
    assert!(!events.iter().any(|event| event.kind == "scas.new_document"));
    runtime.shutdown();
}
