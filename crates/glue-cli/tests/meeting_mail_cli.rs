//! Offline integration tests for `glue meeting mail ...` (S7-24).
//!
//! Every test drives the real `glue` binary against a small blocking HTTP/1.1
//! fake supervisor listening on a temporary Unix socket. No network, real
//! supervisor state, mailboxes or credentials are used.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fake supervisor HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json_body(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "request body was not JSON ({error}): {:?}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

#[derive(Debug, Clone)]
struct FakeResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl FakeResponse {
    fn json(status: u16, value: Value) -> Self {
        let reason = match status {
            200 => "OK",
            201 => "Created",
            400 => "Bad Request",
            404 => "Not Found",
            409 => "Conflict",
            413 => "Payload Too Large",
            422 => "Unprocessable Entity",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Status",
        };
        Self {
            status,
            reason,
            content_type: "application/json",
            body: serde_json::to_vec(&value).expect("serialize fake response"),
        }
    }

    fn raw(status: u16, content_type: &'static str, body: &str) -> Self {
        let reason = match status {
            200 => "OK",
            500 => "Internal Server Error",
            _ => "Status",
        };
        Self {
            status,
            reason,
            content_type,
            body: body.as_bytes().to_vec(),
        }
    }
}

struct FakeSupervisor {
    _dir: TempDir,
    socket: PathBuf,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    responses: Arc<Mutex<VecDeque<FakeResponse>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeSupervisor {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("supervisor.sock");
        let listener = UnixListener::bind(&socket).expect("bind fake supervisor socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responses = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_responses = Arc::clone(&responses);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        match read_request(&mut stream) {
                            Ok(request) => {
                                thread_requests.lock().unwrap().push(request);
                                let response = thread_responses
                                    .lock()
                                    .unwrap()
                                    .pop_front()
                                    .unwrap_or_else(|| {
                                        FakeResponse::json(
                                            500,
                                            json!({
                                                "error": "unexpected_request",
                                                "message": "fake supervisor has no queued response",
                                            }),
                                        )
                                    });
                                let _ = write_response(&mut stream, &response);
                            }
                            Err(_) => {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            _dir: dir,
            socket,
            requests,
            responses,
            stop,
            handle: Some(handle),
        }
    }

    fn socket(&self) -> &Path {
        &self.socket
    }

    fn socket_text(&self) -> String {
        self.socket.to_string_lossy().into_owned()
    }

    fn respond(&self, response: FakeResponse) {
        self.responses.lock().unwrap().push_back(response);
    }

    fn respond_json(&self, status: u16, value: Value) {
        self.respond(FakeResponse::json(status, value));
    }

    fn take_requests(&self) -> Vec<RecordedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for FakeSupervisor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(stream: &mut UnixStream) -> io::Result<RecordedRequest> {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before request headers",
            ));
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(index) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
        if raw.len() > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_owned();
        let value = value.trim().to_owned();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(content_length);
    Ok(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_response(stream: &mut UnixStream, response: &FakeResponse) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        response.reason,
        response.content_type,
        response.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

// ---------------------------------------------------------------------------
// Process and fixture helpers
// ---------------------------------------------------------------------------

fn run_owned(args: Vec<String>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(&args)
        .output()
        .expect("run glue")
}

fn run(items: &[&str]) -> Output {
    run_owned(items.iter().map(|item| (*item).to_owned()).collect())
}

fn success_stdout(output: &Output, label: &str) -> String {
    assert!(
        output.status.success(),
        "{label} failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn failure_code(output: &Output, expected: i32, label: &str) -> (String, String) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{label} exited with unexpected code\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn write_supervisor_config(dir: &Path, socket: &Path) -> PathBuf {
    fs::create_dir_all(dir).expect("create config dir");
    let path = dir.join("supervisor.toml");
    let state_dir = dir.join("state");
    fs::write(
        &path,
        format!(
            "role = \"meetings-supervisor\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            state_dir.display(),
            socket.display()
        ),
    )
    .expect("write supervisor config");
    path
}

fn source(name: &str, enabled: bool, last_error: Option<&str>) -> Value {
    json!({
        "name": name,
        "kind": "mbox",
        "path": format!("/srv/glue/mail/{name}.mbox"),
        "enabled": enabled,
        "created_at": "2026-12-22T00:00:00Z",
        "updated_at": "2026-12-22T00:01:00Z",
        "last_scan_at": "2026-12-22T00:02:00Z",
        "last_success_at": if last_error.is_none() { Some("2026-12-22T00:02:00Z") } else { None },
        "last_error": last_error,
        "config_revision": 2,
    })
}

fn storage() -> Value {
    json!({
        "messages": 12,
        "tags": 7,
        "occurrences": 15,
        "raw_blobs": 12,
        "body_blobs": 10,
        "raw_bytes": 1000,
        "body_bytes": 500,
        "total_blob_bytes": 1600,
        "sources": 2,
        "source_files": 3,
    })
}

fn message(seq: i64) -> Value {
    json!({
        "seq": seq,
        "raw_sha256": "a".repeat(64),
        "body_sha256": "b".repeat(64),
        "message_id": "<id@example.test>",
        "subject": "SA3#130 Synthetic subject",
        "normalized_subject": "sa3#130 synthetic subject",
        "from_addr": "sender@example.test",
        "to_addrs": "list@example.test",
        "cc_addrs": null,
        "date_utc": "2026-12-21T12:00:00Z",
        "references": [],
        "in_reply_to": null,
        "parse_status": "parsed",
        "size_bytes": 321,
        "ingested_at": "2026-12-22T00:02:00Z",
    })
}

fn tag() -> Value {
    json!({
        "raw_sha256": "a".repeat(64),
        "tag_raw": "SA3#130",
        "tag_norm": "SA3#130",
        "ordinal": 0,
        "is_first": true,
    })
}

fn occurrence(seq: i64) -> Value {
    json!({
        "seq": seq,
        "raw_sha256": "a".repeat(64),
        "source_name": "primary",
        "file_key": "inbox.mbox",
        "message_key": "<id@example.test>",
        "discovered_at": "2026-12-22T00:02:00Z",
    })
}

fn health_body() -> Value {
    json!({
        "status": "degraded",
        "healthy": false,
        "degraded_reasons": ["source primary scan failed"],
        "warnings": ["synthetic warning"],
        "health_errors": [],
        "store_dir": "/srv/glue/meetings/mail",
        "scan_interval_secs": 300,
        "worker_running": true,
        "config_revision": "rev-2",
        "sources_total": 2,
        "sources_enabled": 1,
        "failing_sources": ["primary"],
        "sources": [],
        "storage": storage(),
        "blob_health": {
            "contents_verified": false,
            "referenced_raw": 12,
            "referenced_body": 10,
            "missing": 1,
            "corrupt": null,
            "unreferenced": 2,
            "unreferenced_bytes": 30,
            "stored_files": 22,
            "stored_bytes": 1600,
        },
        "last_verification": {
            "verified_at": "2026-12-22T00:03:00Z",
            "healthy": false,
            "referenced_raw": 12,
            "referenced_body": 10,
            "missing": 1,
            "corrupt": 0,
            "unreferenced": 2,
            "stored_files": 22,
            "stored_bytes": 1600,
        },
        "last_verification_error": null,
        "last_reload_at": "2026-12-22T00:01:00Z",
        "last_reload_changed": true,
        "last_reload_error": null,
        "last_cycle_at": "2026-12-22T00:02:00Z",
        "last_cycle_finished_at": "2026-12-22T00:02:30Z",
        "last_cycle_success": false,
        "last_cycle_error": "primary failed",
        "checked_at": "2026-12-22T00:04:00Z",
    })
}

fn reload_body() -> Value {
    json!({
        "changed": true,
        "previous_revision": "rev-1",
        "current_revision": "rev-2",
        "sources": [source("primary", true, None)],
        "source_count": 1,
        "enabled_count": 1,
        "reloaded_at": "2026-12-22T00:01:00Z",
    })
}

fn scan_all_body() -> Value {
    json!({
        "mode": "all",
        "cycle": {
            "started_at": "2026-12-22T00:02:00Z",
            "finished_at": "2026-12-22T00:02:30Z",
            "reload": reload_body(),
            "ingest": {
                "results": [],
                "sources_processed": 2,
                "sources_succeeded": 1,
                "sources_failed": 1,
                "examined": 5,
                "new_messages": 3,
                "deduplicated_messages": 2,
                "occurrences_added": 4,
                "tags_indexed": 2,
                "recovered_messages": 0,
                "skipped_messages": 0,
                "warning_count": 1,
                "error_count": 1,
                "warnings": ["synthetic scan warning"],
                "errors": ["synthetic scan error"],
                "all_succeeded": false,
            },
            "success": false,
            "error": "one source failed",
        },
    })
}

fn scan_source_body() -> Value {
    json!({
        "mode": "source",
        "source": {
            "source_name": "primary",
            "kind": "mbox",
            "path": "/srv/glue/mail/primary.mbox",
            "config_revision": 2,
            "examined": 4,
            "messages_seen": 4,
            "new_messages": 2,
            "deduplicated_messages": 2,
            "occurrences_added": 3,
            "tags_indexed": 1,
            "recovered_messages": 0,
            "skipped_messages": 0,
            "deferred_partial_messages": 0,
            "unchanged_files": 1,
            "reset_files": [],
            "reset_file_count": 0,
            "warnings": ["synthetic source warning"],
            "warning_count": 1,
            "errors": [],
            "error_count": 0,
            "cursor_updated": true,
            "success": true,
        },
    })
}

fn prune_body(dry_run: bool) -> Value {
    json!({
        "dry_run": dry_run,
        "cutoff": "2026-01-01T00:00:00Z",
        "messages_deleted": 4,
        "tags_deleted": 3,
        "occurrences_deleted": 5,
        "blobs_deleted": 7,
        "bytes_freed": 2048,
        "invalid_timestamps_retained": 1,
        "blob_errors": ["synthetic blob warning"],
        "remaining_storage": storage(),
        "storage_error": null,
        "completed_at": "2026-12-22T00:05:00Z",
    })
}

fn prune_orphans_body(dry_run: bool) -> Value {
    json!({
        "dry_run": dry_run,
        "blobs_deleted": 2,
        "bytes_freed": 512,
        "blob_errors": ["synthetic orphan warning"],
        "remaining_storage": storage(),
        "storage_error": null,
        "completed_at": "2026-12-22T00:06:00Z",
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn mail_health_and_source_commands_use_exact_routes_and_output() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    // health --json and human.
    let health = health_body();
    fake.respond_json(200, health.clone());
    let out = run(&["meeting", "mail", "health", "--socket", &socket, "--json"]);
    let stdout = success_stdout(&out, "mail health json");
    let parsed: Value = serde_json::from_str(&stdout).expect("health JSON parseable");
    assert_eq!(parsed, health);
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/health");
    assert!(requests[0].body.is_empty());

    fake.respond_json(200, health);
    let out = run(&["meeting", "mail", "health", "--socket", &socket]);
    let stdout = success_stdout(&out, "mail health human");
    assert!(
        stdout.contains("mail health: status=degraded healthy=false"),
        "{stdout}"
    );
    assert!(
        stdout.contains("degraded: source primary scan failed"),
        "{stdout}"
    );
    assert!(stdout.contains("warning: synthetic warning"), "{stdout}");
    assert!(
        stdout.contains("storage: messages=12 tags=7 occurrences=15 raw_blobs=12 body_blobs=10 raw_bytes=1000 body_bytes=500 total_blob_bytes=1600 sources=2 source_files=3"),
        "{stdout}"
    );
    assert!(
        stdout.contains("sources: total=2 enabled=1 failing=primary config_revision=rev-2"),
        "{stdout}"
    );
    assert!(stdout.contains("worker_running=true"), "{stdout}");
    assert!(
        stdout.contains("last_cycle: at=2026-12-22T00:02:00Z finished=2026-12-22T00:02:30Z success=false error=primary failed"),
        "{stdout}"
    );
    assert!(
        stdout.contains("last_reload: at=2026-12-22T00:01:00Z changed=true error=-"),
        "{stdout}"
    );
    assert!(
        stdout.contains("verification: healthy=false verified_at=2026-12-22T00:03:00Z missing=1 corrupt=0 unreferenced=2 stored_files=22 stored_bytes=1600"),
        "{stdout}"
    );
    assert!(fake.take_requests().len() == 1);

    // sources list --json and human.
    let list = json!({
        "sources": [
            source("primary", true, Some("scan failed")),
            source("secondary", false, None),
        ],
        "count": 2,
        "config_revision": "rev-2",
        "reloaded_at": "2026-12-22T00:01:00Z",
    });
    fake.respond_json(200, list.clone());
    let out = run(&[
        "meeting", "mail", "sources", "list", "--socket", &socket, "--json",
    ]);
    let stdout = success_stdout(&out, "sources list json");
    let parsed: Value = serde_json::from_str(&stdout).expect("sources list JSON parseable");
    assert_eq!(parsed, list);
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/sources");

    fake.respond_json(200, list);
    let out = run(&["meeting", "mail", "sources", "list", "--socket", &socket]);
    let stdout = success_stdout(&out, "sources list human");
    assert!(
        stdout.contains("2 source(s) config_revision=rev-2 reloaded_at=2026-12-22T00:01:00Z"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "name=primary kind=mbox path=/srv/glue/mail/primary.mbox enabled=true health=failing"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("last_scan=2026-12-22T00:02:00Z"),
        "{stdout}"
    );
    assert!(stdout.contains("last_success=-"), "{stdout}");
    assert!(stdout.contains("error=scan failed"), "{stdout}");
    assert!(stdout.contains("revision=2"), "{stdout}");
    assert!(
        stdout.contains("name=secondary kind=mbox path=/srv/glue/mail/secondary.mbox enabled=false health=healthy"),
        "{stdout}"
    );
    assert!(
        stdout.contains("last_success=2026-12-22T00:02:00Z"),
        "{stdout}"
    );
    assert!(fake.take_requests().len() == 1);

    // sources show.
    let primary = source("primary", true, None);
    fake.respond_json(200, primary.clone());
    let out = run(&[
        "meeting", "mail", "sources", "show", "primary", "--socket", &socket,
    ]);
    let stdout = success_stdout(&out, "sources show");
    assert!(stdout.contains("source: name=primary"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/sources/primary"
    );

    // sources add with --disabled and JSON output.
    fake.respond_json(201, primary.clone());
    let out = run(&[
        "meeting",
        "mail",
        "sources",
        "add",
        "primary",
        "--kind",
        "mbox",
        "--path",
        "/srv/glue/mail/primary.mbox",
        "--disabled",
        "--socket",
        &socket,
        "--json",
    ]);
    let stdout = success_stdout(&out, "sources add json");
    let parsed: Value = serde_json::from_str(&stdout).expect("source add JSON parseable");
    assert_eq!(parsed, primary);
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/sources");
    assert_eq!(requests[0].header("Content-Type"), Some("application/json"));
    assert_eq!(
        requests[0].json_body(),
        json!({
            "name": "primary",
            "kind": "mbox",
            "path": "/srv/glue/mail/primary.mbox",
            "enabled": false,
        })
    );

    // sources add defaults enabled=true and prints a human line.
    fake.respond_json(201, primary.clone());
    let out = run(&[
        "meeting",
        "mail",
        "sources",
        "add",
        "primary",
        "--kind",
        "eml",
        "--path",
        "/srv/glue/mail/tree",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "sources add human");
    assert!(stdout.contains("added source: name=primary"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].json_body(),
        json!({
            "name": "primary",
            "kind": "eml",
            "path": "/srv/glue/mail/tree",
            "enabled": true,
        })
    );

    // sources edit partial body: path only, kind+enable, disable only.
    let edited = source("primary", false, None);
    fake.respond_json(200, edited.clone());
    let out = run(&[
        "meeting",
        "mail",
        "sources",
        "edit",
        "primary",
        "--path",
        "/srv/glue/mail/new.mbox",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "sources edit path");
    assert!(stdout.contains("edited source: name=primary"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "PATCH");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/sources/primary"
    );
    assert_eq!(
        requests[0].json_body(),
        json!({"path": "/srv/glue/mail/new.mbox"})
    );

    fake.respond_json(200, edited.clone());
    let out = run(&[
        "meeting",
        "mail",
        "sources",
        "edit",
        "primary",
        "--kind",
        "thunderbird",
        "--disable",
        "--socket",
        &socket,
    ]);
    success_stdout(&out, "sources edit kind+disable");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].json_body(),
        json!({"kind": "thunderbird", "enabled": false})
    );

    fake.respond_json(200, edited);
    let out = run(&[
        "meeting", "mail", "sources", "edit", "primary", "--enable", "--socket", &socket, "--json",
    ]);
    let stdout = success_stdout(&out, "sources edit enable json");
    let parsed: Value = serde_json::from_str(&stdout).expect("source edit JSON parseable");
    assert_eq!(parsed["name"], json!("primary"));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].json_body(), json!({"enabled": true}));

    // sources edit rejects no changes and conflicting enable flags locally.
    let out = run(&[
        "meeting", "mail", "sources", "edit", "primary", "--socket", &socket,
    ]);
    let (_, stderr) = failure_code(&out, 2, "sources edit no changes");
    assert!(stderr.contains("edit requires"), "{stderr}");
    let out = run(&[
        "meeting",
        "mail",
        "sources",
        "edit",
        "primary",
        "--enable",
        "--disable",
        "--socket",
        &socket,
    ]);
    let (_, stderr) = failure_code(&out, 2, "sources edit conflict");
    assert!(stderr.contains("conflict"), "{stderr}");
    assert!(fake.take_requests().is_empty());

    // sources delete prints central retention note; JSON stays response-only.
    let deleted = source("primary", true, None);
    fake.respond_json(200, deleted.clone());
    let out = run(&[
        "meeting", "mail", "sources", "delete", "primary", "--socket", &socket,
    ]);
    let stdout = success_stdout(&out, "sources delete");
    assert!(stdout.contains("deleted source: name=primary"), "{stdout}");
    assert!(
        stdout.contains("central messages") && stdout.contains("cursors are retained"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/sources/primary"
    );
    assert!(requests[0].body.is_empty());

    fake.respond_json(200, deleted.clone());
    let out = run(&[
        "meeting", "mail", "sources", "delete", "primary", "--socket", &socket, "--json",
    ]);
    let stdout = success_stdout(&out, "sources delete json");
    let parsed: Value = serde_json::from_str(&stdout).expect("source delete JSON parseable");
    assert_eq!(parsed, deleted);
    assert_eq!(fake.take_requests().len(), 1);
}

#[test]
fn mail_reload_scan_files_messages_show_and_occurrences() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    // reload human and JSON.
    let reload = reload_body();
    fake.respond_json(200, reload.clone());
    let out = run(&["meeting", "mail", "reload", "--socket", &socket]);
    let stdout = success_stdout(&out, "mail reload");
    assert!(
        stdout.contains(
            "reload: changed=true previous_revision=rev-1 current_revision=rev-2 sources=1 enabled=1 at=2026-12-22T00:01:00Z"
        ),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/reload");
    assert!(requests[0].body.is_empty());

    fake.respond_json(200, reload);
    let out = run(&["meeting", "mail", "reload", "--socket", &socket, "--json"]);
    let stdout = success_stdout(&out, "mail reload json");
    let parsed: Value = serde_json::from_str(&stdout).expect("reload JSON parseable");
    assert_eq!(parsed["current_revision"], json!("rev-2"));
    assert_eq!(fake.take_requests().len(), 1);

    // scan all.
    let scan_all = scan_all_body();
    fake.respond_json(200, scan_all.clone());
    let out = run(&["meeting", "mail", "scan", "--socket", &socket]);
    let stdout = success_stdout(&out, "mail scan all");
    assert!(stdout.contains("scan: mode=all"), "{stdout}");
    assert!(
        stdout.contains("cycle: success=false started_at=2026-12-22T00:02:00Z"),
        "{stdout}"
    );
    assert!(
        stdout.contains("ingest: sources_processed=2 succeeded=1 failed=1 examined=5 new_messages=3 deduplicated=2 occurrences_added=4 tags_indexed=2"),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning: synthetic scan warning"),
        "{stdout}"
    );
    assert!(stdout.contains("error: synthetic scan error"), "{stdout}");
    assert!(
        stdout.contains("cycle_error: one source failed"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/scan");
    assert!(requests[0].body.is_empty());

    // scan named source uses query.
    fake.respond_json(200, scan_source_body());
    let out = run(&[
        "meeting", "mail", "scan", "--source", "primary", "--socket", &socket, "--json",
    ]);
    let stdout = success_stdout(&out, "mail scan source json");
    let parsed: Value = serde_json::from_str(&stdout).expect("scan JSON parseable");
    assert_eq!(parsed["mode"], json!("source"));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/scan?source=primary"
    );
    assert!(requests[0].body.is_empty());

    fake.respond_json(200, scan_source_body());
    let out = run(&[
        "meeting", "mail", "scan", "--source", "primary", "--socket", &socket,
    ]);
    let stdout = success_stdout(&out, "mail scan source human");
    assert!(stdout.contains("scan: mode=source"), "{stdout}");
    assert!(
        stdout.contains("source: name=primary kind=mbox path=/srv/glue/mail/primary.mbox success=true examined=4 messages_seen=4 new_messages=2"),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning: synthetic source warning"),
        "{stdout}"
    );
    assert_eq!(fake.take_requests().len(), 1);

    // files with and without limit.
    let files_body = json!({
        "source": "primary",
        "files": [
            {
                "source_name": "primary",
                "file_key": "inbox.mbox",
                "inode": 42,
                "size_bytes": 9000,
                "mtime_ns": 123,
                "prefix_sha256": "c".repeat(64),
                "last_complete_offset": 4000,
                "status": "ok",
                "error": null,
                "updated_at": "2026-12-22T00:02:00Z",
            },
            {
                "source_name": "primary",
                "file_key": "broken.mbox",
                "inode": null,
                "size_bytes": null,
                "mtime_ns": null,
                "prefix_sha256": null,
                "last_complete_offset": 0,
                "status": "error",
                "error": "synthetic read failure",
                "updated_at": "2026-12-22T00:02:00Z",
            },
        ],
        "count": 2,
        "total": 5,
        "limit": 25,
        "truncated": true,
    });
    fake.respond_json(200, files_body.clone());
    let out = run(&[
        "meeting", "mail", "files", "primary", "--limit", "25", "--socket", &socket,
    ]);
    let stdout = success_stdout(&out, "mail files human");
    assert!(
        stdout.contains("source=primary count=2 total=5 limit=25 truncated=true"),
        "{stdout}"
    );
    assert!(
        stdout.contains("file_key=inbox.mbox status=ok offset=4000 size=9000 inode=42"),
        "{stdout}"
    );
    assert!(stdout.contains("error=synthetic read failure"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/sources/primary/files?limit=25"
    );

    fake.respond_json(200, files_body);
    let out = run(&[
        "meeting", "mail", "files", "primary", "--socket", &socket, "--json",
    ]);
    let stdout = success_stdout(&out, "mail files json");
    let parsed: Value = serde_json::from_str(&stdout).expect("files JSON parseable");
    assert_eq!(parsed["count"], json!(2));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/sources/primary/files"
    );

    // messages with all filters (query encoding).
    let messages_body = json!({
        "messages": [
            {"message": message(7), "tags": [tag()]},
        ],
        "count": 1,
        "limit": 5,
        "after_seq": 6,
        "next_after_seq": 7,
        "has_more": true,
    });
    fake.respond_json(200, messages_body.clone());
    let out = run(&[
        "meeting",
        "mail",
        "messages",
        "--after-seq",
        "6",
        "--limit",
        "5",
        "--source",
        "primary",
        "--tag",
        "SA3#130",
        "--parse-status",
        "parsed",
        "--message-id",
        "<id@example.test>",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "mail messages human");
    assert!(
        stdout.contains("messages: count=1 limit=5 after_seq=6 next_after_seq=7 has_more=true"),
        "{stdout}"
    );
    assert!(
        stdout.contains("seq=7 status=parsed size_bytes=321 date=2026-12-21T12:00:00Z"),
        "{stdout}"
    );
    assert!(
        stdout.contains("subject=\"SA3#130 Synthetic subject\""),
        "{stdout}"
    );
    assert!(
        stdout.contains("message_id=\"<id@example.test>\""),
        "{stdout}"
    );
    assert!(stdout.contains("tags=SA3#130"), "{stdout}");
    assert!(!stdout.contains("raw_sha256"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/messages?after_seq=6&limit=5&source=primary&tag=SA3%23130&parse_status=parsed&message_id=%3Cid%40example.test%3E"
    );
    assert!(requests[0].body.is_empty());

    fake.respond_json(200, messages_body);
    let out = run(&["meeting", "mail", "messages", "--socket", &socket, "--json"]);
    let stdout = success_stdout(&out, "mail messages json");
    let parsed: Value = serde_json::from_str(&stdout).expect("messages JSON parseable");
    assert_eq!(parsed["count"], json!(1));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/messages");

    // show message detail.
    let detail = json!({
        "message": message(7),
        "tags": [tag()],
        "occurrences": [occurrence(11)],
    });
    fake.respond_json(200, detail.clone());
    let out = run(&["meeting", "mail", "show", "7", "--socket", &socket]);
    let stdout = success_stdout(&out, "mail show human");
    assert!(stdout.contains("message: seq=7 status=parsed"), "{stdout}");
    assert!(stdout.contains("message_meta: raw_sha256="), "{stdout}");
    assert!(
        stdout.contains("tag: tag_norm=SA3#130 tag_raw=\"SA3#130\" ordinal=0 first=true"),
        "{stdout}"
    );
    assert!(
        stdout.contains("occurrence: seq=11 source=primary file_key=inbox.mbox"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/messages/7");

    fake.respond_json(200, detail);
    let out = run(&[
        "meeting", "mail", "show", "7", "--socket", &socket, "--json",
    ]);
    let stdout = success_stdout(&out, "mail show json");
    let parsed: Value = serde_json::from_str(&stdout).expect("message detail JSON parseable");
    assert_eq!(parsed["message"]["seq"], json!(7));
    assert_eq!(fake.take_requests().len(), 1);

    // occurrences with filters.
    let occurrences_body = json!({
        "occurrences": [
            {"occurrence": occurrence(11), "message": message(7)},
        ],
        "count": 1,
        "limit": 2,
        "after": 4,
        "next_after": 11,
        "has_more": false,
    });
    fake.respond_json(200, occurrences_body.clone());
    let out = run(&[
        "meeting",
        "mail",
        "occurrences",
        "SA3#130",
        "--after",
        "4",
        "--limit",
        "2",
        "--first-only",
        "--source",
        "primary",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "mail occurrences human");
    assert!(
        stdout.contains("occurrences: count=1 limit=2 after=4 next_after=11 has_more=false"),
        "{stdout}"
    );
    assert!(
        stdout.contains("occurrence seq=11 source=primary file_key=inbox.mbox"),
        "{stdout}"
    );
    assert!(stdout.contains("message_seq=7 status=parsed"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&after=4&limit=2&first_only=true&source=primary"
    );

    fake.respond_json(200, occurrences_body);
    let out = run(&[
        "meeting",
        "mail",
        "occurrences",
        "SA3#130",
        "--socket",
        &socket,
        "--json",
    ]);
    let stdout = success_stdout(&out, "mail occurrences json");
    let parsed: Value = serde_json::from_str(&stdout).expect("occurrences JSON parseable");
    assert_eq!(parsed["next_after"], json!(11));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130"
    );
}

#[test]
fn mail_verify_prune_orphans_and_worker_control() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    // verify.
    let verify_body = json!({
        "verified_at": "2026-12-22T00:07:00Z",
        "healthy": false,
        "storage": storage(),
        "verification": {
            "referenced_raw": 12,
            "referenced_body": 10,
            "missing": ["d".repeat(64)],
            "corrupt": ["e".repeat(64)],
            "unreferenced": ["f".repeat(64)],
            "stored_files": 22,
            "stored_bytes": 1600,
        },
    });
    fake.respond_json(200, verify_body.clone());
    let out = run(&["meeting", "mail", "verify", "--socket", &socket]);
    let stdout = success_stdout(&out, "mail verify human");
    assert!(
        stdout.contains("verify: healthy=false verified_at=2026-12-22T00:07:00Z missing=1 corrupt=1 unreferenced=1"),
        "{stdout}"
    );
    assert!(stdout.contains("storage: messages=12"), "{stdout}");
    assert!(
        stdout.contains(&format!("missing: {}", "d".repeat(64))),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("corrupt: {}", "e".repeat(64))),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("unreferenced: {}", "f".repeat(64))),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/mail/verify-storage"
    );
    assert!(requests[0].body.is_empty());

    fake.respond_json(200, verify_body);
    let out = run(&["meeting", "mail", "verify", "--socket", &socket, "--json"]);
    let stdout = success_stdout(&out, "mail verify json");
    let parsed: Value = serde_json::from_str(&stdout).expect("verify JSON parseable");
    assert_eq!(parsed["healthy"], json!(false));
    assert_eq!(fake.take_requests().len(), 1);

    // prune requires --confirm even for dry-run and validates cutoff locally.
    let out = run(&[
        "meeting",
        "mail",
        "prune",
        "--cutoff",
        "2026-01-01T00:00:00Z",
        "--dry-run",
        "--socket",
        &socket,
    ]);
    let (_, stderr) = failure_code(&out, 2, "prune missing confirm");
    assert!(stderr.contains("--confirm"), "{stderr}");
    let out = run(&[
        "meeting",
        "mail",
        "prune",
        "--cutoff",
        "not-a-date",
        "--confirm",
        "--socket",
        &socket,
    ]);
    let (_, stderr) = failure_code(&out, 2, "prune bad cutoff");
    assert!(stderr.contains("RFC 3339"), "{stderr}");
    let out = run(&["meeting", "mail", "prune", "--confirm", "--socket", &socket]);
    let (_, stderr) = failure_code(&out, 2, "prune missing cutoff");
    assert!(stderr.contains("--cutoff"), "{stderr}");
    assert!(fake.take_requests().is_empty());

    // prune dry-run.
    let dry = prune_body(true);
    fake.respond_json(200, dry.clone());
    let out = run(&[
        "meeting",
        "mail",
        "prune",
        "--cutoff",
        "2026-01-01T00:00:00Z",
        "--dry-run",
        "--confirm",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "mail prune dry-run");
    assert!(
        stdout.contains("prune: dry_run=true cutoff=2026-01-01T00:00:00Z messages_deleted=4 tags_deleted=3 occurrences_deleted=5 blobs_deleted=7 bytes_freed=2048 invalid_timestamps_retained=1"),
        "{stdout}"
    );
    assert!(
        stdout.contains("remaining_storage: messages=12"),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning: synthetic blob warning"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/prune");
    assert_eq!(
        requests[0].json_body(),
        json!({
            "cutoff": "2026-01-01T00:00:00Z",
            "dry_run": true,
            "confirm": true,
        })
    );

    // prune destructive with --json.
    fake.respond_json(200, prune_body(false));
    let out = run(&[
        "meeting",
        "mail",
        "prune",
        "--cutoff=2026-01-01T00:00:00Z",
        "--confirm",
        "--socket",
        &socket,
        "--json",
    ]);
    let stdout = success_stdout(&out, "mail prune execute json");
    let parsed: Value = serde_json::from_str(&stdout).expect("prune JSON parseable");
    assert_eq!(parsed["dry_run"], json!(false));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].json_body(),
        json!({
            "cutoff": "2026-01-01T00:00:00Z",
            "dry_run": false,
            "confirm": true,
        })
    );

    // prune-orphans requires --confirm.
    let out = run(&[
        "meeting",
        "mail",
        "prune-orphans",
        "--dry-run",
        "--socket",
        &socket,
    ]);
    let (_, stderr) = failure_code(&out, 2, "prune-orphans missing confirm");
    assert!(stderr.contains("--confirm"), "{stderr}");
    assert!(fake.take_requests().is_empty());

    fake.respond_json(200, prune_orphans_body(true));
    let out = run(&[
        "meeting",
        "mail",
        "prune-orphans",
        "--dry-run",
        "--confirm",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "mail prune-orphans dry-run");
    assert!(
        stdout.contains(
            "prune_orphans: dry_run=true blobs_deleted=2 bytes_freed=512 completed_at=2026-12-22T00:06:00Z"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("remaining_storage: messages=12"),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning: synthetic orphan warning"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/internal/v1/meetings/mail/prune/orphans");
    assert_eq!(
        requests[0].json_body(),
        json!({"dry_run": true, "confirm": true})
    );

    fake.respond_json(200, prune_orphans_body(false));
    let out = run(&[
        "meeting",
        "mail",
        "prune-orphans",
        "--confirm",
        "--socket",
        &socket,
        "--json",
    ]);
    let stdout = success_stdout(&out, "mail prune-orphans json");
    let parsed: Value = serde_json::from_str(&stdout).expect("prune orphans JSON parseable");
    assert_eq!(parsed["dry_run"], json!(false));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].json_body(),
        json!({"dry_run": false, "confirm": true})
    );

    // worker start/stop.
    for (action, running) in [("start", true), ("stop", false)] {
        let body = json!({"worker_running": running});
        fake.respond_json(200, body.clone());
        let out = run(&["meeting", "mail", "worker", action, "--socket", &socket]);
        let stdout = success_stdout(&out, &format!("worker {action}"));
        assert!(
            stdout.contains(&format!("worker {action}: worker_running={running}")),
            "{stdout}"
        );
        let requests = fake.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].path,
            format!("/internal/v1/meetings/mail/worker/{action}")
        );
        assert!(requests[0].body.is_empty());

        fake.respond_json(200, body);
        let out = run(&[
            "meeting", "mail", "worker", action, "--socket", &socket, "--json",
        ]);
        let stdout = success_stdout(&out, &format!("worker {action} json"));
        let parsed: Value = serde_json::from_str(&stdout).expect("worker JSON parseable");
        assert_eq!(parsed["worker_running"], json!(running));
        assert_eq!(fake.take_requests().len(), 1);
    }
}

#[test]
fn mail_errors_are_mapped_bounded_and_never_dump_bodies() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    let cases: [(&str, u16, Value); 7] = [
        (
            "invalid_query",
            400,
            json!({"error": "invalid_query", "message": "bad query"}),
        ),
        (
            "not_found",
            404,
            json!({"error": "not_found", "message": "mail source not found"}),
        ),
        (
            "confirmation_required",
            409,
            json!({"error": "confirmation_required", "message": "confirm required"}),
        ),
        (
            "payload_too_large",
            413,
            json!({"error": "payload_too_large", "message": "body too large"}),
        ),
        (
            "validation_failed",
            422,
            json!({"error": "validation_failed", "message": "invalid source"}),
        ),
        (
            "internal_error",
            500,
            json!({"error": "internal_error", "message": "internal failure"}),
        ),
        (
            "unavailable",
            503,
            json!({"error": "unavailable", "message": "mail service unavailable"}),
        ),
    ];
    for (_, status, body) in &cases {
        fake.respond_json(*status, body.clone());
        let out = run(&["meeting", "mail", "health", "--socket", &socket]);
        let (stdout, stderr) = failure_code(&out, 1, "mail error");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(&format!("HTTP {status}")), "{stderr}");
        let code = body["error"].as_str().unwrap();
        let message = body["message"].as_str().unwrap();
        assert!(stderr.contains(code), "{stderr}");
        assert!(stderr.contains(message), "{stderr}");
        assert!(stderr.len() < 1000, "unbounded stderr: {stderr}");
    }
    assert_eq!(fake.take_requests().len(), cases.len());

    // Extra fields and raw bodies are never echoed.
    fake.respond_json(
        500,
        json!({
            "error": "internal_error",
            "message": "internal failure",
            "raw_mime": "leaked-raw-mime",
            "password": "leaked-secret-field",
        }),
    );
    let out = run(&["meeting", "mail", "health", "--socket", &socket]);
    let (stdout, stderr) = failure_code(&out, 1, "secret-like error");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("HTTP 500"), "{stderr}");
    assert!(!stderr.contains("leaked-raw-mime"), "{stderr}");
    assert!(!stderr.contains("leaked-secret-field"), "{stderr}");

    fake.respond(FakeResponse::raw(
        500,
        "text/plain",
        "raw upstream secret body",
    ));
    let out = run(&["meeting", "mail", "health", "--socket", &socket]);
    let (_, stderr) = failure_code(&out, 1, "raw error body");
    assert!(stderr.contains("HTTP 500"), "{stderr}");
    assert!(!stderr.contains("raw upstream"), "{stderr}");

    fake.respond(FakeResponse::raw(200, "text/plain", "not json"));
    let out = run(&["meeting", "mail", "health", "--socket", &socket]);
    let (_, stderr) = failure_code(&out, 1, "invalid JSON response");
    assert!(stderr.contains("invalid JSON response"), "{stderr}");
    assert!(!stderr.contains("not json"), "{stderr}");
    assert_eq!(fake.take_requests().len(), 3);

    // Missing socket file is a clear runtime error (exit 1).
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("missing.sock");
    let out = run_owned(vec![
        "meeting".to_owned(),
        "mail".to_owned(),
        "health".to_owned(),
        "--socket".to_owned(),
        missing.to_string_lossy().into_owned(),
    ]);
    let (stdout, stderr) = failure_code(&out, 1, "missing socket");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("supervisor request"), "{stderr}");
    assert!(stderr.contains("missing.sock"), "{stderr}");
    assert!(
        stderr.contains("No such file") || stderr.contains("connect"),
        "{stderr}"
    );
}

#[test]
fn mail_usage_errors_are_local_and_do_not_contact_supervisor() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();
    let long_name = "a".repeat(65);
    let long_path = format!("/{}", "p".repeat(4097));
    let bad_invocations: Vec<Vec<&str>> = vec![
        vec!["meeting", "mail", "--socket", &socket],
        vec!["meeting", "mail", "bogus", "--socket", &socket],
        vec!["meeting", "mail", "health", "extra", "--socket", &socket],
        vec![
            "meeting",
            "mail",
            "health",
            "--unknown",
            "--socket",
            &socket,
        ],
        vec!["meeting", "mail", "sources", "--socket", &socket],
        vec!["meeting", "mail", "sources", "bogus", "--socket", &socket],
        vec![
            "meeting", "mail", "sources", "list", "extra", "--socket", &socket,
        ],
        vec!["meeting", "mail", "sources", "show", "--socket", &socket],
        vec![
            "meeting", "mail", "sources", "show", "../x", "--socket", &socket,
        ],
        vec![
            "meeting", "mail", "sources", "show", "a/b", "--socket", &socket,
        ],
        vec![
            "meeting", "mail", "sources", "show", "all", "--socket", &socket,
        ],
        vec![
            "meeting", "mail", "sources", "show", &long_name, "--socket", &socket,
        ],
        vec![
            "meeting",
            "mail",
            "sources",
            "add",
            "primary",
            "--path",
            "/srv/mail/x",
            "--socket",
            &socket,
        ],
        vec![
            "meeting", "mail", "sources", "add", "primary", "--kind", "mbox", "--socket", &socket,
        ],
        vec![
            "meeting",
            "mail",
            "sources",
            "add",
            "primary",
            "--kind",
            "imap",
            "--path",
            "/srv/mail/x",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "mail",
            "sources",
            "add",
            "primary",
            "--kind",
            "mbox",
            "--path",
            "relative.mbox",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "mail",
            "sources",
            "add",
            "primary",
            "--kind",
            "mbox",
            "--path",
            "/srv/mail/../x.mbox",
            "--socket",
            &socket,
        ],
        vec![
            "meeting", "mail", "sources", "add", "primary", "--kind", "mbox", "--path", &long_path,
            "--socket", &socket,
        ],
        vec![
            "meeting",
            "mail",
            "sources",
            "add",
            "primary",
            "--kind",
            "mbox",
            "--path",
            "/srv/mail/x",
            "--kind",
            "eml",
            "--socket",
            &socket,
        ],
        vec![
            "meeting", "mail", "sources", "edit", "primary", "--socket", &socket,
        ],
        vec![
            "meeting",
            "mail",
            "sources",
            "edit",
            "primary",
            "--enable",
            "--disable",
            "--socket",
            &socket,
        ],
        vec![
            "meeting", "mail", "sources", "edit", "primary", "--path", "relative", "--socket",
            &socket,
        ],
        vec!["meeting", "mail", "sources", "delete", "--socket", &socket],
        vec!["meeting", "mail", "files", "--socket", &socket],
        vec![
            "meeting", "mail", "files", "primary", "--limit", "0", "--socket", &socket,
        ],
        vec![
            "meeting", "mail", "files", "primary", "--limit", "501", "--socket", &socket,
        ],
        vec![
            "meeting", "mail", "files", "primary", "--limit", "abc", "--socket", &socket,
        ],
        vec![
            "meeting",
            "mail",
            "messages",
            "--after-seq",
            "-1",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "mail",
            "messages",
            "--after-seq",
            "abc",
            "--socket",
            &socket,
        ],
        vec![
            "meeting", "mail", "messages", "--limit", "501", "--socket", &socket,
        ],
        vec![
            "meeting", "mail", "messages", "--tag", " ", "--socket", &socket,
        ],
        vec![
            "meeting",
            "mail",
            "messages",
            "--parse-status",
            "bad\nstatus",
            "--socket",
            &socket,
        ],
        vec!["meeting", "mail", "messages", "extra", "--socket", &socket],
        vec!["meeting", "mail", "show", "--socket", &socket],
        vec!["meeting", "mail", "show", "0", "--socket", &socket],
        vec!["meeting", "mail", "show", "-1", "--socket", &socket],
        vec!["meeting", "mail", "show", "abc", "--socket", &socket],
        vec!["meeting", "mail", "occurrences", "--socket", &socket],
        vec![
            "meeting",
            "mail",
            "occurrences",
            "SA3#130",
            "--after",
            "-2",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "mail",
            "occurrences",
            "SA3#130",
            "--limit",
            "0",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "mail",
            "occurrences",
            "SA3#130",
            "--source",
            "bad/name",
            "--socket",
            &socket,
        ],
        vec![
            "meeting", "mail", "scan", "--source", "all", "--socket", &socket,
        ],
        vec!["meeting", "mail", "scan", "extra", "--socket", &socket],
        vec!["meeting", "mail", "prune", "--socket", &socket],
        vec![
            "meeting",
            "mail",
            "prune",
            "--cutoff",
            "2026-01-01T00:00:00Z",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "mail",
            "prune",
            "--cutoff",
            "2026-01-01T00:00:00Z",
            "--dry-run",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "mail",
            "prune",
            "--cutoff",
            "2026-01-01T00:00:00Z",
            "--cutoff",
            "2026-01-02T00:00:00Z",
            "--confirm",
            "--socket",
            &socket,
        ],
        vec!["meeting", "mail", "prune-orphans", "--socket", &socket],
        vec![
            "meeting",
            "mail",
            "prune-orphans",
            "--dry-run",
            "--socket",
            &socket,
        ],
        vec!["meeting", "mail", "worker", "--socket", &socket],
        vec!["meeting", "mail", "worker", "bogus", "--socket", &socket],
        vec![
            "meeting", "mail", "worker", "start", "extra", "--socket", &socket,
        ],
        vec![
            "meeting",
            "mail",
            "health",
            "--socket",
            "/tmp/a.sock",
            "--socket",
            "/tmp/b.sock",
        ],
        vec![
            "meeting",
            "mail",
            "health",
            "-c",
            "/tmp/a.toml",
            "-c",
            "/tmp/b.toml",
        ],
    ];
    for invocation in bad_invocations {
        let out = run(&invocation);
        let (stdout, stderr) = failure_code(&out, 2, &format!("{invocation:?}"));
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains("error:"), "{stderr}");
    }
    assert!(fake.take_requests().is_empty());

