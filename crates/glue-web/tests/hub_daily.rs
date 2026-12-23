//! Offline integration tests for the Hub daily orchestrator (`hub_daily`).
//!
//! Commands are fixed-argv `/bin/sh -c` fixtures with short sleeps; SCAS
//! peers are local Unix-socket fakes. Digest mail is captured with the
//! `run_daily_with` sender seam, so no real SMTP or network is used.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::Config;
use glue_core::db;
use glue_core::events::{Event, EventLog, NewEvent, Severity};
use glue_core::ops::{OperationStatus, CORE_MIGRATIONS};
use glue_web::hub::{HubRuntime, HUB_MIGRATIONS, HUB_SOURCE};
use glue_web::hub_actions::{job_resource, HubActions, HUB_JOB_OPERATION_KIND};
use glue_web::hub_daily::{
    daily_event_cursor, daily_jobs, last_daily_report, run_daily_with, DailyError, DailyJobResult,
    DailyReport, DAILY_EVENT_CURSOR_META_KEY, DAILY_REPORT_META_KEY, MAX_DAILY_ERROR_BYTES,
};
use glue_web::hub_notify::NotifyError;
use rusqlite::params;
use serde_json::{json, Value};

const OPERATOR_TOKEN: &str = "glue-hub-daily-test-token";

fn hub_config(root: &Path, extra: &str) -> Config {
    let secret = root.join("operator.token");
    fs::write(&secret, format!("{OPERATOR_TOKEN}\n")).expect("write operator secret");
    let state = root.join("state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    let toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
{extra}
"#,
        state.display(),
        public.display(),
        internal.display(),
        secret.display()
    );
    Config::from_toml_str(&toml).expect("valid hub fixture config")
}

fn open_runtime(config: &Config) -> Arc<HubRuntime> {
    let peers = config
        .hub
        .as_ref()
        .map(|hub| hub.peers.clone())
        .unwrap_or_default();
    Arc::new(HubRuntime::open(&config.state_dir, peers).expect("hub runtime"))
}

fn at(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn expected_ts(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn append_event(config: &Config, kind: &str, severity: Severity, payload: Value) -> Event {
    let log = EventLog::open(config.state_dir.join("operations.db")).expect("event log");
    log.append(&NewEvent::new(kind, "test-peer", severity, payload))
        .expect("append event")
}

fn daily_command_job(command: &str) -> String {
    format!(
        r#"
[hub.jobs.quick]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "{}"]
"#,
        command
    )
}

// ---------------------------------------------------------------------------
// Fake SCAS Unix-socket HTTP server
// ---------------------------------------------------------------------------

struct FakeScas {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeScas {
    fn start<F>(socket: PathBuf, handler: F) -> Self
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).expect("SCAS socket parent");
        }
        let listener = UnixListener::bind(&socket).expect("bind fake SCAS socket");
        listener.set_nonblocking(true).expect("nonblocking SCAS");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let requests_thread = Arc::clone(&requests);
        let stop_thread = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                        let Some((method, target)) = read_request_head(&mut stream) else {
                            continue;
                        };
                        let (status, body) = handler(&method, &target);
                        requests_thread
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .push((method, target));
                        write_response(&mut stream, status, &body);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            socket,
            requests,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FakeScas {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

fn read_request_head(stream: &mut UnixStream) -> Option<(String, String)> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 2048];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    break position;
                }
                if buffer.len() > 64 * 1024 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]);
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let mut content_length = 0_usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
    }
    Some((method, target))
}

