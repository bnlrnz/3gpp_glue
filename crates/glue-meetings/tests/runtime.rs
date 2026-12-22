//! Offline tests for the Mirko session runtime/service facade (S6-27).
//!
//! Every test uses temporary folders, a synthetic local source tree and
//! injected clocks/transports; no network, real meeting data, real mail or
//! external commands are used.

mod support;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_core::events::Severity;
use glue_core::lock::ResourceLock;
use glue_core::ops::OperationStatus;
use glue_core::INTERRUPTED_ERROR;
use glue_meetings::config::MailSettings;
use glue_meetings::export::{ExportOptions, FinalizeOptions};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::ingest::agenda::{EXCEL_KIND, INGEST_KIND};
use glue_meetings::manifest::SyncHealth;
use glue_meetings::runtime::{
    MeetingOpsError, MeetingRuntime, SessionRuntime, CONTROL_DB_FILENAME,
    MAX_OPERATION_ERROR_CHARS, OP_AGENDA_INGEST, OP_AGENDA_UPLOAD, OP_EXCEL_INGEST,
    OP_EXCEL_UPLOAD, OP_EXPORT_MARKDOWN, OP_FETCH_ARTIFACT, OP_FETCH_NEIGHBOURS, OP_FETCH_TDOC,
    OP_FINALIZE, OP_MAIL_INGEST, OP_MATERIALIZE_MIRROR, OP_SYNC, SESSION_CAPABILITIES,
    SESSION_RESOURCE, SESSION_ROLE, SESSION_STATUS_NAME, SESSION_VERSION,
};
use glue_meetings::sync::{FetchOptions, FetchStatus, SyncError};
use glue_meetings::transport::{
    DownloadOptions, DownloadOutcome, LocalMeetingTransport, MeetingListingEntry, MeetingTransport,
    MeetingTransportError, RemoteMetadata,
};
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

const AGENDA_FILENAME: &str = "AgendaWithTdocAllocation_2026-10-16_14h37.htm";
const EXCEL_FILENAME: &str = "S3-26_meeting_allocation.xlsx";
const DRAFT_S3_269001: &str = "Inbox/Drafts/draft_S3-269001-r1.docx";
const DRAFT_S3_269002: &str = "Inbox/Drafts/draft_S3-269002-r1.docx";
const MEETING_ID: &str = "SA3#900";
const NOW_TEXT: &str = "2026-10-16T12:00:00.000000Z";
const NEXT_DUE_TEXT: &str = "2026-10-16T12:00:45.000Z";

fn assert_send_sync<T: Send + Sync>() {}

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-16T12:00:00Z")
        .expect("valid test timestamp")
        .with_timezone(&Utc)
}

fn config_value() -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": MEETING_ID,
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "remote",
            "protocol": "ftp",
            "host": "ftp.example.invalid",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        },
        "poll": {
            "auto_sync": true,
            "meeting_interval_s": 45,
            "idle_interval_s": 600,
            "mail_interval_s": 120,
            "backoff_max_s": 900,
            "jitter": 0.2
        },
        "sync": {"lazy_drafts": true}
    })
}

fn set_mtime(path: &Path, moment: DateTime<Utc>) {
    let seconds = u64::try_from(moment.timestamp()).expect("positive timestamp");
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open file to set mtime");
    file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .expect("set file mtime");
}

fn write_file(path: &Path, bytes: &[u8], moment: DateTime<Utc>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, bytes).expect("write file");
    set_mtime(path, moment);
}

/// Create a synthetic source archive with root agenda/Excel and lazy drafts.
fn write_source_tree(source_root: &Path) {
    let fixture_time = DateTime::parse_from_rfc3339("2026-10-16T10:00:05Z")
        .expect("fixture timestamp")
        .with_timezone(&Utc);
    fs::create_dir_all(source_root.join("Inbox/Drafts")).expect("create drafts dir");
    write_file(
        &source_root.join(AGENDA_FILENAME),
        &support::read_fixture_bytes("agenda/agenda_synthetic.htm"),
        fixture_time,
    );
    write_file(
        &source_root.join(EXCEL_FILENAME),
        &support::read_fixture_bytes("agenda/allocation_synthetic.xlsx"),
        fixture_time,
    );
    write_file(
        &source_root.join("Inbox/Drafts/draft_S3-269001-r1.docx"),
        b"synthetic draft one",
        fixture_time,
    );
    write_file(
        &source_root.join("Inbox/Drafts/draft_S3-269002-r1.docx"),
        b"synthetic draft two",
        fixture_time,
    );
}

fn synthetic_message(message_id: &str, subject: &str, body: &str) -> String {
    format!(
        "From alice@test.invalid Mon Oct 12 09:00:00 2026\n\
         From: Alice Example <alice@test.invalid>\n\
         To: SA3 Delegates <delegates@example.invalid>\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
         Message-ID: <{message_id}>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         {body}\n"
    )
}

fn write_mbox(path: &Path) {
    let mut content = synthetic_message(
        "synthetic-1@example.invalid",
        "[SA3#900][S3-269001] Draft CR on synthetic API",
        "Synthetic body mentioning S3-269002.",
    );
    content.push('\n');
    content.push_str(&synthetic_message(
        "synthetic-2@example.invalid",
        "Unrelated synthetic message",
        "No meeting tag here.",
    ));
    fs::write(path, content).expect("write synthetic mbox");
}

fn append_mbox(path: &Path) {
    let message = synthetic_message(
        "synthetic-3@example.invalid",
        "[SA3#900] Follow-up on synthetic API",
        "Another synthetic message for the same meeting.",
    );
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open mbox for append");
    file.write_all(b"\n").expect("write mbox separator");
    file.write_all(message.as_bytes())
        .expect("append mbox message");
    file.flush().expect("flush mbox");
}

struct SwitchTransport {
    inner: LocalMeetingTransport,
    endpoint_id: String,
    offline: AtomicBool,
}

impl SwitchTransport {
    fn new(root: &Path, endpoint_id: &str) -> Self {
        Self {
            inner: LocalMeetingTransport::new(root, endpoint_id)
                .expect("build local meeting transport"),
            endpoint_id: endpoint_id.to_owned(),
            offline: AtomicBool::new(false),
        }
    }

    fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::SeqCst);
    }

    fn check(&self) -> Result<(), MeetingTransportError> {
        if self.offline.load(Ordering::SeqCst) {
            Err(MeetingTransportError::InvalidSource(
                "synthetic transport offline".to_owned(),
            ))
        } else {
            Ok(())
        }
    }
}

