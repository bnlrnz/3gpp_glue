//! Offline process-level tests for the Mirko single-session CLI runner
//! (`glue meeting --session <id> --config <path>`) and `glue serve --role
//! session` (S6-29). Every fixture uses a temporary portable meeting folder,
//! synthetic fictional source files and the real Unix socket; no network or
//! real meeting data is used.

mod support;

use std::fs;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use glue_core::config::Role;
use serde_json::{json, Value};
use support::{
    extract_csrf, get, get_with_cookie, post_form, request, CookieJar, HttpResponse, RoleFixture,
    RoleProcess, OPERATOR_TOKEN,
};

const SESSION_ID: &str = "SA3#900";
const MEETING_ID: &str = "SA3#900";
const DRAFT_PATH: &str = "Inbox/Drafts/draft_S3-269001-r1.docx";
const DRAFT_BYTES: &[u8] = b"synthetic CLI draft bytes for S6-29";

fn agenda_html() -> String {
    let header = [
        "Agenda",
        "Topic",
        "TDoc",
        "Title",
        "Source",
        "Type",
        "For",
        "Avail",
        "Treated",
        "Decision",
        "Wdrn",
        "Replaced-by",
        "Replaces",
    ];
    let row = [
        "5.1",
        "Synthetic topic",
        "S3-269001",
        "Fictional baseline CR",
        "Firma Alpha",
        "CR",
        "Approval",
        "Yes",
        "No",
        "agreed",
        "No",
        "",
        "",
    ];
    let mut html = String::from("<table><thead>");
    for cell in header {
        html.push_str(&format!("<th>{cell}</th>"));
    }
    html.push_str("</thead><tr>");
    for cell in row {
        html.push_str(&format!("<td>{cell}</td>"));
    }
    html.push_str("</tr></table>");
    html
}

fn seed_session_source(fixture: &RoleFixture) {
    let source = fixture.root().join("source");
    fs::create_dir_all(source.join("Inbox/Drafts")).expect("create drafts dir");
    fs::write(
        source.join("AgendaWithTdocAllocation_2026-10-16_14h37.htm"),
        agenda_html(),
    )
    .expect("write synthetic agenda");
    fs::write(source.join(DRAFT_PATH), DRAFT_BYTES).expect("write synthetic draft");
}

fn authed_headers<'a>(
    cookie: &'a str,
    csrf: &'a str,
    content_type: Option<&'a str>,
) -> Vec<(&'a str, &'a str)> {
    let mut headers = vec![("Cookie", cookie), ("X-CSRF-Token", csrf)];
    if let Some(content_type) = content_type {
        headers.push(("Content-Type", content_type));
    }
    headers
}

