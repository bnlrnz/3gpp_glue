//! S5-09 offline tests: SA3 runtime facade, typed operations with
//! cross-process locks/events/status, read-only read models, search/fetch and
//! status manifests. No network, shell or external services are used.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use glue_3gpp::transport::{
    sha256_hex_bytes, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, TransportError,
};
use glue_core::config::Config;
use glue_core::lock::ResourceLock;
use glue_core::ops::{OperationStatus, INTERRUPTED_ERROR};
use glue_sa3::config::Sa3Settings;
use glue_sa3::filter::{FilterOptions, FilterPath, TITLE_FILTER_HINT};
use glue_sa3::model::Sa3Tdoc;
use glue_sa3::operations::{
    effective_search_limit, DocumentDownloadRequest, FetchRequest, Sa3OpsError, SearchRequest,
    TableRequest, DEFAULT_SEARCH_LIMIT, MAX_OPERATION_ERROR_CHARS, MAX_SEARCH_LIMIT, OP_DOWNLOADS,
    OP_INDEX_LOAD, OP_INDEX_REMOVE, OP_INDEX_UPLOAD, OP_MEETINGS_REFRESH, OP_TABLE_SAVE,
};
use glue_sa3::paths::Sa3Paths;
use glue_sa3::runtime::{Sa3Runtime, SA3_DOWNLOADS_RESOURCE, SA3_WORKBOOKS_RESOURCE};
use glue_sa3::status::{
    collect_status, format_utc_iso, Sa3StatusManifest, SA3_CAPABILITIES, SA3_ROLE, SA3_STATUS_NAME,
    SA3_TYPED_CAPABILITIES, SA3_VERSION,
};
use glue_sa3::table::{SortColumn, TableContext, TableSelection};
use serde_json::{json, Value};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

const BASE_PATH: &str = "/tsg_sa/WG3_Security";
const MEETING: &str = "TSGS3_125_Dallas";
const MEETING_2: &str = "TSGS3_126_Goa";
const INDEX_REMOTE: &str = "TDoc_List_125.xlsx";
const REMOTE_TIME: &str = "2025-01-01T08:00:00Z";

const HEADERS: [&str; 11] = [
    "TDoc",
    "Agenda item",
    "Spec",
    "Title",
    "Source",
    "Type",
    "Agenda item description",
    "Release",
    "Current Version",
    "Related WIs",
    "TDoc Status",
];

fn ts(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn now() -> DateTime<Utc> {
    ts("2025-01-03T12:00:00Z")
}

fn now2() -> DateTime<Utc> {
    ts("2025-01-04T12:00:00Z")
}

fn now3() -> DateTime<Utc> {
    ts("2025-01-05T12:00:00Z")
}

fn fixed_timestamp() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(2 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 12, 22, 23, 45, 9)
        .single()
        .unwrap()
}

fn docs_path(meeting: &str) -> String {
    format!("{BASE_PATH}/{meeting}/Docs")
}

// ---------------------------------------------------------------------------
// Synthetic XLSX builder (same minimal dialect as S5-04 tests)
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

fn workbook_with_first_title(first_title: &str) -> Vec<u8> {
    let rows = vec![
        vec![
            "S3-250001",
            "6.1",
            "33.328",
            first_title,
            "BSI",
            "CR",
            "Security Assurance",
            "Rel-18",
            "1",
            "WI1",
            "available",
        ],
        vec![
            "S3-250002",
            "7.2",
            "33.501",
            "Other security title",
            "Nokia, Ericsson",
            "TDoc",
            "Network Slicing",
            "Rel-19",
            "2",
            "WI2",
            "revised",
        ],
        vec![
            "S3-250003",
            "6.1",
            "33.328",
            "S3-250001 overview",
            "BSI",
            "CR",
            "Security Assurance",
            "Rel-18",
            "1",
            "WI3",
            "available",
        ],
    ];
    build_xlsx(&HEADERS, &rows)
}

// ---------------------------------------------------------------------------
// Fake transport
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum ListReply {
    Entries(Vec<RemoteEntry>),
    Error(String),
}

#[derive(Debug, Clone)]
struct DownloadCall {
    remote_path: String,
    destination: PathBuf,
    options: DownloadOptions,
}

struct FakeTransport {
    listings: Mutex<HashMap<String, ListReply>>,
    metadata: Mutex<HashMap<String, RemoteMetadata>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    list_calls: Mutex<Vec<String>>,
    metadata_calls: Mutex<Vec<String>>,
    download_calls: Mutex<Vec<DownloadCall>>,
}

impl FakeTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            listings: Mutex::new(HashMap::new()),
            metadata: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            list_calls: Mutex::new(Vec::new()),
            metadata_calls: Mutex::new(Vec::new()),
            download_calls: Mutex::new(Vec::new()),
        })
    }

    fn set_entries(&self, dir: &str, entries: Vec<RemoteEntry>) {
        self.listings
            .lock()
            .unwrap()
            .insert(dir.to_owned(), ListReply::Entries(entries));
    }

    fn set_listing_error(&self, dir: &str, message: &str) {
        self.listings
            .lock()
            .unwrap()
            .insert(dir.to_owned(), ListReply::Error(message.to_owned()));
    }

    fn set_metadata(&self, path: &str, modified: Option<DateTime<Utc>>) {
        self.metadata.lock().unwrap().insert(
            path.to_owned(),
            RemoteMetadata {
                size: None,
                modified,
            },
        );
    }

    fn set_file(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), bytes.into());
    }

    fn list_calls(&self) -> Vec<String> {
        self.list_calls.lock().unwrap().clone()
    }

    fn metadata_calls(&self) -> Vec<String> {
        self.metadata_calls.lock().unwrap().clone()
    }

    fn download_calls(&self) -> Vec<DownloadCall> {
        self.download_calls.lock().unwrap().clone()
    }

    fn total_calls(&self) -> usize {
        self.list_calls().len() + self.metadata_calls().len() + self.download_calls().len()
    }
}

fn permanent(message: &str) -> TransportError {
    TransportError::PermanentStatus {
        protocol: "ftp",
        status: Some(550),
        message: message.to_owned(),
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.list_calls.lock().unwrap().push(remote_dir.to_owned());
        let reply = self.listings.lock().unwrap().get(remote_dir).cloned();
        match reply {
            Some(ListReply::Entries(entries)) => Ok(entries),
            Some(ListReply::Error(message)) => Err(permanent(&message)),
            None => Ok(Vec::new()),
        }
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        self.metadata_calls
            .lock()
            .unwrap()
            .push(remote_path.to_owned());
        Ok(self
            .metadata
            .lock()
            .unwrap()
            .get(remote_path)
            .cloned()
            .unwrap_or(RemoteMetadata {
                size: None,
                modified: None,
            }))
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        self.download_calls.lock().unwrap().push(DownloadCall {
            remote_path: remote_path.to_owned(),
            destination: dest.to_path_buf(),
            options: options.clone(),
        });
        let bytes = self
            .files
            .lock()
            .unwrap()
            .get(remote_path)
            .cloned()
            .ok_or_else(|| permanent("fake remote file missing"))?;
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
        fs::write(dest, &bytes).map_err(|source| TransportError::Io {
            context: "write fake download".to_owned(),
            source,
        })?;
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: bytes.len() as u64,
            sha256: sha256_hex_bytes(&bytes),
        })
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

fn configure_meeting(fake: &FakeTransport, meeting: &str, workbook: Vec<u8>) {
    let docs = docs_path(meeting);
    fake.set_entries(
        &docs,
        vec![entry("notes.txt", false), entry(INDEX_REMOTE, false)],
    );
    let remote = format!("{docs}/{INDEX_REMOTE}");
    fake.set_metadata(&remote, Some(ts(REMOTE_TIME)));
    fake.set_file(&remote, workbook);
}

fn configure_base_listing(fake: &FakeTransport) {
    fake.set_entries(
        BASE_PATH,
        vec![entry(MEETING, true), entry(MEETING_2, true)],
    );
}

// ---------------------------------------------------------------------------
// Config/runtime helpers
// ---------------------------------------------------------------------------

