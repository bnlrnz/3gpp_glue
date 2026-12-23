#![allow(dead_code)]
//! Process-level test harness for the real `glue` executable.
//!
//! Each fixture owns a unique temporary directory containing the role config,
//! state dir, operator token file and Unix socket paths. [`RoleProcess`] spawns
//! `glue serve --role <role> -c <config>` with stdout/stderr redirected to
//! files (never pipes), waits for readiness over the real sockets and kills the
//! child on drop so a failing test cannot leak processes.
//!
//! The Unix HTTP/1.1 client below is deliberately small and synchronous: it
//! supports GET/POST, repeated headers such as `Set-Cookie`, a cookie jar and
//! both `Content-Length` and chunked response bodies.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use glue_core::config::Role;
use serde_json::Value;
use tempfile::TempDir;

/// Operator token written to each auth-enabled role's secret file.
pub const OPERATOR_TOKEN: &str = "test-operator-secret";

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

static LOG_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A role configuration and its isolated temporary directories.
pub struct RoleFixture {
    _dir: TempDir,
    pub role: Role,
    pub state_dir: PathBuf,
    pub public_socket: Option<PathBuf>,
    pub internal_socket: PathBuf,
    pub secret_path: PathBuf,
    pub config_path: PathBuf,
    logs_dir: PathBuf,
    peers: Vec<(String, PathBuf)>,
}

impl RoleFixture {
    /// Creates a valid config for `role` with public/internal sockets and auth
    /// for the public operator roles (Hub, Specs, SCAS, SA3) and the direct
    /// Phase 6 session runner. For role `session`, `state_dir` is a synthetic
    /// portable meeting folder (`meeting.json`, `mirko.sqlite` and layout)
    /// backed by an empty local source directory.
    pub fn new(role: Role) -> Self {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = dir.path().to_path_buf();
        assert!(
            root.is_absolute(),
            "temp dir must be absolute: {}",
            root.display()
        );
        let state_dir = root.join("state");
        let public_socket = role
            .allows_public_listener()
            .then(|| root.join("run/public.sock"));
        let internal_socket = root.join("run/internal.sock");
        let secret_path = root.join("operator.token");
        if role.requires_operator_auth() || role == Role::Session {
            fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n"))
                .expect("write operator token file");
        }
        if role == Role::Session {
            let source_dir = root.join("source");
            fs::create_dir_all(&source_dir).expect("create synthetic meeting source");
            let meeting_config = serde_json::json!({
                "schema_version": 1,
                "meeting": {
                    "id": "SA3#900",
                    "title": "SA3#900 Synthetic Fictional Meeting",
                    "timezone": "UTC",
                    "days": ["2026-10-16"],
                    "tdoc_series_prefix": "S3-26"
                },
                "source": {
                    "kind": "local",
                    "protocol": "ftp",
                    "host": "local.invalid",
                    "port": 21,
                    "base_path": source_dir.to_string_lossy(),
                    "username": "anonymous"
                }
            });
            glue_meetings::folder::MeetingFolder::create(&state_dir, meeting_config)
                .expect("create synthetic session meeting folder");
        }
        let logs_dir = root.join("logs");
        fs::create_dir_all(&logs_dir).expect("create log dir");
        let fixture = Self {
            _dir: dir,
            role,
            state_dir,
            public_socket,
            internal_socket,
            secret_path,
            config_path: root.join("role.toml"),
            logs_dir,
            peers: Vec::new(),
        };
        fixture.write_config();
        fixture
    }

    /// Temporary root directory containing the config, state, logs and sockets.
    pub fn root(&self) -> &Path {
        self._dir.path()
    }

    /// Removes the public listener (only valid for roles where it is optional,
    /// such as the Meetings supervisor).
    pub fn without_public(mut self) -> Self {
        self.public_socket = None;
        self.write_config();
        self
    }

    /// Configures `[hub.peers]` entries and rewrites the config file.
    pub fn with_peers(mut self, peers: &[(&str, &Path)]) -> Self {
        self.peers = peers
            .iter()
            .map(|(name, path)| ((*name).to_owned(), path.to_path_buf()))
            .collect();
        self.write_config();
        self
    }

