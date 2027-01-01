//! Offline integration tests for the Hub landing and health SSR pages (HUB-07).
//!
//! Fixtures use temporary state directories and local loopback HTTP /
//! Unix-socket fakes only; no external network is contacted.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use askama::Template;
use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use glue_core::config::Config;
use glue_core::task::SubmitOutcome;
use glue_web::hub::DummyOperationRequest;
use glue_web::hub_actions::HubActions;
use glue_web::hub_daily::run_daily_with;
use glue_web::hub_pages::{build_health_view, build_home_view, safe_href};
use glue_web::templates::{HomeTemplate, PageShell};
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-hub-pages-test-token";
const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

fn hub_config(root: &Path, extra: &str) -> Config {
    fs::create_dir_all(root).expect("create root");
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

fn build_hub(config: Config) -> RoleApp {
    build_role_app(config).expect("build hub app")
}

fn at(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn now_utc() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"))
}

fn manifest_json(name: &str, role: &str, health_ok: bool, detail: &str, counts: Value) -> String {
    json!({
        "name": name,
        "role": role,
        "version": "0.1.0",
        "health": { "ok": health_ok, "detail": detail },
        "data": {
            "updated_at": "2026-01-01T00:00:00Z",
            "counts": counts
        },
        "capabilities": ["search", "status"],
        "links": { "home": "/", "health": "/healthz", "status": "/api/status" }
    })
    .to_string()
}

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
        .expect("GET request")
}

// ---------------------------------------------------------------------------
// Fake Unix-socket peer server
// ---------------------------------------------------------------------------

struct FakeUnix {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeUnix {
    fn start<F>(socket: PathBuf, handler: F) -> Self
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).expect("create peer socket parent");
        }
        let listener = UnixListener::bind(&socket).expect("bind fake peer socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking fake peer socket");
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
                        requests_thread
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .push(target.clone());
                        let (status, body) = handler(&method, &target);
                        write_unix_response(&mut stream, status, &body);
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

impl Drop for FakeUnix {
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
    let mut parts = head.lines().next()?.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    Some((method, target))
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn write_unix_response(stream: &mut UnixStream, status: u16, body: &str) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// Fake loopback HTTP app server
// ---------------------------------------------------------------------------

struct RawResponse {
    status: u16,
    body: Vec<u8>,
}

impl RawResponse {
    fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            body: body.into(),
        }
    }

    fn status(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            body: body.into(),
        }
    }
}

struct FakeHttp {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeHttp {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str) -> RawResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake HTTP");
        listener
            .set_nonblocking(true)
            .expect("nonblocking fake HTTP listener");
        let addr = listener.local_addr().expect("fake HTTP address");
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
                        let mut buffer = Vec::new();
                        let mut chunk = [0_u8; 2048];
                        let header_end = loop {
                            match stream.read(&mut chunk) {
                                Ok(0) => break None,
                                Ok(read) => {
                                    buffer.extend_from_slice(&chunk[..read]);
                                    if let Some(position) =
                                        buffer.windows(4).position(|window| window == b"\r\n\r\n")
                                    {
                                        break Some(position);
                                    }
                                    if buffer.len() > 64 * 1024 {
                                        break None;
                                    }
                                }
                                Err(_) => break None,
                            }
                        };
                        let Some(header_end) = header_end else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buffer[..header_end]);
                        let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
                        let _method = parts.next().unwrap_or_default();
                        let target = parts.next().unwrap_or_default().to_owned();
                        requests_thread
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .push(target.clone());
                        let response = handler(&target);
                        write_tcp_response(&mut stream, &response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            requests,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FakeHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_tcp_response(stream: &mut std::net::TcpStream, response: &RawResponse) {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason_phrase(response.status),
        response.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

fn row_snippet<'a>(html: &'a str, marker: &str) -> &'a str {
    let start = html.find(marker).expect("row marker");
    let rest = &html[start..];
    let end = rest.find("</tr>").map(|end| end + 5).unwrap_or(rest.len());
    &rest[..end]
}

