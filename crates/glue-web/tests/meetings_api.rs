//! Offline integration tests for the supervisor internal session-admin HTTP
//! API and AppState/router wiring (S7-09).
//!
//! Everything runs offline and deterministically: temporary supervisor state
//! directories, a fake clock/sleeper, fake process table, fake spawner/probe
//! and a fake session admin client replace real processes, sockets and network
//! I/O.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, TimeDelta, Utc};
use glue_core::config::{Config, MeetingsPaths, DEFAULT_MAX_SESSIONS};
use glue_core::lock::ResourceLock;
use glue_meetings::supervisor::credentials::{verify_session_password, Pbkdf2Params};
use glue_meetings::supervisor::lifecycle::{
    HealthProbe, HealthStatus, LifecycleClock, LifecycleConfig, LifecycleManager, ManagedProcess,
    MeetingJsonConfigProvider, ProbeError, ProcessError, ProcessExit, ProcessIdentity,
    ProcessSignal, ProcessTable, SessionSpawner, Sleeper, SpawnError, SpawnRequest,
};
use glue_meetings::supervisor::models::{
    DesiredState, SessionRecord, SessionState, MAX_LOG_TAIL_BYTES,
};
use glue_meetings::supervisor::registry::SupervisorRegistry;
use glue_meetings::supervisor::runtime::{
    admin_session_lock_resource, RuntimeParts, SessionAdminClient, SessionAdminError,
    SupervisorRuntime,
};
use glue_meetings::supervisor::trash::TrashStore;
use glue_web::{build_role_app, build_role_app_with_supervisor, AppState, RoleApp, WebError};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};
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
// Fakes (offline seams mirroring S7-08 tests)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeClock {
    now: Arc<Mutex<DateTime<Utc>>>,
}

impl FakeClock {
    fn new(start: DateTime<Utc>) -> Self {
        Self {
            now: Arc::new(Mutex::new(start)),
        }
    }

    fn get(&self) -> DateTime<Utc> {
        *lock(&self.now)
    }
}

impl LifecycleClock for FakeClock {
    fn now(&self) -> DateTime<Utc> {
        self.get()
    }
}

#[derive(Clone)]
struct FakeSleeper {
    clock: FakeClock,
}

impl Sleeper for FakeSleeper {
    fn sleep(&self, duration: Duration) {
        let delta = TimeDelta::from_std(duration).expect("duration in range");
        *lock(&self.clock.now) += delta;
    }
}

#[derive(Debug, Clone)]
struct FakeProc {
    start_id: Option<String>,
    alive: bool,
    exit: Option<ProcessExit>,
}

#[derive(Default)]
struct FakeProcessTableInner {
    next_pid: i64,
    procs: HashMap<i64, FakeProc>,
    signals: Vec<(i64, ProcessSignal)>,
}

#[derive(Clone)]
struct FakeProcessTable {
    inner: Arc<Mutex<FakeProcessTableInner>>,
}

impl FakeProcessTable {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeProcessTableInner {
                next_pid: 4_000,
                ..Default::default()
            })),
        }
    }

    fn allocate(&self) -> (i64, String) {
        let mut inner = lock(&self.inner);
        let pid = inner.next_pid;
        inner.next_pid += 1;
        let start_id = format!("boot-test:{pid}");
        inner.procs.insert(
            pid,
            FakeProc {
                start_id: Some(start_id.clone()),
                alive: true,
                exit: None,
            },
        );
        (pid, start_id)
    }

    fn is_alive(&self, pid: i64) -> bool {
        lock(&self.inner)
            .procs
            .get(&pid)
            .is_some_and(|proc| proc.alive)
    }
}

impl ProcessTable for FakeProcessTable {
    fn identity(&self, pid: i64) -> Option<ProcessIdentity> {
        let inner = lock(&self.inner);
        let proc = inner.procs.get(&pid)?;
        if !proc.alive {
            return None;
        }
        Some(ProcessIdentity::new(pid, proc.start_id.clone()))
    }

    fn signal(&self, pid: i64, signal: ProcessSignal) -> Result<(), ProcessError> {
        let mut inner = lock(&self.inner);
        if !inner.procs.contains_key(&pid) {
            return Err(ProcessError::NotFound { pid });
        }
        inner.signals.push((pid, signal));
        let proc = inner.procs.get_mut(&pid).expect("inserted process");
        proc.alive = false;
        proc.exit = Some(match signal {
            ProcessSignal::Term => ProcessExit {
                code: None,
                signal: Some(15),
            },
            ProcessSignal::Kill => ProcessExit {
                code: None,
                signal: Some(9),
            },
        });
        Ok(())
    }
}

