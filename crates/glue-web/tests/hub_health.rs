//! Offline tests for Hub health/inventory/status read models.
//!
//! Fake role internal peers are local Unix-socket HTTP servers and fake Hub
//! apps are local loopback HTTP servers. No external network is contacted.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_core::config::Config;
use glue_core::ops::OperationStatus;
use glue_core::task::SubmitOutcome;
use glue_web::hub::{DummyOperationRequest, HubRuntime};
use glue_web::hub_actions::{job_resource, HUB_JOB_OPERATION_KIND};
use glue_web::hub_health::{
    collect_snapshot, hub_status_manifest, parse_manifest_summary, HealthSnapshot, STALE_AFTER_S,
};
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-hub-health-test-token";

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

// ---------------------------------------------------------------------------
// Fake Unix-socket peer internal API
// ---------------------------------------------------------------------------

struct FakeUnix {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeUnix {
    fn start(socket: PathBuf, status: u16, body: String) -> Self {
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
                            .push((method, target));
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

fn write_unix_response(stream: &mut UnixStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        503 => "Service Unavailable",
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
    let reason = match response.status {
        200 => "OK",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        response.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// Router helpers
// ---------------------------------------------------------------------------

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router request");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, body)
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .expect("GET request")
}

// ---------------------------------------------------------------------------
// Manifest parsing
// ---------------------------------------------------------------------------

#[test]
fn manifest_summary_parsing_is_tolerant_and_bounded() {
    let parsed = parse_manifest_summary(&json!({
        "name": "  Spec Butler  ",
        "role": "specs",
        "version": 7,
        "health": { "ok": "yes", "detail": 42 },
        "data": {
            "updated_at": "2026-01-01T00:00:00Z",
            "counts": {
                "pdfs": 3,
                "specs": -1,
                "float": 1.5,
                "text": "4",
                "empty": 0
            }
        },
        "capabilities": ["search", 7, "", "status"]
    }))
    .expect("tolerant manifest summary");
    assert_eq!(parsed.name, "Spec Butler");
    assert_eq!(parsed.role.as_deref(), Some("specs"));
    assert_eq!(parsed.version, None);
    assert_eq!(parsed.health_ok, None);
    assert_eq!(parsed.health_detail, None);
    assert_eq!(parsed.updated_at.as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(
        parsed.counts,
        BTreeMap::from([("empty".to_owned(), 0), ("pdfs".to_owned(), 3)])
    );
    assert_eq!(parsed.capabilities, vec!["search", "status"]);

    assert_eq!(
        parse_manifest_summary(&json!(["not", "object"])),
        Err("manifest is not a JSON object".to_owned())
    );
    let missing = parse_manifest_summary(&json!({})).expect("empty object defaults");
    assert_eq!(missing.name, "");
    assert_eq!(missing.role, None);
    assert!(missing.counts.is_empty());
    assert!(missing.capabilities.is_empty());

    let huge_caps = Value::Array((0..200).map(|i| json!(format!("cap{i}"))).collect());
    let capped = parse_manifest_summary(&json!({ "capabilities": huge_caps }))
        .expect("bounded capabilities");
    assert_eq!(capped.capabilities.len(), 64);
    assert_eq!(capped.capabilities[0], "cap0");
}

// ---------------------------------------------------------------------------
// Peer probes / snapshot / inventory
// ---------------------------------------------------------------------------

#[test]
fn snapshot_probes_peers_and_builds_inventory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let specs_socket = root.join("run/specs.sock");
    let scas_socket = root.join("run/scas.sock");
    let stats_socket = root.join("run/stats.sock");
    let sa3_socket = root.join("run/sa3.sock");
    let unhealthy_socket = root.join("run/unhealthy.sock");
    let badjson_socket = root.join("run/badjson.sock");
    let non200_socket = root.join("run/non200.sock");
    let down_socket = root.join("run/down.sock");

    let extra = format!(
        r#"
[hub.peers]
specs = "{}"
scas = "{}"
stats = "{}"
sa3 = "{}"
unhealthy = "{}"
badjson = "{}"
non200 = "{}"
down = "{}"
"#,
        specs_socket.display(),
        scas_socket.display(),
        stats_socket.display(),
        sa3_socket.display(),
        unhealthy_socket.display(),
        badjson_socket.display(),
        non200_socket.display(),
        down_socket.display()
    );
    let config = hub_config(root, &extra);

    let specs = FakeUnix::start(
        specs_socket,
        200,
        manifest_json(
            "Spec Butler",
            "specs",
            true,
            "Index is healthy",
            json!({ "pdfs": 3, "docx": 2, "specs": 4, "releases": 2 }),
        ),
    );
    let scas = FakeUnix::start(
        scas_socket,
        200,
        manifest_json(
            "SCAS Browser",
            "scas",
            true,
            "SCAS healthy",
            json!({ "documents": 5, "tests": 6, "links": 7, "ais_refinements": 8 }),
        ),
    );
    let stats = FakeUnix::start(
        stats_socket,
        200,
        manifest_json(
            "3GPP Stats",
            "stats",
            true,
            "Stats healthy",
            json!({ "meetings": 9, "runs": 2, "artifacts": 3 }),
        ),
    );
    let sa3 = FakeUnix::start(
        sa3_socket,
        200,
        manifest_json(
            "SA3 Document Manager",
            "sa3",
            true,
            "SA3 healthy",
            json!({ "indexes": 4, "manifests": 2 }),
        ),
    );
    let unhealthy = FakeUnix::start(
        unhealthy_socket,
        200,
        manifest_json("Broken Role", "broken", false, "index broken", json!({})),
    );
    let badjson = FakeUnix::start(badjson_socket, 200, "{not json".to_owned());
    let non200 = FakeUnix::start(non200_socket, 503, "{\"error\":\"down\"}".to_owned());

    let now = at("2026-12-23T12:00:00Z");
    let snapshot = collect_snapshot(&config, None, now);
    assert_eq!(snapshot.health.generated_at, "2026-12-23T12:00:00Z");
    assert_eq!(snapshot.health.generated_at_display, "2026-12-23 12:00");
    assert!(snapshot.health.jobs.is_empty());

    let services: BTreeMap<&str, _> = snapshot
        .health
        .services
        .iter()
        .map(|service| (service.name.as_str(), service))
        .collect();
    let order: Vec<&str> = snapshot
        .health
        .services
        .iter()
        .map(|service| service.name.as_str())
        .collect();
    assert_eq!(
        order,
        vec![
            "badjson",
            "down",
            "non200",
            "SA3 Document Manager",
            "SCAS Browser",
            "Spec Butler",
            "3GPP Stats",
            "Broken Role",
        ]
    );

    let specs_service = services["Spec Butler"];
    assert_eq!(specs_service.category, "Glue role");
    assert_eq!(specs_service.url, "");
    assert_eq!(specs_service.ok, Some(true));
    assert_eq!(specs_service.status_code, Some(200));
    assert!(specs_service
        .latency_ms
        .is_some_and(|latency| latency >= 0.0));
    assert_eq!(specs_service.error, None);
    assert_eq!(specs_service.manifest_error, None);
    let specs_manifest = specs_service.manifest.as_ref().expect("specs manifest");
    assert_eq!(specs_manifest.name, "Spec Butler");
    assert_eq!(specs_manifest.role.as_deref(), Some("specs"));
    assert_eq!(specs_manifest.version.as_deref(), Some("0.1.0"));
    assert_eq!(specs_manifest.health_ok, Some(true));
    assert_eq!(specs_manifest.counts["pdfs"], 3);
    assert_eq!(
        specs_manifest.updated_at.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(
        specs_manifest.capabilities,
        vec!["search".to_owned(), "status".to_owned()]
    );
    assert!(specs_service.description.contains("specs"));

    let unhealthy_service = services["Broken Role"];
    assert_eq!(unhealthy_service.ok, Some(false));
    assert_eq!(unhealthy_service.status_code, Some(200));
    assert_eq!(unhealthy_service.error.as_deref(), Some("index broken"));
    assert_eq!(
        unhealthy_service
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.health_ok),
        Some(false)
    );

    let badjson_service = services["badjson"];
    assert_eq!(badjson_service.ok, Some(false));
    assert_eq!(badjson_service.status_code, Some(200));
    assert!(badjson_service.manifest.is_none());
    assert!(badjson_service
        .error
        .as_deref()
        .is_some_and(|error| error.contains("invalid manifest JSON")));
    assert_eq!(badjson_service.manifest_error, badjson_service.error);

    let non200_service = services["non200"];
    assert_eq!(non200_service.ok, Some(false));
    assert_eq!(non200_service.status_code, Some(503));
    assert_eq!(non200_service.error.as_deref(), Some("HTTP 503"));
    assert!(non200_service.manifest.is_none());

    let down_service = services["down"];
    assert_eq!(down_service.name, "down");
    assert_eq!(down_service.ok, Some(false));
    assert_eq!(down_service.status_code, None);
    assert!(down_service
        .error
        .as_deref()
        .is_some_and(|error| !error.is_empty()));
    assert!(down_service.manifest.is_none());
    assert!(down_service.latency_ms.is_some());

    let warning_sources: Vec<&str> = snapshot
        .health
        .warnings
        .iter()
        .map(|warning| warning.source.as_str())
        .collect();
    assert_eq!(
        warning_sources,
        vec![
            "manifest:badjson",
            "service:down",
            "service:non200",
            "service:unhealthy",
        ]
    );
    for warning in &snapshot.health.warnings {
        assert!(!warning.message.is_empty());
    }
    assert!(snapshot
        .health
        .warnings
        .iter()
        .any(|warning| warning.source == "service:unhealthy"
            && warning.message.contains("index broken")));
    assert!(snapshot
        .health
        .warnings
        .iter()
        .any(|warning| warning.source == "manifest:badjson"
            && warning.message.contains("invalid manifest JSON")));

    for server in [&specs, &scas, &stats, &sa3, &unhealthy, &badjson, &non200] {
        let requests = server
            .requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0],
            ("GET".to_owned(), "/internal/v1/status".to_owned())
        );
    }

    let summary: BTreeMap<&str, u64> = snapshot
        .inventory
        .summary
        .iter()
        .map(|item| (item.label.as_str(), item.value))
        .collect();
    assert_eq!(
        snapshot
            .inventory
            .summary
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Spec PDFs",
            "DOCX fallbacks",
            "Unique specs",
            "SCAS docs",
            "SCAS tests",
            "Stats meetings",
            "SA3 indexes",
            "Services",
            "Jobs failing",
            "Stale jobs",
            "Warnings",
        ]
    );
    assert_eq!(summary["Spec PDFs"], 3);
    assert_eq!(summary["DOCX fallbacks"], 2);
    assert_eq!(summary["Unique specs"], 4);
    assert_eq!(summary["SCAS docs"], 5);
    assert_eq!(summary["SCAS tests"], 6);
    assert_eq!(summary["Stats meetings"], 9);
    assert_eq!(summary["SA3 indexes"], 4);
    assert_eq!(summary["Services"], 8);
    assert_eq!(summary["Jobs failing"], 0);
    assert_eq!(summary["Stale jobs"], 0);
    assert_eq!(summary["Warnings"], 4);

