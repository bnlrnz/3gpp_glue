//! Offline integration tests for the supervisor public dynamic gateway router
//! (S7-13): dynamic `/<slug>` lookup against the real registry, path prefix
//! stripping, streaming SSE pass-through, generic 404/error handling, route
//! separation and shared proxy limits.
//!
//! Every test uses temporary state directories, a fake lifecycle
//! spawner/probe/clock and local fake session upstreams on temporary Unix
//! sockets. No external network, real session processes or shell commands are
//! used.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_core::config::{Config, MeetingsPaths, DEFAULT_GATEWAY_MAX_REQUEST_BYTES};
use glue_meetings::supervisor::credentials::Pbkdf2Params;
use glue_meetings::supervisor::lifecycle::{
    HealthProbe, HealthStatus, LifecycleClock, LifecycleConfig, LifecycleManager, ProbeError,
    ProcessError, ProcessIdentity, ProcessSignal, ProcessTable, SessionSpawner, Sleeper,
    SpawnError, SpawnRequest,
};
use glue_meetings::supervisor::models::{NewSession, SessionRecord, SessionState};
use glue_meetings::supervisor::registry::SupervisorRegistry;
use glue_meetings::supervisor::runtime::{
    RuntimeParts, SessionAdminClient, SessionAdminError, SupervisorRuntime,
};
use glue_meetings::supervisor::trash::TrashStore;
use glue_web::gateway::{
    GatewayConfig, GatewayProxy, DEFAULT_MAX_CONCURRENT_REQUESTS, RESERVED_SLUGS,
};
use glue_web::{
    build_role_app, build_role_app_with_supervisor, build_role_app_with_supervisor_proxy, AppState,
    RoleApp, WebError,
};
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::Value;
use tempfile::{Builder as TempDirBuilder, TempDir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_stream::StreamExt;
use tower::ServiceExt;

const BASE_TIME: &str = "2026-12-22T10:00:00Z";

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// Fake lifecycle seams (no processes, sockets or real clock used)
// ---------------------------------------------------------------------------

struct FakeClock;

impl LifecycleClock for FakeClock {
    fn now(&self) -> DateTime<Utc> {
        ts(BASE_TIME)
    }
}

struct NoopSleeper;

impl Sleeper for NoopSleeper {
    fn sleep(&self, _duration: Duration) {}
}

struct NoopProcessTable;

impl ProcessTable for NoopProcessTable {
    fn identity(&self, _pid: i64) -> Option<ProcessIdentity> {
        None
    }

    fn signal(&self, pid: i64, _signal: ProcessSignal) -> Result<(), ProcessError> {
        Err(ProcessError::NotFound { pid })
    }
}

struct PanicSpawner;

impl SessionSpawner for PanicSpawner {
    fn spawn(
        &self,
        _request: &SpawnRequest,
    ) -> Result<Box<dyn glue_meetings::supervisor::lifecycle::ManagedProcess>, SpawnError> {
        Err(SpawnError::new(
            "gateway tests must never spawn a session process",
        ))
    }
}

struct HealthyProbe;

impl HealthProbe for HealthyProbe {
    fn probe(&self, session: &SessionRecord) -> Result<HealthStatus, ProbeError> {
        Ok(HealthStatus::healthy(session.id.clone()))
    }
}

struct UnavailableAdmin;

impl SessionAdminClient for UnavailableAdmin {
    fn sync(
        &self,
        _session_id: &str,
        _session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        Err(SessionAdminError::unavailable("test admin client"))
    }

    fn finalize(
        &self,
        _session_id: &str,
        _session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        Err(SessionAdminError::unavailable("test admin client"))
    }
}

// ---------------------------------------------------------------------------
// Fake session upstream harness
// ---------------------------------------------------------------------------

struct Upstream {
    _dir: TempDir,
    path: PathBuf,
    task: JoinHandle<()>,
}

impl Upstream {
    fn spawn<F, Fut>(handler: F) -> Self
    where
        F: Fn(UnixStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let dir = TempDirBuilder::new()
            .prefix("gws")
            .tempdir()
            .expect("upstream tempdir");
        let path = dir.path().join("u.sock");
        let std_listener =
            std::os::unix::net::UnixListener::bind(&path).expect("bind fake upstream socket");
        std_listener
            .set_nonblocking(true)
            .expect("set fake upstream nonblocking");
        let listener = UnixListener::from_std(std_listener).expect("adopt tokio listener");
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let handler = Arc::clone(&handler);
                                connections.spawn(async move { handler(stream).await });
                            }
                            Err(_) => break,
                        }
                    }
                    joined = connections.join_next(), if !connections.is_empty() => {
                        let _ = joined;
                    }
                }
            }
            connections.abort_all();
        });
        Self {
            _dir: dir,
            path,
            task,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn headers_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

type Capture = Arc<Mutex<Vec<CapturedRequest>>>;

fn capture() -> Capture {
    Arc::new(Mutex::new(Vec::new()))
}

fn captured(capture: &Capture) -> Vec<CapturedRequest> {
    lock(capture).clone()
}

async fn read_more(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> bool {
    let mut temp = [0_u8; 8192];
    loop {
        match stream.read(&mut temp).await {
            Ok(0) => return false,
            Ok(read) => {
                buffer.extend_from_slice(&temp[..read]);
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

async fn read_line(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> String {
    loop {
        if let Some(position) = buffer.windows(2).position(|window| window == b"\r\n") {
            let line = String::from_utf8(buffer[..position].to_vec()).expect("line utf8");
            buffer.drain(..position + 2);
            return line;
        }
        assert!(read_more(stream, buffer).await, "upstream needs line");
    }
}

async fn read_request(stream: &mut UnixStream) -> CapturedRequest {
    let mut buffer = Vec::new();
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        assert!(
            read_more(stream, &mut buffer).await,
            "upstream expected request headers"
        );
    };
    let head = String::from_utf8(buffer[..header_end].to_vec()).expect("request head utf8");
    let mut lines = head.split("\r\n");
    let request_line = lines.next().expect("request line");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().expect("method").to_owned();
    let target = parts.next().expect("target").to_owned();
    let _version = parts.next().expect("version");
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').expect("request header colon");
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    buffer.drain(..header_end + 4);

    let header_value = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let chunked = header_value("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    let content_length = header_value("content-length").and_then(|value| value.parse().ok());
    let body = if chunked {
        let mut body = Vec::new();
        loop {
            let line = read_line(stream, &mut buffer).await;
            let size_text = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16).expect("chunk size");
            if size == 0 {
                loop {
                    let trailer = read_line(stream, &mut buffer).await;
                    if trailer.is_empty() {
                        break;
                    }
                }
                break;
            }
            while buffer.len() < size + 2 {
                assert!(
                    read_more(stream, &mut buffer).await,
                    "upstream expected chunk data"
                );
            }
            body.extend_from_slice(&buffer[..size]);
            assert_eq!(&buffer[size..size + 2], b"\r\n");
            buffer.drain(..size + 2);
        }
        body
    } else if let Some(length) = content_length {
        while buffer.len() < length {
            assert!(
                read_more(stream, &mut buffer).await,
                "upstream expected fixed body"
            );
        }
        buffer[..length].to_vec()
    } else {
        Vec::new()
    };
    CapturedRequest {
        method,
        target,
        headers,
        body,
    }
}

fn response_bytes(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut raw = format!("HTTP/1.1 {status}\r\n").into_bytes();
    for (name, value) in headers {
        raw.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        raw.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("connection"))
    {
        raw.extend_from_slice(b"Connection: close\r\n");
    }
    raw.extend_from_slice(b"\r\n");
    raw.extend_from_slice(body);
    raw
}

async fn write_raw(stream: &mut UnixStream, bytes: &[u8]) {
    stream.write_all(bytes).await.expect("write response");
    stream.flush().await.expect("flush response");
}

async fn write_chunk<W: AsyncWriteExt + Unpin>(writer: &mut W, data: &[u8]) {
    writer
        .write_all(format!("{:x}\r\n", data.len()).as_bytes())
        .await
        .expect("chunk size");
    writer.write_all(data).await.expect("chunk data");
    writer.write_all(b"\r\n").await.expect("chunk terminator");
    writer.flush().await.expect("flush chunk");
}

// ---------------------------------------------------------------------------
// Supervisor test environment
// ---------------------------------------------------------------------------

struct TestEnv {
    _dir: TempDir,
    root: PathBuf,
    app: RoleApp,
}

impl TestEnv {
    fn new(meetings_extra: &str) -> Self {
        Self::new_with_options(meetings_extra, true, None)
    }

    fn new_with_options(
        meetings_extra: &str,
        public_listener: bool,
        gateway_proxy: Option<GatewayProxy>,
    ) -> Self {
        let dir = TempDirBuilder::new()
            .prefix("gwt")
            .tempdir()
            .expect("tempdir");
        let root = dir.path().to_path_buf();
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let internal_socket = root.join("internal.sock");
        let public_socket = root.join("public.sock");
        let mut toml = format!(
            "role = \"meetings-supervisor\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            state_dir.display(),
            internal_socket.display()
        );
        if public_listener {
            toml.push_str(&format!(
                "public_listener = \"{}\"\n",
                public_socket.display()
            ));
        }
        if !meetings_extra.is_empty() {
            toml.push_str("\n[meetings]\n");
            toml.push_str(meetings_extra);
            toml.push('\n');
        }
        let config = Config::from_toml_str(&toml).expect("valid supervisor config");
        let paths = MeetingsPaths::from_config(&config);
        let registry = SupervisorRegistry::open(&paths.registry_path).expect("open registry");
        let trash = TrashStore::from_paths(&paths).expect("trash store");
        let lifecycle_config = LifecycleConfig::from_meetings(config.meetings.as_ref(), &paths);
        let lifecycle = LifecycleManager::new(
            registry.clone(),
            lifecycle_config,
            Arc::new(PanicSpawner),
            Arc::new(HealthyProbe),
        )
        .with_process_table(Arc::new(NoopProcessTable))
        .with_clock(Arc::new(FakeClock))
        .with_sleeper(Arc::new(NoopSleeper));
        let parts = RuntimeParts::new(paths, registry, trash, lifecycle)
            .with_pbkdf2(Pbkdf2Params::new(1).expect("iterations"))
            .with_max_sessions(64)
            .with_admin_client(Arc::new(UnavailableAdmin));
        let runtime = SupervisorRuntime::with_parts(parts).expect("supervisor runtime");
        let app = match gateway_proxy {
            Some(proxy) => build_role_app_with_supervisor_proxy(config, Some(runtime), Some(proxy))
                .expect("build supervisor app with proxy"),
            None => {
                build_role_app_with_supervisor(config, Some(runtime)).expect("build supervisor app")
            }
        };
        Self {
            _dir: dir,
            root,
            app,
        }
    }

    fn public(&self) -> &Router {
        self.app.public.as_ref().expect("supervisor public router")
    }

    fn registry(&self) -> SupervisorRegistry {
        self.app
            .state
            .supervisor_runtime()
            .expect("supervisor runtime")
            .registry()
            .clone()
    }

    fn register_session(
        &self,
        id: &str,
        slug: &str,
        socket: &Path,
        state: SessionState,
    ) -> SessionRecord {
        let registry = self.registry();
        let now = ts(BASE_TIME);
        let folder = self.root.join("sessions").join(id);
        let input = NewSession::new(id, slug, folder, socket).with_meeting_tags([id]);
        let mut record = registry
            .create_session(&input, now)
            .expect("create session");
        match state {
            SessionState::Stopped => {}
            SessionState::Starting => {
                record = registry
                    .mark_starting(id, 4_000, Some("boot-test:4000"), now)
                    .expect("mark starting");
            }
            SessionState::Running => {
                registry
                    .mark_starting(id, 4_000, Some("boot-test:4000"), now)
                    .expect("mark starting");
                record = registry.mark_running(id, now).expect("mark running");
            }
            SessionState::Failed => {
                record = registry
                    .mark_failed_without_process(id, "synthetic failure", None, false, now)
                    .expect("mark failed");
            }
            SessionState::Trashed => {
                record = registry
                    .trash_session(id, &self.root.join("trash").join(id), now)
                    .expect("trash session");
            }
        }
        record
    }

    fn inactive_socket(&self, slug: &str) -> PathBuf {
        self.root.join(format!("inactive-{slug}.sock"))
    }
}

// ---------------------------------------------------------------------------
// Router and HTTP helpers
// ---------------------------------------------------------------------------

struct ResponseData {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl ResponseData {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("invalid JSON: {error}\n{}", self.text()))
    }

    fn location(&self) -> String {
        self.headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned()
    }

    fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_owned)
            .collect()
    }

    fn cookie_pair(&self, index: usize) -> String {
        self.set_cookies()
            .get(index)
            .unwrap_or_else(|| panic!("missing Set-Cookie at index {index}"))
            .split(';')
            .next()
            .expect("cookie pair")
            .trim()
            .to_owned()
    }
}

async fn send(router: &Router, request: Request<Body>) -> ResponseData {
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
        .expect("collect response body")
        .to_bytes()
        .to_vec();
    ResponseData {
        status,
        headers,
        body,
    }
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .expect("GET request")
}

fn assert_generic_404(response: &ResponseData, context: &str) {
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{context}");
    assert_eq!(response.text(), "Not Found", "{context}");
    let content_type = response
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("text/plain"),
        "{context}: {content_type}"
    );
    assert_eq!(
        response
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "{context}"
    );
    assert_eq!(
        response
            .headers
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff"),
        "{context}"
    );
}

fn assert_generic_error(response: &ResponseData, status: StatusCode, context: &str) {
    assert_eq!(response.status, status, "{context}: {}", response.text());
    assert_eq!(
        response.text(),
        status.canonical_reason().unwrap_or("request failed"),
        "{context}"
    );
    let content_type = response
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("text/plain"),
        "{context}: {content_type}"
    );
    assert_eq!(
        response
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "{context}"
    );
}

// ---------------------------------------------------------------------------
// Tests: forwarding, headers, streaming
// ---------------------------------------------------------------------------

#[tokio::test]
async fn supervisor_gateway_forwards_paths_method_body_headers_and_response() {
    let env = TestEnv::new("");
    let captures = capture();
    let upstream_captures = captures.clone();
    let upstream = Upstream::spawn(move |mut stream| {
        let captures = upstream_captures.clone();
        async move {
            let request = read_request(&mut stream).await;
            lock(&captures).push(request);
            let body = br#"{"ok":true}"#;
            let headers = [
                ("Content-Type", "application/json"),
                ("Cache-Control", "no-store"),
                ("Location", "/sa3-900/next?ok=1"),
                ("Set-Cookie", "glue_session=one; Path=/sa3-900; HttpOnly"),
                ("Set-Cookie", "other=two; Path=/sa3-900"),
                ("Connection", "keep-alive, X-Hop"),
                ("X-Hop", "upstream-secret"),
                ("X-Upstream", "yes"),
            ];
            let raw = response_bytes("201 Created", &headers, body);
            write_raw(&mut stream, &raw).await;
        }
    });
    env.register_session("SA3_900", "sa3-900", upstream.path(), SessionState::Running);

    let router = env.public();

    let root_no_slash = send(router, get("/sa3-900")).await;
    assert_eq!(root_no_slash.status, StatusCode::CREATED);
    let root_slash = send(router, get("/sa3-900/")).await;
    assert_eq!(root_slash.status, StatusCode::CREATED);

    let post = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/sa3-900/api/v1/status?x=1&y=two")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "17")
            .header(header::COOKIE, "glue_session=one; other=two")
            .header("x-csrf-token", "csrf-123")
            .header(header::AUTHORIZATION, "Bearer session-token")
            .header("x-custom", "value")
            .header(header::CONNECTION, "keep-alive, x-drop")
            .header("x-drop", "secret")
            .header(header::HOST, "public.example.test")
            .body(Body::from(r#"{"hello":"world"}"#))
            .expect("POST request"),
    )
    .await;
    assert_eq!(post.status, StatusCode::CREATED);

    for response in [&root_no_slash, &root_slash, &post] {
        assert_eq!(
            response
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            response
                .headers
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(response.location(), "/sa3-900/next?ok=1");
        assert_eq!(
            response.set_cookies(),
            vec![
                "glue_session=one; Path=/sa3-900; HttpOnly".to_owned(),
                "other=two; Path=/sa3-900".to_owned(),
            ]
        );
        assert_eq!(
            response
                .headers
                .get("x-upstream")
                .and_then(|value| value.to_str().ok()),
            Some("yes")
        );
        assert!(response.headers.get("x-hop").is_none());
        assert!(response.headers.get(header::CONNECTION).is_none());
        assert_eq!(response.text(), r#"{"ok":true}"#);
    }

    let internal = send(router, get("/sa3-900/internal/v1/health")).await;
    assert_generic_404(&internal, "session internal path");
    let internal_post = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/sa3-900/internal/v1/supervisor/sync")
            .body(Body::empty())
            .expect("internal POST"),
    )
    .await;
    assert_generic_404(&internal_post, "session internal supervisor path");

    let requests = captured(&captures);
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].target, "/");

    let post_upstream = &requests[2];
    assert_eq!(post_upstream.method, "POST");
    assert_eq!(post_upstream.target, "/api/v1/status?x=1&y=two");
    assert_eq!(post_upstream.body, br#"{"hello":"world"}"#);
    assert_eq!(post_upstream.header("host"), Some("localhost"));
    assert_eq!(post_upstream.header("connection"), Some("close"));
    assert_eq!(
        post_upstream.header("cookie"),
        Some("glue_session=one; other=two")
    );
    assert_eq!(post_upstream.header("x-csrf-token"), Some("csrf-123"));
    assert_eq!(
        post_upstream.header("authorization"),
        Some("Bearer session-token")
    );
    assert_eq!(post_upstream.header("x-custom"), Some("value"));
    assert_eq!(
        post_upstream.header("content-type"),
        Some("application/json")
    );
    assert_eq!(post_upstream.headers_all("host"), vec!["localhost"]);
    assert!(post_upstream.header("x-drop").is_none());
    assert!(post_upstream.header("x-csrf-token").is_some());
}

#[tokio::test]
async fn supervisor_gateway_streams_sse_without_buffering() {
    let env = TestEnv::new("");
    let captures = capture();
    let upstream_captures = captures.clone();
    let release = Arc::new(Notify::new());
    let upstream_release = release.clone();
    let upstream = Upstream::spawn(move |mut stream| {
        let captures = upstream_captures.clone();
        let release = upstream_release.clone();
        async move {
            let request = read_request(&mut stream).await;
            lock(&captures).push(request);
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            write_raw(&mut stream, head).await;
            write_chunk(&mut stream, b"data: first\n\n").await;
            release.notified().await;
            write_chunk(&mut stream, b"data: second\n\n").await;
            write_raw(&mut stream, b"0\r\n\r\n").await;
        }
    });
    env.register_session("SA3_900", "sa3-900", upstream.path(), SessionState::Running);

    let response = env
        .public()
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/sa3-900/api/v1/events?follow=1")
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .expect("SSE request"),
        )
        .await
        .expect("SSE response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        response
            .headers()
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );

    let mut body = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("first SSE event should arrive before upstream finishes")
        .expect("stream ended early")
        .expect("first SSE chunk");
    let first_text = String::from_utf8(first.to_vec()).expect("first chunk utf8");
    assert!(first_text.contains("data: first"), "{first_text}");
    assert!(!first_text.contains("data: second"), "{first_text}");

    release.notify_one();
    let second = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("second SSE event")
        .expect("stream ended early")
        .expect("second SSE chunk");
    assert!(
        String::from_utf8_lossy(&second).contains("data: second"),
        "{second:?}"
    );
    let end = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("stream end");
    assert!(end.is_none(), "stream should end after upstream closes");

    let requests = captured(&captures);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/api/v1/events?follow=1");
    assert_eq!(requests[0].header("accept"), Some("text/event-stream"));
}

// ---------------------------------------------------------------------------
// Tests: slug validation, generic 404s, route separation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn supervisor_gateway_generic_404s_reserved_invalid_inactive_and_no_leaks() {
    let env = TestEnv::new("");
    let live_captures = capture();
    let live_capture_for_upstream = live_captures.clone();
    let live_upstream = Upstream::spawn(move |mut stream| {
        let captures = live_capture_for_upstream.clone();
        async move {
            let request = read_request(&mut stream).await;
            lock(&captures).push(request);
            let raw = response_bytes("200 OK", &[("Content-Type", "text/plain")], b"live");
            write_raw(&mut stream, &raw).await;
        }
    });
    env.register_session(
        "LIVE_1",
        "live-one",
        live_upstream.path(),
        SessionState::Running,
    );

    let starting_captures = capture();
    let starting_capture_for_upstream = starting_captures.clone();
    let starting_upstream = Upstream::spawn(move |mut stream| {
        let captures = starting_capture_for_upstream.clone();
        async move {
            let request = read_request(&mut stream).await;
            lock(&captures).push(request);
            let raw = response_bytes("200 OK", &[("Content-Type", "text/plain")], b"starting");
            write_raw(&mut stream, &raw).await;
        }
    });
    env.register_session(
        "STARTING_1",
        "starting-one",
        starting_upstream.path(),
        SessionState::Starting,
    );

    for (id, slug, state) in [
        ("STOPPED_1", "stopped-one", SessionState::Stopped),
        ("FAILED_1", "failed-one", SessionState::Failed),
        ("TRASHED_1", "trashed-one", SessionState::Trashed),
    ] {
        env.register_session(id, slug, &env.inactive_socket(slug), state);
    }

    // Even if the registry database contains a routable-looking row with a
    // reserved slug (bypassing model validation), the gateway rejects the
    // slug before lookup and never contacts its socket.
    let admin_captures = capture();
    let admin_capture_for_upstream = admin_captures.clone();
    let admin_upstream = Upstream::spawn(move |mut stream| {
        let captures = admin_capture_for_upstream.clone();
        async move {
            let request = read_request(&mut stream).await;
            lock(&captures).push(request);
            let raw = response_bytes("200 OK", &[], b"admin-should-not-route");
            write_raw(&mut stream, &raw).await;
        }
    });
    {
        let conn = rusqlite::Connection::open(env.registry().path()).expect("open registry sqlite");
        conn.execute(
            "INSERT INTO sessions
                (id, slug, folder_path, socket_path, state, desired_state, pid,
                 meeting_tags_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'running', 'running', 1, ?5, ?6, ?6)",
            params![
                "EVIL_ADMIN",
                "admin",
                env.root.join("evil-admin").display().to_string(),
                admin_upstream.path().display().to_string(),
                "[\"EVIL_ADMIN\"]",
                BASE_TIME,
            ],
        )
        .expect("insert reserved slug row");
    }

    let router = env.public();

    // Starting and running sessions are routable.
    let live = send(router, get("/live-one/ping")).await;
    assert_eq!(live.status, StatusCode::OK);
    assert_eq!(live.text(), "live");
    let starting = send(router, get("/starting-one/ping")).await;
    assert_eq!(starting.status, StatusCode::OK);
    assert_eq!(starting.text(), "starting");

    let mut not_found_paths = vec![
        "/missing".to_owned(),
        "/missing/".to_owned(),
        "/missing/api/v1?x=1".to_owned(),
        "/stopped-one".to_owned(),
        "/stopped-one/api".to_owned(),
        "/failed-one".to_owned(),
        "/failed-one/".to_owned(),
        "/trashed-one".to_owned(),
        "/trashed-one/api".to_owned(),
        "/a.b".to_owned(),
        "/bad%2Fslug".to_owned(),
        "/bad%20slug".to_owned(),
        "/%2e%2e".to_owned(),
        "/../escape".to_owned(),
        "/internal/v1/meetings/status".to_owned(),
        "/internal/v1/health".to_owned(),
        "/static/unknown.css".to_owned(),
        "/api/unknown".to_owned(),
        "/healthz/extra".to_owned(),
        "/ADMIN".to_owned(),
        "/Admin/panel".to_owned(),
        "/admin/".to_owned(),
        format!("/{}", "a".repeat(129)),
    ];
    // Every reserved slug (single segment) is a generic 404 on the dynamic
    // gateway unless a registered static/health route owns that exact path.
    for slug in RESERVED_SLUGS {
        if matches!(*slug, "healthz") {
            continue;
        }
        not_found_paths.push(format!("/{slug}"));
    }
    for path in &not_found_paths {
        let request = Request::builder()
            .method("GET")
            .uri(path.as_str())
            .body(Body::empty())
            .unwrap_or_else(|error| panic!("build request for {path}: {error}"));
        let response = send(router, request).await;
        assert_generic_404(&response, path);
        let text = response.text();
        for secret in [
            env.root.display().to_string(),
            "EVIL_ADMIN".to_owned(),
            "stopped-one.sock".to_owned(),
            "socket".to_owned(),
            "registry".to_owned(),
        ] {
            assert!(!text.contains(&secret), "{path} leaked {secret}: {text}");
        }
    }

    // Registered health/static routes keep precedence over the dynamic
    // patterns.
    let health = send(router, get("/healthz")).await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(health.json()["role"], "meetings-supervisor");
    let status = send(router, get("/api/status")).await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.json()["role"], "meetings-supervisor");
    for static_path in ["/static/app.css", "/static/app.js"] {
        let static_response = send(router, get(static_path)).await;
        assert_eq!(static_response.status, StatusCode::OK, "{static_path}");
    }

    // Invalid target paths under a valid running slug are rejected by gateway
    // path validation with generic 400 responses and never reach upstream.
    for path in [
        "/live-one/%2e%2e/secret",
        "/live-one/../secret",
        "/live-one/a%2Fb",
        "/live-one/%5cwindows",
        "http://public.example.test/live-one/ping",
    ] {
        let response = send(router, get(path)).await;
        assert_generic_error(&response, StatusCode::BAD_REQUEST, path);
    }

    // Overlong request targets are rejected generically before lookup.
    let long_query = format!("/live-one/x?q={}", "a".repeat(17_000));
    let response = send(router, get(&long_query)).await;
    assert_generic_error(&response, StatusCode::BAD_REQUEST, "overlong target");

    // No rejected/reserved/inactive slug reached any upstream.
    assert_eq!(captured(&live_captures).len(), 1);
    assert_eq!(captured(&starting_captures).len(), 1);
    assert!(captured(&admin_captures).is_empty());
}

