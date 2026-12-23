//! Supervisor session process lifecycle, adoption and bounded backoff (S7-06).
//!
//! [`LifecycleManager`] owns spawning, health checking, stopping, restarting,
//! crash detection and startup reconciliation for the sessions stored in a
//! [`SupervisorRegistry`]. It is deliberately synchronous and injectable:
//! process spawning ([`SessionSpawner`] / [`ManagedProcess`]), process identity
//! inspection and signalling ([`ProcessTable`]), health probes
//! ([`HealthProbe`]), config preflight ([`SessionConfigProvider`]), time
//! ([`LifecycleClock`]) and sleeps ([`Sleeper`]) are all traits. Tests drive
//! whole restart/backoff sequences without real processes, sockets or waits.
//!
//! # Process identity
//!
//! A child process is identified by its PID plus [`ProcessIdentity::start_id`]:
//! `<boot_id>:<starttime>` read from `/proc/sys/kernel/random/boot_id` and
//! field 22 of `/proc/<pid>/stat`. [`ProcProcessTable`] treats missing, zombie
//! and unreadable `/proc` entries as dead. Before adopting or signalling a
//! recorded process the manager compares the current identity with the
//! persisted `process_start_id`; a PID reuse (identity mismatch), a missing
//! start id or an unreadable `/proc` entry is never signalled. When a process
//! is dead or not ours its stale socket (and only a Unix socket file) may be
//! removed by [`remove_stale_socket`].
//!
//! # State and restart rules
//!
//! * `spawn_session` validates desired state, trashed state and config
//!   preflight before spawning. Preflight config errors persist the session as
//!   `failed` with no `next_restart_at` (visible failure, no restart loop).
//!   Spawner/early-exit/health failures stop and reap any child, persist
//!   `failed` and schedule a bounded exponential retry when attempts remain.
//! * `stop_session` sets desired state `stopped`, then stops an identity-matched
//!   process with SIGTERM, waits `stop_timeout`, escalates to SIGKILL if
//!   needed, removes the stale socket and marks `stopped`. It is idempotent
//!   for already stopped sessions.
//! * `restart_session` stops any active process, clears persisted backoff and
//!   `restart_count`, sets desired state `running` and spawns a fresh attempt.
//! * `check_session` / `supervise_once` / `reconcile_startup` adopt healthy
//!   live processes whose identity and health probe both match, stop undesired
//!   sessions, detect crashed/unhealthy/early-exit processes, clean stale
//!   sockets, and restart missing/crashed sessions only when due
//!   (`now >= next_restart_at`). Backoff is deterministic:
//!   `min(backoff_max, backoff_base * 2^restart_count)` seconds (no jitter).
//!   At `max_restart_attempts` the session stays `failed` with no further
//!   automatic restarts.
//! * Running session processes are not tied to the manager's lifetime: a new
//!   manager constructed over the same registry adopts live healthy processes.
//!   Dropping a manager never kills a running session.
//!
//! All registry transitions emit supervisor events; lifecycle additionally
//! appends `session.adopted` and `session.restart_scheduled`, and a bounded
//! `session.stopping` hint for auditability. Event payloads never include
//! credential hashes, config contents or log tails. Log capture is bounded:
//! each session logs to `<logs_dir>/<id>.log`, the supervisor trims files over
//! `log_file_max_bytes` keeping the newest bytes and stores at most
//! `log_tail_bytes` (capped by [`crate::supervisor::models::MAX_LOG_TAIL_BYTES`])
//! of the newest UTF-8-safe log tail in the registry.
//!
//! # Integration seams
//!
//! * S7-11 supplies the session config/command provider and session process
//!   entry point. The real [`CommandSessionSpawner`] runs fixed argv
//!   `program meeting --session <id> --config <path>` with `stdin` nulled and
//!   no shell. [`MeetingJsonConfigProvider`] is a minimal preflight provider
//!   that requires `<folder>/meeting.json`; callers may inject any
//!   [`SessionConfigProvider`].
//! * S7-07 calls [`LifecycleManager::stop_session`] before moving a folder to
//!   trash, then updates the registry with `trash_session`.
//! * S7-08 drives `reconcile_startup` at service startup and `supervise_once`
//!   on `health_check_interval_secs` (the interval is exposed in
//!   [`LifecycleConfig`]).

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use glue_core::config::{
    Config, MeetingsConfig, MeetingsPaths, DEFAULT_HEALTH_CHECK_INTERVAL_SECS,
    DEFAULT_MAX_RESTART_ATTEMPTS, DEFAULT_RESTART_BACKOFF_BASE_SECS,
    DEFAULT_RESTART_BACKOFF_MAX_SECS,
};
use glue_core::events::{NewEvent, Severity};
use glue_core::lock::{LockError, ResourceLock};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use thiserror::Error;

use super::models::{
    bound_text, validate_absolute_path, DesiredState, ModelError, SessionRecord, SessionState,
    MAX_ERROR_BYTES, MAX_LOG_TAIL_BYTES,
};
use super::registry::{RegistryError, SupervisorRegistry, SUPERVISOR_SOURCE};

/// Default time to wait for a newly spawned session to answer its health
/// probe before treating startup as failed.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Default poll interval while waiting for startup health.
pub const DEFAULT_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Default time to wait after SIGTERM before escalating to SIGKILL.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Default poll interval while waiting for a stopping process to exit.
pub const DEFAULT_STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Default ceiling for a captured session log file (1 MiB).
pub const DEFAULT_LOG_FILE_MAX_BYTES: u64 = 1024 * 1024;
/// Maximum number of characters stored in a cached log tail. Byte bounds also
/// apply; see [`MAX_LOG_TAIL_BYTES`].
pub const MAX_LOG_TAIL_CHARS: usize = MAX_LOG_TAIL_BYTES;
/// Linux boot id path used in process identity tokens.
pub const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";
/// Maximum bytes read from a health probe HTTP response.
const MAX_HEALTH_RESPONSE_BYTES: usize = 4096;
/// Maximum bounded stop/startup wait iterations regardless of clock behavior.
const MAX_WAIT_ITERATIONS: usize = 1_000_000;

/// Typed lifecycle errors (never contain credential hashes or config contents).
#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error(transparent)]
    Registry(#[from] RegistryError),

    #[error(transparent)]
    Lock(#[from] LockError),

    #[error(transparent)]
    Process(#[from] ProcessError),

    #[error(transparent)]
    Model(#[from] ModelError),

    #[error("session {id} not found")]
    SessionNotFound { id: String },

    #[error("session {id} is trashed")]
    SessionTrashed { id: String },

    #[error("session {id} is desired stopped")]
    DesiredStopped { id: String },

    #[error("session {id} is already {state}")]
    AlreadyActive { id: String, state: SessionState },

    #[error("session {id} is busy (lifecycle operation already in progress)")]
    Busy { id: String },

    #[error("session {id} configuration error: {message}")]
    ConfigError { id: String, message: String },

    #[error("session {id} spawn failed: {message}")]
    SpawnFailed { id: String, message: String },

    #[error("session {id} health check failed: {message}")]
    HealthCheckFailed { id: String, message: String },

    #[error("session {id} process {pid} did not exit after SIGKILL")]
    StopTimeout { id: String, pid: i64 },

    #[error("session {id} is in unexpected state {state}")]
    UnexpectedState { id: String, state: SessionState },

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Error returned by a [`SessionConfigProvider`] preflight. Messages should
/// describe the failure without echoing credential values or config contents.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ConfigPrepError {
    pub message: String,
}

impl ConfigPrepError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Error returned by a [`SessionSpawner`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct SpawnError {
    pub message: String,
}

impl SpawnError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Error returned by a [`HealthProbe`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ProbeError {
    pub message: String,
}

impl ProbeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Errors from process identity inspection, waiting or signalling.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProcessError {
    #[error("process {pid} not found")]
    NotFound { pid: i64 },

    #[error("process wait failed: {message}")]
    Wait { message: String },

    #[error("process error: {message}")]
    Other { message: String },
}

impl ProcessError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::Other {
            message: message.into(),
        }
    }

    pub fn wait(message: impl Into<String>) -> Self {
        Self::Wait {
            message: message.into(),
        }
    }
}

/// Signals the supervisor may send to a verified session process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessSignal {
    Term,
    Kill,
}

impl fmt::Display for ProcessSignal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Term => "SIGTERM",
            Self::Kill => "SIGKILL",
        })
    }
}