    let peer_counts = &snapshot.inventory.counts_by_peer;
    assert_eq!(peer_counts["Spec Butler"]["pdfs"], 3);
    assert_eq!(peer_counts["Spec Butler"]["docx"], 2);
    assert_eq!(peer_counts["SCAS Browser"]["documents"], 5);
    assert_eq!(peer_counts["SCAS Browser"]["ais_refinements"], 8);
    assert_eq!(peer_counts["3GPP Stats"]["meetings"], 9);
    assert_eq!(peer_counts["SA3 Document Manager"]["indexes"], 4);
    assert_eq!(peer_counts.len(), 4);
    assert_eq!(snapshot.inventory.warnings, snapshot.health.warnings);
}

#[test]
fn inventory_falls_back_to_peer_source_key_when_manifest_role_and_name_are_custom() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let socket = root.join("run/specs_peer.sock");
    let extra = format!("\n[hub.peers]\nspecs = \"{}\"\n", socket.display());
    let config = hub_config(root, &extra);
    let _peer = FakeUnix::start(
        socket,
        200,
        json!({
            "name": "Custom Role",
            "health": { "ok": true },
            "data": { "counts": { "pdfs": 11, "specs": 2 } }
        })
        .to_string(),
    );
    let snapshot = collect_snapshot(&config, None, at("2026-12-23T12:00:00Z"));
    let summary: BTreeMap<&str, u64> = snapshot
        .inventory
        .summary
        .iter()
        .map(|item| (item.label.as_str(), item.value))
        .collect();
    assert_eq!(summary["Spec PDFs"], 11);
    assert_eq!(summary["Unique specs"], 2);
    assert_eq!(snapshot.inventory.counts_by_peer["Custom Role"]["pdfs"], 11);
}

