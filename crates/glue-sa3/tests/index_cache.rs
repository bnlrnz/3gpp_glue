//! S5-04 offline tests: SA3 index workbook cache, manifest, conditional
//! download/fallback, manual upload/selection and path safety.
//!
//! No network, shell or real archive access is used.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use glue_3gpp::transport::{
    DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry, RemoteMetadata, RemoteTransport,
    TransportError,
};
use glue_sa3::config::Sa3Settings;
use glue_sa3::index_cache::{
    cache_workbook_path, find_index_file, load_manifest, manifest_bytes, manifest_path,
    remove_cached_index, scan_manifests, IndexCache, IndexCacheError, IndexFileChoice,
    IndexManifest, IndexSource, DEFAULT_MAX_INDEX_DOWNLOAD_BYTES, MANIFEST_SCHEMA_VERSION,
    MAX_ORIGINAL_FILENAME_BYTES,
};
use glue_sa3::meetings::SelectedMeeting;
use glue_sa3::model::{Sa3Error, Sa3Meeting};
use glue_sa3::paths::Sa3Paths;
use glue_sa3::status::{is_index_filename, scan_cached_indexes};
use serde_json::Value;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

const MEETING: &str = "TSGS3_125_Dallas";
const LOCAL_FILENAME: &str = "meeting_index_TSGS3_125_Dallas.xlsx";
const MANIFEST_FILENAME: &str = "meeting_index_TSGS3_125_Dallas.manifest.json";
const DOCS_PATH: &str = "/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs";
const REMOTE_FILENAME: &str = "TDoc_List_125.xlsx";

const REMOTE_TIME: &str = "2025-01-01T08:00:00Z";
// Newer than REMOTE_TIME but still before the injected cache write time, so
// reuse must compare against the recorded remote mtime rather than `updated_at`.
const NEWER_REMOTE_TIME: &str = "2025-01-02T08:00:00Z";
const OLDER_REMOTE_TIME: &str = "2024-12-31T08:00:00Z";

fn ts(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn now() -> DateTime<Utc> {
    ts("2025-01-03T12:00:00Z")
}

fn now2() -> DateTime<Utc> {
    ts("2025-01-05T12:00:00Z")
}

fn now3() -> DateTime<Utc> {
    ts("2025-01-06T12:00:00Z")
}

fn remote_path() -> String {
    format!("{DOCS_PATH}/{REMOTE_FILENAME}")
}

// ---------------------------------------------------------------------------
// Synthetic XLSX builder
// ---------------------------------------------------------------------------

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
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

fn column_name(index: usize) -> String {
    let mut name = String::new();
    let mut number = index + 1;
    while number > 0 {
        let remainder = (number - 1) % 26;
        name.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    name
}

fn row_xml(row_number: usize, cells: &[&str]) -> String {
    let mut row = format!(r#"<row r="{row_number}">"#);
    for (column, value) in cells.iter().enumerate() {
        let reference = format!("{}{}", column_name(column), row_number);
        row.push_str(&format!(
            r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
            xml_escape(value)
        ));
    }
    row.push_str("</row>");
    row
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(ZipDateTime::default());
        writer.start_file(name.as_str(), options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn build_xlsx(headers: &[&str], rows: &[Vec<&str>]) -> Vec<u8> {
    let mut sheet_data = row_xml(1, headers);
    for (index, row) in rows.iter().enumerate() {
        sheet_data.push_str(&row_xml(index + 2, row));
    }
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>
"#;
    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="TDoc_List" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>
"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet_data}</sheetData>
</worksheet>
"#
    );
    zip_entries(&[
        (
            "[Content_Types].xml".to_owned(),
            content_types.as_bytes().to_vec(),
        ),
        ("_rels/.rels".to_owned(), package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml".to_owned(), workbook.as_bytes().to_vec()),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_rels.as_bytes().to_vec(),
        ),
        ("xl/styles.xml".to_owned(), STYLES_XML.as_bytes().to_vec()),
        ("xl/worksheets/sheet1.xml".to_owned(), sheet.into_bytes()),
    ])
}

fn sample_workbook(version: &str) -> Vec<u8> {
    let headers = [
        "TDoc",
        "Agenda item",
        "Spec",
        "Title",
        "Source",
        "Type",
        "TDoc Status",
    ];
    let title = format!("Security title {version}");
    let rows = vec![
        vec![
            "S3-250001",
            "6.1",
            "33.328",
            title.as_str(),
            "BSI",
            "CR",
            "available",
        ],
        vec![
            "S3-250002",
            "7.2",
            "33.501",
            "Other title",
            "Nokia, Ericsson",
            "TDoc",
            "revised",
        ],
    ];
    build_xlsx(&headers, &rows)
}

// ---------------------------------------------------------------------------
// Settings and fake transport
// ---------------------------------------------------------------------------

fn settings_in(dir: &Path) -> Sa3Settings {
    let state = dir.join("state");
    Sa3Settings {
        paths: Sa3Paths {
            state_dir: state.clone(),
            workbooks_dir: state.join("workbooks"),
            downloads_dir: state.join("downloads"),
            control_db_path: state.join("operations.db"),
            lock_dir: state.join("locks"),
        },
        ftp_server: "ftp.example.test".to_owned(),
        ftp_port: 21,
        base_path: "/tsg_sa/WG3_Security".to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: "BSI".to_owned(),
        timeout_secs: 30,
    }
}

fn entry(name: &str, is_dir: bool) -> RemoteEntry {
    RemoteEntry {
        name: name.to_owned(),
        size: None,
        modified: None,
        is_dir,
    }
}

fn index_entries() -> Vec<RemoteEntry> {
    vec![
        entry("notes.txt", false),
        entry("old_index.xlsx", true),
        entry("TDoc_List_125.xlsx", false),
    ]
}

#[derive(Debug, Clone, Copy)]
enum FakeErrorKind {
    Permanent,
    Timeout,
    Io,
}

#[derive(Debug, Clone, Copy)]
struct FakeError(FakeErrorKind);

impl FakeError {
    fn permanent() -> Self {
        Self(FakeErrorKind::Permanent)
    }

    fn timeout() -> Self {
        Self(FakeErrorKind::Timeout)
    }

    fn io() -> Self {
        Self(FakeErrorKind::Io)
    }

    fn into_transport(self) -> TransportError {
        match self.0 {
            FakeErrorKind::Permanent => TransportError::PermanentStatus {
                protocol: "ftp",
                status: Some(550),
                message: "fake offline permanent error".to_owned(),
            },
            FakeErrorKind::Timeout => TransportError::Timeout {
                context: "fake operation".to_owned(),
            },
            FakeErrorKind::Io => TransportError::Io {
                context: "fake operation".to_owned(),
                source: io::Error::other("fake offline io error"),
            },
        }
    }
}

#[derive(Clone)]
enum FakeReply<T> {
    Value(T),
    Error(FakeError),
}

#[derive(Clone)]
enum FakeDownloadReply {
    Bytes(Vec<u8>),
    Error(FakeError),
    PartialThenError { bytes: Vec<u8>, error: FakeError },
}

#[derive(Debug, Clone)]
struct DownloadRequest {
    remote_path: String,
    dest: PathBuf,
    options: DownloadOptions,
}

#[derive(Default)]
struct FakeState {
    list: VecDeque<FakeReply<Vec<RemoteEntry>>>,
    metadata: VecDeque<FakeReply<RemoteMetadata>>,
    downloads: VecDeque<FakeDownloadReply>,
}

struct FakeTransport {
    list_calls: AtomicUsize,
    metadata_calls: AtomicUsize,
    download_calls: AtomicUsize,
    list_requests: Mutex<Vec<String>>,
    metadata_requests: Mutex<Vec<String>>,
    download_requests: Mutex<Vec<DownloadRequest>>,
    state: Mutex<FakeState>,
}

impl FakeTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            list_calls: AtomicUsize::new(0),
            metadata_calls: AtomicUsize::new(0),
            download_calls: AtomicUsize::new(0),
            list_requests: Mutex::new(Vec::new()),
            metadata_requests: Mutex::new(Vec::new()),
            download_requests: Mutex::new(Vec::new()),
            state: Mutex::new(FakeState::default()),
        })
    }

    fn queue_list(&self, entries: Vec<RemoteEntry>) {
        self.state
            .lock()
            .unwrap()
            .list
            .push_back(FakeReply::Value(entries));
    }

    fn queue_list_error(&self, error: FakeError) {
        self.state
            .lock()
            .unwrap()
            .list
            .push_back(FakeReply::Error(error));
    }

    fn queue_metadata(&self, modified: Option<DateTime<Utc>>) {
        self.state
            .lock()
            .unwrap()
            .metadata
            .push_back(FakeReply::Value(RemoteMetadata {
                size: None,
                modified,
            }));
    }

    fn queue_metadata_error(&self, error: FakeError) {
        self.state
            .lock()
            .unwrap()
            .metadata
            .push_back(FakeReply::Error(error));
    }

    fn queue_download(&self, bytes: Vec<u8>) {
        self.state
            .lock()
            .unwrap()
            .downloads
            .push_back(FakeDownloadReply::Bytes(bytes));
    }

    fn queue_download_error(&self, error: FakeError) {
        self.state
            .lock()
            .unwrap()
            .downloads
            .push_back(FakeDownloadReply::Error(error));
    }

    fn queue_partial_download_error(&self, bytes: Vec<u8>, error: FakeError) {
        self.state
            .lock()
            .unwrap()
            .downloads
            .push_back(FakeDownloadReply::PartialThenError { bytes, error });
    }

    fn list_calls(&self) -> usize {
        self.list_calls.load(Ordering::SeqCst)
    }

    fn metadata_calls(&self) -> usize {
        self.metadata_calls.load(Ordering::SeqCst)
    }

    fn download_calls(&self) -> usize {
        self.download_calls.load(Ordering::SeqCst)
    }

    fn list_requests(&self) -> Vec<String> {
        self.list_requests.lock().unwrap().clone()
    }

    fn metadata_requests(&self) -> Vec<String> {
        self.metadata_requests.lock().unwrap().clone()
    }

    fn download_requests(&self) -> Vec<DownloadRequest> {
        self.download_requests.lock().unwrap().clone()
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        self.list_requests
            .lock()
            .unwrap()
            .push(remote_dir.to_owned());
        match self.state.lock().unwrap().list.pop_front() {
            Some(FakeReply::Value(entries)) => Ok(entries),
            Some(FakeReply::Error(error)) => Err(error.into_transport()),
            None => Ok(Vec::new()),
        }
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        self.metadata_calls.fetch_add(1, Ordering::SeqCst);
        self.metadata_requests
            .lock()
            .unwrap()
            .push(remote_path.to_owned());
        match self.state.lock().unwrap().metadata.pop_front() {
            Some(FakeReply::Value(metadata)) => Ok(metadata),
            Some(FakeReply::Error(error)) => Err(error.into_transport()),
            None => Ok(RemoteMetadata {
                size: None,
                modified: None,
            }),
        }
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        self.download_calls.fetch_add(1, Ordering::SeqCst);
        self.download_requests
            .lock()
            .unwrap()
            .push(DownloadRequest {
                remote_path: remote_path.to_owned(),
                dest: dest.to_path_buf(),
                options: options.clone(),
            });
        let reply = self.state.lock().unwrap().downloads.pop_front();
        let write = |bytes: &[u8]| -> Result<(), TransportError> {
            if let Some(max) = options.max_bytes {
                if bytes.len() as u64 > max {
                    return Err(TransportError::TooLarge {
                        limit: max,
                        context: format!("fake download of {remote_path}"),
                    });
                }
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|source| TransportError::Io {
                    context: "create fake download parent".to_owned(),
                    source,
                })?;
            }
            fs::write(dest, bytes).map_err(|source| TransportError::Io {
                context: "write fake download".to_owned(),
                source,
            })
        };
        match reply {
            Some(FakeDownloadReply::Bytes(bytes)) => {
                write(&bytes)?;
                Ok(DownloadOutcome {
                    path: dest.to_path_buf(),
                    status: DownloadStatus::Downloaded,
                    size: bytes.len() as u64,
                    sha256: glue_3gpp::transport::sha256_hex_bytes(&bytes),
                })
            }
            Some(FakeDownloadReply::Error(error)) => Err(error.into_transport()),
            Some(FakeDownloadReply::PartialThenError { bytes, error }) => {
                let _ = write(&bytes);
                Err(error.into_transport())
            }
            None => Err(FakeError::permanent().into_transport()),
        }
    }
}

