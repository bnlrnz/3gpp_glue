//! Supervisor runtime and typed session admin operations tests (S7-08).
//!
//! Everything is offline and deterministic: a fake clock/sleeper, fake process
//! table, fake spawner/probe and fake session admin client replace OS
//! processes, sockets and network I/O.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use glue_core::config::{Config, MeetingsConfig, MeetingsPaths, DEFAULT_MAX_SESSIONS};
use glue_core::events::Event;
use glue_core::lock::ResourceLock;
use glue_meetings::config::MeetingConfig;
use glue_meetings::supervisor::api::{
    CreateSessionRequest, CreateSessionResult, EditSessionRequest, SessionStatusView,
    SupervisorApiError,
};
use glue_meetings::supervisor::credentials::{verify_session_password, Pbkdf2Params};
use glue_meetings::supervisor::lifecycle::{
    session_lock_resource, HealthProbe, HealthStatus, LifecycleClock, LifecycleConfig,
    LifecycleManager, LifecycleOutcome, ManagedProcess, MeetingJsonConfigProvider, ProbeError,
    ProcessError, ProcessExit, ProcessIdentity, ProcessSignal, ProcessTable, SessionSpawner,
    Sleeper, SpawnError, SpawnRequest,
};
use glue_meetings::supervisor::models::{
    DesiredState, SessionRecord, SessionState, SessionSummary, MAX_LOG_TAIL_BYTES,
};
use glue_meetings::supervisor::registry::{RegistryError, SupervisorRegistry};
use glue_meetings::supervisor::runtime::{
    admin_session_lock_resource, default_slug_for_id, RuntimeParts, SessionAdminClient,
    SessionAdminError, SupervisorRuntime,
};
use glue_meetings::supervisor::trash::{TrashError, TrashStore};
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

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
// Fakes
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

    fn advance(&self, duration: Duration) {
        let delta = TimeDelta::from_std(duration).expect("duration in range");
        *lock(&self.now) += delta;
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
        self.clock.advance(duration);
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

    fn crash(&self, pid: i64, code: i32) {
        let mut inner = lock(&self.inner);
        if let Some(proc) = inner.procs.get_mut(&pid) {
            proc.alive = false;
            proc.exit = Some(ProcessExit::from_code(code));
        }
    }

    fn is_alive(&self, pid: i64) -> bool {
        lock(&self.inner)
            .procs
            .get(&pid)
            .is_some_and(|proc| proc.alive)
    }

    fn signals_for(&self, pid: i64) -> Vec<ProcessSignal> {
        lock(&self.inner)
            .signals
            .iter()
            .filter(|(signal_pid, _)| *signal_pid == pid)
            .map(|(_, signal)| *signal)
            .collect()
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

    fn spawn_count(&self) -> usize {
        lock(&self.state).requests.len()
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
}

impl FakeAdminClient {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            sync_result: Mutex::new(Ok(json!({ "synced": true }))),
            finalize_result: Mutex::new(Ok(json!({ "finalized": true }))),
        }
    }

    fn set_sync_result(&self, result: Result<Value, SessionAdminError>) {
        *lock(&self.sync_result) = result;
    }

    fn set_finalize_result(&self, result: Result<Value, SessionAdminError>) {
        *lock(&self.finalize_result) = result;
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
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn paths_for(state_dir: &Path) -> MeetingsPaths {
    MeetingsConfig::default().resolve_paths(state_dir)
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
    dir: TempDir,
    paths: MeetingsPaths,
    clock: FakeClock,
    table: FakeProcessTable,
    spawner: FakeSpawner,
    admin: Arc<FakeAdminClient>,
    runtime: SupervisorRuntime,
}

impl TestEnv {
    fn new() -> Self {
        Self::build(
            true,
            1,
            DEFAULT_MAX_SESSIONS,
            Some("https://mirko.example.test"),
        )
    }

    fn new_without_admin_client() -> Self {
        Self::build(false, 1, DEFAULT_MAX_SESSIONS, None)
    }

    fn new_with_limit(max_sessions: usize) -> Self {
        Self::build(true, 1, max_sessions, None)
    }

    fn build(
        with_admin_client: bool,
        pbkdf2_iterations: u32,
        max_sessions: usize,
        public_base_url: Option<&str>,
    ) -> Self {
        let dir = tempdir().expect("tempdir");
        let paths = paths_for(dir.path());
        let clock = FakeClock::new(ts(BASE_TIME));
        let table = FakeProcessTable::new();
        let spawner = FakeSpawner::new(table.clone());
        let registry = SupervisorRegistry::open(&paths.registry_path).expect("open registry");
        let trash = TrashStore::from_paths(&paths).expect("trash store");
        let lifecycle = make_lifecycle(&paths, &registry, &clock, &table, &spawner);
        let admin = Arc::new(FakeAdminClient::new());
        let mut parts = RuntimeParts::new(paths.clone(), registry, trash, lifecycle)
            .with_pbkdf2(Pbkdf2Params::new(pbkdf2_iterations).expect("iterations"))
            .with_max_sessions(max_sessions)
            .with_public_base_url(public_base_url.map(str::to_owned));
        if with_admin_client {
            parts = parts.with_admin_client(admin.clone());
        }
        let runtime = SupervisorRuntime::with_parts(parts).expect("runtime");
        Self {
            dir,
            paths,
            clock,
            table,
            spawner,
            admin,
            runtime,
        }
    }

    fn rebuild_runtime(&self) -> SupervisorRuntime {
        let registry =
            SupervisorRegistry::open(&self.paths.registry_path).expect("reopen registry");
        let trash = TrashStore::from_paths(&self.paths).expect("trash store");
        let lifecycle = make_lifecycle(
            &self.paths,
            &registry,
            &self.clock,
            &self.table,
            &self.spawner,
        );
        let parts = RuntimeParts::new(self.paths.clone(), registry, trash, lifecycle)
            .with_pbkdf2(Pbkdf2Params::new(1).expect("iterations"))
            .with_admin_client(self.admin.clone());
        SupervisorRuntime::with_parts(parts).expect("rebuilt runtime")
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.get()
    }

    fn advance(&self, secs: i64) {
        self.clock.advance(Duration::from_secs(
            u64::try_from(secs).expect("non-negative seconds"),
        ));
    }

    fn create(&self, id: &str) -> CreateSessionResult {
        let request = CreateSessionRequest::new(id).with_config(meeting_config(id, id, &[id]));
        self.runtime
            .create_session(&request, self.now())
            .expect("create session")
    }

    fn start(&self, id: &str) -> SessionRecord {
        self.runtime
            .start_session(id, self.now())
            .expect("start session")
    }

    fn events(&self) -> Vec<Event> {
        self.runtime
            .registry()
            .list_events_after(0, 1_000)
            .expect("list events")
    }

    fn event_kinds(&self) -> Vec<String> {
        self.events().into_iter().map(|event| event.kind).collect()
    }

    fn events_json(&self) -> String {
        serde_json::to_string(&self.events()).expect("serialize events")
    }

    fn session_dir(&self, id: &str) -> PathBuf {
        self.paths.sessions_dir.join(id)
    }
}

fn meeting_config(id: &str, title: &str, tags: &[&str]) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": id,
            "title": title,
            "timezone": "UTC",
            "days": ["2026-12-22"],
            "hours": { "start": "09:00", "end": "18:00" },
            "tdoc_series_prefix": "S3-26",
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "localhost",
            "base_path": "/",
            "username": "operator",
            "password": "source-secret-value",
            "tls": "none",
        },
        "meeting_tags": tags,
        "poll": { "auto_sync": false },
        "ui": { "bar_color": "#112233" },
        "custom_unknown": { "keep": true },
    })
}