fn sa3_config(dir: &Path, sa3_section: &str) -> Config {
    let state_dir = dir.join("state");
    let public = dir.join("run/public.sock");
    let internal = dir.join("run/internal.sock");
    let toml = format!(
        r#"
role = "sa3"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}

{sa3_section}
"#,
        state_dir.display(),
        public.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("test SA3 config is valid")
}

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
        base_path: BASE_PATH.to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: "BSI".to_owned(),
        timeout_secs: 30,
    }
}

fn runtime_with(dir: &Path, fake: Arc<FakeTransport>) -> Sa3Runtime {
    Sa3Runtime::from_settings_with_transport(settings_in(dir), fake).expect("runtime builds")
}

fn selected_runtime() -> (tempfile::TempDir, Sa3Runtime, Arc<FakeTransport>) {
    let dir = tempdir().unwrap();
    let fake = FakeTransport::new();
    configure_base_listing(&fake);
    configure_meeting(&fake, MEETING, workbook_with_first_title("SCAS Security"));
    let runtime = runtime_with(dir.path(), Arc::clone(&fake));
    runtime
        .select_meeting(MEETING, now())
        .expect("selecting fixture meeting succeeds");
    (dir, runtime, fake)
}

fn assert_operation_succeeded(runtime: &Sa3Runtime, operation_id: i64, kind: &str) {
    let operation = runtime.operation(operation_id).unwrap().unwrap();
    assert_eq!(operation.kind, kind);
    assert_eq!(operation.status, OperationStatus::Succeeded);
    assert!(operation.started_at.is_some());
    assert!(operation.finished_at.is_some());
    assert_eq!(operation.owner_pid, Some(i64::from(std::process::id())));
    assert!(operation.result.is_some());
    assert!(operation.error.is_none());
    let events = runtime.events_for_operation(operation_id, 20).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, kind);
    assert_eq!(events[0].source, "sa3");
    assert_eq!(events[0].severity, glue_core::events::Severity::Info);
    assert_eq!(events[0].operation_id, Some(operation_id));
    assert_eq!(events[0].payload["operation_id"], json!(operation_id));
}

fn assert_operation_failed(runtime: &Sa3Runtime, operation_id: i64, kind: &str) -> String {
    let operation = runtime.operation(operation_id).unwrap().unwrap();
    assert_eq!(operation.kind, kind);
    assert_eq!(operation.status, OperationStatus::Failed);
    assert!(operation.result.is_none());
    let error = operation
        .error
        .clone()
        .expect("failed operation stores error");
    assert!(error.chars().count() <= MAX_OPERATION_ERROR_CHARS);
    let events = runtime.events_for_operation(operation_id, 20).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, format!("{kind}.failed"));
    assert_eq!(events[0].source, "sa3");
    assert_eq!(events[0].severity, glue_core::events::Severity::Error);
    assert_eq!(events[0].operation_id, Some(operation_id));
    assert_eq!(events[0].payload["operation_id"], json!(operation_id));
    let event_error = events[0].payload["error"].as_str().unwrap();
    assert!(event_error.chars().count() <= MAX_OPERATION_ERROR_CHARS);
    error
}

fn latest_operation_id(runtime: &Sa3Runtime) -> i64 {
    runtime.list_operations(1).unwrap()[0].id
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn runtime_constructors_validate_role_create_state_and_reject_bad_paths() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Sa3Runtime>();

    let dir = tempdir().unwrap();
    // Wrong role config is rejected before touching state.
    let stats_toml = format!(
        r#"
role = "stats"
state_dir = "{}"
internal_listener = "{}"
"#,
        dir.path().join("stats-state").display(),
        dir.path().join("stats.sock").display()
    );
    let wrong = Config::from_toml_str(&stats_toml).unwrap();
    let err = Sa3Runtime::from_config(&wrong).unwrap_err();
    assert!(
        matches!(err, Sa3OpsError::Config(ref message) if message.contains("sa3") && message.contains("stats"))
    );
    assert!(!dir.path().join("stats-state").exists());

    // Valid SA3 config with native transport constructs without connecting.
    let config = sa3_config(dir.path(), "");
    let native_runtime = Sa3Runtime::from_config(&config).expect("native runtime builds offline");
    let state = dir.path().join("state");
    assert_eq!(native_runtime.state_dir(), state.as_path());
    assert_eq!(
        native_runtime.workbooks_dir(),
        state.join("workbooks").as_path()
    );
    assert_eq!(
        native_runtime.downloads_dir(),
        state.join("downloads").as_path()
    );
    assert_eq!(
        native_runtime.paths().control_db_path,
        state.join("operations.db")
    );
    assert_eq!(native_runtime.paths().lock_dir, state.join("locks"));
    assert!(state.join("workbooks").is_dir());
    assert!(state.join("downloads").is_dir());
    assert!(state.join("locks").is_dir());
    assert!(state.join("operations.db").is_file());
    assert!(native_runtime.selected_meeting().is_none());
    assert!(native_runtime.selected_index().is_none());
    assert!(native_runtime.operation(1).unwrap().is_none());
    assert!(native_runtime.list_operations(10).unwrap().is_empty());
    assert!(native_runtime.list_events_after(0, 10).unwrap().is_empty());
    assert!(native_runtime
        .events_for_operation(1, 10)
        .unwrap()
        .is_empty());
    native_runtime.shutdown();
    native_runtime.shutdown();

    // from_config_with_transport works for a fake transport and opening an
    // existing control DB is idempotent.
    let fake = FakeTransport::new();
    let config = sa3_config(dir.path(), "");
    let runtime = Sa3Runtime::from_config_with_transport(&config, fake.clone()).unwrap();
    assert!(runtime.control_store().path().is_file());
    assert!(runtime.transport().clone().list_dir(BASE_PATH).is_ok());

    // Invalid role through from_config_with_transport is also rejected.
    let err = Sa3Runtime::from_config_with_transport(&wrong, fake).unwrap_err();
    assert!(matches!(err, Sa3OpsError::Config(_)));
}

