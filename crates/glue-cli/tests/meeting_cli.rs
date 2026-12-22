//! Offline integration tests for `glue meeting <command> ...` (S7-23).
//!
//! Every test drives the real `glue` binary against a small blocking HTTP/1.1
//! fake supervisor listening on a temporary Unix socket. No network, real
//! supervisor state or real credentials are used.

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
            423 => "Locked",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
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

fn summary(id: &str, slug: &str, display: Option<&str>, state: &str, desired: &str) -> Value {
    json!({
        "id": id,
        "slug": slug,
        "display_name": display,
        "meeting_tags": ["SA3"],
        "state": state,
        "desired_state": desired,
        "pid": 4242_i64,
        "restart_count": 0_i64,
        "last_error": null,
        "trashed": state == "trashed",
        "trashed_at": null,
        "trash_path": null,
        "created_at": "2026-12-22T00:00:00Z",
        "updated_at": "2026-12-22T00:00:00Z"
    })
}

fn record(id: &str, slug: &str, state: &str) -> Value {
    json!({
        "id": id,
        "slug": slug,
        "folder_path": "/srv/glue/meetings/sessions/sa3-130",
        "socket_path": "/run/glue/meetings/sa3-130.sock",
        "state": state,
        "desired_state": "running",
        "pid": 4242_i64,
        "process_start_id": "boot-1",
        "started_at": "2026-12-22T00:00:01Z",
        "last_health_at": "2026-12-22T00:00:02Z",
        "last_exit_code": null,
        "last_error": null,
        "log_tail": null,
        "restart_count": 0_i64,
        "next_restart_at": null,
        "display_name": "SA3 #130",
        "meeting_tags": ["SA3"],
        "created_at": "2026-12-22T00:00:00Z",
        "updated_at": "2026-12-22T00:00:02Z",
        "trashed_at": null,
        "trash_path": null
    })
}

fn status_body() -> Value {
    json!({
        "session": summary("SA3-130", "sa3-130", Some("SA3 #130"), "running", "running"),
        "routable": true,
        "credential_configured": true,
        "started_at": "2026-12-22T00:00:01Z",
        "last_health_at": "2026-12-22T00:00:02Z",
        "next_restart_at": null,
        "health": {
            "ok": true,
            "detail": "Session state is healthy",
            "degraded_reasons": []
        },
        "log_tail": null,
        "settings": {"theme": "dark"},
        "counts": {"docs": 3, "notes": 2},
        "finalized": false,
        "finalized_at": null,
        "export_path": null
    })
}

fn logs_body(limit: u64) -> Value {
    json!({
        "session_id": "sa3-130",
        "slug": "sa3-130",
        "tail": "line one\nline two\n",
        "truncated": false,
        "limit": limit
    })
}

