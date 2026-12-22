//! Offline integration tests for the supervisor internal shared-mail HTTP API
//! and AppState/router wiring (S7-19).
//!
//! Everything runs offline and deterministically: temporary state and mailbox
//! directories, a fake clock and fake supervisor process seams (which refuse to
//! spawn), and an injected `CentralMailService` with a fixed clock. No network,
//! real services or real data are used.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::{Config, MeetingsPaths, DEFAULT_MAX_SESSIONS};
use glue_meetings::mail::blobs::sha256_hex;
use glue_meetings::mail::service::CentralMailService;
use glue_meetings::mail::store::{NewCentralMessage, NewMailTag};
use glue_meetings::supervisor::credentials::Pbkdf2Params;
use glue_meetings::supervisor::lifecycle::{
    HealthProbe, HealthStatus, LifecycleClock, LifecycleConfig, LifecycleManager, ManagedProcess,
    MeetingJsonConfigProvider, ProbeError, SessionSpawner, SpawnError, SpawnRequest,
};
use glue_meetings::supervisor::models::SessionRecord;
use glue_meetings::supervisor::registry::SupervisorRegistry;
use glue_meetings::supervisor::runtime::{RuntimeParts, SupervisorRuntime};
use glue_meetings::supervisor::trash::TrashStore;
use glue_web::{
    build_role_app, build_role_app_with_supervisor, build_role_app_with_supervisor_and_mail,
    AppState, RoleApp, WebError,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};
use tower::ServiceExt;

const BASE_TIME: &str = "2026-10-12T08:00:00Z";

// ---------------------------------------------------------------------------
// Fake clock and non-spawning supervisor seams
// ---------------------------------------------------------------------------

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

#[derive(Clone)]
struct TestClock {
    now: Arc<Mutex<DateTime<Utc>>>,
}

impl TestClock {
    fn new(start: &str) -> Self {
        Self {
            now: Arc::new(Mutex::new(ts(start))),
        }
    }

    fn get(&self) -> DateTime<Utc> {
        *lock(&self.now)
    }

    fn set(&self, raw: &str) {
        *lock(&self.now) = ts(raw);
    }

    fn rfc3339(&self) -> String {
        self.get().to_rfc3339_opts(SecondsFormat::Micros, true)
    }
}

impl LifecycleClock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        self.get()
    }
}

struct RefusingSpawner;

impl SessionSpawner for RefusingSpawner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn ManagedProcess>, SpawnError> {
        Err(SpawnError::new(format!(
            "test spawner refuses to spawn session {}",
            request.session_id
        )))
    }
}

struct AlwaysHealthyProbe;

impl HealthProbe for AlwaysHealthyProbe {
    fn probe(&self, session: &SessionRecord) -> Result<HealthStatus, ProbeError> {
        Ok(HealthStatus::healthy(session.id.clone()))
    }
}

fn supervisor_config(state_dir: &Path, socket: &Path) -> Config {
    fs::create_dir_all(state_dir).expect("state dir");
    let toml = format!(
        "role = \"meetings-supervisor\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\npublic_listener = \"{}\"\n[meetings]\nmail_scan_interval_secs = 60\n",
        state_dir.display(),
        socket.display(),
        state_dir.join("public.sock").display(),
    );
    Config::from_toml_str(&toml).expect("valid supervisor config")
}

fn stats_config(state_dir: &Path, socket: &Path) -> Config {
    fs::create_dir_all(state_dir).expect("state dir");
    let toml = format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        state_dir.display(),
        socket.display(),
    );
    Config::from_toml_str(&toml).expect("valid stats config")
}

fn supervisor_runtime(config: &Config, clock: &TestClock) -> SupervisorRuntime {
    let paths = MeetingsPaths::from_config(config);
    let registry = SupervisorRegistry::open(&paths.registry_path).expect("open registry");
    let trash = TrashStore::from_paths(&paths).expect("trash store");
    let lifecycle_config = LifecycleConfig::from_meetings(config.meetings.as_ref(), &paths);
    let lifecycle = LifecycleManager::new(
        registry.clone(),
        lifecycle_config,
        Arc::new(RefusingSpawner),
        Arc::new(AlwaysHealthyProbe),
    )
    .with_clock(Arc::new(clock.clone()))
    .with_config_provider(Arc::new(MeetingJsonConfigProvider));
    let parts = RuntimeParts::new(paths, registry, trash, lifecycle)
        .with_pbkdf2(Pbkdf2Params::new(1).expect("iterations"))
        .with_max_sessions(DEFAULT_MAX_SESSIONS);
    SupervisorRuntime::with_parts(parts).expect("supervisor runtime")
}

// ---------------------------------------------------------------------------
// Harness and HTTP helpers
// ---------------------------------------------------------------------------

struct TestEnv {
    _dir: TempDir,
    root: PathBuf,
    clock: TestClock,
    service: CentralMailService,
    app: RoleApp,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let state_dir = root.join("state");
        let config = supervisor_config(&state_dir, &root.join("run/internal.sock"));
        let clock = TestClock::new(BASE_TIME);
        let clock_for_service = clock.clone();
        let service = CentralMailService::from_config(&config)
            .expect("central mail service from config")
            .with_clock(move || clock_for_service.rfc3339());
        let runtime = supervisor_runtime(&config, &clock);
        let app = build_role_app_with_supervisor_and_mail(
            config.clone(),
            Some(runtime),
            Some(service.clone()),
        )
        .expect("build supervisor app with injected mail service");
        Self {
            _dir: dir,
            root,
            clock,
            service,
            app,
        }
    }

    fn router(&self) -> &Router {
        &self.app.internal
    }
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