struct FakeManagedProcess {
    table: FakeProcessTable,
    pid: i64,
    start_id: Option<String>,
    log_path: Option<PathBuf>,
}

impl ManagedProcess for FakeManagedProcess {
    fn pid(&self) -> i64 {
        self.pid
    }

    fn process_start_id(&self) -> Option<String> {
        self.start_id.clone()
    }

    fn try_wait(&self) -> Result<Option<ProcessExit>, ProcessError> {
        let inner = lock(&self.table.inner);
        match inner.procs.get(&self.pid) {
            Some(proc) if !proc.alive => Ok(proc.exit),
            _ => Ok(None),
        }
    }

    fn log_path(&self) -> Option<PathBuf> {
        self.log_path.clone()
    }
}

#[derive(Default)]
struct FakeSpawnerState {
    fail_message: Option<String>,
    log_contents: HashMap<String, String>,
    requests: Vec<SpawnRequest>,
}

#[derive(Clone)]
struct FakeSpawner {
    table: FakeProcessTable,
    state: Arc<Mutex<FakeSpawnerState>>,
}

impl FakeSpawner {
    fn new(table: FakeProcessTable) -> Self {
        Self {
            table,
            state: Arc::new(Mutex::new(FakeSpawnerState::default())),
        }
    }

    fn set_fail(&self, message: Option<&str>) {
        lock(&self.state).fail_message = message.map(str::to_owned);
    }

    fn set_log_content(&self, id: &str, content: impl Into<String>) {
        lock(&self.state)
            .log_contents
            .insert(id.to_owned(), content.into());
    }

    fn spawn_count_for(&self, id: &str) -> usize {
        lock(&self.state)
            .requests
            .iter()
            .filter(|request| request.session_id == id)
            .count()
    }
}

impl SessionSpawner for FakeSpawner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn ManagedProcess>, SpawnError> {
        let mut state = lock(&self.state);
        state.requests.push(request.clone());
        if let Some(message) = &state.fail_message {
            return Err(SpawnError::new(message.clone()));
        }
        let log_content = state
            .log_contents
            .get(&request.session_id)
            .cloned()
            .unwrap_or_default();
        if let Some(parent) = request.log_path.parent() {
            fs::create_dir_all(parent).expect("create log directory");
        }
        fs::write(&request.log_path, log_content).expect("write fake log");
        let (pid, start_id) = self.table.allocate();
        Ok(Box::new(FakeManagedProcess {
            table: self.table.clone(),
            pid,
            start_id: Some(start_id),
            log_path: Some(request.log_path.clone()),
        }))
    }
}

#[derive(Clone, Default)]
struct AlwaysHealthyProbe;

impl HealthProbe for AlwaysHealthyProbe {
    fn probe(&self, session: &SessionRecord) -> Result<HealthStatus, ProbeError> {
        Ok(HealthStatus::healthy(session.id.clone()))
    }
}

struct FakeAdminClient {
    calls: Mutex<Vec<(String, String)>>,
    sync_result: Mutex<Result<Value, SessionAdminError>>,
    finalize_result: Mutex<Result<Value, SessionAdminError>>,
    fetch_result: Mutex<Result<Value, SessionAdminError>>,
    export_result: Mutex<Result<Value, SessionAdminError>>,
}

impl FakeAdminClient {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            sync_result: Mutex::new(Ok(json!({ "synced": true }))),
            finalize_result: Mutex::new(Ok(json!({ "finalized": true }))),
            fetch_result: Mutex::new(Ok(json!({ "fetched": true }))),
            export_result: Mutex::new(Ok(json!({ "exported": true }))),
        }
    }

    fn set_result(&self, operation: &str, result: Result<Value, SessionAdminError>) {
        let target = match operation {
            "sync" => &self.sync_result,
            "finalize" => &self.finalize_result,
            "fetch" => &self.fetch_result,
            "export" => &self.export_result,
            other => panic!("unknown fake admin operation {other}"),
        };
        *lock(target) = result;
    }

    fn calls(&self) -> Vec<(String, String)> {
        lock(&self.calls).clone()
    }
}

impl SessionAdminClient for FakeAdminClient {
    fn sync(&self, session_id: &str, session: &SessionRecord) -> Result<Value, SessionAdminError> {
        debug_assert_eq!(session.id, session_id);
        lock(&self.calls).push(("sync".to_owned(), session_id.to_owned()));
        lock(&self.sync_result).clone()
    }

    fn finalize(
        &self,
        session_id: &str,
        session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        debug_assert_eq!(session.id, session_id);
        lock(&self.calls).push(("finalize".to_owned(), session_id.to_owned()));
        lock(&self.finalize_result).clone()
    }