/// Current identity of a live OS process. `start_id` is
/// `<boot_id>:<starttime>` when available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: i64,
    pub start_id: Option<String>,
}

impl ProcessIdentity {
    pub fn new(pid: i64, start_id: Option<String>) -> Self {
        Self { pid, start_id }
    }
}

/// Process exit information.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ProcessExit {
    pub const fn from_code(code: i32) -> Self {
        Self {
            code: Some(code),
            signal: None,
        }
    }

    /// Process exit code, mapping a terminating signal to `128 + signal`.
    pub fn exit_code(&self) -> Option<i32> {
        self.code.or_else(|| self.signal.map(|signal| 128 + signal))
    }

    #[cfg(unix)]
    fn from_status(status: &std::process::ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt;
        Self {
            code: status.code(),
            signal: status.signal(),
        }
    }
}

/// Clock seam used for lifecycle timestamps, startup deadlines and stop
/// deadlines.
pub trait LifecycleClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// Real UTC wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl LifecycleClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::<Utc>::from(std::time::SystemTime::now())
    }
}

/// Sleep seam used for bounded waits. Tests inject a sleeper that advances a
/// fake clock instead of waiting.
pub trait Sleeper: Send + Sync {
    fn sleep(&self, duration: Duration);
}

/// Real thread sleeper.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemSleeper;

impl Sleeper for SystemSleeper {
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Process identity/signal table. [`ProcProcessTable`] is the real Linux
/// implementation; tests inject fakes.
pub trait ProcessTable: Send + Sync {
    /// Returns the current identity for `pid` when it is alive, or `None` when
    /// missing/zombie/unreadable.
    fn identity(&self, pid: i64) -> Option<ProcessIdentity>;

    /// Sends a signal to `pid`. Implementations report [`ProcessError::NotFound`]
    /// when no such process exists.
    fn signal(&self, pid: i64, signal: ProcessSignal) -> Result<(), ProcessError>;
}

/// Real `/proc` based process table and `kill(2)` signal sender.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcProcessTable;

impl ProcessTable for ProcProcessTable {
    fn identity(&self, pid: i64) -> Option<ProcessIdentity> {
        if pid <= 0 {
            return None;
        }
        let (state, starttime) = read_proc_stat(pid).ok()?;
        if matches!(state, 'Z' | 'X' | 'x') {
            return None;
        }
        let boot_id = fs::read_to_string(BOOT_ID_PATH).ok()?;
        let boot_id = boot_id.trim();
        if boot_id.is_empty() {
            return None;
        }
        Some(ProcessIdentity {
            pid,
            start_id: Some(format!("{boot_id}:{starttime}")),
        })
    }

    fn signal(&self, pid: i64, signal: ProcessSignal) -> Result<(), ProcessError> {
        let raw_pid = i32::try_from(pid).map_err(|_| ProcessError::NotFound { pid })?;
        let pid_value = Pid::from_raw(raw_pid).ok_or(ProcessError::NotFound { pid })?;
        let os_signal = match signal {
            ProcessSignal::Term => Signal::TERM,
            ProcessSignal::Kill => Signal::KILL,
        };
        match kill_process(pid_value, os_signal) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::SRCH) => Err(ProcessError::NotFound { pid }),
            Err(error) => Err(ProcessError::new(format!(
                "failed to send {signal} to pid {pid}: {error}"
            ))),
        }
    }
}

/// Reads field 22 (`starttime`) and field 3 (state) from `/proc/<pid>/stat`.
fn read_proc_stat(pid: i64) -> std::io::Result<(char, u64)> {
    if pid <= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pid must be positive",
        ));
    }
    let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let after_comm = text
        .rfind(')')
        .map(|index| &text[index + 1..])
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed stat"))?;
    let mut fields = after_comm.split_whitespace();
    let state = fields
        .next()
        .and_then(|value| value.chars().next())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing state"))?;
    // After consuming field 3 (state), field 22 (starttime) is index 18.
    let starttime = fields
        .nth(18)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing starttime"))?
        .parse::<u64>()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok((state, starttime))
}

/// Reads the kernel boot id used to make `/proc` start times boot-unique.
pub fn read_boot_id() -> std::io::Result<String> {
    let raw = fs::read_to_string(BOOT_ID_PATH)?;
    let boot_id = raw.trim();
    if boot_id.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "boot id is empty",
        ));
    }
    Ok(boot_id.to_owned())
}

/// Reads a process start identity token `<boot_id>:<starttime>` from `/proc`.
pub fn read_process_start_id(pid: i64) -> std::io::Result<String> {
    let (state, starttime) = read_proc_stat(pid)?;
    if matches!(state, 'Z' | 'X' | 'x') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "process is not alive",
        ));
    }
    let boot_id = read_boot_id()?;
    Ok(format!("{boot_id}:{starttime}"))
}

/// Request passed to a [`SessionSpawner`]. Contains no credentials or config
/// contents; only paths and immutable session identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub session_id: String,
    pub slug: String,
    pub folder_path: PathBuf,
    pub socket_path: PathBuf,
    pub config_path: PathBuf,
    pub log_path: PathBuf,
}

/// Fixed argv for the real session command (no shell interpretation):
/// `meeting --session <id> --config <path>`.
pub fn meeting_command_argv(session_id: &str, config_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("meeting"),
        OsString::from("--session"),
        OsString::from(session_id),
        OsString::from("--config"),
        config_path.as_os_str().to_os_string(),
    ]
}

/// A spawned session process handle.
pub trait ManagedProcess: Send + Sync {
    fn pid(&self) -> i64;

    fn process_start_id(&self) -> Option<String>;

    /// Non-blocking wait; returns `Some(exit)` once the process has exited.
    fn try_wait(&self) -> Result<Option<ProcessExit>, ProcessError>;

    /// Optional path where stdout/stderr are captured.
    fn log_path(&self) -> Option<PathBuf> {
        None
    }
}

/// Spawns one session process.
pub trait SessionSpawner: Send + Sync {
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn ManagedProcess>, SpawnError>;
}

/// Real fixed-argv `Command` spawner. stdout and stderr are captured to
/// `request.log_path` (truncated per spawn); stdin is null.
#[derive(Debug, Clone)]
pub struct CommandSessionSpawner {
    program: PathBuf,
}

impl CommandSessionSpawner {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Fixed argv appended after the program path.
    pub fn fixed_argv(&self, request: &SpawnRequest) -> Vec<OsString> {
        meeting_command_argv(&request.session_id, &request.config_path)
    }
}

impl Default for CommandSessionSpawner {
    fn default() -> Self {
        Self::new("glue")
    }
}

impl SessionSpawner for CommandSessionSpawner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn ManagedProcess>, SpawnError> {
        if let Some(parent) = request.log_path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                SpawnError::new(format!("failed to create log directory: {error}"))
            })?;
        }
        let log_file = File::create(&request.log_path)
            .map_err(|error| SpawnError::new(format!("failed to create log file: {error}")))?;
        let stderr_file = log_file
            .try_clone()
            .map_err(|error| SpawnError::new(format!("failed to clone log handle: {error}")))?;
        let mut child = Command::new(&self.program);
        child
            .args(self.fixed_argv(request))
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file));
        let mut child = child.spawn().map_err(|error| {
            SpawnError::new(format!(
                "failed to execute {}: {error}",
                self.program.display()
            ))
        })?;
        let pid = i64::from(child.id());
        let start_id = match read_process_start_id(pid) {
            Ok(start_id) => start_id,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SpawnError::new(format!(
                    "failed to read spawned process identity: {error}"
                )));
            }
        };
        Ok(Box::new(ChildProcess {
            pid,
            start_id: Some(start_id),
            log_path: Some(request.log_path.clone()),
            child: Mutex::new(ChildState { child, exit: None }),
        }))
    }
}

struct ChildState {
    child: Child,
    exit: Option<ProcessExit>,
}

