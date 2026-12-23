use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use glue_3gpp::downloader::{ConvertError, DocConverter};
use glue_3gpp::{
    Catalog, CatalogEntry, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, TitlePageSource, TransportError,
};
use glue_core::db;
use glue_core::events::{EventLog, Severity};
use glue_core::lock::ResourceLock;
use glue_core::ops::{OperationStatus, OperationStore};
use glue_core::CORE_MIGRATIONS;
use glue_specs::{
    parse_fetch_documents, parse_fetch_documents_value, parse_release_filter, DocumentsInput,
    FetchFlagOverrides, FetchHistoryEntry, FetchInputError, FetchOptions, FetchState, FetchStatus,
    SpecIndex, SpecsControlStore, SpecsFetchSettings, SpecsOperations, SpecsOpsError,
    SPECS_CATALOG_RESOURCE,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

#[derive(Clone, Copy, Debug)]
enum ErrorKind {
    Permanent,
    Transient,
    Protocol,
}

fn make_error(kind: ErrorKind, message: String) -> TransportError {
    match kind {
        ErrorKind::Permanent => TransportError::PermanentStatus {
            protocol: "ftp",
            status: Some(550),
            message,
        },
        ErrorKind::Transient => TransportError::TransientStatus {
            protocol: "ftp",
            status: Some(451),
            message,
        },
        ErrorKind::Protocol => TransportError::Protocol(message),
    }
}

enum DirReply {
    Names(Vec<String>),
    Error(ErrorKind, String),
}

struct Gate {
    released: Mutex<bool>,
    ready: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            released: Mutex::new(false),
            ready: Condvar::new(),
        })
    }

    fn release(&self) {
        let mut released = self.released.lock().unwrap();
        *released = true;
        self.ready.notify_all();
    }

    fn wait(&self) {
        let mut released = self.released.lock().unwrap();
        while !*released {
            let (guard, timeout) = self
                .ready
                .wait_timeout(released, Duration::from_secs(10))
                .unwrap();
            released = guard;
            if timeout.timed_out() {
                return;
            }
        }
    }
}

struct GateGuard(Arc<Gate>);

impl GateGuard {
    fn new(gate: Arc<Gate>) -> Self {
        Self(gate)
    }
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct FakeTransport {
    dirs: HashMap<String, DirReply>,
    files: HashMap<String, Vec<u8>>,
    download_errors: HashMap<String, String>,
    list_delays: HashMap<String, Duration>,
    list_gates: HashMap<String, Arc<Gate>>,
    calls: Mutex<Vec<String>>,
    downloads: AtomicUsize,
}

impl FakeTransport {
    fn new() -> Self {
        Self {
            dirs: HashMap::new(),
            files: HashMap::new(),
            download_errors: HashMap::new(),
            list_delays: HashMap::new(),
            list_gates: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            downloads: AtomicUsize::new(0),
        }
    }

    fn dir(mut self, path: &str, names: &[&str]) -> Self {
        self.dirs.insert(
            path.to_owned(),
            DirReply::Names(names.iter().map(|name| (*name).to_owned()).collect()),
        );
        self
    }

    fn dir_error(mut self, path: &str, kind: ErrorKind, message: &str) -> Self {
        self.dirs
            .insert(path.to_owned(), DirReply::Error(kind, message.to_owned()));
        self
    }

    fn file(mut self, remote: &str, bytes: Vec<u8>) -> Self {
        self.files.insert(remote.to_owned(), bytes);
        self
    }

    fn download_error(mut self, remote: &str, message: &str) -> Self {
        self.download_errors
            .insert(remote.to_owned(), message.to_owned());
        self
    }

    fn list_delay(mut self, dir: &str, delay: Duration) -> Self {
        self.list_delays.insert(dir.to_owned(), delay);
        self
    }

    fn list_gate(mut self, dir: &str, gate: Arc<Gate>) -> Self {
        self.list_gates.insert(dir.to_owned(), gate);
        self
    }

    fn into_arc(self) -> Arc<Self> {
        Arc::new(self)
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn downloads(&self) -> usize {
        self.downloads.load(Ordering::SeqCst)
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("list:{remote_dir}"));
        if let Some(gate) = self.list_gates.get(remote_dir) {
            gate.wait();
        }
        if let Some(delay) = self.list_delays.get(remote_dir) {
            std::thread::sleep(*delay);
        }
        match self.dirs.get(remote_dir) {
            Some(DirReply::Names(names)) => Ok(names
                .iter()
                .map(|name| RemoteEntry {
                    name: name.clone(),
                    size: None,
                    modified: None,
                    is_dir: false,
                })
                .collect()),
            Some(DirReply::Error(kind, message)) => Err(make_error(*kind, message.clone())),
            None => Err(TransportError::PermanentStatus {
                protocol: "ftp",
                status: Some(550),
                message: format!("missing directory {remote_dir}"),
            }),
        }
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("metadata:{remote_path}"));
        Ok(RemoteMetadata {
            size: None,
            modified: None,
        })
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        _options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("download:{remote_path}"));
        self.downloads.fetch_add(1, Ordering::SeqCst);
        if let Some(message) = self.download_errors.get(remote_path) {
            return Err(TransportError::Protocol(message.clone()));
        }
        let Some(bytes) = self.files.get(remote_path) else {
            return Err(TransportError::PermanentStatus {
                protocol: "ftp",
                status: Some(550),
                message: format!("missing remote file {remote_path}"),
            });
        };
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(dest, bytes).unwrap();
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: bytes.len() as u64,
            sha256: glue_3gpp::sha256_hex_bytes(bytes),
        })
    }
}

struct FakeConverter {
    calls: Mutex<Vec<String>>,
    timeouts: Mutex<Vec<Duration>>,
    fail: bool,
}

impl FakeConverter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            timeouts: Mutex::new(Vec::new()),
            fail: false,
        })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            timeouts: Mutex::new(Vec::new()),
            fail: true,
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn timeouts(&self) -> Vec<Duration> {
        self.timeouts.lock().unwrap().clone()
    }
}

impl DocConverter for FakeConverter {
    fn convert(&self, doc_path: &Path, timeout: Duration) -> Result<PathBuf, ConvertError> {
        self.calls
            .lock()
            .unwrap()
            .push(doc_path.file_name().unwrap().to_string_lossy().into_owned());
        self.timeouts.lock().unwrap().push(timeout);
        if self.fail {
            return Err(ConvertError::ExitStatus {
                reason: "exit code 1".to_owned(),
                stderr: "fake converter failure".to_owned(),
            });
        }
        let pdf = doc_path.with_extension("pdf");
        fs::write(&pdf, b"%PDF-1.4 fake converter\n").unwrap();
        Ok(pdf)
    }
}

struct FakeTitleSource {
    calls: Mutex<Vec<String>>,
    responses: Mutex<HashMap<String, Result<String, String>>>,
}