// ---------------------------------------------------------------------------
// Tests: upstream errors, body limits, cookie flow
// ---------------------------------------------------------------------------

#[tokio::test]
async fn supervisor_gateway_upstream_errors_and_body_limit_are_generic() {
    let env = TestEnv::new("gateway_max_request_bytes = 32");
    assert_eq!(
        env.app
            .state
            .gateway_proxy()
            .expect("gateway proxy")
            .config()
            .max_request_bytes,
        32
    );

    let live_captures = capture();
    let live_capture_for_upstream = live_captures.clone();
    let live_upstream = Upstream::spawn(move |mut stream| {
        let captures = live_capture_for_upstream.clone();
        async move {
            let request = read_request(&mut stream).await;
            let response = response_bytes(
                "200 OK",
                &[("Content-Type", "text/plain")],
                format!("len={}", request.body.len()).as_bytes(),
            );
            lock(&captures).push(request);
            write_raw(&mut stream, &response).await;
        }
    });
    env.register_session(
        "LIVE_1",
        "live-one",
        live_upstream.path(),
        SessionState::Running,
    );

    let missing_socket = env.root.join("missing-upstream.sock");
    env.register_session("DOWN_1", "down-one", &missing_socket, SessionState::Running);
    let down_response = send(env.public(), get("/down-one/ping")).await;
    assert_generic_error(&down_response, StatusCode::BAD_GATEWAY, "upstream down");
    let down_text = down_response.text();
    assert!(!down_text.contains(&missing_socket.display().to_string()));
    assert!(!down_text.contains(&env.root.display().to_string()));
    assert!(!down_text.contains("down-one"));

    let malformed_upstream = Upstream::spawn(|mut stream| async move {
        let _request = read_request(&mut stream).await;
        // Close without writing response headers.
    });
    env.register_session(
        "BAD_1",
        "bad-one",
        malformed_upstream.path(),
        SessionState::Running,
    );
    let malformed = send(env.public(), get("/bad-one/ping")).await;
    assert_generic_error(&malformed, StatusCode::BAD_GATEWAY, "malformed upstream");
    assert!(!malformed.text().contains(&env.root.display().to_string()));

    // Exactly the configured limit is forwarded.
    let exact = send(
        env.public(),
        Request::builder()
            .method("POST")
            .uri("/live-one/upload")
            .header(header::CONTENT_LENGTH, "32")
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(vec![b'x'; 32]))
            .expect("exact limit request"),
    )
    .await;
    assert_eq!(exact.status, StatusCode::OK);
    assert_eq!(exact.text(), "len=32");

    // A streaming request body without Content-Length is forwarded chunked
    // (unbuffered) and remains under the configured limit.
    let streamed = send(
        env.public(),
        Request::builder()
            .method("POST")
            .uri("/live-one/stream")
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from_stream(tokio_stream::iter(vec![
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"part-one-")),
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"part-two")),
            ])))
            .expect("streamed request"),
    )
    .await;
    assert_eq!(streamed.status, StatusCode::OK);
    assert_eq!(streamed.text(), "len=17");

    // Declared Content-Length over the limit and unbounded/deferred body over
    // the limit both return generic 413 without contacting upstream.
    let declared = send(
        env.public(),
        Request::builder()
            .method("POST")
            .uri("/live-one/upload")
            .header(header::CONTENT_LENGTH, "33")
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(vec![b'x'; 33]))
            .expect("declared oversize request"),
    )
    .await;
    assert_generic_error(
        &declared,
        StatusCode::PAYLOAD_TOO_LARGE,
        "declared oversize",
    );
    assert!(!declared.text().contains("32"));
    assert!(!declared.text().contains(&env.root.display().to_string()));

    let undeclared = send(
        env.public(),
        Request::builder()
            .method("POST")
            .uri("/live-one/upload")
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(vec![b'y'; 33]))
            .expect("undeclared oversize request"),
    )
    .await;
    assert_generic_error(
        &undeclared,
        StatusCode::PAYLOAD_TOO_LARGE,
        "undeclared oversize",
    );

    let requests = captured(&live_captures);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body.len(), 32);
    assert_eq!(requests[1].body, b"part-one-part-two");
}