fn write_response(stream: &mut UnixStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        404 => "Not Found",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn scas_operation_response(id: i64, result: Value) -> String {
    json!({
        "id": id,
        "status": "succeeded",
        "result": result.to_string(),
        "error": null
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Persistence / migration tests
// ---------------------------------------------------------------------------

#[test]
fn migration_v3_upgrades_v2_database_and_preserves_existing_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = dir.path().join("state");
    fs::create_dir_all(&state).expect("state dir");
    let db_path = state.join("operations.db");
    let mut conn = db::open(&db_path).expect("open old db");
    let mut migrations = CORE_MIGRATIONS.to_vec();
    let v2 = HUB_MIGRATIONS
        .iter()
        .find(|migration| migration.version == 2)
        .expect("v2 migration");
    migrations.push(*v2);
    db::run_migrations(&mut conn, &migrations).expect("apply v1/v2");
    conn.execute(
        "INSERT INTO peer_cursors (source, last_event_id, updated_at, last_error)
         VALUES ('specs', 42, '2026-01-01T00:00:00.000Z', NULL)",
        [],
    )
    .expect("seed cursor");
    conn.execute(
        "INSERT INTO hub_events
            (source, source_event_id, kind, severity, payload, created_at, ingested_at)
         VALUES ('specs', 42, 'spec.new_pdf', 'info', '{}',
                 '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        [],
    )
    .expect("seed aggregate event");
    drop(conn);

    let runtime = Arc::new(HubRuntime::open(&state, BTreeMap::new()).expect("upgrade runtime"));
    assert_eq!(runtime.cursor("specs").expect("cursor"), 42);
    assert_eq!(last_daily_report(&runtime).expect("last report"), None);
    assert_eq!(daily_event_cursor(&runtime).expect("cursor"), 0);

    let conn = db::open_read_only(&db_path).expect("read-only db");
    let has_meta: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'hub_meta'",
            [],
            |row| row.get(0),
        )
        .expect("hub_meta exists");
    assert_eq!(has_meta, 1);
    let migration_name: String = conn
        .query_row(
            "SELECT name FROM schema_migrations WHERE version = 3",
            [],
            |row| row.get(0),
        )
        .expect("v3 recorded");
    assert_eq!(migration_name, "hub_meta");
    let aggregate_count: i64 = conn
        .query_row("SELECT count(*) FROM hub_events", [], |row| row.get(0))
        .expect("existing events kept");
    assert_eq!(aggregate_count, 1);
}

#[test]
fn last_daily_report_and_cursor_report_missing_and_corrupt_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(dir.path(), "");
    let runtime = open_runtime(&config);
    assert_eq!(last_daily_report(&runtime).expect("missing report"), None);
    assert_eq!(daily_event_cursor(&runtime).expect("missing cursor"), 0);

    let conn = db::open(runtime.db_path()).expect("open db");
    conn.execute(
        "INSERT INTO hub_meta (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params![
            DAILY_REPORT_META_KEY,
            "not valid json",
            "2026-01-01T00:00:00.000Z"
        ],
    )
    .expect("insert corrupt report");
    match last_daily_report(&runtime) {
        Err(DailyError::Store { key, .. }) => assert_eq!(key, DAILY_REPORT_META_KEY),
        other => panic!("expected Store error, got {other:?}"),
    }

    conn.execute(
        "UPDATE hub_meta SET value = ?1 WHERE key = ?2",
        params![
            r#"{"ran_at":"2026-01-01T00:00:00Z"}"#,
            DAILY_REPORT_META_KEY
        ],
    )
    .expect("replace valid report");
    let report = last_daily_report(&runtime)
        .expect("valid report")
        .expect("present report");
    assert_eq!(report.ran_at, "2026-01-01T00:00:00Z");
    assert!(report.results.is_empty());
    assert!(!report.notified);
    assert!(!report.failed);
    assert_eq!(report.event_cursor, 0);
    assert!(report.report_ok());

    conn.execute(
        "INSERT INTO hub_meta (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params![
            DAILY_EVENT_CURSOR_META_KEY,
            "not-an-integer",
            "2026-01-01T00:00:00.000Z"
        ],
    )
    .expect("insert corrupt cursor");
    match daily_event_cursor(&runtime) {
        Err(DailyError::Store { key, .. }) => assert_eq!(key, DAILY_EVENT_CURSOR_META_KEY),
        other => panic!("expected Store error, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Job execution, ordering and persistence
// ---------------------------------------------------------------------------

#[test]
fn daily_jobs_run_in_map_order_skip_manual_and_persist_report_and_operations() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.zeta]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "printf 'zeta output'"]

[hub.jobs.alpha]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "printf 'alpha output'"]