impl FakeTitleSource {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            responses: Mutex::new(HashMap::new()),
        })
    }

    fn set_page(&self, series: &str, page: &str) {
        self.responses
            .lock()
            .unwrap()
            .insert(series.to_owned(), Ok(page.to_owned()));
    }

    fn set_error(&self, series: &str, error: impl Into<String>) {
        self.responses
            .lock()
            .unwrap()
            .insert(series.to_owned(), Err(error.into()));
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl TitlePageSource for FakeTitleSource {
    fn fetch_series(&self, series: &str) -> Result<String, String> {
        self.calls.lock().unwrap().push(series.to_owned());
        match self.responses.lock().unwrap().get(series) {
            Some(Ok(page)) => Ok(page.clone()),
            Some(Err(error)) => Err(error.clone()),
            None => Err(format!("unexpected series {series}")),
        }
    }
}

const TITLE_PAGE_SERIES_33: &str = r#"
<table>
  <tr><td>TS <a href="/dynareport/33117.htm">33.117</a></td>
      <td>Refreshed title for 33.117</td></tr>
  <tr><td>TR <a href="/dynareport/33858.htm">33.858</a></td>
      <td>Refreshed title for 33.858</td></tr>
</table>
"#;

fn baseline_catalog() -> Catalog {
    let mut catalog = Catalog {
        generated_at: Some("2025-01-01T00:00:00+00:00".to_owned()),
        source: Some("old-source".to_owned()),
        series: vec!["33".to_owned(), "38".to_owned()],
        specs: BTreeMap::new(),
    };
    catalog.specs.insert(
        "33.500".to_owned(),
        CatalogEntry::new("TS", "33.500", "Kept existing 33 title", "33"),
    );
    catalog.specs.insert(
        "38.133".to_owned(),
        CatalogEntry::new("TS", "38.133", "Kept existing 38 title", "38"),
    );
    catalog
}

fn zip_bytes(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, data) in members {
        writer.start_file(*name, options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn doc_zip(doc_name: &str) -> Vec<u8> {
    zip_bytes(&[(doc_name, b"fake doc body")])
}

fn state_dir(root: &Path) -> PathBuf {
    root.join("state")
}

fn archive_dir(root: &Path) -> PathBuf {
    root.join("static")
}

fn build_service(
    root: &Path,
    transport: Arc<FakeTransport>,
    converter: Option<Arc<dyn DocConverter>>,
    customize: impl FnOnce(&mut SpecsFetchSettings),
) -> SpecsOperations {
    let mut settings = SpecsFetchSettings {
        archive_dir: archive_dir(root),
        catalog_path: root.join("spec_titles.json"),
        transport: Some(transport),
        converter,
        jobs: 2,
        ..SpecsFetchSettings::default()
    };
    customize(&mut settings);
    SpecsOperations::new(state_dir(root), settings).expect("service starts")
}

fn wait_ok(service: &SpecsOperations, operation_id: i64) -> glue_core::Operation {
    let operation = service
        .wait_operation(operation_id, Duration::from_secs(5))
        .expect("wait does not fail")
        .expect("operation completes");
    assert_eq!(
        operation.status,
        OperationStatus::Succeeded,
        "operation failed: {operation:?}"
    );
    operation
}

fn wait_done(service: &SpecsOperations, operation_id: i64) -> glue_core::Operation {
    service
        .wait_operation(operation_id, Duration::from_secs(5))
        .expect("wait does not fail")
        .expect("operation completes")
}

fn parse_timestamp(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("RFC 3339 timestamp")
        .with_timezone(&Utc)
}

fn archive_zip_transport() -> FakeTransport {
    FakeTransport::new()
        .dir("/Specs/PDF", &[])
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &["33117-h10.zip"])
        .file(
            "/Specs/archive/33_series/33.117/33117-h10.zip",
            doc_zip("33117-h10.docx"),
        )
}

#[test]
fn fetch_status_shape_and_input_validation() {
    assert_eq!(
        parse_fetch_documents(DocumentsInput::Text(
            "33.328, 33.116, 33.328 , , ".to_owned()
        ))
        .unwrap(),
        vec!["33.116", "33.328"]
    );
    assert_eq!(
        parse_fetch_documents(DocumentsInput::List(vec![
            " 33.129-1 ".to_owned(),
            "33.117".to_owned(),
            "".to_owned(),
            "33.117".to_owned(),
        ]))
        .unwrap(),
        vec!["33.117", "33.129-1"]
    );
    assert_eq!(
        parse_fetch_documents(DocumentsInput::Text("33.129-1".to_owned())).unwrap(),
        vec!["33.129-1"]
    );

    let empty = parse_fetch_documents(DocumentsInput::List(Vec::new())).unwrap_err();
    assert_eq!(
        empty,
        FetchInputError::Invalid("no document numbers given".to_owned())
    );
    assert_eq!(
        parse_fetch_documents(DocumentsInput::Text(" , ".to_owned())).unwrap_err(),
        FetchInputError::Invalid("no document numbers given".to_owned())
    );
    let invalid = parse_fetch_documents(DocumentsInput::Text("24.04U".to_owned())).unwrap_err();
    assert!(invalid
        .to_string()
        .contains("invalid document number(s): 24.04U"));
    let injection =
        parse_fetch_documents(DocumentsInput::Text("33.328; rm -rf /".to_owned())).unwrap_err();
    assert!(injection
        .to_string()
        .contains("invalid document number(s): 33.328; rm -rf /"));

    assert_eq!(
        parse_fetch_documents_value(&serde_json::json!("33.328, 33.116")).unwrap(),
        vec!["33.116", "33.328"]
    );
    assert_eq!(
        parse_fetch_documents_value(&serde_json::json!(["33.129-1", "33.129-1"])).unwrap(),
        vec!["33.129-1"]
    );
    for bad in [
        serde_json::json!(42),
        serde_json::json!(null),
        serde_json::json!({"documents": "33.117"}),
        serde_json::json!(["33.117", 4]),
    ] {
        assert_eq!(
            parse_fetch_documents_value(&bad).unwrap_err(),
            FetchInputError::WrongType
        );
    }

    let dir = tempdir().unwrap();
    let transport = FakeTransport::new().into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false
    });
    let status = service.fetch_status();
    assert_eq!(status, FetchStatus::idle());
    assert_eq!(status.status, FetchState::Idle);
    let value = serde_json::to_value(&status).unwrap();
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "documents",
            "error",
            "finished",
            "output",
            "started",
            "status"
        ]
    );
    assert_eq!(value["status"], "idle");
    assert_eq!(value["documents"], serde_json::json!([]));
    assert!(value["started"].is_null());
    assert!(value["finished"].is_null());
    assert_eq!(value["output"], "");
    assert!(value["error"].is_null());

    for sample in [
        FetchStatus::running(
            vec!["33.117".to_owned()],
            "2026-12-22T00:00:00.000Z".to_owned(),
        ),
        FetchStatus {
            status: FetchState::Ok,
            documents: vec!["33.117".to_owned()],
            started: Some("2026-12-22T00:00:00.000Z".to_owned()),
            finished: Some("2026-12-22T00:00:01.000Z".to_owned()),
            output: "out".to_owned(),
            error: None,
        },
        FetchStatus {
            status: FetchState::Failed,
            documents: vec!["33.117".to_owned()],
            started: Some("2026-12-22T00:00:00.000Z".to_owned()),
            finished: Some("2026-12-22T00:00:01.000Z".to_owned()),
            output: "err".to_owned(),
            error: Some("boom".to_owned()),
        },
    ] {
        assert_eq!(
            serde_json::to_value(&sample).unwrap()["status"],
            sample.status.as_str()
        );
    }

    let no_transport = build_service(
        dir.path(),
        FakeTransport::new().into_arc(),
        None,
        |settings| settings.transport = None,
    );
    assert!(matches!(
        no_transport.start_fetch_documents(vec!["33.117".to_owned()]),
        Err(SpecsOpsError::NoDownloaderConfigured)
    ));
    assert_eq!(no_transport.fetch_status().status, FetchState::Idle);
    assert!(no_transport.runner().ops().list(10).unwrap().is_empty());
    assert!(no_transport.history(10).unwrap().is_empty());

    assert!(matches!(
        service.start_fetch_documents(Vec::new()),
        Err(SpecsOpsError::InvalidInput(message)) if message == "no document numbers given"
    ));
    assert!(matches!(
        service.start_fetch_documents(vec!["24.04U".to_owned()]),
        Err(SpecsOpsError::InvalidInput(message)) if message.contains("invalid document number(s): 24.04U")
    ));
    assert!(service.runner().ops().list(10).unwrap().is_empty());
}

