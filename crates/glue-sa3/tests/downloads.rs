//! S5-08 offline tests: SA3 document download planning, extension precedence,
//! execution, conditional skip/force, fallback, path containment and serde.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use glue_3gpp::transport::{
    sha256_hex_bytes, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, SkipReason, TransportError,
};
use glue_sa3::config::Sa3Settings;
use glue_sa3::downloads::{
    download_documents, execute_downloads, plan_downloads, plan_downloads_from_index,
    plan_downloads_from_names, DownloadItem, DownloadItemStatus, DownloadPlan, DownloadRequest,
    DownloadSummary, DownloadsError, DOCUMENT_EXTENSIONS,
};
use glue_sa3::index::MeetingIndex;
use glue_sa3::model::Sa3Tdoc;
use glue_sa3::paths::Sa3Paths;
use serde_json::Value;
use tempfile::tempdir;

const BASE_PATH: &str = "/tsg_sa/WG3_Security";
const MEETING: &str = "TSGS3_125_Dallas";
const DOCS_DIR: &str = "/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs";

fn settings() -> Sa3Settings {
    Sa3Settings {
        paths: Sa3Paths {
            state_dir: PathBuf::from("/tmp/glue-sa3-downloads-test/state"),
            workbooks_dir: PathBuf::from("/tmp/glue-sa3-downloads-test/state/workbooks"),
            downloads_dir: PathBuf::from("/tmp/glue-sa3-downloads-test/state/downloads"),
            control_db_path: PathBuf::from("/tmp/glue-sa3-downloads-test/state/operations.db"),
            lock_dir: PathBuf::from("/tmp/glue-sa3-downloads-test/state/locks"),
        },
        ftp_server: "ftp.3gpp.org".to_owned(),
        ftp_port: 21,
        base_path: BASE_PATH.to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: "BSI".to_owned(),
        timeout_secs: 30,
    }
}

fn tdoc(name: &str) -> Sa3Tdoc {
    Sa3Tdoc {
        tdoc: name.to_owned(),
        ..Sa3Tdoc::default()
    }
}

fn file_entry(name: &str) -> RemoteEntry {
    RemoteEntry {
        name: name.to_owned(),
        size: None,
        modified: None,
        is_dir: false,
    }
}

fn dir_entry(name: &str) -> RemoteEntry {
    RemoteEntry {
        name: name.to_owned(),
        size: None,
        modified: None,
        is_dir: true,
    }
}

fn permanent(message: &str) -> TransportError {
    TransportError::PermanentStatus {
        protocol: "ftp",
        status: Some(550),
        message: message.to_owned(),
    }
}

#[derive(Debug, Clone)]
struct DownloadCall {
    remote_path: String,
    destination: PathBuf,
    options: DownloadOptions,
}

#[derive(Default)]
struct FakeCalls {
    list_dirs: Vec<String>,
    metadata_paths: Vec<String>,
    downloads: Vec<DownloadCall>,
}

struct FakeTransport {
    entries: Vec<RemoteEntry>,
    files: HashMap<String, Vec<u8>>,
    fail_downloads: HashSet<String>,
    listing_error: Option<String>,
    calls: Mutex<FakeCalls>,
}

impl FakeTransport {
    fn new(entries: Vec<RemoteEntry>) -> Self {
        Self {
            entries,
            files: HashMap::new(),
            fail_downloads: HashSet::new(),
            listing_error: None,
            calls: Mutex::new(FakeCalls::default()),
        }
    }

    fn with_file(mut self, filename: &str, content: impl AsRef<[u8]>) -> Self {
        self.files
            .insert(format!("{DOCS_DIR}/{filename}"), content.as_ref().to_vec());
        self
    }

    fn failing(mut self, filename: &str) -> Self {
        self.fail_downloads.insert(format!("{DOCS_DIR}/{filename}"));
        self
    }

    fn with_listing_error(mut self, message: &str) -> Self {
        self.listing_error = Some(message.to_owned());
        self
    }

    fn entries(&self) -> Vec<RemoteEntry> {
        self.entries.clone()
    }

