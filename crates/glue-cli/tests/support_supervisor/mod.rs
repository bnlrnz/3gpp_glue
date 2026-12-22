#![allow(dead_code)]
//! Process-level supervisor test harness for the real `glue` executable.
//!
//! Each [`SupervisorFixture`] owns an isolated temporary directory, config,
//! public/internal supervisor sockets and synthetic meeting source directory.
//! Supervisors are spawned in their own Unix process group so Drop can clean
//! up the supervisor and every session child it spawned, even on panic.
//! Session processes are additionally tracked by PID and reaped/verified by
//! the tests.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

pub const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Isolated temporary supervisor environment.
pub struct SupervisorFixture {
    _dir: TempDir,
    root: PathBuf,
    state_dir: PathBuf,
    public_socket: PathBuf,
    internal_socket: PathBuf,
    config_path: PathBuf,
    source_dir: PathBuf,
    logs_dir: PathBuf,
    supervisors: RefCell<Vec<SupervisorChild>>,
    process_groups: RefCell<Vec<u32>>,
    session_pids: RefCell<BTreeSet<i64>>,
    tracked_sockets: RefCell<BTreeSet<PathBuf>>,
    log_sequence: Cell<u64>,
}

struct SupervisorChild {
    pid: u32,
    child: Option<Child>,
    stderr_path: PathBuf,
}

impl SupervisorFixture {
    pub fn new() -> Self {
        Self::with_health_check_interval(60)
    }