struct ChildProcess {
    pid: i64,
    start_id: Option<String>,
    log_path: Option<PathBuf>,
    child: Mutex<ChildState>,
}

impl ManagedProcess for ChildProcess {
    fn pid(&self) -> i64 {
        self.pid
    }

    fn process_start_id(&self) -> Option<String> {
        self.start_id.clone()
    }

    fn try_wait(&self) -> Result<Option<ProcessExit>, ProcessError> {
        let mut state = lock(&self.child);
        if let Some(exit) = state.exit {
            return Ok(Some(exit));
        }
        match state.child.try_wait() {
            Ok(Some(status)) => {
                let exit = ProcessExit::from_status(&status);
                state.exit = Some(exit);
                Ok(Some(exit))
            }
            Ok(None) => Ok(None),
            Err(error) => Err(ProcessError::wait(error.to_string())),
        }
    }

    fn log_path(&self) -> Option<PathBuf> {
        self.log_path.clone()
    }
}

/// Health status returned by a [`HealthProbe`]. Adoption/startup requires
/// `healthy == true` and `session_id == Some(record.id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthStatus {
    pub session_id: Option<String>,
    pub healthy: bool,
}

impl HealthStatus {
    pub fn healthy(session_id: impl Into<String>) -> Self {
        Self {
            session_id: Some(session_id.into()),
            healthy: true,
        }
    }
}

/// Session health/identity probe seam.
pub trait HealthProbe: Send + Sync {
    fn probe(&self, session: &SessionRecord) -> Result<HealthStatus, ProbeError>;
}

/// Real Unix-socket health probe. It sends
/// `GET /internal/v1/health` with `Connection: close`, reads a bounded
/// response and expects HTTP 200 with a JSON object containing `session_id`
/// and optional `process_healthy`/`healthy` (defaults to true).
/// `process_healthy` takes precedence when present so a live session process
/// with degraded domain health (for example a migrated historical sync
/// warning) is not killed and restarted indefinitely.
#[derive(Debug, Clone)]
pub struct UnixSocketHealthProbe {
    timeout: Duration,
}

impl UnixSocketHealthProbe {
    pub fn new() -> Self {
        Self {
            timeout: Duration::from_secs(1),
        }
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self { timeout }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

impl Default for UnixSocketHealthProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl HealthProbe for UnixSocketHealthProbe {
    fn probe(&self, session: &SessionRecord) -> Result<HealthStatus, ProbeError> {
        let mut stream = UnixStream::connect(&session.socket_path)
            .map_err(|error| ProbeError::new(format!("health socket connect failed: {error}")))?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|error| {
                ProbeError::new(format!("health read timeout setup failed: {error}"))
            })?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|error| {
                ProbeError::new(format!("health write timeout setup failed: {error}"))
            })?;
        let request =
            b"GET /internal/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        stream
            .write_all(request)
            .map_err(|error| ProbeError::new(format!("health request failed: {error}")))?;
        let mut response = Vec::new();
        stream
            .take(MAX_HEALTH_RESPONSE_BYTES as u64)
            .read_to_end(&mut response)
            .map_err(|error| ProbeError::new(format!("health response failed: {error}")))?;
        parse_health_response(&response)
    }
}

fn parse_health_response(response: &[u8]) -> Result<HealthStatus, ProbeError> {
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| ProbeError::new("malformed health response: missing header separator"))?;
    let head = std::str::from_utf8(&response[..split])
        .map_err(|_| ProbeError::new("malformed health response headers"))?;
    let status_line = head.lines().next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let code = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") || code != "200" {
        return Err(ProbeError::new(format!(
            "unexpected health response status {code:?}"
        )));
    }
    let body = std::str::from_utf8(&response[split + 4..])
        .map_err(|_| ProbeError::new("health response body is not UTF-8"))?;
    let value: Value = serde_json::from_str(body)
        .map_err(|error| ProbeError::new(format!("invalid health JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| ProbeError::new("health JSON is not an object"))?;
    let session_id = match object.get("session_id") {
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return Err(ProbeError::new("health session_id is not a string")),
        None => None,
    };
    let healthy = match object.get("process_healthy") {
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(ProbeError::new("process_healthy flag is not a boolean")),
        None => match object.get("healthy") {
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(ProbeError::new("health flag is not a boolean")),
            None => true,
        },
    };
    Ok(HealthStatus {
        session_id,
        healthy,
    })
}

/// Configuration supplied by a [`SessionConfigProvider`] before spawning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLaunchConfig {
    pub config_path: PathBuf,
}

/// Config preflight seam (S7-11 generates runtime configs). Returning an error
/// persists the session as `failed` with no restart loop and spawns nothing.
pub trait SessionConfigProvider: Send + Sync {
    fn prepare(
        &self,
        session: &SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<SessionLaunchConfig, ConfigPrepError>;
}

/// Minimal provider that requires an existing `<folder>/meeting.json` file.
#[derive(Debug, Default, Clone, Copy)]
pub struct MeetingJsonConfigProvider;

impl SessionConfigProvider for MeetingJsonConfigProvider {
    fn prepare(
        &self,
        session: &SessionRecord,
        _now: DateTime<Utc>,
    ) -> Result<SessionLaunchConfig, ConfigPrepError> {
        let config_path = session.folder_path.join("meeting.json");
        match fs::metadata(&config_path) {
            Ok(metadata) if metadata.is_file() => Ok(SessionLaunchConfig { config_path }),
            _ => Err(ConfigPrepError::new(
                "meeting.json is missing or not a regular file",
            )),
        }
    }
}

/// Closure-backed config provider helpful for tests and role composition.
pub struct ClosureConfigProvider<F> {
    prepare: F,
}

impl<F> ClosureConfigProvider<F> {
    pub fn new(prepare: F) -> Self {
        Self { prepare }
    }
}

impl<F> SessionConfigProvider for ClosureConfigProvider<F>
where
    F: Fn(&SessionRecord, DateTime<Utc>) -> Result<SessionLaunchConfig, ConfigPrepError>
        + Send
        + Sync,
{
    fn prepare(
        &self,
        session: &SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<SessionLaunchConfig, ConfigPrepError> {
        (self.prepare)(session, now)
    }
}

/// Resolved lifecycle configuration. Paths come from [`MeetingsPaths`];
/// backoff/limits come from `[meetings]` config with documented defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleConfig {
    pub sessions_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub locks_dir: PathBuf,
    pub backoff_base_secs: u64,
    pub backoff_max_secs: u64,
    pub max_restart_attempts: u32,
    /// Health check interval hint for the supervisor loop (S7-08).
    pub health_check_interval_secs: u64,
    pub startup_timeout: Duration,
    pub health_poll_interval: Duration,
    pub stop_timeout: Duration,
    pub stop_poll_interval: Duration,
    pub log_tail_bytes: usize,
    pub log_file_max_bytes: u64,
}

impl LifecycleConfig {
    /// Resolves lifecycle settings from a full role config.
    pub fn from_config(config: &Config) -> Self {
        let paths = MeetingsPaths::from_config(config);
        Self::from_meetings(config.meetings.as_ref(), &paths)
    }

    /// Resolves lifecycle settings from `[meetings]` overrides and resolved
    /// canonical paths. Invalid zero values are normalized defensively because
    /// config validation normally rejects them first.
    pub fn from_meetings(meetings: Option<&MeetingsConfig>, paths: &MeetingsPaths) -> Self {
        let meetings = meetings.cloned().unwrap_or_default();
        let backoff_base_secs = meetings
            .restart_backoff_base_secs
            .unwrap_or(DEFAULT_RESTART_BACKOFF_BASE_SECS)
            .max(1);
        let backoff_max_secs = meetings
            .restart_backoff_max_secs
            .unwrap_or(DEFAULT_RESTART_BACKOFF_MAX_SECS)
            .max(backoff_base_secs);
        let max_restart_attempts = meetings
            .max_restart_attempts
            .unwrap_or(DEFAULT_MAX_RESTART_ATTEMPTS)
            .max(1);
        let health_check_interval_secs = meetings
            .health_check_interval_secs
            .unwrap_or(DEFAULT_HEALTH_CHECK_INTERVAL_SECS)
            .max(1);
        Self {
            sessions_dir: paths.sessions_dir.clone(),
            logs_dir: paths.logs_dir.clone(),
            locks_dir: paths.locks_dir.clone(),
            backoff_base_secs,
            backoff_max_secs,
            max_restart_attempts,
            health_check_interval_secs,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            health_poll_interval: DEFAULT_HEALTH_POLL_INTERVAL,
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            stop_poll_interval: DEFAULT_STOP_POLL_INTERVAL,
            log_tail_bytes: MAX_LOG_TAIL_BYTES,
            log_file_max_bytes: DEFAULT_LOG_FILE_MAX_BYTES,
        }
    }

    /// Default layout under `state_dir`.
    pub fn for_state_dir(state_dir: impl AsRef<Path>) -> Self {
        Self::from_meetings(None, &MeetingsPaths::from_state_dir(state_dir.as_ref()))
    }

    /// Deterministic bounded exponential backoff:
    /// `min(backoff_max, backoff_base * 2^restart_count)` seconds, no jitter.
    pub fn backoff_delay(&self, restart_count: i64) -> Duration {
        let base = self.backoff_base_secs.max(1);
        let ceiling = self.backoff_max_secs.max(base);
        let exponent = u32::try_from(restart_count.max(0))
            .unwrap_or(u32::MAX)
            .min(62);
        let factor = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
        let seconds = base.saturating_mul(factor).min(ceiling);
        Duration::from_secs(seconds)
    }
}

/// Outcome of checking or reconciling one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleOutcome {
    Busy,
    Trashed,
    Stopped,
    Healthy { pid: i64 },
    Adopted { pid: i64 },
    Started { pid: i64 },
    Restarted { pid: i64 },
    WaitingStartup { pid: i64 },
    RestartScheduled { next_restart_at: DateTime<Utc> },
    WaitingRestart { next_restart_at: DateTime<Utc> },
    Failed { error: Option<String> },
}

/// One per-session entry in a supervise/reconcile report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOutcome {
    pub session_id: String,
    pub outcome: LifecycleOutcome,
}