impl MeetingTransport for SwitchTransport {
    fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    fn source_kind(&self) -> &str {
        "local"
    }

    fn list_dir(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError> {
        self.check()?;
        self.inner.list_dir(remote_path)
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError> {
        self.check()?;
        self.inner.metadata(remote_path)
    }

    fn download(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError> {
        self.check()?;
        self.inner.download(remote_path, destination, options)
    }
}

struct Setup {
    _temp: TempDir,
    mbox_path: PathBuf,
    transport: Arc<SwitchTransport>,
    runtime: SessionRuntime,
}

fn setup_with_mail() -> Setup {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    write_source_tree(&source_root);
    let mbox_path = temp.path().join("mail.mbox");
    write_mbox(&mbox_path);
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), config_value())
        .expect("create portable meeting folder");
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = Arc::new(SwitchTransport::new(&source_root, &endpoint_id));
    let runtime = SessionRuntime::from_folder_with_transport(folder, transport.clone())
        .expect("build session runtime")
        .with_now(fixed_now())
        .with_mail_settings(Some(MailSettings {
            kind: "mbox".to_owned(),
            path: Some(mbox_path.to_string_lossy().into_owned()),
            eml_dir: None,
        }));
    Setup {
        _temp: temp,
        mbox_path,
        transport,
        runtime,
    }
}

fn setup_without_mail() -> (TempDir, PathBuf, Arc<SwitchTransport>, SessionRuntime) {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    write_source_tree(&source_root);
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), config_value())
        .expect("create portable meeting folder");
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = Arc::new(SwitchTransport::new(&source_root, &endpoint_id));
    let runtime = SessionRuntime::from_folder_with_transport(folder, transport.clone())
        .expect("build session runtime")
        .with_now(fixed_now());
    (temp, source_root, transport, runtime)
}