#[test]
fn fetch_archive_success_persists_status_history_events_and_reindexes() {
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let index = Arc::new(glue_specs::SpecIndex::new(
        archive_dir(dir.path()),
        dir.path().join("spec_titles.json"),
    ));
    let archive = archive_dir(dir.path());
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |settings| {
            settings.index = Some(Arc::clone(&index));
        },
    );

    let operation = service.start_fetch_text("33.117, 33.117").unwrap();
    assert_eq!(operation.kind, "specs.fetch");
    assert_eq!(operation.resource.as_deref(), Some("specs.download"));
    let operation = wait_ok(&service, operation.id);
    assert!(operation
        .result
        .as_deref()
        .unwrap()
        .contains("\"status\":\"ok\""));

    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert_eq!(status.documents, vec!["33.117"]);
    let started = parse_timestamp(status.started.as_deref().unwrap());
    let finished = parse_timestamp(status.finished.as_deref().unwrap());
    assert!(finished >= started);
    assert!(status.error.is_none());
    assert_eq!(status.status.as_str(), "ok");
    assert!(status.output.contains("/Specs/archive/33_series/33.117"));
    assert!(status.output.contains("downloaded"));
    assert!(status
        .output
        .contains("warning: title refresh after fetch skipped: no title source configured"));
    assert!(status.output.chars().count() <= 4000);
    assert!(service.settings().title_source.is_none());

    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);
    assert_eq!(converter.timeouts(), vec![Duration::from_secs(600)]);
    let pdf = archive.join("33117-h10.pdf");
    assert!(pdf.is_file());
    assert_eq!(fs::read(&pdf).unwrap(), b"%PDF-1.4 fake converter\n");
    assert!(!archive.join("33117-h10.zip").exists());
    assert!(!archive.join("33117-h10.docx").exists());

    let history = service.fetch_history(10).unwrap();
    assert_eq!(history.len(), 1);
    let entry = &history[0];
    assert_history_accessors(entry);
    assert_eq!(entry.operation_id(), Some(operation.id));
    assert_eq!(entry.kind(), "fetch");
    assert_eq!(entry.documents(), ["33.117"]);
    assert_eq!(entry.status(), "ok");
    assert_eq!(entry.output(), status.output);
    assert_eq!(entry.started_at(), status.started.as_deref());
    assert_eq!(entry.finished_at(), status.finished.as_deref());
    assert!(entry.error().is_none());
    assert_eq!(entry.id(), entry.id());
    assert!(service.sync_history(10).unwrap().is_empty());

    let events = EventLog::open(service.db_path()).unwrap();
    let for_operation = events.for_operation(operation.id, 100).unwrap();
    let succeeded = for_operation
        .iter()
        .find(|event| event.kind == "specs.fetch.succeeded")
        .expect("specs.fetch.succeeded event recorded");
    assert_eq!(succeeded.source, "specs");
    assert_eq!(succeeded.severity, Severity::Info);
    assert_eq!(succeeded.key.as_deref(), Some("specs.download"));
    assert_eq!(
        succeeded.payload["documents"],
        serde_json::json!(["33.117"])
    );
    assert_eq!(succeeded.payload["status"], "ok");
    assert_eq!(succeeded.payload["error"], serde_json::Value::Null);

    // Archive index rescan after success sees the new PDF.
    assert!(index.snapshot_revision() >= 1);
    let entries = index.entries();
    assert!(entries
        .iter()
        .any(|entry| entry.filename == "33117-h10.pdf" && entry.doc_key == "33.117"));
    assert!(!index.search("33.117", false, None).is_empty());

    let expected_status = service.fetch_status();
    let expected_history = service.fetch_history(10).unwrap();
    drop(service);
    drop(converter);
    drop(index);

    let restarted = build_service(
        dir.path(),
        FakeTransport::new().dir("/Specs/PDF", &[]).into_arc(),
        None,
        |settings| settings.pdf = false,
    );
    assert_eq!(restarted.fetch_status(), expected_status);
    assert_eq!(restarted.fetch_history(10).unwrap(), expected_history);
    let events = EventLog::open(restarted.db_path()).unwrap();
    assert!(events
        .latest(50)
        .unwrap()
        .iter()
        .any(|event| event.kind == "specs.fetch.succeeded"));
    let conn = db::open(restarted.db_path()).unwrap();
    let mut statement = conn
        .prepare("SELECT version FROM schema_migrations ORDER BY version")
        .unwrap();
    let versions: Vec<i64> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(versions, vec![1, 2, 3]);
}

#[test]
fn fetch_running_status_and_single_run_lock_across_services() {
    let dir = tempdir().unwrap();
    let gate = Gate::new();
    let transport = FakeTransport::new()
        .dir("/Specs/archive/33_series", &["33.117", "33.116"])
        .dir("/Specs/archive/33_series/33.117", &[])
        .dir("/Specs/archive/33_series/33.116", &[])
        .list_gate("/Specs/archive/33_series", Arc::clone(&gate))
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
        settings.extract = false;
    });
    let guard = GateGuard::new(Arc::clone(&gate));

    let first = service
        .start_fetch_documents(vec!["33.117".to_owned()])
        .unwrap();
    let running = service.fetch_status();
    assert_eq!(running.status, FetchState::Running);
    assert_eq!(running.documents, vec!["33.117"]);
    assert!(running.started.is_some());
    assert!(running.finished.is_none());
    assert!(running.error.is_none());

    let busy = match service.start_fetch_text("33.116") {
        Err(error) => error,
        Ok(_) => panic!("second fetch must be rejected while the download resource is held"),
    };
    assert!(matches!(busy, SpecsOpsError::Busy { .. }));
    assert_eq!(busy.to_string(), "a fetch is already running");
    assert_eq!(
        busy.existing_operation().map(|operation| operation.id),
        Some(first.id)
    );
    assert_eq!(service.runner().ops().list(10).unwrap().len(), 1);
    assert!(service.history(10).unwrap().is_empty());
    assert_eq!(service.fetch_status().status, FetchState::Running);
    assert_eq!(service.fetch_status().documents, vec!["33.117"]);

    // A second service instance on the same state directory contends on the
    // same cross-process lock and must not create a new operation or status.
    let other = build_service(
        dir.path(),
        FakeTransport::new()
            .dir("/Specs/archive/33_series", &["33.117"])
            .dir("/Specs/archive/33_series/33.117", &[])
            .into_arc(),
        None,
        |settings| settings.pdf = false,
    );
    let cross = other.start_fetch_text("33.116").unwrap_err();
    assert!(matches!(cross, SpecsOpsError::Busy { .. }), "got {cross:?}");
    assert_eq!(other.runner().ops().list(10).unwrap().len(), 1);
    assert_eq!(service.fetch_status().documents, vec!["33.117"]);
    assert_eq!(service.fetch_status().status, FetchState::Running);

    drop(guard);
    let completed = wait_ok(&service, first.id);
    assert_eq!(completed.status, OperationStatus::Succeeded);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.finished.is_some());
    assert_eq!(service.history(10).unwrap().len(), 1);

    // Lock released: a new fetch is accepted and completes.
    let next = service.start_fetch_text("33.116").unwrap();
    wait_ok(&service, next.id);
    assert_eq!(service.fetch_status().status, FetchState::Ok);
    assert_eq!(service.fetch_status().documents, vec!["33.116"]);
    assert_eq!(service.history(10).unwrap().len(), 2);
}

#[test]
fn fetch_direct_pdf_and_pdf_source_fallbacks() {
    // Direct PDF from the newest snapshot wins with no conversion.
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new()
        .dir("/Specs/PDF", &["2026-12"])
        .dir("/Specs/PDF/2026-12", &["Rel-20"])
        .dir("/Specs/PDF/2026-12/Rel-20/33_series", &["33117-k30.pdf"])
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &[])
        .file(
            "/Specs/PDF/2026-12/Rel-20/33_series/33117-k30.pdf",
            b"%PDF-1.4 direct\n".to_vec(),
        )
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.major_versions = vec!["k".to_owned()];
    });
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert_eq!(
        fs::read(archive_dir(dir.path()).join("33117-k30.pdf")).unwrap(),
        b"%PDF-1.4 direct\n"
    );
    assert_eq!(transport.downloads(), 1);
    assert!(transport
        .calls()
        .iter()
        .any(|call| call == "download:/Specs/PDF/2026-12/Rel-20/33_series/33117-k30.pdf"));

    // Root PDF discovery failure falls back to archive conversion as a
    // warning, not a failure.
    let dir = tempdir().unwrap();
    let converter = FakeConverter::new();
    let transport = FakeTransport::new()
        .dir_error("/Specs/PDF", ErrorKind::Protocol, "pdf root unavailable")
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &["33117-h10.zip"])
        .file(
            "/Specs/archive/33_series/33.117/33117-h10.zip",
            doc_zip("33117-h10.docx"),
        )
        .into_arc();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert!(status.output.contains("PDF source unavailable"));
    assert!(status.output.contains("using archive conversion"));
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);

    // Transient per-document PDF source listing error also falls back.
    let dir = tempdir().unwrap();
    let converter = FakeConverter::new();
    let transport = FakeTransport::new()
        .dir("/Specs/PDF", &["2026-12"])
        .dir("/Specs/PDF/2026-12", &["Rel-20"])
        .dir_error(
            "/Specs/PDF/2026-12/Rel-20/33_series",
            ErrorKind::Transient,
            "temporary pdf listing failure",
        )
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &["33117-h10.zip"])
        .file(
            "/Specs/archive/33_series/33.117/33117-h10.zip",
            doc_zip("33117-h10.docx"),
        )
        .into_arc();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status
        .output
        .contains("Failed to list PDF source for 33.117"));
    assert!(status.output.contains("falling back to archives"));
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
}

