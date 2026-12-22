//! Offline integration tests for the Hub AIS report page, downloads and Run
//! action over a fake SCAS internal Unix socket.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::Config;
use glue_web::hub::EventQuery;
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-hub-ais-test-token";

const LATEST_JSON_PATH: &str = "/internal/v1/scas/reports/latest.json";
const LATEST_MD_PATH: &str = "/internal/v1/scas/reports/latest.md";
const CSV_PATH: &str = "/internal/v1/scas/reports/refinements.csv";
const RUN_PATH: &str = "/internal/v1/scas/operations/ais-report-update";

#[derive(Debug, Clone)]
struct FakeResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl FakeResponse {
    fn ok_json(value: &Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json; charset=utf-8".to_owned(),
            body: serde_json::to_vec(value).expect("serialize JSON"),
        }
    }

    fn text(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type: content_type.to_owned(),
            body: body.into(),
        }
    }

    fn not_found() -> Self {
        Self::text(404, "text/plain; charset=utf-8", "not found")
    }
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

type RouteMap = Arc<Mutex<HashMap<(String, String), FakeResponse>>>;
type RequestLog = Arc<Mutex<Vec<RecordedRequest>>>;

struct FakeScas {
    socket: PathBuf,
    routes: RouteMap,
    requests: RequestLog,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeScas {
    fn start(dir: &Path, initial: &[(&str, &str, FakeResponse)]) -> Self {
        let socket = dir.join("scas.sock");
        let listener = UnixListener::bind(&socket).expect("bind fake SCAS socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking fake SCAS listener");
        let routes: RouteMap = Arc::new(Mutex::new(HashMap::new()));
        for (method, path, response) in initial {
            routes
                .lock()
                .unwrap()
                .insert(((*method).to_owned(), (*path).to_owned()), response.clone());
        }
        let requests: RequestLog = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_routes = Arc::clone(&routes);
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        handle_connection(stream, &thread_routes, &thread_requests);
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
            routes,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn set(&self, method: &str, path: &str, response: FakeResponse) {
        self.routes
            .lock()
            .unwrap()
            .insert((method.to_owned(), path.to_owned()), response);
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for FakeScas {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    mut stream: std::os::unix::net::UnixStream,
    routes: &RouteMap,
    requests: &RequestLog,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        match stream.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                raw.extend_from_slice(&buffer[..read]);
                if let Some(index) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index;
                }
                if raw.len() > 64 * 1024 {
                    return;
                }
            }
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut content_length = 0_usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    requests.lock().unwrap().push(RecordedRequest {
        method: method.clone(),
        path: path.clone(),
        body,
    });
    let response = routes
        .lock()
        .unwrap()
        .get(&(method, path))
        .cloned()
        .unwrap_or_else(FakeResponse::not_found);
    let reason = match response.status {
        200 => "OK",
        202 => "Accepted",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

fn write_secret(root: &Path) -> PathBuf {
    let path = root.join("operator.token");
    fs::write(&path, format!("{OPERATOR_TOKEN}\n")).expect("operator token");
    path
}

fn hub_config(root: &Path, socket: Option<&Path>, scas_public_url: Option<&str>) -> Config {
    let secret = write_secret(root);
    let state = root.join("state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    let mut toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state.display(),
        public.display(),
        internal.display(),
        secret.display()
    );
    if scas_public_url.is_some() || socket.is_some() {
        toml.push_str("\n[hub]\n");
        if let Some(url) = scas_public_url {
            toml.push_str(&format!("scas_public_url = {url:?}\n"));
        }
        if let Some(socket) = socket {
            toml.push_str(&format!("\n[hub.peers]\nscas = \"{}\"\n", socket.display()));
        }
    }
    Config::from_toml_str(&toml).expect("valid Hub fixture config")
}

fn build_hub(root: &Path, socket: Option<&Path>, scas_public_url: Option<&str>) -> RoleApp {
    build_role_app(hub_config(root, socket, scas_public_url)).expect("build Hub app")
}

fn fixture_payload() -> Value {
    json!({
        "generated_at": "2026-12-15T10:00:00+00:00",
        "inputs": {
            "verz_old": "/srv/state/ais/Verzeichnisse.pdf",
            "verz_new": null,
            "new_source": "latest",
            "ais_version": "AIS-N2-2026-04"
        },
        "specs": [{
            "key": "TS 33.117",
            "doc_number": "33.117",
            "db_doc_number": "33117",
            "old_ver": "17.0.0",
            "new_ver": "17.1.0",
            "old_doc": "33117-k10",
            "new_doc": "33117-k20",
            "status": "changed",
            "changed": 2,
            "added": 1,
            "removed": 0,
            "unchanged": 40
        }],
        "refinements": [{
            "refinement_id": "AIS-33117-001",
            "doc_number": "33.117",
            "db_doc_number": "33117",
            "section_nr": "4.2.3.2.3",
            "test_name": "TC_SCAS_01",
            "valid_as_of": "2026-04-01",
            "old_ver": "17.0.0",
            "new_ver": "17.1.0",
            "old_doc": "33117-k10",
            "new_doc": "33117-k20",
            "baseline_changed": true,
            "changed_fields": ["text"],
            "verdict": "covered_identical",
            "truncated": true,
            "spans": []
        }],
        "non_scas": [],
        "warnings": ["one warning"]
    })
}

const REPORT_MD: &str = "# AIS report\n\nIntro with **bold** text.\n\n## Specs\n\n| Spec | Old | New |\n|---|---|---|\n| 33.117 | 17.0.0 | 17.1.0 |\n\n- one\n- two\n";

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router request");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .expect("GET")
}

async fn get_text(router: &Router, path: &str) -> (StatusCode, HeaderMap, String) {
    let (status, headers, body) = send(router, get(path)).await;
    (
        status,
        headers,
        String::from_utf8(body).expect("utf-8 body"),
    )
}

#[derive(Default)]
struct CookieJar {
    values: HashMap<String, String>,
}

impl CookieJar {
    fn absorb(&mut self, headers: &HeaderMap) {
        for value in headers.get_all(header::SET_COOKIE) {
            let text = value.to_str().expect("ascii set-cookie");
            let pair = text.split(';').next().expect("cookie pair").trim();
            let (name, value) = pair.split_once('=').expect("cookie name=value");
            let cleared = text
                .to_ascii_lowercase()
                .split(';')
                .any(|part| part.trim() == "max-age=0");
            if value.is_empty() || cleared {
                self.values.remove(name);
            } else {
                self.values.insert(name.to_owned(), value.to_owned());
            }
        }
    }

    fn header_value(&self) -> Option<String> {
        if self.values.is_empty() {
            return None;
        }
        Some(
            self.values
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn request_with_jar(method: &str, uri: &str, body: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("form request")
}

fn get_with_jar(uri: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).expect("GET")
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("csrf hidden field") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

fn extract_location(headers: &HeaderMap) -> String {
    headers
        .get(header::LOCATION)
        .expect("Location header")
        .to_str()
        .expect("ascii location")
        .to_owned()
}

async fn login_and_get_ais_csrf(router: &Router, jar: &mut CookieJar) -> String {
    let (status, headers, body) = get_text(router, "/login").await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    let csrf = extract_csrf(&body);
    let request = request_with_jar(
        "POST",
        "/login",
        &format!("token={OPERATOR_TOKEN}&_csrf={csrf}"),
        jar,
    );
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);
    let request = get_with_jar("/ais-report", jar);
    let (status, _, body) = send(router, request).await;
    assert_eq!(status, StatusCode::OK);
    extract_csrf(&String::from_utf8(body).expect("page html"))
}

#[tokio::test]
async fn hub_ais_report_page_renders_meta_refinements_markdown_and_links() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake = FakeScas::start(
        dir.path(),
        &[
            (
                "GET",
                LATEST_JSON_PATH,
                FakeResponse::ok_json(&fixture_payload()),
            ),
            (
                "GET",
                LATEST_MD_PATH,
                FakeResponse::text(200, "text/markdown; charset=utf-8", REPORT_MD),
            ),
        ],
    );
    let app = build_hub(
        dir.path(),
        Some(&fake.socket),
        Some("https://scas.example/"),
    );
    let router = app.public.expect("hub public router");
    let (status, headers, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
    assert!(!body.contains("<style"));
    assert!(!body.contains(" style="));
    assert!(!body.contains("<script>"));
    assert!(!body.contains("onclick="));
    assert!(!body.contains("onsubmit="));

    // Shell/navigation
    assert!(body.contains("class=\"skip-link\" href=\"#main\""));
    assert!(body.contains("main id=\"main\""));
    assert!(body.contains("href=\"/ais-report\""));
    assert!(body.contains(">AIS report</a>"));
    assert!(body.contains("aria-current=\"page\""));

    // Meta line
    assert!(body.contains("<time datetime=\"2026-12-15T10:00:00+00:00\" data-timestamp=\"2026-12-15T10:00:00+00:00\">2026-12-15 10:00</time>"));
    assert!(body.contains("AIS version AIS-N2-2026-04"));
    assert!(body.contains("Verzeichnisse Verzeichnisse.pdf"));
    assert!(body.contains("1 warning"));
    assert!(body.contains("Download Markdown"));
    assert!(body.contains("Download refinements CSV"));
    assert!(body.contains("/ais-report/report.md"));
    assert!(body.contains("/ais-report/refinements.csv"));
    assert!(body.contains("one warning"));

    // Refinement row
    assert!(body.contains("AIS-33117-001"));
    assert!(body.contains("33.117"));
    assert!(body.contains("33117"));
    assert!(body.contains("TC_SCAS_01"));
    assert!(body.contains("§4.2.3.2.3"));
    assert!(body.contains("<span class=\"pill pill-warn\">covered_identical</span>"));
    assert!(body.contains("<span class=\"pill pill-warn\">yes</span>"));
    assert!(body.contains("<span class=\"pill pill-warn\">truncated</span>"));
    assert!(body.contains("href=\"https://scas.example/33117/33117-k10/33117-k20#4.2.3.2.3\" target=\"_blank\" rel=\"noreferrer\""));
    assert!(body.contains("href=\"https://scas.example/33117/33117-k20#4.2.3.2.3\" target=\"_blank\" rel=\"noreferrer\""));
    assert!(body.contains(">Compare</a>"));
    assert!(body.contains(">Test</a>"));

    // Markdown full report
    assert!(body.contains("Full report"));
    assert!(body.contains("download as Markdown"));
    assert!(body.contains("<h2 id=\"specs\">Specs</h2>"));
    assert!(body.contains("<table>"));
    assert!(body.contains("<td>33.117</td>"));
    assert!(body.contains("<li>one</li>"));
    assert!(body.contains("<strong>bold</strong>"));
    assert!(!body.contains("# AIS report"));
    assert!(body.contains("class=\"report-layout has-toc\""));
    assert!(body.contains("class=\"report-toc\""));
    assert!(body.contains("href=\"#specs\""));
}

#[tokio::test]
async fn hub_ais_report_path_prefix_builds_local_links() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake = FakeScas::start(
        dir.path(),
        &[(
            "GET",
            LATEST_JSON_PATH,
            FakeResponse::ok_json(&fixture_payload()),
        )],
    );
    let app = build_hub(dir.path(), Some(&fake.socket), Some("/scas/"));
    let router = app.public.expect("hub public router");
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(
        "href=\"/scas/33117/33117-k10/33117-k20#4.2.3.2.3\" target=\"_blank\" rel=\"noreferrer\""
    ));
    assert!(body
        .contains("href=\"/scas/33117/33117-k20#4.2.3.2.3\" target=\"_blank\" rel=\"noreferrer\""));
}

#[tokio::test]
async fn hub_ais_report_keep_as_is_plain_doc_ids_and_missing_markdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut payload = fixture_payload();
    payload["refinements"][0]["verdict"] = json!("still_open");
    payload["refinements"][0]["baseline_changed"] = json!(false);
    let fake = FakeScas::start(
        dir.path(),
        &[("GET", LATEST_JSON_PATH, FakeResponse::ok_json(&payload))],
    );
    let app = build_hub(dir.path(), Some(&fake.socket), None);
    let router = app.public.expect("hub public router");
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<span class=\"pill pill-ok\">KEEP_AS_IS</span>"));
    assert!(body.contains("<span class=\"pill pill-ok\">no</span>"));
    assert!(!body.contains("still_open"));
    assert!(body.contains("33117-k10"));
    assert!(body.contains("33117-k20"));
    assert!(!body.contains("/33117/33117-k10/33117-k20"));
    assert!(!body.contains(">Compare<"));
    assert!(body.contains("No Markdown report"));
    assert!(!body.contains("Download Markdown"));
    assert!(!body.contains("Full report"));
}