fn count(runtime: &SessionRuntime, table: &str) -> i64 {
    let connection = runtime
        .db()
        .connect_read_only()
        .expect("open mirko read-only");
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

fn scalar_i64(runtime: &SessionRuntime, sql: &str) -> i64 {
    let connection = runtime
        .db()
        .connect_read_only()
        .expect("open mirko read-only");
    connection
        .query_row(sql, [], |row| row.get(0))
        .expect("scalar query")
}

fn snapshot_counts(runtime: &SessionRuntime) -> (i64, i64, i64, i64, i64) {
    (
        count(runtime, "tdoc"),
        count(runtime, "artifact"),
        count(runtime, "email"),
        count(runtime, "ingest_run"),
        count(runtime, "artifact_observation"),
    )
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn latest_operation_id(runtime: &SessionRuntime) -> i64 {
    runtime
        .list_operations(1)
        .expect("list operations")
        .first()
        .expect("at least one operation")
        .id
}

#[test]
fn sync_cycle_ingests_persists_state_and_is_idempotent() {
    assert_send_sync::<SessionRuntime>();
    let setup = setup_with_mail();
    let Setup {
        _temp: temp,
        runtime,
        ..
    } = setup;
    let config_before = fs::read(runtime.folder().config_path()).expect("read meeting.json");
    let root_text = temp.path().to_string_lossy().into_owned();

    let first = runtime.sync_cycle().expect("sync cycle");
    let report = first.outcome;
    assert_eq!(report.status, "ok", "errors: {:?}", report.errors);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.health, "ok");
    assert_eq!(report.last_error, None);
    assert_eq!(report.fetched, 2);
    assert_eq!(report.deferred, 2);
    assert_eq!(report.excel.as_deref(), Some("ingested"));
    assert_eq!(report.agenda.as_deref(), Some("ingested"));
    assert_eq!(report.excel_ingest.as_ref().map(|r| r.row_count), Some(5));
    assert!(report
        .agenda_ingest
        .as_ref()
        .is_some_and(|r| r.row_count == 22));
    assert_eq!(report.drafts.as_ref().map(|r| r.attached), Some(2));
    assert_eq!(report.mail.as_ref().map(|r| r.new_messages), Some(1));
    assert_eq!(report.attempted_at, NOW_TEXT);
    assert_eq!(report.next_due_at.as_deref(), Some(NEXT_DUE_TEXT));
    assert!(report.sync.is_some());

    // Sync state persisted with injected clock and deterministic next due.
    let connection = runtime.db().connect_read_only().expect("read db");
    let (health, last_error, last_attempt, last_success, next_due): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = connection
        .query_row(
            "SELECT health, last_error, last_attempt_at, last_success_at, next_due_at \
             FROM sync_state WHERE source_kind = 'remote' AND endpoint_id = ?1",
            [runtime.config().source.endpoint_id()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("sync_state row");
    assert_eq!(health, "ok");
    assert_eq!(last_error, None);
    assert_eq!(last_attempt.as_deref(), Some("2026-10-16T12:00:00.000Z"));
    assert_eq!(last_success.as_deref(), Some("2026-10-16T12:00:00.000Z"));
    assert_eq!(next_due.as_deref(), Some(NEXT_DUE_TEXT));

    // Legacy ingest order: Excel then agenda.
    let kinds: Vec<String> = connection
        .prepare("SELECT kind FROM ingest_run ORDER BY id")
        .expect("prepare ingest kinds")
        .query_map([], |row| row.get(0))
        .expect("query ingest kinds")
        .collect::<rusqlite::Result<_>>()
        .expect("collect ingest kinds");
    assert_eq!(kinds, vec![EXCEL_KIND.to_owned(), INGEST_KIND.to_owned()]);
    assert_eq!(scalar_i64(&runtime, "SELECT COUNT(*) FROM tdoc"), 21);
    assert_eq!(scalar_i64(&runtime, "SELECT COUNT(*) FROM email"), 1);

    // Lazy drafts stay pending; filename ingest attached them to known TDocs.
    let (tdoc, blob_hash, status): (Option<String>, Option<String>, String) = connection
        .query_row(
            "SELECT tdoc_number, blob_hash, status FROM artifact WHERE logical_path = ?1",
            [DRAFT_S3_269001],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("pending draft artifact");
    assert_eq!(tdoc.as_deref(), Some("S3-269001"));
    assert_eq!(blob_hash, None);
    assert_eq!(status, "remote");
    drop(connection);

    // Operation and success event persisted in the portable sidecar.
    let operation = runtime
        .operation(first.operation_id)
        .expect("read operation")
        .expect("operation row");
    assert_eq!(operation.kind, OP_SYNC);
    assert_eq!(operation.status, OperationStatus::Succeeded);
    assert_eq!(operation.resource.as_deref(), Some(SESSION_RESOURCE));
    assert_eq!(operation.owner_pid, Some(i64::from(std::process::id())));
    assert!(operation.finished_at.is_some());
    let result: Value =
        serde_json::from_str(operation.result.as_deref().expect("result json")).expect("parse");
    assert_eq!(result["status"], "ok");
    let events = runtime
        .events_for_operation(first.operation_id, 10)
        .expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, OP_SYNC);
    assert_eq!(events[0].source, "meeting");
    assert_eq!(events[0].severity, Severity::Info);
    assert_eq!(events[0].key.as_deref(), Some(SESSION_RESOURCE));
    assert_eq!(events[0].payload["status"], "succeeded");
    assert_eq!(events[0].payload["operation_id"], json!(first.operation_id));
    assert_eq!(events[0].payload["summary"]["status"], "ok");

    // Scheduler helpers: due only after next_due_at; tick before due is a no-op.
    assert!(!runtime.due(fixed_now()).expect("due now"));
    assert!(runtime
        .due(fixed_now() + chrono::Duration::seconds(46))
        .expect("due later"));
    assert!(runtime.tick(fixed_now()).expect("tick").is_none());

    // Second cycle is idempotent: no duplicate rows/observations/ingest runs.
    let before = snapshot_counts(&runtime);
    let second = runtime.sync_now().expect("second sync cycle");
    let report2 = second.outcome;
    assert_eq!(report2.status, "ok", "errors: {:?}", report2.errors);
    assert_eq!(report2.fetched, 0);
    assert_eq!(report2.deferred, 0);
    assert_eq!(report2.excel.as_deref(), Some("unchanged"));
    assert_eq!(report2.agenda.as_deref(), Some("unchanged"));
    assert_eq!(report2.mail.as_ref().map(|r| r.new_messages), Some(0));
    assert_eq!(snapshot_counts(&runtime), before);
    assert_eq!(runtime.list_operations(10).expect("ops").len(), 2);
    assert_eq!(runtime.list_events_after(0, 10).expect("events").len(), 2);
    assert_eq!(
        runtime
            .operation(second.operation_id)
            .expect("read op")
            .expect("second op")
            .status,
        OperationStatus::Succeeded
    );

    // No absolute folder path leaked into the portable configuration file.
    let config_after = fs::read(runtime.folder().config_path()).expect("read meeting.json");
    assert_eq!(config_after, config_before);
    assert!(!contains_bytes(&config_after, root_text.as_bytes()));

    runtime.shutdown();
    runtime.shutdown();
}

#[test]
fn failure_paths_record_failed_operations_preserve_data_and_degrade_health() {
    let setup = setup_with_mail();
    let (runtime, transport, temp) = (setup.runtime, setup.transport, setup._temp);
    let first = runtime.sync_cycle().expect("sync cycle");
    assert_eq!(first.outcome.status, "ok");
    let counts_before = snapshot_counts(&runtime);
    let config_before = fs::read(runtime.folder().config_path()).expect("config bytes");
    let tdoc_count_before = count(&runtime, "tdoc");
    let email_count_before = count(&runtime, "email");
    let previous_success: String = runtime
        .db()
        .connect_read_only()
        .expect("read db")
        .query_row(
            "SELECT last_success_at FROM sync_state WHERE endpoint_id = ?1",
            [runtime.config().source.endpoint_id()],
            |row| row.get(0),
        )
        .expect("last success");

    // Bad upload: parse failure is recorded as a failed operation/event and
    // leaves projections, ingest runs and configuration unchanged.
    let upload_error = runtime
        .upload_excel("bad.xlsx", b"this is not a zip workbook", true)
        .expect_err("bad workbook must fail");
    assert!(matches!(
        upload_error,
        MeetingOpsError::Agenda(_) | MeetingOpsError::InvalidInput(_)
    ));
    let failed_id = latest_operation_id(&runtime);
    let failed = runtime
        .operation(failed_id)
        .expect("operation")
        .expect("failed operation row");
    assert_eq!(failed.kind, OP_EXCEL_UPLOAD);
    assert_eq!(failed.status, OperationStatus::Failed);
    assert_eq!(failed.resource.as_deref(), Some(SESSION_RESOURCE));
    assert_eq!(failed.result, None);
    let message = failed.error.as_deref().expect("bounded error");
    assert!(!message.is_empty());
    assert!(message.chars().count() <= MAX_OPERATION_ERROR_CHARS);
    let failed_events = runtime
        .events_for_operation(failed_id, 10)
        .expect("failed events");
    assert_eq!(failed_events.len(), 1);
    assert_eq!(failed_events[0].kind, format!("{OP_EXCEL_UPLOAD}.failed"));
    assert_eq!(failed_events[0].severity, Severity::Error);
    assert_eq!(failed_events[0].payload["status"], "failed");
    assert_eq!(snapshot_counts(&runtime), counts_before);
    assert_eq!(count(&runtime, "tdoc"), tdoc_count_before);
    assert_eq!(count(&runtime, "email"), email_count_before);
    assert_eq!(
        fs::read(runtime.folder().config_path()).expect("config bytes"),
        config_before
    );

    // Path traversal in an agenda upload is rejected before writing anything.
    let traversal = runtime
        .upload_agenda("../evil.htm", b"<html></html>", false)
        .expect_err("traversal filename must fail");
    assert!(matches!(traversal, MeetingOpsError::InvalidInput(_)));
    assert!(!temp.path().join("evil.htm").exists());
    let traversal_id = latest_operation_id(&runtime);
    let traversal_op = runtime
        .operation(traversal_id)
        .expect("operation")
        .expect("traversal op");
    assert_eq!(traversal_op.status, OperationStatus::Failed);
    let traversal_events = runtime
        .events_for_operation(traversal_id, 10)
        .expect("events");
    assert_eq!(
        traversal_events[0].kind,
        format!("{OP_AGENDA_UPLOAD}.failed")
    );
    assert_eq!(snapshot_counts(&runtime), counts_before);

    // Transport failure degrades the sync cycle and health while preserving
    // previous projections, observations and last_success_at.
    transport.set_offline(true);
    let degraded = runtime
        .sync_cycle()
        .expect("degraded cycle still returns a report");
    let report = degraded.outcome;
    assert_eq!(report.status, "degraded");
    assert_eq!(report.health, "degraded");
    assert!(!report.errors.is_empty());
    assert!(report
        .last_error
        .as_deref()
        .is_some_and(|error| error.contains("synthetic transport offline")));
    assert_eq!(
        report.sync.as_ref().map(|sync| sync.health),
        Some(SyncHealth::Degraded)
    );
    assert_eq!(snapshot_counts(&runtime), counts_before);
    let connection = runtime.db().connect_read_only().expect("read db");
    let (health, last_error, last_success): (String, Option<String>, Option<String>) = connection
        .query_row(
            "SELECT health, last_error, last_success_at FROM sync_state \
             WHERE source_kind = 'remote' AND endpoint_id = ?1",
            [runtime.config().source.endpoint_id()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("sync state");
    assert_eq!(health, "degraded");
    assert!(last_error
        .as_deref()
        .is_some_and(|error| error.contains("synthetic transport offline")));
    assert_eq!(last_success.as_deref(), Some(previous_success.as_str()));
    drop(connection);

    // Recovery clears the degraded health.
    transport.set_offline(false);
    let recovered = runtime.sync_cycle().expect("recovered cycle");
    assert_eq!(recovered.outcome.status, "ok");
    assert_eq!(recovered.outcome.health, "ok");

    // A corrupt downloaded workbook degrades the cycle, marks Excel stale and
    // preserves the previous projections; restoring the workbook recovers.
    let source_root = temp.path().join("source");
    let tdocs_before_stale = count(&runtime, "tdoc");
    let agenda_runs_before_stale = count(&runtime, "ingest_run");
    let emails_before_stale = count(&runtime, "email");
    let corrupt_time = DateTime::parse_from_rfc3339("2026-10-16T10:05:05Z")
        .expect("corrupt timestamp")
        .with_timezone(&Utc);
    write_file(
        &source_root.join(EXCEL_FILENAME),
        b"corrupt source workbook bytes",
        corrupt_time,
    );
    let stale = runtime
        .sync_cycle()
        .expect("cycle with corrupt workbook still returns a report");
    assert_eq!(stale.outcome.status, "degraded");
    assert_eq!(stale.outcome.excel.as_deref(), Some("stale"));
    assert_eq!(stale.outcome.health, "degraded");
    assert!(stale
        .outcome
        .errors
        .iter()
        .any(|error| error.starts_with("excel:")));
    assert_eq!(count(&runtime, "tdoc"), tdocs_before_stale);
    assert_eq!(count(&runtime, "ingest_run"), agenda_runs_before_stale);
    assert_eq!(count(&runtime, "email"), emails_before_stale);
    assert_eq!(
        scalar_i64(
            &runtime,
            "SELECT COUNT(*) FROM tdoc WHERE tdoc_number = 'S3-269001' AND title = 'Baseline CR on fictional interface'"
        ),
        1
    );
    let restored_time = DateTime::parse_from_rfc3339("2026-10-16T10:10:05Z")
        .expect("restored timestamp")
        .with_timezone(&Utc);
    write_file(
        &source_root.join(EXCEL_FILENAME),
        &support::read_fixture_bytes("agenda/allocation_synthetic.xlsx"),
        restored_time,
    );
    let restored = runtime
        .sync_cycle()
        .expect("cycle after restoring workbook");
    assert_eq!(
        restored.outcome.status, "ok",
        "{:?}",
        restored.outcome.errors
    );
    assert_eq!(restored.outcome.excel.as_deref(), Some("unchanged"));
    assert_eq!(restored.outcome.health, "ok");
    assert_eq!(count(&runtime, "tdoc"), tdocs_before_stale);

    // Missing artifact fails the typed operation and records `<kind>.failed`.
    let missing_err = runtime
        .fetch_artifact(9_999_999, &FetchOptions::default())
        .expect_err("missing artifact must fail");
    assert!(matches!(
        missing_err,
        MeetingOpsError::Sync(SyncError::ArtifactNotFound { .. })
    ));
    let missing_id = latest_operation_id(&runtime);
    assert_eq!(
        runtime
            .operation(missing_id)
            .expect("op")
            .expect("missing op")
            .status,
        OperationStatus::Failed
    );
    let missing_events = runtime
        .events_for_operation(missing_id, 10)
        .expect("events");
    assert_eq!(
        missing_events[0].kind,
        format!("{OP_FETCH_ARTIFACT}.failed")
    );

    // Panics are caught and persisted as failures; the lock is released.
    let panicked = runtime
        .run_operation::<Value, _>(
            "meeting.synthetic.panic",
            &json!({}),
            None,
            || -> Result<(Value, Value), MeetingOpsError> { panic!("synthetic boom") },
        )
        .expect_err("panic must become error");
    assert!(matches!(panicked, MeetingOpsError::Panicked(_)));
    let panic_id = latest_operation_id(&runtime);
    let panic_op = runtime.operation(panic_id).expect("op").expect("panic op");
    assert_eq!(panic_op.status, OperationStatus::Failed);
    assert!(panic_op
        .error
        .as_deref()
        .is_some_and(|error| error.contains("synthetic boom")));
    let panic_events = runtime.events_for_operation(panic_id, 10).expect("events");
    assert_eq!(panic_events[0].kind, "meeting.synthetic.panic.failed");

    // Long errors are bounded in both the operation row and event payload.
    let long = "x".repeat(5000);
    let _ = runtime
        .run_operation::<Value, _>(
            "meeting.synthetic.long",
            &json!({}),
            None,
            move || -> Result<(Value, Value), MeetingOpsError> {
                Err(MeetingOpsError::InvalidInput(long))
            },
        )
        .expect_err("long error must fail");
    let long_id = latest_operation_id(&runtime);
    let long_op = runtime.operation(long_id).expect("op").expect("long op");
    assert!(long_op
        .error
        .as_deref()
        .is_some_and(|error| error.chars().count() <= MAX_OPERATION_ERROR_CHARS));
    let long_events = runtime.events_for_operation(long_id, 10).expect("events");
    assert!(long_events[0].payload["error"]
        .as_str()
        .is_some_and(|error| error.chars().count() <= MAX_OPERATION_ERROR_CHARS));

    // Lock released after failures: a following operation succeeds.
    let mirror = runtime.materialize_mirror().expect("mirror after failures");
    assert_eq!(
        runtime
            .operation(mirror.operation_id)
            .expect("op")
            .expect("mirror op")
            .status,
        OperationStatus::Succeeded
    );
}

#[test]
fn session_lock_contention_returns_locked_without_creating_rows() {
    let (_temp, _source, _transport, runtime) = setup_without_mail();
    let lock = ResourceLock::acquire(&runtime.paths().lock_dir, SESSION_RESOURCE)
        .expect("pre-acquire session lock");
    let operations_before = runtime.list_operations(100).expect("ops").len();
    let events_before = runtime.list_events_after(0, 100).expect("events").len();

    let locked = runtime.sync_cycle().expect_err("sync cycle must be locked");
    match locked {
        MeetingOpsError::Locked {
            resource,
            existing_operation,
        } => {
            assert_eq!(resource, SESSION_RESOURCE);
            assert_eq!(existing_operation, None);
        }
        other => panic!("expected Locked, got {other:?}"),
    }
    assert_eq!(
        runtime.list_operations(100).expect("ops").len(),
        operations_before
    );
    assert_eq!(
        runtime.list_events_after(0, 100).expect("events").len(),
        events_before
    );

    // With an active row for the resource, Locked reports its id.
    let active = runtime
        .control_store()
        .operation_store()
        .expect("ops store")
        .create(OP_SYNC, Some(SESSION_RESOURCE), None, None)
        .expect("create active op");
    let locked = runtime
        .fetch_tdoc("S3-269001", &FetchOptions::default())
        .expect_err("fetch must be locked");
    match locked {
        MeetingOpsError::Locked {
            resource,
            existing_operation,
        } => {
            assert_eq!(resource, SESSION_RESOURCE);
            assert_eq!(existing_operation, Some(active.id));
        }
        other => panic!("expected Locked, got {other:?}"),
    }
    assert_eq!(
        runtime.list_operations(100).expect("ops").len(),
        operations_before + 1
    );
    assert_eq!(
        runtime.list_events_after(0, 100).expect("events").len(),
        events_before
    );

    drop(lock);
    let mirror = runtime
        .materialize_mirror()
        .expect("operation after unlock");
    assert_eq!(mirror.outcome.linked, 0);
    // Lock was released on success.
    let reacquired = ResourceLock::try_acquire(&runtime.paths().lock_dir, SESSION_RESOURCE)
        .expect("try acquire")
        .expect("lock should be free");
    drop(reacquired);
}

#[test]
fn startup_reconciliation_marks_orphaned_operations_interrupted_with_events() {
    let (_temp, _source, transport, runtime) = setup_without_mail();
    let store = runtime.control_store().operation_store().expect("ops");
    let queued = store
        .create(OP_SYNC, Some(SESSION_RESOURCE), Some("{}"), None)
        .expect("create queued op");
    let dead = store
        .create(OP_FETCH_TDOC, Some(SESSION_RESOURCE), None, None)
        .expect("create dead op");
    store.start(dead.id, 2_147_000_000).expect("start dead op");
    let alive = store
        .create(OP_MAIL_INGEST, Some(SESSION_RESOURCE), None, None)
        .expect("create alive op");
    store
        .start(alive.id, i64::from(std::process::id()))
        .expect("start alive op");

    let root = runtime.folder().root().to_path_buf();
    drop(runtime);
    let folder = MeetingFolder::open(&root).expect("reopen folder");
    let restarted = SessionRuntime::from_folder_with_transport(folder, transport)
        .expect("restart runtime")
        .with_now(fixed_now());

    for id in [queued.id, dead.id] {
        let operation = restarted
            .operation(id)
            .expect("read op")
            .expect("interrupted op");
        assert_eq!(operation.status, OperationStatus::Interrupted);
        assert_eq!(operation.error.as_deref(), Some(INTERRUPTED_ERROR));
        let events = restarted.events_for_operation(id, 10).expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "operation.interrupted");
        assert_eq!(events[0].source, "meeting");
        assert_eq!(events[0].severity, Severity::Warning);
        assert_eq!(events[0].operation_id, Some(id));
        assert_eq!(events[0].key.as_deref(), Some(SESSION_RESOURCE));
        assert_eq!(events[0].payload["operation_id"], json!(id));
        assert_eq!(events[0].payload["status"], "interrupted");
    }
    let alive_after = restarted
        .operation(alive.id)
        .expect("read op")
        .expect("alive op");
    assert_eq!(alive_after.status, OperationStatus::Running);
    assert!(restarted
        .events_for_operation(alive.id, 10)
        .expect("events")
        .is_empty());

    // Explicit re-run is a no-op once reconciled.
    assert!(restarted
        .reconcile_startup()
        .expect("explicit reconcile")
        .is_empty());
}

#[test]
fn typed_fetch_upload_export_finalize_mirror_and_mail_operations() {
    let setup = setup_with_mail();
    let (runtime, mbox_path) = (setup.runtime, setup.mbox_path);
    let cycle = runtime.sync_cycle().expect("populate cycle");
    assert_eq!(cycle.outcome.status, "ok");

    // Pending drafts are attached to TDocs by the cycle.
    assert_eq!(
        scalar_i64(
            &runtime,
            "SELECT COUNT(*) FROM artifact WHERE kind = 'working_draft' \
             AND status = 'remote' AND blob_hash IS NULL"
        ),
        2
    );

    // fetch_neighbours("S3-269001") follows revision lineage to S3-269002.
    let neighbours = runtime
        .fetch_neighbours("S3-269001", &FetchOptions::default())
        .expect("fetch neighbours");
    assert!(
        neighbours
            .outcome
            .fetched
            .iter()
            .any(|path| path == DRAFT_S3_269002),
        "fetched: {:?}",
        neighbours.outcome.fetched
    );
    let neighbours_op = runtime
        .operation(neighbours.operation_id)
        .expect("op")
        .expect("neighbours op");
    assert_eq!(neighbours_op.kind, OP_FETCH_NEIGHBOURS);
    assert_eq!(neighbours_op.status, OperationStatus::Succeeded);
    assert_eq!(
        runtime
            .events_for_operation(neighbours.operation_id, 10)
            .expect("events")[0]
            .kind,
        OP_FETCH_NEIGHBOURS
    );

    // fetch_tdoc without lineage fetches S3-269001's own draft.
    let fetched = runtime
        .fetch_tdoc(
            "S3-269001",
            &FetchOptions::default().with_include_lineage(false),
        )
        .expect("fetch tdoc");
    assert_eq!(fetched.outcome.fetched, vec![DRAFT_S3_269001.to_owned()]);
    let fetched_op = runtime
        .operation(fetched.operation_id)
        .expect("op")
        .expect("fetch op");
    assert_eq!(fetched_op.kind, OP_FETCH_TDOC);
    assert_eq!(fetched_op.status, OperationStatus::Succeeded);

    // fetch_artifact on an already cached artifact is Skipped with a blob hash.
    let draft_id: i64 = runtime
        .db()
        .connect_read_only()
        .expect("read db")
        .query_row(
            "SELECT id FROM artifact WHERE logical_path = ?1",
            [DRAFT_S3_269001],
            |row| row.get(0),
        )
        .expect("draft artifact id");
    let skipped = runtime
        .fetch_artifact(draft_id, &FetchOptions::default())
        .expect("fetch cached artifact");
    assert_eq!(skipped.outcome.status, FetchStatus::Skipped);
    assert!(skipped.outcome.blob_hash.is_some());
    let skipped_op = runtime
        .operation(skipped.operation_id)
        .expect("op")
        .expect("skipped op");
    assert_eq!(skipped_op.kind, OP_FETCH_ARTIFACT);
    assert_eq!(skipped_op.status, OperationStatus::Succeeded);

    // Uploads: idempotent without force, new run with force; imports saved.
    let agenda_bytes = support::read_fixture_bytes("agenda/agenda_synthetic.htm");
    let excel_bytes = support::read_fixture_bytes("agenda/allocation_synthetic.xlsx");
    let ingest_runs_before = count(&runtime, "ingest_run");

    let agenda_same = runtime
        .upload_agenda(AGENDA_FILENAME, &agenda_bytes, false)
        .expect("upload unchanged agenda");
    assert_eq!(agenda_same.outcome.status, "unchanged");
    assert!(runtime
        .folder()
        .imports_dir()
        .join(AGENDA_FILENAME)
        .is_file());
    let agenda_forced = runtime
        .upload_agenda(AGENDA_FILENAME, &agenda_bytes, true)
        .expect("upload forced agenda");
    assert_eq!(agenda_forced.outcome.status, "ingested");
    assert_eq!(count(&runtime, "ingest_run"), ingest_runs_before + 1);

    let excel_same = runtime
        .upload_excel(EXCEL_FILENAME, &excel_bytes, false)
        .expect("upload unchanged excel");
    assert_eq!(excel_same.outcome.status, "unchanged");
    assert!(runtime
        .folder()
        .imports_dir()
        .join(EXCEL_FILENAME)
        .is_file());
    let excel_forced = runtime
        .upload_excel(EXCEL_FILENAME, &excel_bytes, true)
        .expect("upload forced excel");
    assert_eq!(excel_forced.outcome.status, "ingested");
    assert_eq!(count(&runtime, "ingest_run"), ingest_runs_before + 2);

    let direct_excel = runtime
        .ingest_excel(&excel_bytes, Some("manual.xlsx"), false)
        .expect("direct excel ingest");
    assert_eq!(direct_excel.outcome.status, "unchanged");
    let direct_agenda = runtime
        .ingest_agenda(&agenda_bytes, Some("manual.htm"), true)
        .expect("direct agenda ingest");
    assert_eq!(direct_agenda.outcome.status, "ingested");

    // File-path upload variants derive the plain filename and save imports.
    let excel_source = runtime.folder().imports_dir().join("source_upload.xlsx");
    fs::write(&excel_source, &excel_bytes).expect("write source xlsx");
    let file_excel = runtime
        .upload_excel_file(&excel_source, None, false)
        .expect("upload excel file");
    assert_eq!(file_excel.outcome.status, "unchanged");
    assert!(runtime
        .folder()
        .imports_dir()
        .join("source_upload.xlsx")
        .is_file());
    let agenda_source = runtime.folder().imports_dir().join("source_upload.htm");
    fs::write(&agenda_source, &agenda_bytes).expect("write source htm");
    let file_agenda = runtime
        .upload_agenda_file(&agenda_source, Some("RenamedAgenda.htm"), false)
        .expect("upload agenda file");
    assert_eq!(file_agenda.outcome.status, "unchanged");
    assert!(runtime
        .folder()
        .imports_dir()
        .join("RenamedAgenda.htm")
        .is_file());

    for (operation_id, kind) in [
        (agenda_same.operation_id, OP_AGENDA_UPLOAD),
        (agenda_forced.operation_id, OP_AGENDA_UPLOAD),
        (excel_same.operation_id, OP_EXCEL_UPLOAD),
        (excel_forced.operation_id, OP_EXCEL_UPLOAD),
        (direct_excel.operation_id, OP_EXCEL_INGEST),
        (direct_agenda.operation_id, OP_AGENDA_INGEST),
    ] {
        let op = runtime
            .operation(operation_id)
            .expect("op")
            .expect("typed op");
        assert_eq!(op.kind, kind);
        assert_eq!(op.status, OperationStatus::Succeeded);
        let events = runtime
            .events_for_operation(operation_id, 10)
            .expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, kind);
    }

    // Incremental mail operation: appending one tagged message ingests once.
    append_mbox(&mbox_path);
    let mail = runtime.ingest_mail().expect("incremental mail ingest");
    assert_eq!(mail.outcome.new_messages, 1);
    let mail_op = runtime
        .operation(mail.operation_id)
        .expect("op")
        .expect("mail op");
    assert_eq!(mail_op.kind, OP_MAIL_INGEST);
    assert_eq!(mail_op.status, OperationStatus::Succeeded);
    assert_eq!(count(&runtime, "email"), 2);
    let mail_repeat = runtime.ingest_mail().expect("repeat mail ingest");
    assert_eq!(mail_repeat.outcome.new_messages, 0);
    assert_eq!(count(&runtime, "email"), 2);

    // Export is deterministic and the persisted summary is folder-relative.
    let export = runtime
        .export_markdown(&ExportOptions::default(), Some(fixed_now()))
        .expect("export markdown");
    assert_eq!(
        export.outcome.relative_path,
        "exports/mirko-SA3-900-20261016T120000Z.md"
    );
    assert_eq!(
        export.outcome.path,
        runtime.folder().root().join(&export.outcome.relative_path)
    );
    assert!(export.outcome.path.is_file());
    assert!(export
        .outcome
        .markdown
        .starts_with("# SA3#900 Synthetic Fictional Meeting\n"));
    let export_op = runtime
        .operation(export.operation_id)
        .expect("op")
        .expect("export op");
    assert_eq!(export_op.kind, OP_EXPORT_MARKDOWN);
    assert_eq!(export_op.status, OperationStatus::Succeeded);
    let export_result: Value =
        serde_json::from_str(export_op.result.as_deref().expect("result")).expect("json");
    assert_eq!(
        export_result["relative_path"],
        "exports/mirko-SA3-900-20261016T120000Z.md"
    );
    assert!(!export_op
        .result
        .as_deref()
        .expect("result")
        .contains(&runtime.folder().root().to_string_lossy().into_owned()));
    let export_events = runtime
        .events_for_operation(export.operation_id, 10)
        .expect("events");
    assert_eq!(export_events[0].kind, OP_EXPORT_MARKDOWN);
    let export_again = runtime
        .export_markdown(&ExportOptions::default(), Some(fixed_now()))
        .expect("repeat export");
    assert_eq!(export_again.outcome.path, export.outcome.path);
    assert_eq!(
        fs::read_to_string(&export_again.outcome.path).expect("read export"),
        export.outcome.markdown
    );

    // Mirror materialization is repeatable and persists its report.
    let mirror = runtime.materialize_mirror().expect("materialize mirror");
    assert!(mirror.outcome.linked > 0);
    assert_eq!(mirror.outcome.skipped, 0);
    let mirror_op = runtime
        .operation(mirror.operation_id)
        .expect("op")
        .expect("mirror op");
    assert_eq!(mirror_op.kind, OP_MATERIALIZE_MIRROR);
    assert_eq!(mirror_op.status, OperationStatus::Succeeded);
    assert_eq!(
        runtime
            .events_for_operation(mirror.operation_id, 10)
            .expect("events")[0]
            .kind,
        OP_MATERIALIZE_MIRROR
    );
    let mirror_again = runtime.materialize_mirror().expect("repeat mirror");
    assert_eq!(mirror_again.outcome, mirror.outcome);

    // Finalize reingests agenda, writes all-TDoc export, mirrors and records
    // metadata; the typed operation and event are persisted.
    let finalize = runtime
        .finalize(
            &FinalizeOptions {
                include_mail: true,
                mirror: true,
            },
            Some(fixed_now()),
        )
        .expect("finalize");
    assert_eq!(finalize.outcome.status, "finalized");
    assert_eq!(
        finalize.outcome.export_path,
        "exports/mirko-SA3-900-20261016T120000Z.md"
    );
    assert_eq!(finalize.outcome.finalized_at, "2026-10-16T12:00:00Z");
    assert!(finalize.outcome.mirror_links > 0);
    let finalize_op = runtime
        .operation(finalize.operation_id)
        .expect("op")
        .expect("finalize op");
    assert_eq!(finalize_op.kind, OP_FINALIZE);
    assert_eq!(finalize_op.status, OperationStatus::Succeeded);
    assert_eq!(
        runtime
            .events_for_operation(finalize.operation_id, 10)
            .expect("events")[0]
            .kind,
        OP_FINALIZE
    );
    let connection = runtime.db().connect_read_only().expect("read db");
    let finalized: String = connection
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = 'finalized'",
            [],
            |row| row.get(0),
        )
        .expect("finalized meta");
    assert_eq!(finalized, "1");
    let export_path: String = connection
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = 'export_path'",
            [],
            |row| row.get(0),
        )
        .expect("export_path meta");
    assert_eq!(export_path, "exports/mirko-SA3-900-20261016T120000Z.md");
    drop(connection);

    // All operation kinds produced success events.
    let kinds: Vec<String> = runtime
        .list_events_after(0, 500)
        .expect("events")
        .into_iter()
        .map(|event| event.kind)
        .collect();
    for expected in [
        OP_SYNC,
        OP_FETCH_NEIGHBOURS,
        OP_FETCH_TDOC,
        OP_FETCH_ARTIFACT,
        OP_AGENDA_UPLOAD,
        OP_AGENDA_INGEST,
        OP_EXCEL_UPLOAD,
        OP_EXCEL_INGEST,
        OP_MAIL_INGEST,
        OP_EXPORT_MARKDOWN,
        OP_MATERIALIZE_MIRROR,
        OP_FINALIZE,
    ] {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "missing event kind {expected}; have {kinds:?}"
        );
    }
}