#[test]
fn fetch_output_exists_skip_force_and_existing_destination() {
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let archive = archive_dir(dir.path());
    fs::create_dir_all(&archive).unwrap();
    fs::write(archive.join("33117-h10.pdf"), b"pre-existing pdf").unwrap();

    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status
        .output
        .contains("Requested artifact for 33117-h10.zip exists"));
    assert!(status.output.contains("Skipping"));
    assert_eq!(transport.downloads(), 0);
    assert!(converter.calls().is_empty());
    assert_eq!(
        fs::read(archive.join("33117-h10.pdf")).unwrap(),
        b"pre-existing pdf"
    );

    // Force bypasses the existing output and re-downloads/reprocesses.
    let options = FetchOptions {
        force: true,
        ..service.settings().fetch_options()
    };
    let op = service
        .start_fetch_with_options(DocumentsInput::Text("33.117".to_owned()), options)
        .unwrap();
    wait_ok(&service, op.id);
    assert_eq!(transport.downloads(), 1);
    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);
    assert_eq!(
        fs::read(archive.join("33117-h10.pdf")).unwrap(),
        b"%PDF-1.4 fake converter\n"
    );

    // An existing destination archive is reused when the final PDF is absent.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let archive = archive_dir(dir.path());
    fs::create_dir_all(&archive).unwrap();
    fs::write(archive.join("33117-h10.zip"), doc_zip("33117-h10.docx")).unwrap();
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.output.contains("Using existing 33117-h10.zip"));
    assert_eq!(transport.downloads(), 0);
    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);
    assert!(archive.join("33117-h10.pdf").is_file());
    assert!(!archive.join("33117-h10.zip").exists());
}

#[test]
fn fetch_failures_absent_documents_and_output_tail() {
    // Requested document absent from the archive series listing is silently
    // ignored.
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new()
        .dir("/Specs/PDF", &[])
        .dir("/Specs/archive/33_series", &["33.116"])
        .dir("/Specs/archive/33_series/33.116", &[])
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
    });
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    assert_eq!(service.fetch_status().status, FetchState::Ok);
    assert!(service.fetch_status().error.is_none());
    assert!(!transport.calls().iter().any(|call| call.contains("33.117")));
    assert_eq!(service.history(10).unwrap()[0].status(), "ok");

    // No matching version for the requested release is logged, not failed.
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new()
        .dir("/Specs/PDF", &[])
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &["33117-h00.zip"])
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.major_versions = vec!["k".to_owned()];
    });
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status
        .output
        .contains("No matching versions found in /Specs/archive/33_series/33.117"));
    assert_eq!(transport.downloads(), 0);

    // Series listing failure.
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new()
        .dir_error(
            "/Specs/archive/33_series",
            ErrorKind::Permanent,
            "series boom",
        )
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
    });
    let op = service.start_fetch_text("33.117").unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Failed);
    let error = status.error.as_deref().unwrap();
    assert!(error.starts_with("finished with 1 error(s): series 33:"));
    assert!(error.contains("series boom"));
    assert!(status.output.contains("Failed to list series 33:"));
    assert!(status.output.contains("series boom"));
    assert!(status.output.contains("Finished with 1 error(s)."));
    assert!(status.output.contains("  - series 33:"));
    let history = service.fetch_history(10).unwrap();
    assert_eq!(history[0].status(), "failed");
    assert_eq!(history[0].error(), status.error.as_deref());
    let events = EventLog::open(service.db_path()).unwrap();
    let failed_event = events
        .for_operation(op.id, 100)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "specs.fetch.failed")
        .expect("failure event");
    assert_eq!(failed_event.severity, Severity::Error);
    assert_eq!(failed_event.payload["status"], "failed");
    assert_eq!(
        failed_event.payload["error"].as_str(),
        status.error.as_deref()
    );

    // Document directory listing failure.
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new()
        .dir("/Specs/PDF", &[])
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir_error(
            "/Specs/archive/33_series/33.117",
            ErrorKind::Permanent,
            "doc boom",
        )
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
    });
    let op = service.start_fetch_text("33.117").unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    let status = service.fetch_status();
    let error = status.error.as_deref().unwrap();
    assert!(error.starts_with("finished with 1 error(s): 33.117: listing failed:"));
    assert!(error.contains("doc boom"));

    // Download failure.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport()
        .download_error(
            "/Specs/archive/33_series/33.117/33117-h10.zip",
            "network down",
        )
        .into_arc();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(FakeConverter::new() as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service.start_fetch_text("33.117").unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Failed);
    let error = status.error.as_deref().unwrap();
    assert!(error.contains("33117-h10.zip: download failed:"));
    assert!(error.contains("network down"));
    assert!(status.output.contains("Failed to download 33117-h10.zip:"));
    assert!(status.output.contains("network down"));
    assert!(!archive_dir(dir.path()).join("33117-h10.pdf").exists());

    // Missing converter fails per archive with the soffice message and keeps
    // the downloaded ZIP.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |_| {});
    let op = service.start_fetch_text("33.117").unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    let status = service.fetch_status();
    assert!(status
        .error
        .as_deref()
        .unwrap()
        .contains("soffice not found"));
    assert!(status
        .output
        .contains("Failed to process 33117-h10.zip: soffice not found"));
    assert!(archive_dir(dir.path()).join("33117-h10.zip").is_file());
    assert!(!archive_dir(dir.path()).join("33117-h10.pdf").exists());

    // Output tail is capped to the last 4000 characters (including Unicode).
    let dir = tempdir().unwrap();
    let long_message = format!("{}\u{00e9}TAIL-MARKER", "x".repeat(5000));
    let transport = FakeTransport::new()
        .dir_error(
            "/Specs/archive/33_series",
            ErrorKind::Protocol,
            &long_message,
        )
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
    });
    let op = service.start_fetch_text("33.117").unwrap();
    wait_done(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.output.chars().count(), 4000);
    assert!(status.output.contains("TAIL-MARKER"));
    let history = service.fetch_history(10).unwrap();
    assert_eq!(history[0].output().chars().count(), 4000);
}

#[test]
fn fetch_multiple_documents_continue_after_failure_and_dedupe() {
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new()
        .dir("/Specs/PDF", &[])
        .dir(
            "/Specs/archive/33_series",
            &["33.117", "33.118", "33.119", "33.120"],
        )
        .dir("/Specs/archive/33_series/33.117", &["33117-h10.zip"])
        .dir("/Specs/archive/33_series/33.118", &["33118-h10.zip"])
        .dir("/Specs/archive/33_series/33.119", &["33119-h10.zip"])
        .dir("/Specs/archive/33_series/33.120", &["33120-h10.zip"])
        .file(
            "/Specs/archive/33_series/33.117/33117-h10.zip",
            doc_zip("33117-h10.docx"),
        )
        .download_error(
            "/Specs/archive/33_series/33.118/33118-h10.zip",
            "broken transfer",
        )
        .file(
            "/Specs/archive/33_series/33.119/33119-h10.zip",
            doc_zip("33119-h10.docx"),
        )
        .file(
            "/Specs/archive/33_series/33.120/33120-h10.zip",
            doc_zip("33120-h10.docx"),
        )
        .into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |settings| settings.jobs = 2,
    );
    let op = service
        .start_fetch_documents(vec![
            "33.117".to_owned(),
            "33.118".to_owned(),
            "33.119".to_owned(),
            "33.120".to_owned(),
        ])
        .unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Failed);
    assert_eq!(
        status.error.as_deref(),
        Some("finished with 1 error(s): 33118-h10.zip: download failed: protocol error: broken transfer")
    );
    let archive = archive_dir(dir.path());
    for base in ["33117-h10", "33119-h10", "33120-h10"] {
        assert!(archive.join(format!("{base}.pdf")).is_file(), "{base}");
        assert!(!archive.join(format!("{base}.zip")).exists(), "{base}");
    }
    assert!(!archive.join("33118-h10.pdf").exists());
    let mut calls = converter.calls();
    calls.sort();
    assert_eq!(
        calls,
        ["33117-h10.docx", "33119-h10.docx", "33120-h10.docx"]
    );
    assert_eq!(
        status.output.matches("Finished with 1 error(s).").count(),
        1
    );
    assert_eq!(status.output.matches("  - 33118-h10.zip:").count(), 1);
    assert_eq!(service.fetch_history(10).unwrap()[0].status(), "failed");
}