#[test]
fn legacy_status_shape_is_unchanged_and_typed_status_reports_ok_and_degraded_without_mutation() {
    let dir = tempdir().unwrap();
    let fake = FakeTransport::new();
    configure_base_listing(&fake);
    configure_meeting(&fake, MEETING, workbook_with_first_title("SCAS Security"));
    let runtime = runtime_with(dir.path(), Arc::clone(&fake));

    // Fresh runtime: legacy exact shape and healthy typed status.
    let legacy = runtime.status(Some(now()));
    assert_eq!(legacy, collect_status(runtime.paths()));
    let legacy_json: Value = serde_json::to_value(&legacy).unwrap();
    let mut keys: Vec<&str> = legacy_json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["capabilities", "data", "health", "links", "name", "version"]
    );
    assert_eq!(legacy.name, SA3_STATUS_NAME);
    assert_eq!(legacy.version, SA3_VERSION);
    assert_eq!(legacy.capabilities, SA3_CAPABILITIES);
    assert!(legacy.health.ok);
    assert_eq!(
        legacy.health.detail,
        "No cached meeting index found; select a meeting to download one."
    );
    assert_eq!(legacy.data.counts.indexes, 0);
    assert_eq!(legacy.data.updated_at, None);
    assert_eq!(
        legacy_json["links"],
        json!({
            "home": "/",
            "meetings": "/meetings",
            "filter_options": "/filter_options"
        })
    );

    let calls_before = fake.total_calls();
    let typed = runtime.typed_status(Some(now()));
    assert_eq!(
        fake.total_calls(),
        calls_before,
        "status must not contact transport"
    );
    assert_eq!(typed.role, SA3_ROLE);
    assert_eq!(typed.name, SA3_STATUS_NAME);
    assert_eq!(typed.version, SA3_VERSION);
    assert!(typed.health.ok);
    assert_eq!(typed.health.detail, "SA3 state is healthy");
    assert!(typed.health.degraded_reasons.is_empty());
    assert_eq!(
        typed.data.updated_at.as_deref(),
        Some(format_utc_iso(now()).as_str())
    );
    assert_eq!(typed.data.counts.get("indexes"), Some(&0));
    assert_eq!(typed.data.counts.get("manifests"), Some(&0));
    assert_eq!(typed.data.counts.get("operations"), Some(&0));
    assert_eq!(typed.data.counts.get("events"), Some(&0));
    assert!(typed.selected_meeting.is_none());
    assert!(typed.latest_operation.is_none());
    assert_eq!(
        typed.capabilities,
        SA3_TYPED_CAPABILITIES
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(typed.links.home, "/");
    assert_eq!(typed.links.meetings, "/meetings");
    assert_eq!(typed.links.filter_options, "/filter_options");
    assert_eq!(typed.links.api_v1, "/api/v1");
    assert_eq!(typed.links.internal, "/internal/v1");
    let typed_json = serde_json::to_value(&typed).unwrap();
    for key in [
        "role",
        "name",
        "version",
        "health",
        "data",
        "selected_meeting",
        "capabilities",
        "links",
        "latest_operation",
    ] {
        assert!(typed_json.get(key).is_some(), "typed status missing {key}");
    }

    // After a selected/loaded index the typed status reports the selection,
    // counts and latest operation; legacy status keeps its exact shape.
    runtime.select_meeting(MEETING, now()).unwrap();
    let typed = runtime.typed_status(Some(now3()));
    assert!(typed.health.ok);
    let counts = &typed.data.counts;
    assert_eq!(counts.get("indexes"), Some(&1));
    assert_eq!(counts.get("manifests"), Some(&1));
    assert_eq!(counts.get("operations"), Some(&1));
    assert_eq!(counts.get("events"), Some(&1));
    let selected = typed.selected_meeting.as_ref().unwrap();
    assert_eq!(selected.meeting.name, MEETING);
    assert_eq!(
        selected.index_filename,
        "meeting_index_TSGS3_125_Dallas.xlsx"
    );
    assert_eq!(selected.rows, 3);
    assert_eq!(selected.columns, HEADERS.len());
    assert!(!selected.cached && selected.downloaded);
    assert_eq!(typed.latest_operation.as_ref().unwrap().kind, OP_INDEX_LOAD);
    assert_eq!(typed.latest_operation.as_ref().unwrap().status, "succeeded");
    let legacy = runtime.status(None);
    assert_eq!(legacy.health.detail, "1 cached meeting index available.");
    assert_eq!(legacy.data.counts.indexes, 1);
    let legacy_json = serde_json::to_value(&legacy).unwrap();
    assert_eq!(
        legacy_json.as_object().unwrap().len(),
        6,
        "legacy manifest keeps exactly six keys"
    );

    // Remove workbooks dir and control DB: typed status degrades and must not
    // recreate or mutate them; legacy status still returns cached indexes=0.
    fs::remove_dir_all(runtime.workbooks_dir()).unwrap();
    fs::remove_file(runtime.paths().control_db_path.clone()).unwrap();
    let calls_before = fake.total_calls();
    let degraded = runtime.typed_status(Some(now3()));
    assert_eq!(fake.total_calls(), calls_before);
    assert!(!degraded.health.ok);
    assert!(degraded
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("workbooks directory missing")));
    assert!(degraded
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("control database missing")));
    assert!(degraded
        .health
        .detail
        .contains("workbooks directory missing"));
    assert_eq!(degraded.data.counts.get("indexes"), Some(&0));
    assert_eq!(degraded.data.counts.get("operations"), Some(&0));
    assert!(
        !runtime.workbooks_dir().exists(),
        "status must not recreate workbooks"
    );
    assert!(
        !runtime.paths().control_db_path.exists(),
        "status must not recreate control DB"
    );
    let legacy_after = runtime.status(Some(now3()));
    assert!(legacy_after.health.ok);
    assert_eq!(legacy_after.data.counts.indexes, 0);
}

#[test]
fn meetings_listing_refresh_operations_fallback_and_failure_events() {
    let dir = tempdir().unwrap();
    let fake = FakeTransport::new();
    configure_base_listing(&fake);
    let runtime = runtime_with(dir.path(), Arc::clone(&fake));

    // Read-only listing: limit 0 = all, non-zero limit truncates newest-first.
    let limited = runtime.list_meetings(false, 1).unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].name, MEETING_2);
    assert_eq!(runtime.cached_meetings().len(), 2);
    let calls_after_list = fake.list_calls().len();
    let cached = runtime.list_meetings(true, 0).unwrap();
    assert_eq!(cached.len(), 2);
    assert_eq!(cached[0].name, MEETING_2);
    assert_eq!(cached[1].name, MEETING);
    assert_eq!(
        fake.list_calls().len(),
        calls_after_list,
        "cache hit avoids transport"
    );

    // Persisted refresh operation + event.
    let outcome = runtime.refresh_meetings(0, now()).unwrap();
    assert_eq!(outcome.outcome.count, 2);
    assert_eq!(outcome.outcome.limit, 0);
    assert_eq!(outcome.outcome.refreshed_at, now());
    assert!(!outcome.outcome.fallback);
    assert!(outcome.outcome.last_error.is_none());
    assert_operation_succeeded(&runtime, outcome.operation_id, OP_MEETINGS_REFRESH);
    let result: Value = serde_json::from_str(
        runtime
            .operation(outcome.operation_id)
            .unwrap()
            .unwrap()
            .result
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["count"], json!(2));
    assert_eq!(result["meetings"].as_array().unwrap().len(), 2);

    // Remote error falls back to the in-memory meeting cache; operation still
    // succeeds and records the fallback detail.
    fake.set_listing_error(BASE_PATH, "offline archive");
    let refreshed = runtime.refresh_meetings(1, now2()).unwrap();
    assert_eq!(refreshed.outcome.count, 1);
    assert!(refreshed.outcome.fallback);
    assert!(refreshed
        .outcome
        .last_error
        .as_deref()
        .unwrap()
        .contains("offline archive"));
    assert!(runtime.last_error().unwrap().contains("offline archive"));
    assert_operation_succeeded(&runtime, refreshed.operation_id, OP_MEETINGS_REFRESH);

    // Fresh runtime with a failing archive and no cached meetings records a
    // failed operation + sa3.meetings.refresh.failed event.
    let dir2 = tempdir().unwrap();
    let fake2 = FakeTransport::new();
    fake2.set_listing_error(BASE_PATH, "offline archive");
    let runtime2 = runtime_with(dir2.path(), fake2);
    let err = runtime2.refresh_meetings(0, now()).unwrap_err();
    assert!(matches!(err, Sa3OpsError::Meetings(_)));
    let op_id = latest_operation_id(&runtime2);
    let message = assert_operation_failed(&runtime2, op_id, OP_MEETINGS_REFRESH);
    assert!(message.contains("offline archive"));
    let events = runtime2.list_events_after(0, 10).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].source, "sa3");

    // Events cursor pagination returns only id > after.
    let first_event = runtime
        .list_events_after(0, 1)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let later = runtime.list_events_after(first_event.id, 10).unwrap();
    assert!(later.iter().all(|event| event.id > first_event.id));
    assert!(!later.is_empty());
}