#[tokio::test]
async fn supervisor_gateway_forwards_login_cookie_flow_end_to_end() {
    let env = TestEnv::new("");
    let captures = capture();
    let upstream_captures = captures.clone();
    let upstream = Upstream::spawn(move |mut stream| {
        let captures = upstream_captures.clone();
        async move {
            let request = read_request(&mut stream).await;
            let target = request.target.clone();
            let method = request.method.clone();
            lock(&captures).push(request);
            let raw = match (method.as_str(), target.as_str()) {
                ("GET", "/login") => response_bytes(
                    "200 OK",
                    &[
                        ("Content-Type", "text/html; charset=utf-8"),
                        (
                            "Set-Cookie",
                            "glue_session=anon-123; Path=/sa3-900; HttpOnly; SameSite=Lax",
                        ),
                    ],
                    b"<form method=\"post\" action=\"/sa3-900/login\"></form>",
                ),
                ("POST", "/login") => response_bytes(
                    "303 See Other",
                    &[
                        ("Location", "/sa3-900/"),
                        (
                            "Set-Cookie",
                            "glue_session=anon-123; Path=/sa3-900; HttpOnly; SameSite=Lax; Max-Age=0",
                        ),
                        (
                            "Set-Cookie",
                            "glue_session=rotated-456; Path=/sa3-900; HttpOnly; Secure; SameSite=Lax",
                        ),
                    ],
                    b"",
                ),
                ("GET", "/api/meeting") => response_bytes(
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    br#"{"authenticated":true}"#,
                ),
                _ => response_bytes("404 Not Found", &[], b"not found"),
            };
            write_raw(&mut stream, &raw).await;
        }
    });
    env.register_session("SA3_900", "sa3-900", upstream.path(), SessionState::Running);

    let router = env.public();
    let login_page = send(router, get("/sa3-900/login")).await;
    assert_eq!(login_page.status, StatusCode::OK);
    let login_cookies = login_page.set_cookies();
    assert_eq!(login_cookies.len(), 1);
    assert!(
        login_cookies[0].contains("Path=/sa3-900"),
        "{login_cookies:?}"
    );
    let anonymous = login_page.cookie_pair(0);

    let login_submit = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/sa3-900/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, anonymous.as_str())
            .body(Body::from("token=password&_csrf=token"))
            .expect("login POST"),
    )
    .await;
    assert_eq!(login_submit.status, StatusCode::SEE_OTHER);
    assert_eq!(login_submit.location(), "/sa3-900/");
    let rotated_cookies = login_submit.set_cookies();
    assert_eq!(rotated_cookies.len(), 2, "{rotated_cookies:?}");
    assert!(rotated_cookies
        .iter()
        .all(|cookie| cookie.contains("Path=/sa3-900")));
    let rotated = login_submit.cookie_pair(1);

    let meeting = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/sa3-900/api/meeting")
            .header(header::COOKIE, rotated.as_str())
            .body(Body::empty())
            .expect("meeting GET"),
    )
    .await;
    assert_eq!(meeting.status, StatusCode::OK);
    assert_eq!(meeting.json()["authenticated"], true);

    let requests = captured(&captures);
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].target, "/login");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].target, "/login");
    assert_eq!(requests[1].body, b"token=password&_csrf=token");
    assert_eq!(requests[1].header("cookie"), Some(anonymous.as_str()));
    assert_eq!(requests[2].target, "/api/meeting");
    assert_eq!(requests[2].header("cookie"), Some(rotated.as_str()));
}

