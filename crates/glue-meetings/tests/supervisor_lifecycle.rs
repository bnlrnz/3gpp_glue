//! Supervisor session process lifecycle tests (S7-06).
//!
//! Everything is offline and deterministic: a fake clock/sleeper advances
//! time only when the manager sleeps, a fake process table records signals and
//! models liveness/PID reuse, a fake spawner writes logs and exits, and a fake
//! probe returns health/identity results.

use std::collections::HashMap;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use glue_core::config::MeetingsConfig;
use glue_core::lock::ResourceLock;
use glue_meetings::supervisor::lifecycle::{
    meeting_command_argv, read_boot_id, read_log_tail, read_process_start_id, remove_stale_socket,
    session_lock_resource, tail_excerpt, ClosureConfigProvider, CommandSessionSpawner,
    ConfigPrepError, HealthProbe, HealthStatus, LifecycleClock, LifecycleConfig, LifecycleError,
    LifecycleManager, LifecycleOutcome, ManagedProcess, MeetingJsonConfigProvider, ProbeError,
    ProcProcessTable, ProcessError, ProcessExit, ProcessIdentity, ProcessSignal, ProcessTable,
    SessionConfigProvider, SessionLaunchConfig, SessionSpawner, Sleeper, SpawnError, SpawnRequest,
    UnixSocketHealthProbe, MAX_LOG_TAIL_CHARS,
};
use glue_meetings::supervisor::models::{
    CredentialHash, DesiredState, NewSession, SessionRecord, SessionState, MAX_LOG_TAIL_BYTES,
};
use glue_meetings::supervisor::registry::SupervisorRegistry;
use tempfile::{tempdir, TempDir};

const HASH: &str = "pbkdf2-sha256$1$c2FsdA$ZGlnZXN0";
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

fn secs(amount: i64) -> Duration {
    Duration::from_secs(u64::try_from(amount).expect("non-negative"))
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
        let mut guard = lock(&self.now);
        *guard += delta;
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
    sleeps: Arc<Mutex<Vec<Duration>>>,
}

impl FakeSleeper {
    fn new(clock: FakeClock) -> Self {
        Self {
            clock,
            sleeps: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn total_sleeps(&self) -> Vec<Duration> {
        lock(&self.sleeps).clone()
    }
}

impl Sleeper for FakeSleeper {
    fn sleep(&self, duration: Duration) {
        lock(&self.sleeps).push(duration);
        self.clock.advance(duration);
    }
}

#[derive(Debug, Clone)]
struct FakeProc {
    start_id: Option<String>,
    alive: bool,
    exit: Option<ProcessExit>,
    term_exits: bool,
    kill_exits: bool,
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
        let inner = FakeProcessTableInner {
            next_pid: 4_000,
            ..Default::default()
        };
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    fn allocate(&self, term_exits: bool, kill_exits: bool) -> (i64, String) {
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
                term_exits,
                kill_exits,
            },
        );
        (pid, start_id)
    }

    fn allocate_dead(&self, exit: ProcessExit) -> (i64, String) {
        let mut inner = lock(&self.inner);
        let pid = inner.next_pid;
        inner.next_pid += 1;
        let start_id = format!("boot-test:{pid}");
        inner.procs.insert(
            pid,
            FakeProc {
                start_id: Some(start_id.clone()),
                alive: false,
                exit: Some(exit),
                term_exits: true,
                kill_exits: true,
            },
        );
        (pid, start_id)
    }

    fn crash(&self, pid: i64, code: i32) -> Option<ProcessExit> {
        let mut inner = lock(&self.inner);
        let proc = inner.procs.get_mut(&pid)?;
        let exit = ProcessExit::from_code(code);
        proc.alive = false;
        proc.exit = Some(exit);
        Some(exit)
    }

    fn remove(&self, pid: i64) {
        lock(&self.inner).procs.remove(&pid);
    }

    fn replace_identity(&self, pid: i64, new_start_id: &str) {
        let mut inner = lock(&self.inner);
        if let Some(proc) = inner.procs.get_mut(&pid) {
            proc.start_id = Some(new_start_id.to_owned());
        }
    }

    fn set_kill_exits(&self, pid: i64, value: bool) {
        if let Some(proc) = lock(&self.inner).procs.get_mut(&pid) {
            proc.kill_exits = value;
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

    fn all_signals(&self) -> Vec<(i64, ProcessSignal)> {
        lock(&self.inner).signals.clone()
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
        match signal {
            ProcessSignal::Term => {
                if proc.term_exits {
                    proc.alive = false;
                    proc.exit = Some(ProcessExit {
                        code: None,
                        signal: Some(15),
                    });
                }
            }
            ProcessSignal::Kill => {
                if proc.kill_exits {
                    proc.alive = false;
                    proc.exit = Some(ProcessExit {
                        code: None,
                        signal: Some(9),
                    });
                }
            }
        }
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
    term_exits: bool,
    kill_exits: bool,
    early_exit: HashMap<String, ProcessExit>,
    log_contents: HashMap<String, String>,
    create_socket: bool,
    requests: Vec<SpawnRequest>,
    created: Vec<(String, i64, String)>,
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
            state: Arc::new(Mutex::new(FakeSpawnerState {
                term_exits: true,
                kill_exits: true,
                ..Default::default()
            })),
        }
    }

    fn set_fail(&self, message: Option<&str>) {
        lock(&self.state).fail_message = message.map(str::to_owned);
    }

    fn set_term_exits(&self, value: bool) {
        lock(&self.state).term_exits = value;
    }

    fn set_kill_exits(&self, value: bool) {
        lock(&self.state).kill_exits = value;
    }

    fn set_early_exit(&self, id: &str, code: i32) {
        lock(&self.state)
            .early_exit
            .insert(id.to_owned(), ProcessExit::from_code(code));
    }

    fn set_log_content(&self, id: &str, content: impl Into<String>) {
        lock(&self.state)
            .log_contents
            .insert(id.to_owned(), content.into());
    }

    fn set_create_socket(&self, value: bool) {
        lock(&self.state).create_socket = value;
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

    fn requests(&self) -> Vec<SpawnRequest> {
        lock(&self.state).requests.clone()
    }

    fn last_created(&self, id: &str) -> Option<(i64, String)> {
        lock(&self.state)
            .created
            .iter()
            .rev()
            .find(|(session_id, _, _)| session_id == id)
            .map(|(_, pid, start_id)| (*pid, start_id.clone()))
    }
}

impl SessionSpawner for FakeSpawner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn ManagedProcess>, SpawnError> {
        let mut state = lock(&self.state);
        state.requests.push(request.clone());
        if let Some(message) = &state.fail_message {
            return Err(SpawnError::new(message.clone()));
        }
        if state.create_socket {
            if let Some(parent) = request.socket_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(listener) = UnixListener::bind(&request.socket_path) {
                drop(listener);
            }
        }
        let log_content = state
            .log_contents
            .get(&request.session_id)
            .cloned()
            .unwrap_or_default();
        if let Some(parent) = request.log_path.parent() {
            fs::create_dir_all(parent).expect("create log dir");
        }
        fs::write(&request.log_path, log_content).expect("write fake log");
        let (pid, start_id) = if let Some(exit) = state.early_exit.get(&request.session_id) {
            self.table.allocate_dead(*exit)
        } else {
            self.table.allocate(state.term_exits, state.kill_exits)
        };
        state
            .created
            .push((request.session_id.clone(), pid, start_id.clone()));
        Ok(Box::new(FakeManagedProcess {
            table: self.table.clone(),
            pid,
            start_id: Some(start_id),
            log_path: Some(request.log_path.clone()),
        }))
    }
}

#[derive(Debug, Clone)]
enum ProbeReply {
    Healthy,
    Unhealthy,
    WrongSession(String),
    NoSession,
    Error(String),
}

struct FakeProbeInner {
    default: ProbeReply,
    replies: HashMap<String, ProbeReply>,
    calls: Vec<String>,
}

#[derive(Clone)]
struct FakeProbe {
    inner: Arc<Mutex<FakeProbeInner>>,
}

impl FakeProbe {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeProbeInner {
                default: ProbeReply::Healthy,
                replies: HashMap::new(),
                calls: Vec::new(),
            })),
        }
    }

    fn set_reply(&self, id: &str, reply: ProbeReply) {
        lock(&self.inner).replies.insert(id.to_owned(), reply);
    }

    fn calls(&self) -> usize {
        lock(&self.inner).calls.len()
    }
}

impl HealthProbe for FakeProbe {
    fn probe(&self, session: &SessionRecord) -> Result<HealthStatus, ProbeError> {
        let reply = {
            let mut inner = lock(&self.inner);
            inner.calls.push(session.id.clone());
            inner
                .replies
                .get(&session.id)
                .cloned()
                .unwrap_or_else(|| inner.default.clone())
        };
        match reply {
            ProbeReply::Healthy => Ok(HealthStatus::healthy(session.id.clone())),
            ProbeReply::Unhealthy => Ok(HealthStatus {
                session_id: Some(session.id.clone()),
                healthy: false,
            }),
            ProbeReply::WrongSession(other) => Ok(HealthStatus {
                session_id: Some(other),
                healthy: true,
            }),
            ProbeReply::NoSession => Ok(HealthStatus {
                session_id: None,
                healthy: true,
            }),
            ProbeReply::Error(message) => Err(ProbeError::new(message)),
        }
    }
}

