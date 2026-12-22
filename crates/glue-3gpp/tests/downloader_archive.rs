use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use glue_3gpp::downloader::{
    extract_spec, process_archive, validate_zip, ArchiveError, ArchiveProcessor, ConvertError,
    DocConverter, ProcessOptions, ProcessorError, ZipLimits,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

struct ZipEntry<'a> {
    name: &'a str,
    data: &'a [u8],
    compression: CompressionMethod,
    external_attributes: Option<u32>,
}

impl<'a> ZipEntry<'a> {
    fn stored(name: &'a str, data: &'a [u8]) -> Self {
        Self {
            name,
            data,
            compression: CompressionMethod::Stored,
            external_attributes: None,
        }
    }

    fn deflated(name: &'a str, data: &'a [u8]) -> Self {
        Self {
            name,
            data,
            compression: CompressionMethod::Deflated,
            external_attributes: None,
        }
    }

    fn with_attrs(mut self, attributes: u32) -> Self {
        self.external_attributes = Some(attributes);
        self
    }
}

fn make_zip(path: &Path, entries: &[ZipEntry<'_>]) -> PathBuf {
    let file = File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    for entry in entries {
        let mut options = SimpleFileOptions::default().compression_method(entry.compression);
        if let Some(attributes) = entry.external_attributes {
            options = options.external_attributes(attributes);
        }
        writer.start_file(entry.name, options).unwrap();
        writer.write_all(entry.data).unwrap();
    }
    writer.finish().unwrap();
    path.to_path_buf()
}

fn simple_zip(path: &Path, members: &[(&str, &str)]) -> PathBuf {
    let entries: Vec<ZipEntry<'_>> = members
        .iter()
        .map(|(name, data)| ZipEntry::stored(name, data.as_bytes()))
        .collect();
    make_zip(path, &entries)
}

fn doc_zip(path: &Path, docs: &[&str]) -> PathBuf {
    let entries: Vec<ZipEntry<'_>> = docs
        .iter()
        .map(|name| ZipEntry::stored(name, b"document"))
        .collect();
    make_zip(path, &entries)
}

fn corrupt_first_occurrence(path: &Path, marker: &[u8]) {
    let mut bytes = fs::read(path).unwrap();
    let position = bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("marker must exist in archive");
    bytes[position] ^= 0xff;
    fs::write(path, bytes).unwrap();
}

type ConvertFn = Box<dyn Fn(&Path, Duration) -> Result<PathBuf, ConvertError> + Send + Sync>;

struct FakeConverter {
    behavior: ConvertFn,
    calls: Mutex<Vec<PathBuf>>,
    timeouts: Mutex<Vec<Duration>>,
}

impl FakeConverter {
    fn new<F>(behavior: F) -> Self
    where
        F: Fn(&Path, Duration) -> Result<PathBuf, ConvertError> + Send + Sync + 'static,
    {
        Self {
            behavior: Box::new(behavior),
            calls: Mutex::new(Vec::new()),
            timeouts: Mutex::new(Vec::new()),
        }
    }

    fn succeed() -> Self {
        Self::new(|doc, _| {
            let pdf = doc.with_extension("pdf");
            fs::write(&pdf, b"%PDF-1.4 fake").unwrap();
            Ok(pdf)
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    fn timeouts(&self) -> Vec<Duration> {
        self.timeouts.lock().unwrap().clone()
    }
}

impl DocConverter for FakeConverter {
    fn convert(&self, doc_path: &Path, timeout: Duration) -> Result<PathBuf, ConvertError> {
        self.calls.lock().unwrap().push(doc_path.to_path_buf());
        self.timeouts.lock().unwrap().push(timeout);
        (self.behavior)(doc_path, timeout)
    }
}

#[test]
fn extract_spec_extracts_documents_case_insensitively_and_skips_macos_junk() {
    let temp = tempdir().unwrap();
    let zip_path = make_zip(
        &temp.path().join("33117-k20.zip"),
        &[
            ZipEntry::stored("33117-k20.DOCX", b"docx-data"),
            ZipEntry::stored("33117-k20-annex.doc", b"doc-data"),
            ZipEntry::stored("__MACOSX/._33117-k20.DOCX", b"junk"),
            ZipEntry::stored("._33117-k20.doc", b"junk2"),
            ZipEntry::stored("readme.txt", b"notes"),
            ZipEntry::stored("nested/dir/32123.doc", b"nested-data"),
        ],
    );
    let out = temp.path().join("out");

    let entries = validate_zip(&zip_path, &ZipLimits::default()).unwrap();
    assert_eq!(entries.len(), 6);
    assert!(
        entries
            .iter()
            .find(|entry| entry.name == "33117-k20.DOCX")
            .unwrap()
            .is_document
    );
    assert!(
        entries
            .iter()
            .find(|entry| entry.name == "__MACOSX/._33117-k20.DOCX")
            .unwrap()
            .is_junk
    );
    assert!(
        !entries
            .iter()
            .find(|entry| entry.name == "__MACOSX/._33117-k20.DOCX")
            .unwrap()
            .is_document
    );
    assert!(
        !entries
            .iter()
            .find(|entry| entry.name == "readme.txt")
            .unwrap()
            .is_document
    );

    let extracted = extract_spec(&zip_path, &out, &ZipLimits::default()).unwrap();
    assert_eq!(
        extracted.members,
        [
            "33117-k20.DOCX",
            "33117-k20-annex.doc",
            "nested/dir/32123.doc"
        ]
    );
    assert_eq!(
        extracted.paths,
        [
            out.join("33117-k20.DOCX"),
            out.join("33117-k20-annex.doc"),
            out.join("32123.doc")
        ]
    );
    assert_eq!(fs::read(out.join("33117-k20.DOCX")).unwrap(), b"docx-data");
    assert_eq!(
        fs::read(out.join("33117-k20-annex.doc")).unwrap(),
        b"doc-data"
    );
    assert_eq!(fs::read(out.join("32123.doc")).unwrap(), b"nested-data");
    assert!(!out.join("readme.txt").exists());
    assert!(!out.join("._33117-k20.doc").exists());
    assert!(zip_path.exists());

    // No temporary extraction files remain.
    let leftovers: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".glue-extract-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temps: {leftovers:?}");
}

#[test]
fn extract_spec_handles_safe_directory_entries() {
    let temp = tempdir().unwrap();
    let zip_path = temp.path().join("dirs.zip");
    {
        let file = File::create(&zip_path).unwrap();
        let mut writer = ZipWriter::new(file);
        writer
            .add_directory("folder/", SimpleFileOptions::default())
            .unwrap();
        writer
            .start_file("folder/33117-k20.docx", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"doc").unwrap();
        writer.finish().unwrap();
    }
    let out = temp.path().join("out");
    let extracted = extract_spec(&zip_path, &out, &ZipLimits::default()).unwrap();
    assert_eq!(extracted.members, ["folder/33117-k20.docx"]);
    assert_eq!(fs::read(out.join("33117-k20.docx")).unwrap(), b"doc");
}

#[test]
fn extract_spec_rejects_archive_with_only_junk_documents() {
    let temp = tempdir().unwrap();
    let zip_path = make_zip(
        &temp.path().join("junk.zip"),
        &[
            ZipEntry::stored("__MACOSX/._33117-k20.docx", b"junk"),
            ZipEntry::stored("._33117-k20.doc", b"junk"),
            ZipEntry::stored("readme.txt", b"notes"),
        ],
    );
    let out = temp.path().join("out");
    let error = extract_spec(&zip_path, &out, &ZipLimits::default()).unwrap_err();
    assert!(matches!(error, ArchiveError::NoDocuments { .. }));
    assert!(zip_path.exists());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn extract_spec_rejects_corrupt_truncated_and_crc_mismatch_archives() {
    let temp = tempdir().unwrap();
    let out = temp.path().join("out");

    let corrupt = temp.path().join("corrupt.zip");
    fs::write(&corrupt, b"not a zip").unwrap();
    assert!(matches!(
        validate_zip(&corrupt, &ZipLimits::default()).unwrap_err(),
        ArchiveError::InvalidZip(_)
    ));
    assert!(matches!(
        extract_spec(&corrupt, &out, &ZipLimits::default()).unwrap_err(),
        ArchiveError::InvalidZip(_)
    ));
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);

    let valid = doc_zip(&temp.path().join("valid.zip"), &["33117-k20.docx"]);
    let full = fs::read(&valid).unwrap();
    let truncated = temp.path().join("truncated.zip");
    fs::write(&truncated, &full[..full.len() / 2]).unwrap();
    assert!(matches!(
        validate_zip(&truncated, &ZipLimits::default()).unwrap_err(),
        ArchiveError::InvalidZip(_)
    ));

    // A corrupt non-document member fails validation too (legacy testzip).
    let mismatch = make_zip(
        &temp.path().join("mismatch.zip"),
        &[
            ZipEntry::stored("33117-k20.docx", b"valid-document"),
            ZipEntry::stored("data.bin", b"UNIQUE-CORRUPT-MARKER-0123456789"),
        ],
    );
    validate_zip(&mismatch, &ZipLimits::default()).unwrap();
    corrupt_first_occurrence(&mismatch, b"UNIQUE-CORRUPT-MARKER");
    let error = validate_zip(&mismatch, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::CrcMismatch { .. }),
        "{error:?}"
    );
    let error = extract_spec(&mismatch, &out, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::CrcMismatch { .. }),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn extract_spec_rejects_traversal_absolute_backslash_and_drive_member_names() {
    let temp = tempdir().unwrap();
    let out = temp.path().join("out");
    let cases: &[(&str, bool)] = &[
        ("../evil.doc", true),
        ("nested/../../evil.doc", true),
        ("/tmp/evil.doc", true),
        ("..\\evil.doc", true),
        ("C:/evil.doc", true),
        ("C:evil.doc", true),
        ("../evil.txt", false),
    ];
    for (index, (name, is_doc)) in cases.iter().enumerate() {
        let zip_path = simple_zip(
            &temp.path().join(format!("unsafe-{index}.zip")),
            &[(name, if *is_doc { "doc" } else { "text" })],
        );
        let error = validate_zip(&zip_path, &ZipLimits::default()).unwrap_err();
        assert!(
            matches!(error, ArchiveError::InvalidMemberName { .. }),
            "case {name:?}: {error:?}"
        );
        let error = extract_spec(&zip_path, &out, &ZipLimits::default()).unwrap_err();
        assert!(
            matches!(error, ArchiveError::InvalidMemberName { .. }),
            "case {name:?}: {error:?}"
        );
        assert!(!temp.path().join("evil.doc").exists());
        assert!(!temp.path().join("evil.txt").exists());
    }
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn extract_spec_rejects_non_utf8_and_nul_member_names() {
    let temp = tempdir().unwrap();
    let out = temp.path().join("out");

    // Write a ZIP with a non-UTF-8 member name using the raw name option.
    let non_utf8 = temp.path().join("non-utf8.zip");
    {
        let file = File::create(&non_utf8).unwrap();
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().name(b"bad\xff.doc");
        writer.start_file_with_options(options).unwrap();
        writer.write_all(b"doc").unwrap();
        writer.finish().unwrap();
    }
    let error = validate_zip(&non_utf8, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::InvalidMemberName { .. }),
        "{error:?}"
    );
    assert!(extract_spec(&non_utf8, &out, &ZipLimits::default()).is_err());

    let nul = temp.path().join("nul.zip");
    {
        let file = File::create(&nul).unwrap();
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().name(b"bad\0.doc");
        writer.start_file_with_options(options).unwrap();
        writer.write_all(b"doc").unwrap();
        writer.finish().unwrap();
    }
    let error = validate_zip(&nul, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::InvalidMemberName { .. }),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn extract_spec_rejects_symlinks_special_entries_and_directory_mode_mismatches() {
    let temp = tempdir().unwrap();
    let out = temp.path().join("out");

    let symlink = make_zip(
        &temp.path().join("symlink.zip"),
        &[ZipEntry::stored("link.doc", b"../target").with_attrs(0o120_777 << 16)],
    );
    let error = extract_spec(&symlink, &out, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::UnsupportedMember { .. }),
        "{error:?}"
    );

    let special = make_zip(
        &temp.path().join("special.zip"),
        &[ZipEntry::stored("fifo.txt", b"").with_attrs(0o010_644 << 16)],
    );
    let error = validate_zip(&special, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::UnsupportedMember { .. }),
        "{error:?}"
    );

    let dir_mode_without_slash = make_zip(
        &temp.path().join("dir-mode.zip"),
        &[ZipEntry::stored("dir.doc", b"doc").with_attrs(0o040_755 << 16)],
    );
    let error = validate_zip(&dir_mode_without_slash, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::UnsupportedMember { .. }),
        "{error:?}"
    );

    let file_mode_with_slash = make_zip(
        &temp.path().join("file-mode.zip"),
        &[ZipEntry::stored("dir/", b"").with_attrs(0o100_644 << 16)],
    );
    let error = validate_zip(&file_mode_with_slash, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::UnsupportedMember { .. }),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn zip_limits_enforce_entries_member_size_total_size_and_compression_ratio() {
    let temp = tempdir().unwrap();
    let out = temp.path().join("out");

    let entries_zip = doc_zip(&temp.path().join("many.zip"), &["a.doc", "b.doc", "c.docx"]);
    let limits = ZipLimits {
        max_entries: 2,
        ..ZipLimits::default()
    };
    let error = validate_zip(&entries_zip, &limits).unwrap_err();
    assert!(
        matches!(error, ArchiveError::TooManyEntries { count: 3, limit: 2 }),
        "{error:?}"
    );

    let big = vec![b'a'; 100];
    let big_zip = make_zip(
        &temp.path().join("big.zip"),
        &[ZipEntry::stored("big.doc", &big)],
    );
    let limits = ZipLimits {
        max_member_bytes: 50,
        max_total_bytes: 1000,
        ..ZipLimits::default()
    };
    let error = extract_spec(&big_zip, &out, &limits).unwrap_err();
    assert!(
        matches!(
            error,
            ArchiveError::MemberTooLarge {
                size: 100,
                limit: 50,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);

    let two_zip = make_zip(
        &temp.path().join("two.zip"),
        &[
            ZipEntry::stored("one.doc", &big),
            ZipEntry::stored("two.doc", &big),
        ],
    );
    let limits = ZipLimits {
        max_member_bytes: 100,
        max_total_bytes: 150,
        ..ZipLimits::default()
    };
    let error = validate_zip(&two_zip, &limits).unwrap_err();
    assert!(
        matches!(
            error,
            ArchiveError::TotalTooLarge {
                total: 200,
                limit: 150
            }
        ),
        "{error:?}"
    );

    let zeros = vec![0u8; 100_000];
    let bomb_zip = make_zip(
        &temp.path().join("bomb.zip"),
        &[ZipEntry::deflated("bomb.docx", &zeros)],
    );
    let limits = ZipLimits {
        max_compression_ratio: 10.0,
        ..ZipLimits::default()
    };
    let error = validate_zip(&bomb_zip, &limits).unwrap_err();
    assert!(
        matches!(error, ArchiveError::CompressionRatioExceeded { .. }),
        "{error:?}"
    );
    let error = extract_spec(&bomb_zip, &out, &limits).unwrap_err();
    assert!(
        matches!(error, ArchiveError::CompressionRatioExceeded { .. }),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);

    // Zero-sized members do not trip the ratio check.
    let empty_zip = make_zip(
        &temp.path().join("empty.zip"),
        &[
            ZipEntry::stored("empty.doc", b""),
            ZipEntry::stored("also-empty.docx", b""),
        ],
    );
    let limits = ZipLimits {
        max_compression_ratio: 0.5,
        ..ZipLimits::default()
    };
    let extracted = extract_spec(&empty_zip, &out, &limits).unwrap();
    assert_eq!(extracted.members.len(), 2);
    assert_eq!(fs::metadata(out.join("empty.doc")).unwrap().len(), 0);
}

#[test]
fn extract_spec_rejects_duplicate_document_basenames() {
    let temp = tempdir().unwrap();
    let out = temp.path().join("out");
    let zip_path = make_zip(
        &temp.path().join("dupes.zip"),
        &[
            ZipEntry::stored("one/33117-k20.docx", b"doc"),
            ZipEntry::stored("two/33117-k20.DOCX", b"doc"),
        ],
    );
    let error = extract_spec(&zip_path, &out, &ZipLimits::default()).unwrap_err();
    assert!(
        matches!(error, ArchiveError::DuplicateDestination { .. }),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn process_archive_noop_extract_only_and_corrupt_or_empty_archive_cases() {
    let temp = tempdir().unwrap();
    let converter = FakeConverter::succeed();

    // Neither extract nor pdf: success no-op, archive untouched.
    let zip_path = doc_zip(&temp.path().join("33117-k20.zip"), &["33117-k20.docx"]);
    let options = ProcessOptions {
        extract: false,
        pdf: false,
        purge: true,
        ..ProcessOptions::default()
    };
    let result = process_archive(&zip_path, temp.path(), &converter, &options);
    assert!(result.success);
    assert!(result.extracted.is_empty());
    assert!(result.converted.is_empty());
    assert!(result.failures.is_empty());
    assert!(zip_path.exists());
    assert!(!temp.path().join("33117-k20.docx").exists());
    assert!(converter.calls().is_empty());

    // Extract only, no purge: document and archive remain.
    let options = ProcessOptions {
        extract: true,
        pdf: false,
        purge: false,
        ..ProcessOptions::default()
    };
    let result = process_archive(&zip_path, temp.path(), &converter, &options);
    assert!(result.success);
    assert_eq!(result.extracted, [temp.path().join("33117-k20.docx")]);
    assert!(temp.path().join("33117-k20.docx").exists());
    assert!(zip_path.exists());

    // Extract only with purge: document remains, archive removed.
    let options = ProcessOptions {
        extract: true,
        pdf: false,
        purge: true,
        ..ProcessOptions::default()
    };
    let result = process_archive(&zip_path, temp.path(), &converter, &options);
    assert!(result.success);
    assert!(temp.path().join("33117-k20.docx").exists());
    assert!(!zip_path.exists());

    // Corrupt archive: failure detail includes stem, archive kept.
    let corrupt = temp.path().join("33118-k20.zip");
    fs::write(&corrupt, b"not a zip").unwrap();
    let options = ProcessOptions {
        extract: true,
        pdf: false,
        purge: true,
        ..ProcessOptions::default()
    };
    let result = process_archive(&corrupt, temp.path(), &converter, &options);
    assert!(!result.success);
    assert_eq!(result.failure_count, 1);
    assert_eq!(result.failures.len(), 1);
    assert!(
        result.failures[0].contains("33118-k20"),
        "{:?}",
        result.failures
    );
    assert!(corrupt.exists());

    // Archive without documents: failure, archive kept.
    let empty = simple_zip(&temp.path().join("33119-k20.zip"), &[("readme.txt", "x")]);
    let result = process_archive(&empty, temp.path(), &converter, &options);
    assert!(!result.success);
    assert_eq!(result.failure_count, 1);
    assert!(
        result.failures[0].contains("33119-k20"),
        "{:?}",
        result.failures
    );
    assert!(empty.exists());
}

#[test]
fn process_archive_converts_multiple_documents_and_purges() {
    let temp = tempdir().unwrap();
    let zip_path = doc_zip(
        &temp.path().join("33117-k20.zip"),
        &["33117-k20.docx", "33117-k20-annex.docx"],
    );
    let converter = FakeConverter::succeed();
    let timeout = Duration::from_millis(1234);
    let options = ProcessOptions {
        extract: false,
        pdf: true,
        purge: true,
        timeout,
        limits: ZipLimits::default(),
    };

    let result = process_archive(&zip_path, temp.path(), &converter, &options);
    assert!(result.success, "{:?}", result.failures);
    assert_eq!(result.failure_count, 0);
    assert_eq!(result.extracted.len(), 2);
    assert_eq!(result.converted.len(), 2);
    assert_eq!(
        converter.calls(),
        ["33117-k20.docx", "33117-k20-annex.docx"]
    );
    assert_eq!(converter.timeouts(), [timeout, timeout]);
    assert!(!zip_path.exists());
    assert!(!temp.path().join("33117-k20.docx").exists());
    assert!(!temp.path().join("33117-k20-annex.docx").exists());
    assert!(temp.path().join("33117-k20.pdf").exists());
    assert!(temp.path().join("33117-k20-annex.pdf").exists());
}

#[test]
fn process_archive_keeps_failed_source_and_archive_but_purges_successful_sources() {
    let temp = tempdir().unwrap();
    let zip_path = doc_zip(
        &temp.path().join("33117-k20.zip"),
        &["33117-k20.docx", "33117-k20-annex.docx"],
    );
    let converter = FakeConverter::new(|doc, _| {
        if doc.file_name().unwrap() == "33117-k20-annex.docx" {
            return Err(ConvertError::NotFound);
        }
        let pdf = doc.with_extension("pdf");
        fs::write(&pdf, b"%PDF-1.4 fake").unwrap();
        Ok(pdf)
    });
    let options = ProcessOptions {
        extract: false,
        pdf: true,
        purge: true,
        ..ProcessOptions::default()
    };
    let result = process_archive(&zip_path, temp.path(), &converter, &options);
    assert!(!result.success);
    assert_eq!(result.failure_count, 1);
    assert!(
        result.failures[0].contains("33117-k20"),
        "{:?}",
        result.failures
    );
    assert!(result.failures[0].contains("conversion failed"));
    assert!(result.failures[0].contains("33117-k20-annex.docx"));
    assert_eq!(result.converted, [temp.path().join("33117-k20.pdf")]);
    assert!(result.converted[0].exists());
    assert!(!temp.path().join("33117-k20.docx").exists());
    assert!(temp.path().join("33117-k20-annex.docx").exists());
    assert!(zip_path.exists());
}

#[test]
fn process_archive_preserves_existing_pdf_on_conversion_failure() {
    let temp = tempdir().unwrap();
    let zip_path = doc_zip(&temp.path().join("33117-k20.zip"), &["33117-k20.docx"]);
    let existing_pdf = temp.path().join("33117-k20.pdf");
    fs::write(&existing_pdf, b"previous-pdf").unwrap();
    let converter = FakeConverter::new(|_, _| {
        Err(ConvertError::Timeout {
            doc: PathBuf::from("doc"),
            seconds: 1.0,
        })
    });
    let options = ProcessOptions {
        extract: false,
        pdf: true,
        purge: true,
        ..ProcessOptions::default()
    };
    let result = process_archive(&zip_path, temp.path(), &converter, &options);
    assert!(!result.success);
    assert_eq!(result.failure_count, 1);
    assert!(result.failures[0].contains("timed out"));
    assert_eq!(fs::read(&existing_pdf).unwrap(), b"previous-pdf");
    assert!(temp.path().join("33117-k20.docx").exists());
    assert!(zip_path.exists());
}

#[test]
fn archive_processor_rejects_zero_jobs() {
    let converter = Arc::new(FakeConverter::succeed());
    let error = ArchiveProcessor::new(0, converter, ProcessOptions::default())
        .err()
        .unwrap();
    assert!(matches!(error, ProcessorError::InvalidJobs));
}

#[test]
fn archive_processor_runs_conversions_in_parallel() {
    struct Gate {
        state: Mutex<(usize, usize, usize)>,
        cv: Condvar,
    }
    impl Gate {
        // (arrived, active, max_active)
        fn arrive(&self) -> Result<(), ()> {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            state.1 += 1;
            state.2 = state.2.max(state.1);
            if state.0 >= 2 {
                self.cv.notify_all();
                state.1 -= 1;
                return Ok(());
            }
            let (mut state, wait) = self
                .cv
                .wait_timeout_while(state, Duration::from_secs(3), |state| state.0 < 2)
                .unwrap();
            let ok = !wait.timed_out();
            state.1 -= 1;
            if ok {
                Ok(())
            } else {
                Err(())
            }
        }
    }

    let temp = tempdir().unwrap();
    let zip1 = doc_zip(&temp.path().join("33116-j00.zip"), &["33116-j00.docx"]);
    let zip2 = doc_zip(&temp.path().join("33117-j00.zip"), &["33117-j00.docx"]);
    let gate = Arc::new(Gate {
        state: Mutex::new((0, 0, 0)),
        cv: Condvar::new(),
    });
    let converter = Arc::new(FakeConverter::new({
        let gate = Arc::clone(&gate);
        move |doc, _| {
            if gate.arrive().is_err() {
                return Err(ConvertError::NotFound);
            }
            let pdf = doc.with_extension("pdf");
            fs::write(&pdf, b"%PDF-1.4 fake").unwrap();
            Ok(pdf)
        }
    }));
    let options = ProcessOptions {
        pdf: true,
        ..ProcessOptions::default()
    };
    let processor = ArchiveProcessor::new(2, converter, options).unwrap();
    processor.submit(&zip1, temp.path()).unwrap();
    processor.submit(&zip2, temp.path()).unwrap();
    let summary = processor.close();
    assert_eq!(summary.processed, 2);
    assert_eq!(summary.succeeded, 2);
    assert_eq!(summary.failed, 0);
    assert!(summary.failures.is_empty());
    assert_eq!(gate.state.lock().unwrap().2, 2);
    assert!(temp.path().join("33116-j00.pdf").exists());
    assert!(temp.path().join("33117-j00.pdf").exists());
}

#[test]
fn archive_processor_bounds_pending_queue_and_blocks_submit_when_full() {
    struct BlockFirst {
        state: Mutex<(usize, bool, bool)>,
        cv: Condvar,
    }
    impl BlockFirst {
        fn convert(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            if state.0 == 1 {
                state.2 = true;
                self.cv.notify_all();
                while !state.1 {
                    state = self.cv.wait(state).unwrap();
                }
            }
        }
        fn wait_started(&self) {
            let mut state = self.state.lock().unwrap();
            while !state.2 {
                let (next, _) = self.cv.wait_timeout(state, Duration::from_secs(3)).unwrap();
                state = next;
            }
        }
        fn release(&self) {
            let mut state = self.state.lock().unwrap();
            state.1 = true;
            self.cv.notify_all();
        }
    }

    let temp = tempdir().unwrap();
    let zip1 = doc_zip(&temp.path().join("1.zip"), &["33116-j00.docx"]);
    let zip2 = doc_zip(&temp.path().join("2.zip"), &["33117-j00.docx"]);
    let zip3 = doc_zip(&temp.path().join("3.zip"), &["33118-j00.docx"]);
    let block = Arc::new(BlockFirst {
        state: Mutex::new((0, false, false)),
        cv: Condvar::new(),
    });
    let converter = Arc::new(FakeConverter::new({
        let block = Arc::clone(&block);
        move |doc, _| {
            block.convert();
            let pdf = doc.with_extension("pdf");
            fs::write(&pdf, b"%PDF-1.4 fake").unwrap();
            Ok(pdf)
        }
    }));
    let processor = ArchiveProcessor::new(
        1,
        converter,
        ProcessOptions {
            pdf: true,
            ..ProcessOptions::default()
        },
    )
    .unwrap();
    assert_eq!(processor.jobs(), 1);
    assert_eq!(processor.max_pending(), 2);

    processor.submit(&zip1, temp.path()).unwrap();
    block.wait_started();
    // jobs=1 => max pending is 2; the second submission fits without blocking.
    processor.submit(&zip2, temp.path()).unwrap();

    let (third_result, released) = thread::scope(|scope| {
        let submit_third = scope.spawn(|| processor.submit(&zip3, temp.path()));
        thread::sleep(Duration::from_millis(150));
        let blocked = !submit_third.is_finished();
        block.release();
        let result = submit_third.join().unwrap();
        (blocked, result)
    });
    assert!(
        third_result,
        "third submit should block while pending queue is full"
    );
    assert!(released.is_ok());

    let summary = processor.close();
    assert_eq!(summary.processed, 3);
    assert_eq!(summary.succeeded, 3);
    assert_eq!(summary.failed, 0);
    assert!(summary.failures.is_empty());
}

#[test]
fn archive_processor_collects_failures_and_continues_after_bad_archives_and_panics() {
    let temp = tempdir().unwrap();
    let good1 = doc_zip(&temp.path().join("good1.zip"), &["33116-j00.docx"]);
    let good2 = doc_zip(&temp.path().join("good2.zip"), &["33118-j00.docx"]);
    let corrupt = temp.path().join("bad1.zip");
    fs::write(&corrupt, b"not a zip").unwrap();
    let no_docs = simple_zip(&temp.path().join("bad2.zip"), &[("readme.txt", "x")]);
    let panicker = doc_zip(&temp.path().join("panic.zip"), &["panic.docx"]);

    let converter = Arc::new(FakeConverter::new(|doc, _| {
        if doc.file_name().unwrap() == "panic.docx" {
            panic!("converter exploded");
        }
        if doc.file_name().unwrap() == "33118-j00.docx" {
            return Err(ConvertError::NotFound);
        }
        let pdf = doc.with_extension("pdf");
        fs::write(&pdf, b"%PDF-1.4 fake").unwrap();
        Ok(pdf)
    }));
    let processor = Arc::new(
        ArchiveProcessor::new(
            2,
            converter,
            ProcessOptions {
                pdf: true,
                ..ProcessOptions::default()
            },
        )
        .unwrap(),
    );
    for archive in [&good1, &corrupt, &no_docs, &panicker, &good2] {
        processor.submit(archive, temp.path()).unwrap();
    }
    let processor = Arc::try_unwrap(processor).ok().unwrap();
    let summary = processor.close();
    assert_eq!(summary.processed, 5);
    assert_eq!(summary.succeeded, 1);
    assert_eq!(summary.failed, 4);
    assert_eq!(summary.failures.len(), 4);
    assert!(summary.failures.iter().any(|line| line.contains("bad1")));
    assert!(summary.failures.iter().any(|line| line.contains("bad2")));
    assert!(summary.failures.iter().any(|line| line.contains("panic")));
    assert!(summary.failures.iter().any(|line| line.contains("good2")));
    assert!(!summary.is_success());
    assert!(temp.path().join("33116-j00.pdf").exists());
}

#[test]
fn archive_processor_drop_joins_workers_and_releases_converter() {
    let temp = tempdir().unwrap();
    let zip_path = doc_zip(&temp.path().join("33117-k20.zip"), &["33117-k20.docx"]);
    let converter: Arc<dyn DocConverter> = Arc::new(FakeConverter::succeed());
    let processor = ArchiveProcessor::new(
        2,
        Arc::clone(&converter),
        ProcessOptions {
            pdf: true,
            ..ProcessOptions::default()
        },
    )
    .unwrap();
    processor.submit(&zip_path, temp.path()).unwrap();
    drop(processor);
    assert_eq!(Arc::strong_count(&converter), 1);
    assert!(temp.path().join("33117-k20.pdf").exists());
}

#[test]
fn archive_processor_respects_jobs_concurrency_bound() {
    let temp = tempdir().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let converter = Arc::new(FakeConverter::new({
        let active = Arc::clone(&active);
        let max_active = Arc::clone(&max_active);
        move |doc, _| {
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(current, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(40));
            active.fetch_sub(1, Ordering::SeqCst);
            let pdf = doc.with_extension("pdf");
            fs::write(&pdf, b"%PDF-1.4 fake").unwrap();
            Ok(pdf)
        }
    }));
    let processor = ArchiveProcessor::new(
        2,
        converter,
        ProcessOptions {
            pdf: true,
            ..ProcessOptions::default()
        },
    )
    .unwrap();
    for index in 0..6 {
        let zip = doc_zip(
            &temp.path().join(format!("{index}.zip")),
            &[&format!("{index}.docx")],
        );
        processor.submit(&zip, temp.path()).unwrap();
    }
    let summary = processor.close();
    assert_eq!(summary.processed, 6);
    assert_eq!(summary.succeeded, 6);
    let observed = max_active.load(Ordering::SeqCst);
    assert!(observed <= 2, "observed {observed} concurrent conversions");
    assert!(
        observed >= 2,
        "expected parallel conversion, saw {observed}"
    );
}