[hub.jobs.manual_only]
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'manual output'"]
"#,
    );
    let names: Vec<&str> = daily_jobs(&config).iter().map(|(name, _)| *name).collect();
    assert_eq!(names, vec!["alpha", "zeta"]);

    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");
    let mut calls = 0_usize;
    let mut subjects: Vec<Option<String>> = Vec::new();
    let report = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, subject| {
        calls += 1;
        subjects.push(subject.map(str::to_owned));
        Ok(true)
    })
    .expect("run daily");

    assert_eq!(calls, 0);
    assert!(subjects.is_empty());
    assert_eq!(report.ran_at, "2026-12-23T12:00:00Z");
    assert!(!report.notified);
    assert!(!report.failed);
    assert_eq!(report.subject, None);
    assert!(report.events.is_empty());
    assert!(report.pull_errors.is_empty());
    assert!(report.report_ok());
    let results: Vec<(&str, &str, &str)> = report
        .results
        .iter()
        .map(|result| {
            (
                result.name.as_str(),
                result.status.as_str(),
                result.output.as_str(),
            )
        })
        .collect();
    assert_eq!(
        results,
        vec![
            ("alpha", "ok", "alpha output"),
            ("zeta", "ok", "zeta output"),
        ]
    );
    for result in &report.results {
        assert!(result
            .started
            .as_deref()
            .is_some_and(|ts| ts.ends_with('Z')));
        assert!(result
            .finished
            .as_deref()
            .is_some_and(|ts| ts.ends_with('Z')));
        assert!(result.duration_s.is_some_and(|seconds| seconds >= 0.0));
        assert_eq!(result.error, None);
        assert!(result.new_documents.is_empty());
    }
    let first_cursor = report.event_cursor;
    assert!(
        first_cursor > 0,
        "operation events advance the daily cursor"
    );

    assert_eq!(
        last_daily_report(&runtime).expect("last report"),
        Some(report.clone())
    );
    assert_eq!(
        daily_event_cursor(&runtime).expect("stored cursor"),
        first_cursor
    );

    let operations = runtime.list_operations(10).expect("operations");
    assert_eq!(operations.len(), 2);
    for name in ["alpha", "zeta"] {
        let operation = operations
            .iter()
            .find(|operation| operation.resource.as_deref() == Some(job_resource(name).as_str()))
            .expect("operation for daily job");
        assert_eq!(operation.kind, HUB_JOB_OPERATION_KIND);
        assert_eq!(operation.requested_by.as_deref(), Some("daily"));
        assert_eq!(operation.status, OperationStatus::Succeeded);
    }
    let hub_log = EventLog::open(config.state_dir.join("operations.db")).expect("hub log");
    let hub_events = hub_log.list_after(0, 100).expect("hub events");
    assert!(hub_events.iter().all(|event| event.source == HUB_SOURCE));
    assert_eq!(
        hub_events
            .iter()
            .filter(|event| event.kind == "operation.succeeded")
            .count(),
        2
    );
    assert!(hub_events
        .iter()
        .any(|event| event.kind == "operation.started"));

    // An unchanged second run produces no digest-relevant events and stays silent.
    let mut second_calls = 0_usize;
    let second = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        second_calls += 1;
        Ok(true)
    })
    .expect("second run");
    assert_eq!(second_calls, 0);
    assert!(!second.notified);
    assert_eq!(second.subject, None);
    assert!(second.events.is_empty());
    assert!(second.report_ok());
    assert!(second.event_cursor > first_cursor);
    assert_eq!(
        last_daily_report(&runtime).expect("latest report"),
        Some(second)
    );
}

#[test]
fn failed_job_notifies_even_with_restrictive_kinds_watchlist() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.watchlist]
kinds = ["spec.catalog_updated"]

[hub.jobs.failer]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "printf 'bad output'; exit 3"]
"#,
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");
    let mut calls: Vec<(String, Option<String>)> = Vec::new();
    let report = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("run daily");

    assert!(report.failed);
    assert!(!report.report_ok());
    assert_eq!(report.results.len(), 1);
    let result = &report.results[0];
    assert_eq!(result.name, "failer");
    assert_eq!(result.status, "failed");
    assert_eq!(result.output, "");
    assert!(result.new_documents.is_empty());
    let error = result.error.as_deref().expect("failure error");
    assert!(error.contains("exited with 3"), "{error}");
    assert!(error.contains("bad output"), "{error}");
    assert!(result.started.is_some() && result.finished.is_some());
    assert!(result.duration_s.is_some());

    assert_eq!(report.events.len(), 1);
    let event = &report.events[0];
    assert_eq!(event.kind, "job.failed");
    assert_eq!(event.severity, Severity::Error);
    assert_eq!(event.title, "Job failer failed");
    assert!(event.detail.contains("exited with 3"), "{}", event.detail);

    assert_eq!(report.subject.as_deref(), Some("daily run failed"));
    assert!(report.notified);
    assert_eq!(report.mail_error, None);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1.as_deref(), Some("daily run failed"));
    let body = &calls[0].0;
    assert!(body.contains("failer: failed"), "{body}");
    assert!(body.contains("Job failer failed"), "{body}");
    assert!(body.contains("exited with 3"), "{body}");
    assert_eq!(last_daily_report(&runtime).expect("report"), Some(report));
}

#[test]
fn busy_job_is_not_failed_and_does_not_mail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.slow]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "sleep 0.8; printf 'slow done'"]
"#,
    );
    let runtime = open_runtime(&config);
    let actions = HubActions::new(&config, Arc::clone(&runtime)).expect("actions");
    let running = actions.submit_job("slow", "operator").expect("submit slow");
    let now = at("2026-12-23T12:00:00Z");
    let mut calls = 0_usize;
    let report = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        calls += 1;
        Ok(true)
    })
    .expect("run daily");

    assert_eq!(calls, 0);
    assert_eq!(report.results.len(), 1);
    let result = &report.results[0];
    assert_eq!(result.name, "slow");
    assert_eq!(result.status, "busy");
    assert!(result
        .error
        .as_deref()
        .is_some_and(|error| error.contains("busy")));
    assert_eq!(result.started, None);
    assert_eq!(result.finished, None);
    assert_eq!(result.duration_s, None);
    assert!(!report.failed);
    assert!(report.report_ok());
    assert!(!report.notified);
    assert_eq!(report.subject, None);
    assert!(report.events.is_empty());

    let finished = actions
        .wait(running.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminated");
    assert_eq!(finished.status, OperationStatus::Succeeded);
}