#[derive(Clone)]
struct TestConfigProvider {
    config_dir: PathBuf,
    errors: Arc<Mutex<HashMap<String, String>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl TestConfigProvider {
    fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            errors: Arc::new(Mutex::new(HashMap::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn set_error(&self, id: &str, message: &str) {
        lock(&self.errors).insert(id.to_owned(), message.to_owned());
    }

    fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }
}

impl SessionConfigProvider for TestConfigProvider {
    fn prepare(
        &self,
        session: &SessionRecord,
        _now: DateTime<Utc>,
    ) -> Result<SessionLaunchConfig, ConfigPrepError> {
        lock(&self.calls).push(session.id.clone());
        if let Some(message) = lock(&self.errors).get(&session.id).cloned() {
            return Err(ConfigPrepError::new(message));
        }
        Ok(SessionLaunchConfig {
            config_path: self.config_dir.join(format!("{}.toml", session.id)),
        })
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    dir: TempDir,
    registry: SupervisorRegistry,
    config: LifecycleConfig,
    clock: FakeClock,
    sleeper: FakeSleeper,
    table: FakeProcessTable,
    probe: FakeProbe,
    spawner: FakeSpawner,
    provider: TestConfigProvider,
}

impl Harness {
    fn new() -> Self {
        Self::with_limits(2, 5, 3)
    }

    fn with_limits(base: u64, max: u64, attempts: u32) -> Self {
        let dir = tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        let meetings = MeetingsConfig {
            sessions_dir: Some(state_dir.join("sessions")),
            logs_dir: Some(state_dir.join("logs")),
            locks_dir: Some(state_dir.join("locks")),
            registry_path: Some(state_dir.join("registry.sqlite")),
            restart_backoff_base_secs: Some(base),
            restart_backoff_max_secs: Some(max),
            max_restart_attempts: Some(attempts),
            health_check_interval_secs: Some(10),
            ..Default::default()
        };
        let paths = meetings.resolve_paths(&state_dir);
        fs::create_dir_all(&paths.logs_dir).expect("logs dir");
        let registry = SupervisorRegistry::open(&paths.registry_path).expect("open registry");
        let mut config = LifecycleConfig::from_meetings(Some(&meetings), &paths);
        config.startup_timeout = Duration::from_millis(300);
        config.health_poll_interval = Duration::from_millis(100);
        config.stop_timeout = Duration::from_millis(200);
        config.stop_poll_interval = Duration::from_millis(100);
        let clock = FakeClock::new(ts(BASE_TIME));
        let sleeper = FakeSleeper::new(clock.clone());
        let table = FakeProcessTable::new();
        let probe = FakeProbe::new();
        let spawner = FakeSpawner::new(table.clone());
        let provider = TestConfigProvider::new(dir.path().join("configs"));
        Self {
            dir,
            registry,
            config,
            clock,
            sleeper,
            table,
            probe,
            spawner,
            provider,
        }
    }

    fn manager(&self) -> LifecycleManager {
        LifecycleManager::new(
            self.registry.clone(),
            self.config.clone(),
            Arc::new(self.spawner.clone()),
            Arc::new(self.probe.clone()),
        )
        .with_process_table(Arc::new(self.table.clone()))
        .with_clock(Arc::new(self.clock.clone()))
        .with_sleeper(Arc::new(self.sleeper.clone()))
        .with_config_provider(Arc::new(self.provider.clone()))
    }

    fn create_session(&self, id: &str) -> SessionRecord {
        let folder = self.dir.path().join("sessions").join(id);
        fs::create_dir_all(&folder).expect("session folder");
        let socket = self.dir.path().join("run").join(format!("{id}.sock"));
        let input = NewSession::new(id, id, folder, socket)
            .with_credential_hash(CredentialHash::new(HASH).expect("valid credential hash"));
        self.registry
            .create_session(&input, self.clock.get())
            .expect("create session")
    }

    fn record(&self, id: &str) -> SessionRecord {
        self.registry
            .get_session(id)
            .expect("get session")
            .expect("session exists")
    }

    fn socket_path(&self, id: &str) -> PathBuf {
        self.record(id).socket_path
    }

    fn create_socket_file(&self, id: &str) {
        let path = self.socket_path(id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("socket dir");
        }
        let listener = UnixListener::bind(&path).expect("bind test socket");
        drop(listener);
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.config.logs_dir.join(format!("{id}.log"))
    }

    fn events_for(&self, id: &str) -> Vec<glue_core::events::Event> {
        self.registry
            .list_events_after(0, 5_000)
            .expect("list events")
            .into_iter()
            .filter(|event| event.key.as_deref() == Some(id))
            .collect()
    }

    fn event_kinds_for(&self, id: &str) -> Vec<String> {
        self.events_for(id)
            .into_iter()
            .map(|event| event.kind)
            .collect()
    }

    fn count_events(&self, id: &str, kind: &str) -> usize {
        self.event_kinds_for(id)
            .into_iter()
            .filter(|value| value == kind)
            .count()
    }

    fn assert_no_secrets_in_events(&self) {
        for event in self.registry.list_events_after(0, 5_000).expect("events") {
            let payload = event.payload.to_string();
            assert!(!payload.contains(HASH), "event leaked credential hash");
            assert!(!event.kind.contains(HASH));
        }
    }
}

fn start_session(harness: &Harness, manager: &LifecycleManager, id: &str) -> (i64, String) {
    let running = manager.spawn_session(id).expect("spawn succeeds");
    assert_eq!(running.state, SessionState::Running);
    let pid = running.pid.expect("running pid");
    let start_id = running.process_start_id.clone().expect("start id");
    assert_eq!(harness.record(id), running);
    (pid, start_id)
}

// ---------------------------------------------------------------------------
// Spawning / health / config errors
// ---------------------------------------------------------------------------

#[test]
fn spawn_success_marks_running_records_identity_and_log_tail() {
    let harness = Harness::new();
    harness.create_session("sess-ok");
    harness
        .spawner
        .set_log_content("sess-ok", "line-1\nline-2\n");
    let manager = harness.manager();
    let record = manager.spawn_session("sess-ok").expect("spawn succeeds");

    assert_eq!(record.state, SessionState::Running);
    assert_eq!(record.desired_state, DesiredState::Running);
    assert_eq!(record.restart_count, 0);
    assert!(record.next_restart_at.is_none());
    assert!(record.last_error.is_none());
    assert!(record.started_at.is_some());
    assert!(record.last_health_at.is_some());
    let pid = record.pid.expect("pid");
    let start_id = record.process_start_id.clone().expect("process start id");
    let identity = harness.table.identity(pid).expect("fake proc alive");
    assert_eq!(identity.start_id.as_deref(), Some(start_id.as_str()));
    assert_eq!(harness.spawner.spawn_count(), 1);
    assert_eq!(record.log_tail.as_deref(), Some("line-1\nline-2\n"));
    assert!(harness.probe.calls() >= 1);
    assert!(harness.table.signals_for(pid).is_empty());

    let request = harness.spawner.requests().remove(0);
    assert_eq!(request.session_id, "sess-ok");
    assert_eq!(request.slug, "sess-ok");
    assert_eq!(
        request.config_path,
        harness.dir.path().join("configs").join("sess-ok.toml")
    );
    assert_eq!(request.log_path, harness.log_path("sess-ok"));
    assert!(!format!("{request:?}").contains(HASH));

    let kinds = harness.event_kinds_for("sess-ok");
    assert!(kinds.contains(&"session.created".to_owned()));
    assert!(kinds.contains(&"session.starting".to_owned()));
    assert!(kinds.contains(&"session.running".to_owned()));
    assert!(!kinds.contains(&"session.adopted".to_owned()));
    assert!(!serde_json::to_string(&record).expect("json").contains(HASH));
    harness.assert_no_secrets_in_events();
}

#[test]
fn spawn_failure_schedules_bounded_backoff_and_eventually_fails() {
    let harness = Harness::with_limits(2, 5, 3);
    let t0 = harness.clock.get();
    harness.create_session("sess-spawn-fail");
    harness.spawner.set_fail(Some("executable missing"));
    let manager = harness.manager();

    let error = manager
        .spawn_session("sess-spawn-fail")
        .expect_err("spawn failure");
    assert!(matches!(error, LifecycleError::SpawnFailed { .. }));
    assert!(error.to_string().contains("spawn failed"));
    let record = harness.record("sess-spawn-fail");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.pid.is_none());
    assert!(record.process_start_id.is_none());
    assert_eq!(record.restart_count, 0);
    assert_eq!(record.next_restart_at, Some(t0 + TimeDelta::seconds(2)));
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("spawn failed: executable missing")));
    assert_eq!(harness.spawner.spawn_count(), 1);
    assert_eq!(
        harness.count_events("sess-spawn-fail", "session.starting"),
        0
    );
    assert_eq!(harness.count_events("sess-spawn-fail", "session.failed"), 1);
    assert_eq!(
        harness.count_events("sess-spawn-fail", "session.restart_scheduled"),
        1
    );

    // Before next_restart_at: no spawn.
    let waiting = manager
        .check_session("sess-spawn-fail", t0 + TimeDelta::seconds(1))
        .expect("check");
    assert_eq!(
        waiting,
        LifecycleOutcome::WaitingRestart {
            next_restart_at: t0 + TimeDelta::seconds(2)
        }
    );
    assert_eq!(harness.spawner.spawn_count(), 1);