// ---------------------------------------------------------------------------
// App probes and peer-name dedup
// ---------------------------------------------------------------------------

#[test]
fn snapshot_probes_apps_and_skips_relative_unconfigured_and_duplicate_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app_status = manifest_json("App Manifest", "specs", true, "ok", json!({ "widgets": 2 }));
    let unhealthy_status = manifest_json(
        "Unhealthy Manifest",
        "scas",
        false,
        "manifest explosion",
        json!({ "documents": 1 }),
    );
    let server = FakeHttp::start(move |target| match target {
        "/health" => RawResponse::ok("ok"),
        "/boom" => RawResponse::status(500, "server exploded\nsecond line"),
        "/status" => RawResponse::ok(app_status.clone()),
        "/unhealthy_status" => RawResponse::ok(unhealthy_status.clone()),
        "/bad_status" => RawResponse::ok("{bad json"),
        other => RawResponse::status(404, format!("unknown {other}")),
    });
    let base = format!("http://{}", server.addr);
    let peer_socket = root.join("run/specs.sock");
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[[hub.apps]]
name = "Good App"
url = "{base}/app"
description = "Specs viewer"
category = "Specifications"
icon = "logos/good.svg"
health_url = "{base}/health"
status_url = "{base}/status"

[[hub.apps]]
name = "Bad App"
url = "/bad"
description = "Broken app"
category = "SCAS"
health_url = "{base}/boom"