/// Result of `supervise_once` / `reconcile_startup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleReport {
    pub now: DateTime<Utc>,
    pub outcomes: Vec<SessionOutcome>,
}

impl LifecycleReport {
    pub fn outcome(&self, session_id: &str) -> Option<&LifecycleOutcome> {
        self.outcomes
            .iter()
            .find(|entry| entry.session_id == session_id)
            .map(|entry| &entry.outcome)
    }
}

pub type SuperviseReport = LifecycleReport;
pub type ReconcileReport = LifecycleReport;

/// Stable per-session lock resource name used under `locks_dir`.
pub fn session_lock_resource(session_id: &str) -> String {
    format!("session:{session_id}")
}

/// Supervisor session lifecycle manager.
pub struct LifecycleManager {
    registry: SupervisorRegistry,
    config: LifecycleConfig,
    spawner: Arc<dyn SessionSpawner>,
    probe: Arc<dyn HealthProbe>,
    process_table: Arc<dyn ProcessTable>,
    clock: Arc<dyn LifecycleClock>,
    sleeper: Arc<dyn Sleeper>,
    config_provider: Arc<dyn SessionConfigProvider>,
    processes: Mutex<HashMap<String, Box<dyn ManagedProcess>>>,
    adopted: Mutex<HashSet<String>>,
}

impl LifecycleManager {
    /// Builds a manager with real `/proc` process inspection, system clock,
    /// system sleeper and [`MeetingJsonConfigProvider`] defaults. Tests and
    /// composition override these with the `with_*` builder methods.
    pub fn new(
        registry: SupervisorRegistry,
        config: LifecycleConfig,
        spawner: Arc<dyn SessionSpawner>,
        probe: Arc<dyn HealthProbe>,
    ) -> Self {
        Self {
            registry,
            config,
            spawner,
            probe,
            process_table: Arc::new(ProcProcessTable),
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(SystemSleeper),
            config_provider: Arc::new(MeetingJsonConfigProvider),
            processes: Mutex::new(HashMap::new()),
            adopted: Mutex::new(HashSet::new()),
        }
    }