    // Due retry 1 (restart_count 0 -> failed retry increments to 1, delay 4s).
    let t1 = t0 + TimeDelta::seconds(2);
    let outcome = manager.check_session("sess-spawn-fail", t1).expect("check");
    assert_eq!(
        outcome,
        LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(4)
        }
    );
    let record = harness.record("sess-spawn-fail");
    assert_eq!(record.restart_count, 1);
    assert_eq!(record.next_restart_at, Some(t1 + TimeDelta::seconds(4)));
    assert_eq!(harness.spawner.spawn_count(), 2);

    // Due retry 2 (restart_count 1 -> 2, delay capped at 5s).
    let t2 = t1 + TimeDelta::seconds(4);
    let outcome = manager.check_session("sess-spawn-fail", t2).expect("check");
    assert_eq!(
        outcome,
        LifecycleOutcome::RestartScheduled {
            next_restart_at: t2 + TimeDelta::seconds(5)
        }
    );
    assert_eq!(harness.record("sess-spawn-fail").restart_count, 2);
    assert_eq!(harness.spawner.spawn_count(), 3);

    // Due retry 3 reaches max attempts: failed with no further schedule.
    let t3 = t2 + TimeDelta::seconds(5);
    let outcome = manager.check_session("sess-spawn-fail", t3).expect("check");
    let LifecycleOutcome::Failed { error } = outcome else {
        panic!("expected failed outcome, got {outcome:?}");
    };
    assert!(error
        .as_deref()
        .is_some_and(|text| text.contains("restart attempts exhausted")));
    let record = harness.record("sess-spawn-fail");
    assert_eq!(record.state, SessionState::Failed);
    assert_eq!(record.restart_count, 3);
    assert!(record.next_restart_at.is_none());
    assert_eq!(harness.spawner.spawn_count(), 4);
    assert_eq!(
        harness.count_events("sess-spawn-fail", "session.restart_scheduled"),
        3
    );

    // Exhausted sessions are never automatically retried.
    let outcome = manager
        .check_session("sess-spawn-fail", t3 + TimeDelta::seconds(1_000))
        .expect("check");
    assert!(matches!(outcome, LifecycleOutcome::Failed { .. }));
    assert_eq!(harness.spawner.spawn_count(), 4);
    harness.assert_no_secrets_in_events();
}

#[test]
fn preflight_config_error_marks_failed_without_spawning_or_restarting() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-config");
    harness
        .provider
        .set_error("sess-config", "meeting.json is invalid");
    let manager = harness.manager();

    let error = manager
        .spawn_session("sess-config")
        .expect_err("config preflight failure");
    assert!(matches!(error, LifecycleError::ConfigError { .. }));
    assert!(error.to_string().contains("configuration error"));
    let record = harness.record("sess-config");
    assert_eq!(record.state, SessionState::Failed);
    assert_eq!(record.desired_state, DesiredState::Running);
    assert!(record.pid.is_none());
    assert!(record.next_restart_at.is_none());
    assert_eq!(record.restart_count, 0);
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("configuration error: meeting.json is invalid")));
    assert!(record.log_tail.is_none());
    assert_eq!(harness.spawner.spawn_count(), 0);
    assert_eq!(harness.provider.calls(), vec!["sess-config".to_owned()]);
    assert_eq!(harness.count_events("sess-config", "session.starting"), 0);
    assert_eq!(harness.count_events("sess-config", "session.failed"), 1);
    assert_eq!(
        harness.count_events("sess-config", "session.restart_scheduled"),
        0
    );

    // Failed config state stays failed: no restart loop, no spawn.
    for offset in [1, 10, 1_000] {
        let outcome = manager
            .check_session("sess-config", t0 + TimeDelta::seconds(offset))
            .expect("check");
        let LifecycleOutcome::Failed { error } = outcome else {
            panic!("expected failed outcome, got {outcome:?}");
        };
        assert!(error
            .as_deref()
            .is_some_and(|text| text.contains("configuration error")));
    }
    assert_eq!(harness.spawner.spawn_count(), 0);
    assert_eq!(harness.provider.calls().len(), 1);
    let report = manager
        .supervise_once(t0 + TimeDelta::seconds(5_000))
        .expect("supervise");
    assert!(matches!(
        report.outcome("sess-config"),
        Some(LifecycleOutcome::Failed { .. })
    ));
    assert_eq!(harness.spawner.spawn_count(), 0);
    harness.assert_no_secrets_in_events();
}

#[test]
fn check_session_config_error_from_stopped_also_fails_visibly() {
    let harness = Harness::new();
    harness.create_session("sess-config-check");
    harness
        .provider
        .set_error("sess-config-check", "provider rejected config");
    let manager = harness.manager();
    let t0 = harness.clock.get();
    let outcome = manager
        .check_session("sess-config-check", t0)
        .expect("check");
    let LifecycleOutcome::Failed { error } = outcome else {
        panic!("expected failed outcome, got {outcome:?}");
    };
    assert!(error
        .as_deref()
        .is_some_and(|text| text.contains("provider rejected config")));
    let record = harness.record("sess-config-check");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.next_restart_at.is_none());
    assert_eq!(harness.spawner.spawn_count(), 0);
    let again = manager
        .check_session("sess-config-check", t0 + TimeDelta::seconds(60))
        .expect("check");
    assert!(matches!(again, LifecycleOutcome::Failed { .. }));
    assert_eq!(harness.spawner.spawn_count(), 0);
}

#[test]
fn relative_config_path_is_a_non_restartable_config_error() {
    let harness = Harness::new();
    harness.create_session("sess-config-path");
    let manager = LifecycleManager::new(
        harness.registry.clone(),
        harness.config.clone(),
        Arc::new(harness.spawner.clone()),
        Arc::new(harness.probe.clone()),
    )
    .with_process_table(Arc::new(harness.table.clone()))
    .with_clock(Arc::new(harness.clock.clone()))
    .with_sleeper(Arc::new(harness.sleeper.clone()))
    .with_config_provider(Arc::new(ClosureConfigProvider::new(
        |_session: &SessionRecord, _now| {
            Ok(SessionLaunchConfig {
                config_path: PathBuf::from("relative.toml"),
            })
        },
    )));

    let error = manager
        .spawn_session("sess-config-path")
        .expect_err("relative config path rejected");
    assert!(matches!(error, LifecycleError::ConfigError { .. }));
    let record = harness.record("sess-config-path");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.next_restart_at.is_none());
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("configuration error")));
    assert_eq!(harness.spawner.spawn_count(), 0);
    let again = manager
        .check_session(
            "sess-config-path",
            harness.clock.get() + TimeDelta::seconds(60),
        )
        .expect("check");
    assert!(matches!(again, LifecycleOutcome::Failed { .. }));
    assert_eq!(harness.spawner.spawn_count(), 0);
}

#[test]
fn spawn_health_unhealthy_terminates_writes_log_and_cleans_socket() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-unhealthy");
    harness.spawner.set_create_socket(true);
    harness
        .spawner
        .set_log_content("sess-unhealthy", "starting...\nfatal config line\n");
    harness
        .probe
        .set_reply("sess-unhealthy", ProbeReply::Unhealthy);
    let manager = harness.manager();

    let error = manager
        .spawn_session("sess-unhealthy")
        .expect_err("health failure");
    assert!(matches!(error, LifecycleError::HealthCheckFailed { .. }));
    assert!(error
        .to_string()
        .contains("health probe reported unhealthy"));
    let record = harness.record("sess-unhealthy");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.pid.is_none());
    assert!(record.process_start_id.is_none());
    assert_eq!(record.restart_count, 0);
    // Three 100ms startup polls advanced the fake clock by 300ms.
    let fail_now = t0 + TimeDelta::milliseconds(300);
    assert_eq!(harness.clock.get(), fail_now);
    assert_eq!(
        record.next_restart_at,
        Some(fail_now + TimeDelta::seconds(2))
    );
    assert_eq!(record.last_exit_code, Some(143));
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("startup health check timed out")));
    assert_eq!(
        record.log_tail.as_deref(),
        Some("starting...\nfatal config line\n")
    );
    let (pid, _) = harness
        .spawner
        .last_created("sess-unhealthy")
        .expect("spawned pid");
    assert!(!harness.table.is_alive(pid));
    assert_eq!(harness.table.signals_for(pid), vec![ProcessSignal::Term]);
    assert!(!harness.record("sess-unhealthy").socket_path.exists());
    assert_eq!(harness.sleeper.total_sleeps().len(), 3);
    assert_eq!(harness.count_events("sess-unhealthy", "session.failed"), 1);
    assert_eq!(
        harness.count_events("sess-unhealthy", "session.restart_scheduled"),
        1
    );
    harness.assert_no_secrets_in_events();
}

#[test]
fn spawn_early_exit_records_exit_code_and_schedules_restart() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-early");
    harness.spawner.set_early_exit("sess-early", 7);
    let manager = harness.manager();

    let error = manager.spawn_session("sess-early").expect_err("early exit");
    assert!(matches!(error, LifecycleError::HealthCheckFailed { .. }));
    assert!(error.to_string().contains("exit code 7"));
    let record = harness.record("sess-early");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.pid.is_none());
    assert_eq!(record.last_exit_code, Some(7));
    assert_eq!(record.next_restart_at, Some(t0 + TimeDelta::seconds(2)));
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("exited during startup")));
    let (pid, _) = harness
        .spawner
        .last_created("sess-early")
        .expect("spawned pid");
    assert!(harness.table.signals_for(pid).is_empty());
}

// ---------------------------------------------------------------------------
// Running health / crashes / backoff
// ---------------------------------------------------------------------------