// ---------------------------------------------------------------------------
// Small assertions helpers
// ---------------------------------------------------------------------------

fn workbooks_dir(dir: &Path) -> PathBuf {
    dir.join("state/workbooks")
}

fn assert_no_staging_leftovers(root: &Path) {
    let Ok(read_dir) = fs::read_dir(root) else {
        return;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.ends_with(".part"), "leftover .part file: {name}");
        assert!(!name.contains(".tmp."), "leftover temp file: {name}");
        assert!(
            !name.starts_with(".glue-part"),
            "leftover transport temp file: {name}"
        );
    }
}

fn assert_manifest_matches(
    manifest: &IndexManifest,
    source: IndexSource,
    bytes: &[u8],
    updated_at: DateTime<Utc>,
) {
    assert_eq!(manifest.schema_version, MANIFEST_SCHEMA_VERSION);
    assert_eq!(manifest.meeting, MEETING);
    assert_eq!(manifest.local_filename, LOCAL_FILENAME);
    assert_eq!(manifest.size_bytes, bytes.len() as u64);
    assert_eq!(
        manifest.sha256,
        glue_3gpp::transport::sha256_hex_bytes(bytes)
    );
    assert_eq!(manifest.updated_at, updated_at);
    assert_eq!(manifest.source, source);
    manifest.validate(MEETING, LOCAL_FILENAME).unwrap();
}

// ---------------------------------------------------------------------------
// Heuristic tests
// ---------------------------------------------------------------------------