    pub fn with_health_check_interval(health_check_interval_secs: u64) -> Self {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = dir.path().to_path_buf();
        assert!(
            root.is_absolute(),
            "temp dir must be absolute: {}",
            root.display()
        );
        let state_dir = root.join("state");
        let public_socket = root.join("run/public.sock");
        let internal_socket = root.join("run/internal.sock");
        let source_dir = root.join("source");
        let logs_dir = root.join("logs");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&source_dir).expect("create source dir");
        fs::create_dir_all(&logs_dir).expect("create log dir");
        let config_path = root.join("supervisor.toml");
        let config = format!(
            "role = \"meetings-supervisor\"\n\
             state_dir = \"{}\"\n\
             public_listener = \"{}\"\n\
             internal_listener = \"{}\"\n\
             \n\
             [meetings]\n\
             health_check_interval_secs = {health_check_interval_secs}\n\
             restart_backoff_base_secs = 1\n\
             restart_backoff_max_secs = 2\n\
             max_restart_attempts = 5\n",
            state_dir.display(),
            public_socket.display(),
            internal_socket.display()
        );
        fs::write(&config_path, config).expect("write supervisor config");
        Self {
            _dir: dir,
            root,
            state_dir,
            public_socket,
            internal_socket,
            config_path,
            source_dir,
            logs_dir,
            supervisors: RefCell::new(Vec::new()),
            process_groups: RefCell::new(Vec::new()),
            session_pids: RefCell::new(BTreeSet::new()),
            tracked_sockets: RefCell::new(BTreeSet::new()),
            log_sequence: Cell::new(0),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn public_socket(&self) -> &Path {
        &self.public_socket
    }

    pub fn internal_socket(&self) -> &Path {
        &self.internal_socket
    }

    pub fn source_dir(&self) -> &Path {
        &self.source_dir
    }

    pub fn session_folder(&self, id: &str) -> PathBuf {
        self.state_dir.join("sessions").join(id)
    }

    pub fn session_socket(&self, slug: &str) -> PathBuf {
        let path = self
            .state_dir
            .join("run")
            .join("sessions")
            .join(format!("{slug}.sock"));
        self.tracked_sockets.borrow_mut().insert(path.clone());
        path
    }

    pub fn generated_config(&self, slug: &str) -> PathBuf {
        self.state_dir
            .join("run")
            .join("sessions")
            .join(format!("{slug}.toml"))
    }

    pub fn session_log(&self, id: &str) -> PathBuf {
        self.state_dir.join("logs").join(format!("{id}.log"))
    }

    pub fn mail_dir(&self) -> PathBuf {
        self.state_dir.join("mail")
    }

    pub fn track_session_pid(&self, pid: i64) {
        assert!(pid > 0, "session pid must be positive: {pid}");
        self.session_pids.borrow_mut().insert(pid);
    }

    /// Spawns `glue serve --role meetings-supervisor -c <config>` in a fresh
    /// process group with the test binary directory prepended to PATH, then
    /// waits until internal health and public `/healthz` answer.
    pub fn start_supervisor(&self) -> u32 {
        let sequence = self.log_sequence.get();
        self.log_sequence.set(sequence + 1);
        let stderr_path = self
            .logs_dir
            .join(format!("supervisor-{sequence}.stderr.log"));
        let stderr_file = File::create(&stderr_path).expect("create supervisor stderr log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_glue"));
        command
            .args(["serve", "--role", "meetings-supervisor", "-c"])
            .arg(&self.config_path)
            .env("PATH", path_with_glue_binary())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));
        command.process_group(0);
        let child = command.spawn().expect("spawn glue meetings-supervisor");
        let pid = child.id();
        self.process_groups.borrow_mut().push(pid);
        self.supervisors.borrow_mut().push(SupervisorChild {
            pid,
            child: Some(child),
            stderr_path,
        });
        self.wait_ready(pid);
        pid
    }

    pub fn supervisor_stderr(&self, pid: u32) -> String {
        let supervisors = self.supervisors.borrow();
        let Some(supervisor) = supervisors.iter().find(|entry| entry.pid == pid) else {
            return "<unknown supervisor>".to_owned();
        };
        fs::read_to_string(&supervisor.stderr_path)
            .unwrap_or_else(|error| format!("<could not read stderr log: {error}>"))
    }

    fn wait_ready(&self, pid: u32) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            if let Some(status) = self.reap_supervisor_if_exited(pid) {
                panic!(
                    "supervisor {pid} exited before becoming ready: {status}\nstderr:\n{}",
                    self.supervisor_stderr(pid)
                );
            }
            match self.readiness_error() {
                Ok(()) => return,
                Err(error) => {
                    if Instant::now() >= deadline {
                        panic!(
                            "supervisor {pid} not ready within {WAIT_TIMEOUT:?}: {error}\nstderr:\n{}",
                            self.supervisor_stderr(pid)
                        );
                    }
                }
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn readiness_error(&self) -> Result<(), String> {
        if !self.internal_socket.exists() {
            return Err(format!(
                "internal socket {} missing",
                self.internal_socket.display()
            ));
        }
        let health = request(
            &self.internal_socket,
            "GET",
            "/internal/v1/health",
            &[],
            b"",
        )?;
        if health.status != 200 {
            return Err(format!(
                "internal health returned HTTP {}: {}",
                health.status,
                health.text()
            ));
        }
        let payload: Value = serde_json::from_slice(&health.body)
            .map_err(|error| format!("internal health invalid JSON: {error}"))?;
        if payload["status"] != "ok" || payload["role"] != "meetings-supervisor" {
            return Err(format!("unexpected internal health payload: {payload}"));
        }
        if !self.public_socket.exists() {
            return Err(format!(
                "public socket {} missing",
                self.public_socket.display()
            ));
        }
        let public = request(&self.public_socket, "GET", "/healthz", &[], b"")?;
        if public.status != 200 {
            return Err(format!(
                "public health returned HTTP {}: {}",
                public.status,
                public.text()
            ));
        }
        let payload: Value = serde_json::from_slice(&public.body)
            .map_err(|error| format!("public health invalid JSON: {error}"))?;
        if payload["status"] != "ok" || payload["role"] != "meetings-supervisor" {
            return Err(format!("unexpected public health payload: {payload}"));
        }
        Ok(())
    }

    /// Sends SIGTERM to one supervisor, waits for a clean exit (status 0) and
    /// asserts its public/internal Unix sockets were removed. Session
    /// processes are intentionally not stopped here.
    pub fn terminate_supervisor(&self, pid: u32) -> ExitStatus {
        assert!(
            kill_signal("TERM", &pid.to_string()),
            "kill -TERM {pid} failed"
        );
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        let status = loop {
            if let Some(status) = self.reap_supervisor_if_exited(pid) {
                break status;
            }
            if Instant::now() >= deadline {
                panic!(
                    "supervisor {pid} did not exit within {SHUTDOWN_TIMEOUT:?} after SIGTERM\nstderr:\n{}",
                    self.supervisor_stderr(pid)
                );
            }
            thread::sleep(POLL_INTERVAL);
        };
        assert!(
            status.success(),
            "supervisor {pid} exited with {status} after SIGTERM\nstderr:\n{}",
            self.supervisor_stderr(pid)
        );
        assert!(
            !self.public_socket.exists(),
            "public socket {} still exists after clean shutdown",
            self.public_socket.display()
        );
        assert!(
            !self.internal_socket.exists(),
            "internal socket {} still exists after clean shutdown",
            self.internal_socket.display()
        );
        status
    }

    fn reap_supervisor_if_exited(&self, pid: u32) -> Option<ExitStatus> {
        let mut supervisors = self.supervisors.borrow_mut();
        let supervisor = supervisors
            .iter_mut()
            .find(|entry| entry.pid == pid)
            .unwrap_or_else(|| panic!("unknown supervisor pid {pid}"));
        let child = supervisor.child.as_mut()?;
        let status = child.try_wait().expect("poll supervisor process");
        if status.is_some() {
            supervisor.child = None;
        }
        status
    }

    /// Asserts all tracked session PIDs are gone, all supervisors were reaped
    /// and no tracked Unix sockets remain.
    pub fn assert_no_leaks(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let alive: Vec<i64> = self
                .session_pids
                .borrow()
                .iter()
                .copied()
                .filter(|pid| pid_alive(*pid))
                .collect();
            if alive.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "session process(es) still alive after cleanup: {alive:?}"
            );
            thread::sleep(POLL_INTERVAL);
        }
        for supervisor in self.supervisors.borrow().iter() {
            assert!(
                supervisor.child.is_none(),
                "supervisor {} was not reaped",
                supervisor.pid
            );
        }
        assert!(
            !self.public_socket.exists(),
            "public socket {} still exists",
            self.public_socket.display()
        );
        assert!(
            !self.internal_socket.exists(),
            "internal socket {} still exists",
            self.internal_socket.display()
        );
        for socket in self.tracked_sockets.borrow().iter() {
            assert!(
                !socket.exists(),
                "session socket {} still exists",
                socket.display()
            );
        }
    }
}