// ---------------------------------------------------------------------------
// Creation, validation, status and logs
// ---------------------------------------------------------------------------

#[test]
fn create_session_creates_layout_hash_and_one_time_password() {
    let env = TestEnv::new();
    let request = CreateSessionRequest::new("SA3_130")
        .with_meeting_tags(["SA3-130", "custom"])
        .with_config(meeting_config(
            "SA3_130",
            "SA3 Title",
            &["ignored-by-request"],
        ));
    let result = env
        .runtime
        .create_session(&request, env.now())
        .expect("create session");
    let password = result.expose_password().to_owned();

    assert_eq!(password.len(), 24);
    assert_eq!(result.session.id, "SA3_130");
    assert_eq!(result.session.slug, "sa3-130");
    assert_eq!(result.session.display_name.as_deref(), Some("SA3 Title"));
    assert_eq!(result.session.meeting_tags, vec!["SA3-130", "custom"]);
    assert_eq!(result.session.state, SessionState::Stopped);
    assert_eq!(result.session.desired_state, DesiredState::Running);
    assert_eq!(result.share_path, "/sa3-130/");
    assert_eq!(
        result.share_url.as_deref(),
        Some("https://mirko.example.test/sa3-130/")
    );
    assert!(!result.started);
    assert!(!format!("{result:?}").contains(&password));
    assert!(!format!("{:?}", env.runtime).contains(&password));

    let folder = env.session_dir("SA3_130");
    assert!(folder.is_dir());
    assert!(folder.join("meeting.json").is_file());
    assert!(folder.join("mirko.sqlite").is_file());
    for relative in ["cache/blobs", "cache/mirror", "exports", "imports", "logs"] {
        assert!(folder.join(relative).is_dir(), "missing {relative}");
    }
    let mode = fs::metadata(folder.join("meeting.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let config = MeetingConfig::load_path(folder.join("meeting.json")).expect("load config");
    assert_eq!(config.config.meeting.id, "SA3_130");
    assert_eq!(config.config.meeting.title, "SA3 Title");
    assert_eq!(config.config.meeting_tags, vec!["SA3-130", "custom"]);
    assert_eq!(config.raw_value["custom_unknown"]["keep"], true);
    assert_eq!(
        config.raw_value["source"]["password"],
        "source-secret-value"
    );

    let record = env.runtime.get_session("sa3-130").expect("get by slug");
    assert_eq!(record.id, "SA3_130");
    assert_eq!(record.folder_path, folder);
    assert_eq!(
        record.socket_path,
        env.paths.state_dir.join("run/sessions/sa3-130.sock")
    );
    let hash = env
        .runtime
        .registry()
        .get_credential_hash("SA3_130")
        .expect("credential lookup")
        .expect("stored hash");
    assert_ne!(hash.as_str(), password);
    assert!(!hash.as_str().contains(&password));
    assert!(verify_session_password(env.runtime.registry(), "SA3_130", &password).unwrap());
    assert!(!verify_session_password(env.runtime.registry(), "SA3_130", "wrong").unwrap());

    let config_text = fs::read_to_string(folder.join("meeting.json")).unwrap();
    assert!(!config_text.contains(&password));
    assert!(!config_text.contains(hash.as_str()));

    let events = env.events();
    assert!(events.iter().any(|event| event.kind == "session.created"));
    let events_json = env.events_json();
    assert!(!events_json.contains(&password));
    assert!(!events_json.contains(hash.as_str()));
    assert!(!events_json.contains("source-secret-value"));

    let status = env
        .runtime
        .session_status("SA3_130")
        .expect("session status");
    assert!(status.credential_configured);
    assert!(status.health.ok, "{:?}", status.health);
    assert_eq!(status.session.state, SessionState::Stopped);
    assert!(!status.routable);
    assert!(!status.finalized);
    assert_eq!(status.counts.tdocs, 0);
    let status_json = serde_json::to_string(&status).unwrap();
    assert!(!status_json.contains("source-secret-value"));
    assert!(!status_json.contains(&password));
    assert!(!status_json.contains(hash.as_str()));
    let settings = status.settings.expect("redacted settings");
    assert_eq!(settings["source"]["password_configured"], true);
    assert!(settings["source"].get("password").is_none());
    assert!(!settings.to_string().contains("source-secret-value"));

    assert_eq!(env.runtime.list_sessions(false).unwrap().len(), 1);
    assert_eq!(env.runtime.list_sessions(true).unwrap().len(), 1);
    assert_eq!(
        env.runtime.get_session("missing").unwrap_err().to_string(),
        "session not found: missing"
    );
}

#[test]
fn create_defaults_validation_duplicates_and_limits() {
    let env = TestEnv::new();
    assert_eq!(default_slug_for_id("SA3_130"), "sa3-130");

    let plain = env
        .runtime
        .create_session(&CreateSessionRequest::new("plain"), env.now())
        .expect("default config create");
    assert_eq!(plain.session.slug, "plain");
    assert_eq!(plain.session.display_name.as_deref(), Some("plain"));
    assert_eq!(plain.session.meeting_tags, vec!["plain"]);
    let plain_config =
        MeetingConfig::load_path(env.session_dir("plain").join("meeting.json")).unwrap();
    assert_eq!(plain_config.config.meeting.id, "plain");
    assert_eq!(plain_config.config.meeting.title, "plain");
    assert_eq!(plain_config.config.meeting_tags, vec!["plain"]);

    let stopped = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("stopped-one").with_desired_state(DesiredState::Stopped),
            env.now(),
        )
        .expect("stopped desired create");
    assert_eq!(stopped.session.desired_state, DesiredState::Stopped);
    assert_eq!(stopped.session.state, SessionState::Stopped);

    let bad_auto = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("auto-stopped")
                .with_desired_state(DesiredState::Stopped)
                .with_auto_start(true),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(bad_auto, SupervisorApiError::Invalid(_)));

    for bad_id in ["../bad", "", "has space", "-leading"] {
        let error = env
            .runtime
            .create_session(&CreateSessionRequest::new(bad_id), env.now())
            .unwrap_err();
        assert!(
            matches!(error, SupervisorApiError::Invalid(_)),
            "id {bad_id:?} gave {error:?}"
        );
    }
    let reserved = env
        .runtime
        .create_session(&CreateSessionRequest::new("admin"), env.now())
        .unwrap_err();
    assert!(matches!(reserved, SupervisorApiError::Invalid(_)));
    let empty_display = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("bad-display").with_display_name("   "),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(empty_display, SupervisorApiError::Invalid(_)));

    let duplicate_id = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("plain").with_config(meeting_config(
                "plain",
                "Again",
                &["plain"],
            )),
            env.now(),
        )
        .unwrap_err();
    assert!(
        matches!(duplicate_id, SupervisorApiError::Conflict(ref message) if message.contains("id")),
        "{duplicate_id:?}"
    );
    let duplicate_slug = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("plain-two").with_slug("plain"),
            env.now(),
        )
        .unwrap_err();
    assert!(
        matches!(duplicate_slug, SupervisorApiError::Conflict(ref message) if message.contains("slug")),
        "{duplicate_slug:?}"
    );
    assert!(!env.session_dir("plain-two").exists());
    let duplicate_folder = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("plain-three").with_folder_path(env.session_dir("plain")),
            env.now(),
        )
        .unwrap_err();
    assert!(
        matches!(duplicate_folder, SupervisorApiError::Conflict(ref message) if message.contains("folder_path")),
        "{duplicate_folder:?}"
    );
    let outside = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("outside").with_folder_path(env.dir.path().join("outside")),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(outside, SupervisorApiError::Invalid(_)));

    let occupied = env.session_dir("occupied");
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join("foreign.txt"), b"keep").unwrap();
    let non_empty = env
        .runtime
        .create_session(&CreateSessionRequest::new("occupied"), env.now())
        .unwrap_err();
    assert!(matches!(non_empty, SupervisorApiError::Folder(_)));
    assert_eq!(fs::read(occupied.join("foreign.txt")).unwrap(), b"keep");
    assert!(env.runtime.get_session("occupied").is_err());

    let limited = TestEnv::new_with_limit(1);
    limited.create("only-one");
    let limit_error = limited
        .runtime
        .create_session(
            &CreateSessionRequest::new("too-many").with_config(meeting_config(
                "too-many",
                "Too Many",
                &["too-many"],
            )),
            limited.now(),
        )
        .unwrap_err();
    assert!(
        matches!(limit_error, SupervisorApiError::Conflict(ref message) if message.contains("limit")),
        "{limit_error:?}"
    );
    assert!(!limited.session_dir("too-many").exists());
}