#[test]
fn find_index_file_matches_legacy_heuristic_table() {
    // No files or no .xlsx files.
    let none = find_index_file(&[]);
    assert_eq!(none.filename, None);
    assert!(!none.ambiguous);
    assert_eq!(none.warning(), None);

    let non_xlsx = find_index_file(&[
        entry("README.txt", false),
        entry("Agenda.xlsm", false),
        entry("UPPER.XLSX", false),
    ]);
    assert_eq!(non_xlsx.filename, None);
    assert!(!non_xlsx.ambiguous);

    // Single match (directories with .xlsx names are ignored).
    let single = find_index_file(&[
        entry("notes.txt", false),
        entry("folder.xlsx", true),
        entry("TDoc_List.xlsx", false),
    ]);
    assert_eq!(
        single,
        IndexFileChoice {
            filename: Some("TDoc_List.xlsx".to_owned()),
            matched_hint: None,
            ambiguous: false,
        }
    );
    assert_eq!(single.found(), Some("TDoc_List.xlsx"));
    assert_eq!(single.clone().into_filename(), single.filename);

    // Multiple files: unique legacy hint wins in hint order.
    let hinted = find_index_file(&[
        entry("other.xlsx", false),
        entry("TDoc_List_125.xlsx", false),
        entry("zzz.xlsx", false),
    ]);
    assert_eq!(hinted.filename.as_deref(), Some("TDoc_List_125.xlsx"));
    assert_eq!(hinted.matched_hint, Some("TDoc_List"));
    assert!(!hinted.ambiguous);
    assert_eq!(hinted.warning(), None);

    // Earlier hint with two matches is skipped; later unique Index wins.
    let index_wins = find_index_file(&[
        entry("TDoc_List_a.xlsx", false),
        entry("TDoc_List_b.xlsx", false),
        entry("Index_Only.xlsx", false),
    ]);
    assert_eq!(index_wins.filename.as_deref(), Some("Index_Only.xlsx"));
    assert_eq!(index_wins.matched_hint, Some("Index"));
    assert!(!index_wins.ambiguous);

    // Hint ordering: DocList before Meeting.
    let doc_list_wins = find_index_file(&[
        entry("Meeting_notes.xlsx", false),
        entry("DocList_125.xlsx", false),
    ]);
    assert_eq!(doc_list_wins.filename.as_deref(), Some("DocList_125.xlsx"));
    assert_eq!(doc_list_wins.matched_hint, Some("DocList"));

    let meeting_wins = find_index_file(&[
        entry("other.xlsx", false),
        entry("Meeting_Notes.xlsx", false),
    ]);
    assert_eq!(meeting_wins.filename.as_deref(), Some("Meeting_Notes.xlsx"));
    assert_eq!(meeting_wins.matched_hint, Some("Meeting"));

    // Case-sensitive hints and suffix, listing-order first fallback with warning.
    let ambiguous = find_index_file(&[
        entry("z.xlsx", false),
        entry("tdoc_list.xlsx", false),
        entry("a.xlsx", false),
    ]);
    assert_eq!(ambiguous.filename.as_deref(), Some("z.xlsx"));
    assert_eq!(ambiguous.matched_hint, None);
    assert!(ambiguous.ambiguous);
    let warning = ambiguous.warning().expect("ambiguous warning");
    assert!(warning.contains("multiple .xlsx"));
    assert!(warning.contains("z.xlsx"));

    // Unsafe entry names are ignored rather than selected as paths.
    let unsafe_names = find_index_file(&[
        entry("../evil.xlsx", false),
        entry("dir/evil.xlsx", false),
        entry("bad\\evil.xlsx", false),
        entry("good.xlsx", false),
    ]);
    assert_eq!(unsafe_names.filename.as_deref(), Some("good.xlsx"));
    assert!(!unsafe_names.ambiguous);
}

// ---------------------------------------------------------------------------
// Conditional download / cache reuse tests
// ---------------------------------------------------------------------------

#[test]
fn first_load_downloads_writes_manifest_and_later_loads_reuse_without_download() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let paths = settings.paths.clone();
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings, fake.clone());
    let bytes1 = sample_workbook("v1");

    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download(bytes1.clone());

    let outcome = cache.load_index(MEETING, now()).expect("first load");
    assert!(outcome.downloaded);
    assert!(!outcome.cached);
    assert!(!outcome.fallback);
    assert!(!outcome.manual_upload);
    assert!(outcome.warnings.is_empty());
    assert_eq!(outcome.last_error, None);
    assert_eq!(outcome.remote_filename.as_deref(), Some(REMOTE_FILENAME));
    assert_eq!(outcome.remote_mtime, Some(ts(REMOTE_TIME)));
    assert_eq!(outcome.source(), IndexSource::Remote);

    assert_eq!(outcome.index.meeting.as_deref(), Some(MEETING));
    assert_eq!(outcome.index.filename.as_deref(), Some(LOCAL_FILENAME));
    assert_eq!(outcome.index.rows.len(), 2);
    assert_eq!(outcome.index.rows[0].tdoc, "S3-250001");
    assert_eq!(outcome.index.rows[0].title, "Security title v1");
    assert_eq!(outcome.index.rows[0].spec, "33.328");
    assert_eq!(outcome.index.rows[0].source, "BSI");
    assert_eq!(outcome.index.rows[0].tdoc_status, "available");
    assert_eq!(outcome.index.rows[1].doc_type, "TDoc");
    let options = outcome.index.filter_options();
    assert_eq!(options.source, vec!["BSI", "Nokia, Ericsson"]);
    assert_eq!(options.status, vec!["available", "revised"]);
    assert_eq!(options.spec, vec!["33.328", "33.501"]);
    assert_eq!(options.title.len(), 1);

    let root = workbooks_dir(dir.path());
    let workbook_path = root.join(LOCAL_FILENAME);
    let manifest_file = root.join(MANIFEST_FILENAME);
    assert_eq!(outcome.workbook_path, workbook_path);
    assert_eq!(cache_workbook_path(&paths, MEETING).unwrap(), workbook_path);
    assert_eq!(manifest_path(&paths, MEETING).unwrap(), manifest_file);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);
    assert!(manifest_file.exists());
    assert!(!is_index_filename(MANIFEST_FILENAME));
    assert_eq!(load_manifest(&paths, MEETING).unwrap(), outcome.manifest);
    let file_manifest_bytes = fs::read(&manifest_file).unwrap();
    assert_eq!(
        file_manifest_bytes,
        manifest_bytes(&outcome.manifest).unwrap()
    );

    assert_manifest_matches(&outcome.manifest, IndexSource::Remote, &bytes1, now());
    assert_eq!(
        outcome.manifest.remote_filename.as_deref(),
        Some(REMOTE_FILENAME)
    );
    assert_eq!(outcome.manifest.remote_mtime, Some(ts(REMOTE_TIME)));
    assert_eq!(outcome.manifest.original_filename, None);

    let json: Value = serde_json::from_slice(&file_manifest_bytes).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["meeting"], MEETING);
    assert_eq!(json["local_filename"], LOCAL_FILENAME);
    assert_eq!(json["remote_filename"], REMOTE_FILENAME);
    assert_eq!(json["source"], "remote");
    assert_eq!(json["size_bytes"], bytes1.len() as u64);
    assert_eq!(json["sha256"], outcome.manifest.sha256);

    // Status scan counts only the workbook, not the manifest JSON.
    let cached = scan_cached_indexes(&paths);
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].filename, LOCAL_FILENAME);
    assert_eq!(cached[0].meeting, MEETING);
    assert_eq!(scan_manifests(&paths), vec![outcome.manifest.clone()]);
    assert_no_staging_leftovers(&root);
    let mut names: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec![MANIFEST_FILENAME, LOCAL_FILENAME]);

    assert_eq!(fake.list_calls(), 1);
    assert_eq!(fake.metadata_calls(), 1);
    assert_eq!(fake.download_calls(), 1);
    assert_eq!(fake.list_requests(), vec![DOCS_PATH.to_owned()]);
    assert_eq!(fake.metadata_requests(), vec![remote_path()]);
    let requests = fake.download_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].remote_path, remote_path());
    assert_eq!(
        requests[0].dest,
        root.join(format!("{LOCAL_FILENAME}.part"))
    );
    assert_eq!(
        requests[0].options.max_bytes,
        Some(DEFAULT_MAX_INDEX_DOWNLOAD_BYTES)
    );
    assert!(requests[0].options.force);

    // Equal remote mtime: reuse without downloading.
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    let reused = cache
        .load_index(MEETING, now2())
        .expect("reuse equal mtime");
    assert!(reused.cached);
    assert!(!reused.downloaded);
    assert!(!reused.fallback);
    assert!(!reused.manual_upload);
    assert!(reused.warnings.is_empty());
    assert_eq!(reused.last_error, None);
    assert_eq!(reused.remote_filename.as_deref(), Some(REMOTE_FILENAME));
    assert_eq!(reused.remote_mtime, Some(ts(REMOTE_TIME)));
    assert_eq!(reused.index.rows, outcome.index.rows);
    assert_eq!(reused.manifest, outcome.manifest);
    assert_eq!(reused.workbook_path, workbook_path);
    assert_eq!(fake.download_calls(), 1);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);
    assert_no_staging_leftovers(&root);

    // Older remote mtime: also reuse.
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(OLDER_REMOTE_TIME)));
    let reused_older = cache
        .load_index(MEETING, now2())
        .expect("reuse older mtime");
    assert!(reused_older.cached);
    assert!(!reused_older.downloaded);
    assert_eq!(reused_older.remote_mtime, Some(ts(OLDER_REMOTE_TIME)));
    assert_eq!(fake.download_calls(), 1);
    assert_eq!(fake.metadata_calls(), 3);
}