#[test]
fn status_and_health_are_read_only_and_degrade_safely() {
    let setup = setup_with_mail();
    let runtime = setup.runtime;
    let cycle = runtime.sync_cycle().expect("cycle");
    assert_eq!(cycle.outcome.status, "ok");
    let finalize = runtime
        .finalize(&FinalizeOptions::default(), Some(fixed_now()))
        .expect("finalize");
    assert_eq!(finalize.outcome.status, "finalized");
    let aggregates = runtime
        .finalize(&FinalizeOptions::default(), Some(fixed_now()))
        .expect("second finalize")
        .outcome;
    assert_eq!(aggregates.status, "finalized");

    let operations_before = runtime.list_operations(100).expect("ops").len();
    let events_before = runtime.list_events_after(0, 100).expect("events").len();
    let status = runtime.status();
    assert_eq!(status.name, SESSION_STATUS_NAME);
    assert_eq!(status.role, SESSION_ROLE);
    assert_eq!(status.version, SESSION_VERSION);
    assert_eq!(status.meeting_id, MEETING_ID);
    assert_eq!(status.status, "ok", "{:?}", status.health);
    assert!(status.health.ok);
    assert!(status.health.degraded_reasons.is_empty());
    assert_eq!(status.sync.health, "ok");
    assert_eq!(status.sync.last_error, None);
    assert_eq!(status.sync.next_due_at.as_deref(), Some(NEXT_DUE_TEXT));
    assert_eq!(
        status.sync.last_attempt_at.as_deref(),
        Some("2026-10-16T12:00:00.000Z")
    );
    assert!(status.finalized);
    assert_eq!(status.finalized_at.as_deref(), Some("2026-10-16T12:00:00Z"));
    assert_eq!(
        status.export_path.as_deref(),
        Some("exports/mirko-SA3-900-20261016T120000Z.md")
    );
    assert_eq!(status.counts.tdocs, 21);
    assert_eq!(status.counts.artifacts, 4);
    assert_eq!(status.counts.emails, 1);
    assert_eq!(status.counts.operations as usize, operations_before);
    assert_eq!(status.counts.events as usize, events_before);
    assert_eq!(status.capabilities.len(), SESSION_CAPABILITIES.len());
    assert_eq!(status.server_time, NOW_TEXT);
    assert_eq!(runtime.health(), status);
    // Read-only: no operation/event rows created, no lock held.
    assert_eq!(
        runtime.list_operations(100).expect("ops").len(),
        operations_before
    );
    assert_eq!(
        runtime.list_events_after(0, 100).expect("events").len(),
        events_before
    );
    let probe = ResourceLock::try_acquire(&runtime.paths().lock_dir, SESSION_RESOURCE)
        .expect("try lock")
        .expect("status must not hold the session lock");
    drop(probe);

    // Corrupt sidecar: degraded status, no panic, meeting data still reported.
    fs::write(
        &runtime.paths().control_db_path,
        b"corrupt control database bytes",
    )
    .expect("corrupt sidecar");
    let degraded = runtime.status();
    assert!(!degraded.health.ok);
    assert_eq!(degraded.status, "degraded");
    assert!(degraded
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("control database")));
    assert_eq!(degraded.counts.tdocs, 21);
    assert_eq!(degraded.counts.emails, 1);
    assert_eq!(degraded.counts.operations, 0);
    assert_eq!(degraded.counts.events, 0);
    assert_eq!(runtime.health(), degraded);

    // Corrupt meeting database: degraded status with zeroed meeting counts.
    let temp2 = tempdir().expect("tempdir2");
    let source2 = temp2.path().join("source");
    fs::create_dir_all(&source2).expect("create empty source");
    let folder2 = MeetingFolder::create(temp2.path().join("SA3-900"), config_value())
        .expect("create folder2");
    let endpoint2 = folder2.config().source.endpoint_id();
    let transport2 = Arc::new(SwitchTransport::new(&source2, &endpoint2));
    let runtime2 = MeetingRuntime::from_folder_with_transport(folder2, transport2)
        .expect("runtime2")
        .with_now(fixed_now());
    fs::write(&runtime2.paths().database_path, b"broken sqlite bytes")
        .expect("corrupt mirko.sqlite");
    let broken = runtime2.status();
    assert!(!broken.health.ok);
    assert_eq!(broken.status, "degraded");
    assert!(broken
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("meeting database")));
    assert_eq!(broken.counts.tdocs, 0);
    assert_eq!(broken.counts.artifacts, 0);
    assert_eq!(broken.sync.health, "unknown");
    assert_eq!(broken.meeting_id, MEETING_ID);
    assert_eq!(broken.version, SESSION_VERSION);

    // Missing sidecar: degraded status but safe.
    let temp3 = tempdir().expect("tempdir3");
    let source3 = temp3.path().join("source");
    fs::create_dir_all(&source3).expect("create source3");
    let folder3 = MeetingFolder::create(temp3.path().join("SA3-900"), config_value())
        .expect("create folder3");
    let endpoint3 = folder3.config().source.endpoint_id();
    let runtime3 = SessionRuntime::from_folder_with_transport(
        folder3,
        Arc::new(SwitchTransport::new(&source3, &endpoint3)),
    )
    .expect("runtime3")
    .with_now(fixed_now());
    fs::remove_file(&runtime3.paths().control_db_path).expect("remove sidecar");
    let missing = runtime3.status();
    assert!(!missing.health.ok);
    assert!(missing
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("control database")));
    assert_eq!(missing.counts.operations, 0);
}