#[test]
fn fetch_conversion_failure_keeps_intermediates_and_reports_process_error() {
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::failing();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service.start_fetch_text("33.117").unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Failed);
    let error = status.error.as_deref().unwrap();
    assert!(error.starts_with("finished with 1 error(s):"));
    assert!(error.contains("conversion failed; source document kept"));
    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);
    let archive = archive_dir(dir.path());
    assert!(archive.join("33117-h10.zip").is_file());
    assert!(archive.join("33117-h10.docx").is_file());
    assert!(!archive.join("33117-h10.pdf").exists());
    let history = service.fetch_history(10).unwrap();
    assert_eq!(history[0].status(), "failed");
    assert!(history[0].output().contains("  - "));
}

#[test]
fn fetch_timeout_fails_deterministically() {
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new()
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &["33117-h10.zip"])
        .list_delay("/Specs/archive/33_series", Duration::from_millis(50))
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
        settings.timeout = Duration::from_millis(1);
    });
    let op = service.start_fetch_text("33.117").unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Failed);
    assert_eq!(
        status.error.as_deref(),
        Some("fetch timed out after 0.001s")
    );
    assert!(status.output.contains("fetch timed out after 0.001s"));
    assert!(status.finished.is_some());
    let history = service.fetch_history(10).unwrap();
    assert_eq!(history[0].status(), "failed");
    assert_eq!(history[0].error(), Some("fetch timed out after 0.001s"));
}

#[test]
fn fetch_dry_run_avoids_transport_and_mutations() {
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let options = FetchOptions {
        dry_run: true,
        ..service.settings().fetch_options()
    };
    let op = service
        .start_fetch_with_options(DocumentsInput::Text("33.117".to_owned()), options)
        .unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert_eq!(status.documents, vec!["33.117"]);
    assert!(status.error.is_none());
    assert!(status.output.contains("Dry run"));
    assert!(status.output.contains("33.117"));
    assert!(transport.calls().is_empty());
    assert!(converter.calls().is_empty());
    assert!(!archive_dir(dir.path()).exists());
    let history = service.fetch_history(10).unwrap();
    assert_eq!(history[0].status(), "ok");
    assert!(history[0].output().contains("Dry run"));
}

#[test]
fn startup_reconciliation_marks_dead_running_fetch_failed() {
    let dir = tempdir().unwrap();
    let service = build_service(
        dir.path(),
        FakeTransport::new().into_arc(),
        None,
        |settings| settings.pdf = false,
    );
    let db_path = service.db_path().to_path_buf();
    drop(service);

    let operations = OperationStore::open(&db_path).unwrap();
    let operation = operations
        .create("specs.fetch", Some("specs.download"), Some("{}"), None)
        .unwrap();
    let operation = operations.start(operation.id, i64::from(i32::MAX)).unwrap();
    assert_eq!(operation.status, OperationStatus::Running);

    let store = SpecsControlStore::open(&db_path).unwrap();
    let running = FetchStatus {
        status: FetchState::Running,
        documents: vec!["33.117".to_owned()],
        started: Some("2026-12-22T00:00:00.000Z".to_owned()),
        finished: None,
        output: "download started\n".to_owned(),
        error: None,
    };
    store.upsert_fetch_status(&running).unwrap();
    let old_history = glue_specs::FetchHistoryRecord {
        operation_id: Some(999),
        kind: "fetch".to_owned(),
        documents: vec!["33.116".to_owned()],
        status: "ok".to_owned(),
        started_at: Some("2026-12-21T00:00:00.000Z".to_owned()),
        finished_at: Some("2026-12-21T00:00:01.000Z".to_owned()),
        output: "old ok\n".to_owned(),
        error: None,
    };
    store.insert_history(&old_history).unwrap();

    let restarted = build_service(
        dir.path(),
        FakeTransport::new().into_arc(),
        None,
        |settings| settings.pdf = false,
    );
    let summary = restarted.reconcile_startup().unwrap();
    assert_eq!(summary.interrupted_count(), 1);
    assert_eq!(summary.interrupted_operations[0].id, operation.id);
    assert_eq!(
        summary.interrupted_operations[0].status,
        OperationStatus::Interrupted
    );
    assert!(summary.fetch_interrupted);
    let failed = summary.fetch_status.as_ref().expect("failed status");
    assert_eq!(failed.status, FetchState::Failed);
    assert!(failed.error.as_deref().unwrap().contains("interrupted"));
    assert_eq!(failed.documents, vec!["33.117"]);
    assert_eq!(failed.output, "download started\n");
    assert!(failed.finished.is_some());

    let status = restarted.fetch_status();
    assert_eq!(status.status, FetchState::Failed);
    assert_eq!(status.error, failed.error);
    let history = restarted.history(10).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].kind(), "fetch");
    assert_eq!(history[0].status(), "failed");
    assert_eq!(history[0].operation_id(), Some(operation.id));
    assert_eq!(history[0].error(), failed.error.as_deref());
    assert_eq!(history[1].operation_id(), Some(999));
    assert_eq!(history[1].status(), "ok");

    let persisted_operation = restarted.runner().operation(operation.id).unwrap();
    assert_eq!(
        persisted_operation.map(|operation| operation.status),
        Some(OperationStatus::Interrupted)
    );
    let events = EventLog::open(restarted.db_path()).unwrap();
    assert!(events
        .for_operation(operation.id, 100)
        .unwrap()
        .iter()
        .any(|event| event.kind == "specs.fetch.failed"));

    let again = restarted.reconcile_startup().unwrap();
    assert!(!again.fetch_interrupted);
    assert!(again.interrupted_operations.is_empty());
    assert_eq!(restarted.history(10).unwrap().len(), 2);
}

#[test]
fn existing_control_db_upgrades_non_destructively() {
    let dir = tempdir().unwrap();
    let state = state_dir(dir.path());
    fs::create_dir_all(&state).unwrap();
    let db_path = SpecsControlStore::path_for_state_dir(&state);

    // Simulate a database created by the core TaskRunner/EventLog before the
    // Specs migrations existed.
    let mut conn = db::open(&db_path).unwrap();
    db::run_migrations(&mut conn, CORE_MIGRATIONS).unwrap();
    drop(conn);
    let operations = OperationStore::open(&db_path).unwrap();
    let operation = operations
        .create("specs.fetch", None, Some("{\"legacy\":true}"), None)
        .unwrap();
    let events = EventLog::open(&db_path).unwrap();
    let event = glue_core::NewEvent::new(
        "legacy.event",
        "specs",
        Severity::Info,
        serde_json::json!({"kept": true}),
    );
    let event = events.append(&event).unwrap();

    let store = SpecsControlStore::open(&db_path).unwrap();
    assert_eq!(store.fetch_status().unwrap(), None);
    assert!(store.history(None, 10).unwrap().is_empty());
    let conn = db::open(&db_path).unwrap();
    let mut statement = conn
        .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
        .unwrap();
    let migrations: Vec<(i64, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(migrations.len(), 3);
    assert_eq!(migrations[0], (1, "core_operations_events".to_owned()));
    assert_eq!(migrations[1], (2, "specs_fetch_state_history".to_owned()));
    assert_eq!(migrations[2], (3, "specs_scan_baseline".to_owned()));
    drop(statement);
    drop(conn);

    let preserved = OperationStore::open(&db_path)
        .unwrap()
        .get(operation.id)
        .unwrap()
        .expect("existing operation row preserved");
    assert_eq!(preserved.id, operation.id);
    assert_eq!(preserved.params_json.as_deref(), Some("{\"legacy\":true}"));
    let preserved_event = EventLog::open(&db_path)
        .unwrap()
        .get(event.id)
        .unwrap()
        .expect("existing event row preserved");
    assert_eq!(preserved_event.kind, "legacy.event");

    // Idempotent reopen.
    let reopened = SpecsControlStore::open(&db_path).unwrap();
    assert_eq!(reopened.fetch_status().unwrap(), None);
    let conn = db::open(&db_path).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 3);
}