#[test]
fn create_rolls_back_folder_on_registry_failure() {
    let env = TestEnv::new();
    let connection = rusqlite::Connection::open(&env.paths.registry_path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_boom BEFORE INSERT ON sessions
             WHEN NEW.id IN ('boom', 'preexisting')
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
    drop(connection);

    let error = env
        .runtime
        .create_session(
            &CreateSessionRequest::new("boom").with_config(meeting_config(
                "boom",
                "Boom",
                &["boom"],
            )),
            env.now(),
        )
        .unwrap_err();
    assert!(
        matches!(error, SupervisorApiError::Internal(_)),
        "{error:?}"
    );
    assert!(!env.session_dir("boom").exists());
    assert!(env.runtime.get_session("boom").is_err());
    assert!(env.runtime.registry().get_credential_hash("boom").is_err());
    assert!(!env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.created"));

    let preexisting = env.session_dir("preexisting");
    fs::create_dir_all(&preexisting).unwrap();
    let error = env
        .runtime
        .create_session(&CreateSessionRequest::new("preexisting"), env.now())
        .unwrap_err();
    assert!(
        matches!(error, SupervisorApiError::Internal(_)),
        "{error:?}"
    );
    assert!(preexisting.is_dir());
    assert_eq!(fs::read_dir(&preexisting).unwrap().count(), 0);
    assert!(env.runtime.get_session("preexisting").is_err());
}

#[test]
fn list_get_status_logs_and_serde_are_deterministic() {
    let env = TestEnv::new();
    let created = env.create("logs-1");
    let _password = created.expose_password().to_owned();

    let log_path = env.paths.logs_dir.join("logs-1.log");
    fs::write(&log_path, b"abcdefghij").unwrap();
    let logs = env.runtime.session_logs("logs-1", 4).unwrap();
    assert_eq!(logs.session_id, "logs-1");
    assert_eq!(logs.tail, "ghij");
    assert!(logs.truncated);
    assert_eq!(logs.limit, 4);
    let clamped = env
        .runtime
        .session_logs("logs-1", MAX_LOG_TAIL_BYTES + 100)
        .unwrap();
    assert_eq!(clamped.limit, MAX_LOG_TAIL_BYTES);
    assert!(matches!(
        env.runtime.session_logs("logs-1", 0),
        Err(SupervisorApiError::Invalid(_))
    ));
    fs::remove_file(&log_path).unwrap();
    env.runtime
        .registry()
        .update_log_tail("logs-1", Some("cached-line\n"), env.now())
        .unwrap();
    let cached = env.runtime.session_logs("logs-1", 6).unwrap();
    assert_eq!(cached.tail, "-line\n");
    assert!(cached.truncated);

    let status = env.runtime.session_status("logs-1").unwrap();
    assert_eq!(status.session.created_at, env.now());
    assert_eq!(status.session.updated_at, env.now());
    assert_eq!(status.started_at, None);
    assert_eq!(status.last_health_at, None);
    assert_eq!(status.log_tail.as_deref(), Some("cached-line\n"));

    let value_a = serde_json::to_value(&status).unwrap();
    let value_b = serde_json::to_value(&status).unwrap();
    assert_eq!(value_a, value_b);
    let round_trip: SessionStatusView = serde_json::from_value(value_a).unwrap();
    assert_eq!(round_trip, status);
    let summary_value = serde_json::to_value(&status.session).unwrap();
    let summary_round: SessionSummary = serde_json::from_value(summary_value).unwrap();
    assert_eq!(summary_round, status.session);
    let list_a = serde_json::to_string(&env.runtime.list_sessions(true).unwrap()).unwrap();
    let list_b = serde_json::to_string(&env.runtime.list_sessions(true).unwrap()).unwrap();
    assert_eq!(list_a, list_b);
}

// ---------------------------------------------------------------------------
// Edit and credential reset
// ---------------------------------------------------------------------------

#[test]
fn edit_allowed_fields_preserves_unknown_keys_and_updates_registry() {
    let env = TestEnv::new();
    let created = env.create("edit-1");
    let password = created.expose_password().to_owned();
    let record = env.runtime.get_session("edit-1").unwrap();
    let config_path = record.folder_path.join("meeting.json");

    let request = EditSessionRequest::default().with_settings(json!({
        "meeting": { "title": "New Title" },
        "poll": { "auto_sync": false, "idle_interval_s": 300 },
        "ui": { "bar_color": "#aabbcc" },
    }));
    let result = env
        .runtime
        .edit_session("edit-1", &request, env.now())
        .unwrap();
    assert_eq!(result.settings["meeting"]["title"], "New Title");
    assert_eq!(result.settings["poll"]["auto_sync"], false);
    assert_eq!(result.settings["poll"]["idle_interval_s"], 300);
    assert_eq!(result.settings["ui"]["bar_color"], "#aabbcc");
    assert!(result
        .settings
        .to_string()
        .find("source-secret-value")
        .is_none());
    assert!(!result.settings.to_string().contains(&password));
    assert_eq!(result.session.display_name.as_deref(), Some("New Title"));
    assert!(!result.restarted);
    assert_eq!(result.restart_error, None);

    let raw: Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(raw["meeting"]["title"], "New Title");
    assert_eq!(raw["poll"]["idle_interval_s"], 300);
    assert_eq!(raw["custom_unknown"]["keep"], true);
    assert_eq!(raw["source"]["password"], "source-secret-value");
    let mode = fs::metadata(&config_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(
        env.runtime
            .get_session("edit-1")
            .unwrap()
            .display_name
            .as_deref(),
        Some("New Title")
    );

    let edited_event = env
        .events()
        .into_iter()
        .rev()
        .find(|event| event.kind == "session.edited")
        .expect("session.edited event");
    assert_eq!(edited_event.payload["session_id"], "edit-1");
    let sections = edited_event.payload["sections"].as_array().unwrap();
    let section_names: Vec<&str> = sections.iter().filter_map(Value::as_str).collect();
    assert!(section_names.contains(&"meeting"));
    assert!(section_names.contains(&"poll"));
    assert!(section_names.contains(&"ui"));
    assert!(!serde_json::to_string(&edited_event)
        .unwrap()
        .contains("New Title"));
    assert!(!env.events_json().contains("source-secret-value"));
    assert!(env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.metadata_updated"));

    let lineage_request = EditSessionRequest::default().with_lineage_views(json!({
        "views": [{
            "id": "v1",
            "label": "View 1",
            "filters": { "tracked": true }
        }],
        "active_id": "v1"
    }));
    let lineage = env
        .runtime
        .edit_session("edit-1", &lineage_request, env.now())
        .unwrap();
    assert_eq!(lineage.settings["ui"]["lineage_views"][0]["id"], "v1");
    assert_eq!(lineage.settings["ui"]["active_lineage_view"], "v1");
    let raw: Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(raw["custom_unknown"]["keep"], true);
    assert_eq!(raw["ui"]["lineage_views"][0]["id"], "v1");

    let display = env
        .runtime
        .edit_session(
            "edit-1",
            &EditSessionRequest::default().with_display_name(Some("Custom".to_owned())),
            env.now(),
        )
        .unwrap();
    assert_eq!(display.session.display_name.as_deref(), Some("Custom"));
    let cleared = env
        .runtime
        .edit_session(
            "edit-1",
            &EditSessionRequest::default().with_display_name(None),
            env.now(),
        )
        .unwrap();
    assert_eq!(cleared.session.display_name, None);
    let invalid_display = env
        .runtime
        .edit_session(
            "edit-1",
            &EditSessionRequest::default().with_display_name(Some("   ".to_owned())),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(invalid_display, SupervisorApiError::Invalid(_)));
    assert_eq!(
        env.runtime.get_session("edit-1").unwrap().display_name,
        None
    );
}

#[test]
fn edit_rejects_immutable_fields_and_is_atomic_for_invalid_or_running_changes() {
    let env = TestEnv::new();
    env.create("immut");
    let record = env.runtime.get_session("immut").unwrap();
    let config_path = record.folder_path.join("meeting.json");
    let original = fs::read(&config_path).unwrap();

    let cases = [
        EditSessionRequest {
            id: Some(json!("other")),
            ..Default::default()
        },
        EditSessionRequest {
            slug: Some(json!("other")),
            ..Default::default()
        },
        EditSessionRequest {
            meeting_tags: Some(json!(["other"])),
            ..Default::default()
        },
        EditSessionRequest {
            folder_path: Some(json!("/tmp/other")),
            ..Default::default()
        },
    ];
    for request in cases {
        let error = env
            .runtime
            .edit_session("immut", &request, env.now())
            .unwrap_err();
        assert!(
            matches!(error, SupervisorApiError::Conflict(_)),
            "{error:?}"
        );
    }
    let error = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest::default().with_settings(json!({ "meeting": { "id": "other" } })),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(error, SupervisorApiError::Conflict(_)));

    let unknown = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest::default().with_settings(json!({ "bogus_section": {} })),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(unknown, SupervisorApiError::Invalid(_)));
    let invalid_timezone = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest::default()
                .with_settings(json!({ "meeting": { "timezone": "bad timezone" } })),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(invalid_timezone, SupervisorApiError::Config(_)));
    let empty = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest {
                settings: None,
                lineage_views: None,
                display_name: None,
                ..Default::default()
            },
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(empty, SupervisorApiError::Invalid(_)));
    let both = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest::default()
                .with_settings(json!({ "meeting": { "title": "X" } }))
                .with_lineage_views(json!({ "views": [] })),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(both, SupervisorApiError::Invalid(_)));

    assert_eq!(fs::read(&config_path).unwrap(), original);
    assert!(!env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.edited"));
    assert_eq!(
        env.runtime
            .get_session("immut")
            .unwrap()
            .display_name
            .as_deref(),
        Some("immut")
    );

    // Mail filter tags are editable through the session settings patch.
    let tagged = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest::default().with_settings(json!({ "meeting_tags": ["other"] })),
            env.now(),
        )
        .expect("update meeting tags");
    assert_eq!(tagged.session.meeting_tags, vec!["other".to_owned()]);
    assert_eq!(
        env.runtime.get_session("immut").unwrap().meeting_tags,
        vec!["other".to_owned()]
    );
    let original = fs::read(&config_path).unwrap();

    // Running session: an invalid edit leaves the process untouched; a valid
    // edit stops it, writes atomically and restarts it.
    let running = env.start("immut");
    let first_pid = running.pid.expect("running pid");
    assert_eq!(env.spawner.spawn_count(), 1);
    let invalid_running = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest::default()
                .with_settings(json!({ "meeting": { "timezone": "bad timezone" } })),
            env.now(),
        )
        .unwrap_err();
    assert!(matches!(invalid_running, SupervisorApiError::Config(_)));
    assert_eq!(env.spawner.spawn_count(), 1);
    let still = env.runtime.get_session("immut").unwrap();
    assert_eq!(still.state, SessionState::Running);
    assert_eq!(still.pid, Some(first_pid));
    assert_eq!(fs::read(&config_path).unwrap(), original);

    let edited = env
        .runtime
        .edit_session(
            "immut",
            &EditSessionRequest::default()
                .with_settings(json!({ "meeting": { "title": "Running Edited" } })),
            env.now(),
        )
        .unwrap();
    assert!(edited.restarted);
    assert_eq!(edited.restart_error, None);
    assert_eq!(edited.session.state, SessionState::Running);
    let second_pid = edited.session.pid.expect("restarted pid");
    assert_ne!(second_pid, first_pid);
    assert!(!env.table.is_alive(first_pid));
    assert!(env.table.is_alive(second_pid));
    assert_eq!(env.spawner.spawn_count(), 2);
    assert!(env
        .table
        .signals_for(first_pid)
        .contains(&ProcessSignal::Term));
    assert_eq!(edited.settings["meeting"]["title"], "Running Edited");
    let raw: Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(raw["meeting"]["title"], "Running Edited");
    assert_eq!(raw["custom_unknown"]["keep"], true);
    assert_eq!(
        env.runtime
            .get_session("immut")
            .unwrap()
            .display_name
            .as_deref(),
        Some("Running Edited")
    );
    let latest_edit = env
        .events()
        .into_iter()
        .rev()
        .find(|event| event.kind == "session.edited")
        .expect("edited event");
    assert_eq!(latest_edit.payload["restarted"], true);
}