// ---------------------------------------------------------------------------
// Watchlist, silence and cursor behavior
// ---------------------------------------------------------------------------

#[test]
fn unchanged_silence_watchlist_filter_and_matching_event_mail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.watchlist]
specs = ["33.128"]
{}"#,
            daily_command_job("printf 'ok'")
        ),
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    let mut first_calls = 0_usize;
    let first = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        first_calls += 1;
        Ok(true)
    })
    .expect("first run");
    assert_eq!(first_calls, 0);
    assert_eq!(first.subject, None);
    assert!(!first.notified);
    assert!(first.events.is_empty());
    let cursor1 = first.event_cursor;
    assert!(cursor1 > 0);

    append_event(
        &config,
        "spec.new_pdf",
        Severity::Info,
        json!({"filename": "33129-g00.pdf"}),
    );
    let mut unwatched_calls = Vec::new();
    let second = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        unwatched_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("second run");
    assert!(unwatched_calls.is_empty());
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.events[0].kind, "spec.new_pdf");
    assert_eq!(second.events[0].title, "spec.new_pdf");
    assert_eq!(second.events[0].detail, "");
    assert_eq!(second.subject, None);
    assert!(!second.notified);
    assert!(second.report_ok());
    let cursor2 = second.event_cursor;
    assert!(cursor2 > cursor1);

    let stored_event = append_event(
        &config,
        "spec.new_pdf",
        Severity::Info,
        json!({
            "filename": "33128-g00.pdf",
            "title": "New spec PDF 33128-g00.pdf",
            "detail": "version g00"
        }),
    );
    let mut watched_calls = Vec::new();
    let third = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        watched_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("third run");
    assert_eq!(third.events.len(), 1);
    assert_eq!(third.events[0].kind, "spec.new_pdf");
    assert_eq!(third.events[0].title, "New spec PDF 33128-g00.pdf");
    assert_eq!(third.events[0].detail, "version g00");
    assert_eq!(
        third.events[0].created_at,
        expected_ts(stored_event.created_at)
    );
    assert_eq!(third.subject.as_deref(), Some("new documents"));
    assert!(third.notified);
    assert_eq!(watched_calls.len(), 1);
    assert_eq!(watched_calls[0].1.as_deref(), Some("new documents"));
    assert!(watched_calls[0].0.contains("New spec PDF 33128-g00.pdf"));
    assert!(watched_calls[0].0.contains("version g00"));
    let cursor3 = third.event_cursor;
    assert!(cursor3 > cursor2);

    let mut fourth_calls = 0_usize;
    let fourth = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        fourth_calls += 1;
        Ok(true)
    })
    .expect("fourth run");
    assert_eq!(fourth_calls, 0);
    assert_eq!(fourth.subject, None);
    assert!(fourth.events.is_empty());
    assert!(!fourth.notified);
    assert!(fourth.event_cursor >= cursor3);
}

// ---------------------------------------------------------------------------
// SCAS new documents
// ---------------------------------------------------------------------------

#[test]
fn scas_job_new_documents_mail_and_existing_rerun_is_silent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/scas.sock");
    let posts = Arc::new(AtomicUsize::new(0));
    let posts_handler = Arc::clone(&posts);
    let server = FakeScas::start(socket.clone(), move |method, target| {
        match (method, target) {
            ("POST", "/internal/v1/scas/operations/update") => {
                let count = posts_handler.fetch_add(1, Ordering::SeqCst);
                (202, json!({"id": 7 + count as i64}).to_string())
            }
            ("GET", "/internal/v1/scas/operations/7") => (
                200,
                scas_operation_response(
                    7,
                    json!({"zips": [{"ok": true, "existing_doc": false, "doc_id": "33511-k00"}]}),
                ),
            ),
            ("GET", "/internal/v1/scas/operations/8") => (
                200,
                scas_operation_response(
                    8,
                    json!({"zips": [{"ok": true, "existing_doc": true, "doc_id": "33511-k00"}]}),
                ),
            ),
            _ => (404, "not found".to_owned()),
        }
    });
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.peers]
scas = "{}"