#[test]
fn newer_remote_mtime_downloads_and_replaces_workbook_and_manifest() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let paths = settings.paths.clone();
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings, fake.clone());
    let bytes1 = sample_workbook("v1");
    let bytes2 = sample_workbook("v2");
    assert_ne!(bytes1, bytes2);

    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download(bytes1.clone());
    let first = cache.load_index(MEETING, now()).unwrap();
    assert!(first.downloaded);

    // Newer than the recorded remote mtime even though still older than the
    // previous `updated_at`; must redownload.
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(NEWER_REMOTE_TIME)));
    fake.queue_download(bytes2.clone());
    let second = cache.load_index(MEETING, now2()).expect("newer download");

    assert!(!second.cached);
    assert!(second.downloaded);
    assert!(!second.fallback);
    assert_eq!(second.warnings, Vec::<String>::new());
    assert_eq!(second.last_error, None);
    assert_eq!(second.remote_mtime, Some(ts(NEWER_REMOTE_TIME)));
    assert_eq!(second.remote_filename.as_deref(), Some(REMOTE_FILENAME));
    assert_eq!(second.index.rows[0].title, "Security title v2");
    assert_eq!(second.manifest.remote_mtime, Some(ts(NEWER_REMOTE_TIME)));
    assert_eq!(second.manifest.updated_at, now2());
    assert_manifest_matches(&second.manifest, IndexSource::Remote, &bytes2, now2());
    assert_ne!(second.manifest.sha256, first.manifest.sha256);

    let root = workbooks_dir(dir.path());
    assert_eq!(fs::read(root.join(LOCAL_FILENAME)).unwrap(), bytes2);
    assert_eq!(load_manifest(&paths, MEETING).unwrap(), second.manifest);
    assert_no_staging_leftovers(&root);
    assert_eq!(fake.download_calls(), 2);

    // SelectedMeeting wrapper derives the canonical path and ignores a bogus
    // selected index filename.
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(NEWER_REMOTE_TIME)));
    let selected = SelectedMeeting {
        meeting: Sa3Meeting {
            name: MEETING.to_owned(),
            number: Some(125),
            docs_ftp_path: DOCS_PATH.to_owned(),
            docs_https_url: "https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
                .to_owned(),
        },
        index_filename: "../escape.xlsx".to_owned(),
    };
    let selected_outcome = cache
        .load_selected_meeting(&selected, now3())
        .expect("selected meeting load");
    assert!(selected_outcome.cached);
    assert!(!selected_outcome.downloaded);
    assert_eq!(selected_outcome.workbook_path, root.join(LOCAL_FILENAME));
    assert!(!dir.path().join("state/escape.xlsx").exists());
    assert_eq!(fake.download_calls(), 2);
}

// ---------------------------------------------------------------------------
// Fallback / error tests
// ---------------------------------------------------------------------------

#[test]
fn transport_errors_fall_back_to_valid_cache_and_fail_without_cache() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let paths = settings.paths.clone();
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings, fake.clone());
    let bytes1 = sample_workbook("v1");
    let root = workbooks_dir(dir.path());
    let workbook_path = root.join(LOCAL_FILENAME);
    let manifest_file = root.join(MANIFEST_FILENAME);

    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download(bytes1.clone());
    let first = cache.load_index(MEETING, now()).unwrap();
    let saved_manifest_bytes = fs::read(&manifest_file).unwrap();

    // List error with valid cache -> fallback.
    fake.queue_list_error(FakeError::permanent());
    let list_fallback = cache.load_index(MEETING, now2()).expect("list fallback");
    assert!(list_fallback.cached);
    assert!(list_fallback.fallback);
    assert!(!list_fallback.downloaded);
    assert!(!list_fallback.manual_upload);
    assert_eq!(list_fallback.index.rows, first.index.rows);
    assert_eq!(list_fallback.manifest, first.manifest);
    assert_eq!(
        list_fallback.remote_filename.as_deref(),
        Some(REMOTE_FILENAME)
    );
    assert_eq!(list_fallback.remote_mtime, Some(ts(REMOTE_TIME)));
    let list_error = list_fallback.last_error.expect("last error");
    assert!(list_error.contains("offline"));
    assert_eq!(list_fallback.warnings.len(), 1);
    assert!(list_fallback.warnings[0].contains("cached"));
    assert_eq!(fake.metadata_calls(), 1, "listing failure short-circuits");
    assert_eq!(fake.download_calls(), 1);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest_bytes);

    // Metadata error with valid cache -> fallback via load_meeting_index.
    fake.queue_list(index_entries());
    fake.queue_metadata_error(FakeError::timeout());
    let meeting = Sa3Meeting {
        name: MEETING.to_owned(),
        number: Some(125),
        docs_ftp_path: DOCS_PATH.to_owned(),
        docs_https_url: "https://ftp.example.test/Docs".to_owned(),
    };
    let metadata_fallback = cache
        .load_meeting_index(&meeting, now2())
        .expect("metadata fallback");
    assert!(metadata_fallback.cached);
    assert!(metadata_fallback.fallback);
    let metadata_error = metadata_fallback.last_error.expect("last error");
    assert!(metadata_error.contains("timeout"));
    assert_eq!(metadata_fallback.warnings.len(), 1);
    assert_eq!(fake.download_calls(), 1);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);

    // Download error (remote newer) with valid cache -> fallback and preserve.
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(NEWER_REMOTE_TIME)));
    fake.queue_download_error(FakeError::io());
    let download_fallback = cache
        .load_index(MEETING, now2())
        .expect("download fallback");
    assert!(download_fallback.cached);
    assert!(download_fallback.fallback);
    assert!(!download_fallback.downloaded);
    let download_error = download_fallback.last_error.expect("last error");
    assert!(download_error.contains("offline io"));
    assert_eq!(download_fallback.manifest, first.manifest);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest_bytes);
    assert_no_staging_leftovers(&root);
    assert_eq!(fake.download_calls(), 2);

    // Partial download failure also removes its .part file and preserves cache.
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(NEWER_REMOTE_TIME)));
    fake.queue_partial_download_error(b"partial garbage".to_vec(), FakeError::io());
    let partial_fallback = cache
        .load_index(MEETING, now2())
        .expect("partial download fallback");
    assert!(partial_fallback.cached);
    assert!(partial_fallback.fallback);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest_bytes);
    assert_no_staging_leftovers(&root);
    assert_eq!(fake.download_calls(), 3);

    // No .xlsx file in a successful listing is a typed error (legacy "No
    // Excel" is not caught by the FTP-cache fallback path).
    fake.queue_list(vec![entry("notes.txt", false)]);
    let no_index = cache.load_index(MEETING, now2()).unwrap_err();
    assert!(
        matches!(no_index, IndexCacheError::NoRemoteIndex { ref remote_dir } if remote_dir == DOCS_PATH),
        "unexpected error: {no_index}"
    );
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);

    // No cache + listing error -> typed transport error.
    let empty_dir = tempdir().unwrap();
    let empty_settings = settings_in(empty_dir.path());
    let empty_fake = FakeTransport::new();
    let empty_cache = IndexCache::new(empty_settings, empty_fake.clone());
    empty_fake.queue_list_error(FakeError::permanent());
    let err = empty_cache.load_index(MEETING, now()).unwrap_err();
    assert!(
        matches!(
            err,
            IndexCacheError::Transport {
                operation: "listing",
                ..
            }
        ),
        "unexpected error: {err}"
    );
    assert!(!workbooks_dir(empty_dir.path()).exists());

    // No cache + metadata error -> typed metadata error.
    empty_fake.queue_list(index_entries());
    empty_fake.queue_metadata_error(FakeError::timeout());
    let err = empty_cache.load_index(MEETING, now()).unwrap_err();
    assert!(
        matches!(
            err,
            IndexCacheError::Transport {
                operation: "metadata",
                ..
            }
        ),
        "unexpected error: {err}"
    );
    assert!(!workbooks_dir(empty_dir.path()).exists());

    // No cache + download error -> typed download error, no leftovers.
    empty_fake.queue_list(index_entries());
    empty_fake.queue_metadata(Some(ts(REMOTE_TIME)));
    empty_fake.queue_partial_download_error(b"garbage".to_vec(), FakeError::io());
    let err = empty_cache.load_index(MEETING, now()).unwrap_err();
    assert!(
        matches!(
            err,
            IndexCacheError::Transport {
                operation: "download",
                ..
            }
        ),
        "unexpected error: {err}"
    );
    let empty_root = workbooks_dir(empty_dir.path());
    assert!(!empty_root.join(LOCAL_FILENAME).exists());
    assert!(!empty_root.join(MANIFEST_FILENAME).exists());
    assert_no_staging_leftovers(&empty_root);
    assert_eq!(load_manifest(&paths, MEETING).unwrap(), first.manifest);
}