#[test]
fn running_unhealthy_or_wrong_probe_identity_is_terminated_and_restarted() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-run-unhealthy");
    harness.create_session("sess-run-wrong");
    harness.create_session("sess-run-error");
    harness.create_session("sess-run-no-session");
    let manager = harness.manager();
    let (pid_a, _) = start_session(&harness, &manager, "sess-run-unhealthy");
    let (pid_b, _) = start_session(&harness, &manager, "sess-run-wrong");
    let (pid_c, _) = start_session(&harness, &manager, "sess-run-error");
    let (pid_d, _) = start_session(&harness, &manager, "sess-run-no-session");

    let t1 = t0 + TimeDelta::seconds(5);
    harness
        .probe
        .set_reply("sess-run-unhealthy", ProbeReply::Unhealthy);
    let outcome = manager
        .check_session("sess-run-unhealthy", t1)
        .expect("check");
    assert_eq!(
        outcome,
        LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(2)
        }
    );
    let record = harness.record("sess-run-unhealthy");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.pid.is_none());
    assert_eq!(record.last_exit_code, Some(143));
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("health check failed")));
    assert!(!harness.table.is_alive(pid_a));
    assert_eq!(harness.table.signals_for(pid_a), vec![ProcessSignal::Term]);

    let t2 = t0 + TimeDelta::seconds(10);
    harness.probe.set_reply(
        "sess-run-wrong",
        ProbeReply::WrongSession("other-session".to_owned()),
    );
    let outcome = manager.check_session("sess-run-wrong", t2).expect("check");
    assert!(matches!(outcome, LifecycleOutcome::RestartScheduled { .. }));
    let record = harness.record("sess-run-wrong");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("unexpected session identity other-session")));
    assert!(!harness.table.is_alive(pid_b));
    assert_eq!(harness.table.signals_for(pid_b), vec![ProcessSignal::Term]);
    assert_eq!(harness.count_events("sess-run-wrong", "session.adopted"), 0);

    let t3 = t0 + TimeDelta::seconds(15);
    harness.probe.set_reply(
        "sess-run-error",
        ProbeReply::Error("socket refused".to_owned()),
    );
    let outcome = manager.check_session("sess-run-error", t3).expect("check");
    assert!(matches!(outcome, LifecycleOutcome::RestartScheduled { .. }));
    let record = harness.record("sess-run-error");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("health probe failed: socket refused")));
    assert!(!harness.table.is_alive(pid_c));
    assert_eq!(harness.table.signals_for(pid_c), vec![ProcessSignal::Term]);

    let t4 = t0 + TimeDelta::seconds(20);
    harness
        .probe
        .set_reply("sess-run-no-session", ProbeReply::NoSession);
    let outcome = manager
        .check_session("sess-run-no-session", t4)
        .expect("check");
    assert!(matches!(outcome, LifecycleOutcome::RestartScheduled { .. }));
    let record = harness.record("sess-run-no-session");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("did not return a session identity")));
    assert!(!harness.table.is_alive(pid_d));
    assert_eq!(harness.table.signals_for(pid_d), vec![ProcessSignal::Term]);
}

#[test]
fn crash_backoff_sequence_caps_and_exhausts_after_max_attempts() {
    let harness = Harness::with_limits(2, 5, 3);
    let t0 = harness.clock.get();
    harness.create_session("sess-backoff");
    let manager = harness.manager();
    let (mut pid, _) = start_session(&harness, &manager, "sess-backoff");
    assert_eq!(harness.spawner.spawn_count(), 1);

    // Crash 1: restart_count 0 -> delay 2s.
    let t1 = t0 + TimeDelta::seconds(10);
    harness.table.crash(pid, 11);
    let outcome = manager.check_session("sess-backoff", t1).expect("check");
    assert_eq!(
        outcome,
        LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(2)
        }
    );
    let record = harness.record("sess-backoff");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.pid.is_none());
    assert_eq!(record.restart_count, 0);
    assert_eq!(record.last_exit_code, Some(11));
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("exited unexpectedly")));
    assert_eq!(record.next_restart_at, Some(t1 + TimeDelta::seconds(2)));

    // Not due yet.
    let waiting = manager
        .check_session("sess-backoff", t1 + TimeDelta::seconds(1))
        .expect("check");
    assert_eq!(
        waiting,
        LifecycleOutcome::WaitingRestart {
            next_restart_at: t1 + TimeDelta::seconds(2)
        }
    );
    assert_eq!(harness.spawner.spawn_count(), 1);

    // Due -> spawn attempt 2, restart_count becomes 1.
    let due1 = t1 + TimeDelta::seconds(2);
    let outcome = manager.check_session("sess-backoff", due1).expect("check");
    let (new_pid, _) = harness
        .spawner
        .last_created("sess-backoff")
        .expect("restarted pid");
    assert_ne!(new_pid, pid);
    assert_eq!(outcome, LifecycleOutcome::Restarted { pid: new_pid });
    pid = new_pid;
    let record = harness.record("sess-backoff");
    assert_eq!(record.state, SessionState::Running);
    assert_eq!(record.restart_count, 1);
    assert_eq!(harness.spawner.spawn_count(), 2);

    // Crash 2: restart_count 1 -> delay 4s.
    let t2 = t1 + TimeDelta::seconds(10);
    harness.table.crash(pid, 12);
    let outcome = manager.check_session("sess-backoff", t2).expect("check");
    assert_eq!(
        outcome,
        LifecycleOutcome::RestartScheduled {
            next_restart_at: t2 + TimeDelta::seconds(4)
        }
    );
    let due2 = t2 + TimeDelta::seconds(4);
    let outcome = manager.check_session("sess-backoff", due2).expect("check");
    let (new_pid, _) = harness
        .spawner
        .last_created("sess-backoff")
        .expect("restarted pid");
    assert_eq!(outcome, LifecycleOutcome::Restarted { pid: new_pid });
    pid = new_pid;
    assert_eq!(harness.record("sess-backoff").restart_count, 2);
    assert_eq!(harness.spawner.spawn_count(), 3);

    // Crash 3: restart_count 2 -> delay min(8, 5) = 5s.
    let t3 = t2 + TimeDelta::seconds(10);
    harness.table.crash(pid, 13);
    let outcome = manager.check_session("sess-backoff", t3).expect("check");
    assert_eq!(
        outcome,
        LifecycleOutcome::RestartScheduled {
            next_restart_at: t3 + TimeDelta::seconds(5)
        }
    );
    let due3 = t3 + TimeDelta::seconds(5);
    let outcome = manager.check_session("sess-backoff", due3).expect("check");
    let (new_pid, _) = harness
        .spawner
        .last_created("sess-backoff")
        .expect("restarted pid");
    assert_eq!(outcome, LifecycleOutcome::Restarted { pid: new_pid });
    pid = new_pid;
    assert_eq!(harness.record("sess-backoff").restart_count, 3);
    assert_eq!(harness.spawner.spawn_count(), 4);

    // Crash 4: restart_count 3 == max attempts -> failed, no next_restart_at.
    let t4 = t3 + TimeDelta::seconds(10);
    harness.table.crash(pid, 14);
    let outcome = manager.check_session("sess-backoff", t4).expect("check");
    let LifecycleOutcome::Failed { error } = outcome else {
        panic!("expected exhausted failure, got {outcome:?}");
    };
    assert!(error
        .as_deref()
        .is_some_and(|text| text.contains("restart attempts exhausted")));
    let record = harness.record("sess-backoff");
    assert_eq!(record.state, SessionState::Failed);
    assert_eq!(record.restart_count, 3);
    assert!(record.next_restart_at.is_none());
    assert_eq!(record.last_exit_code, Some(14));
    assert_eq!(harness.spawner.spawn_count(), 4);
    assert_eq!(
        harness.count_events("sess-backoff", "session.restart_scheduled"),
        3
    );

    // No further automatic restarts.
    let outcome = manager
        .check_session("sess-backoff", t4 + TimeDelta::seconds(3_600))
        .expect("check");
    assert!(matches!(outcome, LifecycleOutcome::Failed { .. }));
    assert_eq!(harness.spawner.spawn_count(), 4);
    harness.assert_no_secrets_in_events();
}

// ---------------------------------------------------------------------------
// Adoption / reconcile / stale sockets
// ---------------------------------------------------------------------------

#[test]
fn reconcile_adopts_healthy_identity_matching_process_once() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-adopt");
    harness.create_session("sess-adopt-start");

    let (pid_running, start_running) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-adopt", pid_running, Some(&start_running), t0)
        .expect("mark starting");
    harness
        .registry
        .mark_running("sess-adopt", t0)
        .expect("mark running");
    harness.create_socket_file("sess-adopt");
    fs::write(harness.log_path("sess-adopt"), "boot log line\n").expect("write log");

    let (pid_starting, start_starting) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-adopt-start", pid_starting, Some(&start_starting), t0)
        .expect("mark starting");
    harness.create_socket_file("sess-adopt-start");

    let manager = harness.manager();
    let t1 = t0 + TimeDelta::seconds(5);
    let report = manager.reconcile_startup(t1).expect("reconcile");
    assert_eq!(
        report.outcome("sess-adopt"),
        Some(&LifecycleOutcome::Adopted { pid: pid_running })
    );
    assert_eq!(
        report.outcome("sess-adopt-start"),
        Some(&LifecycleOutcome::Adopted { pid: pid_starting })
    );
    assert_eq!(harness.spawner.spawn_count(), 0);
    assert!(harness.table.all_signals().is_empty());

    let record = harness.record("sess-adopt");
    assert_eq!(record.state, SessionState::Running);
    assert_eq!(record.last_health_at, Some(t1));
    assert_eq!(record.pid, Some(pid_running));
    assert_eq!(record.log_tail.as_deref(), Some("boot log line\n"));
    assert!(record.socket_path.exists());

    let record = harness.record("sess-adopt-start");
    assert_eq!(record.state, SessionState::Running);
    assert_eq!(record.last_health_at, Some(t1));
    assert_eq!(record.pid, Some(pid_starting));
    assert_eq!(harness.count_events("sess-adopt", "session.adopted"), 1);
    assert_eq!(
        harness.count_events("sess-adopt-start", "session.adopted"),
        1
    );
    assert_eq!(
        harness.count_events("sess-adopt-start", "session.running"),
        1
    );

    let t2 = t1 + TimeDelta::seconds(5);
    let report = manager.supervise_once(t2).expect("supervise");
    assert_eq!(
        report.outcome("sess-adopt"),
        Some(&LifecycleOutcome::Healthy { pid: pid_running })
    );
    assert_eq!(
        report.outcome("sess-adopt-start"),
        Some(&LifecycleOutcome::Healthy { pid: pid_starting })
    );
    assert_eq!(harness.record("sess-adopt").last_health_at, Some(t2));
    assert_eq!(harness.count_events("sess-adopt", "session.adopted"), 1);
    assert_eq!(
        harness.count_events("sess-adopt-start", "session.adopted"),
        1
    );
    assert_eq!(harness.spawner.spawn_count(), 0);
    harness.assert_no_secrets_in_events();
}