[hub.jobs.scas_update]
type = "scas"
schedule = "daily"
timeout = 5
operation = "update"
run_etsi = true
latest_only = false
"#,
            socket.display()
        ),
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    let mut first_calls = Vec::new();
    let first = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        first_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("first daily run");
    assert_eq!(first.results.len(), 1);
    let result = &first.results[0];
    assert_eq!(result.name, "scas_update");
    assert_eq!(result.status, "ok");
    assert_eq!(result.new_documents, vec!["33511-k00".to_owned()]);
    assert!(result.output.contains("\"zips\""), "{}", result.output);
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].kind, "scas.new_document");
    assert_eq!(first.events[0].severity, Severity::Info);
    assert_eq!(first.events[0].title, "New SCAS document 33511-k00");
    assert_eq!(first.subject.as_deref(), Some("new documents"));
    assert!(first.notified);
    assert!(first.report_ok());
    assert_eq!(first_calls.len(), 1);
    assert_eq!(first_calls[0].1.as_deref(), Some("new documents"));
    assert!(first_calls[0]
        .0
        .contains("new document versions: 33511-k00"));
    assert!(first_calls[0].0.contains("New SCAS document 33511-k00"));
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    let first_cursor = first.event_cursor;

    let mut second_calls = 0_usize;
    let second = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        second_calls += 1;
        Ok(true)
    })
    .expect("second daily run");
    assert_eq!(posts.load(Ordering::SeqCst), 2);
    assert_eq!(second_calls, 0);
    assert_eq!(second.results.len(), 1);
    assert_eq!(second.results[0].status, "ok");
    assert!(second.results[0].new_documents.is_empty());
    assert!(second.events.is_empty());
    assert_eq!(second.subject, None);
    assert!(!second.notified);
    assert!(second.report_ok());
    assert!(second.event_cursor > first_cursor);

    let requests = server
        .requests
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert!(requests.iter().any(
        |(method, target)| method == "POST" && target == "/internal/v1/scas/operations/update"
    ));
    assert!(requests
        .iter()
        .any(|(method, target)| method == "GET" && target == "/internal/v1/scas/operations/7"));
}

#[test]
fn scas_watchlist_filters_unwatched_new_document_but_mails_watched() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/scas.sock");
    let posts = Arc::new(AtomicUsize::new(0));
    let posts_handler = Arc::clone(&posts);
    let _server = FakeScas::start(socket.clone(), move |method, target| {
        match (method, target) {
            ("POST", "/internal/v1/scas/operations/update") => {
                let count = posts_handler.fetch_add(1, Ordering::SeqCst);
                (202, json!({"id": 11 + count as i64}).to_string())
            }
            ("GET", "/internal/v1/scas/operations/11") => (
                200,
                scas_operation_response(
                    11,
                    json!({"zips": [{"ok": true, "existing_doc": false, "doc_id": "33999-j10"}]}),
                ),
            ),
            ("GET", "/internal/v1/scas/operations/12") => (
                200,
                scas_operation_response(
                    12,
                    json!({"zips": [{"ok": true, "existing_doc": false, "doc_id": "33511-k00"}]}),
                ),
            ),
            _ => (404, "not found".to_owned()),
        }
    });
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.peers]
scas = "{}"

[hub.watchlist]
scas = ["33.511"]

[hub.jobs.scas_update]
type = "scas"
schedule = "daily"
timeout = 5
operation = "update"
"#,
            socket.display()
        ),
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    let mut unwatched_calls = 0_usize;
    let first = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        unwatched_calls += 1;
        Ok(true)
    })
    .expect("unwatched run");
    assert_eq!(unwatched_calls, 0);
    assert_eq!(first.results[0].new_documents, vec!["33999-j10".to_owned()]);
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].kind, "scas.new_document");
    assert_eq!(first.events[0].title, "New SCAS document 33999-j10");
    assert_eq!(first.subject, None);
    assert!(!first.notified);
    assert!(first.report_ok());
    let first_cursor = first.event_cursor;

    let mut watched_calls = Vec::new();
    let second = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        watched_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("watched run");
    assert_eq!(
        second.results[0].new_documents,
        vec!["33511-k00".to_owned()]
    );
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.subject.as_deref(), Some("new documents"));
    assert!(second.notified);
    assert_eq!(watched_calls.len(), 1);
    assert!(watched_calls[0].0.contains("33511-k00"));
    assert!(second.event_cursor > first_cursor);
}

// ---------------------------------------------------------------------------
// Generated report events, kind filtering and noisy event exclusion
// ---------------------------------------------------------------------------