// ---------------------------------------------------------------------------
// Tests: shared proxy configuration, limits and router separation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn supervisor_gateway_state_uses_shared_configured_proxy_and_role_separation() {
    let default_env = TestEnv::new("");
    let default_proxy = default_env
        .app
        .state
        .gateway_proxy()
        .expect("default supervisor gateway proxy");
    assert_eq!(
        default_proxy.config().max_request_bytes,
        DEFAULT_GATEWAY_MAX_REQUEST_BYTES
    );
    assert_eq!(
        default_proxy.config().max_concurrent_requests,
        DEFAULT_MAX_CONCURRENT_REQUESTS
    );
    let cloned_proxy = default_env
        .app
        .state
        .clone()
        .gateway_proxy()
        .expect("cloned state proxy")
        .clone();
    assert!(Arc::ptr_eq(default_proxy, &cloned_proxy));

    let configured = TestEnv::new("gateway_max_request_bytes = 12345");
    let configured_proxy = configured
        .app
        .state
        .gateway_proxy()
        .expect("configured proxy");
    assert_eq!(configured_proxy.config().max_request_bytes, 12345);
    assert_eq!(
        configured_proxy.config().max_concurrent_requests,
        DEFAULT_MAX_CONCURRENT_REQUESTS
    );

    let injected_config = GatewayConfig {
        max_request_bytes: 99,
        max_concurrent_requests: 7,
        ..GatewayConfig::default()
    };
    let injected = TestEnv::new_with_options(
        "gateway_max_request_bytes = 12345",
        true,
        Some(GatewayProxy::new(injected_config.clone())),
    );
    let injected_proxy = injected.app.state.gateway_proxy().expect("injected proxy");
    assert_eq!(injected_proxy.config().max_request_bytes, 99);
    assert_eq!(injected_proxy.config().max_concurrent_requests, 7);
    assert_eq!(
        injected_proxy.config().connect_timeout,
        injected_config.connect_timeout
    );

    // Public supervisor router has the gateway but never internal admin APIs.
    let captures = capture();
    let capture_for_upstream = captures.clone();
    let upstream = Upstream::spawn(move |mut stream| {
        let captures = capture_for_upstream.clone();
        async move {
            let request = read_request(&mut stream).await;
            lock(&captures).push(request);
            let raw = response_bytes("200 OK", &[], b"hello");
            write_raw(&mut stream, &raw).await;
        }
    });
    default_env.register_session("LIVE_1", "live-one", upstream.path(), SessionState::Running);
    let public = default_env.public();
    let public_live = send(public, get("/live-one/ping")).await;
    assert_eq!(public_live.status, StatusCode::OK);
    assert_eq!(public_live.text(), "hello");
    for internal_path in [
        "/internal/v1/meetings/status",
        "/internal/v1/meetings/sessions",
        "/internal/v1/health",
    ] {
        let response = send(public, get(internal_path)).await;
        assert_generic_404(&response, internal_path);
    }

    // Internal supervisor router mounts admin/mail APIs but not the dynamic
    // public slug gateway.
    let internal_status = send(
        &default_env.app.internal,
        get("/internal/v1/meetings/status"),
    )
    .await;
    assert_eq!(internal_status.status, StatusCode::OK);
    assert_eq!(internal_status.json()["healthy"], true);
    let internal_mail = send(
        &default_env.app.internal,
        get("/internal/v1/meetings/mail/health"),
    )
    .await;
    assert_eq!(internal_mail.status, StatusCode::OK);
    for public_path in ["/live-one", "/live-one/ping", "/"] {
        let request = Request::builder()
            .method("GET")
            .uri(public_path)
            .body(Body::empty())
            .expect("internal request");
        let response = send(&default_env.app.internal, request).await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "internal router must not proxy {public_path}"
        );
    }
    assert_eq!(captured(&captures).len(), 1);

    // No public listener configured: no public router is built at all.
    let no_public = TestEnv::new_with_options("", false, None);
    assert!(no_public.app.public.is_none());
    let status = send(&no_public.app.internal, get("/internal/v1/meetings/status")).await;
    assert_eq!(status.status, StatusCode::OK);

    // Injecting a proxy for a non-supervisor role is rejected.
    let other_dir = TempDirBuilder::new()
        .prefix("gwr")
        .tempdir()
        .expect("tempdir");
    let stats_config = Config::from_toml_str(&format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        other_dir.path().join("state").display(),
        other_dir.path().join("internal.sock").display()
    ))
    .expect("stats config");
    let error = match AppState::from_config_with_supervisor_proxy(
        stats_config,
        None,
        Some(GatewayProxy::new(GatewayConfig::default())),
    ) {
        Ok(_) => panic!("proxy for non-supervisor role must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, WebError::InvalidConfig(_)), "{error:?}");

    let stats_config = Config::from_toml_str(&format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        other_dir.path().join("state").display(),
        other_dir.path().join("internal.sock").display()
    ))
    .expect("stats config");
    let stats_app = build_role_app(stats_config).expect("stats app");
    assert!(stats_app.public.is_none());
    assert!(stats_app.state.gateway_proxy().is_none());

    // Another role with a public listener is unchanged: no dynamic gateway.
    let sa3_root = other_dir.path().join("sa3");
    std::fs::create_dir_all(&sa3_root).expect("sa3 root");
    let token_path = sa3_root.join("operator.token");
    std::fs::write(&token_path, "operator-token\n").expect("write token");
    let sa3_config = Config::from_toml_str(&format!(
        "role = \"sa3\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\ncookie_name = \"glue_session\"\n",
        sa3_root.join("state").display(),
        sa3_root.join("public.sock").display(),
        sa3_root.join("internal.sock").display(),
        token_path.display()
    ))
    .expect("sa3 config");
    let sa3_app = build_role_app(sa3_config).expect("sa3 app");
    assert!(sa3_app.state.gateway_proxy().is_none());
    let sa3_public = sa3_app.public.as_ref().expect("sa3 public router");
    let response = send(sa3_public, get("/live-one")).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn supervisor_gateway_concurrency_limit_is_shared_across_requests() {
    let proxy = GatewayProxy::new(GatewayConfig {
        max_request_bytes: DEFAULT_GATEWAY_MAX_REQUEST_BYTES,
        max_concurrent_requests: 1,
        ..GatewayConfig::default()
    });
    let env = TestEnv::new_with_options("", true, Some(proxy));

    let release = Arc::new(Notify::new());
    let upstream_release = release.clone();
    let connections = Arc::new(Mutex::new(0_usize));
    let upstream_connections = connections.clone();
    let captures = capture();
    let upstream_captures = captures.clone();
    let upstream = Upstream::spawn(move |mut stream| {
        let release = upstream_release.clone();
        let connections = upstream_connections.clone();
        let captures = upstream_captures.clone();
        async move {
            let index = {
                let mut count = lock(&connections);
                let index = *count;
                *count += 1;
                index
            };
            let request = read_request(&mut stream).await;
            lock(&captures).push(request);
            if index == 0 {
                let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 10\r\nConnection: close\r\n\r\n";
                write_raw(&mut stream, head).await;
                stream.write_all(b"hello").await.expect("first body bytes");
                stream.flush().await.expect("flush first body bytes");
                release.notified().await;
                stream.write_all(b"world").await.expect("second body bytes");
                stream.flush().await.expect("flush second body bytes");
            } else {
                let raw = response_bytes("204 No Content", &[], b"");
                write_raw(&mut stream, &raw).await;
            }
        }
    });
    env.register_session("LIVE_1", "live-one", upstream.path(), SessionState::Running);

    let first = env
        .public()
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/live-one/stream")
                .body(Body::empty())
                .expect("first request"),
        )
        .await
        .expect("first response");
    assert_eq!(first.status(), StatusCode::OK);
    let mut body = first.into_body().into_data_stream();
    let first_chunk = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("first chunk timeout")
        .expect("first chunk missing")
        .expect("first chunk error");
    assert_eq!(&first_chunk[..], b"hello");

    // The first streaming response still holds the single concurrency permit.
    let limited = send(env.public(), get("/live-one/other")).await;
    assert_generic_error(
        &limited,
        StatusCode::SERVICE_UNAVAILABLE,
        "concurrency limit",
    );
    assert_eq!(captured(&captures).len(), 1);

    release.notify_one();
    let mut rest = Vec::new();
    while let Some(chunk) = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("body drain timeout")
    {
        rest.extend_from_slice(&chunk.expect("body chunk"));
    }
    assert_eq!(rest, b"world");

    // Once the first stream finishes, the shared permit is released and a new
    // request succeeds on the same proxy/state.
    let mut recovered = false;
    for _ in 0..200 {
        let response = send(env.public(), get("/live-one/again")).await;
        if response.status == StatusCode::NO_CONTENT {
            recovered = true;
            break;
        }
        assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(recovered, "concurrency permit was not released");
    assert_eq!(captured(&captures).len(), 2);
}