    fn list_calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().list_dirs.clone()
    }

    fn download_calls(&self) -> Vec<DownloadCall> {
        self.calls.lock().unwrap().downloads.clone()
    }

    fn downloaded_paths(&self) -> Vec<String> {
        self.download_calls()
            .into_iter()
            .map(|call| call.remote_path)
            .collect()
    }
}

static NEXT_FAKE_TEMP: AtomicU64 = AtomicU64::new(0);

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.calls
            .lock()
            .unwrap()
            .list_dirs
            .push(remote_dir.to_owned());
        if let Some(message) = &self.listing_error {
            return Err(permanent(message));
        }
        Ok(self.entries.clone())
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        self.calls
            .lock()
            .unwrap()
            .metadata_paths
            .push(remote_path.to_owned());
        let Some(content) = self.files.get(remote_path) else {
            return Err(permanent(&format!("missing remote file {remote_path}")));
        };
        Ok(RemoteMetadata {
            size: Some(content.len() as u64),
            modified: None,
        })
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        self.calls.lock().unwrap().downloads.push(DownloadCall {
            remote_path: remote_path.to_owned(),
            destination: dest.to_path_buf(),
            options: options.clone(),
        });
        if self.fail_downloads.contains(remote_path) {
            return Err(permanent(&format!("simulated failure for {remote_path}")));
        }
        let content = self
            .files
            .get(remote_path)
            .ok_or_else(|| permanent(&format!("missing remote file {remote_path}")))?;
        let effective_limit = options.max_bytes.unwrap_or(u64::MAX);
        if content.len() as u64 > effective_limit {
            return Err(TransportError::TooLarge {
                limit: effective_limit,
                context: format!("download of {remote_path}"),
            });
        }

        if !options.force {
            if let Some(expected) = &options.expected_sha256 {
                if let Ok(existing) = fs::read(dest) {
                    let actual = sha256_hex_bytes(&existing);
                    if &actual == expected {
                        return Ok(DownloadOutcome {
                            path: dest.to_path_buf(),
                            status: DownloadStatus::Skipped {
                                reason: SkipReason::HashMatch,
                            },
                            size: existing.len() as u64,
                            sha256: actual,
                        });
                    }
                }
            } else if options.skip_unchanged {
                if let Ok(metadata) = fs::metadata(dest) {
                    if metadata.is_file() && metadata.len() == content.len() as u64 {
                        let existing = fs::read(dest).map_err(|source| TransportError::Io {
                            context: format!("reading existing {}", dest.display()),
                            source,
                        })?;
                        return Ok(DownloadOutcome {
                            path: dest.to_path_buf(),
                            status: DownloadStatus::Skipped {
                                reason: SkipReason::Unchanged,
                            },
                            size: metadata.len(),
                            sha256: sha256_hex_bytes(&existing),
                        });
                    }
                }
            }
        }

        let parent = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| TransportError::Io {
            context: format!("creating {}", parent.display()),
            source,
        })?;
        let sequence = NEXT_FAKE_TEMP.fetch_add(1, Ordering::SeqCst);
        let temp_path = parent.join(format!(".fake-part-{sequence}"));
        fs::write(&temp_path, content).map_err(|source| TransportError::Io {
            context: format!("writing {}", temp_path.display()),
            source,
        })?;
        if let Err(source) = fs::rename(&temp_path, dest) {
            let _ = fs::remove_file(&temp_path);
            return Err(TransportError::Io {
                context: format!("renaming to {}", dest.display()),
                source,
            });
        }
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: content.len() as u64,
            sha256: sha256_hex_bytes(content),
        })
    }
}

fn entry_names() -> Vec<&'static str> {
    vec![
        "S3-250001.doc",
        "S3-250001.docx",
        "S3-250001.pdf",
        "S3-250001.zip",
        "S3-250002.pdf",
        "S3-250002.zip",
        "unrelated.txt",
    ]
}