// ---------------------------------------------------------------------------
// Landing page
// ---------------------------------------------------------------------------

#[tokio::test]
async fn home_page_renders_overview_daily_tools_inventory_and_recent_activity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let specs_socket = root.join("run/specs.sock");
    let stats_socket = root.join("run/stats.sock");
    let down_socket = root.join("run/down.sock");

    let app_http = FakeHttp::start(|target| match target {
        "/health/good" => RawResponse::ok("ok"),
        "/health/bad" => RawResponse::status(500, "server exploded <script>alert(1)</script>"),
        "/status/good" => RawResponse::ok(manifest_json(
            "Good Manifest",
            "custom",
            true,
            "Good app healthy",
            json!({ "widgets": 2 }),
        )),
        other => RawResponse::status(404, format!("unknown {other}")),
    });
    let base = format!("http://{}", app_http.addr);

    let extra = format!(
        r#"
[hub.jobs.daily_ok]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "true"]

[[hub.meeting_windows]]
label = "Active <b>Meeting</b>"
start = "2020-01-01T00:00:00+00:00"
end = "2030-01-01T00:00:00+00:00"

[[hub.meeting_windows]]
label = "Past Meeting"
start = "1990-01-01T00:00:00+00:00"
end = "1990-01-02T00:00:00+00:00"

[[hub.meeting_windows]]
label = "Future Meeting"
start = "2090-01-01T00:00:00+00:00"
end = "2090-01-02T00:00:00+00:00"

[hub.peers]
specs = "{}"
stats = "{}"
down = "{}"

[[hub.apps]]
name = "Good App"
url = "{base}/app"
description = "Good <script>alert(2)</script> description"
category = "Specifications"
icon = "logos/good.svg"
health_url = "{base}/health/good"
status_url = "{base}/status/good"

[[hub.apps]]
name = "Bad App"
url = "/bad"
description = "Broken app"
category = "SCAS"
health_url = "{base}/health/bad"