#[test]
fn specs_job_daily_runs_through_internal_api_and_reports_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let result = json!({"kind": "sync", "status": "ok", "documents": ["33.128"]});
    let result_string = result.to_string();
    let result_handler = result_string.clone();
    let server = FakeScas::start(socket.clone(), move |method, target| {
        match (method, target) {
            ("POST", "/internal/v1/specs/sync") => (
                202,
                json!({
                    "operation": {
                        "id": 7,
                        "kind": "specs.sync",
                        "resource": "specs.download",
                        "status": "queued",
                        "params_json": null,
                        "result": null,
                        "error": null,
                        "requested_by": null,
                        "owner_pid": null,
                        "created_at": "2026-12-23T12:00:00Z",
                        "started_at": null,
                        "finished_at": null
                    },
                    "status": {
                        "status": "running",
                        "documents": [],
                        "started": null,
                        "finished": null,
                        "output": "",
                        "error": null
                    }
                })
                .to_string(),
            ),
            ("GET", "/internal/v1/specs/operations/7") => (
                200,
                json!({
                    "id": 7,
                    "kind": "specs.sync",
                    "resource": "specs.download",
                    "status": "succeeded",
                    "params_json": null,
                    "result": result_handler,
                    "error": null,
                    "requested_by": null,
                    "owner_pid": null,
                    "created_at": "2026-12-23T12:00:00Z",
                    "started_at": "2026-12-23T12:00:01Z",
                    "finished_at": "2026-12-23T12:00:02Z"
                })
                .to_string(),
            ),
            _ => (404, "not found".to_owned()),
        }
    });
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
schedule = "daily"
timeout = 5
documents = ["33.128"]
dry_run = true
"#,
            socket.display()
        ),
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    let mut calls = Vec::new();
    let report = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("daily run");
    assert_eq!(report.results.len(), 1);
    let result = &report.results[0];
    assert_eq!(result.name, "specs_sync");
    assert_eq!(result.status, "ok");
    assert_eq!(result.output, result_string);
    assert!(result.new_documents.is_empty());
    assert!(result.error.is_none());
    assert!(report.events.is_empty());
    assert!(!report.notified);
    assert!(report.report_ok());
    assert!(calls.is_empty());
    let requests = server
        .requests
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert!(requests
        .iter()
        .any(|(method, target)| method == "POST" && target == "/internal/v1/specs/sync"));
    assert!(requests.iter().any(|(method, target)| {
        method == "GET" && target == "/internal/v1/specs/operations/7"
    }));
}

#[test]
fn generated_report_events_notify_with_changes_and_noisy_events_stay_silent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(dir.path(), &daily_command_job("printf 'ok'"));
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    let ais_event = append_event(
        &config,
        "scas.ais_report.succeeded",
        Severity::Info,
        json!({"title": "AIS report updated", "detail": "wrote report.md"}),
    );
    let mut first_calls = Vec::new();
    let first = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        first_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("report event run");
    assert_eq!(first.events.len(), 1);
    let event = &first.events[0];
    assert_eq!(event.kind, "scas.ais_report.succeeded");
    assert_eq!(event.severity, Severity::Info);
    assert_eq!(event.title, "AIS report updated");
    assert_eq!(event.detail, "wrote report.md");
    assert_eq!(event.created_at, expected_ts(ais_event.created_at));
    assert_eq!(first.subject.as_deref(), Some("changes"));
    assert!(first.notified);
    assert_eq!(first_calls.len(), 1);
    assert_eq!(first_calls[0].1.as_deref(), Some("changes"));
    assert!(
        first_calls[0].0.contains("quick: ok"),
        "{}",
        first_calls[0].0
    );
    assert!(first_calls[0].0.contains("\n\nChanges:\n- "));
    assert!(first_calls[0].0.contains("AIS report updated"));
    assert!(first_calls[0].0.contains("wrote report.md"));
    assert!(first.report_ok());
    let cursor1 = first.event_cursor;

    append_event(
        &config,
        "operation.failed",
        Severity::Error,
        json!({"title": "Operation failed"}),
    );
    append_event(
        &config,
        "scas.update.succeeded",
        Severity::Info,
        json!({"title": "SCAS update succeeded"}),
    );
    append_event(
        &config,
        "scas.ingest.succeeded",
        Severity::Info,
        json!({"title": "SCAS ingest succeeded"}),
    );
    append_event(
        &config,
        "scas.etsi.succeeded",
        Severity::Info,
        json!({"title": "SCAS ETSI succeeded"}),
    );
    append_event(
        &config,
        "specs.fetch.succeeded",
        Severity::Info,
        json!({"title": "Specs fetched"}),
    );

    let mut noisy_calls = 0_usize;
    let second = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        noisy_calls += 1;
        Ok(true)
    })
    .expect("noisy run");
    assert_eq!(noisy_calls, 0);
    assert!(second.events.is_empty());
    assert_eq!(second.subject, None);
    assert!(!second.notified);
    assert!(second.report_ok());
    assert!(second.event_cursor > cursor1);
    let cursor2 = second.event_cursor;

    append_event(
        &config,
        "stats.run.completed",
        Severity::Info,
        json!({"title": "Stats run done", "detail": "7 charts"}),
    );
    append_event(
        &config,
        "scas.report.succeeded",
        Severity::Info,
        json!({"title": "SCAS report done", "detail": "report.json"}),
    );
    let mut report_calls = Vec::new();
    let third = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        report_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("generated report run");
    assert_eq!(third.events.len(), 2);
    assert_eq!(third.events[0].kind, "stats.run.completed");
    assert_eq!(third.events[1].kind, "scas.report.succeeded");
    assert_eq!(third.subject.as_deref(), Some("changes"));
    assert!(third.notified);
    assert_eq!(report_calls.len(), 1);
    assert!(report_calls[0].0.contains("Stats run done"));
    assert!(report_calls[0].0.contains("SCAS report done"));
    assert!(third.event_cursor > cursor2);
}