#[test]
fn corrupt_cache_redownloads_and_fails_without_valid_cache_on_download_error() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let paths = settings.paths.clone();
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings, fake.clone());
    let bytes1 = sample_workbook("v1");
    let bytes2 = sample_workbook("v2");
    let root = workbooks_dir(dir.path());
    let workbook_path = root.join(LOCAL_FILENAME);
    let manifest_file = root.join(MANIFEST_FILENAME);

    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download(bytes1.clone());
    let first = cache.load_index(MEETING, now()).unwrap();

    // Corrupt workbook bytes (hash/size and parse invalid): redownload even
    // when remote mtime would normally be reused.
    fs::write(&workbook_path, b"corrupted local cache").unwrap();
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download(bytes2.clone());
    let recovered = cache.load_index(MEETING, now2()).expect("recover cache");
    assert!(recovered.downloaded);
    assert!(!recovered.cached);
    assert!(!recovered.fallback);
    assert_eq!(recovered.index.rows[0].title, "Security title v2");
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes2);
    assert_manifest_matches(&recovered.manifest, IndexSource::Remote, &bytes2, now2());
    assert_ne!(recovered.manifest.sha256, first.manifest.sha256);
    assert_no_staging_leftovers(&root);

    // Corrupt cache + failed download -> typed download error (no stale
    // fallback), old corrupt bytes and prior manifest left untouched.
    fs::write(&workbook_path, b"corrupted again").unwrap();
    let manifest_before = fs::read(&manifest_file).unwrap();
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download_error(FakeError::permanent());
    let err = cache.load_index(MEETING, now2()).unwrap_err();
    assert!(
        matches!(
            err,
            IndexCacheError::Transport {
                operation: "download",
                ..
            }
        ),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&workbook_path).unwrap(), b"corrupted again");
    assert_eq!(fs::read(&manifest_file).unwrap(), manifest_before);
    assert_no_staging_leftovers(&root);
    assert_eq!(fake.download_calls(), 3);

    // Restore valid workbook but corrupt manifest: cache is invalid and gets
    // redownloaded, rewriting a valid schema-v1 manifest.
    fs::write(&workbook_path, &bytes2).unwrap();
    fs::write(
        &manifest_file,
        br#"{"schema_version":2,"meeting":"TSGS3_125_Dallas"}"#,
    )
    .unwrap();
    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download(bytes2.clone());
    let rewritten = cache.load_index(MEETING, now3()).expect("rewrite manifest");
    assert!(rewritten.downloaded);
    assert_eq!(load_manifest(&paths, MEETING).unwrap(), rewritten.manifest);
    assert_eq!(rewritten.manifest.updated_at, now3());
    assert_no_staging_leftovers(&root);
}

#[test]
fn downloaded_invalid_workbook_keeps_previous_cache_intact_and_errors() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let paths = settings.paths.clone();
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings, fake.clone());
    let bytes1 = sample_workbook("v1");
    let root = workbooks_dir(dir.path());
    let workbook_path = root.join(LOCAL_FILENAME);
    let manifest_file = root.join(MANIFEST_FILENAME);

    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(REMOTE_TIME)));
    fake.queue_download(bytes1.clone());
    let first = cache.load_index(MEETING, now()).unwrap();
    let manifest_before = fs::read(&manifest_file).unwrap();

    fake.queue_list(index_entries());
    fake.queue_metadata(Some(ts(NEWER_REMOTE_TIME)));
    fake.queue_download(b"not a valid xlsx workbook".to_vec());
    let err = cache.load_index(MEETING, now2()).unwrap_err();
    assert!(
        matches!(err, IndexCacheError::Workbook { ref path, .. } if path == &workbook_path),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);
    assert_eq!(fs::read(&manifest_file).unwrap(), manifest_before);
    assert_eq!(load_manifest(&paths, MEETING).unwrap(), first.manifest);
    assert_eq!(
        cache.load_cached_index(MEETING).unwrap().index.rows,
        first.index.rows
    );
    assert_no_staging_leftovers(&root);
    assert_eq!(fake.download_calls(), 2);

    // First-ever download that is invalid leaves no canonical or part files.
    let empty_dir = tempdir().unwrap();
    let empty_settings = settings_in(empty_dir.path());
    let empty_fake = FakeTransport::new();
    let empty_cache = IndexCache::new(empty_settings, empty_fake.clone());
    empty_fake.queue_list(index_entries());
    empty_fake.queue_metadata(Some(ts(REMOTE_TIME)));
    empty_fake.queue_download(b"broken".to_vec());
    let err = empty_cache.load_index(MEETING, now()).unwrap_err();
    assert!(matches!(err, IndexCacheError::Workbook { .. }));
    let empty_root = workbooks_dir(empty_dir.path());
    assert!(!empty_root.join(LOCAL_FILENAME).exists());
    assert!(!empty_root.join(MANIFEST_FILENAME).exists());
    assert_no_staging_leftovers(&empty_root);
}

// ---------------------------------------------------------------------------
// Manifest helpers, determinism, scan and remove
// ---------------------------------------------------------------------------

