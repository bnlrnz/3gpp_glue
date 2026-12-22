//! S5-14 offline process-level tests for `glue mcp`.
//!
//! Stdio tests drive the real binary with piped stdin/stdout and assert stdout
//! contains only compact JSON-RPC response lines. The HTTP test binds an
//! ephemeral loopback port, exercises `POST /mcp`, `POST /` and `GET /health`,
//! then terminates the child with SIGTERM and confirms it is gone. No test
//! contacts an external network.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::tempdir;

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

fn write_sa3_config(root: &Path, state_dir: &Path) -> PathBuf {
    let public_socket = root.join("run/public.sock");
    let internal_socket = root.join("run/internal.sock");
    let token = root.join("operator.token");
    fs::write(&token, "test-operator-secret\n").expect("write token");
    let config_path = root.join("sa3.toml");
    fs::write(
        &config_path,
        format!(
            "role = \"sa3\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
            state_dir.display(),
            public_socket.display(),
            internal_socket.display(),
            token.display()
        ),
    )
    .expect("write sa3 config");
    config_path
}

fn write_stats_config(root: &Path) -> PathBuf {
    let state_dir = root.join("stats-state");
    let internal_socket = root.join("stats-run/internal.sock");
    let config_path = root.join("stats.toml");
    fs::write(
        &config_path,
        format!(
            "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            state_dir.display(),
            internal_socket.display()
        ),
    )
    .expect("write stats config");
    config_path
}

fn run_glue_owned(args: &[String]) -> Output {
    Command::new(glue())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run glue")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct ChildGuard {
    child: Option<Child>,
    pid: u32,
}