#[test]
fn watchlist_kinds_filters_report_events_and_matches_catalog_update() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.watchlist]
kinds = ["spec.catalog_updated"]
{}"#,
            daily_command_job("printf 'ok'")
        ),
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    append_event(
        &config,
        "stats.run.completed",
        Severity::Info,
        json!({"title": "Stats run done"}),
    );
    let mut filtered_calls = 0_usize;
    let filtered = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        filtered_calls += 1;
        Ok(true)
    })
    .expect("filtered run");
    assert_eq!(filtered_calls, 0);
    assert_eq!(filtered.events.len(), 1);
    assert_eq!(filtered.events[0].kind, "stats.run.completed");
    assert_eq!(filtered.subject, None);
    assert!(!filtered.notified);

    append_event(
        &config,
        "spec.catalog_updated",
        Severity::Info,
        json!({
            "title": "Spec catalog updated",
            "detail": "Catalog generated at 2026-02-02T00:00:00Z"
        }),
    );
    let mut matching_calls = Vec::new();
    let matching = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        matching_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("matching run");
    assert_eq!(matching.events.len(), 1);
    assert_eq!(matching.events[0].kind, "spec.catalog_updated");
    assert_eq!(matching.subject.as_deref(), Some("changes"));
    assert!(matching.notified);
    assert_eq!(matching_calls.len(), 1);
    assert!(matching_calls[0].0.contains("Spec catalog updated"));
    assert!(matching_calls[0]
        .0
        .contains("Catalog generated at 2026-02-02T00:00:00Z"));
}

// ---------------------------------------------------------------------------
// Mail disabled, mail errors/retry, and pull errors
// ---------------------------------------------------------------------------

#[test]
fn disabled_mail_returns_ok_false_without_error_and_advances_cursor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(dir.path(), &daily_command_job("printf 'ok'"));
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    append_event(
        &config,
        "spec.new_pdf",
        Severity::Info,
        json!({"filename": "33129-g00.pdf", "title": "New spec PDF 33129-g00.pdf"}),
    );
    let mut calls = Vec::new();
    let report = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(false)
    })
    .expect("run daily");
    assert_eq!(calls.len(), 1);
    assert_eq!(report.subject.as_deref(), Some("new documents"));
    assert!(!report.notified);
    assert_eq!(report.mail_error, None);
    assert!(report.report_ok());
    assert!(report.event_cursor > 0);
    assert_eq!(
        daily_event_cursor(&runtime).expect("cursor"),
        report.event_cursor
    );

    let mut second_calls = 0_usize;
    let second = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        second_calls += 1;
        Ok(true)
    })
    .expect("second run");
    assert_eq!(second_calls, 0);
    assert_eq!(second.subject, None);
    assert!(!second.notified);
    assert!(second.events.is_empty());
}