[[hub.apps]]
name = "No Probe"
url = "/noprobe"
health_url = "/healthz"
"#,
        specs_socket.display(),
        stats_socket.display(),
        down_socket.display(),
    );
    let config = hub_config(root, &extra);

    let specs_manifest = manifest_json(
        "Spec <i>Butler</i>",
        "specs",
        true,
        "Index is healthy",
        json!({ "pdfs": 3, "docx": 1, "specs": 4 }),
    );
    let stats_manifest = manifest_json(
        "3GPP Stats",
        "stats",
        true,
        "Stats healthy",
        json!({ "meetings": 9 }),
    );
    let stats_status = json!({
        "latest_run": {
            "run_id": "run-abc",
            "recipe": "attendance.roles_pie",
            "status": "succeeded",
            "created_at": "2026-12-23T11:00:00Z"
        }
    })
    .to_string();
    let specs = FakeUnix::start(specs_socket, move |_, target| match target {
        "/internal/v1/status" => (200, specs_manifest.clone()),
        path if path.starts_with("/internal/v1/events") => {
            (200, json!({"events": [], "count": 0}).to_string())
        }
        _ => (404, "{}".to_owned()),
    });
    let stats_status_for_handler = stats_status.clone();
    let stats_manifest_for_handler = stats_manifest.clone();
    let stats = FakeUnix::start(stats_socket, move |_, target| match target {
        "/internal/v1/status" => (200, stats_manifest_for_handler.clone()),
        "/internal/v1/stats/status" => (200, stats_status_for_handler.clone()),
        path if path.starts_with("/internal/v1/events") => {
            (200, json!({"events": [], "count": 0}).to_string())
        }
        _ => (404, "{}".to_owned()),
    });

    let app = build_hub(config.clone());
    let router = app.public.as_ref().expect("public router");
    let runtime = app.state.hub().expect("hub runtime").clone();

    // Seed the latest daily report via the real orchestrator.
    let report = run_daily_with(
        &config,
        runtime.clone(),
        at("2026-12-23T12:00:00Z"),
        |_, _, _| Ok(false),
    )
    .expect("run daily");
    assert_eq!(report.ran_at, "2026-12-23T12:00:00Z");
    assert!(!report.notified);

    // Submit and pull a dummy operation so recent operations/changes render.
    let outcome = runtime
        .submit_dummy(&DummyOperationRequest::default())
        .expect("submit dummy");
    let SubmitOutcome::Accepted(operation) = outcome else {
        panic!("expected accepted dummy operation");
    };
    runtime
        .runner()
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait dummy")
        .expect("dummy terminal");
    let _ = runtime.pull_all();

    let (status, headers, body) = send(router, get("/")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("CSP header")
            .to_str()
            .unwrap(),
        CSP
    );
    let html = String::from_utf8(body).expect("html");

    // Shell / accessibility / no inline assets.
    assert!(html.contains("<h1>Hub</h1>"));
    assert!(html.contains(
        "<img class=\"page-title-icon\" src=\"/static/logos/hub.svg\" alt=\"\" width=\"32\" height=\"32\">"
    ));
    assert!(
        html.contains("<link rel=\"icon\" type=\"image/svg+xml\" href=\"/static/logos/hub.svg\">")
    );
    assert!(html.contains(
        "<link rel=\"alternate icon\" type=\"image/x-icon\" href=\"/static/logos/hub.ico\">"
    ));
    assert!(html.contains("Glue overview"));
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(html.contains("scope=\"col\""));
    assert!(!html.contains("<script>"), "no inline scripts");
    assert!(!html.contains("style="), "no inline styles");

    // Overview keeps only the tools grid and a brief status chip linking to Health.
    assert!(!html.contains("Active meeting windows"));
    assert!(!html.contains("Active &lt;b&gt;Meeting&lt;/b&gt;"));
    assert!(!html.contains("Past Meeting"));
    assert!(!html.contains("Future Meeting"));
    assert!(!html.contains("id=\"warnings-heading\""));
    assert!(!html.contains("id=\"services-heading\""));
    assert!(!html.contains("Last daily run"));
    assert!(!html.contains("Inventory summary"));
    assert!(!html.contains("Latest analytics"));
    assert!(!html.contains("run-abc"));
    assert!(!html.contains("service:Bad App"));
    assert!(!html.contains("Spec PDFs"));
    assert!(html.contains("data-overview-status"));
    assert!(html.contains("3 ok · 2 failed · 1 no URL · 2 warnings"));
    assert!(html.contains("&lt;script&gt;alert(2)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(2)"));

    // Tools grid: at the top of overview content, before Overview, with app icons.
    let tools_pos = html.find("id=\"tools-heading\"").expect("tools");
    let overview_pos = html.find("id=\"overview-heading\"").expect("overview");
    assert!(tools_pos < overview_pos);
    assert!(html.contains(
        "<img class=\"app-icon\" src=\"/static/logos/good.svg\" alt=\"\" width=\"36\" height=\"36\">"
    ));
    for icon in [
        "analytics.svg",
        "ais-report.svg",
        "meetings.svg",
        "mail.svg",
        "health.svg",
        "activity.svg",
    ] {
        assert!(
            html.contains(&format!("src=\"/static/logos/{icon}\"")),
            "missing tool tile icon {icon}"
        );
    }
    assert!(html.contains("Good App"));
    assert!(html.contains(&format!("href=\"{base}/app\"")));
    assert!(html.contains("target=\"_blank\" rel=\"noopener noreferrer\""));
    assert!(html.contains("href=\"/health\""));
    assert!(html.contains("href=\"/activity\""));
    assert!(html.contains("href=\"/analytics\""));
    assert!(html.contains("href=\"/ais-report\""));
    assert!(html.contains("href=\"/meetings\""));
    assert!(html.contains("href=\"/mail\""));
    assert!(html.contains("No Probe"));
    assert!(!html.contains("javascript:"));

    // Existing recent operations/changes sections remain visible.
    assert!(html.contains("Recent operations"));
    assert!(html.contains("Recent changes"));
    assert!(html.contains("dummy"));
    assert!(html.contains("operation.succeeded"));
    assert!(html.contains("Latest Hub operations"));
    assert!(html.contains("Latest aggregated events"));

    // Detailed status now lives on Health.
    let (status, _, health_body) = send(router, get("/health")).await;
    assert_eq!(status, StatusCode::OK);
    let health_html = String::from_utf8(health_body).expect("health html");
    assert!(health_html.contains("Active meeting windows"));
    assert!(health_html.contains("Active &lt;b&gt;Meeting&lt;/b&gt;"));
    assert!(!health_html.contains("Active <b>Meeting</b>"));
    assert!(!health_html.contains("Past Meeting"));
    assert!(!health_html.contains("Future Meeting"));
    assert!(health_html.contains("service:Bad App"));
    assert!(health_html.contains("service:down"));
    assert!(health_html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!health_html.contains("<script>alert(1)"));
    assert!(!health_html.contains("<script>alert(2)"));
    assert!(health_html.contains("Spec &lt;i&gt;Butler&lt;/i&gt;"));
    assert!(!health_html.contains("Spec <i>Butler</i>"));
    assert!(health_html.contains("Last daily run"));
    assert!(health_html.contains("data-health-daily"));
    assert!(health_html.contains("datetime=\"2026-12-23T12:00:00Z\""));
    assert!(health_html.contains("2026-12-23 12:00"));
    assert!(health_html.contains("1 ok, 0 failed, 0 busy"));
    assert!(health_html.contains("Notified: no"));
    assert!(health_html.contains("daily_ok"));
    assert!(health_html.contains("href=\"/activity\""));
    assert!(health_html.contains("Inventory summary"));
    assert!(health_html.contains("Spec PDFs"));
    assert!(health_html.contains("class=\"grid cols-auto\""));
    assert!(health_html.contains("health-service-tile"));
    assert!(health_html.contains("data-service-card=\"Spec &lt;i&gt;Butler&lt;/i&gt;\""));

    // Direct view-model assertions at a fixed time.
    let view = build_home_view(&config, Some(runtime.as_ref()), at("2026-12-23T12:00:00Z"));
    assert_eq!(view.services_ok, 3);
    assert_eq!(view.services_failed, 2);
    assert_eq!(view.services_no_url, 1);
    assert_eq!(view.warnings_count, 2);
    let card = view
        .tools
        .iter()
        .find(|card| card.name == "Good App")
        .expect("good app card");
    assert_eq!(card.url, format!("{base}/app"));
    assert!(card.external);
    assert_eq!(card.status_label.as_deref(), Some("ok"));
    let no_probe = view
        .tools
        .iter()
        .find(|card| card.name == "No Probe")
        .expect("no probe card");
    assert_eq!(no_probe.status_label.as_deref(), Some("no URL"));
    assert_eq!(no_probe.status_class, "pill-muted");

    let health_view =
        build_health_view(&config, Some(runtime.as_ref()), at("2026-12-23T12:00:00Z"));
    assert_eq!(health_view.services_ok, 3);
    assert_eq!(health_view.services_failed, 2);
    assert_eq!(health_view.services_no_url, 1);
    assert_eq!(health_view.warnings_count, 2);
    assert_eq!(health_view.warnings.len(), 2);
    assert_eq!(health_view.active_meetings, vec!["Active <b>Meeting</b>"]);
    assert_eq!(health_view.daily.daily_job_count, 1);
    assert!(health_view.daily.has_report);
    assert_eq!(health_view.daily.ran_at, "2026-12-23T12:00:00Z");
    assert_eq!(health_view.daily.ran_at_display, "2026-12-23 12:00");
    assert_eq!(health_view.daily.status_summary, "1 ok, 0 failed, 0 busy");
    assert!(!health_view.daily.failed);
    assert!(!health_view.daily.notified);
    assert_eq!(health_view.daily.results.len(), 1);
    assert_eq!(health_view.daily.results[0].name, "daily_ok");
    assert_eq!(health_view.daily.results[0].status, "ok");
    let inventory: std::collections::BTreeMap<&str, u64> = health_view
        .inventory_summary
        .iter()
        .map(|item| (item.label.as_str(), item.value))
        .collect();
    assert_eq!(inventory["Spec PDFs"], 3);
    assert_eq!(inventory["Services"], 6);

    let specs_requests = specs
        .requests
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert!(specs_requests
        .iter()
        .any(|target| target == "/internal/v1/status"));
    let stats_requests = stats
        .requests
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert!(!stats_requests
        .iter()
        .any(|target| target == "/internal/v1/stats/status"));
    assert!(app_http
        .requests
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
        .any(|target| target == "/health/good"));
}