impl Drop for SupervisorFixture {
    fn drop(&mut self) {
        let groups: Vec<u32> = self.process_groups.borrow().clone();
        for pgid in groups {
            let _ = kill_signal("KILL", &format!("-{pgid}"));
        }
        let pids: Vec<i64> = self.session_pids.borrow().iter().copied().collect();
        for pid in &pids {
            let _ = kill_signal("KILL", &pid.to_string());
        }
        for supervisor in self.supervisors.borrow_mut().iter_mut() {
            if let Some(mut child) = supervisor.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && pids.iter().any(|pid| pid_alive(*pid)) {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn path_with_glue_binary() -> std::ffi::OsString {
    let binary = fs::canonicalize(env!("CARGO_BIN_EXE_glue"))
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_glue")));
    let mut entries = Vec::new();
    if let Some(parent) = binary.parent() {
        entries.push(parent.to_path_buf());
    }
    if let Some(existing) = std::env::var_os("PATH") {
        entries.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(entries).expect("build PATH with glue binary directory")
}

pub fn kill_signal(signal: &str, target: &str) -> bool {
    Command::new("kill")
        .args(["-s", signal, "--", target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Returns true when `/proc/<pid>` exists and is not a zombie/dead entry.
pub fn pid_alive(pid: i64) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close) = stat.rfind(')') else {
        return false;
    };
    let state = stat[close + 1..].trim_start().chars().next();
    !matches!(state, Some('Z') | Some('X') | Some('x') | None)
}

pub fn assert_pid_gone(pid: i64, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !pid_alive(pid) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label} process {pid} is still alive"
        );
        thread::sleep(POLL_INTERVAL);
    }
}

/// Polls `probe` until it returns `Ok(Some(value))`, bounded by `timeout`.
pub fn poll_until_timeout<T>(
    description: &str,
    timeout: Duration,
    mut probe: impl FnMut() -> Result<Option<T>, String>,
) -> T {
    let deadline = Instant::now() + timeout;
    let mut last_error: Option<String> = None;
    loop {
        match probe() {
            Ok(Some(value)) => return value,
            Ok(None) => {}
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= deadline {
            let detail = last_error.unwrap_or_else(|| String::from("condition not met yet"));
            panic!("timed out after {timeout:?} waiting for {description}: {detail}");
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// Minimal parsed HTTP response from a Unix socket.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    /// Header names are lowercased; repeated headers are preserved in order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(header_name, _)| header_name == &name)
            .map(|(_, value)| value.as_str())
    }

    pub fn headers_named(&self, name: &str) -> Vec<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .filter(|(header_name, _)| header_name == &name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "invalid JSON response (HTTP {}): {error}\nbody:\n{}",
                self.status,
                self.text()
            )
        })
    }
}

/// Sends one HTTP/1.1 request over a Unix socket and returns the parsed
/// response. Connection errors, timeouts and malformed responses are returned
/// as `Err` so readiness polling can retry.
pub fn request(
    socket: &Path,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpResponse, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|error| format!("connect {}: {error}", socket.display()))?;
    stream
        .set_write_timeout(Some(HTTP_TIMEOUT))
        .map_err(|error| format!("set write timeout: {error}"))?;
    stream
        .set_read_timeout(Some(HTTP_TIMEOUT))
        .map_err(|error| format!("set read timeout: {error}"))?;

    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || method != "GET" {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|error| format!("write {method} {path} to {}: {error}", socket.display()))?;

    let mut raw = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                raw.extend_from_slice(&buffer[..count]);
                if raw.len() > MAX_RESPONSE_BYTES {
                    return Err(format!(
                        "response from {} exceeds {MAX_RESPONSE_BYTES} bytes",
                        socket.display()
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(format!(
                    "read {method} {path} from {}: {error}",
                    socket.display()
                ));
            }
        }
    }
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response: missing header terminator".to_owned())?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "malformed HTTP response headers".to_owned())?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "malformed HTTP response: missing status line".to_owned())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed HTTP status line {status_line:?}"))?
        .parse::<u16>()
        .map_err(|_| format!("malformed HTTP status code in {status_line:?}"))?;

    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }

    let body = &raw[header_end + 4..];
    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map(|(_, value)| {
            value
                .parse::<usize>()
                .map_err(|_| format!("invalid Content-Length {value:?}"))
        })
        .transpose()?;
    let chunked = headers.iter().any(|(name, value)| {
        name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    let decoded = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = content_length {
        if body.len() < length {
            return Err(format!(
                "truncated response body: expected {length} bytes, got {}",
                body.len()
            ));
        }
        body[..length].to_vec()
    } else {
        body.to_vec()
    };

    Ok(HttpResponse {
        status,
        headers,
        body: decoded,
    })
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| "malformed chunked response: missing size line".to_owned())?;
        let size_line = std::str::from_utf8(&data[..line_end])
            .map_err(|_| "malformed chunked response size line".to_owned())?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("invalid chunk size {size_text:?}"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(output);
        }
        if data.len() < size + 2 {
            return Err("truncated chunked response body".to_owned());
        }
        output.extend_from_slice(&data[..size]);
        if &data[size..size + 2] != b"\r\n" {
            return Err("malformed chunked response: missing chunk terminator".to_owned());
        }
        data = &data[size + 2..];
        if output.len() > MAX_RESPONSE_BYTES {
            return Err("chunked response body exceeds limit".to_owned());
        }
    }
}