#[test]
fn manifest_serialization_is_deterministic_validated_and_roundtrips() {
    let manifest = IndexManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        meeting: MEETING.to_owned(),
        local_filename: LOCAL_FILENAME.to_owned(),
        remote_filename: Some(REMOTE_FILENAME.to_owned()),
        remote_mtime: Some(ts(REMOTE_TIME)),
        size_bytes: 123,
        sha256: "a".repeat(64),
        updated_at: now(),
        source: IndexSource::Remote,
        original_filename: None,
    };

    let bytes = manifest_bytes(&manifest).unwrap();
    assert_eq!(bytes, manifest_bytes(&manifest).unwrap());
    assert!(bytes.ends_with(b"\n"));
    let text = String::from_utf8(bytes.clone()).unwrap();
    let order = [
        "\"schema_version\"",
        "\"meeting\"",
        "\"local_filename\"",
        "\"remote_filename\"",
        "\"remote_mtime\"",
        "\"size_bytes\"",
        "\"sha256\"",
        "\"updated_at\"",
        "\"source\"",
        "\"original_filename\"",
    ];
    let mut previous = 0;
    for field in order {
        let position = text
            .find(field)
            .unwrap_or_else(|| panic!("missing {field}"));
        assert!(
            position >= previous,
            "field {field} out of deterministic order"
        );
        previous = position;
    }
    let parsed: IndexManifest = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed, manifest);
    assert_eq!(
        serde_json::to_string(&IndexSource::Remote).unwrap(),
        "\"remote\""
    );
    assert_eq!(
        serde_json::to_string(&IndexSource::Manual).unwrap(),
        "\"manual\""
    );
    assert_eq!(
        serde_json::to_string(&IndexSource::Fallback).unwrap(),
        "\"fallback\""
    );

    let mut manual = manifest.clone();
    manual.source = IndexSource::Manual;
    manual.remote_filename = None;
    manual.remote_mtime = None;
    manual.original_filename = Some("uploaded.xlsx".to_owned());
    manual.validate(MEETING, LOCAL_FILENAME).unwrap();
    let manual_roundtrip: IndexManifest =
        serde_json::from_slice(&manifest_bytes(&manual).unwrap()).unwrap();
    assert_eq!(manual_roundtrip, manual);

    let mut fallback = manifest.clone();
    fallback.source = IndexSource::Fallback;
    let fallback_roundtrip: IndexManifest =
        serde_json::from_slice(&manifest_bytes(&fallback).unwrap()).unwrap();
    assert_eq!(fallback_roundtrip, fallback);

    // Validation rejects wrong schema/identity/hash and unsafe filenames.
    let mut bad = manifest.clone();
    bad.schema_version = 2;
    assert!(bad.validate(MEETING, LOCAL_FILENAME).is_err());
    let mut bad = manifest.clone();
    bad.meeting = "TSGS3_999_Other".to_owned();
    assert!(bad.validate(MEETING, LOCAL_FILENAME).is_err());
    let mut bad = manifest.clone();
    bad.local_filename = "../evil.xlsx".to_owned();
    assert!(bad.validate(MEETING, LOCAL_FILENAME).is_err());
    let mut bad = manifest.clone();
    bad.sha256 = "xyz".to_owned();
    assert!(bad.validate(MEETING, LOCAL_FILENAME).is_err());
    let mut bad = manifest.clone();
    bad.remote_filename = Some("../evil.xlsx".to_owned());
    assert!(bad.validate(MEETING, LOCAL_FILENAME).is_err());
    let mut bad = manifest.clone();
    bad.original_filename = Some("../evil.xlsx".to_owned());
    assert!(bad.validate(MEETING, LOCAL_FILENAME).is_err());
    let mut bad = manifest;
    bad.original_filename = Some("a".repeat(MAX_ORIGINAL_FILENAME_BYTES + 1));
    assert!(bad.validate(MEETING, LOCAL_FILENAME).is_err());

    // Unknown fields are rejected by the versioned manifest schema.
    let mut value: Value = serde_json::from_slice(&bytes).unwrap();
    value["unexpected"] = Value::Bool(true);
    assert!(serde_json::from_value::<IndexManifest>(value).is_err());
}

#[test]
fn manifest_scan_load_and_remove_helpers_work_on_cache_directory() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let paths = settings.paths.clone();
    let cache = IndexCache::new(settings.clone(), FakeTransport::new());
    let bytes1 = sample_workbook("v1");
    let bytes2 = sample_workbook("v2");

    let meeting_a = "TSGS3_130_Calgary";
    let meeting_b = "TSGS3_129_Prague";
    let outcome_a = cache
        .save_manual_upload(meeting_a, &bytes1, Some("first.xlsx"), now())
        .unwrap();
    let outcome_b = cache
        .save_manual_upload(meeting_b, &bytes2, Some("second.xlsx"), now2())
        .unwrap();

    // Non-matching and malformed manifests are ignored by scan_manifests.
    let root = workbooks_dir(dir.path());
    fs::write(root.join("unrelated.json"), b"{}").unwrap();
    fs::write(
        root.join("meeting_index_TSGS3_999_Bad.manifest.json"),
        b"{\"schema_version\":1}",
    )
    .unwrap();

    let scanned = scan_manifests(&paths);
    assert_eq!(
        scanned,
        vec![outcome_b.manifest.clone(), outcome_a.manifest.clone()]
    );
    assert_eq!(
        load_manifest(&paths, meeting_a).unwrap(),
        outcome_a.manifest
    );
    assert_eq!(
        load_manifest(&paths, meeting_b).unwrap(),
        outcome_b.manifest
    );
    assert_eq!(
        load_manifest(&paths, meeting_a).unwrap(),
        outcome_a.manifest
    );
    assert!(matches!(
        load_manifest(&paths, "TSGS3_999_Bad"),
        Err(IndexCacheError::Manifest { .. })
    ));
    assert!(matches!(
        load_manifest(&paths, "TSGS3_404_Missing"),
        Err(IndexCacheError::Manifest { .. })
    ));
    assert_eq!(scan_cached_indexes(&paths).len(), 2);

    // remove_cached_index removes both workbook and manifest.
    assert!(remove_cached_index(&paths, meeting_a).unwrap());
    assert!(!remove_cached_index(&paths, meeting_a).unwrap());
    assert!(!outcome_a.workbook_path.exists());
    assert!(!manifest_path(&paths, meeting_a).unwrap().exists());
    assert_eq!(scan_manifests(&paths), vec![outcome_b.manifest.clone()]);
    assert_eq!(scan_cached_indexes(&paths).len(), 1);
    assert!(remove_cached_index(&paths, meeting_b).unwrap());
    assert!(scan_manifests(&paths).is_empty());

    // Missing workbooks directory is treated as empty, not an error.
    let missing_dir = tempdir().unwrap();
    let missing_paths = settings_in(missing_dir.path()).paths;
    assert!(!remove_cached_index(&missing_paths, MEETING).unwrap());
    assert!(scan_manifests(&missing_paths).is_empty());
}

// ---------------------------------------------------------------------------
// Manual upload / selection tests
// ---------------------------------------------------------------------------