#[tokio::test]
async fn home_page_empty_fixture_has_no_external_links_or_inline_assets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let config = hub_config(root, "");
    let app = build_hub(config);
    let router = app.public.as_ref().expect("public router");

    let (status, headers, body) = send(router, get("/")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("CSP header")
            .to_str()
            .unwrap(),
        CSP
    );
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("<h1>Hub</h1>"));
    assert!(!html.contains("Daily has not run yet."));
    assert!(html.contains("0 ok · 0 failed · 0 no URL · 0 warnings"));
    assert!(html.contains("No operations yet."));
    assert!(html.contains("No events yet."));
    assert!(html.contains("Recent operations"));
    assert!(html.contains("Recent changes"));
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    assert!(!html.contains("<script>"));
    assert!(!html.contains("style="));
    // Built-in navigation tools are present without configured apps.
    for href in [
        "/health",
        "/activity",
        "/analytics",
        "/ais-report",
        "/meetings",
        "/mail",
    ] {
        assert!(html.contains(&format!("href=\"{href}\"")), "{href}");
    }
}

#[test]
fn unsafe_app_urls_are_not_rendered_as_links() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let extra = r#"
[[hub.apps]]
name = "Unsafe App"
url = "/safe-placeholder"
description = "Unsafe <script>alert(4)</script>"
"#;
    let mut config = hub_config(root, extra);
    config.hub.as_mut().expect("hub config").apps[0].url = "javascript:alert(1)".to_owned();
    assert_eq!(safe_href("javascript:alert(1)"), None);
    let view = build_home_view(&config, None, at("2026-12-23T12:00:00Z"));
    assert!(view
        .tools
        .iter()
        .any(|card| card.name == "Unsafe App" && card.url.is_empty()));
    let shell = PageShell {
        role_id: "hub",
        role_name: "Hub",
        version: glue_web::APP_VERSION,
        prefix: String::new(),
        nav: Vec::new(),
        operator: false,
        auth_enabled: false,
        csrf_token: String::new(),
        login_href: String::new(),
        icon_href: "/static/logos/hub.svg".to_owned(),
        icon_ico_href: "/static/logos/hub.ico".to_owned(),
    };
    let template = HomeTemplate {
        shell,
        heading: "Hub".to_owned(),
        summary: "Glue overview".to_owned(),
        status_label: "operational".to_owned(),
        message: String::new(),
        hub: None,
        hub_home: Some(view),
    };
    let html = template.render().expect("render home");
    assert!(html.contains("Unsafe App"));
    assert!(!html.contains("javascript:"));
    assert!(html.contains("&lt;script&gt;alert(4)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(4)"));
}