[[hub.apps]]
name = "Unhealthy Manifest"
url = "/unhealthy"
description = "Manifest says no"
category = "SCAS"
health_url = "{base}/health"
status_url = "{base}/unhealthy_status"

[[hub.apps]]
name = "Bad Manifest"
url = "/bad-manifest"
health_url = "{base}/health"
status_url = "{base}/bad_status"

[[hub.apps]]
name = "No Probe"
url = "http://127.0.0.1:1/unused"

[[hub.apps]]
name = "Relative App"
url = "/relative"
health_url = "/healthz"
status_url = "/api/status"

[[hub.apps]]
name = "spec butler"
url = "/duplicate-service-name"
health_url = "{base}/health"

[[hub.apps]]
name = "specs"
url = "/duplicate-peer-key"
health_url = "{base}/health"
"#,
        peer_socket.display()
    );
    let config = hub_config(root, &extra);
    let peer = FakeUnix::start(
        peer_socket,
        200,
        manifest_json(
            "Spec Butler",
            "specs",
            true,
            "healthy",
            json!({ "pdfs": 1 }),
        ),
    );

    let now = at("2026-12-23T12:00:00Z");
    let snapshot = collect_snapshot(&config, None, now);
    let services = &snapshot.health.services;
    let order: Vec<&str> = services
        .iter()
        .map(|service| service.name.as_str())
        .collect();
    assert_eq!(
        order,
        vec![
            "Spec Butler",
            "Good App",
            "Bad App",
            "Unhealthy Manifest",
            "Bad Manifest",
            "No Probe",
            "Relative App",
        ]
    );

    let good = &services[1];
    assert_eq!(good.name, "Good App");
    assert_eq!(good.url, format!("{base}/app"));
    assert_eq!(good.description, "Specs viewer");
    assert_eq!(good.category, "Specifications");
    assert_eq!(good.icon, "logos/good.svg");
    assert_eq!(
        good.health_url.as_deref(),
        Some(format!("{base}/health").as_str())
    );
    assert_eq!(
        good.status_url.as_deref(),
        Some(format!("{base}/status").as_str())
    );
    assert_eq!(good.ok, Some(true));
    assert_eq!(good.status_code, Some(200));
    assert!(good.latency_ms.is_some_and(|latency| latency >= 0.0));
    assert_eq!(good.error, None);
    assert_eq!(good.manifest_error, None);
    let good_manifest = good.manifest.as_ref().expect("app manifest");
    assert_eq!(good_manifest.name, "App Manifest");
    assert_eq!(good_manifest.counts["widgets"], 2);
    assert_eq!(good_manifest.role.as_deref(), Some("specs"));

    let bad = &services[2];
    assert_eq!(bad.ok, Some(false));
    assert_eq!(bad.status_code, Some(500));
    assert!(bad.latency_ms.is_some());
    let bad_error = bad.error.as_deref().expect("bad error");
    assert!(bad_error.contains("HTTP 500"));
    assert!(bad_error.contains("server exploded"));
    assert!(!bad_error.contains("second line"));
    assert!(bad.manifest.is_none());

    let unhealthy = &services[3];
    assert_eq!(unhealthy.ok, Some(false));
    assert_eq!(unhealthy.status_code, Some(200));
    assert_eq!(unhealthy.error.as_deref(), Some("manifest explosion"));
    assert_eq!(
        unhealthy
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.health_ok),
        Some(false)
    );

    let bad_manifest = &services[4];
    assert_eq!(bad_manifest.ok, Some(true));
    assert_eq!(bad_manifest.status_code, Some(200));
    assert!(bad_manifest.manifest.is_none());
    let manifest_error = bad_manifest
        .manifest_error
        .as_deref()
        .expect("manifest error");
    assert!(manifest_error.contains("invalid manifest JSON"));

    let no_probe = &services[5];
    assert_eq!(no_probe.ok, None);
    assert_eq!(no_probe.status_code, None);
    assert_eq!(no_probe.latency_ms, None);
    assert_eq!(no_probe.error, None);
    assert!(no_probe.manifest.is_none());

    let relative = &services[6];
    assert_eq!(relative.ok, None);
    assert_eq!(relative.status_code, None);
    assert_eq!(relative.latency_ms, None);
    assert_eq!(relative.error, None);
    assert!(relative.manifest.is_none());
    assert_eq!(relative.health_url.as_deref(), Some("/healthz"));

    let warning_sources: Vec<&str> = snapshot
        .health
        .warnings
        .iter()
        .map(|warning| warning.source.as_str())
        .collect();
    assert_eq!(
        warning_sources,
        vec![
            "service:Bad App",
            "service:Unhealthy Manifest",
            "manifest:Bad Manifest",
        ]
    );
    assert!(snapshot
        .health
        .warnings
        .iter()
        .any(|warning| warning.source == "service:Bad App"
            && warning.message.contains("health check failed")));
    assert!(snapshot.health.warnings.iter().any(|warning| warning.source
        == "service:Unhealthy Manifest"
        && warning
            .message
            .contains("manifest reports unhealthy: manifest explosion")));
    assert!(snapshot
        .health
        .warnings
        .iter()
        .any(|warning| warning.source == "manifest:Bad Manifest"
            && warning.message.contains("status manifest unavailable")));

    // Duplicate app rows were skipped before probing: only unique probes hit
    // the fake HTTP server.
    let requests = server
        .requests
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(
        requests
            .iter()
            .filter(|target| target.as_str() == "/health")
            .count(),
        3
    );
    assert!(!requests.iter().any(|target| target.contains("duplicate")));
    assert_eq!(
        peer.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len(),
        1
    );

    // App manifest counts are included alongside peer counts.
    let peer_counts = &snapshot.inventory.counts_by_peer;
    assert_eq!(peer_counts["Spec Butler"]["pdfs"], 1);
    assert_eq!(peer_counts["App Manifest"]["widgets"], 2);
    assert_eq!(peer_counts["Unhealthy Manifest"]["documents"], 1);
    let summary: BTreeMap<&str, u64> = snapshot
        .inventory
        .summary
        .iter()
        .map(|item| (item.label.as_str(), item.value))
        .collect();
    assert_eq!(summary["Services"], 7);
    assert_eq!(summary["Warnings"], 3);
}