#[test]
fn select_load_manual_upload_and_remove_update_selected_cache_and_operations() {
    let dir = tempdir().unwrap();
    let fake = FakeTransport::new();
    configure_base_listing(&fake);
    configure_meeting(&fake, MEETING, workbook_with_first_title("SCAS Security"));
    configure_meeting(&fake, MEETING_2, workbook_with_first_title("Goa Security"));
    let runtime = runtime_with(dir.path(), Arc::clone(&fake));

    // Selection by bare identifier resolves against the archive cache (list
    // without creating an operation first).
    runtime.list_meetings(false, 0).unwrap();
    let selected = runtime.select_meeting("125", now()).unwrap();
    assert_eq!(selected.outcome.meeting.name, MEETING);
    assert_eq!(
        selected.outcome.index_filename,
        "meeting_index_TSGS3_125_Dallas.xlsx"
    );
    assert!(selected.outcome.downloaded);
    assert!(!selected.outcome.cached);
    assert!(!selected.outcome.fallback);
    assert!(!selected.outcome.manual_upload);
    assert_eq!(selected.outcome.row_count, 3);
    assert_eq!(selected.outcome.headers, HEADERS);
    assert_eq!(
        selected.outcome.manifest.source,
        glue_sa3::IndexSource::Remote
    );
    assert!(!selected.outcome.manual_upload);
    assert_eq!(
        selected.outcome.workbook_path,
        runtime
            .workbooks_dir()
            .join("meeting_index_TSGS3_125_Dallas.xlsx")
    );
    assert!(selected.outcome.workbook_path.is_file());
    assert!(runtime
        .workbooks_dir()
        .join("meeting_index_TSGS3_125_Dallas.manifest.json")
        .is_file());
    assert_operation_succeeded(&runtime, selected.operation_id, OP_INDEX_LOAD);
    let state = runtime.selected_state().expect("selected state stored");
    assert_eq!(state.selection.meeting.name, MEETING);
    assert_eq!(state.index.rows.len(), 3);
    assert!(state.downloaded);
    assert_eq!(runtime.selected_meeting().unwrap().meeting.name, MEETING);
    assert_eq!(runtime.selected_index().unwrap().rows.len(), 3);
    let events = runtime
        .events_for_operation(selected.operation_id, 10)
        .unwrap();
    assert_eq!(events[0].kind, OP_INDEX_LOAD);
    assert_eq!(events[0].payload["downloaded"], json!(true));

    // Second load reuses the valid cache when remote mtime is not newer.
    let cached = runtime.load_index(MEETING, now2()).unwrap();
    assert!(cached.outcome.cached);
    assert!(!cached.outcome.downloaded);
    assert!(!cached.outcome.fallback);
    assert_eq!(cached.outcome.row_count, 3);
    assert_operation_succeeded(&runtime, cached.operation_id, OP_INDEX_LOAD);

    // Remote listing failure falls back to the local cache with warning,
    // while the operation still succeeds and updates selected metadata.
    fake.set_listing_error(&docs_path(MEETING), "offline docs");
    let fallback = runtime.load_index(MEETING, now3()).unwrap();
    assert!(fallback.outcome.cached);
    assert!(fallback.outcome.fallback);
    assert!(fallback
        .outcome
        .last_error
        .as_deref()
        .unwrap()
        .contains("offline docs"));
    assert!(!fallback.outcome.warnings.is_empty());
    assert!(runtime.selected_state().unwrap().fallback);
    assert_operation_succeeded(&runtime, fallback.operation_id, OP_INDEX_LOAD);
    configure_meeting(&fake, MEETING, workbook_with_first_title("SCAS Security"));

    // Manual upload for the selected meeting updates the loaded index.
    let uploaded_bytes = workbook_with_first_title("SCAS Security Uploaded");
    let upload = runtime
        .save_manual_upload(MEETING, &uploaded_bytes, Some("manual_upload.xlsx"), now3())
        .unwrap();
    assert!(upload.outcome.manual_upload);
    assert!(!upload.outcome.downloaded);
    assert!(!upload.outcome.cached);
    assert_eq!(upload.outcome.row_count, 3);
    assert_eq!(
        upload.outcome.manifest.source,
        glue_sa3::IndexSource::Manual
    );
    assert_eq!(
        upload.outcome.manifest.original_filename.as_deref(),
        Some("manual_upload.xlsx")
    );
    assert_eq!(upload.outcome.manifest.updated_at, now3());
    assert_operation_succeeded(&runtime, upload.operation_id, OP_INDEX_UPLOAD);
    let uploaded_index = runtime.selected_index().unwrap();
    assert_eq!(uploaded_index.rows[0].title, "SCAS Security Uploaded");
    assert!(runtime.selected_state().unwrap().manual_upload);

    // Manual upload for another meeting succeeds without changing selection.
    let other = runtime
        .save_manual_upload(
            MEETING_2,
            workbook_with_first_title("Goa Manual"),
            Some("goa.xlsx"),
            now3(),
        )
        .unwrap();
    assert_eq!(other.outcome.meeting.name, MEETING_2);
    assert_eq!(
        runtime.selected_meeting().unwrap().meeting.name,
        MEETING,
        "uploading another meeting must not switch the selection"
    );
    assert_session_read_models_do_not_create_operations(&runtime);

    // Invalid upload fails without changing the selected index and records a
    // bounded failure event; the workbooks lock is released.
    let before_ops = runtime.list_operations(100).unwrap().len();
    let err = runtime
        .save_manual_upload(MEETING, b"not an xlsx", Some("bad.xlsx"), now2())
        .unwrap_err();
    assert!(matches!(err, Sa3OpsError::IndexCache(_)));
    assert_eq!(runtime.list_operations(100).unwrap().len(), before_ops + 1);
    let failed_id = latest_operation_id(&runtime);
    assert_operation_failed(&runtime, failed_id, OP_INDEX_UPLOAD);
    assert_eq!(
        runtime.selected_index().unwrap().rows[0].title,
        "SCAS Security Uploaded"
    );
    // Lock was released on failure.
    let recovered = runtime.select_meeting(MEETING, now3()).unwrap();
    assert!(recovered.outcome.cached);
    // Restore uploaded file in cache for the next manual assertions? select
    // reused cache based on remote mtime <= manifest remote_mtime; manual
    // manifest has remote_mtime None so cache freshness is always false and
    // select downloads remote (overwriting upload) only if remote mtime newer;
    // index_cache compares remote_mtime <= updated_at, updated_at now3 and
    // remote 2025-01-01, so fresh is true and manual cache is reused. Title
    // remains uploaded.
    assert_eq!(
        runtime.selected_index().unwrap().rows[0].title,
        "SCAS Security Uploaded"
    );

    // Remove cached index clears matching selection and event is recorded.
    let removed = runtime.remove_cached_index(MEETING).unwrap();
    assert!(removed.outcome.removed);
    assert!(removed.outcome.cleared_selection);
    assert!(runtime.selected_meeting().is_none());
    assert!(runtime.selected_index().is_none());
    assert!(!runtime
        .workbooks_dir()
        .join("meeting_index_TSGS3_125_Dallas.xlsx")
        .exists());
    assert!(!runtime
        .workbooks_dir()
        .join("meeting_index_TSGS3_125_Dallas.manifest.json")
        .exists());
    assert_operation_succeeded(&runtime, removed.operation_id, OP_INDEX_REMOVE);
    let again = runtime.remove_cached_index(MEETING).unwrap();
    assert!(!again.outcome.removed);
    assert!(!again.outcome.cleared_selection);
    // Other meeting cache remains.
    assert!(runtime
        .workbooks_dir()
        .join("meeting_index_TSGS3_126_Goa.xlsx")
        .is_file());
}

fn assert_session_read_models_do_not_create_operations(runtime: &Sa3Runtime) {
    let before = runtime.list_operations(100).unwrap().len();
    let _ = runtime.cached_meetings();
    let _ = runtime.last_error();
    assert_eq!(runtime.list_operations(100).unwrap().len(), before);
}