fn post_empty(path: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .body(Body::empty())
        .expect("POST request")
}

fn post_json(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("POST request")
}

fn patch_json(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("PATCH")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("PATCH request")
}

fn delete(path: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(path)
        .body(Body::empty())
        .expect("DELETE request")
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("valid JSON body")
}

fn assert_error(body: &[u8], expected_code: &str) -> Value {
    let value = json_body(body);
    let object = value.as_object().expect("error body object");
    assert_eq!(object.len(), 2, "error body should only have error/message");
    assert_eq!(value["error"], expected_code);
    assert!(value["message"].is_string());
    value
}

// ---------------------------------------------------------------------------
// Synthetic mailbox fixtures
// ---------------------------------------------------------------------------

fn raw_mail(id: &str, subject: &str, body: &str) -> String {
    let mut raw = String::new();
    raw.push_str("From: Alice Example <alice@test.invalid>\n");
    raw.push_str("To: Delegates <delegates@example.invalid>\n");
    raw.push_str(&format!("Subject: {subject}\n"));
    raw.push_str("Date: Mon, 12 Oct 2026 09:00:00 +0000\n");
    raw.push_str(&format!("Message-ID: <{id}>\n"));
    raw.push_str("MIME-Version: 1.0\n");
    raw.push_str("Content-Type: text/plain; charset=utf-8\n\n");
    raw.push_str(body);
    if !body.ends_with('\n') {
        raw.push('\n');
    }
    raw
}

fn mbox_entry(raw: &str) -> String {
    format!("From alice@test.invalid Mon Oct 12 09:00:00 2026\n{raw}")
}

fn write_mbox(path: &Path, raws: &[String]) {
    let mut content = String::new();
    for (index, raw) in raws.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(&mbox_entry(raw));
    }
    fs::write(path, content).expect("write mbox");
}

fn append_mbox(path: &Path, raw: &str) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open mbox for append");
    file.write_all(b"\n").expect("write separator");
    file.write_all(mbox_entry(raw).as_bytes())
        .expect("append mbox entry");
}

async fn add_source(env: &TestEnv, payload: Value) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, body) = send(
        env.router(),
        post_json("/internal/v1/meetings/mail/sources", &payload.to_string()),
    )
    .await;
    (status, headers, json_body(&body))
}

async fn list_all_messages(env: &TestEnv) -> Vec<Value> {
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/messages?limit=500"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    json_body(&body)["messages"]
        .as_array()
        .expect("messages array")
        .clone()
}

fn message_item<'a>(messages: &'a [Value], message_id: &str) -> &'a Value {
    messages
        .iter()
        .find(|item| item["message"]["message_id"].as_str() == Some(message_id))
        .unwrap_or_else(|| panic!("missing message {message_id} in {messages:?}"))
}