// ---------------------------------------------------------------------------
// Job freshness
// ---------------------------------------------------------------------------

#[test]
fn hub_jobs_report_freshness_stale_manual_and_failures() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let extra = r#"
[hub.jobs.daily_ok]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.daily_stale]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.daily_never]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.daily_failed]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.daily_running]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.daily_queued]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.daily_interrupted]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.daily_cancelled]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.manual_old]
type = "command"
schedule = "manual"
command = ["true"]

[hub.jobs.manual_never]
type = "command"
schedule = "manual"
command = ["true"]
"#;
    let config = hub_config(root, extra);
    let runtime = open_runtime(&config);
    let ops = runtime.operations();

    fn seed(
        ops: &glue_core::ops::OperationStore,
        name: &str,
        status: Option<(OperationStatus, Option<&str>, Option<&str>)>,
    ) -> Option<i64> {
        if let Some((target, result, error)) = status {
            let operation = ops
                .create(
                    HUB_JOB_OPERATION_KIND,
                    Some(&job_resource(name)),
                    None,
                    Some("test"),
                )
                .expect("create operation");
            if target != OperationStatus::Queued {
                ops.start(operation.id, 1234).expect("start operation");
                if target.is_terminal() {
                    ops.finish(operation.id, target, result, error)
                        .expect("finish operation");
                }
            }
            Some(operation.id)
        } else {
            None
        }
    }

    let ok_id = seed(
        ops,
        "daily_ok",
        Some((OperationStatus::Succeeded, Some("\"ok\""), None)),
    );
    let stale_id = seed(
        ops,
        "daily_stale",
        Some((OperationStatus::Succeeded, Some("\"ok\""), None)),
    );
    let failed_id = seed(
        ops,
        "daily_failed",
        Some((OperationStatus::Failed, None, Some("boom\nsecond line"))),
    );
    let running_id = seed(
        ops,
        "daily_running",
        Some((OperationStatus::Running, None, None)),
    );
    let queued_id = seed(
        ops,
        "daily_queued",
        Some((OperationStatus::Queued, None, None)),
    );
    let interrupted_id = seed(
        ops,
        "daily_interrupted",
        Some((OperationStatus::Interrupted, None, Some("interrupted"))),
    );
    let cancelled_id = seed(
        ops,
        "daily_cancelled",
        Some((OperationStatus::Cancelled, None, None)),
    );
    let manual_id = seed(
        ops,
        "manual_old",
        Some((OperationStatus::Succeeded, Some("\"ok\""), None)),
    );
    let _ = (running_id, queued_id);

    let conn = rusqlite::Connection::open(runtime.db_path()).expect("open operations db");
    let finished_at = |id: Option<i64>, value: &str| {
        if let Some(id) = id {
            conn.execute(
                "UPDATE operations SET finished_at = ?1 WHERE id = ?2",
                rusqlite::params![value, id],
            )
            .expect("update finished_at");
        }
    };
    finished_at(ok_id, "2026-12-23T11:00:00.000Z");
    finished_at(stale_id, "2026-12-21T12:00:00.000Z");
    finished_at(failed_id, "2026-12-23T11:30:00.000Z");
    finished_at(interrupted_id, "2026-12-23T11:00:00.000Z");
    finished_at(cancelled_id, "2026-12-23T11:00:00.000Z");
    finished_at(manual_id, "2026-12-21T12:00:00.000Z");
    drop(conn);

    let now = at("2026-12-23T12:00:00Z");
    let snapshot = collect_snapshot(&config, Some(&runtime), now);
    let jobs: BTreeMap<&str, _> = snapshot
        .health
        .jobs
        .iter()
        .map(|job| (job.name.as_str(), job))
        .collect();
    assert_eq!(snapshot.health.jobs.len(), 10);

    let daily_ok = jobs["daily_ok"];
    assert_eq!(daily_ok.schedule, "daily");
    assert_eq!(daily_ok.status, "ok");
    assert_eq!(daily_ok.finished.as_deref(), Some("2026-12-23T11:00:00Z"));
    assert_eq!(daily_ok.age_s, Some(3600));
    assert!(!daily_ok.stale);
    assert_eq!(daily_ok.error, None);
    assert_eq!(daily_ok.stale_after_s, STALE_AFTER_S);
    assert_eq!(STALE_AFTER_S, 36 * 3600);

    let daily_stale = jobs["daily_stale"];
    assert_eq!(daily_stale.status, "ok");
    assert_eq!(daily_stale.age_s, Some(172_800));
    assert!(daily_stale.stale);

    let daily_never = jobs["daily_never"];
    assert_eq!(daily_never.status, "never run");
    assert_eq!(daily_never.finished, None);
    assert_eq!(daily_never.age_s, None);
    assert!(daily_never.stale);
    assert_eq!(daily_never.error, None);

    let daily_failed = jobs["daily_failed"];
    assert_eq!(daily_failed.status, "failed");
    assert_eq!(daily_failed.age_s, Some(1800));
    assert!(!daily_failed.stale);
    assert_eq!(daily_failed.error.as_deref(), Some("boom"));

    let daily_running = jobs["daily_running"];
    assert_eq!(daily_running.status, "running");
    assert_eq!(daily_running.finished, None);
    assert_eq!(daily_running.age_s, None);
    assert!(daily_running.stale);

    let daily_queued = jobs["daily_queued"];
    assert_eq!(daily_queued.status, "queued");
    assert_eq!(daily_queued.age_s, None);
    assert!(daily_queued.stale);

    let daily_interrupted = jobs["daily_interrupted"];
    assert_eq!(daily_interrupted.status, "interrupted");
    assert_eq!(daily_interrupted.age_s, Some(3600));
    assert!(!daily_interrupted.stale);

    let daily_cancelled = jobs["daily_cancelled"];
    assert_eq!(daily_cancelled.status, "cancelled");
    assert_eq!(daily_cancelled.age_s, Some(3600));
    assert!(!daily_cancelled.stale);

    let manual_old = jobs["manual_old"];
    assert_eq!(manual_old.schedule, "manual");
    assert_eq!(manual_old.status, "ok");
    assert_eq!(manual_old.age_s, Some(172_800));
    assert!(!manual_old.stale);

    let manual_never = jobs["manual_never"];
    assert_eq!(manual_never.schedule, "manual");
    assert_eq!(manual_never.status, "never run");
    assert!(!manual_never.stale);

    assert_eq!(
        snapshot.health.warnings,
        vec![glue_web::HealthWarning {
            source: "job:daily_failed".to_owned(),
            message: "job failed: boom".to_owned(),
        }]
    );
    let summary: BTreeMap<&str, u64> = snapshot
        .inventory
        .summary
        .iter()
        .map(|item| (item.label.as_str(), item.value))
        .collect();
    assert_eq!(summary["Jobs failing"], 1);
    assert_eq!(summary["Stale jobs"], 4);
    assert_eq!(summary["Warnings"], 1);

    // Without a runtime, jobs report as never run and daily jobs are stale.
    let no_runtime = collect_snapshot(&config, None, now);
    assert!(no_runtime
        .health
        .jobs
        .iter()
        .all(|job| job.status == "never run" && job.finished.is_none()));
    let no_runtime_daily = no_runtime
        .health
        .jobs
        .iter()
        .find(|job| job.name == "daily_ok")
        .expect("daily_ok");
    assert!(no_runtime_daily.stale);
}