// ---------------------------------------------------------------------------
// Health page
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_page_renders_services_manifests_jobs_inventory_and_auto_refresh() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let specs_socket = root.join("run/specs.sock");
    let unhealthy_socket = root.join("run/unhealthy.sock");
    let badjson_socket = root.join("run/badjson.sock");
    let down_socket = root.join("run/down.sock");

    let app_http = FakeHttp::start(|target| match target {
        "/health/ok" => RawResponse::ok("ok"),
        "/health/fail" => RawResponse::status(500, "boom <img src=x onerror=alert(1)>"),
        "/status/ok" => RawResponse::ok(manifest_json(
            "Good Manifest",
            "custom",
            true,
            "Good manifest detail",
            json!({ "widgets": 7 }),
        )),
        other => RawResponse::status(404, format!("unknown {other}")),
    });
    let base = format!("http://{}", app_http.addr);

    let extra = format!(
        r#"
[hub.peers]
specs = "{}"
unhealthy = "{}"
badjson = "{}"
down = "{}"

[[hub.apps]]
name = "Good App"
url = "{base}/app"
description = "Good app"
category = "Specifications"
health_url = "{base}/health/ok"
status_url = "{base}/status/ok"

[[hub.apps]]
name = "Bad App"
url = "/bad"
category = "SCAS"
health_url = "{base}/health/fail"

[[hub.apps]]
name = "No URL App"
url = "/nourl"
health_url = "/relative-health"

[hub.jobs.fresh_ok]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "true"]