#[test]
fn manual_upload_saves_replaces_and_rejects_bad_inputs_without_touching_cache() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let paths = settings.paths.clone();
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings.clone(), fake.clone());
    let bytes1 = sample_workbook("manual v1");
    let bytes2 = sample_workbook("manual v2");
    let root = workbooks_dir(dir.path());
    let workbook_path = root.join(LOCAL_FILENAME);
    let manifest_file = root.join(MANIFEST_FILENAME);

    let first = cache
        .save_manual_upload(MEETING, &bytes1, Some("  TDoc_List_upload.xlsx  "), now())
        .expect("manual upload v1");
    assert!(first.manual_upload);
    assert!(!first.cached);
    assert!(!first.downloaded);
    assert!(!first.fallback);
    assert!(first.warnings.is_empty());
    assert_eq!(first.last_error, None);
    assert_eq!(first.source(), IndexSource::Manual);
    assert_eq!(first.index.rows[0].title, "Security title manual v1");
    assert_eq!(first.index.meeting.as_deref(), Some(MEETING));
    assert_eq!(first.manifest.remote_filename, None);
    assert_eq!(first.manifest.remote_mtime, None);
    assert_eq!(
        first.manifest.original_filename.as_deref(),
        Some("TDoc_List_upload.xlsx")
    );
    assert_manifest_matches(&first.manifest, IndexSource::Manual, &bytes1, now());
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);
    assert_eq!(load_manifest(&paths, MEETING).unwrap(), first.manifest);
    assert_eq!(
        fs::read(&manifest_file).unwrap(),
        manifest_bytes(&first.manifest).unwrap()
    );
    assert_eq!(scan_manifests(&paths), vec![first.manifest.clone()]);
    assert_no_staging_leftovers(&root);

    // load_cached_index reads the local cache with no remote calls.
    let cached = cache.load_cached_index(MEETING).unwrap();
    assert!(cached.cached);
    assert!(!cached.downloaded);
    assert!(!cached.fallback);
    assert!(!cached.manual_upload);
    assert_eq!(cached.manifest, first.manifest);
    assert_eq!(cached.index.rows, first.index.rows);
    assert_eq!(fake.list_calls(), 0);
    assert_eq!(fake.metadata_calls(), 0);
    assert_eq!(fake.download_calls(), 0);

    // Replacement with a long original filename sanitizes/truncates it.
    let long_name = format!("{}.xlsx", "x".repeat(MAX_ORIGINAL_FILENAME_BYTES + 20));
    let second = cache
        .save_manual_upload(MEETING, &bytes2, Some(&long_name), now2())
        .expect("manual upload v2");
    assert_eq!(second.index.rows[0].title, "Security title manual v2");
    assert_manifest_matches(&second.manifest, IndexSource::Manual, &bytes2, now2());
    let stored_name = second.manifest.original_filename.as_deref().unwrap();
    assert_eq!(stored_name.len(), MAX_ORIGINAL_FILENAME_BYTES);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes2);
    assert_eq!(load_manifest(&paths, MEETING).unwrap(), second.manifest);
    assert_no_staging_leftovers(&root);

    let saved_manifest = fs::read(&manifest_file).unwrap();
    let saved_workbook = fs::read(&workbook_path).unwrap();

    // Oversize upload rejected before touching cache.
    let small_limit = (bytes2.len() as u64).saturating_sub(1);
    let small_cache = IndexCache::new(settings.clone(), fake.clone())
        .with_max_download_bytes(small_limit)
        .unwrap();
    assert_eq!(small_cache.max_download_bytes(), small_limit);
    let err = small_cache
        .save_manual_upload(MEETING, &bytes2, Some("ok.xlsx"), now3())
        .unwrap_err();
    assert!(
        matches!(err, IndexCacheError::TooLarge { limit, .. } if limit == small_limit),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&workbook_path).unwrap(), saved_workbook);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest);

    // Zero max size rejected.
    assert!(matches!(
        IndexCache::new(settings.clone(), fake.clone()).with_max_download_bytes(0),
        Err(IndexCacheError::InvalidLimit)
    ));

    // Malformed workbook rejected and existing cache untouched.
    let err = cache
        .save_manual_upload(MEETING, b"not an xlsx", Some("broken.xlsx"), now3())
        .unwrap_err();
    assert!(
        matches!(err, IndexCacheError::Workbook { ref path, .. } if path == &workbook_path),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&workbook_path).unwrap(), saved_workbook);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest);

    // Invalid/traversal meeting identifiers rejected.
    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../secret",
        "TSGS3_125/../../etc",
        "TSGS3/125",
        "TSGS3\\125",
        "TSGS3 125",
        "TSGS3_125\n",
    ] {
        let err = cache
            .save_manual_upload(bad, &bytes1, Some("ok.xlsx"), now3())
            .unwrap_err();
        assert!(
            matches!(err, IndexCacheError::Sa3(Sa3Error::InvalidMeeting(_))),
            "meeting {bad:?} should be rejected, got {err}"
        );
    }
    assert_eq!(fs::read(&workbook_path).unwrap(), saved_workbook);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest);
    assert!(!dir.path().join("state/secret.xlsx").exists());

    // Unsafe original filenames rejected and cache untouched.
    for bad in [
        "../evil.xlsx",
        "dir/evil.xlsx",
        "dir\\evil.xlsx",
        "bad\nname.xlsx",
        "bad\0name.xlsx",
        "..",
        "evil..xlsx",
    ] {
        let err = cache
            .save_manual_upload(MEETING, &bytes1, Some(bad), now3())
            .unwrap_err();
        assert!(
            matches!(err, IndexCacheError::InvalidFilename(_)),
            "filename {bad:?} should be rejected, got {err}"
        );
    }
    assert_eq!(fs::read(&workbook_path).unwrap(), saved_workbook);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest);

    // Whitespace-only original filename becomes None.
    let unnamed = cache
        .save_manual_upload(MEETING, &bytes2, Some("   "), now3())
        .expect("upload without original filename");
    assert_eq!(unnamed.manifest.original_filename, None);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes2);
    assert_no_staging_leftovers(&root);
    assert_eq!(fake.list_calls(), 0);
    assert_eq!(fake.metadata_calls(), 0);
    assert_eq!(fake.download_calls(), 0);
}