// ---------------------------------------------------------------------------
// Aggregate Hub status manifest
// ---------------------------------------------------------------------------

#[test]
fn hub_status_manifest_reports_config_and_db_counts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let specs_socket = root.join("run/specs.sock");
    let extra = format!(
        r#"
[hub.jobs.daily_job]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.manual_job]
type = "command"
schedule = "manual"
command = ["true"]

[hub.actions.ping]
type = "command"
command = ["true"]

[hub.peers]
specs = "{}"
"#,
        specs_socket.display()
    );
    let config = hub_config(root, &extra);
    let runtime = open_runtime(&config);

    let manifest = hub_status_manifest(&config, Some(&runtime));
    assert_eq!(manifest.name, "Glue Hub");
    assert_eq!(manifest.role, "hub");
    assert_eq!(manifest.version, env!("CARGO_PKG_VERSION"));
    assert!(manifest.health.ok);
    assert_eq!(manifest.health.detail, "Hub runtime is healthy");
    assert_eq!(manifest.data.updated_at, None);
    assert_eq!(manifest.data.counts["jobs"], 2);
    assert_eq!(manifest.data.counts["actions"], 1);
    assert_eq!(manifest.data.counts["daily_jobs"], 1);
    assert_eq!(manifest.data.counts["peers"], 1);
    assert_eq!(manifest.data.counts["operations"], 0);
    assert_eq!(manifest.data.counts["events"], 0);
    assert_eq!(manifest.data.counts["daily_failed"], 0);
    assert_eq!(manifest.data.counts["daily_notified"], 0);
    for capability in [
        "overview",
        "activity",
        "health",
        "daily_digest",
        "actions",
        "events",
        "analytics",
        "ais_report",
        "meetings_admin",
        "mail_admin",
    ] {
        assert!(
            manifest.capabilities.iter().any(|item| item == capability),
            "missing capability {capability}: {:?}",
            manifest.capabilities
        );
    }
    assert_eq!(manifest.links.home, "/");
    assert_eq!(manifest.links.health, "/healthz");
    assert_eq!(manifest.links.status, "/api/status");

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
    let pull = runtime.pull_all();
    assert_eq!(pull.pulled, 3);
    let manifest = hub_status_manifest(&config, Some(&runtime));
    assert_eq!(manifest.data.counts["operations"], 1);
    assert_eq!(manifest.data.counts["events"], 3);
    assert_eq!(manifest.data.updated_at, None);

    let conn = rusqlite::Connection::open(runtime.db_path()).expect("open hub db");
    let report = json!({
        "ran_at": "2026-12-23T12:00:00Z",
        "results": [{ "name": "daily_job", "status": "failed", "error": "boom" }],
        "failed": true,
        "notified": true,
        "event_cursor": 3
    })
    .to_string();
    conn.execute(
        "INSERT INTO hub_meta (key, value, updated_at) VALUES ('daily_report', ?1, '2026-12-23T12:00:00Z')",
        rusqlite::params![report],
    )
    .expect("store daily report");
    drop(conn);
    let manifest = hub_status_manifest(&config, Some(&runtime));
    assert_eq!(
        manifest.data.updated_at.as_deref(),
        Some("2026-12-23T12:00:00Z")
    );
    assert_eq!(manifest.data.counts["daily_failed"], 1);
    assert_eq!(manifest.data.counts["daily_notified"], 1);

    let unavailable = hub_status_manifest(&config, None);
    assert!(!unavailable.health.ok);
    assert_eq!(unavailable.health.detail, "Hub runtime is unavailable");
    assert_eq!(unavailable.data.updated_at, None);
    assert_eq!(unavailable.data.counts["jobs"], 2);
    assert_eq!(unavailable.data.counts["actions"], 1);
    assert_eq!(unavailable.data.counts["daily_jobs"], 1);
    assert_eq!(unavailable.data.counts["peers"], 1);
    assert_eq!(unavailable.data.counts["operations"], 0);
    assert_eq!(unavailable.data.counts["events"], 0);
    assert_eq!(unavailable.data.counts["daily_failed"], 0);
}