#[test]
fn locks_return_locked_without_creating_rows_and_release_on_failure() {
    let (_dir, runtime, fake) = selected_runtime();
    let lock =
        ResourceLock::try_acquire(runtime.paths().lock_dir.as_path(), SA3_WORKBOOKS_RESOURCE)
            .unwrap()
            .expect("pre-acquired lock");
    let active = runtime
        .control_store()
        .operation_store()
        .unwrap()
        .create(
            OP_MEETINGS_REFRESH,
            Some(SA3_WORKBOOKS_RESOURCE),
            None,
            None,
        )
        .unwrap();
    let rows_before = runtime.list_operations(100).unwrap().len();
    let events_before = runtime.list_events_after(0, 100).unwrap().len();

    let err = runtime.refresh_meetings(0, now()).unwrap_err();
    match err {
        Sa3OpsError::Locked {
            resource,
            existing_operation,
        } => {
            assert_eq!(resource, SA3_WORKBOOKS_RESOURCE);
            assert_eq!(existing_operation, Some(active.id));
        }
        other => panic!("expected Locked, got {other:?}"),
    }
    assert_eq!(runtime.list_operations(100).unwrap().len(), rows_before);
    assert_eq!(
        runtime.list_events_after(0, 100).unwrap().len(),
        events_before
    );
    drop(lock);

    // Once released, the same operation succeeds.
    let refreshed = runtime.refresh_meetings(0, now()).unwrap();
    assert_operation_succeeded(&runtime, refreshed.operation_id, OP_MEETINGS_REFRESH);

    // Download lock contention returns Locked with no new row.
    let download_lock =
        ResourceLock::try_acquire(runtime.paths().lock_dir.as_path(), SA3_DOWNLOADS_RESOURCE)
            .unwrap()
            .expect("pre-acquired download lock");
    let before = runtime.list_operations(100).unwrap().len();
    let err = runtime
        .download_documents(&DocumentDownloadRequest {
            meeting: Some(MEETING.to_owned()),
            docs: Some(vec![Sa3Tdoc {
                tdoc: "S3-250001".to_owned(),
                ..Sa3Tdoc::default()
            }]),
            ..DocumentDownloadRequest::default()
        })
        .unwrap_err();
    match err {
        Sa3OpsError::Locked {
            resource,
            existing_operation,
        } => {
            assert_eq!(resource, SA3_DOWNLOADS_RESOURCE);
            assert_eq!(existing_operation, None);
        }
        other => panic!("expected Locked, got {other:?}"),
    }
    assert_eq!(runtime.list_operations(100).unwrap().len(), before);
    drop(download_lock);

    // A failed index load records a failure event and releases the workbooks
    // lock so the next workbooks operation succeeds.
    let missing = runtime.load_index("TSGS3_999_Missing", now()).unwrap_err();
    assert!(matches!(missing, Sa3OpsError::IndexCache(_)));
    let failed_id = latest_operation_id(&runtime);
    assert_operation_failed(&runtime, failed_id, OP_INDEX_LOAD);
    let recovered = runtime.select_meeting(MEETING, now2()).unwrap();
    assert!(recovered.outcome.cached);
    let _ = fake;
}

#[test]
fn startup_reconciliation_marks_orphaned_operations_interrupted_with_event() {
    let dir = tempdir().unwrap();
    let fake = FakeTransport::new();
    let runtime = runtime_with(dir.path(), Arc::clone(&fake));
    let store = runtime.control_store().operation_store().unwrap();
    let orphan = store
        .create(
            OP_INDEX_LOAD,
            Some(SA3_WORKBOOKS_RESOURCE),
            Some("{}"),
            None,
        )
        .unwrap();
    // Also create a running operation with a dead PID.
    let dead = store
        .create(
            OP_MEETINGS_REFRESH,
            Some(SA3_WORKBOOKS_RESOURCE),
            None,
            None,
        )
        .unwrap();
    store.start(dead.id, 2_147_000_000).unwrap();

    // A fresh runtime assembly reconciles both orphans on startup.
    let restarted = runtime_with(dir.path(), Arc::clone(&fake));
    let orphan_after = restarted.operation(orphan.id).unwrap().unwrap();
    assert_eq!(orphan_after.status, OperationStatus::Interrupted);
    assert_eq!(orphan_after.error.as_deref(), Some(INTERRUPTED_ERROR));
    let dead_after = restarted.operation(dead.id).unwrap().unwrap();
    assert_eq!(dead_after.status, OperationStatus::Interrupted);
    assert_eq!(dead_after.error.as_deref(), Some(INTERRUPTED_ERROR));

    for id in [orphan.id, dead.id] {
        let events = restarted.events_for_operation(id, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "operation.interrupted");
        assert_eq!(events[0].source, "sa3");
        assert_eq!(events[0].severity, glue_core::events::Severity::Warning);
        assert_eq!(events[0].operation_id, Some(id));
        assert_eq!(events[0].payload["operation_id"], json!(id));
        assert_eq!(events[0].payload["status"], "interrupted");
    }
    // Explicit re-run is a no-op once interrupted.
    assert!(restarted.reconcile_startup().unwrap().is_empty());
    restarted.shutdown();
    restarted.shutdown();
}

#[test]
fn filter_options_and_filter_rows_cover_boolean_simple_fallback_and_typed_errors() {
    let (_dir, runtime, _fake) = selected_runtime();

    let options = runtime.filter_options(None).unwrap();
    assert_eq!(options.agenda, vec!["6.1", "7.2"]);
    assert_eq!(
        options.agenda_desc,
        vec!["Network Slicing", "Security Assurance"]
    );
    assert_eq!(options.source, vec!["BSI", "Nokia, Ericsson"]);
    assert_eq!(options.doc_type, vec!["CR", "TDoc"]);
    assert_eq!(options.release, vec!["Rel-18", "Rel-19"]);
    assert_eq!(options.spec, vec!["33.328", "33.501"]);
    assert_eq!(options.status, vec!["available", "revised"]);
    assert_eq!(options.wi, vec!["WI1", "WI2", "WI3"]);
    assert_eq!(options.title, vec![TITLE_FILTER_HINT]);
    assert_eq!(
        options,
        FilterOptions::from_index(&runtime.selected_index().unwrap())
    );
    // JSON key order remains the legacy order.
    let json_text = serde_json::to_string(&options).unwrap();
    let keys: Vec<&str> = [
        "\"agenda\"",
        "\"agenda_desc\"",
        "\"source\"",
        "\"type\"",
        "\"release\"",
        "\"spec\"",
        "\"status\"",
        "\"wi\"",
        "\"title\"",
    ]
    .to_vec();
    let mut last = 0;
    for key in keys {
        let position = json_text.find(key).unwrap();
        assert!(position >= last, "filter option key order changed at {key}");
        last = position;
    }

    let explicit = runtime.filter_options(Some(MEETING)).unwrap();
    assert_eq!(explicit, options);

    // Boolean path.
    let boolean = runtime
        .filter_rows(None, "title=SCAS & source=BSI")
        .unwrap();
    assert_eq!(boolean.path, FilterPath::Boolean);
    assert_eq!(boolean.indices, vec![0]);
    assert_eq!(
        boolean
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250001"]
    );
    let boolean_or = runtime
        .filter_rows(None, "source=Nokia | title=S3-250001")
        .unwrap();
    assert_eq!(boolean_or.path, FilterPath::Boolean);
    assert_eq!(boolean_or.indices, vec![1, 2]);

    // Simple path (no boolean operators).
    let simple = runtime.filter_rows(None, "source=BSI").unwrap();
    assert_eq!(simple.path, FilterPath::SimpleOr);
    assert_eq!(simple.indices, vec![0, 2]);
    // Simple OR retains only agenda/agenda_desc/source/title, so spec is
    // ignored while title still filters.
    let simple_ignored = runtime.filter_rows(None, "spec=33.501 title=SCAS").unwrap();
    assert_eq!(simple_ignored.path, FilterPath::SimpleOr);
    assert_eq!(simple_ignored.indices, vec![0]);

    // Legacy simple tokenization fallback (unclosed quote) -> AND with empty
    // dictionary = every row, path SimpleAndFallback.
    let fallback = runtime.filter_rows(None, "title=\"unclosed").unwrap();
    assert_eq!(fallback.path, FilterPath::SimpleAndFallback);
    assert_eq!(fallback.indices, vec![0, 1, 2]);
    assert_eq!(fallback.rows.len(), 3);

    // Empty filter is identity.
    let identity = runtime.filter_rows(None, "   ").unwrap();
    assert_eq!(identity.path, FilterPath::Identity);
    assert_eq!(identity.indices, vec![0, 1, 2]);

    // Explicit meeting works without selected state (uses cached index); no
    // operation row is created by read-only filter methods.
    let ops_before = runtime.list_operations(100).unwrap().len();
    let explicit_rows = runtime
        .filter_rows(Some(MEETING), "source=BSI & spec=33.328")
        .unwrap();
    assert_eq!(explicit_rows.path, FilterPath::Boolean);
    assert_eq!(explicit_rows.indices, vec![0, 2]);
    assert_eq!(runtime.list_operations(100).unwrap().len(), ops_before);

    // Typed missing/no-selected errors.
    runtime.clear_selected();
    assert!(matches!(
        runtime.filter_options(None).unwrap_err(),
        Sa3OpsError::NoSelectedMeeting
    ));
    assert!(matches!(
        runtime.filter_rows(None, "").unwrap_err(),
        Sa3OpsError::NoSelectedMeeting
    ));
    assert!(matches!(
        runtime
            .filter_options(Some("TSGS3_999_Missing"))
            .unwrap_err(),
        Sa3OpsError::CachedIndexUnavailable { .. }
    ));
    // Explicit cached meeting still works after clearing selection.
    assert_eq!(runtime.filter_options(Some(MEETING)).unwrap(), options);
}