// ---------------------------------------------------------------------------
// State, role wiring and router mounting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn state_wiring_builds_injects_and_rejects_mail_service_by_role() {
    let env = TestEnv::new();
    assert!(env.app.state.supervisor_runtime().is_some());
    assert!(env.app.state.mail_service().is_some());
    assert_eq!(
        env.app.state.role(),
        glue_core::config::Role::MeetingsSupervisor
    );

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/health")).await;
    assert_eq!(status, StatusCode::OK);
    let health = json_body(&body);
    assert_eq!(health["healthy"], true);
    assert_eq!(health["worker_running"], false);
    assert_eq!(health["sources_total"], 0);
    assert_eq!(health["storage"]["messages"], 0);

    // Existing supervisor session routes still work alongside mail routes.
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["counts"]["total"], 0);
    let (status, _, _) = send(env.router(), get("/internal/v1/meetings/sessions")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(env.router(), get("/internal/v1/health")).await;
    assert_eq!(status, StatusCode::OK);

    // Public supervisor router stays a shell: no internal mail or session routes.
    let public = env.app.public.as_ref().expect("supervisor public router");
    for path in [
        "/internal/v1/meetings/mail/health",
        "/internal/v1/meetings/mail/sources",
        "/internal/v1/meetings/status",
    ] {
        let (status, _, _) = send(public, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }

    // Non-supervisor roles neither mount mail routes nor get a mail service.
    let dir = tempdir().expect("tempdir");
    let stats = stats_config(
        &dir.path().join("stats-state"),
        &dir.path().join("run/stats.sock"),
    );
    let stats_app = build_role_app(stats).expect("build stats");
    assert!(stats_app.state.mail_service().is_none());
    let (status, _, _) = send(
        &stats_app.internal,
        get("/internal/v1/meetings/mail/health"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Supplying a mail service for a non-supervisor role is rejected.
    let stats = stats_config(
        &dir.path().join("stats-state-2"),
        &dir.path().join("run/stats2.sock"),
    );
    let error = match AppState::from_config_with_supervisor_and_mail(
        stats,
        None,
        Some(env.service.clone()),
    ) {
        Ok(_) => panic!("injected mail service for stats must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, WebError::InvalidConfig(_)), "{error:?}");

    let stats = stats_config(
        &dir.path().join("stats-state-3"),
        &dir.path().join("run/stats3.sock"),
    );
    let error =
        match build_role_app_with_supervisor_and_mail(stats, None, Some(env.service.clone())) {
            Ok(_) => panic!("injected mail service for stats app must be rejected"),
            Err(error) => error,
        };
    assert!(matches!(error, WebError::InvalidConfig(_)), "{error:?}");

    // The existing supervisor-only constructor now builds both runtime and
    // mail service from config without starting the worker.
    let dir2 = tempdir().expect("tempdir");
    let config = supervisor_config(
        &dir2.path().join("state"),
        &dir2.path().join("run/internal.sock"),
    );
    let built = AppState::from_config_with_supervisor(config.clone(), None)
        .expect("supervisor state from config");
    assert!(built.mail_service().is_some());
    assert!(!built.mail_service().expect("mail").worker_running());
    let app = build_role_app_with_supervisor(config, None).expect("supervisor app from config");
    assert!(app.state.mail_service().is_some());
    assert!(!app.state.mail_service().expect("mail").worker_running());
    let (status, _, body) = send(&app.internal, get("/internal/v1/meetings/mail/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["worker_running"], false);
}

#[tokio::test]
async fn worker_control_routes_never_start_automatically() {
    let env = TestEnv::new();
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/worker/stop"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["worker_running"], false);

    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/worker/start"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["worker_running"], true);
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/worker/stop"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["worker_running"], false);
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["worker_running"], false);
}

// ---------------------------------------------------------------------------
// Source CRUD, validation and errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn source_crud_validation_duplicates_and_errors() {
    let env = TestEnv::new();
    let mbox_path = env.root.join("shared.mbox");
    fs::write(&mbox_path, b"").expect("empty mbox");

    // Empty health/list states.
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/health")).await;
    assert_eq!(status, StatusCode::OK);
    let health = json_body(&body);
    assert_eq!(health["healthy"], true);
    assert_eq!(health["status"], "healthy");
    assert_eq!(health["worker_running"], false);
    assert_eq!(health["sources_total"], 0);
    assert_eq!(health["storage"]["messages"], 0);

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/sources")).await;
    assert_eq!(status, StatusCode::OK);
    let list = json_body(&body);
    assert_eq!(list["count"], 0);
    assert_eq!(list["sources"], json!([]));
    assert!(list["config_revision"].is_null());
    assert!(list["reloaded_at"].is_null());

    // Invalid names, paths, kinds and malformed/unknown fields.
    for payload in [
        json!({"name": "all", "kind": "mbox", "path": mbox_path, "enabled": true}),
        json!({"name": "bad/name", "kind": "mbox", "path": mbox_path, "enabled": true}),
        json!({"name": "relative", "kind": "mbox", "path": "relative/path.mbox", "enabled": true}),
        json!({"name": "escape", "kind": "mbox", "path": "/../etc/passwd", "enabled": true}),
        json!({"name": "badkind", "kind": "imap", "path": mbox_path, "enabled": true}),
    ] {
        let (status, _, body) = send(
            env.router(),
            post_json("/internal/v1/meetings/mail/sources", &payload.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{payload}");
        assert_error(&body, "validation_failed");
    }
    for raw in [
        "{",
        r#"{"name":"x","kind":"mbox","path":"/tmp/x","enabled":true,"extra":1}"#,
        r#"{"kind":"mbox","path":"/tmp/x"}"#,
        "",
    ] {
        let (status, _, body) = send(
            env.router(),
            post_json("/internal/v1/meetings/mail/sources", raw),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
        assert_error(&body, "invalid_request");
    }

    // Oversized JSON body is rejected before parsing.
    let oversized = vec![b' '; 1024 * 1024 + 1];
    let request = Request::builder()
        .method("POST")
        .uri("/internal/v1/meetings/mail/sources")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(oversized))
        .expect("oversized request");
    let (status, _, body) = send(env.router(), request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_error(&body, "payload_too_large");

    // Add a valid source (enabled defaults to true when omitted).
    let (status, _, _) = send(env.router(), get("/internal/v1/meetings/mail/sources?x=1")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, created) = add_source(
        &env,
        json!({"name": "shared-mbox", "kind": "mbox", "path": mbox_path}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["name"], "shared-mbox");
    assert_eq!(created["kind"], "mbox");
    assert_eq!(created["enabled"], true);
    assert_eq!(created["config_revision"], 1);
    assert!(created["last_scan_at"].is_null());

    // Duplicate name and duplicate path conflict.
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/sources",
            &json!({"name": "shared-mbox", "kind": "eml", "path": "/tmp/other"}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/sources",
            &json!({"name": "other-name", "kind": "eml", "path": mbox_path}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    // List/get.
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/sources")).await;
    assert_eq!(status, StatusCode::OK);
    let list = json_body(&body);
    assert_eq!(list["count"], 1);
    assert_eq!(list["sources"][0]["name"], "shared-mbox");

    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/sources/shared-mbox"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["name"], "shared-mbox");
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/sources/missing"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/sources/all")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(&body, "validation_failed");

    // PATCH validation and edit/enable/disable.
    let (status, _, body) = send(
        env.router(),
        patch_json("/internal/v1/meetings/mail/sources/shared-mbox", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(&body, "validation_failed");
    for raw in [
        r#"{"enabled":false,"extra":true}"#,
        r#"{"name":"renamed"}"#,
        "{",
    ] {
        let (status, _, body) = send(
            env.router(),
            patch_json("/internal/v1/meetings/mail/sources/shared-mbox", raw),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
        assert_error(&body, "invalid_request");
    }
    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/mail/sources/shared-mbox",
            r#"{"path":"relative.mbox"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(&body, "validation_failed");

    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/mail/sources/shared-mbox",
            r#"{"enabled":false}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let disabled = json_body(&body);
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["config_revision"], 2);

    // No-op edit keeps the revision unchanged.
    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/mail/sources/shared-mbox",
            r#"{"enabled":false}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["config_revision"], 2);

    // Re-enable and edit kind with alias spelling.
    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/mail/sources/shared-mbox",
            r#"{"enabled":true,"kind":"eml-tree"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let edited = json_body(&body);
    assert_eq!(edited["enabled"], true);
    assert_eq!(edited["kind"], "eml");
    assert_eq!(edited["config_revision"], 3);
    // Kind change reset the source cursors (none here), central store retained.
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/sources/shared-mbox/files"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 0);

    // Patch missing source -> 404.
    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/mail/sources/missing",
            r#"{"enabled":false}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");

    // Delete removes configuration only and returns the removed row.
    let (status, _, body) = send(
        env.router(),
        delete("/internal/v1/meetings/mail/sources/shared-mbox"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["name"], "shared-mbox");
    let (status, _, body) = send(
        env.router(),
        delete("/internal/v1/meetings/mail/sources/missing"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/sources")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 0);
}

// ---------------------------------------------------------------------------
// Reload, scans,ursors, messages, streaming and central retention
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reload_and_scan_cycle_named_scan_files_and_incremental_append() {
    let env = TestEnv::new();
    let mbox_path = env.root.join("shared.mbox");
    let multi = raw_mail(
        "multi@test.invalid",
        "[SA3#130] [SA2#5] Re: Draft agenda",
        "Multi body.",
    );
    let untagged = raw_mail("untagged@test.invalid", "Lunch plans", "No tag here.");
    let recovered = "From: Bob <bob@test.invalid>\n\
        BadHeaderWithoutColon\n\
        Subject: [SA3#130] Recovered\n\
        Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
        Message-ID: <recovered@test.invalid>\n\
        \n\
        Recovered body.\n"
        .to_owned();
    write_mbox(
        &mbox_path,
        &[multi.clone(), untagged.clone(), recovered.clone()],
    );

    let eml_path = env.root.join("single.eml");
    let single = raw_mail(
        "single@test.invalid",
        "[SA3#131] Single EML",
        "Single body.",
    );
    fs::write(&eml_path, &single).expect("write eml");

    let (status, _, _) = add_source(
        &env,
        json!({"name": "shared-mbox", "kind": "mbox", "path": mbox_path, "enabled": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, _) = add_source(
        &env,
        json!({"name": "single-eml", "kind": "eml", "path": eml_path, "enabled": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Reload only: first reports changed, repeat reports unchanged.
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/reload"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_reload = json_body(&body);
    assert_eq!(first_reload["changed"], true);
    assert!(first_reload["previous_revision"].is_null());
    assert_eq!(first_reload["source_count"], 2);
    assert_eq!(first_reload["enabled_count"], 2);
    let revision = first_reload["current_revision"]
        .as_str()
        .expect("revision")
        .to_owned();
    let reloaded_at = first_reload["reloaded_at"]
        .as_str()
        .expect("reloaded_at")
        .to_owned();

    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/reload"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second_reload = json_body(&body);
    assert_eq!(second_reload["changed"], false);
    assert_eq!(second_reload["previous_revision"], revision);
    assert_eq!(second_reload["current_revision"], revision);
    assert_eq!(second_reload["reloaded_at"], reloaded_at);

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/sources")).await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert_eq!(listed["count"], 2);
    assert_eq!(listed["config_revision"], revision);
    assert_eq!(listed["reloaded_at"], reloaded_at);

    // Scan all (empty body): no worker start.
    let (status, _, body) = send(env.router(), post_empty("/internal/v1/meetings/mail/scan")).await;
    assert_eq!(status, StatusCode::OK);
    let scan = json_body(&body);
    assert_eq!(scan["mode"], "all");
    assert!(scan["source"].is_null());
    assert_eq!(scan["cycle"]["success"], true);
    assert_eq!(scan["cycle"]["ingest"]["sources_processed"], 2);
    assert_eq!(scan["cycle"]["ingest"]["new_messages"], 4);
    assert_eq!(scan["cycle"]["ingest"]["examined"], 4);
    assert_eq!(scan["cycle"]["ingest"]["tags_indexed"], 4);

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/health")).await;
    assert_eq!(status, StatusCode::OK);
    let health = json_body(&body);
    assert_eq!(health["worker_running"], false);
    assert_eq!(health["healthy"], true);
    assert_eq!(health["sources_total"], 2);
    assert_eq!(health["storage"]["messages"], 4);
    assert_eq!(health["storage"]["tags"], 4);
    assert_eq!(health["storage"]["raw_blobs"], 4);
    assert_eq!(health["storage"]["body_blobs"], 4);
    assert_eq!(health["last_cycle_success"], true);

    // Repeat cycle scans cursors incrementally with no new messages.
    let (status, _, body) = send(
        env.router(),
        post_json("/internal/v1/meetings/mail/scan", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let repeat = json_body(&body);
    assert_eq!(repeat["cycle"]["ingest"]["new_messages"], 0);
    let repeat_results = repeat["cycle"]["ingest"]["results"]
        .as_array()
        .expect("result list");
    assert_eq!(repeat_results.len(), 2);
    for result in repeat_results {
        assert_eq!(result["unchanged_files"], 1, "{result}");
    }

    // Append to mbox, named scan via query.
    let appended = raw_mail(
        "appended@test.invalid",
        "[SA3#132] Appended",
        "Appended body.",
    );
    append_mbox(&mbox_path, &appended);
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/scan?source=shared-mbox"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let named = json_body(&body);
    assert_eq!(named["mode"], "source");
    assert!(named["cycle"].is_null());
    assert_eq!(named["source"]["source_name"], "shared-mbox");
    assert_eq!(named["source"]["new_messages"], 1);
    assert_eq!(named["source"]["success"], true);

    // Named scan via JSON body: unchanged, still succeeds.
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/scan",
            r#"{"source":"single-eml"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let named_json = json_body(&body);
    assert_eq!(named_json["mode"], "source");
    assert_eq!(named_json["source"]["source_name"], "single-eml");
    assert_eq!(named_json["source"]["new_messages"], 0);

    // Scan errors.
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/scan?source=missing"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/scan?unknown=1"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "invalid_query");
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/scan",
            r#"{"source":"single-eml","x":1}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "invalid_request");
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/scan?source=shared-mbox",
            r#"{"source":"single-eml"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "invalid_request");
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/scan?source=bad%2Fname"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "invalid_query");

    // Source file cursor listing: ordered, bounded, validated.
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/sources/shared-mbox/files"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let files = json_body(&body);
    assert_eq!(files["source"], "shared-mbox");
    assert_eq!(files["count"], 1);
    assert_eq!(files["total"], 1);
    assert_eq!(files["truncated"], false);
    assert_eq!(files["files"][0]["source_name"], "shared-mbox");
    assert!(files["files"][0]["last_complete_offset"].as_u64().unwrap() > 0);
    assert_eq!(files["files"][0]["status"], "ok");

    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/sources/shared-mbox/files?limit=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["truncated"], false);
    for path in [
        "/internal/v1/meetings/mail/sources/shared-mbox/files?limit=0",
        "/internal/v1/meetings/mail/sources/shared-mbox/files?limit=501",
        "/internal/v1/meetings/mail/sources/shared-mbox/files?limit=abc",
        "/internal/v1/meetings/mail/sources/shared-mbox/files?x=1",
    ] {
        let (status, _, body) = send(env.router(), get(path)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_error(&body, "invalid_query");
    }
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/sources/missing/files"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");

    // Message listing includes all messages (tagged, untagged, foreign,
    // recovered) with tags and bounded pagination.
    let messages = list_all_messages(&env).await;
    assert_eq!(messages.len(), 5);
    let multi_item = message_item(&messages, "multi@test.invalid");
    assert_eq!(
        multi_item["message"]["subject"],
        "[SA3#130] [SA2#5] Re: Draft agenda"
    );
    assert_eq!(multi_item["message"]["parse_status"], "ok");
    let multi_tags = multi_item["tags"].as_array().expect("tags");
    assert_eq!(multi_tags.len(), 2);
    assert_eq!(multi_tags[0]["tag_raw"], "SA3#130");
    assert_eq!(multi_tags[0]["is_first"], true);
    assert_eq!(multi_tags[1]["tag_norm"], "SA2#5");
    assert_eq!(multi_tags[1]["is_first"], false);
    let untagged_item = message_item(&messages, "untagged@test.invalid");
    assert_eq!(untagged_item["tags"], json!([]));
    let recovered_item = message_item(&messages, "recovered@test.invalid");
    assert_eq!(recovered_item["message"]["parse_status"], "recovered");

    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/messages?tag=SA3%23130"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let filtered = json_body(&body);
    assert_eq!(filtered["count"], 2);
    assert_eq!(filtered["has_more"], false);
    for item in filtered["messages"].as_array().unwrap() {
        assert!(item["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tag| tag["tag_norm"] == "SA3#130"));
    }

    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/messages?parse_status=recovered"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 1);
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/messages?message_id=appended%40test.invalid"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 1);
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/messages?source=single-eml"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let single_filtered = json_body(&body);
    assert_eq!(single_filtered["count"], 1);
    assert_eq!(
        single_filtered["messages"][0]["message"]["message_id"],
        "single@test.invalid"
    );

    // Pagination with after_seq and limit.
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/messages?limit=2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page1 = json_body(&body);
    assert_eq!(page1["count"], 2);
    assert_eq!(page1["limit"], 2);
    assert_eq!(page1["has_more"], true);
    let next_after = page1["next_after_seq"].as_i64().expect("next seq");
    let (status, _, body) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages?limit=2&after_seq={next_after}"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page2 = json_body(&body);
    assert_eq!(page2["count"], 2);
    assert_eq!(page2["has_more"], true);
    assert!(page2["messages"][0]["message"]["seq"].as_i64().unwrap() > next_after);
    let (status, _, body) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages?limit=2&after_seq={}",
            page2["next_after_seq"].as_i64().unwrap()
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 1);

    // Invalid message queries.
    for path in [
        "/internal/v1/meetings/mail/messages?limit=0",
        "/internal/v1/meetings/mail/messages?limit=501",
        "/internal/v1/meetings/mail/messages?limit=abc",
        "/internal/v1/meetings/mail/messages?after_seq=-1",
        "/internal/v1/meetings/mail/messages?after_seq=abc",
        "/internal/v1/meetings/mail/messages?source=bad%2Fname",
        "/internal/v1/meetings/mail/messages?tag=",
        "/internal/v1/meetings/mail/messages?unknown=1",
        "/internal/v1/meetings/mail/messages?parse_status=",
    ] {
        let (status, _, body) = send(env.router(), get(path)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_error(&body, "invalid_query");
    }

    // Message detail with tags and occurrences; invalid/missing seq is 404.
    let multi_seq = multi_item["message"]["seq"].as_i64().expect("multi seq");
    let (status, _, body) = send(
        env.router(),
        get(&format!("/internal/v1/meetings/mail/messages/{multi_seq}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail = json_body(&body);
    assert_eq!(detail["message"]["message_id"], "multi@test.invalid");
    assert_eq!(detail["tags"].as_array().unwrap().len(), 2);
    assert_eq!(detail["occurrences"].as_array().unwrap().len(), 1);
    assert_eq!(detail["occurrences"][0]["source_name"], "shared-mbox");

    for path in [
        "/internal/v1/meetings/mail/messages/999999",
        "/internal/v1/meetings/mail/messages/0",
        "/internal/v1/meetings/mail/messages/not-a-number",
    ] {
        let (status, _, body) = send(env.router(), get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_error(&body, "not_found");
    }

    // Raw MIME streaming: exact bytes, explicit headers.
    let (status, headers, raw_body) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{multi_seq}/raw"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "message/rfc822");
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap(),
        format!("inline; filename=\"message-{multi_seq}.eml\"")
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        multi.len()
    );
    assert_eq!(raw_body, multi.as_bytes());

    // Body streaming: utf-8 text and explicit length.
    let (status, headers, body_bytes) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{multi_seq}/body"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        body_bytes.len()
    );
    let body_text = String::from_utf8(body_bytes).expect("utf8 body");
    assert!(body_text.contains("Multi body."), "{body_text:?}");

    for path in [
        format!("/internal/v1/meetings/mail/messages/{multi_seq}/raw?x=1"),
        "/internal/v1/meetings/mail/messages/999999/raw".to_owned(),
        "/internal/v1/meetings/mail/messages/bad/raw".to_owned(),
        "/internal/v1/meetings/mail/messages/999999/body".to_owned(),
        "/internal/v1/meetings/mail/messages/bad/body".to_owned(),
    ] {
        let (status, _, body) = send(env.router(), get(&path)).await;
        let expected = if path.contains("?x=1") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(status, expected, "{path}");
        if expected == StatusCode::BAD_REQUEST {
            assert_error(&body, "invalid_query");
        } else {
            assert_error(&body, "not_found");
        }
    }

    // A message without a decoded body reference streams raw but 404s body.
    let no_body_raw = b"Subject: No body\nMessage-ID: <nobody@test.invalid>\n\n".to_vec();
    let no_body_sha = sha256_hex(&no_body_raw);
    let stored = env
        .service
        .store()
        .insert_message(NewCentralMessage {
            raw_bytes: no_body_raw.clone(),
            raw_sha256: no_body_sha.clone(),
            body_text: None,
            body_sha256: None,
            message_id: Some("nobody@test.invalid".to_owned()),
            subject: Some("No body".to_owned()),
            normalized_subject: Some("no body".to_owned()),
            from_addr: None,
            to_addrs: None,
            cc_addrs: None,
            date_utc: None,
            references: Vec::new(),
            in_reply_to: None,
            parse_status: "ok".to_owned(),
            tags: vec![NewMailTag::new("SA3#130", "SA3#130", 0, true)],
            source_name: "manual".to_owned(),
            file_key: "manual.eml".to_owned(),
            message_key: Some("manual@1".to_owned()),
            discovered_at: env.clock.rfc3339(),
            ingested_at: env.clock.rfc3339(),
        })
        .expect("insert body-less message");
    let (status, _, raw_bytes) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{}/raw",
            stored.seq
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(raw_bytes, no_body_raw);
    let (status, _, body) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{}/body",
            stored.seq
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");

    // Deleting the source retains all central messages, tags, blobs and
    // occurrences (central retention).
    let (status, _, _) = send(
        env.router(),
        delete("/internal/v1/meetings/mail/sources/shared-mbox"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let after_delete = list_all_messages(&env).await;
    assert_eq!(after_delete.len(), 6);
    let (status, _, body) = send(
        env.router(),
        get(&format!("/internal/v1/meetings/mail/messages/{multi_seq}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body)["occurrences"][0]["source_name"],
        "shared-mbox"
    );
    let (status, _, raw_bytes) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{multi_seq}/raw"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(raw_bytes, multi.as_bytes());
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/messages?source=shared-mbox"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body)["count"].as_u64().unwrap() >= 4);
}

// ---------------------------------------------------------------------------
// Storage verification, blob hardening and explicit prune
// ---------------------------------------------------------------------------

#[tokio::test]
async fn verify_storage_and_blob_streaming_reject_missing_corrupt_and_symlink() {
    let env = TestEnv::new();
    let eml_path = env.root.join("single.eml");
    let raw = raw_mail("v1@test.invalid", "[SA3#130] Verify", "Verify body.");
    fs::write(&eml_path, &raw).expect("write eml");
    let (status, _, _) = add_source(
        &env,
        json!({"name": "verify-eml", "kind": "eml", "path": eml_path}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, body) = send(env.router(), post_empty("/internal/v1/meetings/mail/scan")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["cycle"]["ingest"]["new_messages"], 1);

    let messages = list_all_messages(&env).await;
    let item = message_item(&messages, "v1@test.invalid");
    let seq = item["message"]["seq"].as_i64().unwrap();
    let raw_sha = item["message"]["raw_sha256"].as_str().unwrap().to_owned();
    let body_sha = item["message"]["body_sha256"].as_str().unwrap().to_owned();
    let raw_path = env
        .service
        .store()
        .blobs()
        .path_for(&raw_sha)
        .expect("raw path");
    let body_path = env
        .service
        .store()
        .blobs()
        .path_for(&body_sha)
        .expect("body path");

    // Healthy verify reports counts and caches summary in health.
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/verify-storage"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let report = json_body(&body);
    assert_eq!(report["healthy"], true);
    assert_eq!(report["storage"]["messages"], 1);
    assert_eq!(report["verification"]["referenced_raw"], 1);
    assert_eq!(report["verification"]["referenced_body"], 1);
    assert_eq!(report["verification"]["missing"], json!([]));
    assert_eq!(report["verification"]["corrupt"], json!([]));
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body)["last_verification"].is_object());

    // Symlinked blob entry is refused (500) rather than served.
    let outside = env.root.join("outside-secret.txt");
    fs::write(&outside, b"do not serve").expect("outside file");
    let backup = env.root.join("raw-backup");
    fs::rename(&raw_path, &backup).expect("move raw blob");
    std::os::unix::fs::symlink(&outside, &raw_path).expect("symlink blob");
    let (status, _, body) = send(
        env.router(),
        get(&format!("/internal/v1/meetings/mail/messages/{seq}/raw")),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_error(&body, "internal_error");
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("do not serve"));
    fs::remove_file(&raw_path).expect("remove symlink");
    fs::rename(&backup, &raw_path).expect("restore raw blob");

    // Corrupt blob is reported by verify-storage and still rejected by
    // verify; streaming serves raw bytes only after metadata checks.
    fs::write(&raw_path, b"corrupt").expect("corrupt raw blob");
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/verify-storage"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let corrupt_report = json_body(&body);
    assert_eq!(corrupt_report["healthy"], false);
    assert_eq!(corrupt_report["verification"]["corrupt"], json!([raw_sha]));
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["healthy"], false);

    // Missing body blob yields 404 on body stream, and verify reports it.
    fs::remove_file(&body_path).expect("remove body blob");
    let (status, _, body) = send(
        env.router(),
        get(&format!("/internal/v1/meetings/mail/messages/{seq}/body")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/verify-storage"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let missing_report = json_body(&body);
    assert_eq!(missing_report["verification"]["missing"], json!([body_sha]));
}

#[tokio::test]
async fn explicit_prune_requires_confirmation_valid_cutoff_and_prunes_by_ingested_at() {
    let env = TestEnv::new();
    env.clock.set("2026-10-12T08:00:00Z");
    let eml_path = env.root.join("single.eml");
    let first_raw = raw_mail("first@test.invalid", "[SA3#130] First", "First body.");
    fs::write(&eml_path, &first_raw).expect("write eml");
    let (status, _, _) = add_source(
        &env,
        json!({"name": "prune-eml", "kind": "eml", "path": eml_path}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, body) = send(env.router(), post_empty("/internal/v1/meetings/mail/scan")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["cycle"]["ingest"]["new_messages"], 1);

    // Replace the file content with a new message at a later clock time.
    env.clock.set("2026-10-12T08:30:00Z");
    let second_raw = raw_mail("second@test.invalid", "[SA3#131] Second", "Second body.");
    fs::write(&eml_path, &second_raw).expect("write replacement eml");
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/scan",
            r#"{"source":"prune-eml"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["source"]["new_messages"], 1);

    let before = list_all_messages(&env).await;
    assert_eq!(before.len(), 2);
    let first_seq = message_item(&before, "first@test.invalid")["message"]["seq"]
        .as_i64()
        .unwrap();
    let second_seq = message_item(&before, "second@test.invalid")["message"]["seq"]
        .as_i64()
        .unwrap();
    assert_eq!(
        message_item(&before, "first@test.invalid")["message"]["ingested_at"],
        "2026-10-12T08:00:00.000000Z"
    );
    assert_eq!(
        message_item(&before, "second@test.invalid")["message"]["ingested_at"],
        "2026-10-12T08:30:00.000000Z"
    );
    let second_raw_sha = message_item(&before, "second@test.invalid")["message"]["raw_sha256"]
        .as_str()
        .unwrap()
        .to_owned();

    // Create an unreferenced orphan blob for orphan-prune coverage.
    let orphan = env
        .service
        .store()
        .blobs()
        .store_body_text("orphan blob payload")
        .expect("store orphan blob");
    let orphan_path = env
        .service
        .store()
        .blobs()
        .path_for(&orphan.hash)
        .expect("orphan path");
    assert!(orphan_path.is_file());

    // Prune errors: missing/false confirm, malformed/unknown body, cutoff.
    for (body_text, expected_status, expected_code) in [
        (
            r#"{"cutoff":"2026-10-12T08:15:00Z","dry_run":true}"#,
            StatusCode::CONFLICT,
            "confirmation_required",
        ),
        (
            r#"{"cutoff":"2026-10-12T08:15:00Z","dry_run":true,"confirm":false}"#,
            StatusCode::CONFLICT,
            "confirmation_required",
        ),
        (r#"{}"#, StatusCode::CONFLICT, "confirmation_required"),
    ] {
        let (status, _, body) = send(
            env.router(),
            post_json("/internal/v1/meetings/mail/prune", body_text),
        )
        .await;
        assert_eq!(status, expected_status, "{body_text}");
        assert_error(&body, expected_code);
    }
    for raw_body in [
        "{",
        r#"{"cutoff":"2026-10-12T08:15:00Z","confirm":true,"extra":1}"#,
        "",
    ] {
        let (status, _, body) = send(
            env.router(),
            post_json("/internal/v1/meetings/mail/prune", raw_body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw_body}");
        assert_error(&body, "invalid_request");
    }
    for cutoff in ["not-a-date", ""] {
        let (status, _, body) = send(
            env.router(),
            post_json(
                "/internal/v1/meetings/mail/prune",
                &json!({"cutoff": cutoff, "dry_run": true, "confirm": true}).to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{cutoff:?}");
        assert_error(&body, "validation_failed");
    }
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/prune",
            r#"{"dry_run":true,"confirm":true}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(&body, "validation_failed");

    // Dry-run prune deletes nothing, confirms exact counts.
    let cutoff = "2026-10-12T08:15:00Z";
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/prune",
            &json!({"cutoff": cutoff, "dry_run": true, "confirm": true}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let dry = json_body(&body);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["messages_deleted"], 1);
    assert_eq!(dry["tags_deleted"], 1);
    assert_eq!(dry["occurrences_deleted"], 1);
    assert_eq!(dry["blobs_deleted"], 3);
    assert!(dry["bytes_freed"].as_u64().unwrap() > 0);
    assert_eq!(dry["remaining_storage"]["messages"], 1);
    assert_eq!(list_all_messages(&env).await.len(), 2);

    // Orphan prune requires confirmation too; dry-run then actual.
    for raw_body in [r#"{"dry_run":true}"#, r#"{"dry_run":true,"confirm":false}"#] {
        let (status, _, body) = send(
            env.router(),
            post_json("/internal/v1/meetings/mail/prune/orphans", raw_body),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_error(&body, "confirmation_required");
    }
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/prune/orphans",
            r#"{"dry_run":true,"confirm":true,"extra":1}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "invalid_request");
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/prune/orphans",
            r#"{"dry_run":true,"confirm":true}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let orphan_dry = json_body(&body);
    assert_eq!(orphan_dry["dry_run"], true);
    assert_eq!(orphan_dry["blobs_deleted"], 1);
    assert!(orphan_dry["bytes_freed"].as_u64().unwrap() > 0);
    assert!(orphan_path.is_file());
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/prune/orphans",
            r#"{"dry_run":false,"confirm":true}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["blobs_deleted"], 1);
    assert!(!orphan_path.exists());

    // Actual message prune deletes only messages older than cutoff, cleans
    // unreferenced blobs, retains newer mail, source config and cursors.
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/mail/prune",
            &json!({"cutoff": cutoff, "dry_run": false, "confirm": true}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let report = json_body(&body);
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["messages_deleted"], 1);
    assert_eq!(report["blobs_deleted"], 2);
    assert_eq!(report["remaining_storage"]["messages"], 1);
    assert_eq!(report["remaining_storage"]["sources"], 1);
    assert!(
        report["remaining_storage"]["source_files"]
            .as_u64()
            .unwrap()
            >= 1
    );

    let after = list_all_messages(&env).await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["message"]["message_id"], "second@test.invalid");
    assert_eq!(after[0]["message"]["seq"], second_seq);

    // Pruned message raw/body are 404; retained newer message still streams.
    let (status, _, body) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{first_seq}/raw"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let (status, _, body) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{first_seq}/body"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let (status, _, body) = send(
        env.router(),
        get(&format!(
            "/internal/v1/meetings/mail/messages/{second_seq}/raw"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, second_raw.as_bytes());

    // Source config and cursor rows survive pruning.
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/mail/sources")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 1);
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/mail/sources/prune-eml/files"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 1);

    // Storage remains healthy after pruning; the retained raw blob is intact.
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/mail/verify-storage"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let verified = json_body(&body);
    assert_eq!(verified["healthy"], true);
    assert_eq!(verified["storage"]["messages"], 1);
    assert_eq!(verified["verification"]["missing"], json!([]));
    assert_eq!(verified["verification"]["corrupt"], json!([]));
    assert_eq!(verified["verification"]["unreferenced"], json!([]));
    let retained_hash = env
        .service
        .store()
        .blobs()
        .path_for(&second_raw_sha)
        .expect("retained raw path");
    assert!(retained_hash.is_file());
}