#[test]
fn portable_sidecar_and_files_contain_no_absolute_folder_paths() {
    let (_temp, _source, transport, runtime) = setup_without_mail();
    let root = runtime.folder().root().to_path_buf();
    let root_text = root.to_string_lossy().into_owned();
    let config_before = fs::read(&runtime.paths().config_path).expect("config bytes");

    let cycle = runtime.sync_cycle().expect("cycle");
    assert_eq!(cycle.outcome.status, "ok", "{:?}", cycle.outcome.errors);
    let export = runtime
        .export_markdown(&ExportOptions::default(), Some(fixed_now()))
        .expect("export");
    assert!(export.outcome.path.is_file());
    let finalize = runtime
        .finalize(&FinalizeOptions::default(), Some(fixed_now()))
        .expect("finalize");
    assert_eq!(finalize.outcome.status, "finalized");

    // Sidecar and lock directory live inside the portable folder.
    assert_eq!(
        runtime.paths().control_db_path,
        root.join(CONTROL_DB_FILENAME)
    );
    assert_eq!(runtime.paths().lock_dir, root.join("logs/locks"));
    assert!(runtime.paths().control_db_path.is_file());
    assert!(runtime.paths().lock_dir.is_dir());

    // meeting.json is unchanged and contains no folder absolute path.
    let config_after = fs::read(&runtime.paths().config_path).expect("config bytes");
    assert_eq!(config_after, config_before);
    assert!(!contains_bytes(&config_after, root_text.as_bytes()));

    // mirko.sqlite and sidecar contain no absolute folder path.
    for relative in ["mirko.sqlite", CONTROL_DB_FILENAME] {
        let bytes = fs::read(root.join(relative)).expect("read portable file");
        assert!(
            !contains_bytes(&bytes, root_text.as_bytes()),
            "{relative} must not contain the absolute folder path"
        );
    }

    // The sidecar is deletable: deleting it degrades status temporarily and a
    // reopened runtime recreates it with intact meeting data.
    let tdoc_count = count(&runtime, "tdoc");
    for suffix in ["", "-wal", "-shm"] {
        let path = root.join(format!("{CONTROL_DB_FILENAME}{suffix}"));
        let _ = fs::remove_file(path);
    }
    let degraded = runtime.status();
    assert!(!degraded.health.ok);
    assert!(degraded
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("control database")));

    let folder = MeetingFolder::open(&root).expect("reopen folder");
    drop(runtime);
    let reopened = SessionRuntime::from_folder_with_transport(folder, transport)
        .expect("reopen runtime")
        .with_now(fixed_now());
    assert!(reopened.paths().control_db_path.is_file());
    assert!(reopened.list_operations(10).expect("ops").is_empty());
    assert_eq!(count(&reopened, "tdoc"), tdoc_count);
    assert!(reopened.status().health.ok);
}