#[test]
fn sync_auto_detects_empty_noop_validation_and_dry_run() {
    // Auto-detect documents from top-level archive files.
    let dir = tempdir().unwrap();
    let archive = archive_dir(dir.path());
    fs::create_dir_all(&archive).unwrap();
    for name in [
        "33328-h10.pdf",
        "33116-h00 (1).pdf",
        "33129-1-k10.docx",
        "notes.txt",
        ".hidden.pdf",
    ] {
        fs::write(archive.join(name), b"%PDF-1.4 synthetic\n").unwrap();
    }
    let transport = FakeTransport::new()
        .dir("/Specs/PDF", &[])
        .dir(
            "/Specs/archive/33_series",
            &["33.116", "33.129-1", "33.328"],
        )
        .dir("/Specs/archive/33_series/33.116", &[])
        .dir("/Specs/archive/33_series/33.129-1", &[])
        .dir("/Specs/archive/33_series/33.328", &[])
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |_| {});
    let op = service.start_sync(None, false, false).unwrap();
    assert_eq!(op.kind, "specs.sync");
    assert_eq!(op.resource.as_deref(), Some("specs.download"));
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status, FetchStatus::idle());
    let history = service.sync_history(10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].kind(), "sync");
    assert_eq!(history[0].operation_id(), Some(op.id));
    assert_eq!(history[0].documents(), ["33.116", "33.129-1", "33.328"]);
    assert_eq!(history[0].status(), "ok");
    let output = history[0].output();
    let first = output.find("/Specs/archive/33_series/33.116").unwrap();
    let second = output.find("/Specs/archive/33_series/33.129-1").unwrap();
    let third = output.find("/Specs/archive/33_series/33.328").unwrap();
    assert!(first < second && second < third);
    assert_eq!(transport.downloads(), 0);
    let events = EventLog::open(service.db_path()).unwrap();
    let event = events
        .for_operation(op.id, 100)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "specs.sync.succeeded")
        .expect("sync success event");
    assert_eq!(event.payload["kind"], "sync");
    assert_eq!(
        event.payload["documents"],
        serde_json::json!(["33.116", "33.129-1", "33.328"])
    );

    // Empty archive directory is a successful no-op without transport calls.
    let dir = tempdir().unwrap();
    fs::create_dir_all(archive_dir(dir.path())).unwrap();
    let transport = FakeTransport::new().into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |_| {});
    let op = service.start_sync(None, false, false).unwrap();
    wait_ok(&service, op.id);
    assert!(transport.calls().is_empty());
    let history = service.sync_history(10).unwrap();
    assert_eq!(history[0].status(), "ok");
    assert!(history[0].documents().is_empty());
    assert!(history[0]
        .output()
        .contains("No PDF document numbers found in"));

    // Explicit document validation and dry-run.
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new().into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |_| {});
    assert!(matches!(
        service.start_sync(Some(vec!["33.328; rm -rf /".to_owned()]), false, false),
        Err(SpecsOpsError::InvalidInput(message)) if message.contains("invalid document number(s)")
    ));
    assert!(matches!(
        service.start_sync(Some(Vec::new()), false, false),
        Err(SpecsOpsError::InvalidInput(message)) if message == "no document numbers given"
    ));
    assert!(service.runner().ops().list(10).unwrap().is_empty());
    assert!(service.history(10).unwrap().is_empty());

    let op = service
        .start_sync(
            Some(vec![
                "33.328".to_owned(),
                "33.116".to_owned(),
                "33.328".to_owned(),
            ]),
            true,
            false,
        )
        .unwrap();
    wait_ok(&service, op.id);
    assert!(transport.calls().is_empty());
    assert!(!archive_dir(dir.path()).exists());
    let history = service.sync_history(10).unwrap();
    assert_eq!(history[0].documents(), ["33.116", "33.328"]);
    assert!(history[0].output().contains("Dry run"));
}

#[test]
fn sync_runs_shared_pipeline_and_shares_lock_with_fetch() {
    // Sync converts archives through the shared pipeline and emits sync events.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service
        .start_sync(Some(vec!["33.117".to_owned()]), false, false)
        .unwrap();
    wait_ok(&service, op.id);
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);
    let history = service.sync_history(10).unwrap();
    assert_eq!(history[0].documents(), ["33.117"]);
    assert_eq!(history[0].status(), "ok");
    let events = EventLog::open(service.db_path()).unwrap();
    assert!(events
        .for_operation(op.id, 100)
        .unwrap()
        .iter()
        .any(|event| event.kind == "specs.sync.succeeded"));

    // Sync while a fetch is running is busy; the fetch status is untouched.
    let dir = tempdir().unwrap();
    let gate = Gate::new();
    let transport = FakeTransport::new()
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &[])
        .list_gate("/Specs/archive/33_series", Arc::clone(&gate))
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
    });
    let guard = GateGuard::new(Arc::clone(&gate));
    let fetch = service.start_fetch_text("33.117").unwrap();
    let busy = service
        .start_sync(Some(vec!["33.117".to_owned()]), false, false)
        .unwrap_err();
    assert!(matches!(busy, SpecsOpsError::Busy { .. }));
    assert!(service.sync_history(10).unwrap().is_empty());
    assert_eq!(service.runner().ops().list(10).unwrap().len(), 1);
    assert_eq!(service.fetch_status().status, FetchState::Running);
    drop(guard);
    wait_ok(&service, fetch.id);

    // Fetch while a sync is running is also busy and leaves fetch status idle.
    let dir = tempdir().unwrap();
    let gate = Gate::new();
    let transport = FakeTransport::new()
        .dir("/Specs/archive/33_series", &["33.117"])
        .dir("/Specs/archive/33_series/33.117", &[])
        .list_gate("/Specs/archive/33_series", Arc::clone(&gate))
        .into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |settings| {
        settings.pdf = false;
    });
    let guard = GateGuard::new(Arc::clone(&gate));
    let sync = service
        .start_sync(Some(vec!["33.117".to_owned()]), false, false)
        .unwrap();
    let busy = service.start_fetch_text("33.117").unwrap_err();
    assert!(matches!(busy, SpecsOpsError::Busy { .. }));
    assert_eq!(service.fetch_status(), FetchStatus::idle());
    assert_eq!(service.runner().ops().list(10).unwrap().len(), 1);
    drop(guard);
    wait_ok(&service, sync.id);
    assert_eq!(service.sync_history(10).unwrap()[0].status(), "ok");
}

// Ensure all history accessors are exercised through a small helper so the
// public schema is covered even if tests change order.
fn assert_history_accessors(entry: &FetchHistoryEntry) {
    let _ = entry.id();
    let _ = entry.operation_id();
    let _ = entry.kind();
    let _ = entry.documents();
    let _ = entry.status();
    let _ = entry.started_at();
    let _ = entry.finished_at();
    let _ = entry.output();
    let _ = entry.error();
}