    fn config_toml(&self) -> String {
        let mut toml = format!(
            "role = \"{}\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            self.role.as_str(),
            self.state_dir.display(),
            self.internal_socket.display()
        );
        if let Some(public) = &self.public_socket {
            toml.push_str(&format!("public_listener = \"{}\"\n", public.display()));
        }
        if self.role.requires_operator_auth() || self.role == Role::Session {
            toml.push_str(&format!(
                "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
                self.secret_path.display()
            ));
        }
        if !self.peers.is_empty() {
            toml.push_str("\n[hub.peers]\n");
            for (name, path) in &self.peers {
                toml.push_str(&format!("{name} = \"{}\"\n", path.display()));
            }
        }
        toml
    }

    fn write_config(&self) {
        fs::write(&self.config_path, self.config_toml()).expect("write role config");
    }
}

/// A spawned `glue serve` child process plus captured stderr.
pub struct RoleProcess {
    pub role: Role,
    pub internal_socket: PathBuf,
    pub public_socket: Option<PathBuf>,
    stderr_path: PathBuf,
    child: Option<Child>,
}

impl RoleProcess {
    /// Spawns the real `glue` binary for the fixture without waiting for
    /// readiness.
    pub fn spawn(fixture: &RoleFixture) -> Self {
        let sequence = LOG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let stderr_path = fixture.logs_dir.join(format!("glue-{sequence}.stderr.log"));
        let stderr_file = File::create(&stderr_path).expect("create stderr log");
        let child = Command::new(env!("CARGO_BIN_EXE_glue"))
            .args(["serve", "--role", fixture.role.as_str()])
            .arg("-c")
            .arg(&fixture.config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .unwrap_or_else(|error| panic!("spawn glue role {}: {error}", fixture.role));
        Self {
            role: fixture.role,
            internal_socket: fixture.internal_socket.clone(),
            public_socket: fixture.public_socket.clone(),
            stderr_path,
            child: Some(child),
        }
    }

    /// Spawns the direct single-session CLI runner:
    /// `glue meeting --session <id> --config <session-config>`.
    pub fn spawn_meeting(fixture: &RoleFixture, session_id: &str) -> Self {
        assert_eq!(fixture.role, Role::Session);
        let sequence = LOG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let stderr_path = fixture.logs_dir.join(format!("glue-{sequence}.stderr.log"));
        let stderr_file = File::create(&stderr_path).expect("create stderr log");
        let child = Command::new(env!("CARGO_BIN_EXE_glue"))
            .args(["meeting", "--session", session_id, "--config"])
            .arg(&fixture.config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn glue meeting session runner");
        Self {
            role: fixture.role,
            internal_socket: fixture.internal_socket.clone(),
            public_socket: fixture.public_socket.clone(),
            stderr_path,
            child: Some(child),
        }
    }

    /// PID of the spawned child while it is still tracked by this fixture.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Spawns the child and waits until health checks succeed on its listeners.
    pub fn start(fixture: &RoleFixture) -> Self {
        let mut process = Self::spawn(fixture);
        process.wait_ready();
        process
    }

    /// Polls the socket files and `/internal/v1/health` (plus public `/healthz`
    /// when configured) until the role is ready or the timeout expires.
    pub fn wait_ready(&mut self) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            let exited = match self.child.as_mut() {
                Some(child) => child.try_wait().expect("poll glue process"),
                None => None,
            };
            if let Some(status) = exited {
                let stderr = self.read_stderr();
                self.child = None;
                panic!(
                    "glue role {} exited before becoming ready: {status}\nstderr:\n{stderr}",
                    self.role
                );
            }
            if let Err(error) = self.readiness_error() {
                if Instant::now() >= deadline {
                    panic!(
                        "glue role {} not ready within {WAIT_TIMEOUT:?}: {error}\nstderr:\n{}",
                        self.role,
                        self.read_stderr()
                    );
                }
            } else {
                return;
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
        let response = request(
            &self.internal_socket,
            "GET",
            "/internal/v1/health",
            &[],
            b"",
        )?;
        if response.status != 200 {
            return Err(format!(
                "internal health returned HTTP {}: {}",
                response.status,
                response.text()
            ));
        }
        let health: Value = serde_json::from_slice(&response.body)
            .map_err(|error| format!("internal health invalid JSON: {error}"))?;
        if health["status"] != "ok" || health["role"] != self.role.as_str() {
            return Err(format!("unexpected internal health payload: {health}"));
        }
        if let Some(public_socket) = &self.public_socket {
            if !public_socket.exists() {
                return Err(format!("public socket {} missing", public_socket.display()));
            }
            let response = request(public_socket, "GET", "/healthz", &[], b"")?;
            if response.status != 200 {
                return Err(format!(
                    "public health returned HTTP {}: {}",
                    response.status,
                    response.text()
                ));
            }
            let health: Value = serde_json::from_slice(&response.body)
                .map_err(|error| format!("public health invalid JSON: {error}"))?;
            let expected_status = if self.role == Role::Scas {
                "degraded"
            } else {
                "ok"
            };
            if health["status"] != expected_status || health["role"] != self.role.as_str() {
                return Err(format!("unexpected public health payload: {health}"));
            }
            if self.role == Role::Scas
                && ["documents", "tests", "links", "ais_refinements"]
                    .iter()
                    .any(|counter| health["counts"][counter] != 0)
            {
                return Err(format!(
                    "unexpected degraded SCAS public health counts: {health}"
                ));
            }
        }
        Ok(())
    }

    /// Sends SIGTERM, waits for a clean exit (status 0) and asserts both Unix
    /// socket files were removed.
    pub fn shutdown(mut self) {
        let pid = self.child.as_ref().expect("glue process is running").id();
        let kill_status = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("invoke kill -TERM");
        assert!(
            kill_status.success(),
            "kill -TERM {pid} failed: {kill_status}"
        );
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        loop {
            let exited = self
                .child
                .as_mut()
                .expect("glue process is running")
                .try_wait()
                .expect("poll glue shutdown");
            if let Some(status) = exited {
                let stderr = self.read_stderr();
                self.child = None;
                assert!(
                    status.success(),
                    "glue role {} exited with {status} after SIGTERM\nstderr:\n{stderr}",
                    self.role
                );
                break;
            }
            if Instant::now() >= deadline {
                panic!(
                    "glue role {} did not exit within {SHUTDOWN_TIMEOUT:?} after SIGTERM\nstderr:\n{}",
                    self.role,
                    self.read_stderr()
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
        assert!(
            !self.internal_socket.exists(),
            "internal socket {} still exists after clean shutdown",
            self.internal_socket.display()
        );
        if let Some(public_socket) = &self.public_socket {
            assert!(
                !public_socket.exists(),
                "public socket {} still exists after clean shutdown",
                public_socket.display()
            );
        }
    }

    /// Captured stderr of this process (for failure diagnostics).
    pub fn stderr(&self) -> String {
        self.read_stderr()
    }

    fn read_stderr(&self) -> String {
        fs::read_to_string(&self.stderr_path)
            .unwrap_or_else(|error| format!("<could not read stderr log: {error}>"))
    }
}

impl Drop for RoleProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Polls `probe` until it returns `Ok(Some(value))`, sleeping between attempts.
/// `Err`/`Ok(None)` keep polling and are reported if the bounded timeout is hit.
pub fn poll_until<T>(description: &str, mut probe: impl FnMut() -> Result<Option<T>, String>) -> T {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    let mut last_error: Option<String> = None;
    loop {
        match probe() {
            Ok(Some(value)) => return value,
            Ok(None) => {}
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= deadline {
            let detail = last_error.unwrap_or_else(|| String::from("condition not met yet"));
            panic!("timed out after {WAIT_TIMEOUT:?} waiting for {description}: {detail}");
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