#[test]
fn plan_uses_legacy_extension_precedence_and_reports_missing() {
    let entries: Vec<RemoteEntry> = entry_names()
        .into_iter()
        .map(file_entry)
        .chain([
            file_entry("S3-250008.zip"),
            file_entry("S3-250008.pdf"),
            dir_entry("S3-250009.pdf"),
            file_entry("S3-250010.PDF"),
        ])
        .collect();
    let docs = vec![
        tdoc("S3-250001"),
        tdoc("S3-250002"),
        tdoc("S3-250003"),
        tdoc("S3-250008"),
        tdoc("S3-250009"),
        tdoc("S3-250010"),
    ];

    let plan = plan_downloads(&docs, &entries).unwrap();
    assert_eq!(plan.items.len(), 6);
    assert!(plan.duplicates.is_empty());
    assert_eq!(plan.counts.total, 6);
    assert_eq!(plan.counts.present, 3);
    assert_eq!(plan.counts.missing, 3);
    assert_eq!(plan.counts.duplicates, 0);
    assert!(!plan.all_missing());

    let first = &plan.items[0];
    assert_eq!(first.tdoc, "S3-250001");
    assert!(first.present);
    assert_eq!(first.selected_extension.as_deref(), Some(".doc"));
    assert_eq!(first.remote_filename.as_deref(), Some("S3-250001.doc"));
    assert_eq!(first.destination_filename.as_deref(), Some("S3-250001.doc"));
    assert_eq!(
        first.candidates,
        DOCUMENT_EXTENSIONS
            .iter()
            .map(|ext| format!("S3-250001{ext}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        first.available_candidates,
        vec![
            "S3-250001.doc",
            "S3-250001.docx",
            "S3-250001.pdf",
            "S3-250001.zip"
        ]
    );

    // Only pdf+zip present picks pdf.
    let second = &plan.items[1];
    assert_eq!(second.selected_extension.as_deref(), Some(".pdf"));
    assert_eq!(second.remote_filename.as_deref(), Some("S3-250002.pdf"));
    assert_eq!(
        second.available_candidates,
        vec!["S3-250002.pdf", "S3-250002.zip"]
    );

    // Missing TDoc has no selection and is explicitly missing.
    let missing = &plan.items[2];
    assert!(!missing.present);
    assert!(missing.is_missing());
    assert!(missing.selected_extension.is_none());
    assert!(missing.remote_filename.is_none());
    assert!(missing.destination_filename.is_none());
    assert!(missing.available_candidates.is_empty());

    // Listing order does not affect precedence: pdf wins over zip.
    let reversed = &plan.items[3];
    assert_eq!(reversed.selected_extension.as_deref(), Some(".pdf"));
    assert_eq!(
        reversed.available_candidates,
        vec!["S3-250008.pdf", "S3-250008.zip"]
    );

    // Directory entries and mismatched-case names do not match.
    assert!(!plan.items[4].present);
    assert!(!plan.items[5].present);
    assert_eq!(plan.present_count(), 3);
    assert_eq!(plan.missing_count(), 3);
}

#[test]
fn plan_handles_names_paths_directories_and_case_sensitively() {
    let names = vec![
        "/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-1.pdf".to_owned(),
        "prefix/dir/S3-2.zip".to_owned(),
        "Docs/".to_owned(),
        "S3-3.DOC".to_owned(),
        "S3-4.docx".to_owned(),
    ];
    let docs = vec![tdoc("S3-1"), tdoc("S3-2"), tdoc("S3-3"), tdoc("S3-4")];

    let plan = plan_downloads(&docs, &names).unwrap();
    assert_eq!(plan.items[0].remote_filename.as_deref(), Some("S3-1.pdf"));
    assert_eq!(plan.items[1].remote_filename.as_deref(), Some("S3-2.zip"));
    // Case-sensitive: `.DOC` is not `.doc`; exact legacy membership behavior.
    assert!(!plan.items[2].present);
    assert_eq!(plan.items[3].remote_filename.as_deref(), Some("S3-4.docx"));

    let str_names = ["S3-1.pdf", "nested/S3-2.zip", "S3-4.docx", "   "];
    let from_str = plan_downloads(&docs, &str_names).unwrap();
    assert_eq!(
        from_str
            .items
            .iter()
            .map(|item| item.selected_extension.as_deref())
            .collect::<Vec<_>>(),
        vec![Some(".pdf"), Some(".zip"), None, Some(".docx")]
    );

    let from_names = plan_downloads_from_names(&docs, &names).unwrap();
    assert_eq!(from_names, plan);

    // All missing still yields a plan with present count zero and all_missing set.
    let all_missing = plan_downloads(&[tdoc("S3-99")], &names).unwrap();
    assert!(all_missing.all_missing());
    assert_eq!(all_missing.counts.present, 0);
    assert_eq!(all_missing.counts.missing, 1);
}

#[test]
fn plan_deduplicates_preserving_first_order() {
    let entries = vec![
        file_entry("S3-1.pdf"),
        file_entry("S3-2.docx"),
        file_entry("S3-3.zip"),
    ];
    let docs = vec![
        tdoc("S3-2"),
        tdoc("S3-1"),
        tdoc("S3-2"),
        tdoc("S3-3"),
        tdoc("S3-1"),
    ];
    let plan = plan_downloads(&docs, &entries).unwrap();
    assert_eq!(
        plan.items
            .iter()
            .map(|item| item.tdoc.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-2", "S3-1", "S3-3"]
    );
    assert_eq!(plan.duplicates, vec!["S3-2", "S3-1"]);
    assert_eq!(plan.counts.total, 3);
    assert_eq!(plan.counts.duplicates, 2);
    assert_eq!(plan.counts.present, 3);
}

#[test]
fn plan_rejects_empty_selection_and_invalid_tdocs() {
    let entries = vec![file_entry("S3-1.pdf")];
    let empty = plan_downloads(&[], &entries).unwrap_err();
    assert!(matches!(empty, DownloadsError::NoDocuments));
    assert_eq!(
        empty.to_string(),
        "No documents to download - filtered result is empty"
    );

    let empty_tdoc = plan_downloads(&[tdoc("   ")], &entries).unwrap_err();
    assert!(matches!(empty_tdoc, DownloadsError::InvalidTdoc { .. }));

    for bad in [
        "../S3-1",
        "S3/1",
        "S3\\1",
        "/abs/S3-1",
        ".",
        "..",
        "S3-1\0x",
        "S3-1\nx",
        "S3..1",
    ] {
        let error = plan_downloads(&[tdoc(bad)], &entries).unwrap_err();
        assert!(
            matches!(error, DownloadsError::InvalidTdoc { ref tdoc, .. } if tdoc == bad),
            "expected invalid TDoc for {bad:?}, got {error:?}"
        );
    }
}

#[test]
fn plan_from_listing_lists_docs_path_and_validates_before_network() {
    let fake = FakeTransport::new(vec![file_entry("S3-1.pdf"), file_entry("S3-2.doc")])
        .with_file("S3-1.pdf", b"pdf");
    let s = settings();
    let docs = vec![tdoc("S3-1"), tdoc("S3-2")];

    let plan = DownloadPlan::from_listing(&fake, &s, MEETING, &docs).unwrap();
    assert_eq!(fake.list_calls(), vec![DOCS_DIR]);
    assert_eq!(plan.counts.present, 2);
    assert_eq!(plan.items[0].selected_extension.as_deref(), Some(".pdf"));
    assert_eq!(plan.items[1].selected_extension.as_deref(), Some(".doc"));

    // Invalid input fails before listing.
    let fake = FakeTransport::new(vec![file_entry("S3-1.pdf")]);
    let error = DownloadPlan::from_listing(&fake, &s, MEETING, &[tdoc("../bad")]).unwrap_err();
    assert!(matches!(error, DownloadsError::InvalidTdoc { .. }));
    assert!(fake.list_calls().is_empty());

    // Listing transport errors propagate.
    let failing = FakeTransport::new(Vec::new()).with_listing_error("no route");
    let error = DownloadPlan::from_listing(&failing, &s, MEETING, &docs).unwrap_err();
    assert!(matches!(error, DownloadsError::Transport(_)));

    // MeetingIndex input.
    let index = MeetingIndex::new(Vec::new(), vec![tdoc("S3-1"), tdoc("S3-2")]);
    let direct = plan_downloads_from_index(&index, &[file_entry("S3-1.pdf")]).unwrap();
    assert_eq!(direct.items[0].remote_filename.as_deref(), Some("S3-1.pdf"));
    assert!(!direct.items[1].present);

    // Path traversal in meeting identifier is rejected through Sa3Error.
    let fake = FakeTransport::new(Vec::new());
    let error = DownloadPlan::from_listing(&fake, &s, "../escape", &docs).unwrap_err();
    assert!(matches!(error, DownloadsError::Sa3(_)));
    assert!(fake.list_calls().is_empty());
}

#[test]
fn execute_downloads_writes_content_summary_json_and_no_temp_files() {
    let dir = tempdir().unwrap();
    let destination = dir.path().join("nested/a/downloads");
    let fake = FakeTransport::new(vec![
        file_entry("S3-250001.doc"),
        file_entry("S3-250001.pdf"),
        file_entry("S3-250002.pdf"),
        file_entry("S3-250004.zip"),
    ])
    .with_file("S3-250001.doc", b"legacy doc content")
    .with_file("S3-250001.pdf", b"newer pdf should not be fetched")
    .with_file("S3-250002.pdf", b"%PDF-1.7 sample")
    .failing("S3-250004.zip");
    let s = settings();
    let docs = vec![
        tdoc("S3-250001"),
        tdoc("S3-250002"),
        tdoc("S3-250003"),
        tdoc("S3-250004"),
    ];
    let request = DownloadRequest::from_settings(&s).with_destination_dir(&destination);
    assert_eq!(request.destination_dir, destination);
    assert!(!request.force);
    assert!(request.skip_unchanged);

    let summary = download_documents(&fake, &s, MEETING, &docs, &request).unwrap();
    assert_eq!(fake.list_calls(), vec![DOCS_DIR]);
    assert_eq!(
        fake.downloaded_paths(),
        vec![
            format!("{DOCS_DIR}/S3-250001.doc"),
            format!("{DOCS_DIR}/S3-250002.pdf"),
            format!("{DOCS_DIR}/S3-250004.zip"),
        ]
    );
    for call in fake.download_calls() {
        let filename = call.remote_path.rsplit('/').next().unwrap();
        assert_eq!(call.destination, destination.join(filename));
    }
    assert_eq!(summary.total, 4);
    assert_eq!(summary.downloaded, 2);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.missing, 1);
    assert_eq!(summary.failed, 1);
    assert!(!summary.all_failed);
    assert_eq!(summary.available(), 2);
    assert_eq!(summary.destination_dir, destination);
    assert_eq!(summary.items.len(), 4);

    let first = &summary.items[0];
    assert_eq!(first.tdoc, "S3-250001");
    assert_eq!(first.extension.as_deref(), Some(".doc"));
    assert_eq!(first.remote_filename.as_deref(), Some("S3-250001.doc"));
    assert_eq!(
        first.local_path.as_deref(),
        Some(destination.join("S3-250001.doc").as_path())
    );
    assert_eq!(first.bytes, Some(18));
    assert_eq!(
        first.sha256.as_deref(),
        Some(sha256_hex_bytes(b"legacy doc content").as_str())
    );
    assert_eq!(first.status, DownloadItemStatus::Downloaded);
    assert!(first.error.is_none());

    let second = &summary.items[1];
    assert_eq!(second.extension.as_deref(), Some(".pdf"));
    assert_eq!(second.bytes, Some(15));
    assert_eq!(second.status, DownloadItemStatus::Downloaded);

    let missing = &summary.items[2];
    assert_eq!(missing.tdoc, "S3-250003");
    assert_eq!(missing.status, DownloadItemStatus::Missing);
    assert!(missing.extension.is_none());
    assert!(missing.remote_filename.is_none());
    assert!(missing.local_path.is_none());
    assert!(missing.bytes.is_none());
    assert!(missing.sha256.is_none());
    assert!(missing.error.is_none());

    let failed = &summary.items[3];
    assert_eq!(failed.tdoc, "S3-250004");
    assert_eq!(failed.status, DownloadItemStatus::Failed);
    assert_eq!(failed.remote_filename.as_deref(), Some("S3-250004.zip"));
    assert!(failed.local_path.is_none());
    assert!(failed
        .error
        .as_deref()
        .unwrap()
        .contains("simulated failure for"));

    // Files landed only for downloaded items; no temp/part files remain.
    assert_eq!(
        fs::read(destination.join("S3-250001.doc")).unwrap(),
        b"legacy doc content"
    );
    assert_eq!(
        fs::read(destination.join("S3-250002.pdf")).unwrap(),
        b"%PDF-1.7 sample"
    );
    let mut present: Vec<String> = fs::read_dir(&destination)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    present.sort();
    assert_eq!(present, vec!["S3-250001.doc", "S3-250002.pdf"]);
    assert!(present.iter().all(|name| !name.contains("part")));

    // Serde JSON is deterministic, round-trips and uses lowercase status names.
    let json = serde_json::to_string(&summary).unwrap();
    let value: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["status"], Value::Null); // summary has no top-level status
    assert_eq!(value["downloaded"], 2);
    assert_eq!(value["all_failed"], false);
    assert_eq!(value["items"][0]["status"], "downloaded");
    assert_eq!(value["items"][2]["status"], "missing");
    assert_eq!(value["items"][3]["status"], "failed");
    let roundtrip: DownloadSummary = serde_json::from_str(&json).unwrap();
    assert_eq!(roundtrip, summary);
}

#[test]
fn execute_downloads_falls_back_to_next_present_extension() {
    let dir = tempdir().unwrap();
    let destination = dir.path().join("downloads");
    let fake = FakeTransport::new(vec![
        file_entry("S3-1.doc"),
        file_entry("S3-1.docx"),
        file_entry("S3-1.pdf"),
        file_entry("S3-1.zip"),
        file_entry("S3-2.doc"),
        file_entry("S3-2.zip"),
    ])
    .with_file("S3-1.pdf", b"pdf fallback wins")
    .failing("S3-1.doc")
    .failing("S3-1.docx")
    .failing("S3-2.doc")
    .failing("S3-2.zip");
    let s = settings();
    let docs = vec![tdoc("S3-1"), tdoc("S3-2")];
    let plan = plan_downloads(&docs, &fake.entries()).unwrap();
    assert_eq!(plan.items[0].selected_extension.as_deref(), Some(".doc"));
    assert_eq!(
        plan.items[0].available_candidates,
        vec!["S3-1.doc", "S3-1.docx", "S3-1.pdf", "S3-1.zip"]
    );

    let request = DownloadRequest::new(&destination);
    let summary = execute_downloads(&fake, &s, MEETING, &plan, &request).unwrap();
    assert_eq!(
        fake.downloaded_paths(),
        vec![
            format!("{DOCS_DIR}/S3-1.doc"),
            format!("{DOCS_DIR}/S3-1.docx"),
            format!("{DOCS_DIR}/S3-1.pdf"),
            format!("{DOCS_DIR}/S3-2.doc"),
            format!("{DOCS_DIR}/S3-2.zip"),
        ]
    );
    assert_eq!(summary.downloaded, 1);
    assert_eq!(summary.failed, 1);
    assert!(!summary.all_failed);

    let first = &summary.items[0];
    assert_eq!(first.status, DownloadItemStatus::Downloaded);
    assert_eq!(first.extension.as_deref(), Some(".pdf"));
    assert_eq!(first.remote_filename.as_deref(), Some("S3-1.pdf"));
    assert_eq!(
        fs::read(destination.join("S3-1.pdf")).unwrap(),
        b"pdf fallback wins"
    );

    let second = &summary.items[1];
    assert_eq!(second.status, DownloadItemStatus::Failed);
    assert_eq!(second.extension.as_deref(), Some(".zip"));
    assert_eq!(second.remote_filename.as_deref(), Some("S3-2.zip"));
    let error = second.error.as_deref().unwrap();
    assert!(error.contains("S3-2.doc"));
    assert!(error.contains("S3-2.zip"));
    assert_eq!(
        fs::read_dir(&destination).unwrap().count(),
        1,
        "only the successful fallback file should exist"
    );
}

#[test]
fn skip_existing_and_force_behavior() {
    let dir = tempdir().unwrap();
    let destination = dir.path().join("downloads");
    let fake =
        FakeTransport::new(vec![file_entry("S3-1.pdf")]).with_file("S3-1.pdf", b"same content");
    let s = settings();
    let plan = plan_downloads(&[tdoc("S3-1")], &fake.entries()).unwrap();

    let first = plan
        .execute(&fake, &s, MEETING, &DownloadRequest::new(&destination))
        .unwrap();
    assert_eq!(first.downloaded, 1);
    assert_eq!(first.skipped, 0);
    assert!(!first.all_failed);
    assert_eq!(first.items[0].status, DownloadItemStatus::Downloaded);

    // Default conditional execution skips an unchanged destination.
    let second = plan
        .execute(&fake, &s, MEETING, &DownloadRequest::new(&destination))
        .unwrap();
    assert_eq!(second.downloaded, 0);
    assert_eq!(second.skipped, 1);
    assert_eq!(second.failed, 0);
    assert_eq!(second.missing, 0);
    assert!(
        !second.all_failed,
        "a skipped existing file is still available"
    );
    assert_eq!(second.available(), 1);
    assert_eq!(second.items[0].status, DownloadItemStatus::Skipped);
    assert_eq!(second.items[0].bytes, Some(12));
    assert_eq!(
        second.items[0].sha256.as_deref(),
        Some(sha256_hex_bytes(b"same content").as_str())
    );
    assert_eq!(
        second.items[0].local_path.as_deref(),
        Some(destination.join("S3-1.pdf").as_path())
    );
    assert!(second.items[0].error.is_none());

    // Force re-downloads and forwards options to the transport.
    let forced = plan
        .execute(
            &fake,
            &s,
            MEETING,
            &DownloadRequest::new(&destination).with_force(true),
        )
        .unwrap();
    assert_eq!(forced.downloaded, 1);
    assert_eq!(forced.skipped, 0);
    assert_eq!(forced.items[0].status, DownloadItemStatus::Downloaded);
    let calls = fake.download_calls();
    assert_eq!(calls.len(), 3);
    assert!(!calls[0].options.force);
    assert!(calls[0].options.skip_unchanged);
    assert!(!calls[1].options.force);
    assert!(calls[2].options.force);

    // Turning off skip_unchanged also re-downloads.
    let refreshed = plan
        .execute(
            &fake,
            &s,
            MEETING,
            &DownloadRequest::new(&destination).with_skip_unchanged(false),
        )
        .unwrap();
    assert_eq!(refreshed.downloaded, 1);
    assert_eq!(refreshed.skipped, 0);
}

#[test]
fn all_failed_summary_and_errors_continue_between_documents() {
    let dir = tempdir().unwrap();
    let destination = dir.path().join("downloads");
    let fake = FakeTransport::new(vec![
        file_entry("S3-1.pdf"),
        file_entry("S3-2.doc"),
        file_entry("S3-3.zip"),
        file_entry("S3-4.pdf"),
    ])
    .with_file("S3-3.zip", b"third works")
    .failing("S3-1.pdf")
    .failing("S3-2.doc")
    .failing("S3-4.pdf");
    let s = settings();
    let docs = vec![tdoc("S3-1"), tdoc("S3-2"), tdoc("S3-3"), tdoc("S3-4")];
    let plan = plan_downloads(&docs, &fake.entries()).unwrap();
    let summary = plan
        .execute(&fake, &s, MEETING, &DownloadRequest::new(&destination))
        .unwrap();
    assert_eq!(summary.downloaded, 1);
    assert_eq!(summary.failed, 3);
    assert_eq!(summary.missing, 0);
    assert!(!summary.all_failed);
    assert_eq!(
        summary
            .items
            .iter()
            .map(|item| item.status)
            .collect::<Vec<_>>(),
        vec![
            DownloadItemStatus::Failed,
            DownloadItemStatus::Failed,
            DownloadItemStatus::Downloaded,
            DownloadItemStatus::Failed,
        ]
    );
    assert_eq!(
        fs::read(destination.join("S3-3.zip")).unwrap(),
        b"third works"
    );
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);

    // Every selected document failing/missing yields Ok(summary) with all_failed.
    let all_bad = FakeTransport::new(vec![file_entry("S3-1.pdf")]).failing("S3-1.pdf");
    let plan = plan_downloads(&[tdoc("S3-1"), tdoc("S3-2")], &all_bad.entries()).unwrap();
    let summary = execute_downloads(
        &all_bad,
        &s,
        MEETING,
        &plan,
        &DownloadRequest::new(dir.path().join("all-bad")),
    )
    .unwrap();
    assert_eq!(summary.total, 2);
    assert_eq!(summary.downloaded, 0);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.failed, 1);
    assert_eq!(summary.missing, 1);
    assert!(summary.all_failed);
    assert_eq!(summary.available(), 0);
}