#[test]
fn manual_file_selection_enforces_containment_regular_file_symlinks_and_limit() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings.clone(), fake.clone());
    let allowed = dir.path().join("uploads");
    let nested = allowed.join("sub");
    fs::create_dir_all(&nested).unwrap();
    let bytes1 = sample_workbook("selected v1");
    let bytes2 = sample_workbook("selected v2");
    let valid1 = allowed.join("valid.xlsx");
    let valid2 = nested.join("valid2.xlsx");
    let outside = dir.path().join("secret.xlsx");
    fs::write(&valid1, &bytes1).unwrap();
    fs::write(&valid2, &bytes2).unwrap();
    fs::write(&outside, &bytes1).unwrap();

    // Absolute selection under allowed root.
    let first = cache
        .save_manual_file(MEETING, &valid1, &allowed, now())
        .expect("select absolute local file");
    assert!(first.manual_upload);
    assert_eq!(first.source(), IndexSource::Manual);
    assert_eq!(first.index.rows[0].title, "Security title selected v1");
    assert_eq!(
        first.manifest.original_filename.as_deref(),
        Some("valid.xlsx")
    );
    assert_manifest_matches(&first.manifest, IndexSource::Manual, &bytes1, now());
    let root = workbooks_dir(dir.path());
    let workbook_path = root.join(LOCAL_FILENAME);
    let manifest_file = root.join(MANIFEST_FILENAME);
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes1);

    // Relative selection resolved under the canonical allowed root.
    let second = cache
        .save_manual_file(MEETING, Path::new("sub/valid2.xlsx"), &allowed, now2())
        .expect("select relative local file");
    assert_eq!(second.index.rows[0].title, "Security title selected v2");
    assert_eq!(
        second.manifest.original_filename.as_deref(),
        Some("valid2.xlsx")
    );
    assert_manifest_matches(&second.manifest, IndexSource::Manual, &bytes2, now2());
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes2);
    let saved_manifest = fs::read(&manifest_file).unwrap();

    // Outside allowed root -> rejected.
    let err = cache
        .save_manual_file(MEETING, &outside, &allowed, now3())
        .unwrap_err();
    assert!(
        matches!(err, IndexCacheError::InvalidSelection(_)),
        "unexpected error: {err}"
    );

    // Parent traversal (existing file outside) -> rejected.
    let traversal = allowed.join("../secret.xlsx");
    let err = cache
        .save_manual_file(MEETING, &traversal, &allowed, now3())
        .unwrap_err();
    assert!(
        matches!(err, IndexCacheError::InvalidSelection(_)),
        "unexpected error: {err}"
    );

    // Directory and empty path -> rejected.
    let err = cache
        .save_manual_file(MEETING, &allowed, &allowed, now3())
        .unwrap_err();
    assert!(matches!(err, IndexCacheError::InvalidSelection(_)));
    let err = cache
        .save_manual_file(MEETING, Path::new(""), &allowed, now3())
        .unwrap_err();
    assert!(matches!(err, IndexCacheError::InvalidSelection(_)));

    // Symlink source -> rejected, even if it points to a valid workbook.
    #[cfg(unix)]
    {
        let link = allowed.join("link.xlsx");
        std::os::unix::fs::symlink(&valid1, &link).unwrap();
        let err = cache
            .save_manual_file(MEETING, &link, &allowed, now3())
            .unwrap_err();
        assert!(
            matches!(err, IndexCacheError::InvalidSelection(_)),
            "unexpected error: {err}"
        );

        // Symlinked directory escaping the allowed root -> rejected after
        // canonical containment check.
        let escape_link = allowed.join("escape");
        std::os::unix::fs::symlink(dir.path(), &escape_link).unwrap();
        let escaped = escape_link.join("secret.xlsx");
        let err = cache
            .save_manual_file(MEETING, &escaped, &allowed, now3())
            .unwrap_err();
        assert!(
            matches!(err, IndexCacheError::InvalidSelection(_)),
            "unexpected error: {err}"
        );
    }

    // Malformed selected workbook -> rejected and cache untouched.
    let malformed = allowed.join("malformed.xlsx");
    fs::write(&malformed, b"not a workbook").unwrap();
    let err = cache
        .save_manual_file(MEETING, &malformed, &allowed, now3())
        .unwrap_err();
    assert!(matches!(err, IndexCacheError::Workbook { .. }));
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes2);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest);

    // Oversize selected file -> rejected before parsing and cache untouched.
    let small_limit = (bytes2.len() as u64).saturating_sub(1);
    let small_cache = IndexCache::new(settings, fake.clone())
        .with_max_download_bytes(small_limit)
        .unwrap();
    let err = small_cache
        .save_manual_file(MEETING, &valid2, &allowed, now3())
        .unwrap_err();
    assert!(
        matches!(err, IndexCacheError::TooLarge { limit, .. } if limit == small_limit),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&workbook_path).unwrap(), bytes2);
    assert_eq!(fs::read(&manifest_file).unwrap(), saved_manifest);
    // Source files remain untouched (copy, not move).
    assert!(valid1.exists());
    assert!(valid2.exists());
    assert_no_staging_leftovers(&root);
    assert_eq!(fake.list_calls(), 0);
    assert_eq!(fake.metadata_calls(), 0);
    assert_eq!(fake.download_calls(), 0);
}

// ---------------------------------------------------------------------------
// Path safety and construction tests
// ---------------------------------------------------------------------------

#[test]
fn invalid_meetings_are_rejected_before_any_transport_call() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings, fake.clone());

    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../secret",
        "TSGS3_125/../../etc",
        "TSGS3/125",
        "TSGS3\\125",
        "TSGS3 125",
        "TSGS3_125\n",
        "TSGS3_125..",
    ] {
        let err = cache.load_index(bad, now()).unwrap_err();
        assert!(
            matches!(err, IndexCacheError::Sa3(Sa3Error::InvalidMeeting(_))),
            "meeting {bad:?} should be rejected, got {err}"
        );
        let err = cache.load_cached_index(bad).unwrap_err();
        assert!(matches!(
            err,
            IndexCacheError::Sa3(Sa3Error::InvalidMeeting(_))
        ));
    }
    assert_eq!(fake.list_calls(), 0);
    assert_eq!(fake.metadata_calls(), 0);
    assert_eq!(fake.download_calls(), 0);
    assert!(!workbooks_dir(dir.path()).exists());
}

#[test]
fn symlinked_cache_root_and_cache_files_are_rejected() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let fake = FakeTransport::new();
    let cache = IndexCache::new(settings.clone(), fake);
    let bytes = sample_workbook("symlink v1");

    // A symlinked workbooks_dir is rejected and nothing is written through it.
    #[cfg(unix)]
    {
        let state = dir.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let root = state.join("workbooks");
        std::os::unix::fs::symlink(&outside, &root).unwrap();
        let err = cache
            .save_manual_upload(MEETING, &bytes, Some("upload.xlsx"), now())
            .unwrap_err();
        assert!(
            matches!(err, IndexCacheError::UnsafeCacheRoot { .. }),
            "unexpected error: {err}"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert!(scan_manifests(&settings.paths).is_empty());
        fs::remove_file(&root).unwrap();
    }

    // Valid cache, then replace workbook with a symlink to an outside file:
    // symlinks are never read as cache content.
    let setup = cache
        .save_manual_upload(MEETING, &bytes, Some("upload.xlsx"), now())
        .unwrap();
    let root = workbooks_dir(dir.path());
    let workbook_path = root.join(LOCAL_FILENAME);
    let manifest_file = root.join(MANIFEST_FILENAME);
    #[cfg(unix)]
    {
        let target = dir.path().join("outside-workbook.xlsx");
        fs::write(&target, &bytes).unwrap();
        fs::remove_file(&workbook_path).unwrap();
        std::os::unix::fs::symlink(&target, &workbook_path).unwrap();
        let err = cache.load_cached_index(MEETING).unwrap_err();
        assert!(
            matches!(err, IndexCacheError::InvalidCache { .. }),
            "unexpected error: {err}"
        );
        // remove_cached_index validates both paths before removing anything.
        let err = remove_cached_index(&settings.paths, MEETING).unwrap_err();
        assert!(matches!(err, IndexCacheError::InvalidCache { .. }));
        assert!(
            manifest_file.exists(),
            "manifest must not be removed on rejection"
        );
        assert!(fs::symlink_metadata(&workbook_path)
            .unwrap()
            .file_type()
            .is_symlink());

        // Symlinked manifest is ignored by scan and rejected by load.
        fs::remove_file(&workbook_path).unwrap();
        fs::write(&workbook_path, &bytes).unwrap();
        let manifest_target = dir.path().join("outside-manifest.json");
        fs::write(&manifest_target, manifest_bytes(&setup.manifest).unwrap()).unwrap();
        fs::remove_file(&manifest_file).unwrap();
        std::os::unix::fs::symlink(&manifest_target, &manifest_file).unwrap();
        assert!(scan_manifests(&settings.paths).is_empty());
        assert!(matches!(
            load_manifest(&settings.paths, MEETING),
            Err(IndexCacheError::Manifest { .. })
        ));
    }
}

#[test]
fn from_settings_constructs_native_transport_without_network_and_limits_apply() {
    let dir = tempdir().unwrap();
    let settings = settings_in(dir.path());
    let cache = IndexCache::from_settings(settings).expect("construct native cache");
    assert_eq!(cache.settings().ftp_server, "ftp.example.test");
    assert_eq!(cache.settings().ftp_port, 21);
    assert_eq!(cache.max_download_bytes(), DEFAULT_MAX_INDEX_DOWNLOAD_BYTES);
    let custom = cache.with_max_download_bytes(1024).expect("positive limit");
    assert_eq!(custom.max_download_bytes(), 1024);
    assert!(!workbooks_dir(dir.path()).exists());
}