impl ChildGuard {
    fn spawn(command: &mut Command) -> Self {
        let child = command.spawn().expect("spawn glue mcp");
        let pid = child.id();
        Self {
            child: Some(child),
            pid,
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child running")
    }

    /// Sends SIGTERM, waits for clean exit and confirms the PID is gone.
    fn terminate(mut self) -> ExitStatus {
        let mut child = self.child.take().expect("child running");
        let kill_status = Command::new("kill")
            .args(["-TERM", &self.pid.to_string()])
            .status()
            .expect("invoke kill -TERM");
        assert!(
            kill_status.success(),
            "kill -TERM {} failed: {kill_status}",
            self.pid
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait().expect("poll child") {
                Some(status) => {
                    let probe = Command::new("kill")
                        .args(["-0", &self.pid.to_string()])
                        .stderr(Stdio::null())
                        .status()
                        .expect("invoke kill -0");
                    assert!(
                        !probe.success(),
                        "glue mcp process {} still exists after wait",
                        self.pid
                    );
                    return status;
                }
                None => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("glue mcp did not exit after SIGTERM");
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn process_socket_fds(pid: u32) -> Vec<String> {
    let mut sockets = Vec::new();
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return sockets;
    };
    for entry in entries.flatten() {
        if let Ok(target) = fs::read_link(entry.path()) {
            let text = target.to_string_lossy();
            if text.starts_with("socket:[") {
                sockets.push(text.into_owned());
            }
        }
    }
    sockets
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
    listener.local_addr().expect("ephemeral addr").port()
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|error| format!("connect 127.0.0.1:{port}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("set read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("set write timeout: {error}"))?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|error| format!("write {method} {path}: {error}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|error| format!("read {method} {path}: {error}"))?;
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            format!(
                "malformed HTTP response: {:?}",
                String::from_utf8_lossy(&raw)
            )
        })?;
    let head_text = String::from_utf8_lossy(&raw[..header_end]);
    let status = head_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line in {head_text:?}"))?;
    let content_length = head_text
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
    let body_bytes = &raw[header_end + 4..];
    let body = match content_length {
        Some(length) if body_bytes.len() >= length => body_bytes[..length].to_vec(),
        _ => body_bytes.to_vec(),
    };
    Ok((status, body))
}

#[test]
fn mcp_help_and_usage_errors() {
    let output = run_glue_owned(&["mcp".to_owned(), "--help".to_owned()]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let usage = stdout(&output);
    assert!(usage.contains("glue mcp"), "usage: {usage}");
    assert!(usage.contains("--http"), "usage: {usage}");

    let dir = tempdir().expect("tempdir");
    let config = write_sa3_config(dir.path(), &dir.path().join("state"));

    let output = run_glue_owned(&["mcp".to_owned()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("usage:"), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("missing `-c <config>`"),
        "{}",
        stderr(&output)
    );

    for address in [
        "0.0.0.0:5555",
        "[::]:5555",
        "192.168.1.10:5555",
        "127.0.0.2:5555",
        "localhost:5555",
        "127.0.0.1",
        "not-an-address",
    ] {
        let output = run_glue_owned(&[
            "mcp".to_owned(),
            "-c".to_owned(),
            config.display().to_string(),
            "--http".to_owned(),
            address.to_owned(),
        ]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "--http {address} should be a usage error: stderr={}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "--http {address} wrote stdout");
        let error = stderr(&output);
        assert!(error.contains("usage:"), "{}", error);
        assert!(
            error.contains("loopback") || error.contains("invalid `--http`"),
            "{error}"
        );
    }

    let output = run_glue_owned(&[
        "mcp".to_owned(),
        "-c".to_owned(),
        config.display().to_string(),
        "--unknown".to_owned(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("unknown option `--unknown`"));
}

#[test]
fn mcp_role_mismatch_and_runtime_errors_exit_1() {
    let dir = tempdir().expect("tempdir");
    let stats_config = write_stats_config(dir.path());
    let output = run_glue_owned(&[
        "mcp".to_owned(),
        "-c".to_owned(),
        stats_config.display().to_string(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(stdout(&output).is_empty());
    let error = stderr(&output);
    assert!(error.contains("error:"), "{error}");
    assert!(error.contains("expected `sa3`"), "{error}");
    assert!(error.contains("stats"), "{error}");

    let missing_config = dir.path().join("missing.toml");
    let output = run_glue_owned(&[
        "mcp".to_owned(),
        "-c".to_owned(),
        missing_config.display().to_string(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("error:"));

    // A state directory that is a regular file fails runtime construction
    // with exit 1 (config itself is structurally valid).
    let blocked_state = dir.path().join("state-file");
    fs::write(&blocked_state, "not a directory").expect("write state file");
    let bad_state_config = write_sa3_config(dir.path(), &blocked_state);
    let output = run_glue_owned(&[
        "mcp".to_owned(),
        "-c".to_owned(),
        bad_state_config.display().to_string(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(stdout(&output).is_empty());
    assert!(stderr(&output).contains("error:"));
}

#[test]
fn mcp_stdio_accepts_config_forms_and_exits_0_on_eof() {
    let dir = tempdir().expect("tempdir");
    let config = write_sa3_config(dir.path(), &dir.path().join("state"));
    let config_text = config.display().to_string();
    let invocations = [
        vec!["-c".to_owned(), config_text.clone(), "mcp".to_owned()],
        vec!["--config".to_owned(), config_text.clone(), "mcp".to_owned()],
        vec![format!("--config={config_text}"), "mcp".to_owned()],
        vec!["mcp".to_owned(), "-c".to_owned(), config_text.clone()],
        vec!["mcp".to_owned(), "--config".to_owned(), config_text.clone()],
        vec!["mcp".to_owned(), format!("--config={config_text}")],
        vec!["mcp".to_owned(), format!("-c={config_text}")],
    ];
    for args in invocations {
        let output = run_glue_owned(&args);
        assert!(
            output.status.success(),
            "args={args:?} status={:?}\nstdout={}\nstderr={}",
            output.status.code(),
            stdout(&output),
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "args={args:?} wrote stdout");
        assert!(stderr(&output).is_empty(), "args={args:?} wrote stderr");
    }
}

#[test]
fn mcp_stdio_serves_json_rpc_and_keeps_stdout_clean() {
    let dir = tempdir().expect("tempdir");
    let config = write_sa3_config(dir.path(), &dir.path().join("state"));
    let mut command = Command::new(glue());
    command
        .args(["mcp", "-c"])
        .arg(&config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut guard = ChildGuard::spawn(&mut command);
    let pid = guard.pid;
    let mut stdin = guard.child_mut().stdin.take().expect("stdin pipe");
    let stdout_pipe = guard.child_mut().stdout.take().expect("stdout pipe");
    let mut stderr_pipe = guard.child_mut().stderr.take().expect("stderr pipe");
    let mut reader = BufReader::new(stdout_pipe);

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "mcp-cli-test", "version": "1" }
        }
    });
    writeln!(stdin, "{initialize}").expect("write initialize");
    stdin.flush().expect("flush initialize");

    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read initialize response");
    assert!(!first_line.is_empty(), "no initialize response");
    assert!(!first_line.trim_end().contains('\r'));
    let first: Value = serde_json::from_str(first_line.trim_end())
        .unwrap_or_else(|error| panic!("initialize response not JSON: {error}\n{first_line:?}"));
    assert_eq!(
        first_line.trim_end(),
        serde_json::to_string(&first).expect("compact")
    );
    assert_eq!(first["jsonrpc"], "2.0");
    assert_eq!(first["id"], 1);
    assert_eq!(first["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        first["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    assert_eq!(first["result"]["serverInfo"]["name"], "SA3 MCP");
    assert_eq!(
        first["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(first["result"]["instructions"]
        .as_str()
        .is_some_and(|text| !text.is_empty()));

    // Stdio mode must not bind any TCP socket (no socket fds at all).
    let sockets = process_socket_fds(pid);
    assert!(
        sockets.is_empty(),
        "stdio mcp process unexpectedly owns sockets: {sockets:?}"
    );

    let requests = [
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": "ping-2", "method": "ping" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "search", "arguments": { "query": "x" } } }),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "does/not/exist" }),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "no-such-tool", "arguments": {} } }),
    ];
    for request in &requests {
        writeln!(stdin, "{request}").expect("write request");
    }
    writeln!(stdin, "{{not valid json").expect("write invalid json");
    writeln!(stdin).expect("write blank line");
    stdin.flush().expect("flush requests");
    drop(stdin);

    let mut remaining = String::new();
    reader
        .read_to_string(&mut remaining)
        .expect("read remaining stdout");
    let status = guard.child_mut().wait().expect("wait child");
    guard.child = None;
    let mut stderr_text = String::new();
    stderr_pipe
        .read_to_string(&mut stderr_text)
        .expect("read stderr");
    assert!(status.success(), "stdio mcp exited with {status}");
    assert!(
        stderr_text.is_empty(),
        "stdio mode wrote stderr: {stderr_text:?}"
    );

    // Six responses: ping, tools/list, tools/call tool result, unknown
    // method, unknown tool and parse error. The notification and blank line
    // produce no output.
    let lines: Vec<&str> = remaining.lines().collect();
    assert_eq!(lines.len(), 6, "unexpected stdout lines: {lines:?}");
    let parsed: Vec<Value> = lines
        .iter()
        .map(|line| {
            let value: Value = serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON: {error}\n{line:?}"));
            assert_eq!(*line, serde_json::to_string(&value).expect("compact"));
            value
        })
        .collect();

    assert_eq!(parsed[0]["id"], "ping-2");
    assert_eq!(parsed[0]["result"], json!({}));

    assert_eq!(parsed[1]["id"], 3);
    let tool_names: Vec<&str> = parsed[1]["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(tool_names, vec!["meetings", "table", "search", "fetch"]);

    // Real `search` with no selected meeting returns a tool-level error.
    assert_eq!(parsed[2]["id"], 4);
    assert!(parsed[2].get("error").is_none());
    assert_eq!(parsed[2]["result"]["isError"], true);
    let search_error: Value = serde_json::from_str(
        parsed[2]["result"]["content"][0]["text"]
            .as_str()
            .expect("text"),
    )
    .expect("search error JSON");
    assert!(search_error["error"]
        .as_str()
        .expect("error")
        .contains("no meeting is selected"));

    assert_eq!(parsed[3]["id"], 5);
    assert_eq!(parsed[3]["error"]["code"], -32601);

    assert_eq!(parsed[4]["id"], 6);
    assert_eq!(parsed[4]["error"]["code"], -32602);

    assert_eq!(parsed[5]["id"], Value::Null);
    assert_eq!(parsed[5]["error"]["code"], -32700);
    assert!(!remaining.contains("listening"));
}

#[test]
fn mcp_http_serves_loopback_json_rpc_and_shuts_down_cleanly() {
    let dir = tempdir().expect("tempdir");
    let config = write_sa3_config(dir.path(), &dir.path().join("state"));
    let port = free_loopback_port();
    let mut command = Command::new(glue());
    command
        .args(["mcp", "-c"])
        .arg(&config)
        .args(["--http", &format!("127.0.0.1:{port}")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut guard = ChildGuard::spawn(&mut command);
    let mut stdout_pipe = guard.child_mut().stdout.take().expect("stdout pipe");
    let mut stderr_pipe = guard.child_mut().stderr.take().expect("stderr pipe");

    let deadline = Instant::now() + Duration::from_secs(10);
    let health = loop {
        if let Some(status) = guard.child_mut().try_wait().expect("poll child") {
            let mut error_text = String::new();
            let _ = stderr_pipe.read_to_string(&mut error_text);
            panic!("glue mcp --http exited early with {status}: {error_text}");
        }
        if let Ok((200, body)) = http_request(port, "GET", "/health", b"") {
            break serde_json::from_slice::<Value>(&body).expect("health JSON");
        }
        if Instant::now() >= deadline {
            panic!("glue mcp --http did not become ready on 127.0.0.1:{port}");
        }
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "sa3");
    assert_eq!(health["service"], "mcp");
    assert_eq!(health["server"], "SA3 MCP");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "http-test", "version": "1" } }
    });
    let (status, body) = http_request(port, "POST", "/mcp", initialize.to_string().as_bytes())
        .expect("POST /mcp initialize");
    assert_eq!(status, 200);
    let response: Value = serde_json::from_slice(&body).expect("initialize response JSON");
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(response["result"]["serverInfo"]["name"], "SA3 MCP");

    let ping = json!({ "jsonrpc": "2.0", "id": "http-ping", "method": "ping" });
    let (status, body) =
        http_request(port, "POST", "/mcp", ping.to_string().as_bytes()).expect("POST ping");
    assert_eq!(status, 200);
    let response: Value = serde_json::from_slice(&body).expect("ping response JSON");
    assert_eq!(response["id"], "http-ping");
    assert_eq!(response["result"], json!({}));

    // `POST /` is an alias for `/mcp`.
    let alias_ping = json!({ "jsonrpc": "2.0", "id": 9, "method": "ping" });
    let (status, body) =
        http_request(port, "POST", "/", alias_ping.to_string().as_bytes()).expect("POST / ping");
    assert_eq!(status, 200);
    let response: Value = serde_json::from_slice(&body).expect("alias ping JSON");
    assert_eq!(response["id"], 9);
    assert_eq!(response["result"], json!({}));

    // Notifications return 202 Accepted with an empty body.
    let notification = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let (status, body) = http_request(port, "POST", "/mcp", notification.to_string().as_bytes())
        .expect("POST notification");
    assert_eq!(status, 202);
    assert!(body.is_empty(), "notification body: {body:?}");

    // Invalid JSON is HTTP 400 with a JSON-RPC parse error body.
    let (status, body) =
        http_request(port, "POST", "/mcp", b"{not json").expect("POST invalid JSON");
    assert_eq!(status, 400);
    let response: Value = serde_json::from_slice(&body).expect("parse error JSON");
    assert_eq!(response["id"], Value::Null);
    assert_eq!(response["error"]["code"], -32700);

    // JSON-RPC errors return HTTP 200 with the error object.
    let unknown = json!({ "jsonrpc": "2.0", "id": 7, "method": "does/not/exist" });
    let (status, body) = http_request(port, "POST", "/mcp", unknown.to_string().as_bytes())
        .expect("POST unknown method");
    assert_eq!(status, 200);
    let response: Value = serde_json::from_slice(&body).expect("unknown method JSON");
    assert_eq!(response["id"], 7);
    assert_eq!(response["error"]["code"], -32601);

    let list = json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/list" });
    let (status, body) =
        http_request(port, "POST", "/mcp", list.to_string().as_bytes()).expect("POST tools/list");
    assert_eq!(status, 200);
    let response: Value = serde_json::from_slice(&body).expect("tools/list JSON");
    let tool_names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(tool_names, vec!["meetings", "table", "search", "fetch"]);

    // HTTP tool calls use the same real backend and return a tool-level error
    // when no meeting is selected (no network access).
    let search_call = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": { "name": "search", "arguments": { "query": "x" } }
    });
    let (status, body) = http_request(port, "POST", "/mcp", search_call.to_string().as_bytes())
        .expect("POST tools/call search");
    assert_eq!(status, 200);
    let response: Value = serde_json::from_slice(&body).expect("tools/call JSON");
    assert_eq!(response["id"], 10);
    assert!(response.get("error").is_none());
    assert_eq!(response["result"]["isError"], true);
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .expect("text")
        .contains("no meeting is selected"));

    let status = guard.terminate();
    assert!(status.success(), "HTTP mcp exited with {status}");
    let mut stdout_text = String::new();
    let mut stderr_text = String::new();
    stdout_pipe
        .read_to_string(&mut stdout_text)
        .expect("read stdout");
    stderr_pipe
        .read_to_string(&mut stderr_text)
        .expect("read stderr");
    assert!(
        stdout_text.is_empty(),
        "HTTP mode wrote logs to stdout: {stdout_text:?}"
    );
    assert!(
        stderr_text.contains(&format!("glue mcp listening http=127.0.0.1:{port}")),
        "missing listening line in stderr: {stderr_text:?}"
    );
}