    fn fetch(&self, session_id: &str, session: &SessionRecord) -> Result<Value, SessionAdminError> {
        debug_assert_eq!(session.id, session_id);
        lock(&self.calls).push(("fetch".to_owned(), session_id.to_owned()));
        lock(&self.fetch_result).clone()
    }

    fn export(
        &self,
        session_id: &str,
        session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        debug_assert_eq!(session.id, session_id);
        lock(&self.calls).push(("export".to_owned(), session_id.to_owned()));
        lock(&self.export_result).clone()
    }
}

// ---------------------------------------------------------------------------
// Harness and HTTP helpers
// ---------------------------------------------------------------------------

fn supervisor_config(state_dir: &Path, socket: &Path) -> Config {
    fs::create_dir_all(state_dir).expect("state dir");
    let toml = format!(
        "role = \"meetings-supervisor\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\npublic_listener = \"{}\"\n",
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

fn make_lifecycle(
    paths: &MeetingsPaths,
    registry: &SupervisorRegistry,
    clock: &FakeClock,
    table: &FakeProcessTable,
    spawner: &FakeSpawner,
) -> LifecycleManager {
    let mut lifecycle_config = LifecycleConfig::from_meetings(None, paths);
    lifecycle_config.max_restart_attempts = 3;
    lifecycle_config.backoff_base_secs = 2;
    lifecycle_config.backoff_max_secs = 60;
    LifecycleManager::new(
        registry.clone(),
        lifecycle_config,
        Arc::new(spawner.clone()),
        Arc::new(AlwaysHealthyProbe),
    )
    .with_process_table(Arc::new(table.clone()))
    .with_clock(Arc::new(clock.clone()))
    .with_sleeper(Arc::new(FakeSleeper {
        clock: clock.clone(),
    }))
    .with_config_provider(Arc::new(MeetingJsonConfigProvider))
}

struct TestEnv {
    _dir: TempDir,
    paths: MeetingsPaths,
    table: FakeProcessTable,
    spawner: FakeSpawner,
    admin: Arc<FakeAdminClient>,
    app: RoleApp,
    runtime: Arc<SupervisorRuntime>,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let state_dir = root.join("state");
        let config = supervisor_config(&state_dir, &root.join("run/internal.sock"));
        let paths = MeetingsPaths::from_config(&config);
        let clock = FakeClock::new(ts(BASE_TIME));
        let table = FakeProcessTable::new();
        let spawner = FakeSpawner::new(table.clone());
        let registry = SupervisorRegistry::open(&paths.registry_path).expect("open registry");
        let trash = TrashStore::from_paths(&paths).expect("trash store");
        let lifecycle = make_lifecycle(&paths, &registry, &clock, &table, &spawner);
        let admin = Arc::new(FakeAdminClient::new());
        let parts = RuntimeParts::new(paths.clone(), registry, trash, lifecycle)
            .with_pbkdf2(Pbkdf2Params::new(1).expect("iterations"))
            .with_max_sessions(DEFAULT_MAX_SESSIONS)
            .with_public_base_url(Some("https://mirko.example.test".to_owned()))
            .with_admin_client(admin.clone());
        let runtime = SupervisorRuntime::with_parts(parts).expect("runtime");
        let app =
            build_role_app_with_supervisor(config, Some(runtime)).expect("build supervisor app");
        let runtime = app
            .state
            .supervisor_runtime()
            .expect("supervisor runtime wired")
            .clone();
        Self {
            _dir: dir,
            paths,
            table,
            spawner,
            admin,
            app,
            runtime,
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

async fn create_session(env: &TestEnv, payload: Value) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, body) = send(
        env.router(),
        post_json("/internal/v1/meetings/sessions", &payload.to_string()),
    )
    .await;
    (status, headers, json_body(&body))
}

// ---------------------------------------------------------------------------
// State, router mounting and status
// ---------------------------------------------------------------------------

#[tokio::test]
async fn status_wiring_mounts_routes_only_for_supervisor_role() {
    let env = TestEnv::new();

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/status")).await;
    assert_eq!(status, StatusCode::OK);
    let summary = json_body(&body);
    assert_eq!(summary["counts"]["total"], 0);
    assert_eq!(summary["counts"]["active"], 0);
    assert_eq!(summary["healthy"], true);
    assert!(summary["max_sessions"].as_u64().unwrap() >= 1);
    assert_eq!(
        summary["available_slots"].as_u64().unwrap(),
        summary["max_sessions"].as_u64().unwrap()
    );

    let (status, _, _) = send(env.router(), get("/internal/v1/health")).await;
    assert_eq!(status, StatusCode::OK);

    // Public supervisor router stays a shell and never mounts internal routes.
    let public = env.app.public.as_ref().expect("supervisor public router");
    let (status, _, _) = send(public, get("/internal/v1/meetings/status")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(public, get("/internal/v1/meetings/sessions")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Non-supervisor roles do not mount the supervisor routes internally.
    let dir = tempdir().expect("stats tempdir");
    let stats_role_config = stats_config(
        &dir.path().join("state"),
        &dir.path().join("run/internal.sock"),
    );
    let stats_app = build_role_app(stats_role_config).expect("build stats app");
    let (status, _, _) = send(&stats_app.internal, get("/internal/v1/meetings/status")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(&stats_app.internal, get("/internal/v1/meetings/sessions")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A supplied supervisor runtime is rejected for non-supervisor roles.
    let injected = SupervisorRuntime::from_config(&env.app.state.config().clone())
        .unwrap_or_else(|_| panic!("config is valid"));
    let non_supervisor_config = stats_config(
        &dir.path().join("other-state"),
        &dir.path().join("run/other.sock"),
    );
    let error = match AppState::from_config_with_supervisor(non_supervisor_config, Some(injected)) {
        Ok(_) => panic!("injected supervisor for stats role must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, WebError::InvalidConfig(_)), "{error:?}");

    // Constructing a supervisor AppState from config opens no processes.
    let dir2 = tempdir().expect("supervisor tempdir");
    let config = supervisor_config(
        &dir2.path().join("state"),
        &dir2.path().join("run/internal.sock"),
    );
    let built = AppState::from_config_with_supervisor(config, None)
        .expect("supervisor state from config without injected runtime");
    assert!(built.supervisor_runtime().is_some());
    assert!(!built.has_operator_credential(), "supervisor needs no auth");
}

// ---------------------------------------------------------------------------
// Create, get, list, status, logs and validation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_session_returns_otp_once_with_no_store_and_no_secret_leaks() {
    let env = TestEnv::new();
    let payload = json!({
        "id": "SA3_130",
        "meeting_tags": ["SA3-130"],
        "auto_start": true
    });
    let (status, headers, created) = create_session(&env, payload).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(headers.get(header::PRAGMA).unwrap(), "no-cache");
    assert_eq!(created["session"]["id"], "SA3_130");
    assert_eq!(created["session"]["slug"], "sa3-130");
    assert_eq!(created["session"]["state"], "running");
    assert_eq!(created["share_path"], "/sa3-130/");
    assert_eq!(created["share_url"], "https://mirko.example.test/sa3-130/");
    assert_eq!(created["started"], true);
    assert!(created["start_error"].is_null());
    let password = created["password"].as_str().expect("one-time password");
    assert_eq!(password.len(), 24);

    assert!(
        verify_session_password(env.runtime.registry(), "SA3_130", password)
            .expect("verify password")
    );
    assert!(
        !verify_session_password(env.runtime.registry(), "SA3_130", "wrong")
            .expect("verify wrong password")
    );
    let hash = env
        .runtime
        .registry()
        .get_credential_hash("SA3_130")
        .expect("credential lookup")
        .expect("stored hash");
    assert_ne!(hash.as_str(), password);
    assert!(!hash.as_str().contains(password));

    let events = env
        .runtime
        .registry()
        .list_events_after(0, 1_000)
        .expect("list events");
    let events_json = serde_json::to_string(&events).expect("serialize events");
    assert!(events_json.contains("session.created"));
    assert!(!events_json.contains(password), "OTP leaked into events");
    assert!(
        !events_json.contains(hash.as_str()),
        "hash leaked into events"
    );

    for path in [
        "/internal/v1/meetings/sessions/SA3_130",
        "/internal/v1/meetings/sessions/sa3-130",
        "/internal/v1/meetings/sessions/SA3_130/status",
    ] {
        let (status, _, body) = send(env.router(), get(path)).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let text = String::from_utf8(body).expect("utf8 body");
        assert!(!text.contains(password), "OTP leaked in {path}");
        assert!(!text.contains(hash.as_str()), "hash leaked in {path}");
        assert!(!text.contains("source-secret"), "secret leaked in {path}");
    }
    let (_, _, status_body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions/SA3_130/status"),
    )
    .await;
    let session_status = json_body(&status_body);
    assert_eq!(session_status["credential_configured"], true);
    assert_eq!(session_status["routable"], true);
    assert_eq!(session_status["health"]["ok"], true);

    // Duplicate creation conflicts and the error body carries no secrets.
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions",
            &json!({ "id": "SA3_130" }).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let error = assert_error(&body, "conflict");
    let text = error.to_string();
    assert!(!text.contains(password));
    assert!(!text.contains(hash.as_str()));
}

#[tokio::test]
async fn list_get_status_logs_and_input_validation() {
    let env = TestEnv::new();
    let (status, _, first) = create_session(&env, json!({"id": "one"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, second) = create_session(
        &env,
        json!({"id": "two", "slug": "second-slug", "auto_start": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(second["session"]["slug"], "second-slug");
    assert_eq!(first["password"].as_str().unwrap().len(), 24);

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/sessions")).await;
    assert_eq!(status, StatusCode::OK);
    let list = json_body(&body);
    assert_eq!(list["count"], 2);
    assert_eq!(list["sessions"].as_array().unwrap().len(), 2);

    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions?include_trashed=true"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 2);

    for path in [
        "/internal/v1/meetings/sessions?include_trashed=maybe",
        "/internal/v1/meetings/sessions?unknown=value",
        "/internal/v1/meetings/sessions/one/logs?limit=0",
        "/internal/v1/meetings/sessions/one/logs?limit=abc",
        "/internal/v1/meetings/sessions/one/logs?limit=999999",
    ] {
        let (status, _, body) = send(env.router(), get(path)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_error(&body, "invalid_query");
    }

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/sessions/one")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["id"], "one");
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions/second-slug"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["id"], "two");

    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions/one/status"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_view = json_body(&body);
    assert_eq!(status_view["session"]["state"], "stopped");
    assert_eq!(status_view["credential_configured"], true);
    assert_eq!(status_view["routable"], false);
    assert!(status_view["settings"].is_object());
    assert_eq!(status_view["counts"]["tdocs"], 0);

    // Logs use the fake spawner's log file and a bounded tail limit.
    env.spawner.set_log_content("two", "0123456789abcdefghij");
    let (status, _, _) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/two/stop"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/two/start"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions/two/logs?limit=8"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let logs = json_body(&body);
    assert_eq!(logs["session_id"], "two");
    assert_eq!(logs["slug"], "second-slug");
    assert_eq!(logs["limit"], 8);
    assert_eq!(logs["truncated"], true);
    assert_eq!(logs["tail"], "cdefghij");

    let (status, _, body) =
        send(env.router(), get("/internal/v1/meetings/sessions/two/logs")).await;
    assert_eq!(status, StatusCode::OK);
    let logs = json_body(&body);
    assert_eq!(logs["limit"], MAX_LOG_TAIL_BYTES);
    assert_eq!(logs["truncated"], false);
    assert_eq!(logs["tail"], "0123456789abcdefghij");

    for path in [
        "/internal/v1/meetings/sessions/missing",
        "/internal/v1/meetings/sessions/missing/status",
        "/internal/v1/meetings/sessions/missing/logs",
    ] {
        let (status, _, body) = send(env.router(), get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_error(&body, "not_found");
    }

    // Malformed JSON, unknown fields and invalid domain input.
    for payload in ["{not valid json", r#"{"id":"x","unknown":true}"#] {
        let (status, _, body) = send(
            env.router(),
            post_json("/internal/v1/meetings/sessions", payload),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
        assert_error(&body, "invalid_request");
    }
    let (status, _, body) = send(
        env.router(),
        post_json("/internal/v1/meetings/sessions", r#"{"id":"bad id"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(&body, "validation_failed");
}

#[tokio::test]
async fn oversized_json_request_is_rejected_with_413_json_error() {
    let env = TestEnv::new();
    let padding = "a".repeat(1024 * 1024);
    let payload = format!(r#"{{"id":"big","config":{{"pad":"{padding}"}}}}"#);
    assert!(payload.len() > 1024 * 1024);
    let (status, _, body) = send(
        env.router(),
        post_json("/internal/v1/meetings/sessions", &payload),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let error = assert_error(&body, "payload_too_large");
    assert!(error["message"].as_str().unwrap().contains("1048576"));
}

// ---------------------------------------------------------------------------
// Edit, credential reset, lifecycle and operation triggers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn edit_settings_immutable_fields_validation_and_lock_conflict() {
    let env = TestEnv::new();
    let (status, _, _) = create_session(&env, json!({"id": "edit-1"})).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/sessions/edit-1",
            r#"{"display_name":"Renamed"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let edited = json_body(&body);
    assert_eq!(edited["session"]["display_name"], "Renamed");
    assert_eq!(edited["restarted"], false);
    assert!(edited["restart_error"].is_null());

    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/sessions/edit-1",
            r##"{"settings":{"ui":{"bar_color":"#abcdef"}}}"##,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let edited = json_body(&body);
    assert_eq!(edited["settings"]["ui"]["bar_color"], "#abcdef");

    for immutable in [
        r#"{"slug":"other"}"#,
        r#"{"id":"other"}"#,
        r#"{"meeting_tags":["other"]}"#,
        r#"{"folder_path":"/tmp/other"}"#,
    ] {
        let (status, _, body) = send(
            env.router(),
            patch_json("/internal/v1/meetings/sessions/edit-1", immutable),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{immutable}");
        assert_error(&body, "conflict");
    }

    let (status, _, body) = send(
        env.router(),
        patch_json("/internal/v1/meetings/sessions/edit-1", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(&body, "validation_failed");

    let (status, _, body) = send(
        env.router(),
        patch_json("/internal/v1/meetings/sessions/edit-1", r#"{"bogus":1}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "invalid_request");

    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/sessions/missing",
            r#"{"display_name":"Nope"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");

    // Session mail-filter tags can be synced without restarting or rewriting
    // the portable config.
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions/edit-1/mail-tags",
            r##"{"meeting_tags":["SA3#901"," SA3#902 "]}"##,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let updated = json_body(&body);
    assert_eq!(updated["meeting_tags"], json!(["SA3#901", "SA3#902"]));
    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/sessions/edit-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body)["meeting_tags"],
        json!(["SA3#901", "SA3#902"])
    );
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions/edit-1/mail-tags",
            r##"{"meeting_tags":["SA3#901"],"extra":true}"##,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "invalid_request");

    // A held per-session admin lock maps to 423 Locked.
    let admin_lock =
        ResourceLock::acquire(&env.paths.locks_dir, &admin_session_lock_resource("edit-1"))
            .expect("acquire admin lock");
    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/sessions/edit-1",
            r#"{"display_name":"Blocked"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_error(&body, "locked");
    drop(admin_lock);

    let (status, _, body) = send(
        env.router(),
        patch_json(
            "/internal/v1/meetings/sessions/edit-1",
            r#"{"display_name":"Allowed"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["session"]["display_name"], "Allowed");
}

#[tokio::test]
async fn reset_credential_returns_new_otp_once_and_restarts_running_session() {
    let env = TestEnv::new();
    let (status, _, created) = create_session(&env, json!({"id": "cred-1"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let password_one = created["password"].as_str().unwrap().to_owned();

    let (status, headers, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/cred-1/reset-credential"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(headers.get(header::PRAGMA).unwrap(), "no-cache");
    let reset = json_body(&body);
    assert_eq!(reset["share_path"], "/cred-1/");
    assert_eq!(reset["share_url"], "https://mirko.example.test/cred-1/");
    assert_eq!(reset["restarted"], false);
    assert!(reset["restart_error"].is_null());
    let password_two = reset["password"].as_str().expect("new one-time password");
    assert_ne!(password_two, password_one);

    assert!(
        !verify_session_password(env.runtime.registry(), "cred-1", &password_one)
            .expect("old password")
    );
    assert!(
        verify_session_password(env.runtime.registry(), "cred-1", password_two)
            .expect("new password")
    );
    let hash = env
        .runtime
        .registry()
        .get_credential_hash("cred-1")
        .expect("credential lookup")
        .expect("stored hash");
    let events_json = serde_json::to_string(
        &env.runtime
            .registry()
            .list_events_after(0, 1_000)
            .expect("events"),
    )
    .expect("serialize events");
    assert!(!events_json.contains(&password_one));
    assert!(!events_json.contains(password_two));
    assert!(!events_json.contains(hash.as_str()));
    let (_, _, status_body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions/cred-1/status"),
    )
    .await;
    let status_text = String::from_utf8(status_body).expect("utf8 body");
    assert!(!status_text.contains(password_two));
    assert!(!status_text.contains(hash.as_str()));

    // Resetting a running session restarts it so process-local auth refreshes.
    let (status, _, _) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/cred-1/start"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let before_spawns = env.spawner.spawn_count_for("cred-1");
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/cred-1/reset-credential"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reset = json_body(&body);
    let password_three = reset["password"].as_str().expect("third password");
    assert_eq!(reset["restarted"], true);
    assert_ne!(password_three, password_two);
    assert_eq!(env.spawner.spawn_count_for("cred-1"), before_spawns + 1);
    assert!(
        !verify_session_password(env.runtime.registry(), "cred-1", password_two)
            .expect("previous password")
    );
    assert!(
        verify_session_password(env.runtime.registry(), "cred-1", password_three)
            .expect("newest password")
    );

    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/missing/reset-credential"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
}

#[tokio::test]
async fn lifecycle_start_stop_restart_retry_with_fake_processes() {
    let env = TestEnv::new();
    let (status, _, _) = create_session(&env, json!({"id": "life-1"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let base = "/internal/v1/meetings/sessions/life-1";

    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/start"))).await;
    assert_eq!(status, StatusCode::OK);
    let started = json_body(&body);
    assert_eq!(started["state"], "running");
    assert_eq!(started["desired_state"], "running");
    let first_pid = started["pid"].as_i64().expect("pid");
    assert!(env.table.is_alive(first_pid));

    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/start"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/restart"))).await;
    assert_eq!(status, StatusCode::OK);
    let restarted = json_body(&body);
    assert_eq!(restarted["state"], "running");
    let second_pid = restarted["pid"].as_i64().expect("pid");
    assert_ne!(second_pid, first_pid);
    assert!(!env.table.is_alive(first_pid));

    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/stop"))).await;
    assert_eq!(status, StatusCode::OK);
    let stopped = json_body(&body);
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["pid"], Value::Null);
    assert!(!env.table.is_alive(second_pid));

    // Stop is idempotent.
    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/stop"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["state"], "stopped");

    // Spawn failure maps to 502 and the session becomes visibly failed.
    env.spawner.set_fail(Some("spawn boom"));
    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/start"))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_error(&body, "operation_failed");
    let (_, _, body) = send(env.router(), get(base)).await;
    assert_eq!(json_body(&body)["state"], "failed");
    let error_text = String::from_utf8(body).unwrap_or_default();
    assert!(!error_text.contains("source-secret"));

    env.spawner.set_fail(None);
    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/retry"))).await;
    assert_eq!(status, StatusCode::OK);
    let retried = json_body(&body);
    assert_eq!(retried["state"], "running");
    assert_eq!(retried["desired_state"], "running");
    assert!(retried["pid"].as_i64().is_some());

    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/retry"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    for path in [
        "/internal/v1/meetings/sessions/missing/start",
        "/internal/v1/meetings/sessions/missing/stop",
        "/internal/v1/meetings/sessions/missing/restart",
        "/internal/v1/meetings/sessions/missing/retry",
    ] {
        let (status, _, body) = send(env.router(), post_empty(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_error(&body, "not_found");
    }
}

#[tokio::test]
async fn trigger_operations_success_failure_unavailable_and_conflict() {
    let env = TestEnv::new();
    let (status, _, _) = create_session(&env, json!({"id": "trig-1", "auto_start": true})).await;
    assert_eq!(status, StatusCode::CREATED);
    let base = "/internal/v1/meetings/sessions/trig-1";

    for (operation, expected) in [
        ("sync", json!({"synced": true})),
        ("finalize", json!({"finalized": true})),
        ("fetch", json!({"fetched": true})),
        ("export", json!({"exported": true})),
    ] {
        let (status, _, body) =
            send(env.router(), post_empty(&format!("{base}/{operation}"))).await;
        assert_eq!(status, StatusCode::OK, "{operation}");
        let result = json_body(&body);
        assert_eq!(result["session_id"], "trig-1");
        assert_eq!(result["slug"], "trig-1");
        assert_eq!(result["operation"], operation);
        assert_eq!(result["result"], expected);
    }
    let calls = env.admin.calls();
    for operation in ["sync", "finalize", "fetch", "export"] {
        assert!(
            calls
                .iter()
                .any(|(name, id)| name == operation && id == "trig-1"),
            "missing admin call {operation}"
        );
    }

    env.admin
        .set_result("sync", Err(SessionAdminError::failed("fake sync failed")));
    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/sync"))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let error = assert_error(&body, "operation_failed");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("fake sync failed"));

    env.admin.set_result(
        "sync",
        Err(SessionAdminError::unavailable("no admin transport")),
    );
    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/sync"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error(&body, "unavailable");

    env.admin
        .set_result("finalize", Err(SessionAdminError::failed("finalize boom")));
    let (status, _, body) = send(env.router(), post_empty(&format!("{base}/finalize"))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_error(&body, "operation_failed");

    let (status, _, _) = create_session(&env, json!({"id": "trig-stopped"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/trig-stopped/sync"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    let (status, _, body) = send(
        env.router(),
        post_empty("/internal/v1/meetings/sessions/missing/sync"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
}

// ---------------------------------------------------------------------------
// Trash and purge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_trashes_excludes_routing_and_purge_requires_exact_slug() {
    let env = TestEnv::new();
    let (status, _, _) = create_session(&env, json!({"id": "del-1", "auto_start": true})).await;
    assert_eq!(status, StatusCode::CREATED);

    let mail_file = env.paths.mail_store_dir.join("store").join("keep.eml");
    fs::create_dir_all(mail_file.parent().unwrap()).expect("mail dir");
    fs::write(&mail_file, b"Subject: shared\r\n\r\nbody").expect("mail file");

    let (status, _, body) =
        send(env.router(), delete("/internal/v1/meetings/sessions/del-1")).await;
    assert_eq!(status, StatusCode::OK);
    let deleted = json_body(&body);
    assert_eq!(deleted["session"]["id"], "del-1");
    assert_eq!(deleted["session"]["state"], "trashed");
    assert_eq!(deleted["stop_hook_called"], true);
    let trash_path = PathBuf::from(deleted["trash_path"].as_str().expect("trash path"));
    assert!(trash_path.is_dir());
    assert!(!env.paths.sessions_dir.join("del-1").exists());

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/sessions")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 0);
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions?include_trashed=true"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["sessions"][0]["trashed"], true);

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/sessions/del-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["state"], "trashed");
    let (status, _, body) = send(
        env.router(),
        get("/internal/v1/meetings/sessions/del-1/status"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_view = json_body(&body);
    assert_eq!(status_view["routable"], false);
    assert_eq!(status_view["health"]["ok"], false);
    assert!(status_view["settings"].is_null());

    // Trashed sessions reject mutations with 409.
    for (method, path, payload) in [
        ("POST", "/internal/v1/meetings/sessions/del-1/start", ""),
        ("POST", "/internal/v1/meetings/sessions/del-1/stop", ""),
        (
            "POST",
            "/internal/v1/meetings/sessions/del-1/reset-credential",
            "",
        ),
        (
            "PATCH",
            "/internal/v1/meetings/sessions/del-1",
            r#"{"display_name":"Nope"}"#,
        ),
    ] {
        let request = if method == "PATCH" {
            patch_json(path, payload)
        } else {
            post_empty(path)
        };
        let (status, _, body) = send(env.router(), request).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {path}");
        assert_error(&body, "conflict");
    }
    let (status, _, body) =
        send(env.router(), delete("/internal/v1/meetings/sessions/del-1")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    // Active sessions cannot be purged.
    let (status, _, _) = create_session(&env, json!({"id": "active-1"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions/active-1/purge",
            r#"{"confirmation":"active-1"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    // Wrong and missing confirmation both conflict; malformed bodies are 400.
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions/del-1/purge",
            r#"{"confirmation":"wrong"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "confirmation_mismatch");
    let (status, _, body) = send(
        env.router(),
        post_json("/internal/v1/meetings/sessions/del-1/purge", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "confirmation_mismatch");
    for payload in [
        r#"{"confirmation":"del-1","extra":true}"#,
        "{not valid json",
    ] {
        let (status, _, body) = send(
            env.router(),
            post_json("/internal/v1/meetings/sessions/del-1/purge", payload),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
        assert_error(&body, "invalid_request");
    }

    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions/del-1/purge",
            r#"{"confirmation":"del-1"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let purged = json_body(&body);
    assert_eq!(purged["session_id"], "del-1");
    assert_eq!(purged["slug"], "del-1");
    assert_eq!(purged["folder_removed"], true);
    assert!(!trash_path.exists());
    assert_eq!(
        fs::read(&mail_file).expect("central mail preserved"),
        b"Subject: shared\r\n\r\nbody"
    );

    let (status, _, body) = send(env.router(), get("/internal/v1/meetings/sessions/del-1")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions/missing/purge",
            r#"{"confirmation":"missing"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
}

#[tokio::test]
async fn error_messages_are_bounded_json_without_secrets() {
    let env = TestEnv::new();
    let long_id = "a".repeat(3_000);
    let path = format!("/internal/v1/meetings/sessions/{long_id}");
    let (status, _, body) = send(env.router(), get(&path)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let error = assert_error(&body, "not_found");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.chars().count() <= 2_048,
        "message was not bounded: {} chars",
        message.chars().count()
    );
    assert!(
        message.starts_with("session not found:"),
        "message: {message:?}"
    );

    // A create followed by a duplicate error never reveals the stored hash.
    let (status, _, created) = create_session(&env, json!({"id": "safe-1"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let password = created["password"].as_str().unwrap().to_owned();
    let hash = env
        .runtime
        .registry()
        .get_credential_hash("safe-1")
        .unwrap()
        .unwrap();
    let (status, _, body) = send(
        env.router(),
        post_json(
            "/internal/v1/meetings/sessions",
            &json!({"id": "safe-1"}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let text = String::from_utf8(body.clone()).expect("utf8 error body");
    assert!(!text.contains(&password));
    assert!(!text.contains(hash.as_str()));
    assert_error(&body, "conflict");

    assert_eq!(
        env.runtime.get_session("safe-1").unwrap().state,
        SessionState::Stopped
    );
    assert_eq!(
        env.runtime.get_session("safe-1").unwrap().desired_state,
        DesiredState::Running
    );
}