#[test]
fn mismatch_and_unhealthy_are_not_adopted_and_stale_sockets_are_cleaned() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-reused");
    harness.create_session("sess-run-sick");
    harness.create_session("sess-start-dead");

    // PID reused by an unrelated process: never signal it, clean stale socket.
    let (pid_reused, _start_new) = harness.table.allocate(true, true);
    harness
        .table
        .replace_identity(pid_reused, "boot-test:reused");
    harness
        .registry
        .mark_starting("sess-reused", pid_reused, Some("boot-test:old"), t0)
        .expect("mark starting");
    harness
        .registry
        .mark_running("sess-reused", t0)
        .expect("mark running");
    harness.create_socket_file("sess-reused");

    // Live matching process but unhealthy probe: terminate it, do not adopt.
    let (pid_sick, start_sick) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-run-sick", pid_sick, Some(&start_sick), t0)
        .expect("mark starting");
    harness
        .registry
        .mark_running("sess-run-sick", t0)
        .expect("mark running");
    harness.create_socket_file("sess-run-sick");
    harness
        .probe
        .set_reply("sess-run-sick", ProbeReply::Unhealthy);

    // Starting process already gone with stale socket.
    let (pid_dead, start_dead) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-start-dead", pid_dead, Some(&start_dead), t0)
        .expect("mark starting");
    harness.table.remove(pid_dead);
    harness.create_socket_file("sess-start-dead");

    let manager = harness.manager();
    let t1 = t0 + TimeDelta::seconds(1);
    let report = manager.reconcile_startup(t1).expect("reconcile");

    assert_eq!(
        report.outcome("sess-reused"),
        Some(&LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(2)
        })
    );
    let reused = harness.record("sess-reused");
    assert_eq!(reused.state, SessionState::Failed);
    assert!(reused.pid.is_none());
    assert!(reused
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("identity mismatch")));
    assert_eq!(harness.count_events("sess-reused", "session.adopted"), 0);
    assert!(harness.table.signals_for(pid_reused).is_empty());
    assert!(harness.table.is_alive(pid_reused));
    assert!(!harness.socket_path("sess-reused").exists());

    assert_eq!(
        report.outcome("sess-run-sick"),
        Some(&LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(2)
        })
    );
    let sick = harness.record("sess-run-sick");
    assert_eq!(sick.state, SessionState::Failed);
    assert!(sick.pid.is_none());
    assert_eq!(harness.count_events("sess-run-sick", "session.adopted"), 0);
    assert!(!harness.table.is_alive(pid_sick));
    assert_eq!(
        harness.table.signals_for(pid_sick),
        vec![ProcessSignal::Term]
    );
    assert!(!harness.socket_path("sess-run-sick").exists());

    assert_eq!(
        report.outcome("sess-start-dead"),
        Some(&LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(2)
        })
    );
    let dead = harness.record("sess-start-dead");
    assert_eq!(dead.state, SessionState::Failed);
    assert!(dead.pid.is_none());
    assert!(dead
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("startup")));
    assert_eq!(
        harness.count_events("sess-start-dead", "session.adopted"),
        0
    );
    assert!(harness.table.signals_for(pid_dead).is_empty());
    assert!(!harness.socket_path("sess-start-dead").exists());
    assert_eq!(harness.spawner.spawn_count(), 0);
    harness.assert_no_secrets_in_events();
}

#[test]
fn starting_with_unhealthy_probe_waits_then_fails_after_startup_timeout() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-start-wait");
    let (pid, start_id) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-start-wait", pid, Some(&start_id), t0)
        .expect("mark starting");
    harness.create_socket_file("sess-start-wait");
    harness
        .probe
        .set_reply("sess-start-wait", ProbeReply::Unhealthy);
    let manager = harness.manager();

    let early = t0 + TimeDelta::milliseconds(100);
    let report = manager.reconcile_startup(early).expect("reconcile");
    assert_eq!(
        report.outcome("sess-start-wait"),
        Some(&LifecycleOutcome::WaitingStartup { pid })
    );
    assert_eq!(
        harness.record("sess-start-wait").state,
        SessionState::Starting
    );
    assert!(harness.table.is_alive(pid));
    assert!(harness.socket_path("sess-start-wait").exists());
    assert!(harness.table.signals_for(pid).is_empty());

    let late = t0 + TimeDelta::milliseconds(400);
    let report = manager.reconcile_startup(late).expect("reconcile");
    assert_eq!(
        report.outcome("sess-start-wait"),
        Some(&LifecycleOutcome::RestartScheduled {
            next_restart_at: late + TimeDelta::seconds(2)
        })
    );
    let record = harness.record("sess-start-wait");
    assert_eq!(record.state, SessionState::Failed);
    assert!(record.pid.is_none());
    assert!(!harness.table.is_alive(pid));
    assert_eq!(harness.table.signals_for(pid), vec![ProcessSignal::Term]);
    assert!(!harness.socket_path("sess-start-wait").exists());
    assert!(record
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("startup health check failed")));
}

#[test]
fn stopped_and_failed_desired_stopped_clean_stale_sockets_only_for_sockets() {
    let harness = Harness::new();
    let t0 = harness.clock.get();
    harness.create_session("sess-stopped");
    harness.create_session("sess-regular-file");
    harness
        .registry
        .mark_starting("sess-stopped", 9_999, Some("boot:gone"), t0)
        .expect("mark starting");
    harness
        .registry
        .mark_failed("sess-stopped", Some(1), "gone", None, t0)
        .expect("mark failed");
    harness
        .registry
        .set_desired_state("sess-stopped", DesiredState::Stopped, t0)
        .expect("desired stopped");
    harness.create_socket_file("sess-stopped");

    // A regular file at the socket path must not be deleted.
    let socket_path = harness.socket_path("sess-regular-file");
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent).expect("dir");
    }
    fs::write(&socket_path, "not a socket").expect("write regular file");
    harness
        .registry
        .set_desired_state("sess-regular-file", DesiredState::Stopped, t0)
        .expect("desired stopped");

    let manager = harness.manager();
    let report = manager
        .reconcile_startup(t0 + TimeDelta::seconds(1))
        .expect("reconcile");
    assert_eq!(
        report.outcome("sess-stopped"),
        Some(&LifecycleOutcome::Stopped)
    );
    let stopped = harness.record("sess-stopped");
    assert_eq!(stopped.state, SessionState::Stopped);
    assert!(!harness.socket_path("sess-stopped").exists());
    assert_eq!(
        report.outcome("sess-regular-file"),
        Some(&LifecycleOutcome::Stopped)
    );
    assert!(socket_path.exists());
    assert_eq!(
        fs::read_to_string(&socket_path).expect("regular file readable"),
        "not a socket"
    );
    assert_eq!(harness.spawner.spawn_count(), 0);

    // Direct helper safety checks.
    assert!(!remove_stale_socket(Path::new("relative.sock")).expect("relative"));
    assert!(!remove_stale_socket(&socket_path).expect("non-socket"));
}

// ---------------------------------------------------------------------------
// Stop / restart
// ---------------------------------------------------------------------------

#[test]
fn stop_session_sets_desired_stopped_is_idempotent_and_sends_term() {
    let harness = Harness::new();
    harness.create_session("sess-stop");
    let manager = harness.manager();
    let (pid, _) = start_session(&harness, &manager, "sess-stop");
    harness.create_socket_file("sess-stop");
    harness.clock.advance(secs(5));

    let stopped = manager
        .stop_session("sess-stop", "operator request")
        .expect("stop");
    assert_eq!(stopped.state, SessionState::Stopped);
    assert_eq!(stopped.desired_state, DesiredState::Stopped);
    assert!(stopped.pid.is_none());
    assert!(stopped.process_start_id.is_none());
    assert_eq!(stopped.last_exit_code, Some(143));
    assert!(!harness.table.is_alive(pid));
    assert_eq!(harness.table.signals_for(pid), vec![ProcessSignal::Term]);
    assert!(!harness.socket_path("sess-stop").exists());
    assert_eq!(harness.count_events("sess-stop", "session.stopping"), 1);
    assert_eq!(harness.count_events("sess-stop", "session.stopped"), 1);
    assert!(harness
        .event_kinds_for("sess-stop")
        .contains(&"session.desired_state_changed".to_owned()));

    // Idempotent: no new signals, no second stopping/stopped event.
    let again = manager
        .stop_session("sess-stop", "again")
        .expect("stop again");
    assert_eq!(again.state, SessionState::Stopped);
    assert_eq!(harness.table.signals_for(pid), vec![ProcessSignal::Term]);
    assert_eq!(harness.count_events("sess-stop", "session.stopping"), 1);
    assert_eq!(harness.count_events("sess-stop", "session.stopped"), 1);

    // Supervising a desired-stopped session never spawns.
    let report = manager
        .supervise_once(harness.clock.get() + TimeDelta::seconds(60))
        .expect("supervise");
    assert_eq!(
        report.outcome("sess-stop"),
        Some(&LifecycleOutcome::Stopped)
    );
    assert_eq!(harness.spawner.spawn_count(), 1);
    harness.assert_no_secrets_in_events();
}