#[test]
fn table_build_and_save_support_options_golden_markdown_and_bounded_failure() {
    let (_dir, runtime, _fake) = selected_runtime();
    let generated_at = fixed_timestamp();

    // Filtered all-contributions table with explicit title context.
    let request = TableRequest::for_meeting(MEETING)
        .with_filter("source=BSI")
        .with_context(TableContext::Filtered);
    let table = runtime.build_table(&request, generated_at).unwrap();
    assert_eq!(table.title, "Filtered Contributions");
    assert_eq!(table.meeting, MEETING);
    assert_eq!(table.filter_params.as_deref(), Some("source=BSI"));
    assert_eq!(
        table.meeting_https_path,
        "https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );
    assert_eq!(table.total_contributions, 2);
    assert_eq!(
        table
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250001", "S3-250003"]
    );
    let markdown = table.render_markdown();
    assert!(markdown.starts_with(
        "# Filtered Contributions - TSGS3_125_Dallas\n\nGenerated on: 2026-12-22 23:45:09\n"
    ));
    assert!(markdown.contains("Data source: 3GPP FTP Server (ftp.example.test)"));
    assert!(markdown.contains("Filter: source=BSI"));
    assert!(markdown.contains("Total contributions: 2"));
    assert!(markdown.contains(
        "[S3-250001](https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip)"
    ));
    assert_eq!(
        runtime
            .render_table_markdown(&request, generated_at)
            .unwrap(),
        markdown
    );

    // Selection + sort + group options.
    let grouped_request = TableRequest::for_meeting(MEETING)
        .with_selection(TableSelection::Own)
        .with_title("Own BSI")
        .with_sort(vec![SortColumn::desc("TDoc")])
        .with_group_by("Agenda item");
    let grouped = runtime.build_table(&grouped_request, generated_at).unwrap();
    assert_eq!(grouped.title, "Own BSI");
    assert_eq!(grouped.group_by.as_deref(), Some("Agenda item"));
    assert_eq!(grouped.total_contributions, 2);
    assert_eq!(
        grouped
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250003", "S3-250001"]
    );
    assert_eq!(grouped.groups.len(), 1);
    assert_eq!(grouped.groups[0].value, "6.1");
    assert!(grouped.render_markdown().contains("## Agenda item: 6.1"));

    let company = runtime
        .build_table(
            &TableRequest::for_meeting(MEETING)
                .with_selection(TableSelection::Company("Nokia".to_owned())),
            generated_at,
        )
        .unwrap();
    assert_eq!(company.title, "Nokia Contributions");
    assert_eq!(
        company
            .rows
            .iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250002"]
    );
    let others = runtime
        .build_table(
            &TableRequest::for_meeting(MEETING).with_selection(TableSelection::Others),
            generated_at,
        )
        .unwrap();
    assert_eq!(others.total_contributions, 1);

    // Selected fallback when meeting omitted; no matching rows maps to the
    // typed table error.
    let selected_table = runtime
        .build_table(&TableRequest::default(), generated_at)
        .unwrap();
    assert_eq!(selected_table.meeting, MEETING);
    assert_eq!(selected_table.filter_params, None);
    assert!(selected_table.render_markdown().contains("Filter: None"));
    let empty = runtime
        .build_table(
            &TableRequest::for_meeting(MEETING).with_filter("title=no-such-title"),
            generated_at,
        )
        .unwrap_err();
    assert!(matches!(
        empty,
        Sa3OpsError::Table(glue_sa3::table::TableError::NoDocumentData)
    ));

    // Save under an explicit safe nested filename below downloads_dir.
    let save_request = request.clone().with_filename("reports/security.md");
    let saved = runtime
        .save_table(&save_request, generated_at, now())
        .unwrap();
    assert_eq!(
        saved.outcome.path,
        runtime.downloads_dir().join("reports/security.md")
    );
    assert_eq!(saved.outcome.filename, "reports/security.md");
    assert_eq!(saved.outcome.meeting, MEETING);
    assert_eq!(saved.outcome.title, "Filtered Contributions");
    assert_eq!(saved.outcome.total_contributions, 2);
    assert_eq!(saved.outcome.generated_at, generated_at);
    assert_eq!(saved.outcome.saved_at, now());
    assert_eq!(
        fs::read_to_string(&saved.outcome.path).unwrap(),
        runtime
            .render_table_markdown(&request, generated_at)
            .unwrap()
    );
    assert_operation_succeeded(&runtime, saved.operation_id, OP_TABLE_SAVE);
    let saved_event = runtime
        .events_for_operation(saved.operation_id, 10)
        .unwrap()
        .remove(0);
    assert_eq!(saved_event.kind, OP_TABLE_SAVE);
    assert_eq!(saved_event.payload["filename"], "reports/security.md");

    // Default filename is `{meeting}_table_{YYYYMMDD_HHMMSS}.md`.
    let default_saved = runtime
        .save_table(&TableRequest::default(), generated_at, now2())
        .unwrap();
    assert_eq!(
        default_saved.outcome.filename,
        "TSGS3_125_Dallas_table_20261222_234509.md"
    );
    assert!(default_saved.outcome.path.is_file());
    assert_operation_succeeded(&runtime, default_saved.operation_id, OP_TABLE_SAVE);

    // A very long unsafe filename fails inside the operation with a bounded
    // error and still releases the downloads lock.
    let long_bad = format!("../{}", "x".repeat(3000));
    let err = runtime
        .save_table(
            &TableRequest::default().with_filename(long_bad),
            generated_at,
            now3(),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        Sa3OpsError::Table(glue_sa3::table::TableError::InvalidPath(_))
    ));
    let failed_id = latest_operation_id(&runtime);
    let message = assert_operation_failed(&runtime, failed_id, OP_TABLE_SAVE);
    assert!(message.chars().count() <= MAX_OPERATION_ERROR_CHARS);
    assert!(!runtime.downloads_dir().parent().unwrap().join("x").exists());
    // Lock released: another save succeeds.
    let recovered = runtime
        .save_table(&TableRequest::default(), generated_at, now3())
        .unwrap();
    assert_operation_succeeded(&runtime, recovered.operation_id, OP_TABLE_SAVE);

    // No selected meeting and no explicit meeting is a typed error, no row.
    runtime.clear_selected();
    let before = runtime.list_operations(100).unwrap().len();
    assert!(matches!(
        runtime
            .build_table(&TableRequest::default(), generated_at)
            .unwrap_err(),
        Sa3OpsError::NoSelectedMeeting
    ));
    assert_eq!(runtime.list_operations(100).unwrap().len(), before);
}