fn authed_request(
    socket: &Path,
    method: &str,
    path: &str,
    jar: &CookieJar,
    csrf: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> HttpResponse {
    let cookie = jar.header().expect("authenticated cookie jar");
    let headers = authed_headers(&cookie, csrf, content_type);
    request(socket, method, path, &headers, body)
        .unwrap_or_else(|error| panic!("{method} {path} failed: {error}"))
}

fn login(socket: &Path) -> (CookieJar, String) {
    let page = get(socket, "/login");
    assert_eq!(page.status, 200, "GET /login: {}", page.text());
    let html = page.text();
    let csrf = extract_csrf(&html);
    let mut jar = CookieJar::default();
    jar.absorb(&page);
    let anonymous = jar
        .get("glue_session")
        .expect("anonymous cookie")
        .to_owned();
    assert_eq!(anonymous.len(), 64);
    let set_cookie = page.header("set-cookie").expect("login Set-Cookie");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");

    // Wrong token is rejected without rotating the anonymous session.
    let wrong = post_form(
        socket,
        "/login",
        &format!("token=wrong&_csrf={csrf}"),
        Some(&jar),
    );
    assert_eq!(wrong.status, 401, "{}", wrong.text());
    assert!(wrong.headers_named("set-cookie").is_empty());
    assert_eq!(
        jar.get("glue_session"),
        Some(anonymous.as_str()),
        "failed login must keep anonymous session"
    );

    let login = post_form(
        socket,
        "/login",
        &format!("token={OPERATOR_TOKEN}&_csrf={csrf}"),
        Some(&jar),
    );
    assert_eq!(
        login.status,
        303,
        "correct login failed: {}\n{}",
        login.status,
        login.text()
    );
    assert_eq!(login.header("location"), Some("/"));
    let rotated = login.header("set-cookie").expect("rotated session cookie");
    assert!(rotated.contains("HttpOnly"), "{rotated}");
    assert!(rotated.contains("Path=/"), "{rotated}");
    jar.absorb(&login);
    assert_ne!(jar.get("glue_session"), Some(anonymous.as_str()));

    let session = get_with_cookie(socket, "/api/session", &jar);
    assert_eq!(session.status, 200, "GET /api/session: {}", session.text());
    let payload = session.json();
    assert_eq!(payload["authenticated"], true);
    assert_eq!(payload["role"], "session");
    assert_eq!(payload["meeting_id"], MEETING_ID);
    let active_csrf = payload["csrf_token"]
        .as_str()
        .expect("session csrf token")
        .to_owned();
    assert!(!active_csrf.is_empty());
    (jar, active_csrf)
}

fn connect_sse(socket: &Path, cookie: &str) -> UnixStream {
    let mut stream = UnixStream::connect(socket).expect("connect SSE socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set SSE read timeout");
    let request = format!(
        "GET /api/events HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nCookie: {cookie}\r\n\r\n"
    );
    use std::io::Write;
    stream
        .write_all(request.as_bytes())
        .expect("write SSE request");
    stream
}

fn read_sse_until(stream: &mut UnixStream, raw: &mut Vec<u8>, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buffer = [0_u8; 4096];
    loop {
        if String::from_utf8_lossy(raw).contains(needle) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for SSE {needle:?}: {}",
            String::from_utf8_lossy(raw)
        );
        stream
            .set_read_timeout(Some(remaining))
            .expect("set SSE read timeout");
        match stream.read(&mut buffer) {
            Ok(0) => panic!(
                "SSE stream ended before {needle:?}: {}",
                String::from_utf8_lossy(raw)
            ),
            Ok(count) => raw.extend_from_slice(&buffer[..count]),
            Err(error) => panic!(
                "SSE read failed waiting for {needle:?}: {error}\n{}",
                String::from_utf8_lossy(raw)
            ),
        }
    }
}

fn sse_data_frames(raw: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(raw)
        .lines()
        .filter_map(|line| line.trim_end_matches('\r').strip_prefix("data: "))
        .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
        .collect()
}

fn assert_no_secret(text: &str, label: &str) {
    assert!(
        !text.contains(OPERATOR_TOKEN),
        "{label} leaked operator token"
    );
}