#[test]
fn reset_credential_rotates_password_once_without_leaking_secrets() {
    let env = TestEnv::new();
    let created = env.create("cred-1");
    let old_password = created.expose_password().to_owned();
    assert!(verify_session_password(env.runtime.registry(), "cred-1", &old_password).unwrap());
    let hash_before = env
        .runtime
        .registry()
        .get_credential_hash("cred-1")
        .unwrap()
        .unwrap();
    let hash_before_text = hash_before.as_str().to_owned();

    let reset = env.runtime.reset_credential("cred-1", env.now()).unwrap();
    let new_password = reset.expose_password().to_owned();
    assert_ne!(new_password, old_password);
    assert!(!format!("{reset:?}").contains(&new_password));
    assert_eq!(reset.share_path, "/cred-1/");
    assert!(!reset.restarted);
    assert!(!verify_session_password(env.runtime.registry(), "cred-1", &old_password).unwrap());
    assert!(verify_session_password(env.runtime.registry(), "cred-1", &new_password).unwrap());
    let hash_after = env
        .runtime
        .registry()
        .get_credential_hash("cred-1")
        .unwrap()
        .unwrap();
    assert_ne!(hash_after.as_str(), hash_before_text);
    let events_json = env.events_json();
    assert!(!events_json.contains(&old_password));
    assert!(!events_json.contains(&new_password));
    assert!(!events_json.contains(hash_after.as_str()));
    assert!(!events_json.contains(&hash_before_text));
    assert_eq!(
        env.event_kinds()
            .iter()
            .filter(|kind| *kind == "session.credential_reset")
            .count(),
        1
    );

    let second = env.runtime.reset_credential("cred-1", env.now()).unwrap();
    let newest_password = second.expose_password().to_owned();
    assert_ne!(newest_password, new_password);
    assert!(!verify_session_password(env.runtime.registry(), "cred-1", &new_password).unwrap());
    assert!(verify_session_password(env.runtime.registry(), "cred-1", &newest_password).unwrap());
    assert_eq!(
        env.event_kinds()
            .iter()
            .filter(|kind| *kind == "session.credential_reset")
            .count(),
        2
    );
    let record = env.runtime.get_session("cred-1").unwrap();
    let config_text = fs::read_to_string(record.folder_path.join("meeting.json")).unwrap();
    assert!(!config_text.contains(&old_password));
    assert!(!config_text.contains(&new_password));
    assert!(!config_text.contains(&newest_password));
    assert!(!config_text.contains(hash_after.as_str()));
    assert!(!format!("{:?}", env.runtime).contains(&newest_password));

    // Resetting a running session restarts it so process-local auth state is
    // refreshed.
    let running = env.start("cred-1");
    let first_pid = running.pid.unwrap();
    assert_eq!(env.spawner.spawn_count(), 1);
    let running_reset = env.runtime.reset_credential("cred-1", env.now()).unwrap();
    let final_password = running_reset.expose_password().to_owned();
    assert!(running_reset.restarted);
    assert_eq!(running_reset.restart_error, None);
    assert_eq!(running_reset.session.state, SessionState::Running);
    assert_eq!(env.spawner.spawn_count(), 2);
    assert!(!env.table.is_alive(first_pid));
    assert!(!verify_session_password(env.runtime.registry(), "cred-1", &newest_password).unwrap());
    assert!(verify_session_password(env.runtime.registry(), "cred-1", &final_password).unwrap());
    assert!(matches!(
        env.runtime.reset_credential("missing", env.now()),
        Err(SupervisorApiError::NotFound(_))
    ));
}