/// Cookie jar keyed by cookie name, merging `Set-Cookie` headers from every
/// response absorbed.
#[derive(Debug, Default, Clone)]
pub struct CookieJar {
    values: BTreeMap<String, String>,
}

impl CookieJar {
    pub fn absorb(&mut self, response: &HttpResponse) {
        for text in response.headers_named("set-cookie") {
            let pair = text.split(';').next().unwrap_or("").trim();
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let cleared = text
                .to_ascii_lowercase()
                .split(';')
                .skip(1)
                .any(|part| part.trim() == "max-age=0");
            if value.is_empty() || cleared {
                self.values.remove(name);
            } else {
                self.values.insert(name.to_owned(), value.to_owned());
            }
        }
    }

    pub fn header(&self) -> Option<String> {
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

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }
}

/// GET request that panics with socket/path context on transport failure.
pub fn get(socket: &Path, path: &str) -> HttpResponse {
    request(socket, "GET", path, &[], b"").unwrap_or_else(|error| {
        panic!("GET {path} on {} failed: {error}", socket.display());
    })
}

/// GET carrying the jar's cookies.
pub fn get_with_cookie(socket: &Path, path: &str, jar: &CookieJar) -> HttpResponse {
    let outcome = match jar.header() {
        Some(cookie) => request(socket, "GET", path, &[("Cookie", cookie.as_str())], b""),
        None => request(socket, "GET", path, &[], b""),
    };
    outcome.unwrap_or_else(|error| {
        panic!("GET {path} on {} failed: {error}", socket.display());
    })
}