#[test]
fn meeting_runner_serves_auth_reads_writes_artifacts_and_live_sse() {
    let fixture = RoleFixture::new(Role::Session);
    seed_session_source(&fixture);
    let process = RoleProcess::spawn_meeting(&fixture, SESSION_ID);
    let mut process = process;
    process.wait_ready();
    let socket = process.internal_socket.clone();
    assert!(process.public_socket.is_none());

    // Unauthenticated API is 401 JSON and login page/cookie flow works.
    let unauth = get(&socket, "/api/meeting");
    assert_eq!(unauth.status, 401, "{}", unauth.text());
    assert_eq!(unauth.json()["error"], "operator authentication required");
    let (jar, csrf) = login(&socket);
    let cookie = jar.header().expect("cookie header");

    // Connect live SSE before the first runtime operation, then trigger sync.
    let mut sse = connect_sse(&socket, &cookie);
    let mut sse_raw = Vec::new();
    read_sse_until(&mut sse, &mut sse_raw, "event: ready");
    let header_text =
        String::from_utf8_lossy(&sse_raw[..sse_raw.len().min(1024)]).to_ascii_lowercase();
    assert!(header_text.starts_with("http/1.1 200"), "{header_text}");
    assert!(
        header_text.contains("content-type: text/event-stream"),
        "{header_text}"
    );
    assert!(
        header_text.contains("cache-control: no-cache"),
        "{header_text}"
    );

    // CSRF enforcement: missing header is 403, header works.
    let no_csrf_cookie = jar.header().expect("cookie");
    let no_csrf = request(
        &socket,
        "POST",
        "/api/sync",
        &[("Cookie", no_csrf_cookie.as_str())],
        b"",
    )
    .expect("POST /api/sync without csrf");
    assert_eq!(no_csrf.status, 403, "{}", no_csrf.text());

    let sync = authed_request(&socket, "POST", "/api/sync", &jar, &csrf, None, b"");
    assert_eq!(sync.status, 200, "POST /api/sync: {}", sync.text());
    let sync_json = sync.json();
    assert_eq!(sync_json["status"], "ok", "{sync_json}");
    assert_eq!(sync_json["health"], "ok", "{sync_json}");
    assert_eq!(sync_json["fetched"], 1, "{sync_json}");
    assert_eq!(sync_json["deferred"], 1, "{sync_json}");
    assert_eq!(sync_json["agenda"], "ingested", "{sync_json}");

    // SSE delivered the live meeting.sync control event.
    read_sse_until(&mut sse, &mut sse_raw, "meeting.sync");
    let sse_text = String::from_utf8_lossy(&sse_raw);
    assert!(sse_text.contains("event: change"), "{sse_text}");
    let frames = sse_data_frames(&sse_raw);
    assert!(frames.iter().any(|frame| frame == &json!({})), "{frames:?}");
    let operation_event = frames
        .iter()
        .find(|frame| frame["kind"] == "meeting.sync")
        .unwrap_or_else(|| panic!("missing meeting.sync SSE frame: {frames:?}"));
    assert_eq!(operation_event["source"], "meeting");
    assert!(
        operation_event["id"].as_i64().is_some(),
        "{operation_event}"
    );
    drop(sse);

    // Legacy reads: health, meeting, settings, tdocs, sync status.
    let health = get_with_cookie(&socket, "/api/health", &jar).json();
    assert_eq!(
        health,
        json!({
            "status": "ok",
            "meeting_id": MEETING_ID,
            "schema_version": 1,
            "database": "ok"
        })
    );
    let meeting = get_with_cookie(&socket, "/api/meeting", &jar).json();
    assert_eq!(meeting["id"], MEETING_ID);
    assert_eq!(meeting["title"], "SA3#900 Synthetic Fictional Meeting");
    assert_eq!(meeting["source_kind"], "local");
    assert_eq!(meeting["bar_color"], "#ffffff");
    assert_no_secret(&meeting.to_string(), "meeting response");
    let tdocs = get_with_cookie(&socket, "/api/tdocs", &jar).json();
    assert!(tdocs
        .as_array()
        .expect("tdocs array")
        .iter()
        .any(|item| item["tdoc_number"] == "S3-269001"));
    let sync_status = get_with_cookie(&socket, "/api/sync/status", &jar).json();
    assert_eq!(sync_status["health"], "ok", "{sync_status}");
    let mode = sync_status["mode"].as_str().expect("poll mode");
    let interval = sync_status["interval_s"].as_i64().expect("poll interval");
    assert!(
        (mode == "meeting" && interval == 45) || (mode == "idle" && interval == 600),
        "unexpected poll schedule: {sync_status}"
    );

    // Track, note and fetch mutations with CSRF header.
    let tracked = authed_request(
        &socket,
        "POST",
        "/api/tdocs/S3-269001/track",
        &jar,
        &csrf,
        None,
        b"",
    );
    assert_eq!(tracked.status, 200, "{}", tracked.text());
    assert_eq!(
        tracked.json(),
        json!({"tdoc_number": "S3-269001", "is_tracked": true})
    );

    let note_body = json!({
        "target_kind": "tdoc",
        "target_ref": "S3-269001",
        "body": "CLI support note."
    })
    .to_string();
    let note = authed_request(
        &socket,
        "POST",
        "/api/notes",
        &jar,
        &csrf,
        Some("application/json"),
        note_body.as_bytes(),
    );
    assert_eq!(note.status, 201, "POST /api/notes: {}", note.text());
    let note_json = note.json();
    assert_eq!(note_json["target_kind"], "tdoc");
    assert_eq!(note_json["target_ref"], "S3-269001");
    assert_eq!(note_json["body"], "CLI support note.");

    let fetched = authed_request(
        &socket,
        "POST",
        "/api/tdocs/S3-269001/fetch?lineage=false",
        &jar,
        &csrf,
        None,
        b"",
    );
    assert_eq!(fetched.status, 200, "{}", fetched.text());
    let fetched_json = fetched.json();
    assert_eq!(fetched_json["tdoc_number"], "S3-269001");
    assert_eq!(fetched_json["fetched"], 1, "{fetched_json}");
    assert_eq!(fetched_json["artifacts"], json!([DRAFT_PATH]));

    let detail = get_with_cookie(&socket, "/api/tdocs/S3-269001", &jar).json();
    let draft = detail["artifacts"]
        .as_array()
        .expect("artifacts array")
        .iter()
        .find(|item| item["logical_path"] == DRAFT_PATH)
        .unwrap_or_else(|| panic!("missing draft artifact: {detail}"));
    let artifact_id = draft["id"].as_i64().expect("artifact id");
    assert!(draft["blob_hash"].is_string());

    // Artifact blob streams with content type and filename disposition.
    let streamed = get_with_cookie(&socket, &format!("/api/artifacts/{artifact_id}"), &jar);
    assert_eq!(streamed.status, 200, "{}", streamed.text());
    assert_eq!(streamed.body, DRAFT_BYTES);
    assert_eq!(
        streamed.header("content-type"),
        Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
    );
    assert!(streamed
        .header("content-disposition")
        .is_some_and(|value| value.starts_with("attachment; filename=\"")));
    let draft_detail = get_with_cookie(&socket, &format!("/api/drafts/{artifact_id}"), &jar).json();
    assert_eq!(draft_detail["tdoc_number"], "S3-269001");
    assert_eq!(draft_detail["logical_path"], DRAFT_PATH);

    // Settings patch updates redacted view and persisted meeting.json.
    let settings_body = json!({
        "meeting": {"title": "SA3#900 CLI Renamed"},
        "ui": {"bar_color": "#00ff00"}
    })
    .to_string();
    let updated = authed_request(
        &socket,
        "PUT",
        "/api/settings",
        &jar,
        &csrf,
        Some("application/json"),
        settings_body.as_bytes(),
    );
    assert_eq!(updated.status, 200, "PUT /api/settings: {}", updated.text());
    let updated_json = updated.json();
    assert_eq!(updated_json["meeting"]["title"], "SA3#900 CLI Renamed");
    assert_eq!(updated_json["ui"]["bar_color"], "#00ff00");
    assert_no_secret(&updated.text(), "settings response");
    let renamed = get_with_cookie(&socket, "/api/meeting", &jar).json();
    assert_eq!(renamed["title"], "SA3#900 CLI Renamed");
    assert_eq!(renamed["bar_color"], "#00ff00");

    let log = get_with_cookie(&socket, "/api/log", &jar).json();
    assert!(log
        .as_array()
        .expect("log array")
        .iter()
        .any(|item| item["action"] == "note_created"));

    assert_no_secret(&process.stderr(), "meeting stderr");
    process.shutdown();
}