fn write_supervisor_config(dir: &Path, socket: &Path) -> PathBuf {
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn admin_read_commands_use_exact_routes_and_render_output() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    let list_body = json!({
        "sessions": [summary("SA3-130", "sa3-130", Some("SA3 #130"), "running", "running")],
        "count": 1
    });
    fake.respond_json(200, list_body.clone());
    let out = run(&["meeting", "list", "--socket", &socket, "--json"]);
    let stdout = success_stdout(&out, "list --json");
    let parsed: Value = serde_json::from_str(&stdout).expect("list JSON parseable");
    assert_eq!(parsed, list_body);
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions?include_trashed=false"
    );
    assert!(requests[0].body.is_empty());

    fake.respond_json(
        200,
        json!({
            "sessions": [
                summary("SA3-130", "sa3-130", Some("SA3 #130"), "running", "running"),
                summary("SA3-131", "sa3-131", None, "trashed", "stopped")
            ],
            "count": 2
        }),
    );
    let out = run(&["meeting", "list", "--include-trashed", "--socket", &socket]);
    let stdout = success_stdout(&out, "list human");
    assert!(stdout.contains("2 session(s)"), "{stdout}");
    assert!(stdout.contains("id=SA3-130"), "{stdout}");
    assert!(stdout.contains("slug=sa3-130"), "{stdout}");
    assert!(stdout.contains("display=\"SA3 #130\""), "{stdout}");
    assert!(stdout.contains("state=running"), "{stdout}");
    assert!(stdout.contains("desired=running"), "{stdout}");
    assert!(stdout.contains("trashed=false"), "{stdout}");
    assert!(stdout.contains("share=/sa3-130/"), "{stdout}");
    assert!(stdout.contains("id=SA3-131"), "{stdout}");
    assert!(stdout.contains("state=trashed"), "{stdout}");
    assert!(stdout.contains("trashed=true"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions?include_trashed=true"
    );

    fake.respond_json(200, record("SA3#900", "sa3-900", "running"));
    let out = run(&["meeting", "show", "SA3#900", "--socket", &socket]);
    let stdout = success_stdout(&out, "show");
    assert!(stdout.contains("id=SA3#900"), "{stdout}");
    assert!(stdout.contains("slug=sa3-900"), "{stdout}");
    assert!(stdout.contains("state=running"), "{stdout}");
    assert!(
        stdout.contains("folder=/srv/glue/meetings/sessions/sa3-130"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/internal/v1/meetings/sessions/SA3%23900");
    assert!(requests[0].body.is_empty());

    fake.respond_json(200, status_body());
    let out = run(&["meeting", "status", "sa3-130", "--socket", &socket]);
    let stdout = success_stdout(&out, "status");
    assert!(stdout.contains("routable=true"), "{stdout}");
    assert!(stdout.contains("credential_configured=true"), "{stdout}");
    assert!(
        stdout.contains("health: ok=true detail=Session state is healthy"),
        "{stdout}"
    );
    assert!(stdout.contains("\"docs\":3"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions/sa3-130/status"
    );

    fake.respond_json(200, logs_body(100));
    let out = run(&[
        "meeting", "logs", "sa3-130", "--limit", "100", "--socket", &socket,
    ]);
    let stdout = success_stdout(&out, "logs");
    assert!(stdout.contains("limit=100"), "{stdout}");
    assert!(stdout.contains("truncated=false"), "{stdout}");
    assert!(stdout.contains("line one\nline two\n"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions/sa3-130/logs?limit=100"
    );

    fake.respond_json(200, logs_body(8192));
    let out = run(&["meeting", "logs", "sa3-130", "--socket", &socket]);
    success_stdout(&out, "logs default limit");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions/sa3-130/logs"
    );

    fake.respond_json(200, record("SA3-130", "sa3-130", "running"));
    let out = run(&["meeting", "share", "sa3-130", "--socket", &socket]);
    let stdout = success_stdout(&out, "share");
    assert!(stdout.contains("share=/sa3-130/"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/internal/v1/meetings/sessions/sa3-130");
}

#[test]
fn admin_create_edit_reset_lifecycle_delete_purge_and_triggers() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    // Human create: password is shown exactly once, warning and share URL appear.
    let create_password = "otp-create-7Hq2-synthetic";
    fake.respond_json(
        201,
        json!({
            "session": summary("SA3-130", "sa3-130", Some("SA3 #130"), "stopped", "running"),
            "password": create_password,
            "share_path": "/sa3-130/",
            "share_url": "https://mirko.example.test/sa3-130/",
            "started": false,
            "start_error": "spawn failed (synthetic)"
        }),
    );
    let out = run(&[
        "meeting",
        "create",
        "SA3-130",
        "--slug",
        "sa3-130",
        "--display-name",
        "SA3 #130",
        "--tags",
        "SA3, SA3#130",
        "--config-json",
        r#"{"meeting":{"title":"Synthetic"}}"#,
        "--auto-start",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "create human");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout.matches(create_password).count(), 1, "{stdout}");
    assert!(!stderr.contains(create_password), "{stderr}");
    assert!(stdout.contains("created session:"), "{stdout}");
    assert!(stdout.contains("id=SA3-130"), "{stdout}");
    assert!(stdout.contains("share path: /sa3-130/"), "{stdout}");
    assert!(
        stdout.contains("share url: https://mirko.example.test/sa3-130/"),
        "{stdout}"
    );
    assert!(stdout.contains("started: false"), "{stdout}");
    assert!(
        stdout.contains("warning: start failed: spawn failed (synthetic)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("one-time password (shown once, save it now):"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/internal/v1/meetings/sessions");
    assert_eq!(requests[0].header("Content-Type"), Some("application/json"));
    assert_eq!(
        requests[0].json_body(),
        json!({
            "id": "SA3-130",
            "slug": "sa3-130",
            "display_name": "SA3 #130",
            "meeting_tags": ["SA3", "SA3#130"],
            "config": {"meeting": {"title": "Synthetic"}},
            "auto_start": true
        })
    );

    // JSON create with config from file.
    let dir = tempfile::tempdir().expect("tempdir");
    let config_file = dir.path().join("meeting.json");
    fs::write(&config_file, r#"{"meeting":{"title":"From file"}}"#).expect("write config");
    let json_password = "otp-json-4Kd9-synthetic";
    let create_json = json!({
        "session": summary("SA3-131", "sa3-131", Some("SA3 #131"), "running", "running"),
        "password": json_password,
        "share_path": "/sa3-131/",
        "share_url": null,
        "started": true,
        "start_error": null
    });
    fake.respond_json(201, create_json.clone());
    let out = run_owned(vec![
        "meeting".to_owned(),
        "--json".to_owned(),
        "create".to_owned(),
        "SA3-131".to_owned(),
        "--config-json".to_owned(),
        format!("@{}", config_file.display()),
        "--socket".to_owned(),
        socket.clone(),
    ]);
    let stdout = success_stdout(&out, "create json");
    let parsed: Value = serde_json::from_str(&stdout).expect("create JSON parseable");
    assert_eq!(parsed, create_json);
    assert_eq!(stdout.matches(json_password).count(), 1, "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].json_body(),
        json!({
            "id": "SA3-131",
            "config": {"meeting": {"title": "From file"}},
            "auto_start": false
        })
    );

    // Edit: rename, then clear display name.
    let edit_response = json!({
        "session": summary("SA3-130", "sa3-130", Some("Renamed"), "running", "running"),
        "settings": {"theme": "dark"},
        "restarted": true,
        "restart_error": null
    });
    fake.respond_json(200, edit_response.clone());
    let out = run(&[
        "meeting",
        "edit",
        "sa3-130",
        "--display-name",
        "Renamed",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "edit display name");
    assert!(stdout.contains("edited session:"), "{stdout}");
    assert!(stdout.contains("display=\"Renamed\""), "{stdout}");
    assert!(stdout.contains("restarted: true"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "PATCH");
    assert_eq!(requests[0].path, "/internal/v1/meetings/sessions/sa3-130");
    assert_eq!(requests[0].json_body(), json!({"display_name": "Renamed"}));

    fake.respond_json(200, edit_response.clone());
    let out = run(&[
        "meeting",
        "edit",
        "sa3-130",
        "--clear-display-name",
        "--socket",
        &socket,
    ]);
    success_stdout(&out, "edit clear display name");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].json_body(), json!({"display_name": null}));

    let settings_file = dir.path().join("settings.json");
    fs::write(&settings_file, r#"{"theme":"light"}"#).expect("write settings");
    fake.respond_json(200, edit_response);
    let out = run_owned(vec![
        "meeting".to_owned(),
        "edit".to_owned(),
        "sa3-130".to_owned(),
        "--settings-json".to_owned(),
        format!("@{}", settings_file.display()),
        "--socket".to_owned(),
        socket.clone(),
        "--json".to_owned(),
    ]);
    let stdout = success_stdout(&out, "edit settings json");
    let parsed: Value = serde_json::from_str(&stdout).expect("edit JSON parseable");
    assert_eq!(parsed["restarted"], json!(true));
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].json_body(),
        json!({"settings": {"theme": "light"}})
    );

    // Reset credential: new OTP appears once with invalidation warning.
    let reset_password = "otp-reset-9Xz1-synthetic";
    let reset_response = json!({
        "session": summary("SA3-130", "sa3-130", Some("Renamed"), "running", "running"),
        "password": reset_password,
        "share_path": "/sa3-130/",
        "share_url": "https://mirko.example.test/sa3-130/",
        "restarted": true,
        "restart_error": null
    });
    fake.respond_json(200, reset_response.clone());
    let out = run(&[
        "meeting",
        "reset-credential",
        "sa3-130",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "reset-credential");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout.matches(reset_password).count(), 1, "{stdout}");
    assert!(!stderr.contains(reset_password), "{stderr}");
    assert!(stdout.contains("old password is now invalid"), "{stdout}");
    assert!(stdout.contains("share path: /sa3-130/"), "{stdout}");
    assert!(
        stdout.contains("share url: https://mirko.example.test/sa3-130/"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions/sa3-130/reset-credential"
    );
    assert!(requests[0].body.is_empty());
    assert!(requests[0].header("Content-Type").is_none());

    fake.respond_json(200, reset_response);
    let out = run(&[
        "meeting",
        "reset-credential",
        "sa3-130",
        "--socket",
        &socket,
        "--json",
    ]);
    let stdout = success_stdout(&out, "reset-credential json");
    let parsed: Value = serde_json::from_str(&stdout).expect("reset JSON parseable");
    assert_eq!(parsed["password"], json!(reset_password));
    assert_eq!(stdout.matches(reset_password).count(), 1, "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);

    // Lifecycle commands.
    for (command, past_tense) in [
        ("start", "started"),
        ("stop", "stopped"),
        ("restart", "restarted"),
        ("retry", "retried"),
    ] {
        fake.respond_json(200, record("SA3-130", "sa3-130", "running"));
        let out = run(&["meeting", command, "sa3-130", "--socket", &socket]);
        let stdout = success_stdout(&out, command);
        assert!(
            stdout.contains(&format!("{past_tense} session:")),
            "{stdout}"
        );
        assert!(stdout.contains("state=running"), "{stdout}");
        let requests = fake.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].path,
            format!("/internal/v1/meetings/sessions/sa3-130/{command}")
        );
        assert!(requests[0].body.is_empty());
    }

    // Delete (trash).
    fake.respond_json(
        200,
        json!({
            "session": summary("SA3-130", "sa3-130", Some("Renamed"), "trashed", "stopped"),
            "original_path": "/srv/glue/meetings/sessions/sa3-130",
            "trash_path": "/srv/glue/meetings/trash/sa3-130-20261222T000003Z",
            "trashed_at": "2026-12-22T00:00:03Z",
            "stop_hook_called": true
        }),
    );
    let out = run(&["meeting", "delete", "sa3-130", "--socket", &socket]);
    let stdout = success_stdout(&out, "delete");
    assert!(stdout.contains("trashed session:"), "{stdout}");
    assert!(stdout.contains("state=trashed"), "{stdout}");
    assert!(stdout.contains("trashed=true"), "{stdout}");
    assert!(
        stdout.contains("trash path: /srv/glue/meetings/trash/sa3-130-20261222T000003Z"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, "/internal/v1/meetings/sessions/sa3-130");
    assert!(requests[0].body.is_empty());

    // Purge requires --confirm and sends the exact value.
    let out = run(&["meeting", "purge", "sa3-130", "--socket", &socket]);
    let (_, stderr) = failure_code(&out, 2, "purge missing confirm");
    assert!(stderr.contains("--confirm"), "{stderr}");
    let out = run(&[
        "meeting",
        "purge",
        "sa3-130",
        "--confirm",
        "",
        "--socket",
        &socket,
    ]);
    failure_code(&out, 2, "purge empty confirm");
    assert!(fake.take_requests().is_empty());

    fake.respond_json(
        200,
        json!({
            "session_id": "SA3-130",
            "slug": "sa3-130",
            "purged_at": "2026-12-22T00:00:04Z",
            "trash_path": "/srv/glue/meetings/trash/sa3-130-20261222T000003Z",
            "folder_removed": true,
            "counts": {"files": 3, "directories": 2, "symlinks": 1},
            "warnings": ["synthetic purge warning"]
        }),
    );
    let out = run(&[
        "meeting",
        "purge",
        "sa3-130",
        "--confirm",
        "sa3-130",
        "--socket",
        &socket,
    ]);
    let stdout = success_stdout(&out, "purge");
    assert!(
        stdout.contains("purged session SA3-130 slug=sa3-130"),
        "{stdout}"
    );
    assert!(stdout.contains("folder_removed=true"), "{stdout}");
    assert!(
        stdout.contains("removed: files=3 directories=2 symlinks=1"),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning: synthetic purge warning"),
        "{stdout}"
    );
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].path,
        "/internal/v1/meetings/sessions/sa3-130/purge"
    );
    assert_eq!(requests[0].json_body(), json!({"confirmation": "sa3-130"}));

    // Trigger operations.
    for command in ["sync", "finalize", "fetch", "export"] {
        let trigger_response = json!({
            "session_id": "SA3-130",
            "slug": "sa3-130",
            "operation": command,
            "result": {"ok": true, "operation": command}
        });
        fake.respond_json(200, trigger_response.clone());
        let out = run(&["meeting", command, "sa3-130", "--socket", &socket, "--json"]);
        let stdout = success_stdout(&out, command);
        let parsed: Value = serde_json::from_str(&stdout).expect("trigger JSON parseable");
        assert_eq!(parsed, trigger_response);
        let requests = fake.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].path,
            format!("/internal/v1/meetings/sessions/sa3-130/{command}")
        );
        assert!(requests[0].body.is_empty());
    }

    fake.respond_json(
        200,
        json!({
            "session_id": "SA3-130",
            "slug": "sa3-130",
            "operation": "sync",
            "result": {"ok": true}
        }),
    );
    let out = run(&["meeting", "sync", "sa3-130", "--socket", &socket]);
    let stdout = success_stdout(&out, "sync human");
    assert!(
        stdout.contains("triggered sync for session SA3-130"),
        "{stdout}"
    );
    assert!(stdout.contains("result:"), "{stdout}");
    assert!(stdout.contains("\"ok\":true"), "{stdout}");
    let requests = fake.take_requests();
    assert_eq!(requests.len(), 1);
}

#[test]
fn admin_errors_are_mapped_bounded_and_never_dump_bodies() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    let cases: [(&str, u16, Value); 6] = [
        (
            "not_found",
            404,
            json!({"error": "not_found", "message": "session not found: nope"}),
        ),
        (
            "conflict",
            409,
            json!({"error": "conflict", "message": "session is trashed"}),
        ),
        (
            "validation_failed",
            422,
            json!({"error": "validation_failed", "message": "invalid slug"}),
        ),
        (
            "locked",
            423,
            json!({"error": "locked", "message": "session busy"}),
        ),
        (
            "operation_failed",
            502,
            json!({"error": "operation_failed", "message": "spawn failed"}),
        ),
        (
            "unavailable",
            503,
            json!({"error": "unavailable", "message": "runtime unavailable"}),
        ),
    ];
    for (_, status, body) in &cases {
        fake.respond_json(*status, body.clone());
        let out = run(&["meeting", "show", "nope", "--socket", &socket]);
        let (stdout, stderr) = failure_code(&out, 1, "admin error");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(&format!("HTTP {status}")), "{stderr}");
        let code = body["error"].as_str().unwrap();
        let message = body["message"].as_str().unwrap();
        assert!(stderr.contains(code), "{stderr}");
        assert!(stderr.contains(message), "{stderr}");
        assert!(stderr.len() < 1000, "unbounded stderr: {stderr}");
    }
    assert_eq!(fake.take_requests().len(), cases.len());

    // Extra fields (a secret-like field) and raw bodies must never be dumped.
    fake.respond_json(
        500,
        json!({
            "error": "internal_error",
            "message": "internal failure",
            "password": "leaked-secret-field"
        }),
    );
    let out = run(&["meeting", "show", "nope", "--socket", &socket]);
    let (stdout, stderr) = failure_code(&out, 1, "secret-like error");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("HTTP 500"), "{stderr}");
    assert!(!stderr.contains("leaked-secret-field"), "{stderr}");

    fake.respond(FakeResponse::raw(
        500,
        "text/plain",
        "raw upstream secret body",
    ));
    let out = run(&["meeting", "show", "nope", "--socket", &socket]);
    let (_, stderr) = failure_code(&out, 1, "raw error body");
    assert!(stderr.contains("HTTP 500"), "{stderr}");
    assert!(!stderr.contains("raw upstream"), "{stderr}");

    fake.respond(FakeResponse::raw(200, "text/plain", "not json"));
    let out = run(&["meeting", "show", "nope", "--socket", &socket]);
    let (_, stderr) = failure_code(&out, 1, "invalid JSON response");
    assert!(stderr.contains("invalid JSON response"), "{stderr}");
    assert!(!stderr.contains("not json"), "{stderr}");

    assert_eq!(fake.take_requests().len(), 3);

    // Missing socket is a clear runtime error.
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("missing.sock");
    let out = run_owned(vec![
        "meeting".to_owned(),
        "show".to_owned(),
        "sa3-130".to_owned(),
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
fn admin_config_socket_resolution_and_session_entry_dispatch() {
    let fake = FakeSupervisor::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let config = write_supervisor_config(dir.path(), fake.socket());

    // Config internal_listener supplies the socket; config may appear before or
    // after `meeting`/the admin subcommand.
    fake.respond_json(200, json!({"sessions": [], "count": 0}));
    let out = run_owned(vec![
        "meeting".to_owned(),
        "list".to_owned(),
        "-c".to_owned(),
        config.to_string_lossy().into_owned(),
    ]);
    assert!(success_stdout(&out, "list -c config").contains("0 session(s)"));
    assert_eq!(fake.take_requests().len(), 1);

    fake.respond_json(200, json!({"sessions": [], "count": 0}));
    let out = run_owned(vec![
        "-c".to_owned(),
        config.to_string_lossy().into_owned(),
        "meeting".to_owned(),
        "list".to_owned(),
        "--json".to_owned(),
    ]);
    let stdout = success_stdout(&out, "leading -c config meeting list");
    let parsed: Value = serde_json::from_str(&stdout).expect("list JSON parseable");
    assert_eq!(parsed["count"], json!(0));
    assert_eq!(fake.take_requests().len(), 1);

    fake.respond_json(200, json!({"sessions": [], "count": 0}));
    let out = run_owned(vec![
        "meeting".to_owned(),
        format!("--config={}", config.display()),
        "list".to_owned(),
    ]);
    success_stdout(&out, "--config= list");
    assert_eq!(fake.take_requests().len(), 1);

    // --socket overrides the config's internal_listener when both are given.
    fs::create_dir_all(dir.path().join("override")).expect("override dir");
    let wrong_config =
        write_supervisor_config(&dir.path().join("override"), &dir.path().join("wrong.sock"));
    fake.respond_json(200, json!({"sessions": [], "count": 0}));
    let out = run_owned(vec![
        "meeting".to_owned(),
        "list".to_owned(),
        "-c".to_owned(),
        wrong_config.to_string_lossy().into_owned(),
        "--socket".to_owned(),
        fake.socket_text(),
    ]);
    success_stdout(&out, "socket override");
    assert_eq!(fake.take_requests().len(), 1);

    // Relative socket and missing config/socket are usage errors (exit 2).
    let out = run(&["meeting", "list", "--socket", "relative.sock"]);
    let (_, stderr) = failure_code(&out, 2, "relative socket");
    assert!(stderr.contains("must be absolute"), "{stderr}");
    let out = run(&["meeting", "list"]);
    let (_, stderr) = failure_code(&out, 2, "missing config and socket");
    assert!(stderr.contains("-c <supervisor-config>"), "{stderr}");
    assert!(fake.take_requests().is_empty());

    // Wrong config role is a runtime error (exit 1).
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
        "list".to_owned(),
        "-c".to_owned(),
        stats_config.to_string_lossy().into_owned(),
    ]);
    let (_, stderr) = failure_code(&out, 1, "wrong config role");
    assert!(stderr.contains("meetings-supervisor"), "{stderr}");
    assert!(fake.take_requests().is_empty());

    // Missing config file is a runtime error (exit 1).
    let missing_config = dir.path().join("missing.toml");
    let out = run_owned(vec![
        "meeting".to_owned(),
        "list".to_owned(),
        "-c".to_owned(),
        missing_config.to_string_lossy().into_owned(),
    ]);
    let (_, stderr) = failure_code(&out, 1, "missing config");
    assert!(
        stderr.contains("failed to load supervisor config"),
        "{stderr}"
    );

    // Legacy session entry still routes to the session runner; with a
    // non-session config it reaches the role check instead of admin usage.
    let out = run_owned(vec![
        "meeting".to_owned(),
        "--session".to_owned(),
        "SA3#900".to_owned(),
        "--config".to_owned(),
        stats_config.to_string_lossy().into_owned(),
    ]);
    let (_, stderr) = failure_code(&out, 1, "session entry dispatch");
    assert!(stderr.contains("expected `session`"), "{stderr}");
    assert!(!stderr.contains("unknown meeting"), "{stderr}");
    assert!(!stderr.contains("missing `--session`"), "{stderr}");
    assert!(fake.take_requests().is_empty());

    // Help and usage behavior.
    let out = run(&["meeting", "--help"]);
    let stdout = success_stdout(&out, "meeting --help");
    assert!(
        stdout.contains("glue meeting --session <id> --config <session-config>"),
        "{stdout}"
    );
    let out = run(&["meeting", "help"]);
    let stdout = success_stdout(&out, "meeting help");
    assert!(stdout.contains("glue meeting <command>"), "{stdout}");
    let out = run(&["meeting", "list", "--help"]);
    success_stdout(&out, "meeting list --help");
    let out = run(&["meeting", "bogus"]);
    failure_code(&out, 2, "unknown meeting command");
    assert!(fake.take_requests().is_empty());
}