#[test]
fn stop_session_escalates_term_to_kill_after_bounded_wait() {
    let harness = Harness::new();
    harness.create_session("sess-kill");
    harness.spawner.set_term_exits(false);
    harness.spawner.set_kill_exits(true);
    let manager = harness.manager();
    let (pid, _) = start_session(&harness, &manager, "sess-kill");
    let t0 = harness.clock.get();

    let stopped = manager.stop_session("sess-kill", "escalate").expect("stop");
    assert_eq!(stopped.state, SessionState::Stopped);
    assert!(stopped.pid.is_none());
    assert_eq!(stopped.last_exit_code, Some(137));
    assert!(!harness.table.is_alive(pid));
    assert_eq!(
        harness.table.signals_for(pid),
        vec![ProcessSignal::Term, ProcessSignal::Kill]
    );
    let sleeps = harness.sleeper.total_sleeps();
    assert!(!sleeps.is_empty());
    assert!(sleeps
        .iter()
        .all(|duration| *duration == Duration::from_millis(100)));
    assert!(harness.clock.get() >= t0 + TimeDelta::milliseconds(200));
    assert!(!harness.socket_path("sess-kill").exists());
}

#[test]
fn stop_timeout_is_typed_then_supervise_retries_until_process_dies() {
    let harness = Harness::new();
    harness.create_session("sess-stubborn");
    harness.spawner.set_term_exits(false);
    harness.spawner.set_kill_exits(false);
    let manager = harness.manager();
    let (pid, _) = start_session(&harness, &manager, "sess-stubborn");

    let error = manager
        .stop_session("sess-stubborn", "stubborn")
        .expect_err("stop timeout");
    assert!(
        matches!(error, LifecycleError::StopTimeout { pid: error_pid, .. } if error_pid == pid)
    );
    let record = harness.record("sess-stubborn");
    assert_eq!(record.state, SessionState::Running);
    assert_eq!(record.desired_state, DesiredState::Stopped);
    assert_eq!(record.pid, Some(pid));
    assert!(harness.table.is_alive(pid));
    assert_eq!(
        harness.table.signals_for(pid),
        vec![ProcessSignal::Term, ProcessSignal::Kill]
    );

    // Allow the next SIGKILL to work; desired stopped supervision finishes stop.
    harness.table.set_kill_exits(pid, true);
    let report = manager
        .supervise_once(harness.clock.get())
        .expect("supervise");
    assert_eq!(
        report.outcome("sess-stubborn"),
        Some(&LifecycleOutcome::Stopped)
    );
    assert_eq!(harness.record("sess-stubborn").state, SessionState::Stopped);
    assert!(!harness.table.is_alive(pid));
}

#[test]
fn stop_never_signals_reused_pid_identity() {
    let harness = Harness::new();
    harness.create_session("sess-stop-reuse");
    let manager = harness.manager();
    let (pid, _) = start_session(&harness, &manager, "sess-stop-reuse");
    harness
        .table
        .replace_identity(pid, "boot-test:someone-else");
    harness.create_socket_file("sess-stop-reuse");

    let stopped = manager
        .stop_session("sess-stop-reuse", "operator")
        .expect("stop");
    assert_eq!(stopped.state, SessionState::Stopped);
    assert!(stopped.pid.is_none());
    assert!(stopped.last_exit_code.is_none());
    assert!(harness.table.signals_for(pid).is_empty());
    assert!(
        harness.table.is_alive(pid),
        "unrelated reused pid untouched"
    );
    assert!(!harness.socket_path("sess-stop-reuse").exists());
}

#[test]
fn restart_session_stops_then_respawns_and_resets_backoff() {
    let harness = Harness::new();
    harness.create_session("sess-restart");
    let manager = harness.manager();
    let (pid_first, _) = start_session(&harness, &manager, "sess-restart");
    harness.create_socket_file("sess-restart");

    let restarted = manager.restart_session("sess-restart").expect("restart");
    assert_eq!(restarted.state, SessionState::Running);
    assert_eq!(restarted.desired_state, DesiredState::Running);
    assert_eq!(restarted.restart_count, 0);
    assert!(restarted.next_restart_at.is_none());
    assert_eq!(harness.spawner.spawn_count(), 2);
    let pid_second = restarted.pid.expect("new pid");
    assert_ne!(pid_second, pid_first);
    assert!(!harness.table.is_alive(pid_first));
    assert!(harness.table.is_alive(pid_second));
    assert_eq!(
        harness.table.signals_for(pid_first),
        vec![ProcessSignal::Term]
    );
    let kinds = harness.event_kinds_for("sess-restart");
    assert!(kinds.contains(&"session.stopping".to_owned()));
    assert!(kinds.contains(&"session.stopped".to_owned()));
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| *kind == "session.starting")
            .count(),
        2
    );
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| *kind == "session.running")
            .count(),
        2
    );
    harness.assert_no_secrets_in_events();
}

#[test]
fn restart_session_from_failed_exhausted_and_stopped_states() {
    let harness = Harness::with_limits(2, 5, 3);
    let t0 = harness.clock.get();
    harness.create_session("sess-restart-failed");
    harness.create_session("sess-restart-stopped");
    let manager = harness.manager();

    // Build failed state with restart_count 2 and a future next_restart_at.
    harness
        .registry
        .mark_starting("sess-restart-failed", 9_100, Some("boot:old"), t0)
        .expect("mark starting");
    harness
        .registry
        .mark_failed(
            "sess-restart-failed",
            Some(1),
            "old crash",
            Some(t0 + TimeDelta::seconds(500)),
            t0,
        )
        .expect("mark failed 1");
    harness
        .registry
        .mark_starting("sess-restart-failed", 9_101, Some("boot:old2"), t0)
        .expect("mark starting 2");
    harness
        .registry
        .mark_failed(
            "sess-restart-failed",
            Some(2),
            "old crash 2",
            Some(t0 + TimeDelta::seconds(600)),
            t0,
        )
        .expect("mark failed 2");
    let before = harness.record("sess-restart-failed");
    assert_eq!(before.state, SessionState::Failed);
    assert_eq!(before.restart_count, 1);

    // Manually bump count to max (3) while failed with a future schedule.
    harness
        .registry
        .mark_starting("sess-restart-failed", 9_102, Some("boot:old3"), t0)
        .expect("mark starting 3");
    harness
        .registry
        .mark_failed(
            "sess-restart-failed",
            Some(3),
            "exhausted",
            Some(t0 + TimeDelta::seconds(700)),
            t0,
        )
        .expect("mark failed 3");
    assert_eq!(harness.record("sess-restart-failed").restart_count, 2);

    let restarted = manager
        .restart_session("sess-restart-failed")
        .expect("restart failed");
    assert_eq!(restarted.state, SessionState::Running);
    assert_eq!(restarted.desired_state, DesiredState::Running);
    assert_eq!(restarted.restart_count, 0);
    assert!(restarted.next_restart_at.is_none());
    assert!(restarted.last_error.is_none());
    let (pid, _) = harness
        .spawner
        .last_created("sess-restart-failed")
        .expect("spawned");
    assert_eq!(restarted.pid, Some(pid));
    assert!(harness.table.is_alive(pid));

    // Stopped session with desired stopped is started and desired running.
    harness
        .registry
        .set_desired_state("sess-restart-stopped", DesiredState::Stopped, t0)
        .expect("desired stopped");
    let restarted = manager
        .restart_session("sess-restart-stopped")
        .expect("restart stopped");
    assert_eq!(restarted.state, SessionState::Running);
    assert_eq!(restarted.desired_state, DesiredState::Running);
    assert_eq!(restarted.restart_count, 0);
    assert!(restarted.next_restart_at.is_none());
    let (pid, _) = harness
        .spawner
        .last_created("sess-restart-stopped")
        .expect("spawned");
    assert_eq!(restarted.pid, Some(pid));
}

// ---------------------------------------------------------------------------
// Reconcile mixed sessions / locks / logs
// ---------------------------------------------------------------------------