// ---------------------------------------------------------------------------
// HTTP routes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hub_health_data_and_status_routes_use_live_read_models() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let peer_socket = root.join("run/specs.sock");
    let app_server = FakeHttp::start(|target| match target {
        "/health" => RawResponse::ok("ok"),
        "/status" => RawResponse::ok(manifest_json(
            "Butler App",
            "specs",
            true,
            "ok",
            json!({ "pdfs": 7 }),
        )),
        other => RawResponse::status(404, format!("unknown {other}")),
    });
    let base = format!("http://{}", app_server.addr);
    let extra = format!(
        r#"
[hub.jobs.daily_job]
type = "command"
schedule = "daily"
command = ["true"]

[hub.actions.ping]
type = "command"
command = ["true"]

[hub.peers]
specs = "{}"

[[hub.apps]]
name = "Butler"
url = "{base}/app"
description = "Specs viewer"
category = "Specifications"
health_url = "{base}/health"
status_url = "{base}/status"
"#,
        peer_socket.display()
    );
    let config = hub_config(root, &extra);
    let peer = FakeUnix::start(
        peer_socket,
        200,
        manifest_json(
            "Spec Butler",
            "specs",
            true,
            "healthy",
            json!({ "pdfs": 3, "docx": 1, "specs": 4 }),
        ),
    );
    let app: RoleApp = build_role_app(config.clone()).expect("build hub app");
    let public = app.public.as_ref().expect("hub public router");

    let (status, body) = send(public, get("/health/data")).await;
    assert_eq!(status, StatusCode::OK);
    let raw = String::from_utf8(body.clone()).expect("json utf8");
    assert!(!raw.contains(OPERATOR_TOKEN), "operator secret leaked");
    let value: Value = serde_json::from_slice(&body).expect("health data JSON");
    assert_eq!(
        value
            .as_object()
            .expect("health data object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["health", "inventory"]
    );
    let snapshot: HealthSnapshot = serde_json::from_value(value).expect("typed health snapshot");
    assert_eq!(snapshot.health.services.len(), 2);
    assert_eq!(snapshot.health.services[0].name, "Spec Butler");
    assert_eq!(snapshot.health.services[1].name, "Butler");
    assert_eq!(snapshot.health.services[0].ok, Some(true));
    assert_eq!(snapshot.health.services[1].ok, Some(true));
    let summary: BTreeMap<&str, u64> = snapshot
        .inventory
        .summary
        .iter()
        .map(|item| (item.label.as_str(), item.value))
        .collect();
    assert_eq!(summary["Spec PDFs"], 3);
    assert_eq!(summary["Services"], 2);
    assert_eq!(summary["Warnings"], 0);
    assert_eq!(snapshot.inventory.counts_by_peer["Butler App"]["pdfs"], 7);

    // `/health/data` is public-only.
    let (status, _) = send(&app.internal, get("/health/data")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Both public and internal status manifests are the real Hub aggregate.
    for (router, path) in [
        (public, "/api/status"),
        (&app.internal, "/internal/v1/status"),
    ] {
        let (status, body) = send(router, get(path)).await;
        assert_eq!(status, StatusCode::OK);
        let manifest: Value = serde_json::from_slice(&body).expect("status JSON");
        assert_eq!(manifest["name"], "Glue Hub");
        assert_eq!(manifest["role"], "hub");
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["health"]["ok"], true);
        assert!(manifest["data"]["updated_at"].is_null());
        assert_eq!(manifest["data"]["counts"]["jobs"], 1);
        assert_eq!(manifest["data"]["counts"]["actions"], 1);
        assert_eq!(manifest["data"]["counts"]["daily_jobs"], 1);
        assert_eq!(manifest["data"]["counts"]["peers"], 1);
        assert_eq!(manifest["data"]["counts"]["operations"], 0);
        assert_eq!(manifest["data"]["counts"]["events"], 0);
        assert!(manifest["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|cap| cap == "health")));
        assert_eq!(manifest["links"]["home"], "/");
        assert_eq!(manifest["links"]["health"], "/healthz");
        assert_eq!(manifest["links"]["status"], "/api/status");
    }

    // The healthz shape stays unchanged.
    let (status, body) = send(public, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    let health: Value = serde_json::from_slice(&body).expect("healthz JSON");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "hub");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));

    let _ = peer;
    let _ = app;
}