#[test]
fn downloads_use_fake_transport_summary_extension_precedence_and_all_failed_mapping() {
    let (_dir, runtime, fake) = selected_runtime();
    let docs = docs_path(MEETING);
    fake.set_entries(
        &docs,
        vec![
            entry("S3-250001.pdf", false),
            entry("S3-250001.zip", false),
            entry("S3-250002.doc", false),
            entry("S3-250002.pdf", false),
            entry("S3-250003.docx", false),
        ],
    );
    fake.set_file(&format!("{docs}/S3-250001.pdf"), b"pdf-1".to_vec());
    fake.set_file(&format!("{docs}/S3-250001.zip"), b"zip-1".to_vec());
    fake.set_file(&format!("{docs}/S3-250002.doc"), b"doc-2".to_vec());
    fake.set_file(&format!("{docs}/S3-250002.pdf"), b"pdf-2".to_vec());
    fake.set_file(&format!("{docs}/S3-250003.docx"), b"docx-3".to_vec());

    // Filter-selected docs: source=BSI -> S3-250001 (.pdf preferred over
    // .zip) and S3-250003 (.docx).
    let downloads_before = fake.download_calls().len();
    let request = DocumentDownloadRequest {
        meeting: None,
        docs: None,
        filter: Some("source=BSI".to_owned()),
        force: true,
        skip_unchanged: false,
        max_bytes: Some(1024),
    };
    let downloaded = runtime.download_documents(&request).unwrap();
    let summary = &downloaded.outcome;
    assert_eq!(summary.destination_dir, runtime.downloads_dir());
    assert_eq!(summary.total, 2);
    assert_eq!(summary.downloaded, 2);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.missing, 0);
    assert_eq!(summary.failed, 0);
    assert!(!summary.all_failed);
    assert_eq!(summary.available(), 2);
    let items = summary
        .items
        .iter()
        .map(|item| {
            (
                item.tdoc.as_str(),
                item.extension.as_deref(),
                item.status,
                item.local_path.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        items,
        vec![
            (
                "S3-250001",
                Some(".pdf"),
                glue_sa3::DownloadItemStatus::Downloaded,
                Some(runtime.downloads_dir().join("S3-250001.pdf").as_path())
            ),
            (
                "S3-250003",
                Some(".docx"),
                glue_sa3::DownloadItemStatus::Downloaded,
                Some(runtime.downloads_dir().join("S3-250003.docx").as_path())
            ),
        ]
    );
    assert_eq!(
        fs::read(runtime.downloads_dir().join("S3-250001.pdf")).unwrap(),
        b"pdf-1"
    );
    assert_eq!(
        fs::read(runtime.downloads_dir().join("S3-250003.docx")).unwrap(),
        b"docx-3"
    );
    assert_operation_succeeded(&runtime, downloaded.operation_id, OP_DOWNLOADS);
    let calls = fake
        .download_calls()
        .into_iter()
        .skip(downloads_before)
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].remote_path, format!("{docs}/S3-250001.pdf"));
    assert_eq!(
        calls[0].destination,
        runtime.downloads_dir().join("S3-250001.pdf")
    );
    assert!(calls.iter().all(|call| call.options.force));
    assert!(calls.iter().all(|call| !call.options.skip_unchanged));
    assert!(calls
        .iter()
        .all(|call| call.options.max_bytes == Some(1024)));

    // Explicit docs with extension precedence .doc before .pdf.
    let explicit = runtime
        .download_documents(&DocumentDownloadRequest {
            meeting: Some(MEETING.to_owned()),
            docs: Some(vec![Sa3Tdoc {
                tdoc: "S3-250002".to_owned(),
                ..Sa3Tdoc::default()
            }]),
            ..DocumentDownloadRequest::default()
        })
        .unwrap();
    assert_eq!(explicit.outcome.total, 1);
    assert_eq!(explicit.outcome.downloaded, 1);
    assert_eq!(explicit.outcome.items[0].extension.as_deref(), Some(".doc"));
    assert_eq!(
        fs::read(runtime.downloads_dir().join("S3-250002.doc")).unwrap(),
        b"doc-2"
    );
    assert_operation_succeeded(&runtime, explicit.operation_id, OP_DOWNLOADS);

    // Pre-validation errors create no operation rows.
    let rows_before = runtime.list_operations(100).unwrap().len();
    let empty = runtime
        .download_documents(&DocumentDownloadRequest {
            meeting: Some(MEETING.to_owned()),
            docs: Some(vec![]),
            ..DocumentDownloadRequest::default()
        })
        .unwrap_err();
    assert!(matches!(
        empty,
        Sa3OpsError::Downloads(glue_sa3::DownloadsError::NoDocuments)
    ));
    let invalid = runtime
        .download_documents(&DocumentDownloadRequest {
            meeting: Some(MEETING.to_owned()),
            docs: Some(vec![Sa3Tdoc {
                tdoc: "../escape".to_owned(),
                ..Sa3Tdoc::default()
            }]),
            ..DocumentDownloadRequest::default()
        })
        .unwrap_err();
    assert!(matches!(
        invalid,
        Sa3OpsError::Downloads(glue_sa3::DownloadsError::InvalidTdoc { .. })
    ));
    assert_eq!(runtime.list_operations(100).unwrap().len(), rows_before);

    // Zero successes map to the legacy all_failed error, failed operation and
    // sa3.downloads.failed event.
    let err = runtime
        .download_documents(&DocumentDownloadRequest {
            meeting: Some(MEETING.to_owned()),
            docs: Some(vec![Sa3Tdoc {
                tdoc: "S3-999999".to_owned(),
                ..Sa3Tdoc::default()
            }]),
            ..DocumentDownloadRequest::default()
        })
        .unwrap_err();
    assert!(matches!(err, Sa3OpsError::AllDownloadsFailed));
    assert_eq!(
        err.to_string(),
        "No documents could be downloaded from FTP server"
    );
    let failed_id = latest_operation_id(&runtime);
    let message = assert_operation_failed(&runtime, failed_id, OP_DOWNLOADS);
    assert_eq!(message, "No documents could be downloaded from FTP server");
    // Lock released after failure.
    let recovered = runtime
        .download_documents(&DocumentDownloadRequest {
            meeting: Some(MEETING.to_owned()),
            docs: Some(vec![Sa3Tdoc {
                tdoc: "S3-250001".to_owned(),
                ..Sa3Tdoc::default()
            }]),
            ..DocumentDownloadRequest::default()
        })
        .unwrap();
    assert_eq!(recovered.outcome.downloaded, 1);
    assert_operation_succeeded(&runtime, recovered.operation_id, OP_DOWNLOADS);

    // Missing selection and no explicit meeting is a typed error, no row.
    runtime.clear_selected();
    let before = runtime.list_operations(100).unwrap().len();
    assert!(matches!(
        runtime
            .download_documents(&DocumentDownloadRequest::default())
            .unwrap_err(),
        Sa3OpsError::NoSelectedMeeting
    ));
    assert_eq!(runtime.list_operations(100).unwrap().len(), before);
}