#[tokio::test]
async fn hub_ais_report_markdown_toc_slugs_and_chapter2_links() {
    let dir = tempfile::tempdir().expect("tempdir");
    let markdown = concat!(
        "# AIS report\n\n",
        "## 2. SCAS test-case changes per document\n\n",
        "### TS 33.117: 17.0.0 → 17.1.0\n\n",
        "| Status | Section | Test | Changed fields |\n",
        "|---|---|---|---|\n",
        "| changed | 4.2.3.2.3 | TC_SCAS_01 | Purpose |\n\n",
        "## Specs\n\n",
        "### Detail\n\n",
        "#### Deep\n\n",
        "## Specs\n\n",
        "<span class=\"raw\">raw html</span>\n"
    );
    let fake = FakeScas::start(
        dir.path(),
        &[
            (
                "GET",
                LATEST_JSON_PATH,
                FakeResponse::ok_json(&fixture_payload()),
            ),
            (
                "GET",
                LATEST_MD_PATH,
                FakeResponse::text(200, "text/markdown; charset=utf-8", markdown),
            ),
        ],
    );
    let app = build_hub(
        dir.path(),
        Some(&fake.socket),
        Some("https://scas.example/"),
    );
    let router = app.public.expect("hub public router");
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    let heading_url = "https://scas.example/33117/33117-k10/33117-k20";
    let row_url = format!("{heading_url}#4.2.3.2.3");
    assert!(body.contains(&format!(
        "href=\"{heading_url}\" target=\"_blank\" rel=\"noreferrer\""
    )));
    assert!(body.contains(&format!(
        "href=\"{row_url}\" target=\"_blank\" rel=\"noreferrer\""
    )));
    assert!(body.contains("Compare</a>"));
    assert!(body.contains("id=\"specs\""));
    assert!(body.contains("id=\"specs_1\""));
    assert!(body.contains("id=\"detail\""));
    assert!(body.contains("id=\"deep\""));
    assert!(body.contains("href=\"#specs\""));
    assert!(body.contains("href=\"#specs_1\""));
    assert!(body.contains("href=\"#detail\""));
    assert!(!body.contains("href=\"#deep\""));
    assert!(
        body.contains("<div class=\"report-layout has-toc\">")
            || body.contains("class=\"report-layout has-toc\"")
    );
    assert!(body.contains("<span class=\"raw\">raw html</span>"));
    assert!(!body.contains("# AIS report"));
}