// ---------------------------------------------------------------------------
// Lifecycle, delete and purge
// ---------------------------------------------------------------------------

#[test]
fn lifecycle_start_stop_restart_and_retry_transitions() {
    let env = TestEnv::new();
    env.create("life-1");

    let started = env.start("life-1");
    assert_eq!(started.state, SessionState::Running);
    assert_eq!(started.desired_state, DesiredState::Running);
    let first_pid = started.pid.expect("pid");
    assert!(env.table.is_alive(first_pid));
    assert_eq!(env.spawner.spawn_count_for("life-1"), 1);
    let already = env.runtime.start_session("life-1", env.now()).unwrap_err();
    assert!(matches!(already, SupervisorApiError::Conflict(_)));

    let stopped = env.runtime.stop_session("life-1").unwrap();
    assert_eq!(stopped.state, SessionState::Stopped);
    assert_eq!(stopped.desired_state, DesiredState::Stopped);
    assert_eq!(stopped.pid, None);
    assert!(!env.table.is_alive(first_pid));
    assert!(env
        .table
        .signals_for(first_pid)
        .contains(&ProcessSignal::Term));
    let stopped_again = env.runtime.stop_session("life-1").unwrap();
    assert_eq!(stopped_again.state, SessionState::Stopped);
    assert_eq!(env.spawner.spawn_count_for("life-1"), 1);

    let restarted_start = env.start("life-1");
    assert_eq!(restarted_start.state, SessionState::Running);
    let second_pid = restarted_start.pid.expect("pid");
    assert_eq!(env.spawner.spawn_count_for("life-1"), 2);

    let restarted = env.runtime.restart_session("life-1").unwrap();
    assert_eq!(restarted.state, SessionState::Running);
    let third_pid = restarted.pid.expect("pid");
    assert_ne!(third_pid, second_pid);
    assert!(!env.table.is_alive(second_pid));
    assert_eq!(env.spawner.spawn_count_for("life-1"), 3);

    env.spawner.set_log_content("life-1", "started-log\n");
    let _ = env.runtime.stop_session("life-1").unwrap();
    env.spawner.set_fail(Some("spawn boom"));
    let failed = env.runtime.start_session("life-1", env.now()).unwrap_err();
    assert!(
        matches!(failed, SupervisorApiError::Lifecycle(_)),
        "{failed:?}"
    );
    let record = env.runtime.get_session("life-1").unwrap();
    assert_eq!(record.state, SessionState::Failed);
    assert_eq!(record.desired_state, DesiredState::Running);
    assert!(record.last_error.as_deref().unwrap().contains("spawn boom"));
    assert!(record.next_restart_at.is_some());
    assert_eq!(env.spawner.spawn_count_for("life-1"), 4);

    env.spawner.set_fail(None);
    let retried = env.runtime.retry_session("life-1", env.now()).unwrap();
    assert_eq!(retried.state, SessionState::Running);
    assert_eq!(retried.desired_state, DesiredState::Running);
    assert_eq!(retried.next_restart_at, None);
    assert_eq!(retried.last_error, None);
    assert!(retried.pid.is_some());
    assert_eq!(env.spawner.spawn_count_for("life-1"), 5);
    assert!(env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.retry_requested"));
    let retry_active = env.runtime.retry_session("life-1", env.now()).unwrap_err();
    assert!(matches!(retry_active, SupervisorApiError::Conflict(_)));
    assert_eq!(
        env.runtime.session_logs("life-1", 64).unwrap().tail,
        "started-log\n"
    );
}

#[test]
fn delete_stops_trashes_excludes_routing_and_keeps_central_mail() {
    let env = TestEnv::new();
    let created = env.create("del-1");
    let password = created.expose_password().to_owned();
    let mail_file = env.paths.mail_store_dir.join("store").join("message.eml");
    let source_file = env.dir.path().join("sources").join("inbox.mbox");
    fs::create_dir_all(mail_file.parent().unwrap()).unwrap();
    fs::create_dir_all(source_file.parent().unwrap()).unwrap();
    fs::write(&mail_file, b"Subject: shared\r\n\r\nbody").unwrap();
    fs::write(
        &source_file,
        b"From sender@example.test Thu Jan 01 00:00:00 2026\n",
    )
    .unwrap();
    let running = env.start("del-1");
    let pid = running.pid.unwrap();
    assert!(env
        .runtime
        .registry()
        .get_routable_session_by_slug("del-1")
        .unwrap()
        .is_some());

    let delete_now = ts("2026-12-22T10:05:00Z");
    let deleted = env.runtime.delete_session("del-1", delete_now).unwrap();
    assert!(deleted.stop_hook_called);
    assert_eq!(deleted.session.id, "del-1");
    assert_eq!(deleted.session.state, SessionState::Trashed);
    assert_eq!(deleted.session.desired_state, DesiredState::Stopped);
    assert_eq!(deleted.session.pid, None);
    assert_eq!(deleted.session.trashed_at, Some(delete_now));
    assert!(!env.table.is_alive(pid));
    assert!(env.table.signals_for(pid).contains(&ProcessSignal::Term));
    assert!(!env.session_dir("del-1").exists());
    let expected_trash = env.paths.trash_dir.join("del-1-20261222T100500Z");
    assert_eq!(deleted.original_path, env.session_dir("del-1"));
    assert_eq!(deleted.trash_path, expected_trash);
    assert!(expected_trash.is_dir());
    assert!(expected_trash.join("meeting.json").is_file());
    assert!(expected_trash.join("mirko.sqlite").is_file());
    assert!(expected_trash.join("cache/blobs").is_dir());
    assert!(env
        .runtime
        .registry()
        .get_routable_session_by_slug("del-1")
        .unwrap()
        .is_none());
    assert!(env.runtime.list_sessions(false).unwrap().is_empty());
    let listed = env.runtime.list_sessions(true).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].trashed);
    assert!(env
        .runtime
        .registry()
        .get_credential_hash("del-1")
        .unwrap()
        .is_some());
    assert_eq!(
        fs::read(&mail_file).unwrap(),
        b"Subject: shared\r\n\r\nbody"
    );
    assert!(source_file.is_file());
    let kinds = env.event_kinds();
    for expected in ["session.stopping", "session.stopped", "session.trashed"] {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "missing {expected}"
        );
    }
    assert!(!env.events_json().contains(&password));

    let status = env.runtime.session_status("del-1").unwrap();
    assert!(!status.routable);
    assert!(!status.health.ok);
    assert!(status.settings.is_none());
    assert_eq!(status.session.state, SessionState::Trashed);
    let second_delete = env.runtime.delete_session("del-1", env.now()).unwrap_err();
    assert!(matches!(second_delete, SupervisorApiError::Conflict(_)));
    let mail_text = fs::read_to_string(&mail_file).unwrap();
    assert!(mail_text.contains("shared"));
}