#[test]
fn reconcile_startup_mixed_sessions_adopts_starts_stops_schedules_and_skips() {
    let harness = Harness::with_limits(2, 5, 3);
    let t0 = harness.clock.get();
    let t1 = t0 + TimeDelta::seconds(1);

    // Healthy live running process -> adopted.
    harness.create_session("sess-adopt");
    let (pid_adopt, start_adopt) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-adopt", pid_adopt, Some(&start_adopt), t0)
        .expect("starting adopt");
    harness
        .registry
        .mark_running("sess-adopt", t0)
        .expect("running adopt");
    harness.create_socket_file("sess-adopt");

    // Dead running process -> crash failure + backoff schedule.
    harness.create_session("sess-crashed");
    let (pid_crashed, start_crashed) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-crashed", pid_crashed, Some(&start_crashed), t0)
        .expect("starting crashed");
    harness
        .registry
        .mark_running("sess-crashed", t0)
        .expect("running crashed");
    harness.table.crash(pid_crashed, 12);
    harness.create_socket_file("sess-crashed");

    // Missing (stopped, desired running) -> spawned now.
    harness.create_session("sess-missing");

    // Missing but config preflight error -> failed with no restart schedule.
    harness.create_session("sess-bad-config");
    harness
        .provider
        .set_error("sess-bad-config", "invalid portable config");

    // Failed with due next_restart_at -> restarted now (count increments).
    harness.create_session("sess-due");
    harness
        .registry
        .mark_starting("sess-due", 9_200, Some("boot:due"), t0)
        .expect("starting due");
    harness
        .registry
        .mark_failed("sess-due", Some(3), "old crash", Some(t1), t0)
        .expect("failed due");

    // Failed with future next_restart_at -> waits.
    harness.create_session("sess-future");
    harness
        .registry
        .mark_starting("sess-future", 9_201, Some("boot:future"), t0)
        .expect("starting future");
    harness
        .registry
        .mark_failed(
            "sess-future",
            Some(4),
            "old crash",
            Some(t1 + TimeDelta::seconds(60)),
            t0,
        )
        .expect("failed future");

    // Starting healthy live process -> adopted and marked running.
    harness.create_session("sess-starting-live");
    let (pid_start_live, start_live) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-starting-live", pid_start_live, Some(&start_live), t0)
        .expect("starting live");
    harness.create_socket_file("sess-starting-live");

    // Starting dead process with stale socket -> scheduled restart + cleanup.
    harness.create_session("sess-starting-dead");
    let (pid_start_dead, start_dead) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-starting-dead", pid_start_dead, Some(&start_dead), t0)
        .expect("starting dead");
    harness.table.crash(pid_start_dead, 5);
    harness.create_socket_file("sess-starting-dead");

    // Desired stopped active process -> stopped without spawn.
    harness.create_session("sess-stop");
    let (pid_stop, start_stop) = harness.table.allocate(true, true);
    harness
        .registry
        .mark_starting("sess-stop", pid_stop, Some(&start_stop), t0)
        .expect("starting stop");
    harness
        .registry
        .mark_running("sess-stop", t0)
        .expect("running stop");
    harness
        .registry
        .set_desired_state("sess-stop", DesiredState::Stopped, t0)
        .expect("desired stopped stop");
    harness.create_socket_file("sess-stop");

    // Trashed session -> ignored completely.
    harness.create_session("sess-trashed");
    let trash_path = harness.dir.path().join("trash").join("sess-trashed");
    harness
        .registry
        .trash_session("sess-trashed", &trash_path, t0)
        .expect("trash");

    let manager = harness.manager();
    let report = manager.reconcile_startup(t1).expect("reconcile");

    assert_eq!(
        report.outcome("sess-adopt"),
        Some(&LifecycleOutcome::Adopted { pid: pid_adopt })
    );
    assert_eq!(
        report.outcome("sess-crashed"),
        Some(&LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(2)
        })
    );
    let crashed = harness.record("sess-crashed");
    assert_eq!(crashed.state, SessionState::Failed);
    assert!(crashed.last_exit_code.is_none());
    assert!(crashed
        .last_error
        .as_deref()
        .is_some_and(|text| text.contains("exited unexpectedly")));
    assert!(!harness.socket_path("sess-crashed").exists());

    let missing_pid = harness
        .spawner
        .last_created("sess-missing")
        .expect("missing spawned")
        .0;
    assert_eq!(
        report.outcome("sess-missing"),
        Some(&LifecycleOutcome::Started { pid: missing_pid })
    );
    assert_eq!(harness.record("sess-missing").state, SessionState::Running);
    assert_eq!(harness.record("sess-missing").restart_count, 0);

    assert!(matches!(
        report.outcome("sess-bad-config"),
        Some(LifecycleOutcome::Failed { .. })
    ));
    let bad_config = harness.record("sess-bad-config");
    assert_eq!(bad_config.state, SessionState::Failed);
    assert!(bad_config.next_restart_at.is_none());
    assert_eq!(harness.spawner.spawn_count_for("sess-bad-config"), 0);

    let due_pid = harness
        .spawner
        .last_created("sess-due")
        .expect("due spawned")
        .0;
    assert_eq!(
        report.outcome("sess-due"),
        Some(&LifecycleOutcome::Restarted { pid: due_pid })
    );
    let due = harness.record("sess-due");
    assert_eq!(due.state, SessionState::Running);
    assert_eq!(due.restart_count, 1);
    assert!(due.next_restart_at.is_none());

    assert_eq!(
        report.outcome("sess-future"),
        Some(&LifecycleOutcome::WaitingRestart {
            next_restart_at: t1 + TimeDelta::seconds(60)
        })
    );
    assert_eq!(harness.record("sess-future").state, SessionState::Failed);
    assert_eq!(harness.spawner.spawn_count_for("sess-future"), 0);

    assert_eq!(
        report.outcome("sess-starting-live"),
        Some(&LifecycleOutcome::Adopted {
            pid: pid_start_live
        })
    );
    assert_eq!(
        harness.record("sess-starting-live").state,
        SessionState::Running
    );
    assert_eq!(
        harness.count_events("sess-starting-live", "session.adopted"),
        1
    );

    assert_eq!(
        report.outcome("sess-starting-dead"),
        Some(&LifecycleOutcome::RestartScheduled {
            next_restart_at: t1 + TimeDelta::seconds(2)
        })
    );
    let starting_dead = harness.record("sess-starting-dead");
    assert_eq!(starting_dead.state, SessionState::Failed);
    assert!(starting_dead.last_exit_code.is_none());
    assert!(!harness.socket_path("sess-starting-dead").exists());

    assert_eq!(
        report.outcome("sess-stop"),
        Some(&LifecycleOutcome::Stopped)
    );
    let stop = harness.record("sess-stop");
    assert_eq!(stop.state, SessionState::Stopped);
    assert_eq!(stop.desired_state, DesiredState::Stopped);
    assert!(!harness.table.is_alive(pid_stop));
    assert_eq!(
        harness.table.signals_for(pid_stop),
        vec![ProcessSignal::Term]
    );
    assert_eq!(harness.spawner.spawn_count_for("sess-stop"), 0);
    assert!(!harness.socket_path("sess-stop").exists());

    assert_eq!(report.outcome("sess-trashed"), None);
    assert_eq!(harness.record("sess-trashed").state, SessionState::Trashed);
    assert_eq!(harness.spawner.spawn_count_for("sess-trashed"), 0);

    // Only missing + due sessions were spawned in this reconcile cycle.
    assert_eq!(harness.spawner.spawn_count(), 2);
    assert!(harness.table.signals_for(pid_adopt).is_empty());
    assert!(harness.table.signals_for(pid_start_live).is_empty());
    assert_eq!(report.outcomes.len(), 9);
    harness.assert_no_secrets_in_events();
}

#[test]
fn per_session_lock_prevents_double_start_and_concurrent_lifecycle_ops() {
    let harness = Harness::new();
    harness.create_session("sess-active");
    harness.create_session("sess-locked");
    let manager = harness.manager();
    start_session(&harness, &manager, "sess-active");
    assert_eq!(harness.spawner.spawn_count(), 1);

    let error = manager
        .spawn_session("sess-active")
        .expect_err("double start rejected");
    assert!(matches!(
        error,
        LifecycleError::AlreadyActive {
            state: SessionState::Running,
            ..
        }
    ));
    assert_eq!(harness.spawner.spawn_count(), 1);

    let held = ResourceLock::acquire(
        &harness.config.locks_dir,
        &session_lock_resource("sess-locked"),
    )
    .expect("hold per-session lock");

    let error = manager
        .spawn_session("sess-locked")
        .expect_err("busy spawn");
    assert!(matches!(error, LifecycleError::Busy { .. }));
    let outcome = manager
        .check_session("sess-locked", harness.clock.get())
        .expect("check busy");
    assert_eq!(outcome, LifecycleOutcome::Busy);
    assert_eq!(harness.spawner.spawn_count(), 1);
    assert_eq!(harness.record("sess-locked").state, SessionState::Stopped);

    drop(held);
    let started = manager
        .spawn_session("sess-locked")
        .expect("spawn after unlock");
    assert_eq!(started.state, SessionState::Running);
    assert_eq!(harness.spawner.spawn_count(), 2);
}

#[test]
fn log_tail_and_log_file_are_bounded_utf8_safe_and_secret_free() {
    let mut harness = Harness::new();
    harness.config.log_tail_bytes = 256;
    harness.config.log_file_max_bytes = 512;
    harness.create_session("sess-log");
    let mut content = String::from("old-start\n");
    content.push_str(&"x".repeat(2_000));
    content.push_str("\nnewest-end\n");
    harness.spawner.set_log_content("sess-log", content);
    let manager = harness.manager();

    let record = manager.spawn_session("sess-log").expect("spawn");
    let tail = record.log_tail.clone().expect("log tail");
    assert!(tail.len() <= 256);
    assert!(tail.chars().count() <= MAX_LOG_TAIL_CHARS);
    assert!(tail.ends_with("\nnewest-end\n"));
    assert!(!tail.contains("old-start"));
    let file_len = fs::metadata(harness.log_path("sess-log"))
        .expect("log metadata")
        .len();
    assert!(file_len <= 512);

    // Unicode content must be trimmed on a valid boundary and stay bounded.
    let unicode_log = format!("{}END", "é".repeat(600));
    fs::write(harness.log_path("sess-log"), unicode_log).expect("write unicode log");
    let outcome = manager
        .check_session("sess-log", harness.clock.get() + TimeDelta::seconds(1))
        .expect("check");
    assert!(matches!(outcome, LifecycleOutcome::Healthy { .. }));
    let record = harness.record("sess-log");
    let tail = record.log_tail.clone().expect("updated tail");
    assert!(tail.len() <= 256);
    assert!(tail.chars().count() <= 256);
    assert!(tail.ends_with("END"));
    assert!(tail.contains('é'));
    let file_len = fs::metadata(harness.log_path("sess-log"))
        .expect("log metadata")
        .len();
    assert!(file_len <= 512);

    // Direct tail helpers.
    let excerpt = tail_excerpt("ab\0ééééé", 5);
    assert!(excerpt.len() <= 5);
    assert!(!excerpt.contains('\0'));
    assert!(tail_excerpt("abc", 0).is_empty());
    assert!(read_log_tail(Path::new("/nonexistent/glue/log/file"), 64).is_none());

    // No credential hash leaks into events, requests or records.
    assert!(!serde_json::to_string(&record).expect("json").contains(HASH));
    for request in harness.spawner.requests() {
        assert!(!format!("{request:?}").contains(HASH));
    }
    harness.assert_no_secrets_in_events();
}