#[tokio::test]
async fn hub_ais_report_filter_sort_links_and_empty_states() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut payload = fixture_payload();
    let mut second = payload["refinements"][0].clone();
    second["refinement_id"] = json!("AIS-33117-002");
    second["test_name"] = json!("TC_SCAS_02");
    second["verdict"] = json!("still_open");
    second["baseline_changed"] = json!(false);
    payload["refinements"].as_array_mut().unwrap().push(second);
    let fake = FakeScas::start(
        dir.path(),
        &[("GET", LATEST_JSON_PATH, FakeResponse::ok_json(&payload))],
    );
    let app = build_hub(dir.path(), Some(&fake.socket), None);
    let router = app.public.expect("hub public router");

    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("KEEP_AS_IS"));
    assert!(body.contains("covered_identical"));

    let (_, _, filtered) = get_text(&router, "/ais-report?verdict=KEEP_AS_IS").await;
    assert!(filtered.contains("AIS-33117-002"));
    assert!(!filtered.contains("AIS-33117-001"));
    assert!(!filtered.contains("still_open"));
    assert!(filtered.contains("verdict=KEEP_AS_IS"));
    assert!(filtered.contains("sort=refinement_id"));
    assert!(filtered.contains("Clear"));

    let (_, _, sorted_desc) = get_text(&router, "/ais-report?sort=refinement_id&dir=desc").await;
    assert!(
        sorted_desc.find("AIS-33117-002").unwrap() < sorted_desc.find("AIS-33117-001").unwrap()
    );

    let (_, _, no_match) = get_text(&router, "/ais-report?verdict=no_such").await;
    assert!(no_match.contains("No refinements match this verdict filter"));
    assert!(no_match.contains("Clear filter"));

    let empty = json!({
        "generated_at": "2026-12-15T10:00:00+00:00",
        "inputs": {},
        "specs": [],
        "refinements": [],
        "warnings": []
    });
    fake.set("GET", LATEST_JSON_PATH, FakeResponse::ok_json(&empty));
    let (status, _, empty_body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(empty_body.contains("No refinements in this report."));
    assert!(empty_body.contains("0 warnings"));
    assert!(empty_body.contains("AIS version —"));
    assert!(empty_body.contains("Verzeichnisse —"));
}