#[test]
fn admin_usage_errors_do_not_contact_supervisor() {
    let fake = FakeSupervisor::new();
    let socket = fake.socket_text();

    let bad_invocations: Vec<Vec<&str>> = vec![
        vec!["meeting", "show", "../x", "--socket", &socket],
        vec!["meeting", "show", "a/b", "--socket", &socket],
        vec!["meeting", "show", "", "--socket", &socket],
        vec![
            "meeting", "logs", "sa3-130", "--limit", "0", "--socket", &socket,
        ],
        vec![
            "meeting", "logs", "sa3-130", "--limit", "999999", "--socket", &socket,
        ],
        vec![
            "meeting",
            "edit",
            "sa3-130",
            "--display-name",
            "New",
            "--clear-display-name",
            "--socket",
            &socket,
        ],
        vec![
            "meeting",
            "edit",
            "sa3-130",
            "--settings-json",
            "{}",
            "--lineage-views-json",
            "{}",
            "--socket",
            &socket,
        ],
        vec!["meeting", "edit", "sa3-130", "--socket", &socket],
        vec![
            "meeting",
            "create",
            "SA3-130",
            "--config-json",
            "{bad",
            "--socket",
            &socket,
        ],
        vec!["meeting", "purge", "sa3-130", "--socket", &socket],
        vec!["meeting", "list", "extra", "--socket", &socket],
        vec!["meeting", "list", "--unknown", "--socket", &socket],
    ];
    for invocation in bad_invocations {
        let out = run(&invocation);
        let (stdout, stderr) = failure_code(&out, 2, &format!("{invocation:?}"));
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains("error:"), "{stderr}");
    }
    assert!(fake.take_requests().is_empty());

    // Sanity: a valid command after the failed ones still reaches the server.
    fake.respond_json(200, json!({"sessions": [], "count": 0}));
    let out = run(&["meeting", "list", "--socket", &socket]);
    success_stdout(&out, "valid list after usage errors");
    assert_eq!(fake.take_requests().len(), 1);
}