#[test]
fn purge_requires_trash_exact_slug_and_cascades_credentials() {
    let env = TestEnv::new();
    env.runtime
        .create_session(
            &CreateSessionRequest::new("purge-me")
                .with_slug("purge-one")
                .with_config(meeting_config("purge-me", "Purge Me", &["purge-me"])),
            env.now(),
        )
        .unwrap();
    let mail_file = env.paths.mail_store_dir.join("store").join("keep.eml");
    fs::create_dir_all(mail_file.parent().unwrap()).unwrap();
    fs::write(&mail_file, b"keep-me").unwrap();

    let active = env
        .runtime
        .purge_session("purge-me", "purge-one", env.now())
        .unwrap_err();
    assert!(
        matches!(
            active,
            SupervisorApiError::Trash(TrashError::NotTrashed { .. })
        ),
        "{active:?}"
    );
    assert!(env.session_dir("purge-me").is_dir());

    let deleted = env
        .runtime
        .delete_session("purge-me", ts("2026-12-22T10:02:00Z"))
        .unwrap();
    assert!(deleted.trash_path.is_dir());

    let wrong = env
        .runtime
        .purge_session("purge-me", "purge-me", env.now())
        .unwrap_err();
    assert!(
        matches!(
            wrong,
            SupervisorApiError::Trash(TrashError::ConfirmationMismatch { .. })
        ),
        "{wrong:?}"
    );
    let wrong_case = env
        .runtime
        .purge_session("purge-me", "Purge-One", env.now())
        .unwrap_err();
    assert!(matches!(
        wrong_case,
        SupervisorApiError::Trash(TrashError::ConfirmationMismatch { .. })
    ));
    assert!(deleted.trash_path.is_dir());

    let purged = env
        .runtime
        .purge_session("purge-me", "purge-one", env.now())
        .unwrap();
    assert_eq!(purged.session_id, "purge-me");
    assert_eq!(purged.slug, "purge-one");
    assert!(purged.folder_removed);
    assert!(purged.counts.directories >= 1);
    assert!(purged.warnings.is_empty());
    assert!(!deleted.trash_path.exists());
    assert!(env.runtime.get_session("purge-me").is_err());
    assert!(env.runtime.list_sessions(true).unwrap().is_empty());
    assert!(matches!(
        env.runtime.registry().get_credential_hash("purge-me"),
        Err(RegistryError::NotFound(_))
    ));
    assert!(env
        .runtime
        .registry()
        .get_credential_hash_by_slug("purge-one")
        .unwrap()
        .is_none());
    assert_eq!(fs::read(&mail_file).unwrap(), b"keep-me");
    assert!(env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.purged"));
    assert!(matches!(
        env.runtime
            .purge_session("purge-me", "purge-one", env.now()),
        Err(SupervisorApiError::NotFound(_))
    ));

    // Missing trash folder still allows registry cleanup with a warning.
    env.create("missing-trash");
    let deleted = env
        .runtime
        .delete_session("missing-trash", ts("2026-12-22T10:03:00Z"))
        .unwrap();
    fs::remove_dir_all(&deleted.trash_path).unwrap();
    let purged_missing = env
        .runtime
        .purge_session("missing-trash", "missing-trash", env.now())
        .unwrap();
    assert!(!purged_missing.folder_removed);
    assert_eq!(purged_missing.warnings.len(), 1);
    assert!(env.runtime.get_session("missing-trash").is_err());
}

// ---------------------------------------------------------------------------
// Operation triggers and admin lock serialization
// ---------------------------------------------------------------------------

#[test]
fn trigger_operations_with_fake_admin_client_success_error_and_unavailable() {
    let env = TestEnv::new();
    let created = env.create("trig-1");
    let password = created.expose_password().to_owned();
    env.start("trig-1");

    let synced = env.runtime.trigger_sync("trig-1").unwrap();
    assert_eq!(synced.session_id, "trig-1");
    assert_eq!(synced.operation, "sync");
    assert_eq!(synced.result["synced"], true);
    let finalized = env.runtime.trigger_finalize("trig-1").unwrap();
    assert_eq!(finalized.operation, "finalize");
    assert_eq!(finalized.result["finalized"], true);
    assert_eq!(
        env.admin.calls(),
        vec![
            ("sync".to_owned(), "trig-1".to_owned()),
            ("finalize".to_owned(), "trig-1".to_owned()),
        ]
    );
    let kinds = env.event_kinds();
    assert!(kinds.iter().any(|kind| kind == "session.sync_requested"));
    assert!(kinds
        .iter()
        .any(|kind| kind == "session.finalize_requested"));
    assert!(!env.events_json().contains(&password));

    env.admin
        .set_sync_result(Err(SessionAdminError::Failed("sync boom".to_owned())));
    let sync_failed = env.runtime.trigger_sync("trig-1").unwrap_err();
    assert!(
        matches!(sync_failed, SupervisorApiError::OperationFailed(ref message) if message.contains("sync boom")),
        "{sync_failed:?}"
    );
    assert!(env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.sync_failed"));
    assert_eq!(
        env.runtime.get_session("trig-1").unwrap().state,
        SessionState::Running
    );

    env.admin
        .set_finalize_result(Err(SessionAdminError::Unavailable(
            "transport down".to_owned(),
        )));
    let finalize_failed = env.runtime.trigger_finalize("trig-1").unwrap_err();
    assert!(
        matches!(finalize_failed, SupervisorApiError::Unavailable(ref message) if message.contains("transport down")),
        "{finalize_failed:?}"
    );
    assert!(env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.finalize_failed"));

    let calls_before = env.admin.calls().len();
    env.runtime.stop_session("trig-1").unwrap();
    let not_running = env.runtime.trigger_sync("trig-1").unwrap_err();
    assert!(matches!(not_running, SupervisorApiError::Conflict(_)));
    assert_eq!(env.admin.calls().len(), calls_before);
    assert!(matches!(
        env.runtime.trigger_sync("missing"),
        Err(SupervisorApiError::NotFound(_))
    ));

    let no_client = TestEnv::new_without_admin_client();
    no_client.create("no-client");
    no_client.start("no-client");
    let unavailable = no_client.runtime.trigger_sync("no-client").unwrap_err();
    assert!(
        matches!(unavailable, SupervisorApiError::Unavailable(ref message) if message.contains("no session admin client")),
        "{unavailable:?}"
    );
    assert!(no_client
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.sync_failed"));
}

#[test]
fn admin_lock_serializes_mutations_and_delete_stop_hook_failure_is_safe() {
    let env = TestEnv::new();
    env.create("lock-1");
    let admin_lock =
        ResourceLock::acquire(&env.paths.locks_dir, &admin_session_lock_resource("lock-1"))
            .unwrap();
    for error in [
        env.runtime
            .edit_session(
                "lock-1",
                &EditSessionRequest::default()
                    .with_settings(json!({ "meeting": { "title": "Blocked" } })),
                env.now(),
            )
            .unwrap_err(),
        env.runtime
            .reset_credential("lock-1", env.now())
            .unwrap_err(),
        env.runtime.delete_session("lock-1", env.now()).unwrap_err(),
        env.runtime.start_session("lock-1", env.now()).unwrap_err(),
    ] {
        assert!(matches!(error, SupervisorApiError::Locked(_)), "{error:?}");
    }
    let config_text = fs::read_to_string(env.session_dir("lock-1").join("meeting.json")).unwrap();
    assert!(!config_text.contains("Blocked"));
    assert_eq!(
        env.runtime.get_session("lock-1").unwrap().state,
        SessionState::Stopped
    );
    drop(admin_lock);
    let allowed = env
        .runtime
        .edit_session(
            "lock-1",
            &EditSessionRequest::default()
                .with_settings(json!({ "meeting": { "title": "Allowed" } })),
            env.now(),
        )
        .unwrap();
    assert_eq!(allowed.settings["meeting"]["title"], "Allowed");

    // Lifecycle session lock held: delete's stop hook fails before any move,
    // and lifecycle-triggered operations report Locked.
    env.create("busy-1");
    let running = env.start("busy-1");
    let pid = running.pid.unwrap();
    let session_lock =
        ResourceLock::acquire(&env.paths.locks_dir, &session_lock_resource("busy-1")).unwrap();
    let delete_error = env.runtime.delete_session("busy-1", env.now()).unwrap_err();
    assert!(
        matches!(
            delete_error,
            SupervisorApiError::Trash(TrashError::StopHookFailed { .. })
        ),
        "{delete_error:?}"
    );
    assert!(env.session_dir("busy-1").is_dir());
    assert!(env.table.is_alive(pid));
    let record = env.runtime.get_session("busy-1").unwrap();
    assert_eq!(record.state, SessionState::Running);
    assert!(!record.is_trashed());
    drop(session_lock);
    let deleted = env.runtime.delete_session("busy-1", env.now()).unwrap();
    assert_eq!(deleted.session.state, SessionState::Trashed);

    env.create("busy-2");
    let session_lock =
        ResourceLock::acquire(&env.paths.locks_dir, &session_lock_resource("busy-2")).unwrap();
    let start_error = env.runtime.start_session("busy-2", env.now()).unwrap_err();
    assert!(
        matches!(start_error, SupervisorApiError::Locked(_)),
        "{start_error:?}"
    );
    drop(session_lock);
    assert_eq!(env.start("busy-2").state, SessionState::Running);
}

// ---------------------------------------------------------------------------
// Startup reconciliation, adoption and service composition
// ---------------------------------------------------------------------------

#[test]
fn startup_reconcile_supervises_crash_backoff_and_adopts_live_process() {
    let env = TestEnv::new();
    env.create("reconcile-1");
    let now = env.now();
    let report = env.runtime.reconcile_startup(now).unwrap();
    assert!(matches!(
        report.outcome("reconcile-1"),
        Some(LifecycleOutcome::Started { .. })
    ));
    let record = env.runtime.get_session("reconcile-1").unwrap();
    assert_eq!(record.state, SessionState::Running);
    let first_pid = record.pid.expect("pid");
    assert_eq!(env.spawner.spawn_count_for("reconcile-1"), 1);
    let started_request = lock(&env.spawner.state).requests[0].clone();
    assert_eq!(started_request.folder_path, env.session_dir("reconcile-1"));
    assert_eq!(
        started_request.socket_path,
        env.paths.state_dir.join("run/sessions/reconcile-1.sock")
    );

    let healthy = env.runtime.supervise_once(now).unwrap();
    assert!(matches!(
        healthy.outcome("reconcile-1"),
        Some(LifecycleOutcome::Healthy { .. })
    ));
    assert_eq!(env.spawner.spawn_count_for("reconcile-1"), 1);

    env.advance(5);
    let now2 = env.now();
    let healthy2 = env.runtime.supervise_once(now2).unwrap();
    assert!(matches!(
        healthy2.outcome("reconcile-1"),
        Some(LifecycleOutcome::Healthy { .. })
    ));
    let record = env.runtime.get_session("reconcile-1").unwrap();
    assert_eq!(record.last_health_at, Some(now2));

    env.table.crash(first_pid, 9);
    env.advance(1);
    let now3 = env.now();
    let crashed = env.runtime.supervise_once(now3).unwrap();
    let next_restart_at = match crashed.outcome("reconcile-1") {
        Some(LifecycleOutcome::RestartScheduled { next_restart_at }) => *next_restart_at,
        other => panic!("expected restart scheduled, got {other:?}"),
    };
    assert_eq!(next_restart_at, now3 + TimeDelta::seconds(2));
    let record = env.runtime.get_session("reconcile-1").unwrap();
    assert_eq!(record.state, SessionState::Failed);
    assert_eq!(record.next_restart_at, Some(next_restart_at));
    assert!(record
        .last_error
        .as_deref()
        .unwrap_or_default()
        .contains("exit code 9"));
    assert_eq!(env.spawner.spawn_count_for("reconcile-1"), 1);

    env.advance(1);
    let waiting = env.runtime.supervise_once(env.now()).unwrap();
    assert!(matches!(
        waiting.outcome("reconcile-1"),
        Some(LifecycleOutcome::WaitingRestart { .. })
    ));
    env.advance(1);
    let now5 = env.now();
    assert_eq!(now5, next_restart_at);
    let restarted = env.runtime.supervise_once(now5).unwrap();
    assert!(matches!(
        restarted.outcome("reconcile-1"),
        Some(LifecycleOutcome::Restarted { .. })
    ));
    let record = env.runtime.get_session("reconcile-1").unwrap();
    assert_eq!(record.state, SessionState::Running);
    let second_pid = record.pid.expect("pid");
    assert_ne!(second_pid, first_pid);
    assert_eq!(record.restart_count, 1);
    assert_eq!(env.spawner.spawn_count_for("reconcile-1"), 2);

    // A fresh runtime (simulating supervisor restart) adopts the live healthy
    // process without spawning a replacement.
    let restarted_runtime = env.rebuild_runtime();
    let adopted = restarted_runtime.reconcile_startup(now5).unwrap();
    assert!(matches!(
        adopted.outcome("reconcile-1"),
        Some(LifecycleOutcome::Adopted { pid }) if *pid == second_pid
    ));
    assert_eq!(env.spawner.spawn_count_for("reconcile-1"), 2);
    assert!(env.table.is_alive(second_pid));
    assert!(env
        .event_kinds()
        .iter()
        .any(|kind| kind == "session.adopted"));
    restarted_runtime.shutdown();
    restarted_runtime.shutdown();
    assert!(env.table.is_alive(second_pid));
}

#[test]
fn from_config_and_from_paths_build_service_runtime_and_validate_paths() {
    let dir = tempdir().unwrap();
    let internal_listener = dir.path().join("run/supervisor.sock");
    let config_text = format!(
        "role = \"meetings-supervisor\"\n\
         state_dir = \"{}\"\n\
         internal_listener = \"{}\"\n\
         \n\
         [meetings]\n\
         health_check_interval_secs = 7\n\
         max_sessions = 3\n\
         restart_backoff_base_secs = 1\n\
         restart_backoff_max_secs = 30\n\
         max_restart_attempts = 4\n",
        dir.path().display(),
        internal_listener.display()
    );
    let config = Config::from_toml_str(&config_text).expect("valid config");
    let runtime = SupervisorRuntime::from_config(&config).expect("runtime from config");
    let paths = MeetingsPaths::from_config(&config);
    assert_eq!(runtime.paths(), &paths);
    assert_eq!(runtime.max_sessions(), 3);
    assert_eq!(runtime.health_check_interval_secs(), 7);
    assert_eq!(runtime.lifecycle_config().max_restart_attempts, 4);
    assert!(paths.sessions_dir.is_dir());
    assert!(paths.logs_dir.is_dir());
    assert!(paths.locks_dir.is_dir());
    assert!(paths.trash_dir.is_dir());
    assert!(paths.registry_path.is_file());
    assert!(runtime.socket_dir().is_dir());
    assert!(runtime.public_base_url().is_none());
    assert!(runtime.has_admin_client());
    runtime.shutdown();

    let runtime_from_paths = SupervisorRuntime::from_paths(&paths).expect("from paths");
    assert_eq!(runtime_from_paths.paths(), &paths);
    runtime_from_paths.shutdown();

    let mut bad_paths = paths.clone();
    bad_paths.sessions_dir = PathBuf::from("relative/sessions");
    let bad = SupervisorRuntime::from_paths(&bad_paths).unwrap_err();
    assert!(matches!(bad, SupervisorApiError::Invalid(_)), "{bad:?}");

    let deep_paths =
        MeetingsPaths::from_state_dir(&dir.path().join("a-rather-long-state-directory-name"));
    let deep_runtime = SupervisorRuntime::from_paths(&deep_paths).expect("deep runtime");
    let long_slug = "a".repeat(64);
    let socket_error = deep_runtime.socket_path_for(&long_slug).unwrap_err();
    assert!(matches!(socket_error, SupervisorApiError::Invalid(_)));

    let status = runtime_from_paths.status_summary().unwrap();
    assert_eq!(status.counts.total, 0);
    assert_eq!(status.max_sessions, DEFAULT_MAX_SESSIONS);
    assert!(status.healthy);
}