#[tokio::test]
async fn hub_ais_report_unavailable_for_missing_unreachable_or_invalid_peer() {
    // No SCAS peer configured.
    let dir = tempfile::tempdir().expect("tempdir");
    let app = build_hub(dir.path(), None, None);
    let router = app.public.expect("hub public router");
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_lowercase().contains("no report available"));
    assert!(body.contains("ais_report"));
    assert!(body.contains("SCAS"));

    // Configured peer socket does not exist.
    let unreachable_root = dir.path().join("unreachable");
    fs::create_dir_all(&unreachable_root).expect("unreachable root");
    let missing_socket = dir.path().join("missing-scas.sock");
    let app = build_hub(&unreachable_root, Some(&missing_socket), None);
    let router = app.public.expect("hub public router");
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_lowercase().contains("no report available"));
    assert!(body.contains("ais_report"));

    // Peer returns 404 or invalid JSON.
    let fake_dir = tempfile::tempdir().expect("tempdir");
    let fake = FakeScas::start(fake_dir.path(), &[]);
    let app = build_hub(fake_dir.path(), Some(&fake.socket), None);
    let router = app.public.expect("hub public router");
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_lowercase().contains("no report available"));

    fake.set(
        "GET",
        LATEST_JSON_PATH,
        FakeResponse::text(200, "application/json", "{not json"),
    );
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_lowercase().contains("no report available"));

    fake.set(
        "GET",
        LATEST_JSON_PATH,
        FakeResponse::text(200, "application/json", "[]"),
    );
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_lowercase().contains("no report available"));
}

