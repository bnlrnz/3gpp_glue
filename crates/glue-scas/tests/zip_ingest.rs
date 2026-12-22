//! Synthetic, offline tests for the SCAS ZIP ingestion pipeline (S3-04).

use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glue_3gpp::downloader::{ArchiveError, ZipLimits};
use rusqlite::Connection;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use glue_scas::doc_convert::{DocConvertError, DocxConverter};
use glue_scas::zip_ingest::{
    archive_stem, ingest_zip, ingest_zip_dir, is_macos_junk, select_document, ZipIngestError,
    ZipIngestOptions,
};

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
            .expect("start member");
        writer.write_all(data).expect("write member");
    }
    writer.finish().expect("finish zip").into_inner()
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    fs::write(path, zip_bytes(entries)).expect("write zip archive");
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

fn write_symlink_zip(path: &Path, docx: &[u8]) {
    let mut writer = ZipWriter::new(File::create(path).expect("create symlink zip"));
    let options = zip_options();
    writer
        .start_file("33513-j00.docx", options)
        .expect("start doc member");
    writer.write_all(docx).expect("write doc member");
    writer
        .add_symlink("evil.docx", "/etc/passwd", options)
        .expect("add symlink member");
    writer.finish().expect("finish symlink zip");
}

fn count_rows(path: &Path, table: &str) -> i64 {
    let conn = Connection::open(path).expect("open db");
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .expect("count rows")
}

struct RecordedCall {
    path: PathBuf,
    timeout: Duration,
    bytes: Vec<u8>,
}

struct RecordingConverter {
    calls: Arc<Mutex<Vec<RecordedCall>>>,
}

impl DocxConverter for RecordingConverter {
    fn convert(&self, doc_path: &Path, timeout: Duration) -> Result<PathBuf, DocConvertError> {
        let bytes = fs::read(doc_path).expect("read source doc");
        self.calls.lock().expect("lock calls").push(RecordedCall {
            path: doc_path.to_path_buf(),
            timeout,
            bytes,
        });
        let output = doc_path.with_extension("docx");
        fs::write(&output, synthetic_docx("TC_DOC")).map_err(|source| DocConvertError::Io {
            path: output.clone(),
            source,
        })?;
        Ok(output)
    }
}

struct FailingConverter;

impl DocxConverter for FailingConverter {
    fn convert(&self, _doc_path: &Path, _timeout: Duration) -> Result<PathBuf, DocConvertError> {
        Err(DocConvertError::ExitStatus {
            reason: "exit code 1".to_string(),
            stderr: "synthetic conversion failure".to_string(),
        })
    }
}

#[test]
fn selection_helpers_match_legacy_behavior() {
    assert!(is_macos_junk("__MACOSX/S3-262713/._draft.docx"));
    assert!(is_macos_junk("folder/._S3-262713.docx"));
    assert!(is_macos_junk("._root.docx"));
    assert!(!is_macos_junk("S3-262713/draft.docx"));
    assert!(!is_macos_junk("__MACOSXish/draft.docx"));

    assert_eq!(archive_stem("33129-1-020.zip"), "33129-1-020");
    assert_eq!(
        archive_stem(Path::new("/tmp/zips/33129-1-020.zip")),
        "33129-1-020"
    );
    // Legacy joins the split chunks with an empty separator, so dots vanish.
    assert_eq!(archive_stem("foo.bar.zip"), "foobar");
    assert_eq!(archive_stem("nodot"), "");

    let legacy_names = vec![
        "S3-262713/S3-262713-rm-draft TS 33.531 1.2.0.docx".to_string(),
        "__MACOSX/S3-262713/._S3-262713-rm-draft TS 33.531 1.2.0.docx".to_string(),
    ];
    assert_eq!(
        select_document(&legacy_names, "33531-120").as_deref(),
        Some(legacy_names[0].as_str())
    );

    let matching_stem = vec![
        "first.docx".to_string(),
        "folder/33511-K10.DOCX".to_string(),
        "33511-k10.doc".to_string(),
    ];
    assert_eq!(
        select_document(&matching_stem, "33511-k10").as_deref(),
        Some("folder/33511-K10.DOCX")
    );

    let numbered = vec![
        "readme.docx".to_string(),
        "12X345 draft.docx".to_string(),
        "33511-j00.docx".to_string(),
    ];
    // The legacy `^\d{2}.\d{3}` pattern uses `.` as a wildcard.
    assert_eq!(
        select_document(&numbered, "unrelated-stem").as_deref(),
        Some("12X345 draft.docx")
    );

    let draft_only = vec![
        "dir.docx/".to_string(),
        "__MACOSX/._draft.docx".to_string(),
        "sub/._draft.docx".to_string(),
        "s3i260772.docx".to_string(),
    ];
    assert_eq!(
        select_document(&draft_only, "33129-1-020").as_deref(),
        Some("s3i260772.docx")
    );

    let ambiguous = vec!["alpha.docx".to_string(), "beta.doc".to_string()];
    assert_eq!(select_document(&ambiguous, "33129-1-020"), None);
    assert_eq!(
        select_document(&["only.txt".to_string()], "33129-1-020"),
        None
    );
    assert_eq!(
        select_document(&["33129-1-020.DOC".to_string()], "33129-1-020").as_deref(),
        Some("33129-1-020.DOC")
    );
}