#[test]
fn flag_overrides_apply_partial_none_and_parse_releases() {
    let base = FetchOptions {
        latest_only: false,
        extract: true,
        pdf: false,
        purge: true,
        prefer_pdf: false,
        force: false,
        dry_run: false,
    };
    let none = FetchFlagOverrides::default();
    assert!(!none.has_any());
    assert_eq!(none.apply(base), base);

    let partial = FetchFlagOverrides {
        purge: Some(false),
        prefer_pdf: Some(true),
        ..FetchFlagOverrides::default()
    };
    assert!(partial.has_any());
    let applied = partial.apply(base);
    assert_eq!(
        applied,
        FetchOptions {
            latest_only: false,
            extract: true,
            pdf: false,
            purge: false,
            prefer_pdf: true,
            force: false,
            dry_run: false,
        }
    );

    let all = FetchFlagOverrides {
        purge: Some(true),
        prefer_pdf: Some(false),
        force: Some(true),
        dry_run: Some(true),
    };
    assert_eq!(
        all.apply(FetchOptions::default()),
        FetchOptions {
            purge: true,
            prefer_pdf: false,
            force: true,
            dry_run: true,
            ..FetchOptions::default()
        }
    );

    // Serde round trip and defaulting of missing fields.
    let parsed: FetchFlagOverrides =
        serde_json::from_str(r#"{"purge":false,"prefer_pdf":true}"#).unwrap();
    assert_eq!(
        parsed,
        FetchFlagOverrides {
            purge: Some(false),
            prefer_pdf: Some(true),
            force: None,
            dry_run: None,
        }
    );
    assert_eq!(
        serde_json::from_str::<FetchFlagOverrides>("{}").unwrap(),
        FetchFlagOverrides::default()
    );
    assert_eq!(
        serde_json::to_string(&partial).unwrap(),
        r#"{"purge":false,"prefer_pdf":true,"force":null,"dry_run":null}"#
    );

    assert_eq!(
        parse_release_filter(" H, k,h , ").unwrap(),
        vec!["h".to_owned(), "k".to_owned()]
    );
    assert_eq!(parse_release_filter("").unwrap(), Vec::<String>::new());
    assert!(parse_release_filter("h,rel17").is_err());
}

#[test]
fn sync_dry_run_with_flags_avoids_transport_and_mutations() {
    let dir = tempdir().unwrap();
    let archive = archive_dir(dir.path());
    fs::create_dir_all(&archive).unwrap();
    fs::write(archive.join("33328-h10.pdf"), b"existing pdf\n").unwrap();
    let before: Vec<_> = fs::read_dir(&archive)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let transport = FakeTransport::new().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service
        .start_sync_with_flags(
            None,
            FetchFlagOverrides {
                purge: Some(false),
                prefer_pdf: Some(true),
                force: Some(true),
                dry_run: Some(true),
            },
        )
        .unwrap();
    assert_eq!(op.kind, "specs.sync");
    wait_ok(&service, op.id);
    let params: serde_json::Value =
        serde_json::from_str(op.params_json.as_deref().expect("params")).unwrap();
    assert_eq!(params["documents"], serde_json::json!(["33.328"]));
    assert_eq!(params["purge"], false);
    assert_eq!(params["prefer_pdf"], true);
    assert_eq!(params["force"], true);
    assert_eq!(params["dry_run"], true);
    assert!(transport.calls().is_empty());
    assert!(converter.calls().is_empty());
    let after: Vec<_> = fs::read_dir(&archive)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(after, before);
    assert_eq!(
        fs::read(archive.join("33328-h10.pdf")).unwrap(),
        b"existing pdf\n"
    );
    let history = service.sync_history(10).unwrap();
    assert_eq!(history[0].status(), "ok");
    assert!(history[0].output().contains("Dry run"));

    // The same dry-run override path works for fetch_with_flags.
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new().into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |_| {});
    let op = service
        .start_fetch_with_flags(
            DocumentsInput::Text("33.117".to_owned()),
            FetchFlagOverrides {
                dry_run: Some(true),
                ..FetchFlagOverrides::default()
            },
        )
        .unwrap();
    wait_ok(&service, op.id);
    assert!(transport.calls().is_empty());
    assert!(!archive_dir(dir.path()).exists());
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.output.contains("Dry run"));
}

#[test]
fn flag_overrides_purge_prefer_pdf_and_force_change_pipeline_behavior() {
    // purge=false keeps the source ZIP after successful conversion.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service
        .start_fetch_with_flags(
            DocumentsInput::Text("33.117".to_owned()),
            FetchFlagOverrides {
                purge: Some(false),
                ..FetchFlagOverrides::default()
            },
        )
        .unwrap();
    wait_ok(&service, op.id);
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert!(archive_dir(dir.path()).join("33117-h10.zip").is_file());
    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);

    // purge=true removes the source ZIP after success.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let op = service
        .start_fetch_with_flags(
            DocumentsInput::Text("33.117".to_owned()),
            FetchFlagOverrides {
                purge: Some(true),
                ..FetchFlagOverrides::default()
            },
        )
        .unwrap();
    wait_ok(&service, op.id);
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert!(!archive_dir(dir.path()).join("33117-h10.zip").exists());

    // prefer_pdf=true selects the direct PDF even though the archive is newer.
    for prefer_pdf in [true, false] {
        let dir = tempdir().unwrap();
        let transport = FakeTransport::new()
            .dir("/Specs/PDF", &["2026-12"])
            .dir("/Specs/PDF/2026-12", &["Rel-20"])
            .dir("/Specs/PDF/2026-12/Rel-20/33_series", &["33117-j00.pdf"])
            .dir("/Specs/archive/33_series", &["33.117"])
            .dir("/Specs/archive/33_series/33.117", &["33117-k10.zip"])
            .file(
                "/Specs/PDF/2026-12/Rel-20/33_series/33117-j00.pdf",
                b"%PDF-1.4 direct j\n".to_vec(),
            )
            .file(
                "/Specs/archive/33_series/33.117/33117-k10.zip",
                doc_zip("33117-k10.docx"),
            )
            .into_arc();
        let converter = FakeConverter::new();
        let service = build_service(
            dir.path(),
            Arc::clone(&transport),
            Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
            |_| {},
        );
        let op = service
            .start_fetch_with_flags(
                DocumentsInput::Text("33.117".to_owned()),
                FetchFlagOverrides {
                    prefer_pdf: Some(prefer_pdf),
                    ..FetchFlagOverrides::default()
                },
            )
            .unwrap();
        wait_ok(&service, op.id);
        let archive = archive_dir(dir.path());
        if prefer_pdf {
            assert_eq!(
                fs::read(archive.join("33117-j00.pdf")).unwrap(),
                b"%PDF-1.4 direct j\n"
            );
            assert!(!archive.join("33117-k10.pdf").exists());
            assert!(transport
                .calls()
                .iter()
                .any(|call| call == "download:/Specs/PDF/2026-12/Rel-20/33_series/33117-j00.pdf"));
        } else {
            assert_eq!(
                fs::read(archive.join("33117-k10.pdf")).unwrap(),
                b"%PDF-1.4 fake converter\n"
            );
            assert!(!archive.join("33117-j00.pdf").exists());
            assert_eq!(converter.calls(), vec!["33117-k10.docx"]);
        }
    }

    // force=true bypasses an existing output and re-downloads/reprocesses.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |_| {},
    );
    let archive = archive_dir(dir.path());
    fs::create_dir_all(&archive).unwrap();
    fs::write(archive.join("33117-h10.pdf"), b"pre-existing pdf").unwrap();
    let op = service
        .start_fetch_with_flags(
            DocumentsInput::Text("33.117".to_owned()),
            FetchFlagOverrides {
                force: Some(true),
                ..FetchFlagOverrides::default()
            },
        )
        .unwrap();
    wait_ok(&service, op.id);
    assert_eq!(transport.downloads(), 1);
    assert_eq!(converter.calls(), vec!["33117-h10.docx"]);
    assert_eq!(
        fs::read(archive.join("33117-h10.pdf")).unwrap(),
        b"%PDF-1.4 fake converter\n"
    );
}

#[test]
fn operation_list_read_and_wait_helpers() {
    let dir = tempdir().unwrap();
    let transport = FakeTransport::new().into_arc();
    let service = build_service(dir.path(), Arc::clone(&transport), None, |_| {});
    let op = service
        .start_fetch_with_flags(
            DocumentsInput::Text("33.117".to_owned()),
            FetchFlagOverrides {
                dry_run: Some(true),
                ..FetchFlagOverrides::default()
            },
        )
        .unwrap();
    let waited = service
        .wait(op.id, Duration::from_secs(5))
        .unwrap()
        .expect("operation finishes");
    assert_eq!(waited.status, OperationStatus::Succeeded);
    assert_eq!(
        service.operation(op.id).unwrap().unwrap().status,
        OperationStatus::Succeeded
    );
    assert!(service.operation(999_999).unwrap().is_none());
    let listed = service.list_operations(10).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, op.id);
}