#[test]
fn max_bytes_is_forwarded_and_enforced_by_transport() {
    let dir = tempdir().unwrap();
    let destination = dir.path().join("downloads");
    let fake = FakeTransport::new(vec![file_entry("S3-1.pdf")])
        .with_file("S3-1.pdf", b"too large content");
    let s = settings();
    let plan = plan_downloads(&[tdoc("S3-1")], &fake.entries()).unwrap();
    let request = DownloadRequest::new(&destination).with_max_bytes(Some(4));
    let summary = execute_downloads(&fake, &s, MEETING, &plan, &request).unwrap();
    assert_eq!(summary.failed, 1);
    assert!(summary.all_failed);
    assert_eq!(summary.items[0].status, DownloadItemStatus::Failed);
    assert!(summary.items[0]
        .error
        .as_deref()
        .unwrap()
        .contains("exceeds the limit of 4 bytes"));
    let calls = fake.download_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].options.max_bytes, Some(4));
    assert!(!destination.join("S3-1.pdf").exists());
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
}

#[test]
fn destination_symlink_and_crafted_traversal_are_rejected() {
    let dir = tempdir().unwrap();
    let destination = dir.path().join("downloads");
    fs::create_dir_all(&destination).unwrap();
    let outside = dir.path().join("outside.pdf");
    fs::write(&outside, b"outside secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, destination.join("S3-1.pdf")).unwrap();

    let fake =
        FakeTransport::new(vec![file_entry("S3-1.pdf")]).with_file("S3-1.pdf", b"replacement");
    let s = settings();
    let plan = plan_downloads(&[tdoc("S3-1")], &fake.entries()).unwrap();
    let error = execute_downloads(
        &fake,
        &s,
        MEETING,
        &plan,
        &DownloadRequest::new(&destination),
    )
    .unwrap_err();
    assert!(matches!(error, DownloadsError::UnsafePath { .. }));
    assert!(fake.download_calls().is_empty());
    assert_eq!(fs::read(&outside).unwrap(), b"outside secret");
    assert_eq!(
        fs::read(destination.join("S3-1.pdf")).unwrap(),
        b"outside secret"
    );

    // Defense in depth: a crafted plan cannot place files outside the root.
    for bad in ["../escape.pdf", "/tmp/escape.pdf", "sub/escape.pdf", "."] {
        let crafted = DownloadPlan {
            items: vec![DownloadItem {
                tdoc: "S3-1".to_owned(),
                selected_extension: Some(".pdf".to_owned()),
                remote_filename: Some(bad.to_owned()),
                destination_filename: Some(bad.to_owned()),
                present: true,
                candidates: vec![bad.to_owned()],
                available_candidates: vec![bad.to_owned()],
            }],
            duplicates: Vec::new(),
            counts: Default::default(),
        };
        let error = execute_downloads(
            &fake,
            &s,
            MEETING,
            &crafted,
            &DownloadRequest::new(&destination),
        )
        .unwrap_err();
        assert!(
            matches!(error, DownloadsError::UnsafePath { .. }),
            "expected unsafe path for {bad:?}, got {error:?}"
        );
    }
    assert_eq!(fs::read(&outside).unwrap(), b"outside secret");
    assert!(!dir.path().join("escape.pdf").exists());
    assert!(fake.download_calls().is_empty());
}

#[test]
fn destination_dir_created_for_empty_plan_and_invalid_meeting_rejected() {
    let dir = tempdir().unwrap();
    let destination = dir.path().join("empty/downloads");
    let fake = FakeTransport::new(Vec::new());
    let s = settings();
    let plan = DownloadPlan::default();
    let summary = execute_downloads(
        &fake,
        &s,
        MEETING,
        &plan,
        &DownloadRequest::new(&destination),
    )
    .unwrap();
    assert_eq!(summary.total, 0);
    assert!(!summary.all_failed);
    assert!(destination.is_dir());

    let error = execute_downloads(
        &fake,
        &s,
        "../escape",
        &plan,
        &DownloadRequest::new(&destination),
    )
    .unwrap_err();
    assert!(matches!(error, DownloadsError::Sa3(_)));
}