#[test]
fn search_and_fetch_are_deterministic_no_network_and_typed_on_missing() {
    let (_dir, runtime, fake) = selected_runtime();
    let calls_before = fake.total_calls();

    // Exact TDoc match ranks before a Title substring match; default limit 20.
    let exact = runtime
        .search_tdocs(&SearchRequest::new("s3-250001"))
        .unwrap();
    assert_eq!(exact.meeting, MEETING);
    assert_eq!(exact.limit, DEFAULT_SEARCH_LIMIT);
    assert_eq!(exact.total_matches, 2);
    assert!(!exact.truncated);
    assert_eq!(
        exact
            .results
            .iter()
            .map(|result| result.id.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250001", "S3-250003"]
    );
    let first = &exact.results[0];
    assert_eq!(first.id, "S3-250001");
    assert_eq!(first.title, "SCAS Security");
    assert_eq!(first.tdoc, "S3-250001");
    assert_eq!(first.meeting, MEETING);
    assert_eq!(first.source, "BSI");
    assert_eq!(first.spec, "33.328");
    assert_eq!(first.agenda_item, "6.1");
    assert_eq!(first.doc_type, "CR");
    assert_eq!(first.release, "Rel-18");
    assert_eq!(first.current_version, "1");
    assert_eq!(first.related_wis, "WI1");
    assert_eq!(first.tdoc_status, "available");
    assert_eq!(
        first.url,
        "https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip"
    );
    assert!(first.text.contains("TDoc: S3-250001"));
    assert!(first.text.contains("Title: SCAS Security"));
    assert!(first
        .text
        .contains("Agenda item description: Security Assurance"));
    assert!(!first.text.to_lowercase().contains("dummy"));
    assert!(!first.url.contains("example.org"));
    let result_json = serde_json::to_value(first).unwrap();
    assert_eq!(result_json["type"], json!("CR"));
    assert_eq!(result_json["tdoc"], json!("S3-250001"));

    // Case-insensitive title/field search with original row order ties; empty
    // query yields no results.
    let security = runtime
        .search_tdocs(&SearchRequest::new("SECURITY"))
        .unwrap();
    assert_eq!(security.total_matches, 3);
    assert_eq!(
        security
            .results
            .iter()
            .map(|result| result.id.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250001", "S3-250002", "S3-250003"]
    );
    let spec = runtime.search_tdocs(&SearchRequest::new("33.328")).unwrap();
    assert_eq!(
        spec.results
            .iter()
            .map(|result| result.id.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250001", "S3-250003"]
    );
    let empty = runtime.search_tdocs(&SearchRequest::new("   ")).unwrap();
    assert!(empty.results.is_empty());
    assert_eq!(empty.total_matches, 0);
    assert!(!empty.truncated);

    // Limits: default 20, explicit 1 truncates, >100 clamps to 100, 0 returns none.
    assert_eq!(effective_search_limit(None), DEFAULT_SEARCH_LIMIT);
    assert_eq!(effective_search_limit(Some(500)), MAX_SEARCH_LIMIT);
    let limited = runtime
        .search_tdocs(&SearchRequest {
            query: "s3-25000".to_owned(),
            meeting: None,
            limit: Some(1),
        })
        .unwrap();
    assert_eq!(limited.limit, 1);
    assert_eq!(limited.total_matches, 3);
    assert_eq!(limited.results.len(), 1);
    assert!(limited.truncated);
    let clamped = runtime
        .search_tdocs(&SearchRequest {
            query: "s3".to_owned(),
            meeting: Some(MEETING.to_owned()),
            limit: Some(500),
        })
        .unwrap();
    assert_eq!(clamped.limit, MAX_SEARCH_LIMIT);
    let zero = runtime
        .search_tdocs(&SearchRequest {
            query: "s3".to_owned(),
            meeting: None,
            limit: Some(0),
        })
        .unwrap();
    assert!(zero.results.is_empty());
    assert!(zero.truncated);

    // Fetch metadata record, URL and artifact availability.
    let fetched = runtime
        .fetch_tdoc(&FetchRequest::new(" s3-250001 "))
        .unwrap();
    assert_eq!(fetched.id, "S3-250001");
    assert_eq!(fetched.title, "SCAS Security");
    assert_eq!(
        fetched.url,
        "https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip"
    );
    assert_eq!(fetched.meeting, MEETING);
    assert_eq!(fetched.tdoc, "S3-250001");
    assert_eq!(fetched.source, "BSI");
    assert_eq!(fetched.spec, "33.328");
    assert_eq!(fetched.agenda_item, "6.1");
    assert_eq!(fetched.doc_type, "CR");
    assert_eq!(fetched.agenda_description, "Security Assurance");
    assert_eq!(fetched.release, "Rel-18");
    assert_eq!(fetched.current_version, "1");
    assert_eq!(fetched.related_wis, "WI1");
    assert_eq!(fetched.tdoc_status, "available");
    assert!(!fetched.artifact_available);
    assert!(fetched.artifact_filename.is_none());
    assert!(fetched.artifact_path.is_none());
    assert!(fetched.text.contains("Meeting: TSGS3_125_Dallas"));
    let fetched_json = serde_json::to_value(&fetched).unwrap();
    assert_eq!(fetched_json["type"], json!("CR"));
    assert_eq!(fetched_json["artifact_available"], json!(false));

    // Cached downloads directory artifact detection with extension precedence.
    fs::write(runtime.downloads_dir().join("S3-250001.pdf"), b"pdf").unwrap();
    let pdf_only = runtime.fetch_tdoc(&FetchRequest::new("S3-250001")).unwrap();
    assert!(pdf_only.artifact_available);
    assert_eq!(pdf_only.artifact_filename.as_deref(), Some("S3-250001.pdf"));
    assert_eq!(
        pdf_only.artifact_path.as_deref(),
        Some(runtime.downloads_dir().join("S3-250001.pdf").as_path())
    );
    fs::write(runtime.downloads_dir().join("S3-250001.doc"), b"doc").unwrap();
    let both = runtime.fetch_tdoc(&FetchRequest::new("S3-250001")).unwrap();
    assert_eq!(both.artifact_filename.as_deref(), Some("S3-250001.doc"));

    // Explicit meeting uses cached/selected index without changing selection;
    // missing/unknown typed errors; no transport calls were made.
    runtime.clear_selected();
    assert!(matches!(
        runtime
            .search_tdocs(&SearchRequest::new("security"))
            .unwrap_err(),
        Sa3OpsError::NoSelectedMeeting
    ));
    let explicit = runtime
        .search_tdocs(&SearchRequest {
            query: "SCAS".to_owned(),
            meeting: Some(MEETING.to_owned()),
            limit: None,
        })
        .unwrap();
    assert_eq!(explicit.results.len(), 1);
    assert_eq!(
        runtime
            .fetch_tdoc(&FetchRequest {
                id: "S3-250002".to_owned(),
                meeting: Some(MEETING.to_owned()),
            })
            .unwrap()
            .title,
        "Other security title"
    );
    assert!(runtime.selected_meeting().is_none());
    assert!(matches!(
        runtime
            .fetch_tdoc(&FetchRequest::new("S3-999999"))
            .unwrap_err(),
        Sa3OpsError::NoSelectedMeeting
    ));
    assert!(matches!(
        runtime
            .fetch_tdoc(&FetchRequest {
                id: "S3-999999".to_owned(),
                meeting: Some(MEETING.to_owned()),
            })
            .unwrap_err(),
        Sa3OpsError::TdocNotFound { .. }
    ));
    assert!(matches!(
        runtime.fetch_tdoc(&FetchRequest::new("   ")).unwrap_err(),
        Sa3OpsError::InvalidArgument(_)
    ));
    assert!(matches!(
        runtime
            .search_tdocs(&SearchRequest {
                query: "x".to_owned(),
                meeting: Some("TSGS3_999_Missing".to_owned()),
                limit: None,
            })
            .unwrap_err(),
        Sa3OpsError::CachedIndexUnavailable { .. }
    ));
    assert_eq!(
        fake.total_calls(),
        calls_before,
        "search/fetch must never contact the transport"
    );
}

#[test]
fn outcome_and_request_types_serialize_round_trip() {
    let request = TableRequest::for_meeting(MEETING)
        .with_filter("title=SCAS & source=BSI")
        .with_selection(TableSelection::Own)
        .with_context(TableContext::Filtered)
        .with_sort(vec![SortColumn::asc("TDoc")])
        .with_group_by("Spec")
        .with_filename("out.md");
    let value = serde_json::to_value(&request).unwrap();
    let decoded: TableRequest = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, request);

    let search = SearchRequest::new("scas");
    let decoded: SearchRequest =
        serde_json::from_value(serde_json::to_value(&search).unwrap()).unwrap();
    assert_eq!(decoded, search);
    let fetch = FetchRequest::new("S3-250001");
    let decoded: FetchRequest =
        serde_json::from_value(serde_json::to_value(&fetch).unwrap()).unwrap();
    assert_eq!(decoded, fetch);
    let download = DocumentDownloadRequest {
        meeting: Some(MEETING.to_owned()),
        filter: Some("source=BSI".to_owned()),
        force: true,
        max_bytes: Some(123),
        ..DocumentDownloadRequest::default()
    };
    let decoded: DocumentDownloadRequest =
        serde_json::from_value(serde_json::to_value(&download).unwrap()).unwrap();
    assert_eq!(decoded, download);

    // Legacy status serialization remains untouched by typed additions.
    let legacy = Sa3StatusManifest::from_cached_indexes(&[]);
    let legacy_json = serde_json::to_value(&legacy).unwrap();
    assert_eq!(legacy_json.as_object().unwrap().len(), 6);
}