#[test]
fn fetch_title_refresh_failures_are_nonfatal_bounded_warnings_with_archive_indexed() {
    // A source error/exit-code failure warns once without failing the fetch.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let title_source = FakeTitleSource::new();
    let long_error = format!("network down {}\nsecond line", "x".repeat(2000));
    title_source.set_error("33", long_error);
    let catalog_path = dir.path().join("spec_titles.json");
    baseline_catalog().write_to(&catalog_path).unwrap();
    let index = Arc::new(SpecIndex::new(archive_dir(dir.path()), &catalog_path));
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |settings| {
            settings.index = Some(Arc::clone(&index));
            settings.title_source = Some(Arc::clone(&title_source) as Arc<dyn TitlePageSource>);
        },
    );
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert_eq!(service.fetch_history(10).unwrap()[0].status(), "ok");
    assert_eq!(title_source.calls(), vec!["33"]);
    let warning = status
        .output
        .lines()
        .find(|line| line.contains("warning: title refresh after fetch"))
        .expect("title refresh warning recorded");
    assert!(warning.contains("network down"), "{warning}");
    assert!(warning.contains("exit code 1"), "{warning}");
    assert!(
        warning.chars().count() <= 503,
        "warning not bounded: {warning}"
    );
    assert!(!warning.contains('\n'));
    assert!(status.output.chars().count() <= 4000);
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert!(index
        .entries()
        .iter()
        .any(|entry| entry.filename == "33117-h10.pdf" && entry.doc_key == "33.117"));
    let kept = Catalog::load_tolerant(&catalog_path).catalog;
    assert_eq!(kept.title_for("38.133"), Some("Kept existing 38 title"));

    // A series page with no titles also warns without failing the fetch and
    // leaves a missing catalog unwritten.
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let title_source = FakeTitleSource::new();
    title_source.set_page("33", "<html><body>no rows</body></html>");
    let catalog_path = dir.path().join("spec_titles.json");
    let index = Arc::new(SpecIndex::new(archive_dir(dir.path()), &catalog_path));
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |settings| {
            settings.index = Some(Arc::clone(&index));
            settings.title_source = Some(Arc::clone(&title_source) as Arc<dyn TitlePageSource>);
        },
    );
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert_eq!(title_source.calls(), vec!["33"]);
    assert!(status
        .output
        .contains("warning: title refresh after fetch completed with exit code 1"));
    assert!(status.output.contains("no titles found for series 33"));
    assert!(!catalog_path.exists());
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert!(index
        .entries()
        .iter()
        .any(|entry| entry.filename == "33117-h10.pdf"));
}

#[test]
fn fetch_title_refresh_does_not_overwrite_malformed_catalog() {
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let catalog_path = dir.path().join("spec_titles.json");
    fs::write(&catalog_path, b"{ malformed catalog").unwrap();
    let before = fs::read(&catalog_path).unwrap();
    let title_source = FakeTitleSource::new();
    title_source.set_page("33", TITLE_PAGE_SERIES_33);
    let index = Arc::new(SpecIndex::new(archive_dir(dir.path()), &catalog_path));
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |settings| {
            settings.index = Some(Arc::clone(&index));
            settings.title_source = Some(Arc::clone(&title_source) as Arc<dyn TitlePageSource>);
        },
    );
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert_eq!(service.fetch_history(10).unwrap()[0].status(), "ok");
    assert!(status
        .output
        .contains("warning: title refresh after fetch failed"));
    assert!(status.output.contains("failed to load title catalog"));
    assert_eq!(fs::read(&catalog_path).unwrap(), before);
    assert!(title_source.calls().is_empty());
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert!(index
        .entries()
        .iter()
        .any(|entry| entry.filename == "33117-h10.pdf"));
}

#[test]
fn fetch_title_refresh_trigger_scope_excludes_dry_run_failure_and_sync() {
    // Dry-run fetch never calls the title source.
    let dir = tempdir().unwrap();
    let title_source = FakeTitleSource::new();
    title_source.set_page("33", TITLE_PAGE_SERIES_33);
    let service = build_service(
        dir.path(),
        FakeTransport::new().into_arc(),
        None,
        |settings| {
            settings.title_source = Some(Arc::clone(&title_source) as Arc<dyn TitlePageSource>);
        },
    );
    let options = FetchOptions {
        dry_run: true,
        ..service.settings().fetch_options()
    };
    let op = service
        .start_fetch_with_options(DocumentsInput::Text("33.117".to_owned()), options)
        .unwrap();
    wait_ok(&service, op.id);
    assert_eq!(service.fetch_status().status, FetchState::Ok);
    assert!(title_source.calls().is_empty());

    // Failed fetch never calls the title source.
    let dir = tempdir().unwrap();
    let title_source = FakeTitleSource::new();
    title_source.set_page("33", TITLE_PAGE_SERIES_33);
    let transport = FakeTransport::new()
        .dir_error(
            "/Specs/archive/33_series",
            ErrorKind::Permanent,
            "series boom",
        )
        .into_arc();
    let service = build_service(dir.path(), transport, None, |settings| {
        settings.pdf = false;
        settings.title_source = Some(Arc::clone(&title_source) as Arc<dyn TitlePageSource>);
    });
    let op = service.start_fetch_text("33.117").unwrap();
    let op = wait_done(&service, op.id);
    assert_eq!(op.status, OperationStatus::Failed);
    assert_eq!(service.fetch_status().status, FetchState::Failed);
    assert!(title_source.calls().is_empty());

    // Successful sync never calls the title source.
    let dir = tempdir().unwrap();
    let title_source = FakeTitleSource::new();
    title_source.set_page("33", TITLE_PAGE_SERIES_33);
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |settings| {
            settings.title_source = Some(Arc::clone(&title_source) as Arc<dyn TitlePageSource>);
        },
    );
    let op = service
        .start_sync(Some(vec!["33.117".to_owned()]), false, false)
        .unwrap();
    wait_ok(&service, op.id);
    assert_eq!(service.sync_history(10).unwrap()[0].status(), "ok");
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert!(title_source.calls().is_empty());
}

#[test]
fn fetch_title_refresh_busy_catalog_lock_warns_without_failing_fetch() {
    let dir = tempdir().unwrap();
    let transport = archive_zip_transport().into_arc();
    let converter = FakeConverter::new();
    let title_source = FakeTitleSource::new();
    title_source.set_page("33", TITLE_PAGE_SERIES_33);
    let catalog_path = dir.path().join("spec_titles.json");
    baseline_catalog().write_to(&catalog_path).unwrap();
    let before = fs::read_to_string(&catalog_path).unwrap();
    let index = Arc::new(SpecIndex::new(archive_dir(dir.path()), &catalog_path));
    let service = build_service(
        dir.path(),
        Arc::clone(&transport),
        Some(Arc::clone(&converter) as Arc<dyn DocConverter>),
        |settings| {
            settings.index = Some(Arc::clone(&index));
            settings.title_source = Some(Arc::clone(&title_source) as Arc<dyn TitlePageSource>);
        },
    );
    let lock_dir = state_dir(dir.path()).join("locks");
    fs::create_dir_all(&lock_dir).unwrap();
    let lock = ResourceLock::try_acquire(&lock_dir, SPECS_CATALOG_RESOURCE)
        .unwrap()
        .expect("catalog lock acquired");
    let op = service.start_fetch_text("33.117").unwrap();
    wait_ok(&service, op.id);
    let status = service.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert_eq!(service.fetch_history(10).unwrap()[0].status(), "ok");
    assert!(status
        .output
        .contains("warning: title refresh after fetch failed"));
    assert!(status
        .output
        .contains("a catalog update is already running"));
    assert!(title_source.calls().is_empty());
    assert_eq!(fs::read_to_string(&catalog_path).unwrap(), before);
    assert!(archive_dir(dir.path()).join("33117-h10.pdf").is_file());
    assert!(index
        .entries()
        .iter()
        .any(|entry| entry.filename == "33117-h10.pdf"));
    drop(lock);
}