#[test]
fn serve_role_session_entrypoint_uses_same_state_and_routes() {
    let fixture = RoleFixture::new(Role::Session);
    let process = RoleProcess::start(&fixture);
    assert!(process.public_socket.is_none());
    let socket = process.internal_socket.clone();

    // Internal generic manifests remain available on the internal socket.
    let health = get(&socket, "/internal/v1/health").json();
    assert_eq!(health["role"], "session");
    let status = get(&socket, "/internal/v1/status").json();
    assert_eq!(status["role"], "session");
    assert_eq!(status["links"]["status"], "/api/status");
    assert_eq!(get(&socket, "/api/status").status, 404);

    let (jar, csrf) = login(&socket);
    let session = get_with_cookie(&socket, "/api/session", &jar).json();
    assert_eq!(session["authenticated"], true);
    assert_eq!(session["csrf_token"], csrf);
    let health = get_with_cookie(&socket, "/api/health", &jar).json();
    assert_eq!(health["meeting_id"], MEETING_ID);
    let settings = get_with_cookie(&socket, "/api/settings", &jar);
    assert_eq!(settings.status, 200);
    assert!(!settings.text().contains("password\""));
    let unauth = get(&socket, "/api/tdocs");
    assert_eq!(unauth.status, 401);
    process.shutdown();
}

#[test]
fn meeting_cli_rejects_bad_arguments_and_wrong_role_without_binding() {
    let hub = RoleFixture::new(Role::Hub);
    let output = Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(["meeting", "--session", SESSION_ID, "--config"])
        .arg(&hub.config_path)
        .output()
        .expect("run glue meeting with hub config");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("expected `session`"),
        "unexpected stderr: {stderr}"
    );
    assert!(!hub.internal_socket.exists());

    let missing_config = Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(["meeting", "--session", SESSION_ID])
        .output()
        .expect("run glue meeting missing config");
    assert_eq!(missing_config.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing_config.stderr);
    assert!(stderr.contains("missing `--config"), "{stderr}");

    let empty_session = Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(["meeting", "--session", "", "--config"])
        .arg(&hub.config_path)
        .output()
        .expect("run glue meeting empty session");
    assert_eq!(empty_session.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&empty_session.stderr);
    assert!(stderr.contains("must not be empty"), "{stderr}");

    let help = Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(["meeting", "--help"])
        .output()
        .expect("run glue meeting --help");
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        stdout.contains("glue meeting --session <id> --config <session-config>"),
        "{stdout}"
    );
    assert!(!hub.internal_socket.exists());
}