#[test]
fn docx_archive_end_to_end_renames_draft_and_is_append_only() {
    let dir = tempdir().expect("tempdir");
    let archive = dir.path().join("33129-1-020.zip");
    let docx = synthetic_docx("TC_INTEGRITY");
    write_zip(
        &archive,
        &[
            ("s3i260772.docx", docx.as_slice()),
            ("notes.txt", b"not a document"),
            ("__MACOSX/._s3i260772.docx", b"junk"),
        ],
    );
    let db = dir.path().join("scas.db");

    let outcome = ingest_zip(&archive, &db, &ZipIngestOptions::default()).expect("ingest zip");
    assert_eq!(outcome.archive, archive);
    assert_eq!(outcome.archive_stem, "33129-1-020");
    assert_eq!(outcome.selected_member, "s3i260772.docx");
    assert_eq!(outcome.doc_id, "33129-1-020");
    assert_eq!(outcome.metadata.doc_id, "33129-1-020");
    assert_eq!(outcome.metadata.doc_number, "33129-1");
    assert_eq!(outcome.metadata.nf_name, "LI baseline");
    assert_eq!(outcome.metadata.version, "020");
    assert_eq!(outcome.metadata.release, 0);

    assert_eq!(outcome.document.doc_file, "33129-1-020.md");
    assert_eq!(outcome.document.sections.len(), 1);
    let section = &outcome.document.sections[0];
    assert_eq!(section.section_nr, "4.2.1");
    assert_eq!(section.section_title, "Integrity verification");
    assert_eq!(section.req_name, "Integrity verification");
    assert_eq!(section.testcases.len(), 1);
    assert_eq!(section.testcases[0].test_name, "TC_INTEGRITY");
    assert!(
        outcome.parse_warnings.is_empty(),
        "{:?}",
        outcome.parse_warnings
    );
    assert!(outcome.ingest_outcome.warnings.is_empty());
    assert!(!outcome.ingest_outcome.existing_doc);
    assert_eq!(outcome.ingest_outcome.new_tests, 1);
    assert_eq!(outcome.ingest_outcome.total_tests, 1);

    assert!(outcome
        .logs
        .iter()
        .any(|line| line == "Renaming document s3i260772.docx -> 33129-1-020.docx"));
    assert!(outcome.logs.iter().any(|line| line
        == "LI baseline: 33129-1-020: New Document (1 new/modified tests of 1 total tests)"));
    assert_eq!(
        outcome.warnings,
        vec![format!(
            "Invalid file [notes.txt] found unzipping {}.",
            archive.display()
        )]
    );

    let conn = Connection::open(&db).expect("open db");
    let (doc_id, doc_number, nf_name, release): (String, String, String, i64) = conn
        .query_row(
            "SELECT doc_id, doc_number, nf_name, release FROM doc",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("doc row");
    assert_eq!(doc_id, "33129-1-020");
    assert_eq!(doc_number, "33129-1");
    assert_eq!(nf_name, "LI baseline");
    assert_eq!(release, 0);
    let (test_name, section_nr, purpose, evidence): (String, String, String, String) = conn
        .query_row(
            "SELECT test_name, section_nr, purpose, evidence_form FROM test",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("test row");
    assert_eq!(test_name, "TC_INTEGRITY");
    assert_eq!(section_nr, "4.2.1");
    assert_eq!(purpose, "Verify the check.");
    assert_eq!(evidence, "Screenshot");
    assert_eq!(count_rows(&db, "doc"), 1);
    assert_eq!(count_rows(&db, "test"), 1);
    assert_eq!(count_rows(&db, "test_to_doc"), 1);
    drop(conn);

    let second = ingest_zip(&archive, &db, &ZipIngestOptions::default()).expect("re-ingest zip");
    assert!(second.ingest_outcome.existing_doc);
    assert!(!second.ingest_outcome.metadata_updated);
    assert_eq!(second.ingest_outcome.new_tests, 0);
    assert_eq!(second.ingest_outcome.total_tests, 0);
    assert_eq!(count_rows(&db, "doc"), 1);
    assert_eq!(count_rows(&db, "test"), 1);
    assert_eq!(count_rows(&db, "test_to_doc"), 1);
}

#[test]
fn doc_archive_uses_injected_converter_and_canonical_rename() {
    let dir = tempdir().expect("tempdir");
    let archive = dir.path().join("33216-i00.zip");
    write_zip(
        &archive,
        &[
            ("draft-upload.doc", b"legacy doc payload"),
            ("readme.txt", b"ignored"),
        ],
    );
    let db = dir.path().join("scas.db");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let converter = RecordingConverter {
        calls: Arc::clone(&calls),
    };
    let options = ZipIngestOptions {
        converter: Some(&converter),
        conversion_timeout: Duration::from_secs(7),
        ..ZipIngestOptions::default()
    };

    let outcome = ingest_zip(&archive, &db, &options).expect("ingest .doc zip");
    let calls = calls.lock().expect("lock calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].path.file_name().and_then(|name| name.to_str()),
        Some("draft-upload.doc")
    );
    assert_eq!(calls[0].timeout, Duration::from_secs(7));
    assert_eq!(calls[0].bytes, b"legacy doc payload");
    drop(calls);

    assert_eq!(outcome.selected_member, "draft-upload.doc");
    assert_eq!(outcome.doc_id, "33216-i00");
    assert_eq!(outcome.metadata.nf_name, "eNB");
    assert_eq!(outcome.metadata.version, "i00");
    assert_eq!(outcome.metadata.release, 18);
    assert!(outcome
        .logs
        .iter()
        .any(|line| line == "Renaming document draft-upload.doc -> 33216-i00.doc"));
    assert!(outcome.warnings.iter().any(|line| line
        == &format!(
            "Invalid file [readme.txt] found unzipping {}.",
            archive.display()
        )));
    assert_eq!(count_rows(&db, "doc"), 1);
    assert_eq!(count_rows(&db, "test"), 1);
    assert_eq!(
        outcome.document.sections[0].testcases[0].test_name,
        "TC_DOC"
    );
}

#[test]
fn doc_archive_missing_or_failing_converter_leaves_database_untouched() {
    let dir = tempdir().expect("tempdir");
    let archive = dir.path().join("33216-i00.zip");
    write_zip(&archive, &[("legacy.doc", b"legacy doc payload")]);

    let missing_db = dir.path().join("missing.db");
    let error = ingest_zip(&archive, &missing_db, &ZipIngestOptions::default())
        .expect_err("missing converter must fail");
    assert!(matches!(error, ZipIngestError::MissingConverter { .. }));
    assert!(!missing_db.exists());

    let failing_db = dir.path().join("failing.db");
    let converter = FailingConverter;
    let options = ZipIngestOptions::with_converter(&converter);
    let error = ingest_zip(&archive, &failing_db, &options).expect_err("converter failure");
    assert!(matches!(
        error,
        ZipIngestError::Convert(DocConvertError::ExitStatus { .. })
    ));
    assert!(!failing_db.exists());
}

#[test]
fn safety_rejects_traversal_symlink_invalid_and_oversized_archives() {
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");
    let docx = synthetic_docx("TC_SAFE");

    let escape_leaf = format!("glue_zip_ingest_escape_{}.docx", std::process::id());
    let escape_member = format!("../{escape_leaf}");
    let traversal = dir.path().join("33511-k10.zip");
    write_zip(&traversal, &[(escape_member.as_str(), docx.as_slice())]);
    let error =
        ingest_zip(&traversal, &db, &ZipIngestOptions::default()).expect_err("zip-slip rejected");
    assert!(matches!(
        error,
        ZipIngestError::Archive(ArchiveError::InvalidMemberName { .. })
    ));
    assert!(!db.exists());
    assert!(!std::env::temp_dir().join(&escape_leaf).exists());

    let invalid = dir.path().join("33512-j00.zip");
    fs::write(&invalid, b"not a zip archive").expect("write invalid archive");
    let error =
        ingest_zip(&invalid, &db, &ZipIngestOptions::default()).expect_err("invalid zip rejected");
    assert!(matches!(
        error,
        ZipIngestError::Archive(ArchiveError::InvalidZip(_))
    ));
    assert!(!db.exists());

    let symlink = dir.path().join("33513-j00.zip");
    write_symlink_zip(&symlink, &docx);
    let error = ingest_zip(&symlink, &db, &ZipIngestOptions::default())
        .expect_err("symlink member rejected");
    assert!(matches!(
        error,
        ZipIngestError::Archive(ArchiveError::UnsupportedMember { .. })
    ));
    assert!(!db.exists());

    let oversized = dir.path().join("33514-j00.zip");
    write_zip(&oversized, &[("33514-j00.docx", docx.as_slice())]);
    let options = ZipIngestOptions::default().limits(ZipLimits {
        max_member_bytes: 16,
        ..ZipLimits::default()
    });
    let error = ingest_zip(&oversized, &db, &options).expect_err("oversized member rejected");
    assert!(matches!(
        error,
        ZipIngestError::Archive(ArchiveError::MemberTooLarge { .. })
    ));
    assert!(!db.exists());
}

#[test]
fn archive_without_a_unique_or_matching_document_is_rejected() {
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("scas.db");
    let first = synthetic_docx("TC_A");
    let second = synthetic_docx("TC_B");
    let ambiguous = dir.path().join("33511-k10.zip");
    write_zip(
        &ambiguous,
        &[
            ("alpha.docx", first.as_slice()),
            ("beta.docx", second.as_slice()),
        ],
    );
    let error =
        ingest_zip(&ambiguous, &db, &ZipIngestOptions::default()).expect_err("ambiguous docs");
    assert!(matches!(error, ZipIngestError::NoDocumentSelected { .. }));
    assert!(!db.exists());

    let empty = dir.path().join("33512-j00.zip");
    write_zip(&empty, &[("readme.txt", b"nothing to ingest")]);
    let error = ingest_zip(&empty, &db, &ZipIngestOptions::default()).expect_err("no documents");
    assert!(matches!(
        error,
        ZipIngestError::Archive(ArchiveError::NoDocuments { .. })
    ));
    assert!(!db.exists());
}

#[test]
fn directory_mode_sorts_archives_continues_on_errors_and_ignores_non_zip() {
    let dir = tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archives");
    fs::create_dir_all(&archive_dir).expect("create archive dir");
    let db = dir.path().join("scas.db");

    let docx_a = synthetic_docx("TC_DIR_A");
    let docx_c = synthetic_docx("TC_DIR_C");
    write_zip(
        &archive_dir.join("33516-j00.zip"),
        &[("33516-j00.docx", docx_a.as_slice())],
    );
    fs::write(archive_dir.join("33517-j00.zip"), b"corrupt zip").expect("write bad zip");
    write_zip(
        &archive_dir.join("33518-j00.zip"),
        &[("draft-late.docx", docx_c.as_slice())],
    );
    fs::write(archive_dir.join("notes.txt"), b"ignored").expect("write non-zip");
    fs::write(archive_dir.join("ignored.doc"), b"ignored").expect("write non-zip doc");
    fs::create_dir(archive_dir.join("nested.zip")).expect("create directory named .zip");

    let outcome =
        ingest_zip_dir(&archive_dir, &db, &ZipIngestOptions::default()).expect("ingest dir");
    assert_eq!(outcome.processed, 3);
    assert_eq!(outcome.succeeded, 2);
    assert_eq!(outcome.failed, 1);
    assert!(!outcome.is_success());
    assert_eq!(outcome.results.len(), 3);

    let names: Vec<String> = outcome
        .results
        .iter()
        .map(|result| {
            result
                .archive
                .file_name()
                .expect("archive name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        names,
        vec!["33516-j00.zip", "33517-j00.zip", "33518-j00.zip"]
    );
    assert!(outcome.results[0].is_success());
    assert!(!outcome.results[1].is_success());
    assert!(outcome.results[2].is_success());
    assert!(outcome.results[1]
        .error_line()
        .expect("error line")
        .contains("33517-j00.zip"));
    assert_eq!(outcome.errors.len(), 1);
    assert!(outcome.errors[0].contains("33517-j00.zip"));

    let success_outcome = outcome.results[2]
        .result
        .as_ref()
        .expect("successful result");
    assert_eq!(success_outcome.doc_id, "33518-j00");
    assert!(success_outcome
        .logs
        .iter()
        .any(|line| line == "Renaming document draft-late.docx -> 33518-j00.docx"));

    let conn = Connection::open(&db).expect("open db");
    let docs: Vec<String> = conn
        .prepare("SELECT doc_id FROM doc ORDER BY doc_id")
        .expect("prepare docs")
        .query_map([], |row| row.get(0))
        .expect("query docs")
        .map(Result::unwrap)
        .collect();
    assert_eq!(docs, vec!["33516-j00", "33518-j00"]);
    let tests: Vec<String> = conn
        .prepare("SELECT test_name FROM test ORDER BY test_name")
        .expect("prepare tests")
        .query_map([], |row| row.get(0))
        .expect("query tests")
        .map(Result::unwrap)
        .collect();
    assert_eq!(tests, vec!["TC_DIR_A", "TC_DIR_C"]);
}