[hub.jobs.stale_ok]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "true"]

[hub.jobs.failed_job]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "printf 'job boom'; exit 3"]

[hub.jobs.never_job]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "true"]

[hub.jobs.manual_never]
type = "command"
timeout = 5
command = ["sh", "-c", "true"]
"#,
        specs_socket.display(),
        unhealthy_socket.display(),
        badjson_socket.display(),
        down_socket.display(),
    );
    let config = hub_config(root, &extra);

    let specs_manifest = manifest_json(
        "Spec Butler",
        "specs",
        true,
        "Index is healthy",
        json!({ "pdfs": 5, "docx": 2, "specs": 6 }),
    );
    let unhealthy_manifest = manifest_json(
        "Unhealthy Role",
        "broken",
        false,
        "<script>alert(3)</script> broken",
        json!({ "documents": 1 }),
    );
    let _specs = FakeUnix::start(specs_socket, move |_, _| (200, specs_manifest.clone()));
    let _unhealthy = FakeUnix::start(unhealthy_socket, move |_, _| {
        (200, unhealthy_manifest.clone())
    });
    let _badjson = FakeUnix::start(badjson_socket, |_, _| (200, "{not json".to_owned()));

    let app = build_hub(config.clone());
    let runtime = app.state.hub().expect("hub runtime").clone();

    // Run real command jobs through HubActions so operations/freshness exist.
    let actions = HubActions::new(&config, runtime.clone()).expect("hub actions");
    let mut fresh_id = None;
    let mut stale_id = None;
    for name in ["fresh_ok", "stale_ok", "failed_job"] {
        let operation = actions.submit_job(name, "test").expect("submit job");
        let finished = actions
            .wait(operation.id, Duration::from_secs(15))
            .expect("wait job")
            .expect("terminal job");
        if name == "fresh_ok" {
            assert_eq!(finished.status, glue_core::ops::OperationStatus::Succeeded);
            fresh_id = Some(finished.id);
        } else if name == "stale_ok" {
            assert_eq!(finished.status, glue_core::ops::OperationStatus::Succeeded);
            stale_id = Some(finished.id);
        } else {
            assert_eq!(finished.status, glue_core::ops::OperationStatus::Failed);
            assert!(finished
                .error
                .as_deref()
                .is_some_and(|error| error.contains("job boom")));
        }
    }
    let now = now_utc();
    let fresh_ts = (now - ChronoDuration::hours(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let stale_ts = (now - ChronoDuration::hours(72)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let conn = rusqlite::Connection::open(runtime.db_path()).expect("open hub db");
    for (id, timestamp) in [(fresh_id, fresh_ts), (stale_id, stale_ts)] {
        conn.execute(
            "UPDATE operations SET finished_at = ?1 WHERE id = ?2",
            rusqlite::params![timestamp, id.expect("operation id")],
        )
        .expect("update finished_at");
    }
    drop(conn);

    let router = app.public.as_ref().expect("public router");
    let (status, headers, body) = send(router, get("/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("CSP header")
            .to_str()
            .unwrap(),
        CSP
    );
    let html = String::from_utf8(body).expect("html");

    // Shell / live-refresh markup / accessibility.
    assert!(html.contains("<h1>Health</h1>"));
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(html.contains("scope=\"col\""));
    assert!(html.contains("data-health-page"));
    assert!(html.contains("data-health-generated>"));
    assert!(html.contains("data-health-warnings"));
    assert!(html.contains("data-health-summary>"));
    assert!(html.contains("data-health-jobs>"));
    assert!(html.contains("<meta http-equiv=\"refresh\" content=\"30\">"));
    assert!(html.contains("Auto-refreshes every 30 seconds"));
    assert!(html.contains("href=\"/health\""));
    assert!(!html.contains("<script>"), "no inline scripts");
    assert!(!html.contains("style="), "no inline styles");

    // Services: healthy/failed/no URL, latency, manifests and escaping.
    assert!(html.contains("data-service-card=\"Spec Butler\""));
    assert!(html.contains("data-service-card=\"Good App\""));
    assert!(html.contains("data-service-card=\"Bad App\""));
    assert!(html.contains("data-service-card=\"No URL App\""));
    assert!(html.contains("class=\"grid cols-auto\""));
    assert!(html.contains("health-service-tile"));
    assert!(html.contains("data-health-daily"));
    assert!(html.contains("data-service-status>"));
    assert!(html.contains("data-service-latency>"));
    assert!(html.contains("ok 200"));
    assert!(html.contains("failed 500"));
    assert!(html.contains("no URL"));
    assert!(html.contains(" ms"));
    assert!(html.contains("0.1.0"));
    assert!(html.contains("Index is healthy"));
    assert!(html.contains("2026-01-01T00:00:00Z"));
    assert!(html.contains("pdfs 5"));
    assert!(html.contains("search, status"));
    assert!(html.contains("invalid manifest JSON"));
    assert!(html.contains("&lt;script&gt;alert(3)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(3)"));
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(!html.contains("<img src=x"));
    assert!(html.contains("manifest:"));

    // Jobs freshness: fresh ok, stale ok, failed, never run, manual never.
    assert!(html.contains("data-job=\"fresh_ok\""));
    assert!(html.contains("data-job=\"stale_ok\""));
    assert!(html.contains("data-job=\"failed_job\""));
    assert!(html.contains("data-job=\"never_job\""));
    assert!(html.contains("data-job=\"manual_never\""));
    let fresh = row_snippet(&html, "data-job=\"fresh_ok\"");
    assert!(fresh.contains(">ok<"));
    assert!(!fresh.contains("stale>"));
    let stale = row_snippet(&html, "data-job=\"stale_ok\"");
    assert!(stale.contains("stale"));
    let failed = row_snippet(&html, "data-job=\"failed_job\"");
    assert!(failed.contains("failed"));
    assert!(failed.contains("exited with 3"));
    let never = row_snippet(&html, "data-job=\"never_job\"");
    assert!(never.contains("Never"));
    assert!(never.contains("stale"));
    let manual_never = row_snippet(&html, "data-job=\"manual_never\"");
    assert!(manual_never.contains("Never"));
    assert!(!manual_never.contains(">stale<"));
    assert!(html.contains("Jobs failed"));
    assert!(html.contains("Jobs stale"));

    // Inventory summary and per-peer counts.
    assert!(html.contains("Inventory summary"));
    assert!(html.contains("Counts by peer"));
    let spec_pdf_row = html
        .find("<td>Spec PDFs</td>")
        .map(|start| &html[start..start + 100])
        .expect("Spec PDFs row");
    assert!(spec_pdf_row.contains("<td>5</td>"), "{spec_pdf_row}");
    assert!(html.contains("Spec Butler"));
    assert!(html.contains("pdfs 5"));
    assert!(html.contains("widgets 7"));

    // Warning list contains escaped peer/manifest/job/service warnings.
    assert!(html.contains("service:Bad App"));
    assert!(html.contains("service:unhealthy"));
    assert!(html.contains("manifest:badjson"));
    assert!(html.contains("job:failed_job"));

    // View model at a fixed time for deterministic service/manifest fields.
    let view = build_health_view(&config, Some(runtime.as_ref()), at("2026-12-23T12:00:00Z"));
    assert_eq!(view.services_ok, 2);
    assert_eq!(view.services_failed, 4);
    assert_eq!(view.services_no_url, 1);
    assert_eq!(view.jobs.len(), 5);
    assert_eq!(view.jobs_failed, 1);
    assert!(view.jobs_stale >= 1);
    assert_eq!(view.auto_refresh_seconds, 30);
    assert_eq!(view.generated_at, "2026-12-23T12:00:00Z");
    assert_eq!(view.generated_at_display, "2026-12-23 12:00");
    let specs_row = view
        .services
        .iter()
        .find(|row| row.name == "Spec Butler")
        .expect("specs service row");
    assert_eq!(specs_row.status_text, "ok 200");
    assert_eq!(specs_row.manifest_version, "0.1.0");
    assert_eq!(specs_row.manifest_updated_at, "2026-01-01T00:00:00Z");
    assert_eq!(specs_row.manifest_health_text, "Index is healthy");
    assert_eq!(specs_row.counts_summary, "docx 2 · pdfs 5 · specs 6");
    assert_eq!(specs_row.capabilities_summary, "search, status");
    let badjson_row = view
        .services
        .iter()
        .find(|row| row.name == "badjson")
        .expect("badjson row");
    assert!(badjson_row.manifest_error.contains("invalid manifest JSON"));
    let no_url_row = view
        .services
        .iter()
        .find(|row| row.name == "No URL App")
        .expect("no url row");
    assert_eq!(no_url_row.status_text, "no URL");
    assert_eq!(no_url_row.latency_text, "-");
    assert!(view
        .peers_counts
        .iter()
        .any(|row| row.peer == "Spec Butler" && row.counts_summary.contains("pdfs 5")));

    // `/health/data` still serves the JSON snapshot.
    let (status, _, data) = send(router, get("/health/data")).await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_slice(&data).expect("health data JSON");
    assert_eq!(
        payload
            .as_object()
            .expect("health data object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["health", "inventory"]
    );
    assert_eq!(payload["health"]["services"].as_array().unwrap().len(), 7);
    assert_eq!(payload["health"]["jobs"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn health_page_empty_fixture_shows_empty_states_and_auto_refresh() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let config = hub_config(root, "");
    let app = build_hub(config);
    let router = app.public.as_ref().expect("public router");

    let (status, headers, body) = send(router, get("/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("CSP header")
            .to_str()
            .unwrap(),
        CSP
    );
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("<h1>Health</h1>"));
    assert!(html.contains("No services configured"));
    assert!(html.contains("No jobs configured"));
    assert!(html.contains("Daily has not run yet."));
    assert!(html.contains("Daily jobs configured: 0"));
    assert!(html.contains("data-health-daily"));
    assert!(html.contains("Auto-refreshes every 30 seconds"));
    assert!(html.contains("<meta http-equiv=\"refresh\" content=\"30\">"));
    assert!(html.contains("data-health-page"));
    assert!(html.contains("data-health-generated>"));
    assert!(html.contains("data-health-warnings"));
    assert!(html.contains("data-health-summary>"));
    assert!(html.contains("data-health-jobs>"));
    assert!(html.contains("scope=\"col\""));
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    assert!(!html.contains("<script>"));
    assert!(!html.contains("style="));

    let (status, _, data) = send(router, get("/health/data")).await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_slice(&data).expect("health data JSON");
    assert_eq!(payload["health"]["services"], json!([]));
    assert_eq!(payload["health"]["jobs"], json!([]));
}