#[tokio::test]
async fn hub_ais_report_downloads_proxy_scas_and_ignore_local_decoy_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake = FakeScas::start(
        dir.path(),
        &[
            (
                "GET",
                LATEST_MD_PATH,
                FakeResponse::text(200, "text/markdown; charset=utf-8", "# API markdown\n"),
            ),
            (
                "GET",
                CSV_PATH,
                FakeResponse::text(
                    200,
                    "text/csv; charset=utf-8",
                    "refinement_id,doc_number\r\nAIS-1,33.117\r\n",
                ),
            ),
        ],
    );
    // Decoy files in Hub state that must never be read.
    let hub_state = dir.path().join("state");
    fs::create_dir_all(hub_state.join("reports")).expect("decoy reports dir");
    fs::write(hub_state.join("reports/latest.md"), "disk decoy markdown").expect("decoy md");
    fs::write(hub_state.join("reports/latest.json"), "{}").expect("decoy json");
    let app = build_hub(dir.path(), Some(&fake.socket), None);
    let router = app.public.expect("hub public router");

    let (status, headers, body) = send(&router, get("/ais-report/report.md")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(String::from_utf8(body).unwrap(), "# API markdown\n");
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/markdown; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"ais-n2-report.md\""
    );

    let (status, headers, body) = send(&router, get("/ais-report/refinements.csv")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        String::from_utf8(body).unwrap(),
        "refinement_id,doc_number\r\nAIS-1,33.117\r\n"
    );
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/csv; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"ais-n2-refinements.csv\""
    );

    let paths: Vec<(String, String)> = fake
        .requests()
        .into_iter()
        .map(|request| (request.method, request.path))
        .collect();
    assert!(paths.contains(&("GET".to_owned(), LATEST_MD_PATH.to_owned())));
    assert!(paths.contains(&("GET".to_owned(), CSV_PATH.to_owned())));

    fake.set("GET", LATEST_MD_PATH, FakeResponse::not_found());
    fake.set("GET", CSV_PATH, FakeResponse::not_found());
    let (status, _, _) = send(&router, get("/ais-report/report.md")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(&router, get("/ais-report/refinements.csv")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    fake.set(
        "GET",
        LATEST_MD_PATH,
        FakeResponse::text(200, "text/markdown", [0xff, 0xfe]),
    );
    let (status, _, _) = send(&router, get("/ais-report/report.md")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No peer configured: downloads are 404, not local reads.
    let no_peer_dir = tempfile::tempdir().expect("tempdir");
    let app = build_hub(no_peer_dir.path(), None, None);
    let router = app.public.expect("hub public router");
    let (status, _, _) = send(&router, get("/ais-report/report.md")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(&router, get("/ais-report/refinements.csv")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn hub_ais_report_run_button_auth_csrf_proxy_and_audit_events() {
    let dir = tempfile::tempdir().expect("tempdir");
    let accepted = json!({
        "id": 7,
        "kind": "scas.ais_report_update",
        "status": "queued"
    });
    let fake = FakeScas::start(
        dir.path(),
        &[
            (
                "GET",
                LATEST_JSON_PATH,
                FakeResponse::ok_json(&fixture_payload()),
            ),
            (
                "POST",
                RUN_PATH,
                FakeResponse::text(
                    202,
                    "application/json; charset=utf-8",
                    serde_json::to_vec(&accepted).unwrap(),
                ),
            ),
        ],
    );
    let app = build_hub(dir.path(), Some(&fake.socket), None);
    let router = app.public.clone().expect("hub public router");

    // Unauthenticated page shows login link, no form.
    let (status, _, body) = get_text(&router, "/ais-report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Log in to run AIS report"));
    assert!(body.contains("href=\"/login?next=/ais-report\""));
    assert!(!body.contains("action=\"/ais-report/run\""));

    // Unauthenticated POST is rejected with 401.
    let anonymous = CookieJar::default();
    let request = request_with_jar(
        "POST",
        "/ais-report/run",
        "_csrf=x&next=/ais-report",
        &anonymous,
    );
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let mut jar = CookieJar::default();
    let csrf = login_and_get_ais_csrf(&router, &mut jar).await;

    let (status, _, page) = {
        let request = get_with_jar("/ais-report", &jar);
        let (status, _, body) = send(&router, request).await;
        (status, HeaderMap::new(), String::from_utf8(body).unwrap())
    };
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("action=\"/ais-report/run\""));
    assert!(page.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));
    assert!(page.contains("name=\"next\" value=\"/ais-report\""));
    assert!(page.contains("data-confirm=\"Run AIS report?\""));
    assert!(page.contains(">Run AIS report</button>"));

    // Missing/invalid CSRF is rejected with 403.
    let request = request_with_jar(
        "POST",
        "/ais-report/run",
        "_csrf=wrong&next=/ais-report",
        &jar,
    );
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Valid operator run submits the Hub operation and redirects.
    let request = request_with_jar(
        "POST",
        "/ais-report/run",
        &format!("_csrf={csrf}&next=/ais-report"),
        &jar,
    );
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/ais-report");

    let runtime = app.state.hub().expect("hub runtime").clone();
    let operations = runtime.list_operations(10).expect("list operations");
    let operation = operations
        .iter()
        .find(|operation| operation.kind == "scas.ais_report")
        .expect("Hub AIS operation recorded");
    assert_eq!(operation.resource.as_deref(), Some("ais_report"));
    assert_eq!(operation.requested_by.as_deref(), Some("operator"));
    let finished = runtime
        .runner()
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal operation");
    assert_eq!(finished.status.as_str(), "succeeded", "{finished:?}");
    assert!(finished
        .result
        .as_deref()
        .unwrap_or("")
        .contains("\"id\":7"));

    let events = runtime
        .runner()
        .events()
        .for_operation(operation.id, 100)
        .expect("operation events");
    for kind in [
        "operation.queued",
        "operation.started",
        "operation.succeeded",
    ] {
        assert!(
            events.iter().any(|event| event.kind == kind),
            "missing Hub audit event {kind}: {events:?}"
        );
    }

    let run_requests: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == RUN_PATH)
        .collect();
    assert_eq!(run_requests.len(), 1);
    assert_eq!(run_requests[0].body, b"{}");

    // Unsafe next falls back to /ais-report.
    let request = request_with_jar(
        "POST",
        "/ais-report/run",
        &format!("_csrf={csrf}&next=https%3A%2F%2Fevil.example%2F"),
        &jar,
    );
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/ais-report");

    // Activity page shows the Hub operation.
    let (status, _, activity) = get_text(&router, "/activity").await;
    assert_eq!(status, StatusCode::OK);
    assert!(activity.contains("scas.ais_report"));
    assert!(activity.contains("ais_report"));

    let aggregated = runtime
        .query_events(&EventQuery {
            limit: 50,
            ..EventQuery::default()
        })
        .expect("events");
    let _ = aggregated;
}

#[tokio::test]
async fn hub_ais_report_run_peer_errors_and_missing_peer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake = FakeScas::start(
        dir.path(),
        &[(
            "POST",
            RUN_PATH,
            FakeResponse::text(500, "text/plain", "SCAS exploded"),
        )],
    );
    let app = build_hub(dir.path(), Some(&fake.socket), None);
    let router = app.public.clone().expect("hub public router");
    let mut jar = CookieJar::default();
    let csrf = login_and_get_ais_csrf(&router, &mut jar).await;
    let request = request_with_jar(
        "POST",
        "/ais-report/run",
        &format!("_csrf={csrf}&next=/ais-report"),
        &jar,
    );
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/ais-report");

    let runtime = app.state.hub().expect("hub runtime").clone();
    let operation = runtime
        .list_operations(10)
        .expect("operations")
        .into_iter()
        .find(|operation| operation.kind == "scas.ais_report")
        .expect("operation");
    let finished = runtime
        .runner()
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status.as_str(), "failed");
    let error = finished.error.unwrap_or_default();
    assert!(error.contains("HTTP 500"), "{error}");
    assert!(error.contains("SCAS exploded"), "{error}");

    // Missing peer returns a clear error and creates no operation.
    let missing_dir = tempfile::tempdir().expect("tempdir");
    let missing_socket = missing_dir.path().join("missing.sock");
    let app = build_hub(missing_dir.path(), Some(&missing_socket), None);
    let router = app.public.clone().expect("hub public router");
    let mut jar = CookieJar::default();
    let csrf = login_and_get_ais_csrf(&router, &mut jar).await;
    let request = request_with_jar(
        "POST",
        "/ais-report/run",
        &format!("_csrf={csrf}&next=/ais-report"),
        &jar,
    );
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("SCAS peer is unavailable"));
    assert!(app
        .state
        .hub()
        .unwrap()
        .list_operations(10)
        .unwrap()
        .is_empty());
}