// ---------------------------------------------------------------------------
// Config / real helpers
// ---------------------------------------------------------------------------

#[test]
fn lifecycle_config_defaults_and_backoff_formula() {
    let paths =
        glue_core::config::MeetingsPaths::from_state_dir(Path::new("/var/lib/glue/meetings"));
    let defaults = LifecycleConfig::from_meetings(None, &paths);
    assert_eq!(defaults.backoff_base_secs, 2);
    assert_eq!(defaults.backoff_max_secs, 300);
    assert_eq!(defaults.max_restart_attempts, 8);
    assert_eq!(defaults.health_check_interval_secs, 10);
    assert_eq!(defaults.log_tail_bytes, MAX_LOG_TAIL_BYTES);
    assert_eq!(defaults.backoff_delay(0), Duration::from_secs(2));
    assert_eq!(defaults.backoff_delay(1), Duration::from_secs(4));
    assert_eq!(defaults.backoff_delay(2), Duration::from_secs(8));
    assert_eq!(defaults.backoff_delay(7), Duration::from_secs(256));
    assert_eq!(defaults.backoff_delay(8), Duration::from_secs(300));
    assert_eq!(defaults.backoff_delay(100), Duration::from_secs(300));
    assert_eq!(defaults.backoff_delay(-5), Duration::from_secs(2));
    assert_eq!(defaults.logs_dir, Path::new("/var/lib/glue/meetings/logs"));
    assert_eq!(
        defaults.locks_dir,
        Path::new("/var/lib/glue/meetings/locks")
    );

    let meetings = MeetingsConfig {
        restart_backoff_base_secs: Some(3),
        restart_backoff_max_secs: Some(10),
        max_restart_attempts: Some(2),
        health_check_interval_secs: Some(15),
        ..Default::default()
    };
    let paths =
        glue_core::config::MeetingsPaths::from_state_dir(Path::new("/var/lib/glue/meetings"));
    let custom = LifecycleConfig::from_meetings(Some(&meetings), &paths);
    assert_eq!(custom.backoff_base_secs, 3);
    assert_eq!(custom.backoff_max_secs, 10);
    assert_eq!(custom.max_restart_attempts, 2);
    assert_eq!(custom.health_check_interval_secs, 15);
    assert_eq!(custom.backoff_delay(0), Duration::from_secs(3));
    assert_eq!(custom.backoff_delay(1), Duration::from_secs(6));
    assert_eq!(custom.backoff_delay(2), Duration::from_secs(10));
    assert_eq!(custom.backoff_delay(50), Duration::from_secs(10));
}

#[test]
fn real_process_identity_signal_and_fixed_argv_helpers() {
    let pid = i64::from(std::process::id());
    let boot_id = read_boot_id().expect("boot id readable");
    let start_id = read_process_start_id(pid).expect("own process start id");
    assert!(start_id.starts_with(&boot_id));
    assert!(start_id.contains(':'));

    let proc_table = ProcProcessTable;
    let identity = proc_table.identity(pid).expect("own process identity");
    assert_eq!(identity.pid, pid);
    assert_eq!(identity.start_id.as_deref(), Some(start_id.as_str()));
    assert!(proc_table.identity(0).is_none());
    assert!(proc_table.identity(-1).is_none());
    assert!(proc_table.identity(i64::MAX / 2).is_none());
    assert!(read_process_start_id(0).is_err());
    assert!(read_process_start_id(i64::MAX).is_err());
    // Pid 0 is rejected before any OS signal is sent.
    assert_eq!(
        proc_table.signal(0, ProcessSignal::Term),
        Err(ProcessError::NotFound { pid: 0 })
    );

    let spawner = CommandSessionSpawner::new("/usr/bin/glue");
    assert_eq!(spawner.program(), Path::new("/usr/bin/glue"));
    let request = SpawnRequest {
        session_id: "sess-argv".to_owned(),
        slug: "sess-argv".to_owned(),
        folder_path: PathBuf::from("/var/lib/glue/meetings/sessions/sess-argv"),
        socket_path: PathBuf::from("/run/glue/meetings/sess-argv.sock"),
        config_path: PathBuf::from("/run/glue/meetings/sess-argv.toml"),
        log_path: PathBuf::from("/var/lib/glue/meetings/logs/sess-argv.log"),
    };
    let argv = spawner.fixed_argv(&request);
    let expected: Vec<std::ffi::OsString> =
        meeting_command_argv("sess-argv", Path::new("/run/glue/meetings/sess-argv.toml"));
    assert_eq!(argv, expected);
    let rendered: Vec<String> = argv
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        rendered,
        vec![
            "meeting",
            "--session",
            "sess-argv",
            "--config",
            "/run/glue/meetings/sess-argv.toml"
        ]
    );

    // Closure config provider seam works and can fail preflight.
    let provider = ClosureConfigProvider::new(|session: &SessionRecord, _now| {
        if session.id == "bad" {
            Err(ConfigPrepError::new("closure config error"))
        } else {
            Ok(SessionLaunchConfig {
                config_path: PathBuf::from("/tmp/glue-closure-config.toml"),
            })
        }
    });
    let probe = UnixSocketHealthProbe::new();
    assert_eq!(probe.timeout(), Duration::from_secs(1));
    assert_eq!(
        UnixSocketHealthProbe::with_timeout(Duration::from_millis(250)).timeout(),
        Duration::from_millis(250)
    );
    assert_eq!(
        UnixSocketHealthProbe::default().timeout(),
        Duration::from_secs(1)
    );
    let harness = Harness::new();
    let record = harness.create_session("sess-closure");
    assert_eq!(
        provider
            .prepare(&record, ts(BASE_TIME))
            .expect("config")
            .config_path,
        Path::new("/tmp/glue-closure-config.toml")
    );
    let bad = harness.create_session("bad");
    assert!(matches!(
        provider.prepare(&bad, ts(BASE_TIME)),
        Err(ConfigPrepError { .. })
    ));

    // Default MeetingJsonConfigProvider requires meeting.json as a file.
    let provider = MeetingJsonConfigProvider;
    assert!(matches!(
        provider.prepare(&record, ts(BASE_TIME)),
        Err(ConfigPrepError { .. })
    ));
    fs::write(record.folder_path.join("meeting.json"), "{}").expect("write meeting.json");
    assert_eq!(
        provider
            .prepare(&record, ts(BASE_TIME))
            .expect("meeting.json preflight")
            .config_path,
        record.folder_path.join("meeting.json")
    );
}

#[test]
fn injection_traits_are_object_safe_and_compose() {
    let temp = tempdir().expect("tempdir");
    let table: Arc<dyn ProcessTable> = Arc::new(FakeProcessTable::new());
    let probe: Arc<dyn HealthProbe> = Arc::new(FakeProbe::new());
    let _spawner: Arc<dyn SessionSpawner> = Arc::new(FakeSpawner::new(FakeProcessTable::new()));
    let clock: Arc<dyn LifecycleClock> = Arc::new(FakeClock::new(ts(BASE_TIME)));
    let sleeper: Arc<dyn Sleeper> = Arc::new(FakeSleeper::new(FakeClock::new(ts(BASE_TIME))));
    let provider: Arc<dyn SessionConfigProvider> =
        Arc::new(TestConfigProvider::new(temp.path().to_path_buf()));
    assert!(table.identity(1).is_none());
    assert_eq!(
        probe.probe(&dummy_record()).expect("fake probe"),
        HealthStatus::healthy("dummy")
    );
    assert_eq!(clock.now(), ts(BASE_TIME));
    sleeper.sleep(Duration::from_millis(5));
    assert!(provider.prepare(&dummy_record(), ts(BASE_TIME)).is_ok());
}

fn dummy_record() -> SessionRecord {
    SessionRecord {
        id: "dummy".to_owned(),
        slug: "dummy".to_owned(),
        folder_path: PathBuf::from("/tmp/dummy"),
        socket_path: PathBuf::from("/tmp/dummy.sock"),
        state: SessionState::Stopped,
        desired_state: DesiredState::Stopped,
        pid: None,
        process_start_id: None,
        started_at: None,
        last_health_at: None,
        last_exit_code: None,
        last_error: None,
        log_tail: None,
        restart_count: 0,
        next_restart_at: None,
        display_name: None,
        meeting_tags: vec!["dummy".to_owned()],
        created_at: ts(BASE_TIME),
        updated_at: ts(BASE_TIME),
        trashed_at: None,
        trash_path: None,
    }
}