    pub fn with_process_table(mut self, process_table: Arc<dyn ProcessTable>) -> Self {
        self.process_table = process_table;
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn LifecycleClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    pub fn with_config_provider(mut self, config_provider: Arc<dyn SessionConfigProvider>) -> Self {
        self.config_provider = config_provider;
        self
    }

    /// Config provider used for spawn preflight (injectable for tests).
    pub fn config_provider(&self) -> Arc<dyn SessionConfigProvider> {
        Arc::clone(&self.config_provider)
    }

    pub fn registry(&self) -> &SupervisorRegistry {
        &self.registry
    }

    pub fn config(&self) -> &LifecycleConfig {
        &self.config
    }

    /// Spawns a session once using the injected clock as `now`.
    ///
    /// The per-session lock is held for the whole attempt. Config preflight
    /// errors mark the session `failed` with no restart schedule; spawner,
    /// early-exit and health failures stop/reap any child and persist `failed`
    /// with a bounded retry schedule when attempts remain.
    pub fn spawn_session(&self, id: &str) -> Result<SessionRecord, LifecycleError> {
        let _lock = self.acquire_session_lock(id)?;
        let now = self.clock.now();
        self.spawn_session_locked(id, now)
    }

    /// Stops a session: sets desired state `stopped`, escalates SIGTERM to
    /// SIGKILL only for an identity-matched process, cleans the stale socket
    /// and marks the row `stopped`. Idempotent when already stopped.
    pub fn stop_session(&self, id: &str, reason: &str) -> Result<SessionRecord, LifecycleError> {
        let _lock = self.acquire_session_lock(id)?;
        let now = self.clock.now();
        let record = self.require_session(id)?;
        if record.is_trashed() {
            return Err(LifecycleError::SessionTrashed { id: id.to_owned() });
        }
        if record.desired_state != DesiredState::Stopped {
            self.registry
                .set_desired_state(id, DesiredState::Stopped, now)?;
        }
        let record = self.require_session(id)?;
        match record.state {
            SessionState::Stopped => {
                self.cleanup_socket_locked(&record.socket_path)?;
                Ok(record)
            }
            SessionState::Failed => {
                self.cleanup_socket_locked(&record.socket_path)?;
                let _ = self.refresh_log_tail_for(&record, None, now);
                let stopped = self.registry.mark_stopped(id, record.last_exit_code, now)?;
                self.mark_not_adopted(id);
                Ok(stopped)
            }
            SessionState::Starting | SessionState::Running => {
                self.stop_record_locked(&record, now, reason)
            }
            SessionState::Trashed => Err(LifecycleError::SessionTrashed { id: id.to_owned() }),
        }
    }

    /// Stops any active process, resets backoff/restart count, sets desired
    /// state `running` and spawns a fresh attempt under one session lock.
    pub fn restart_session(&self, id: &str) -> Result<SessionRecord, LifecycleError> {
        let _lock = self.acquire_session_lock(id)?;
        let now = self.clock.now();
        let record = self.require_session(id)?;
        if record.is_trashed() {
            return Err(LifecycleError::SessionTrashed { id: id.to_owned() });
        }
        if record.state == SessionState::Starting || record.state == SessionState::Running {
            if record.desired_state != DesiredState::Stopped {
                self.registry
                    .set_desired_state(id, DesiredState::Stopped, now)?;
            }
            let record = self.require_session(id)?;
            self.stop_record_locked(&record, now, "restart")?;
        } else if record.state == SessionState::Failed {
            if record.desired_state != DesiredState::Stopped {
                self.registry
                    .set_desired_state(id, DesiredState::Stopped, now)?;
            }
            let record = self.require_session(id)?;
            self.cleanup_socket_locked(&record.socket_path)?;
            let _ = self.refresh_log_tail_for(&record, None, now);
            let _ = self.registry.mark_stopped(id, record.last_exit_code, now)?;
            self.mark_not_adopted(id);
        } else if record.state == SessionState::Trashed {
            return Err(LifecycleError::SessionTrashed { id: id.to_owned() });
        }
        let record = self.require_session(id)?;
        if record.state != SessionState::Stopped {
            return Err(LifecycleError::UnexpectedState {
                id: id.to_owned(),
                state: record.state,
            });
        }
        if record.desired_state != DesiredState::Running {
            self.registry
                .set_desired_state(id, DesiredState::Running, now)?;
        }
        self.registry.reset_restart_count(id, now)?;
        let spawn_now = self.clock.now();
        self.spawn_session_locked(id, spawn_now)
    }

    /// Runs one supervision check for a single session using the supplied
    /// `now`. Returns `Busy` when another lifecycle operation holds the
    /// per-session lock.
    pub fn check_session(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        let Some(_lock) = self.try_acquire_session_lock(id)? else {
            return Ok(LifecycleOutcome::Busy);
        };
        self.check_session_locked(id, now)
    }

    /// Runs one supervision cycle over every non-trashed session.
    pub fn supervise_once(&self, now: DateTime<Utc>) -> Result<LifecycleReport, LifecycleError> {
        self.run_cycle(now)
    }

    /// Startup reconciliation over every non-trashed session: adopts healthy
    /// live processes matching recorded identity, stops undesired sessions,
    /// cleans stale sockets, schedules crashed/dead sessions with persisted
    /// backoff and spawns due/missing sessions.
    pub fn reconcile_startup(&self, now: DateTime<Utc>) -> Result<ReconcileReport, LifecycleError> {
        self.run_cycle(now)
    }

    fn run_cycle(&self, now: DateTime<Utc>) -> Result<LifecycleReport, LifecycleError> {
        let sessions = self.registry.list_sessions(false)?;
        let mut outcomes = Vec::with_capacity(sessions.len());
        for session in sessions {
            let outcome = self.check_session(&session.id, now)?;
            outcomes.push(SessionOutcome {
                session_id: session.id,
                outcome,
            });
        }
        Ok(LifecycleReport { now, outcomes })
    }

    fn check_session_locked(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        let record = self.require_session(id)?;
        if record.is_trashed() {
            return Ok(LifecycleOutcome::Trashed);
        }
        match record.desired_state {
            DesiredState::Stopped => self.check_desired_stopped_locked(record, now),
            DesiredState::Running => self.check_desired_running_locked(record, now),
        }
    }

    fn check_desired_stopped_locked(
        &self,
        record: SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        match record.state {
            SessionState::Stopped => {
                self.cleanup_socket_locked(&record.socket_path)?;
                Ok(LifecycleOutcome::Stopped)
            }
            SessionState::Failed => {
                self.cleanup_socket_locked(&record.socket_path)?;
                let _ = self.refresh_log_tail_for(&record, None, now);
                let _ = self
                    .registry
                    .mark_stopped(&record.id, record.last_exit_code, now)?;
                self.mark_not_adopted(&record.id);
                Ok(LifecycleOutcome::Stopped)
            }
            SessionState::Starting | SessionState::Running => {
                self.stop_record_locked(&record, now, "desired stopped")?;
                Ok(LifecycleOutcome::Stopped)
            }
            SessionState::Trashed => Ok(LifecycleOutcome::Trashed),
        }
    }

    fn check_desired_running_locked(
        &self,
        record: SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        match record.state {
            SessionState::Stopped => match self.spawn_session_locked(&record.id, now) {
                Ok(updated) => Ok(LifecycleOutcome::Started {
                    pid: updated.pid.unwrap_or_default(),
                }),
                Err(error) => self.outcome_after_spawn_error(&record.id, error),
            },
            SessionState::Failed => {
                self.cleanup_socket_locked(&record.socket_path)?;
                match record.next_restart_at {
                    None => Ok(LifecycleOutcome::Failed {
                        error: record.last_error.clone(),
                    }),
                    Some(next) if now < next => Ok(LifecycleOutcome::WaitingRestart {
                        next_restart_at: next,
                    }),
                    Some(_) => match self.spawn_session_locked(&record.id, now) {
                        Ok(updated) => Ok(LifecycleOutcome::Restarted {
                            pid: updated.pid.unwrap_or_default(),
                        }),
                        Err(error) => self.outcome_after_spawn_error(&record.id, error),
                    },
                }
            }
            SessionState::Starting => self.check_starting_locked(record, now),
            SessionState::Running => self.check_running_locked(record, now),
            SessionState::Trashed => Ok(LifecycleOutcome::Trashed),
        }
    }

    fn check_starting_locked(
        &self,
        record: SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        let pid = record.pid.ok_or_else(|| LifecycleError::UnexpectedState {
            id: record.id.clone(),
            state: record.state,
        })?;
        if let Some(exit) = self.try_wait_managed(&record.id)? {
            self.remove_process_handle(&record.id);
            self.cleanup_socket_locked(&record.socket_path)?;
            let _ = self.refresh_log_tail_for(&record, None, now);
            let reason = format!(
                "process exited during startup (exit code {})",
                format_exit(exit.exit_code())
            );
            return self.fail_running_session_locked(&record, exit.exit_code(), &reason, now);
        }
        if !self.record_process_matches(&record) {
            self.remove_process_handle(&record.id);
            self.cleanup_socket_locked(&record.socket_path)?;
            let _ = self.refresh_log_tail_for(&record, None, now);
            let reason = if record.process_start_id.is_none() {
                "process identity unavailable for starting session"
            } else {
                "process exited or identity changed during startup"
            };
            return self.fail_running_session_locked(&record, None, reason, now);
        }
        match self.probe.probe(&record) {
            Ok(status) if status_matches(&status, &record.id) => {
                let updated = self.registry.mark_running(&record.id, now)?;
                let adopted = self.maybe_emit_adopted(&updated, pid)?;
                let _ = self.refresh_log_tail_for(&updated, None, now)?;
                Ok(if adopted {
                    LifecycleOutcome::Adopted { pid }
                } else {
                    LifecycleOutcome::Healthy { pid }
                })
            }
            probe_result => {
                let started = record.started_at.unwrap_or(now);
                let deadline = add_duration(started, self.config.startup_timeout);
                if now < deadline {
                    let _ = self.refresh_log_tail_for(&record, None, now);
                    return Ok(LifecycleOutcome::WaitingStartup { pid });
                }
                let reason = format!(
                    "startup health check failed: {}",
                    probe_failure_reason(probe_result)
                );
                self.terminate_process_if_owned(
                    &record.id,
                    pid,
                    record.process_start_id.as_deref(),
                )?;
                let exit_code = self
                    .try_wait_managed(&record.id)?
                    .and_then(|exit| exit.exit_code());
                self.remove_process_handle(&record.id);
                self.cleanup_socket_locked(&record.socket_path)?;
                let _ = self.refresh_log_tail_for(&record, None, now);
                self.fail_running_session_locked(&record, exit_code, &reason, now)
            }
        }
    }

    fn check_running_locked(
        &self,
        record: SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        let pid = record.pid.ok_or_else(|| LifecycleError::UnexpectedState {
            id: record.id.clone(),
            state: record.state,
        })?;
        if let Some(exit) = self.try_wait_managed(&record.id)? {
            self.remove_process_handle(&record.id);
            self.cleanup_socket_locked(&record.socket_path)?;
            let _ = self.refresh_log_tail_for(&record, None, now);
            let reason = format!(
                "process exited unexpectedly (exit code {})",
                format_exit(exit.exit_code())
            );
            return self.fail_running_session_locked(&record, exit.exit_code(), &reason, now);
        }
        if !self.record_process_matches(&record) {
            let reason = if record.process_start_id.is_none() {
                "process identity unavailable"
            } else if self.process_table.identity(pid).is_some() {
                "process identity mismatch (pid reused)"
            } else {
                "process exited unexpectedly"
            };
            self.remove_process_handle(&record.id);
            self.cleanup_socket_locked(&record.socket_path)?;
            let _ = self.refresh_log_tail_for(&record, None, now);
            return self.fail_running_session_locked(&record, None, reason, now);
        }
        match self.probe.probe(&record) {
            Ok(status) if status_matches(&status, &record.id) => {
                let updated = self.registry.record_health(&record.id, now)?;
                let adopted = self.maybe_emit_adopted(&updated, pid)?;
                let _ = self.refresh_log_tail_for(&updated, None, now)?;
                Ok(if adopted {
                    LifecycleOutcome::Adopted { pid }
                } else {
                    LifecycleOutcome::Healthy { pid }
                })
            }
            probe_result => {
                let reason = format!(
                    "health check failed: {}",
                    probe_failure_reason(probe_result)
                );
                self.terminate_process_if_owned(
                    &record.id,
                    pid,
                    record.process_start_id.as_deref(),
                )?;
                let exit_code = self
                    .try_wait_managed(&record.id)?
                    .and_then(|exit| exit.exit_code());
                self.remove_process_handle(&record.id);
                self.cleanup_socket_locked(&record.socket_path)?;
                let _ = self.refresh_log_tail_for(&record, None, now);
                self.fail_running_session_locked(&record, exit_code, &reason, now)
            }
        }
    }

    fn spawn_session_locked(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, LifecycleError> {
        let record = self.require_session(id)?;
        if record.is_trashed() {
            return Err(LifecycleError::SessionTrashed { id: id.to_owned() });
        }
        if record.desired_state != DesiredState::Running {
            return Err(LifecycleError::DesiredStopped { id: id.to_owned() });
        }
        if matches!(record.state, SessionState::Starting | SessionState::Running) {
            return Err(LifecycleError::AlreadyActive {
                id: id.to_owned(),
                state: record.state,
            });
        }
        let launch = match self.config_provider.prepare(&record, now) {
            Ok(launch) => launch,
            Err(error) => {
                let reason = format!("configuration error: {}", error.message);
                let schedule =
                    self.plan_failure(&record, &reason, record.restart_count, false, now);
                let updated = self.registry.mark_failed_without_process(
                    id,
                    &schedule.error,
                    None,
                    false,
                    now,
                )?;
                let _ = self.registry.update_log_tail(id, None, now);
                let _ = self.refresh_log_tail_for(&updated, None, now);
                return Err(LifecycleError::ConfigError {
                    id: id.to_owned(),
                    message: schedule.error,
                });
            }
        };
        if let Err(error) = validate_absolute_path("config_path", &launch.config_path) {
            let reason = format!("configuration error: {error}");
            let schedule = self.plan_failure(&record, &reason, record.restart_count, false, now);
            let updated =
                self.registry
                    .mark_failed_without_process(id, &schedule.error, None, false, now)?;
            let _ = self.registry.update_log_tail(id, None, now);
            let _ = self.refresh_log_tail_for(&updated, None, now);
            return Err(LifecycleError::ConfigError {
                id: id.to_owned(),
                message: schedule.error,
            });
        }
        self.cleanup_socket_locked(&record.socket_path)?;
        let log_path = self.log_path_for(id);
        let request = SpawnRequest {
            session_id: record.id.clone(),
            slug: record.slug.clone(),
            folder_path: record.folder_path.clone(),
            socket_path: record.socket_path.clone(),
            config_path: launch.config_path,
            log_path: log_path.clone(),
        };
        let process = match self.spawner.spawn(&request) {
            Ok(process) => process,
            Err(error) => {
                let reason = format!("spawn failed: {}", error.message);
                let schedule = self.fail_pre_spawn_locked(&record, &reason, now)?;
                let _ = self.refresh_log_tail_for(&record, Some(&log_path), now);
                return Err(LifecycleError::SpawnFailed {
                    id: id.to_owned(),
                    message: schedule,
                });
            }
        };
        let pid = process.pid();
        if pid <= 0 {
            let reason = format!("spawner returned invalid pid {pid}");
            let schedule = self.fail_pre_spawn_locked(&record, &reason, now)?;
            let _ = self.refresh_log_tail_for(&record, Some(&log_path), now);
            return Err(LifecycleError::SpawnFailed {
                id: id.to_owned(),
                message: schedule,
            });
        }
        let start_id = process.process_start_id().or_else(|| {
            self.process_table
                .identity(pid)
                .and_then(|value| value.start_id)
        });
        let managed_log_path = process.log_path().unwrap_or_else(|| log_path.clone());
        let starting = match self
            .registry
            .mark_starting(id, pid, start_id.as_deref(), now)
        {
            Ok(starting) => starting,
            Err(error) => {
                if let Some(start_id) = start_id.as_deref() {
                    let _ = self.terminate_process_if_owned(id, pid, Some(start_id));
                    let _ = process.try_wait();
                }
                return Err(error.into());
            }
        };
        match self.await_startup_health(&starting, process.as_ref()) {
            Ok(()) => {
                let running_now = self.clock.now();
                let running = self.registry.mark_running(id, running_now)?;
                self.store_process(id, process);
                self.mark_not_adopted(id);
                let running =
                    self.refresh_log_tail_for(&running, Some(&managed_log_path), running_now)?;
                Ok(running)
            }
            Err(failure) => {
                match self.terminate_process_if_owned(id, pid, starting.process_start_id.as_deref())
                {
                    Ok(_) => {
                        let exit_code = failure.exit_code.or_else(|| {
                            process
                                .try_wait()
                                .ok()
                                .flatten()
                                .and_then(|exit| exit.exit_code())
                        });
                        let fail_now = self.clock.now();
                        self.cleanup_socket_locked(&starting.socket_path)?;
                        let schedule = self.plan_failure(
                            &starting,
                            &failure.message,
                            starting.restart_count,
                            true,
                            fail_now,
                        );
                        let updated = self.registry.mark_failed(
                            id,
                            exit_code,
                            &schedule.error,
                            schedule.next_restart_at,
                            fail_now,
                        )?;
                        if schedule.next_restart_at.is_some() {
                            self.append_restart_scheduled(&updated, exit_code, &schedule)?;
                        }
                        let _ =
                            self.refresh_log_tail_for(&updated, Some(&managed_log_path), fail_now);
                        Err(LifecycleError::HealthCheckFailed {
                            id: id.to_owned(),
                            message: schedule.error,
                        })
                    }
                    Err(error) => {
                        self.store_process(id, process);
                        Err(error)
                    }
                }
            }
        }
    }

    fn fail_pre_spawn_locked(
        &self,
        record: &SessionRecord,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<String, LifecycleError> {
        let was_failed = record.state == SessionState::Failed;
        let count_after = if was_failed {
            record.restart_count.saturating_add(1)
        } else {
            record.restart_count
        };
        let schedule = self.plan_failure(record, reason, count_after, true, now);
        let updated = self.registry.mark_failed_without_process(
            &record.id,
            &schedule.error,
            schedule.next_restart_at,
            was_failed,
            now,
        )?;
        if schedule.next_restart_at.is_some() {
            self.append_restart_scheduled(&updated, None, &schedule)?;
        }
        self.mark_not_adopted(&record.id);
        Ok(schedule.error)
    }

    fn await_startup_health(
        &self,
        starting: &SessionRecord,
        process: &dyn ManagedProcess,
    ) -> Result<(), StartupFailure> {
        let timeout = self.config.startup_timeout;
        let poll = self
            .config
            .health_poll_interval
            .max(Duration::from_millis(1));
        let deadline = add_duration(self.clock.now(), timeout);
        let max_attempts = duration_attempts(timeout, poll);
        let mut attempts = 0usize;
        loop {
            match process.try_wait() {
                Ok(Some(exit)) => {
                    return Err(StartupFailure {
                        exit_code: exit.exit_code(),
                        message: format!(
                            "process exited during startup (exit code {})",
                            format_exit(exit.exit_code())
                        ),
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(StartupFailure {
                        exit_code: None,
                        message: format!("process wait failed: {error}"),
                    });
                }
            }
            if !self.record_process_matches(starting) {
                return Err(StartupFailure {
                    exit_code: None,
                    message: "process exited or identity changed during startup".to_owned(),
                });
            }
            let probe_reason = match self.probe.probe(starting) {
                Ok(status) if status_matches(&status, &starting.id) => return Ok(()),
                Ok(status) => probe_failure_reason(Ok::<HealthStatus, ProbeError>(status)),
                Err(error) => probe_failure_reason(Err::<HealthStatus, ProbeError>(error)),
            };
            let current = self.clock.now();
            if current >= deadline || attempts >= max_attempts {
                return Err(StartupFailure {
                    exit_code: None,
                    message: format!("startup health check timed out: {probe_reason}"),
                });
            }
            self.sleeper.sleep(poll);
            attempts += 1;
        }
    }

    fn fail_running_session_locked(
        &self,
        record: &SessionRecord,
        exit_code: Option<i32>,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        let schedule = self.plan_failure(record, reason, record.restart_count, true, now);
        let updated = self.registry.mark_failed(
            &record.id,
            exit_code,
            &schedule.error,
            schedule.next_restart_at,
            now,
        )?;
        if schedule.next_restart_at.is_some() {
            self.append_restart_scheduled(&updated, exit_code, &schedule)?;
        }
        self.mark_not_adopted(&record.id);
        if let Some(next_restart_at) = schedule.next_restart_at {
            Ok(LifecycleOutcome::RestartScheduled { next_restart_at })
        } else {
            Ok(LifecycleOutcome::Failed {
                error: updated.last_error,
            })
        }
    }

    fn plan_failure(
        &self,
        record: &SessionRecord,
        reason: &str,
        restart_count_after_attempt: i64,
        retryable: bool,
        now: DateTime<Utc>,
    ) -> ScheduledFailure {
        let max_attempts = i64::from(self.config.max_restart_attempts.max(1));
        let bounded_reason = bound_error(reason);
        if retryable
            && record.desired_state == DesiredState::Running
            && restart_count_after_attempt < max_attempts
        {
            let delay = self.config.backoff_delay(restart_count_after_attempt);
            let delay_secs = delay.as_secs();
            let next_restart_at = add_duration(now, delay);
            ScheduledFailure {
                error: bounded_reason,
                next_restart_at: Some(next_restart_at),
                delay_secs: Some(delay_secs),
                restart_count: restart_count_after_attempt,
            }
        } else {
            let error = if retryable
                && record.desired_state == DesiredState::Running
                && restart_count_after_attempt >= max_attempts
            {
                bound_error(&format!(
                    "{bounded_reason}; restart attempts exhausted (max {max_attempts})"
                ))
            } else {
                bounded_reason
            };
            ScheduledFailure {
                error,
                next_restart_at: None,
                delay_secs: None,
                restart_count: restart_count_after_attempt,
            }
        }
    }

    fn stop_record_locked(
        &self,
        record: &SessionRecord,
        now: DateTime<Utc>,
        reason: &str,
    ) -> Result<SessionRecord, LifecycleError> {
        self.append_stopping_event(record, reason)?;
        let exit = self.stop_process_locked(record)?;
        let _ = self.refresh_log_tail_for(record, None, now);
        let stopped = self.registry.mark_stopped(
            &record.id,
            exit.and_then(|value| value.exit_code()),
            now,
        )?;
        self.mark_not_adopted(&record.id);
        Ok(stopped)
    }

    fn stop_process_locked(
        &self,
        record: &SessionRecord,
    ) -> Result<Option<ProcessExit>, LifecycleError> {
        if let Some(exit) = self.try_wait_managed(&record.id)? {
            self.remove_process_handle(&record.id);
            self.cleanup_socket_locked(&record.socket_path)?;
            return Ok(Some(exit));
        }
        let exit = if let Some(pid) = record.pid {
            self.terminate_process_if_owned(&record.id, pid, record.process_start_id.as_deref())?;
            let exit = self.try_wait_managed(&record.id)?;
            self.remove_process_handle(&record.id);
            exit
        } else {
            self.remove_process_handle(&record.id);
            None
        };
        self.cleanup_socket_locked(&record.socket_path)?;
        Ok(exit)
    }

    fn terminate_process_if_owned(
        &self,
        id: &str,
        pid: i64,
        expected_start_id: Option<&str>,
    ) -> Result<(), LifecycleError> {
        if !self.process_matches(Some(pid), expected_start_id) {
            return Ok(());
        }
        if !self.send_signal(pid, ProcessSignal::Term)? {
            return Ok(());
        }
        self.wait_for_process_exit(pid, expected_start_id, self.config.stop_timeout);
        if self.process_matches(Some(pid), expected_start_id) {
            if !self.send_signal(pid, ProcessSignal::Kill)? {
                return Ok(());
            }
            self.wait_for_process_exit(pid, expected_start_id, self.config.stop_timeout);
            if self.process_matches(Some(pid), expected_start_id) {
                return Err(LifecycleError::StopTimeout {
                    id: id.to_owned(),
                    pid,
                });
            }
        }
        Ok(())
    }

    fn send_signal(&self, pid: i64, signal: ProcessSignal) -> Result<bool, LifecycleError> {
        match self.process_table.signal(pid, signal) {
            Ok(()) => Ok(true),
            Err(ProcessError::NotFound { .. }) => Ok(false),
            Err(error) => Err(LifecycleError::Process(error)),
        }
    }

    fn wait_for_process_exit(&self, pid: i64, expected_start_id: Option<&str>, timeout: Duration) {
        let poll = self.config.stop_poll_interval.max(Duration::from_millis(1));
        let deadline = add_duration(self.clock.now(), timeout);
        let max_iters = duration_attempts(timeout, poll);
        let mut iterations = 0usize;
        while self.process_matches(Some(pid), expected_start_id) {
            if self.clock.now() >= deadline || iterations >= max_iters {
                break;
            }
            self.sleeper.sleep(poll);
            iterations += 1;
        }
    }

    fn maybe_emit_adopted(&self, record: &SessionRecord, pid: i64) -> Result<bool, LifecycleError> {
        let has_handle = {
            let processes = lock(&self.processes);
            processes.contains_key(&record.id)
        };
        if has_handle {
            return Ok(false);
        }
        {
            let mut adopted = lock(&self.adopted);
            if !adopted.insert(record.id.clone()) {
                return Ok(false);
            }
        }
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "pid": pid,
            "restart_count": record.restart_count,
        });
        let event = NewEvent::new(
            "session.adopted",
            SUPERVISOR_SOURCE,
            Severity::Info,
            payload,
        )
        .with_key(&record.id);
        self.registry.append_event(&event)?;
        Ok(true)
    }

    fn append_restart_scheduled(
        &self,
        record: &SessionRecord,
        exit_code: Option<i32>,
        schedule: &ScheduledFailure,
    ) -> Result<(), LifecycleError> {
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "exit_code": exit_code,
            "error": schedule.error,
            "delay_secs": schedule.delay_secs,
            "next_restart_at": schedule.next_restart_at.map(format_ts),
            "restart_count": schedule.restart_count,
        });
        let event = NewEvent::new(
            "session.restart_scheduled",
            SUPERVISOR_SOURCE,
            Severity::Warning,
            payload,
        )
        .with_key(&record.id);
        self.registry.append_event(&event)?;
        Ok(())
    }

    fn append_stopping_event(
        &self,
        record: &SessionRecord,
        reason: &str,
    ) -> Result<(), LifecycleError> {
        let reason = if reason.trim().is_empty() {
            "unspecified".to_owned()
        } else {
            bound_text(reason.trim(), 256)
        };
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "pid": record.pid,
            "reason": reason,
        });
        let event = NewEvent::new(
            "session.stopping",
            SUPERVISOR_SOURCE,
            Severity::Info,
            payload,
        )
        .with_key(&record.id);
        self.registry.append_event(&event)?;
        Ok(())
    }

    fn refresh_log_tail_for(
        &self,
        record: &SessionRecord,
        explicit_path: Option<&Path>,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, LifecycleError> {
        let path = explicit_path
            .map(Path::to_path_buf)
            .or_else(|| self.managed_log_path(&record.id))
            .unwrap_or_else(|| self.log_path_for(&record.id));
        if path.exists() {
            let _ = bound_log_file(&path, self.config.log_file_max_bytes.max(1));
        }
        let max_tail = self.config.log_tail_bytes.clamp(1, MAX_LOG_TAIL_BYTES);
        let Some(excerpt) = read_log_tail(&path, max_tail) else {
            return Ok(record.clone());
        };
        let stored = if excerpt.is_empty() {
            None
        } else {
            Some(excerpt)
        };
        if record.log_tail.as_deref() == stored.as_deref() {
            return Ok(record.clone());
        }
        Ok(self
            .registry
            .update_log_tail(&record.id, stored.as_deref(), now)?)
    }

    fn log_path_for(&self, id: &str) -> PathBuf {
        self.config.logs_dir.join(format!("{id}.log"))
    }

    fn managed_log_path(&self, id: &str) -> Option<PathBuf> {
        let processes = lock(&self.processes);
        processes.get(id).and_then(|process| process.log_path())
    }

    fn store_process(&self, id: &str, process: Box<dyn ManagedProcess>) {
        let mut processes = lock(&self.processes);
        processes.insert(id.to_owned(), process);
    }

    fn remove_process_handle(&self, id: &str) {
        let mut processes = lock(&self.processes);
        processes.remove(id);
    }

    fn try_wait_managed(&self, id: &str) -> Result<Option<ProcessExit>, LifecycleError> {
        let processes = lock(&self.processes);
        match processes.get(id) {
            Some(process) => process.try_wait().map_err(LifecycleError::from),
            None => Ok(None),
        }
    }

    fn mark_not_adopted(&self, id: &str) {
        let mut adopted = lock(&self.adopted);
        adopted.remove(id);
    }

    fn process_matches(&self, pid: Option<i64>, expected_start_id: Option<&str>) -> bool {
        let (Some(pid), Some(expected)) = (pid, expected_start_id) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        self.process_table.identity(pid).is_some_and(|identity| {
            identity.pid == pid && identity.start_id.as_deref() == Some(expected)
        })
    }

    fn record_process_matches(&self, record: &SessionRecord) -> bool {
        self.process_matches(record.pid, record.process_start_id.as_deref())
    }

    fn require_session(&self, id: &str) -> Result<SessionRecord, LifecycleError> {
        self.registry
            .get_session(id)?
            .ok_or_else(|| LifecycleError::SessionNotFound { id: id.to_owned() })
    }

    fn try_acquire_session_lock(&self, id: &str) -> Result<Option<ResourceLock>, LifecycleError> {
        let resource = session_lock_resource(id);
        Ok(ResourceLock::try_acquire(
            &self.config.locks_dir,
            &resource,
        )?)
    }

    fn acquire_session_lock(&self, id: &str) -> Result<ResourceLock, LifecycleError> {
        self.try_acquire_session_lock(id)?
            .ok_or_else(|| LifecycleError::Busy { id: id.to_owned() })
    }

    fn cleanup_socket_locked(&self, socket_path: &Path) -> Result<(), LifecycleError> {
        remove_stale_socket(socket_path).map_err(|source| LifecycleError::Io {
            path: socket_path.to_path_buf(),
            source,
        })?;
        Ok(())
    }

    fn outcome_after_spawn_error(
        &self,
        id: &str,
        error: LifecycleError,
    ) -> Result<LifecycleOutcome, LifecycleError> {
        match error {
            LifecycleError::ConfigError { .. }
            | LifecycleError::SpawnFailed { .. }
            | LifecycleError::HealthCheckFailed { .. } => {
                let record = self.require_session(id)?;
                if record.state == SessionState::Failed {
                    if let Some(next_restart_at) = record.next_restart_at {
                        Ok(LifecycleOutcome::RestartScheduled { next_restart_at })
                    } else {
                        Ok(LifecycleOutcome::Failed {
                            error: record.last_error,
                        })
                    }
                } else {
                    Err(error)
                }
            }
            other => Err(other),
        }
    }
}