    // Sanity: a valid command after the failed ones still reaches the server.
    fake.respond_json(200, health_body());
    let out = run(&["meeting", "mail", "health", "--socket", &socket]);
    success_stdout(&out, "valid mail health after usage errors");
    assert_eq!(fake.take_requests().len(), 1);
}

#[test]
fn mail_config_socket_resolution_and_dispatch_preserve_existing_entries() {
    let fake = FakeSupervisor::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let config = write_supervisor_config(&dir.path().join("supervisor"), fake.socket());

    // Config internal_listener supplies the socket before/after subcommands.
    fake.respond_json(200, health_body());
    let out = run_owned(vec![
        "meeting".to_owned(),
        "mail".to_owned(),
        "health".to_owned(),
        "-c".to_owned(),
        config.to_string_lossy().into_owned(),
    ]);
    success_stdout(&out, "mail health -c config");
    assert_eq!(fake.take_requests().len(), 1);

    fake.respond_json(200, health_body());
    let out = run_owned(vec![
        "-c".to_owned(),
        config.to_string_lossy().into_owned(),
        "meeting".to_owned(),
        "mail".to_owned(),
        "health".to_owned(),
        "--json".to_owned(),
    ]);
    let stdout = success_stdout(&out, "leading -c config meeting mail health");
    let parsed: Value = serde_json::from_str(&stdout).expect("health JSON parseable");
    assert_eq!(parsed["healthy"], json!(false));
    assert_eq!(fake.take_requests().len(), 1);

    fake.respond_json(200, health_body());
    let out = run_owned(vec![
        "meeting".to_owned(),
        format!("--config={}", config.display()),
        "mail".to_owned(),
        "--json".to_owned(),
        "health".to_owned(),
    ]);
    success_stdout(&out, "--config= and --json before subcommand");
    assert_eq!(fake.take_requests().len(), 1);

    // --socket overrides the config's internal_listener.
    let wrong_config =
        write_supervisor_config(&dir.path().join("override"), &dir.path().join("wrong.sock"));
    fake.respond_json(200, health_body());
    let out = run_owned(vec![
        "meeting".to_owned(),
        "mail".to_owned(),
        "health".to_owned(),
        "-c".to_owned(),
        wrong_config.to_string_lossy().into_owned(),
        "--socket".to_owned(),
        fake.socket_text(),
    ]);
    success_stdout(&out, "mail socket override");
    assert_eq!(fake.take_requests().len(), 1);

    // Relative socket and missing config/socket flags are usage errors (exit 2).
    let out = run(&["meeting", "mail", "health", "--socket", "relative.sock"]);
    let (_, stderr) = failure_code(&out, 2, "relative socket");
    assert!(stderr.contains("must be absolute"), "{stderr}");
    let out = run(&["meeting", "mail", "health"]);
    let (_, stderr) = failure_code(&out, 2, "missing config and socket");
    assert!(stderr.contains("-c <supervisor-config>"), "{stderr}");

    // Wrong role and missing config file are runtime errors (exit 1).
    let stats_config = dir.path().join("stats.toml");
    fs::write(
        &stats_config,
        format!(
            "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            dir.path().join("stats-state").display(),
            dir.path().join("stats.sock").display()
        ),
    )
    .expect("write stats config");
    let out = run_owned(vec![
        "meeting".to_owned(),
        "mail".to_owned(),
        "health".to_owned(),
        "-c".to_owned(),
        stats_config.to_string_lossy().into_owned(),
    ]);
    let (_, stderr) = failure_code(&out, 1, "wrong config role");
    assert!(stderr.contains("meetings-supervisor"), "{stderr}");
    let missing_config = dir.path().join("missing.toml");
    let out = run_owned(vec![
        "meeting".to_owned(),
        "mail".to_owned(),
        "health".to_owned(),
        "-c".to_owned(),
        missing_config.to_string_lossy().into_owned(),
    ]);
    let (_, stderr) = failure_code(&out, 1, "missing config");
    assert!(
        stderr.contains("failed to load supervisor config"),
        "{stderr}"
    );
    assert!(fake.take_requests().is_empty());

    // S7-23 admin CLI still works alongside mail.
    fake.respond_json(200, json!({"sessions": [], "count": 0}));
    let out = run(&["meeting", "list", "--socket", &fake.socket_text()]);
    let stdout = success_stdout(&out, "S7-23 admin list preserved");
    assert!(stdout.contains("0 session(s)"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions?include_trashed=false"
    );

    // Session entry is preserved: a non-session config reaches the session
    // role check rather than the mail/admin parser.
    let out = run_owned(vec![
        "meeting".to_owned(),
        "--session".to_owned(),
        "SA3#900".to_owned(),
        "--config".to_owned(),
        stats_config.to_string_lossy().into_owned(),
    ]);
    let (_, stderr) = failure_code(&out, 1, "session entry dispatch");
    assert!(stderr.contains("expected `session`"), "{stderr}");
    assert!(!stderr.contains("mail"), "{stderr}");
    assert!(fake.take_requests().is_empty());

    // Help output keeps the session entry, S7-23 commands and adds mail.
    let out = run(&["meeting", "--help"]);
    let stdout = success_stdout(&out, "meeting --help");
    assert!(
        stdout.contains("glue meeting --session <id> --config <session-config>"),
        "{stdout}"
    );
    assert!(stdout.contains("glue meeting <command>"), "{stdout}");
    assert!(stdout.contains("glue meeting mail health"), "{stdout}");
    let out = run(&["meeting", "help"]);
    let stdout = success_stdout(&out, "meeting help");
    assert!(stdout.contains("glue meeting mail"), "{stdout}");
    let out = run(&["meeting", "mail", "--help"]);
    let stdout = success_stdout(&out, "meeting mail --help");
    assert!(stdout.contains("glue meeting mail"), "{stdout}");
    let out = run(&["meeting", "mail", "health", "--help"]);
    success_stdout(&out, "meeting mail health --help");
    let out = run(&["meeting", "bogus"]);
    failure_code(&out, 2, "unknown meeting command");
    assert!(fake.take_requests().is_empty());
}