#[test]
fn mail_error_keeps_previous_cursor_and_next_run_retries_same_event() {
    let dir = tempfile::tempdir().expect("tempdir");
    let secret_path = dir.path().join("smtp.pass");
    let secret = "daily-test-smtp-secret-value";
    fs::write(&secret_path, format!("{secret}\n")).expect("write smtp secret");
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.notify]
enabled = true
host = "smtp.invalid"
port = 25
username = "hub"
password_file = "{}"
recipients = ["ops@example.com"]
{}"#,
            secret_path.display(),
            daily_command_job("printf 'ok'")
        ),
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");

    append_event(
        &config,
        "spec.new_pdf",
        Severity::Info,
        json!({"filename": "33128-g00.pdf", "title": "New spec PDF 33128-g00.pdf"}),
    );
    let mut failed_calls = 0_usize;
    let failed = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        failed_calls += 1;
        Err(NotifyError::Config(format!(
            "smtp rejected {}",
            "x".repeat(MAX_DAILY_ERROR_BYTES * 2)
        )))
    })
    .expect("run daily with mail error");
    assert_eq!(failed_calls, 1);
    assert_eq!(failed.subject.as_deref(), Some("new documents"));
    assert!(!failed.notified);
    assert!(!failed.failed);
    assert!(!failed.report_ok());
    let mail_error = failed.mail_error.as_deref().expect("mail error");
    assert!(mail_error.contains("smtp rejected"), "{mail_error}");
    assert!(mail_error.len() <= MAX_DAILY_ERROR_BYTES);
    assert!(!mail_error.contains(secret));
    assert_eq!(failed.event_cursor, 0);
    assert_eq!(daily_event_cursor(&runtime).expect("cursor"), 0);
    assert_eq!(failed.events.len(), 1);
    assert_eq!(failed.events[0].kind, "spec.new_pdf");
    let stored = last_daily_report(&runtime)
        .expect("stored report")
        .expect("present");
    assert_eq!(stored, failed);
    assert!(!stored
        .mail_error
        .as_deref()
        .unwrap_or_default()
        .contains(secret));

    let mut retry_calls = Vec::new();
    let retried = run_daily_with(&config, Arc::clone(&runtime), now, |_, body, subject| {
        retry_calls.push((body.to_owned(), subject.map(str::to_owned)));
        Ok(true)
    })
    .expect("retry run");
    assert_eq!(retry_calls.len(), 1);
    assert_eq!(retried.subject.as_deref(), Some("new documents"));
    assert!(retried.notified);
    assert_eq!(retried.mail_error, None);
    assert!(retried.report_ok());
    assert_eq!(retried.events.len(), 1);
    assert_eq!(retried.events[0].kind, "spec.new_pdf");
    assert!(retry_calls[0].0.contains("New spec PDF 33128-g00.pdf"));
    assert!(retried.event_cursor > 0);
    assert_eq!(
        daily_event_cursor(&runtime).expect("cursor"),
        retried.event_cursor
    );
    assert_eq!(
        last_daily_report(&runtime).expect("latest report"),
        Some(retried)
    );
}

#[test]
fn pull_errors_are_recorded_but_do_not_fail_the_daily_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_socket = dir.path().join("run/missing.sock");
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.peers]
broken = "{}"
{}"#,
            missing_socket.display(),
            daily_command_job("printf 'still ok'")
        ),
    );
    let runtime = open_runtime(&config);
    let now = at("2026-12-23T12:00:00Z");
    let mut calls = 0_usize;
    let report = run_daily_with(&config, Arc::clone(&runtime), now, |_, _, _| {
        calls += 1;
        Ok(true)
    })
    .expect("run daily with pull error");
    assert_eq!(calls, 0);
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].status, "ok");
    assert_eq!(report.results[0].output, "still ok");
    assert_eq!(report.pull_errors.len(), 1);
    assert!(
        report.pull_errors[0].contains("broken"),
        "{:?}",
        report.pull_errors
    );
    assert!(report.pull_errors[0].len() <= MAX_DAILY_ERROR_BYTES);
    assert!(!report.failed);
    assert!(report.report_ok());
    assert!(!report.notified);
    assert_eq!(report.subject, None);
    assert_eq!(last_daily_report(&runtime).expect("report"), Some(report));
}

#[test]
fn daily_job_result_serialization_defaults_and_report_ok_helper() {
    let minimal: DailyJobResult =
        serde_json::from_str(r#"{"name":"x","status":"busy"}"#).expect("minimal job result");
    assert_eq!(minimal.output, "");
    assert!(minimal.new_documents.is_empty());
    assert_eq!(minimal.error, None);

    let report: DailyReport =
        serde_json::from_str(r#"{"ran_at":"2026-12-23T12:00:00Z"}"#).expect("minimal report");
    assert!(report.report_ok());
    let mut failed = report.clone();
    failed.results.push(DailyJobResult {
        name: "x".to_owned(),
        status: "failed".to_owned(),
        started: None,
        finished: None,
        duration_s: None,
        output: String::new(),
        error: Some("boom".to_owned()),
        new_documents: Vec::new(),
    });
    assert!(
        !failed.report_ok(),
        "failed result status makes report not ok"
    );
    failed.failed = true;
    assert!(!failed.report_ok());

    let mut mail_failed = report;
    mail_failed.mail_error = Some("smtp".to_owned());
    assert!(!mail_failed.report_ok());

    let json = serde_json::to_string(&DailyJobResult {
        name: "x".to_owned(),
        status: "ok".to_owned(),
        started: None,
        finished: None,
        duration_s: None,
        output: String::new(),
        error: None,
        new_documents: Vec::new(),
    })
    .expect("serialize job result");
    assert_eq!(
        json,
        r#"{"name":"x","status":"ok","output":"","new_documents":[]}"#
    );
}