struct ScheduledFailure {
    error: String,
    next_restart_at: Option<DateTime<Utc>>,
    delay_secs: Option<u64>,
    restart_count: i64,
}

struct StartupFailure {
    exit_code: Option<i32>,
    message: String,
}

fn status_matches(status: &HealthStatus, session_id: &str) -> bool {
    status.healthy && status.session_id.as_deref() == Some(session_id)
}

fn probe_failure_reason(result: Result<HealthStatus, ProbeError>) -> String {
    match result {
        Ok(status) if !status.healthy => "health probe reported unhealthy".to_owned(),
        Ok(status) => match status.session_id {
            Some(other) => format!(
                "health probe returned unexpected session identity {}",
                bound_text(other.trim(), 128)
            ),
            None => "health probe did not return a session identity".to_owned(),
        },
        Err(error) => format!("health probe failed: {}", error.message),
    }
}

fn bound_error(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        "unknown session failure".to_owned()
    } else {
        bound_text(trimmed, MAX_ERROR_BYTES)
    }
}

fn format_exit(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(code) => code.to_string(),
        None => "signal/unknown".to_owned(),
    }
}

fn format_ts(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn add_duration(now: DateTime<Utc>, duration: Duration) -> DateTime<Utc> {
    TimeDelta::from_std(duration)
        .ok()
        .and_then(|delta| now.checked_add_signed(delta))
        .unwrap_or(now)
}

fn duration_attempts(limit: Duration, poll: Duration) -> usize {
    let limit_ns = limit.as_nanos();
    let poll_ns = poll.as_nanos().max(1);
    let count = limit_ns.saturating_add(poll_ns.saturating_sub(1)) / poll_ns;
    let count = usize::try_from(count.max(1)).unwrap_or(MAX_WAIT_ITERATIONS);
    count.min(MAX_WAIT_ITERATIONS)
}

/// Removes `path` only when it is an absolute, traversal-free Unix socket
/// filesystem entry. Regular files, directories and symlinks are left intact.
pub fn remove_stale_socket(path: &Path) -> std::io::Result<bool> {
    if !path.is_absolute() {
        return Ok(false);
    }
    if path
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Ok(false);
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Ok(false);
            }
            match fs::remove_file(path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Keeps at most `max_bytes` of the newest suffix of `raw`, respecting UTF-8
/// boundaries and dropping NUL bytes.
pub fn tail_excerpt(raw: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let cleaned: String = raw.chars().filter(|ch| *ch != '\0').collect();
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut start = cleaned.len() - max_bytes;
    while start < cleaned.len() && !cleaned.is_char_boundary(start) {
        start += 1;
    }
    cleaned[start..].to_owned()
}

/// Reads at most `max_bytes` from the end of a log file as lossy UTF-8 and
/// applies [`tail_excerpt`]. Returns `None` when the file is missing.
pub fn read_log_tail(path: &Path, max_bytes: usize) -> Option<String> {
    let max_bytes = max_bytes.max(1);
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if length > max_u64 {
        file.seek(SeekFrom::Start(length - max_u64)).ok()?;
    }
    let mut buffer = Vec::new();
    file.take(max_u64).read_to_end(&mut buffer).ok()?;
    let text = String::from_utf8_lossy(&buffer);
    Some(tail_excerpt(&text, max_bytes))
}

fn bound_log_file(path: &Path, max_bytes: u64) -> std::io::Result<()> {
    let max_bytes = max_bytes.max(1);
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() <= max_bytes {
        return Ok(());
    }
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(&tail)?;
    Ok(())
}

#[cfg(test)]
mod health_probe_tests {
    use super::*;

    #[test]
    fn parse_health_response_prefers_process_healthy_for_degraded_sessions() {
        let degraded_but_alive = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"degraded\",\"role\":\"session\",\"session_id\":\"SA3-130\",\"healthy\":false,\"process_healthy\":true}";
        let status = parse_health_response(degraded_but_alive).expect("parse degraded health");
        assert_eq!(status.session_id.as_deref(), Some("SA3-130"));
        assert!(status.healthy);

        let unhealthy = b"HTTP/1.1 200 OK\r\n\r\n{\"session_id\":\"SA3-130\",\"healthy\":false}";
        let status = parse_health_response(unhealthy).expect("parse legacy unhealthy");
        assert!(!status.healthy);

        let dead_process = b"HTTP/1.1 200 OK\r\n\r\n{\"session_id\":\"SA3-130\",\"process_healthy\":false,\"healthy\":true}";
        let status = parse_health_response(dead_process).expect("parse dead process");
        assert!(!status.healthy);
    }
}