/// POST a JSON body with `Content-Type: application/json`.
pub fn post_json(socket: &Path, path: &str, body: &Value) -> HttpResponse {
    let payload = body.to_string();
    request(
        socket,
        "POST",
        path,
        &[("Content-Type", "application/json")],
        payload.as_bytes(),
    )
    .unwrap_or_else(|error| {
        panic!("POST {path} on {} failed: {error}", socket.display());
    })
}

/// POST an empty body (no content type).
pub fn post_empty(socket: &Path, path: &str) -> HttpResponse {
    request(socket, "POST", path, &[], b"").unwrap_or_else(|error| {
        panic!("POST {path} on {} failed: {error}", socket.display());
    })
}

/// DELETE request with no body.
pub fn delete(socket: &Path, path: &str) -> HttpResponse {
    request(socket, "DELETE", path, &[], b"").unwrap_or_else(|error| {
        panic!("DELETE {path} on {} failed: {error}", socket.display());
    })
}

/// POST a URL-encoded form, optionally with the jar's cookies.
pub fn post_form(socket: &Path, path: &str, form: &str, jar: Option<&CookieJar>) -> HttpResponse {
    let cookie = jar.and_then(|jar| jar.header());
    let mut headers = vec![("Content-Type", "application/x-www-form-urlencoded")];
    if let Some(cookie) = &cookie {
        headers.push(("Cookie", cookie.as_str()));
    }
    request(socket, "POST", path, &headers, form.as_bytes()).unwrap_or_else(|error| {
        panic!("POST {path} on {} failed: {error}", socket.display());
    })
}

/// Extracts the value of the `_csrf` hidden input from rendered HTML.
pub fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html
        .find(marker)
        .unwrap_or_else(|| panic!("no _csrf hidden input in HTML:\n{html}"))
        + marker.len();
    let end = start
        + html[start..]
            .find('"')
            .unwrap_or_else(|| panic!("unterminated _csrf value in HTML:\n{html}"));
    html[start..end].to_owned()
}

/// Opens a streaming GET request for SSE and returns the connected stream.
pub fn open_sse(socket: &Path, path: &str, cookie: &str) -> UnixStream {
    let mut stream = UnixStream::connect(socket).expect("connect SSE socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set SSE read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set SSE write timeout");
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nCookie: {cookie}\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .expect("write SSE request");
    stream.flush().expect("flush SSE request");
    stream
}

/// Reads from an SSE stream until `needle` appears or the bounded timeout
/// expires.
pub fn read_sse_until(stream: &mut UnixStream, raw: &mut Vec<u8>, needle: &str) {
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
