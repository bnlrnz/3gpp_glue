//! Offline integration tests for the Hub jobs/actions engine (`hub_actions`).
//!
//! All peers are local fakes: Unix-socket SCAS servers and loopback HTTP
//! servers on ephemeral ports. Commands are fixed-argv `/bin/sh -c` fixtures
//! with short sleeps. No real network or external state is touched.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glue_core::config::{Config, HubAction};
use glue_core::ops::OperationStatus;
use glue_web::hub::{HubRuntime, HUB_SOURCE};
use glue_web::hub_actions::{
    action_resource, job_resource, sanitize_trigger, scas_new_documents, HubActions,
    HubActionsError, HUB_ACTION_OPERATION_KIND, HUB_JOB_OPERATION_KIND,
};
use serde_json::{json, Value};

const OPERATOR_TOKEN: &str = "glue-hub-actions-test-token";

fn hub_config(root: &Path, extra: &str) -> Config {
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

fn open_actions(config: &Config) -> (Arc<HubRuntime>, HubActions) {
    open_actions_with_poll(config, Duration::from_millis(50))
}

fn open_actions_with_poll(config: &Config, poll: Duration) -> (Arc<HubRuntime>, HubActions) {
    let peers = config
        .hub
        .as_ref()
        .map(|hub| hub.peers.clone())
        .unwrap_or_default();
    let runtime = Arc::new(HubRuntime::open(&config.state_dir, peers).expect("hub runtime"));
    let actions = HubActions::new(config, Arc::clone(&runtime))
        .expect("hub actions")
        .with_scas_poll_interval(poll)
        .with_specs_poll_interval(poll);
    (runtime, actions)
}

fn wait_terminal(actions: &HubActions, id: i64) -> glue_core::ops::Operation {
    actions
        .wait(id, Duration::from_secs(10))
        .expect("wait operation")
        .expect("operation terminates")
}

// ---------------------------------------------------------------------------
// Fake HTTP/Unix servers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

#[derive(Debug, Clone)]
struct RawResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl RawResponse {
    fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            content_type: "application/json".to_owned(),
            body: serde_json::to_vec(value).expect("encode response JSON"),
        }
    }

    fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".to_owned(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn bytes(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type: "application/octet-stream".to_owned(),
            body,
        }
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn read_http_request<S: Read>(stream: &mut S) -> Option<RecordedRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(position) = find_header_end(&buffer) {
                    break position;
                }
                if buffer.len() > 64 * 1024 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let first_line = lines.next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    Some(RecordedRequest {
        method,
        target,
        headers,
        body,
    })
}

fn write_http_response<S: Write>(stream: &mut S, response: &RawResponse) {
    let reason = match response.status {
        200 => "OK",
        202 => "Accepted",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

struct FakeHttp {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeHttp {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> RawResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake HTTP");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let addr = listener.local_addr().expect("fake HTTP addr");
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
                        let Some(request) = read_http_request(&mut stream) else {
                            continue;
                        };
                        let response = handler(&request);
                        requests_thread
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .push(request);
                        write_http_response(&mut stream, &response);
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

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn wait_for_requests(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.requests().len() >= count {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("expected at least {count} HTTP request(s)");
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

struct FakeScas {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeScas {
    fn start<F>(socket: PathBuf, handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> RawResponse + Send + Sync + 'static,
    {
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).expect("SCAS socket parent");
        }
        let listener = UnixListener::bind(&socket).expect("bind fake SCAS socket");
        listener.set_nonblocking(true).expect("nonblocking SCAS");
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
                        let Some(request) = read_http_request(&mut stream) else {
                            continue;
                        };
                        let response = handler(&request);
                        requests_thread
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .push(request);
                        write_http_response(&mut stream, &response);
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

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

impl Drop for FakeScas {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

// ---------------------------------------------------------------------------
// Job tests
// ---------------------------------------------------------------------------

#[test]
fn command_job_success_records_result_status_and_events() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.greet]
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'hello hub'"]
"#,
    );
    let (runtime, actions) = open_actions(&config);

    let op = actions.submit_job("greet", "operator").expect("submit job");
    assert_eq!(op.kind, HUB_JOB_OPERATION_KIND);
    assert_eq!(op.resource.as_deref(), Some(job_resource("greet").as_str()));
    assert_eq!(op.requested_by.as_deref(), Some("operator"));
    let params: Value =
        serde_json::from_str(op.params_json.as_deref().expect("params")).expect("params json");
    assert_eq!(params, json!({"job": "greet", "trigger": "operator"}));
    assert_eq!(op.status, OperationStatus::Queued);

    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(finished.result.as_deref(), Some("hello hub"));
    assert_eq!(finished.error, None);

    let latest = actions
        .latest_job("greet")
        .expect("latest job")
        .expect("present");
    assert_eq!(latest.id, op.id);
    assert_eq!(latest.status, OperationStatus::Succeeded);
    assert!(actions.active_job("greet").expect("active job").is_none());

    let stored = actions
        .operation(op.id)
        .expect("get operation")
        .expect("row");
    assert_eq!(stored.result.as_deref(), Some("hello hub"));
    assert_eq!(actions.operation(999_999).expect("missing op"), None);

    let events = runtime
        .runner()
        .events()
        .for_operation(op.id, 20)
        .expect("operation events");
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "operation.queued",
            "operation.started",
            "operation.succeeded"
        ]
    );
    assert!(events.iter().all(|event| event.source == HUB_SOURCE));
    assert!(events.iter().all(|event| event.operation_id == Some(op.id)));

    let listed = runtime.list_operations(10).expect("list operations");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, op.id);
}

#[test]
fn command_job_nonzero_exit_and_timeout_fail_with_bounded_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.fail]
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'bad output'; exit 3"]

[hub.jobs.slow]
type = "command"
timeout = 1
command = ["sh", "-c", "printf 'partial output'; sleep 5"]
"#,
    );
    let (runtime, actions) = open_actions(&config);

    let fail = actions.submit_job("fail", "operator").expect("submit fail");
    let failed = wait_terminal(&actions, fail.id);
    assert_eq!(failed.status, OperationStatus::Failed);
    assert_eq!(failed.result, None);
    let error = failed.error.expect("failure error");
    assert!(error.contains("exited with 3"), "{error}");
    assert!(error.contains("bad output"), "{error}");
    let events = runtime
        .runner()
        .events()
        .for_operation(fail.id, 20)
        .expect("events");
    assert_eq!(events.last().expect("last event").kind, "operation.failed");

    let started = Instant::now();
    let slow = actions.submit_job("slow", "operator").expect("submit slow");
    let timed_out = wait_terminal(&actions, slow.id);
    assert_eq!(timed_out.status, OperationStatus::Failed);
    let error = timed_out.error.expect("timeout error");
    assert!(error.contains("timed out after 1s"), "{error}");
    assert!(error.contains("partial output"), "{error}");
    assert!(error.len() <= glue_web::hub_actions::MAX_ERROR_BYTES);
    assert!(started.elapsed() >= Duration::from_secs(1));
}

// ---------------------------------------------------------------------------
// Action tests
// ---------------------------------------------------------------------------

#[test]
fn command_and_job_actions_status_helpers_and_unknown_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.wrap_me]
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'wrapped job output'"]

[hub.actions.echo]
label = "Echo"
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'hello action'"]

[hub.actions.fail]
label = "Fail"
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'action failure'; exit 3"]

[hub.actions.wrap]
label = "Wrap"
type = "job"
job = "wrap_me"
"#,
    );
    let (_runtime, actions) = open_actions(&config);

    let echo = actions
        .submit_action("echo", "operator", false)
        .expect("submit echo");
    assert_eq!(echo.kind, HUB_ACTION_OPERATION_KIND);
    assert_eq!(
        echo.resource.as_deref(),
        Some(action_resource("echo").as_str())
    );
    assert_eq!(echo.requested_by.as_deref(), Some("operator"));
    let params: Value =
        serde_json::from_str(echo.params_json.as_deref().expect("params")).expect("params json");
    assert_eq!(
        params,
        json!({"action": "echo", "type": "command", "trigger": "operator"})
    );
    let finished = wait_terminal(&actions, echo.id);
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(finished.result.as_deref(), Some("hello action"));
    assert_eq!(
        actions
            .latest_action("echo")
            .expect("latest")
            .expect("present")
            .id,
        echo.id
    );
    assert!(actions.active_action("echo").expect("active").is_none());
    assert!(actions
        .active_operation_for("echo")
        .expect("active generic")
        .is_none());

    let fail = actions
        .submit_action("fail", "operator", false)
        .expect("submit fail");
    let failed = wait_terminal(&actions, fail.id);
    assert_eq!(failed.status, OperationStatus::Failed);
    assert!(failed
        .error
        .as_deref()
        .expect("error")
        .contains("exited with 3"));
    assert_eq!(
        actions
            .latest_action("fail")
            .expect("latest fail")
            .expect("present")
            .status,
        OperationStatus::Failed
    );

    let wrap = actions
        .submit_action("wrap", "operator", false)
        .expect("submit wrap");
    assert_eq!(wrap.kind, HUB_ACTION_OPERATION_KIND);
    assert_eq!(
        wrap.resource.as_deref(),
        Some(job_resource("wrap_me").as_str())
    );
    let params: Value =
        serde_json::from_str(wrap.params_json.as_deref().expect("params")).expect("params json");
    assert_eq!(
        params,
        json!({
            "action": "wrap",
            "type": "job",
            "trigger": "operator",
            "job": "wrap_me"
        })
    );
    let finished = wait_terminal(&actions, wrap.id);
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(finished.result.as_deref(), Some("wrapped job output"));

    let latest_wrap = actions
        .latest_action("wrap")
        .expect("latest wrap")
        .expect("present");
    assert_eq!(latest_wrap.id, wrap.id);
    assert_eq!(latest_wrap.kind, HUB_ACTION_OPERATION_KIND);
    assert_eq!(
        latest_wrap.resource.as_deref(),
        Some(job_resource("wrap_me").as_str())
    );
    // No direct job run has happened; kind filtering keeps the job status empty.
    assert_eq!(actions.latest_job("wrap_me").expect("latest job"), None);

    match actions.submit_job("missing", "operator") {
        Err(HubActionsError::UnknownJob(name)) => assert_eq!(name, "missing"),
        other => panic!("expected UnknownJob, got {other:?}"),
    }
    match actions.submit_action("missing", "operator", false) {
        Err(HubActionsError::UnknownAction(name)) => assert_eq!(name, "missing"),
        other => panic!("expected UnknownAction, got {other:?}"),
    }
    assert!(matches!(
        actions.latest_job("missing"),
        Err(HubActionsError::UnknownJob(_))
    ));
    assert!(matches!(
        actions.latest_action("missing"),
        Err(HubActionsError::UnknownAction(_))
    ));
    assert!(matches!(
        actions.active_operation_for("missing"),
        Err(HubActionsError::UnknownOperation(_))
    ));
    assert!(matches!(
        actions.wait(999_999, Duration::from_millis(20)),
        Ok(None)
    ));
}

#[test]
fn confirm_action_rejects_without_creating_operation_or_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.actions.danger]
label = "Danger"
type = "command"
confirm = true
timeout = 5
command = ["sh", "-c", "printf 'confirmed'"]
"#,
    );
    let (runtime, actions) = open_actions(&config);

    match actions.submit_action("danger", "operator", false) {
        Err(HubActionsError::ConfirmationRequired) => {}
        other => panic!("expected ConfirmationRequired, got {other:?}"),
    }
    assert!(runtime.list_operations(10).expect("list").is_empty());
    assert!(runtime
        .runner()
        .ops()
        .active_for_resource(&action_resource("danger"))
        .expect("active lookup")
        .is_none());
    assert_eq!(actions.latest_action("danger").expect("latest"), None);

    let op = actions
        .submit_action("danger", "operator", true)
        .expect("confirmed submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(finished.result.as_deref(), Some("confirmed"));
}

#[test]
fn job_action_and_direct_job_share_resource_lock_and_report_busy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.slow_job]
type = "command"
timeout = 5
command = ["sh", "-c", "sleep 0.8; printf 'slow done'"]

[hub.actions.wrap_slow]
label = "Wrap slow"
type = "job"
job = "slow_job"
"#,
    );
    let (_runtime, actions) = open_actions(&config);

    let direct = actions
        .submit_job("slow_job", "operator")
        .expect("submit direct job");
    let active = actions
        .active_operation_for("slow_job")
        .expect("active lookup")
        .expect("active operation");
    assert_eq!(active.id, direct.id);
    assert!(active.status.is_active());
    assert_eq!(
        actions
            .latest_job("slow_job")
            .expect("latest")
            .expect("present")
            .id,
        direct.id
    );

    match actions.submit_action("wrap_slow", "operator", true) {
        Err(HubActionsError::Busy {
            resource,
            operation_id,
        }) => {
            assert_eq!(resource, job_resource("slow_job"));
            assert_eq!(operation_id, Some(direct.id));
        }
        other => panic!("expected Busy, got {other:?}"),
    }
    match actions.submit_job("slow_job", "operator") {
        Err(HubActionsError::Busy {
            resource,
            operation_id,
        }) => {
            assert_eq!(resource, job_resource("slow_job"));
            assert_eq!(operation_id, Some(direct.id));
        }
        other => panic!("expected Busy, got {other:?}"),
    }
    // Busy does not create another operation row.
    let finished_direct = wait_terminal(&actions, direct.id);
    assert_eq!(finished_direct.status, OperationStatus::Succeeded);
    assert_eq!(finished_direct.result.as_deref(), Some("slow done"));

    let action_op = actions
        .submit_action("wrap_slow", "operator", true)
        .expect("submit job action");
    match actions.submit_job("slow_job", "operator") {
        Err(HubActionsError::Busy {
            resource,
            operation_id,
        }) => {
            assert_eq!(resource, job_resource("slow_job"));
            assert_eq!(operation_id, Some(action_op.id));
        }
        other => panic!("expected Busy, got {other:?}"),
    }
    let finished_action = wait_terminal(&actions, action_op.id);
    assert_eq!(finished_action.status, OperationStatus::Succeeded);
    assert_eq!(finished_action.result.as_deref(), Some("slow done"));
    assert_eq!(
        actions
            .latest_action("wrap_slow")
            .expect("latest action")
            .expect("present")
            .id,
        action_op.id
    );
    assert_eq!(
        actions
            .latest_job("slow_job")
            .expect("latest job")
            .expect("present")
            .id,
        direct.id
    );
}

#[test]
fn trigger_labels_are_sanitized_and_truncated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.quick]
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'ok'"]
"#,
    );
    let (_runtime, actions) = open_actions(&config);

    let op = actions
        .submit_job("quick", "oper\u{0}\n\t\u{7}ator")
        .expect("submit");
    let params: Value =
        serde_json::from_str(op.params_json.as_deref().expect("params")).expect("params json");
    assert_eq!(params["trigger"], "operator");
    assert_eq!(op.requested_by.as_deref(), Some("operator"));
    wait_terminal(&actions, op.id);

    let unknown = actions
        .submit_job("quick", "\n\t\u{0}")
        .expect("submit unknown trigger");
    let params: Value =
        serde_json::from_str(unknown.params_json.as_deref().expect("params")).expect("params json");
    assert_eq!(params["trigger"], "unknown");
    assert_eq!(unknown.requested_by.as_deref(), Some("unknown"));
    wait_terminal(&actions, unknown.id);

    let long = "x".repeat(100);
    let truncated = actions
        .submit_job("quick", &long)
        .expect("submit long trigger");
    assert_eq!(
        truncated.requested_by.as_deref(),
        Some(sanitize_trigger(&long).as_str())
    );
    assert_eq!(truncated.requested_by.as_deref().map(str::len), Some(64));
    wait_terminal(&actions, truncated.id);
}

// ---------------------------------------------------------------------------
// HTTP action tests
// ---------------------------------------------------------------------------

#[test]
fn http_action_sends_json_and_reports_status_and_body() {
    let server = FakeHttp::start(|request| match request.target.as_str() {
        "/run?x=1" => RawResponse {
            status: 202,
            content_type: "text/plain".to_owned(),
            body: b"accepted body".to_vec(),
        },
        "/plain" => RawResponse {
            status: 200,
            content_type: "text/plain".to_owned(),
            body: b"plain ok".to_vec(),
        },
        _ => RawResponse::text(404, "not found"),
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let extra = format!(
        r#"
[hub.actions.notify]
label = "Notify"
type = "http"
timeout = 5
url = "{}"
method = "post"
headers = {{ X-Test = "abc", Authorization = "Bearer topsecret" }}
json = {{ documents = ["33.128"] }}

[hub.actions.plain]
type = "http"
timeout = 5
url = "{}"
method = "PUT"
headers = {{ Content-Type = "application/vnd.test+json" }}
body = "plain payload"
"#,
        server.url("/run?x=1"),
        server.url("/plain")
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions(&config);

    let op = actions
        .submit_action("notify", "operator", false)
        .expect("submit http action");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(
        finished.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished.error
    );
    assert_eq!(finished.result.as_deref(), Some("HTTP 202\naccepted body"));
    assert!(!finished
        .result
        .as_deref()
        .expect("result")
        .contains("topsecret"));
    assert_eq!(
        actions
            .latest_action("notify")
            .expect("latest")
            .expect("present")
            .id,
        op.id
    );

    server.wait_for_requests(1);
    let request = server.requests().remove(0);
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/run?x=1");
    assert_eq!(request.header("x-test"), Some("abc"));
    assert_eq!(request.header("authorization"), Some("Bearer topsecret"));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.json(), json!({"documents": ["33.128"]}));

    let plain = actions
        .submit_action("plain", "operator", false)
        .expect("submit plain action");
    let finished_plain = wait_terminal(&actions, plain.id);
    assert_eq!(
        finished_plain.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished_plain.error
    );
    assert_eq!(finished_plain.result.as_deref(), Some("HTTP 200\nplain ok"));
    server.wait_for_requests(2);
    let request = server.requests().remove(1);
    assert_eq!(request.method, "PUT");
    assert_eq!(request.target, "/plain");
    assert_eq!(
        request.header("content-type"),
        Some("application/vnd.test+json")
    );
    assert_eq!(request.body, b"plain payload");
}

#[test]
fn http_action_status_errors_are_bounded_and_do_not_leak_request_secrets() {
    let server = FakeHttp::start(|request| {
        if request.target == "/missing" {
            RawResponse::text(404, "not here")
        } else {
            RawResponse::text(500, "server exploded\nsecond line")
        }
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let extra = format!(
        r#"
[hub.actions.fail500]
type = "http"
timeout = 5
url = "{}"
method = "POST"
headers = {{ Authorization = "Bearer header-secret" }}
json = {{ secret = "body-secret" }}

[hub.actions.missing404]
type = "http"
timeout = 5
url = "{}"
method = "GET"
"#,
        server.url("/fail"),
        server.url("/missing")
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions(&config);

    let op = actions
        .submit_action("fail500", "operator", false)
        .expect("submit fail500");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    let error = finished.error.expect("error");
    assert_eq!(error, "HTTP 500: server exploded");
    assert!(!error.contains("header-secret"));
    assert!(!error.contains("body-secret"));
    assert!(error.len() <= glue_web::hub_actions::MAX_ERROR_BYTES);

    let missing = actions
        .submit_action("missing404", "operator", false)
        .expect("submit missing");
    let finished = wait_terminal(&actions, missing.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    assert_eq!(finished.error.as_deref(), Some("HTTP 404: not here"));
    server.wait_for_requests(2);
}

#[test]
fn http_action_connection_failure_is_bounded() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind temp port");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let dir = tempfile::tempdir().expect("tempdir");
    let extra = format!(
        r#"
[hub.actions.unreachable]
type = "http"
timeout = 1
url = "http://{addr}/run?token=query-secret"
method = "GET"
headers = {{ Authorization = "Bearer header-secret" }}
"#
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions(&config);

    let op = actions
        .submit_action("unreachable", "operator", false)
        .expect("submit unreachable");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    let error = finished.error.expect("error");
    assert!(error.starts_with("request failed:"), "{error}");
    assert!(error.len() <= glue_web::hub_actions::MAX_ERROR_BYTES);
    assert!(!error.contains("header-secret"));
    assert!(!error.contains("Bearer"));
    assert!(!error.contains("query-secret"));
}

#[test]
fn http_action_rejects_forbidden_and_injected_headers_without_connecting() {
    let server = FakeHttp::start(|_| RawResponse::text(200, "should not happen"));
    let dir = tempfile::tempdir().expect("tempdir");
    let extra = format!(
        r#"
[hub.actions.bad]
type = "http"
timeout = 5
url = "{}"
method = "POST"
"#,
        server.url("/never")
    );
    let base_config = hub_config(dir.path(), &extra);
    let peers = base_config.hub.as_ref().expect("hub").peers.clone();
    let runtime = Arc::new(HubRuntime::open(&base_config.state_dir, peers).expect("runtime"));

    type ActionMutator = Box<dyn Fn(&mut HubAction)>;
    let mut cases: Vec<(&str, ActionMutator)> = Vec::new();
    for header in [
        "Host",
        "Connection",
        "Content-Length",
        "Transfer-Encoding",
        "Keep-Alive",
        "Upgrade",
        "Proxy-Authorization",
    ] {
        cases.push((
            header,
            Box::new(move |action: &mut HubAction| {
                action
                    .headers
                    .insert(header.to_owned(), "evil.example".to_owned());
            }),
        ));
    }
    cases.push((
        "method",
        Box::new(|action: &mut HubAction| action.method = "TRACE".to_owned()),
    ));
    cases.push((
        "url",
        Box::new(|action: &mut HubAction| action.url = "ftp://example.invalid/x".to_owned()),
    ));
    cases.push((
        "header-name-crlf",
        Box::new(|action: &mut HubAction| {
            action
                .headers
                .insert("X-Bad\r\nInjected".to_owned(), "value".to_owned());
        }),
    ));
    cases.push((
        "header-name-nul",
        Box::new(|action: &mut HubAction| {
            action
                .headers
                .insert("X-Bad\0Name".to_owned(), "value".to_owned());
        }),
    ));
    cases.push((
        "header-value-crlf",
        Box::new(|action: &mut HubAction| {
            action
                .headers
                .insert("X-Bad".to_owned(), "value\r\nInjected: yes".to_owned());
        }),
    ));
    cases.push((
        "header-value-secret",
        Box::new(|action: &mut HubAction| {
            action.headers.insert(
                "X-Bad".to_owned(),
                "value-secret\r\nInjected: yes".to_owned(),
            );
        }),
    ));

    for (label, mutate) in cases {
        let mut config = base_config.clone();
        mutate(
            config
                .hub
                .as_mut()
                .expect("hub")
                .actions
                .get_mut("bad")
                .expect("action"),
        );
        let actions = HubActions::new(&config, Arc::clone(&runtime)).expect("actions");
        let error = match actions.submit_action("bad", "operator", false) {
            Err(error @ HubActionsError::InvalidConfig(_)) => error,
            other => panic!("{label}: expected InvalidConfig, got {other:?}"),
        };
        let message = error.to_string();
        assert!(
            message.contains("invalid Hub action configuration"),
            "{label}: {message}"
        );
        assert!(!message.contains("evil.example"), "{label}: {message}");
        assert!(!message.contains("value-secret"), "{label}: {message}");
        assert!(actions.latest_action("bad").expect("latest").is_none());
    }

    // Give a stray connection time to arrive if one were sent.
    thread::sleep(Duration::from_millis(60));
    assert!(server.requests().is_empty());
    assert!(runtime.list_operations(10).expect("list").is_empty());
}

#[test]
fn http_action_response_body_is_bounded_to_tail() {
    let body = format!("{}TAIL-END", "A".repeat(20_000));
    let server = FakeHttp::start(move |_| RawResponse::bytes(200, body.as_bytes().to_vec()));
    let dir = tempfile::tempdir().expect("tempdir");
    let extra = format!(
        r#"
[hub.actions.big]
type = "http"
timeout = 5
url = "{}"
method = "GET"
"#,
        server.url("/big")
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions(&config);

    let op = actions
        .submit_action("big", "operator", false)
        .expect("submit big");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Succeeded);
    let result = finished.result.expect("result");
    assert!(result.len() <= glue_web::hub_actions::MAX_OUTPUT_TAIL_BYTES);
    assert!(result.ends_with("TAIL-END"), "{result:?}");
}

// ---------------------------------------------------------------------------
// SCAS job tests
// ---------------------------------------------------------------------------

#[test]
fn scas_update_job_polls_operation_and_result_yields_new_documents() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/scas.sock");
    let result = json!({
        "db_path": "/tmp/scas.db",
        "zips": [
            {"archive": "a.zip", "ok": true, "existing_doc": false, "doc_id": "33511-k00"},
            {"archive": "b.zip", "ok": true, "existing_doc": true, "doc_id": "33511-h00"},
            {"archive": "c.zip", "ok": false, "existing_doc": false, "doc_id": "33511-failed"},
            {"archive": "d.zip", "ok": true, "existing_doc": false, "doc_id": "33511-k01"},
            {"archive": "e.zip", "ok": true, "existing_doc": false, "doc_id": "33511-k00"}
        ]
    });
    let result_string = serde_json::to_string(&result).expect("result JSON");
    let polls = Arc::new(Mutex::new(0_usize));
    let polls_handler = Arc::clone(&polls);
    let result_handler = result_string.clone();
    let server = FakeScas::start(socket.clone(), move |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/scas/operations/update") => {
                RawResponse::json(202, &json!({"id": 7}))
            }
            ("GET", "/internal/v1/scas/operations/7") => {
                let mut count = polls_handler
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                *count += 1;
                let status = match *count {
                    1 => "queued",
                    2 => "running",
                    _ => {
                        return RawResponse::json(
                            200,
                            &json!({
                                "id": 7,
                                "status": "succeeded",
                                "result": result_handler,
                                "error": null
                            }),
                        )
                    }
                };
                RawResponse::json(
                    200,
                    &json!({"id": 7, "status": status, "result": null, "error": null}),
                )
            }
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
scas = "{}"

[hub.jobs.scas_update]
type = "scas"
timeout = 5
operation = "update"
run_etsi = true
latest_only = false
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("scas_update", "daily")
        .expect("submit scas job");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(
        finished.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished.error
    );
    let stored_result = finished.result.expect("result");
    assert_eq!(stored_result, result_string);
    assert_eq!(
        scas_new_documents(&stored_result),
        vec!["33511-k00".to_owned(), "33511-k01".to_owned()]
    );
    assert!(*polls.lock().unwrap() >= 3);

    let requests = server.requests();
    assert!(requests.len() >= 4);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/internal/v1/scas/operations/update");
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(
        requests[0].json(),
        json!({"run_etsi": true, "latest_only": false})
    );
    assert!(requests[1..].iter().all(|request| {
        request.method == "GET" && request.target == "/internal/v1/scas/operations/7"
    }));
}

#[test]
fn scas_ais_report_update_sends_refresh_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/scas.sock");
    let server = FakeScas::start(socket.clone(), |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/scas/operations/ais-report-update") => {
                RawResponse::json(202, &json!({"id": 9}))
            }
            ("GET", "/internal/v1/scas/operations/9") => RawResponse::json(
                200,
                &json!({"id": 9, "status": "succeeded", "result": "{}", "error": null}),
            ),
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
scas = "{}"

[hub.jobs.ais_report]
type = "scas"
timeout = 5
operation = "ais_report_update"
refresh_verzeichnisse = true
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("ais_report", "operator")
        .expect("submit AIS job");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(
        finished.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished.error
    );
    assert_eq!(finished.result.as_deref(), Some("{}"));
    server.wait_for_requests_count(1);
    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].target,
        "/internal/v1/scas/operations/ais-report-update"
    );
    assert_eq!(requests[0].json(), json!({"refresh_verzeichnisse": true}));
}

impl FakeScas {
    fn wait_for_requests_count(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.requests().len() >= count {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("expected at least {count} SCAS request(s)");
    }
}

#[test]
fn scas_failed_operation_surfaces_remote_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/scas.sock");
    let _server = FakeScas::start(socket.clone(), |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/scas/operations/update") => {
                RawResponse::json(202, &json!({"id": 3}))
            }
            ("GET", "/internal/v1/scas/operations/3") => RawResponse::json(
                200,
                &json!({
                    "id": 3,
                    "status": "failed",
                    "result": null,
                    "error": "remote failure detail"
                }),
            ),
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
scas = "{}"

[hub.jobs.scas_update]
type = "scas"
timeout = 5
operation = "update"
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("scas_update", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    assert_eq!(finished.error.as_deref(), Some("remote failure detail"));
}

#[test]
fn scas_busy_conflict_returns_bounded_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/scas.sock");
    let _server = FakeScas::start(socket.clone(), |request| {
        if request.method == "POST" {
            RawResponse {
                status: 409,
                content_type: "application/json".to_owned(),
                body: format!(r#"{{"error":"busy","detail":"{}"}}"#, "x".repeat(5000)).into_bytes(),
            }
        } else {
            RawResponse::text(404, "not found")
        }
    });
    let extra = format!(
        r#"
[hub.peers]
scas = "{}"

[hub.jobs.scas_update]
type = "scas"
timeout = 5
operation = "update"
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("scas_update", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    let error = finished.error.expect("error");
    assert!(error.contains("busy"), "{error}");
    assert!(error.contains("409"), "{error}");
    assert!(error.len() <= 1024, "error length {}", error.len());
}

#[test]
fn scas_job_without_peer_fails_with_configuration_hint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.scas_update]
type = "scas"
timeout = 5
operation = "update"
"#,
    );
    let (_runtime, actions) = open_actions(&config);

    let op = actions
        .submit_job("scas_update", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    let error = finished.error.expect("error");
    assert!(error.contains("hub.peers.scas"), "{error}");
}

#[test]
fn scas_job_timeout_uses_bounded_error_and_leaves_remote_running() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/scas.sock");
    let server = FakeScas::start(socket.clone(), |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/scas/operations/update") => {
                RawResponse::json(202, &json!({"id": 5}))
            }
            ("GET", "/internal/v1/scas/operations/5") => RawResponse::json(
                200,
                &json!({"id": 5, "status": "running", "result": null, "error": null}),
            ),
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
scas = "{}"

[hub.jobs.scas_slow]
type = "scas"
timeout = 1
operation = "update"
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let started = Instant::now();
    let op = actions.submit_job("scas_slow", "operator").expect("submit");
    let finished = wait_terminal(&actions, op.id);
    let elapsed = started.elapsed();
    assert_eq!(finished.status, OperationStatus::Failed);
    assert_eq!(
        finished.error.as_deref(),
        Some("scas job scas_slow timed out after 1s")
    );
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let requests = server.requests();
    assert!(requests.len() > 2, "expected repeated polls");
    assert_eq!(requests[0].method, "POST");
    assert!(requests[1..].iter().all(|request| request.method == "GET"));
}

// ---------------------------------------------------------------------------
// Specs job tests
// ---------------------------------------------------------------------------

fn specs_accepted(id: i64) -> Value {
    json!({
        "operation": {
            "id": id,
            "kind": "specs.sync",
            "resource": "specs.download",
            "status": "queued",
            "params_json": null,
            "result": null,
            "error": null,
            "requested_by": null,
            "owner_pid": null,
            "created_at": "2026-12-23T12:00:00Z",
            "started_at": null,
            "finished_at": null
        },
        "status": {
            "status": "running",
            "documents": [],
            "started": null,
            "finished": null,
            "output": "",
            "error": null
        }
    })
}

fn specs_operation(
    id: i64,
    status: &str,
    result: Option<&str>,
    error: Option<&str>,
) -> RawResponse {
    RawResponse::json(
        200,
        &json!({
            "id": id,
            "kind": "specs.sync",
            "resource": "specs.download",
            "status": status,
            "params_json": null,
            "result": result,
            "error": error,
            "requested_by": null,
            "owner_pid": null,
            "created_at": "2026-12-23T12:00:00Z",
            "started_at": "2026-12-23T12:00:01Z",
            "finished_at": null
        }),
    )
}

#[test]
fn specs_sync_job_sends_overrides_polls_operation_and_returns_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let result = json!({"kind": "sync", "status": "ok", "documents": ["33.128"]}).to_string();
    let result_handler = result.clone();
    let polls = Arc::new(Mutex::new(0_usize));
    let polls_handler = Arc::clone(&polls);
    let server = FakeScas::start(socket.clone(), move |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/specs/sync") => RawResponse::json(202, &specs_accepted(21)),
            ("GET", "/internal/v1/specs/operations/21") => {
                let mut count = polls_handler
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                *count += 1;
                if *count == 1 {
                    specs_operation(21, "running", None, None)
                } else {
                    specs_operation(21, "succeeded", Some(&result_handler), None)
                }
            }
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
timeout = 5
purge = false
dry_run = true
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("specs_sync", "operator")
        .expect("submit specs sync job");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(
        finished.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished.error
    );
    assert_eq!(finished.result.as_deref(), Some(result.as_str()));
    assert!(*polls.lock().unwrap() >= 2);

    let requests = server.requests();
    assert!(requests.len() >= 3);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/internal/v1/specs/sync");
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(requests[0].json(), json!({"purge": false, "dry_run": true}));
    assert!(requests[1..].iter().all(|request| {
        request.method == "GET" && request.target == "/internal/v1/specs/operations/21"
    }));
}

#[test]
fn specs_fetch_job_sends_documents_and_all_flag_overrides() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let result = json!({
        "kind": "fetch",
        "status": "ok",
        "documents": ["33.128", "33.328"]
    })
    .to_string();
    let result_handler = result.clone();
    let server = FakeScas::start(socket.clone(), move |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/specs/fetch") => RawResponse::json(202, &specs_accepted(22)),
            ("GET", "/internal/v1/specs/operations/22") => {
                specs_operation(22, "succeeded", Some(&result_handler), None)
            }
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_fetch]
type = "specs"
operation = "fetch"
documents = ["33.128", "33.328"]
purge = true
prefer_pdf = false
force = true
dry_run = false
timeout = 5
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("specs_fetch", "operator")
        .expect("submit specs fetch job");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(
        finished.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished.error
    );
    assert_eq!(finished.result.as_deref(), Some(result.as_str()));

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/internal/v1/specs/fetch");
    assert_eq!(
        requests[0].json(),
        json!({
            "documents": ["33.128", "33.328"],
            "purge": true,
            "prefer_pdf": false,
            "force": true,
            "dry_run": false
        })
    );
}

#[test]
fn specs_failed_operation_surfaces_remote_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let _server = FakeScas::start(socket.clone(), |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/specs/sync") => RawResponse::json(202, &specs_accepted(31)),
            ("GET", "/internal/v1/specs/operations/31") => {
                specs_operation(31, "failed", None, Some("remote specs failure detail"))
            }
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
timeout = 5
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("specs_sync", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    assert_eq!(
        finished.error.as_deref(),
        Some("remote specs failure detail")
    );
}

#[test]
fn specs_interrupted_without_error_uses_status_fallback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let _server = FakeScas::start(socket.clone(), |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/specs/sync") => RawResponse::json(202, &specs_accepted(32)),
            ("GET", "/internal/v1/specs/operations/32") => {
                specs_operation(32, "interrupted", None, None)
            }
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
timeout = 5
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("specs_sync", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    assert_eq!(
        finished.error.as_deref(),
        Some("Specs operation 32 interrupted")
    );
}

#[test]
fn specs_busy_conflict_returns_bounded_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let _server = FakeScas::start(socket.clone(), |request| {
        if request.method == "POST" {
            RawResponse {
                status: 409,
                content_type: "application/json".to_owned(),
                body: format!(r#"{{"error":"busy","detail":"{}"}}"#, "x".repeat(5000)).into_bytes(),
            }
        } else {
            RawResponse::text(404, "not found")
        }
    });
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
timeout = 5
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let op = actions
        .submit_job("specs_sync", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    let error = finished.error.expect("error");
    assert!(error.contains("busy"), "{error}");
    assert!(error.contains("409"), "{error}");
    assert!(error.len() <= 1024, "error length {}", error.len());
}

#[test]
fn specs_http_errors_400_503_and_other_are_bounded_and_sanitized() {
    let cases = [
        (
            400,
            "invalid_request: documents are required",
            "invalid_request",
        ),
        (
            503,
            "no_downloader: no transport configured",
            "no_downloader",
        ),
        (500, "internal boom", "internal boom"),
    ];
    for (status, body, needle) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("run/specs.sock");
        let response_body = format!("{body}\nsecond line {}", "y".repeat(4000));
        let _server = FakeScas::start(socket.clone(), move |request| {
            if request.method == "POST" {
                RawResponse::text(status, &response_body)
            } else {
                RawResponse::text(404, "not found")
            }
        });
        let extra = format!(
            r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
timeout = 5
"#,
            socket.display()
        );
        let config = hub_config(dir.path(), &extra);
        let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

        let op = actions
            .submit_job("specs_sync", "operator")
            .expect("submit");
        let finished = wait_terminal(&actions, op.id);
        assert_eq!(finished.status, OperationStatus::Failed);
        let error = finished.error.expect("error");
        assert!(
            error.contains(&format!("HTTP {status}")),
            "{status}: {error}"
        );
        assert!(error.contains(needle), "{status}: {error}");
        assert!(!error.contains('\n'), "{status}: {error}");
        assert!(
            error.len() <= 1024,
            "{status}: error length {}",
            error.len()
        );
    }
}

#[test]
fn specs_job_without_peer_fails_with_configuration_hint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        r#"
[hub.jobs.specs_sync]
type = "specs"
timeout = 5
"#,
    );
    let (_runtime, actions) = open_actions(&config);

    let op = actions
        .submit_job("specs_sync", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    assert_eq!(finished.status, OperationStatus::Failed);
    let error = finished.error.expect("error");
    assert!(error.contains("hub.peers.specs"), "{error}");
}

#[test]
fn specs_job_timeout_uses_bounded_error_and_leaves_remote_running() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let server = FakeScas::start(socket.clone(), |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/specs/sync") => RawResponse::json(202, &specs_accepted(41)),
            ("GET", "/internal/v1/specs/operations/41") => {
                specs_operation(41, "running", None, None)
            }
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_slow]
type = "specs"
timeout = 1
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

    let started = Instant::now();
    let op = actions
        .submit_job("specs_slow", "operator")
        .expect("submit");
    let finished = wait_terminal(&actions, op.id);
    let elapsed = started.elapsed();
    assert_eq!(finished.status, OperationStatus::Failed);
    assert_eq!(
        finished.error.as_deref(),
        Some("specs job specs_slow timed out after 1s")
    );
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let requests = server.requests();
    assert!(requests.len() > 2, "expected repeated polls");
    assert_eq!(requests[0].method, "POST");
    assert!(requests[1..].iter().all(|request| request.method == "GET"));
}

struct SpecsMalformedCase {
    label: &'static str,
    post: RawResponse,
    poll: Option<RawResponse>,
    expected: &'static str,
}

#[test]
fn specs_malformed_responses_are_rejected_defensively() {
    let cases = vec![
        SpecsMalformedCase {
            label: "invalid post json",
            post: RawResponse::text(202, "not json"),
            poll: None,
            expected: "invalid Specs operation response",
        },
        SpecsMalformedCase {
            label: "missing status",
            post: RawResponse::json(202, &json!({"operation": {"id": 51}})),
            poll: None,
            expected: "missing status",
        },
        SpecsMalformedCase {
            label: "missing operation",
            post: RawResponse::json(202, &json!({"status": {}})),
            poll: None,
            expected: "missing an operation",
        },
        SpecsMalformedCase {
            label: "missing operation id",
            post: RawResponse::json(202, &json!({"operation": {}, "status": {}})),
            poll: None,
            expected: "missing an integer id",
        },
        SpecsMalformedCase {
            label: "wrong operation id type",
            post: RawResponse::json(202, &json!({"operation": {"id": "51"}, "status": {}})),
            poll: None,
            expected: "invalid Specs operation response",
        },
        SpecsMalformedCase {
            label: "poll missing status",
            post: RawResponse::json(202, &specs_accepted(51)),
            poll: Some(RawResponse::json(200, &json!({"id": 51}))),
            expected: "response is missing status",
        },
        SpecsMalformedCase {
            label: "poll unknown status",
            post: RawResponse::json(202, &specs_accepted(51)),
            poll: Some(specs_operation(51, "mystery", None, None)),
            expected: "unknown status",
        },
        SpecsMalformedCase {
            label: "poll mismatched id",
            post: RawResponse::json(202, &specs_accepted(51)),
            poll: Some(specs_operation(52, "running", None, None)),
            expected: "mismatched id",
        },
        SpecsMalformedCase {
            label: "poll invalid json",
            post: RawResponse::json(202, &specs_accepted(51)),
            poll: Some(RawResponse::text(200, "not json")),
            expected: "invalid Specs operation response",
        },
        SpecsMalformedCase {
            label: "poll http error",
            post: RawResponse::json(202, &specs_accepted(51)),
            poll: Some(RawResponse::text(404, "operation_not_found")),
            expected: "HTTP 404",
        },
    ];

    for case in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("run/specs.sock");
        let post = case.post;
        let poll = case.poll;
        let _server = FakeScas::start(socket.clone(), move |request| {
            if request.method == "POST" {
                post.clone()
            } else {
                poll.clone()
                    .unwrap_or_else(|| RawResponse::text(500, "unexpected poll"))
            }
        });
        let extra = format!(
            r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
timeout = 5
"#,
            socket.display()
        );
        let config = hub_config(dir.path(), &extra);
        let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(2));

        let op = actions
            .submit_job("specs_sync", "operator")
            .expect("submit");
        let finished = wait_terminal(&actions, op.id);
        assert_eq!(
            finished.status,
            OperationStatus::Failed,
            "{}: {:?}",
            case.label,
            finished.result
        );
        let error = finished.error.expect("error");
        assert!(
            error.contains(case.expected),
            "{}: expected {:?} in {error:?}",
            case.label,
            case.expected
        );
    }
}

#[test]
fn specs_job_action_and_direct_job_share_resource_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("run/specs.sock");
    let posts = Arc::new(Mutex::new(0_i64));
    let polls = Arc::new(Mutex::new(BTreeMap::<i64, usize>::new()));
    let posts_handler = Arc::clone(&posts);
    let polls_handler = Arc::clone(&polls);
    let _server = FakeScas::start(socket.clone(), move |request| {
        match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/internal/v1/specs/sync") => {
                let mut count = posts_handler
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                *count += 1;
                RawResponse::json(202, &specs_accepted(60 + *count))
            }
            ("GET", target) => {
                let id = target
                    .rsplit('/')
                    .next()
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(0);
                let mut counts = polls_handler
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let count = counts.entry(id).or_insert(0);
                *count += 1;
                if *count <= 4 {
                    specs_operation(id, "running", None, None)
                } else {
                    specs_operation(
                        id,
                        "succeeded",
                        Some(r#"{"kind":"sync","status":"ok","documents":["33.128"]}"#),
                        None,
                    )
                }
            }
            _ => RawResponse::text(404, "not found"),
        }
    });
    let extra = format!(
        r#"
[hub.peers]
specs = "{}"

[hub.jobs.specs_sync]
type = "specs"
timeout = 5
documents = ["33.128"]

[hub.actions.wrap_specs]
type = "job"
job = "specs_sync"
"#,
        socket.display()
    );
    let config = hub_config(dir.path(), &extra);
    let (_runtime, actions) = open_actions_with_poll(&config, Duration::from_millis(10));

    let direct = actions
        .submit_job("specs_sync", "operator")
        .expect("submit direct specs job");
    match actions.submit_action("wrap_specs", "operator", true) {
        Err(HubActionsError::Busy {
            resource,
            operation_id,
        }) => {
            assert_eq!(resource, job_resource("specs_sync"));
            assert_eq!(operation_id, Some(direct.id));
        }
        other => panic!("expected Busy, got {other:?}"),
    }
    let finished_direct = wait_terminal(&actions, direct.id);
    assert_eq!(
        finished_direct.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished_direct.error
    );

    let action_op = actions
        .submit_action("wrap_specs", "operator", true)
        .expect("submit specs job action");
    match actions.submit_job("specs_sync", "operator") {
        Err(HubActionsError::Busy {
            resource,
            operation_id,
        }) => {
            assert_eq!(resource, job_resource("specs_sync"));
            assert_eq!(operation_id, Some(action_op.id));
        }
        other => panic!("expected Busy, got {other:?}"),
    }
    let finished_action = wait_terminal(&actions, action_op.id);
    assert_eq!(
        finished_action.status,
        OperationStatus::Succeeded,
        "{:?}",
        finished_action.error
    );
    assert_eq!(
        finished_action.result.as_deref(),
        Some(r#"{"kind":"sync","status":"ok","documents":["33.128"]}"#)
    );
    assert_eq!(
        actions
            .latest_action("wrap_specs")
            .expect("latest action")
            .expect("present")
            .id,
        action_op.id
    );
    assert_eq!(
        actions
            .latest_job("specs_sync")
            .expect("latest job")
            .expect("present")
            .id,
        direct.id
    );
}

#[test]
fn scas_new_documents_table_cases() {
    let valid = json!({
        "zips": [
            {"ok": true, "existing_doc": false, "doc_id": "33511-k00"},
            {"ok": true, "existing_doc": true, "doc_id": "33511-h00"},
            {"ok": false, "existing_doc": false, "doc_id": "33511-failed"},
            {"ok": true, "existing_doc": false, "doc_id": ""},
            {"ok": true, "existing_doc": false, "doc_id": "33511-k00"},
            {"ok": true, "existing_doc": false, "doc_id": "33511-k01"},
            {"ok": true, "existing_doc": false},
            {"ok": true, "doc_id": "33511-missing-flag"},
            {"ok": true, "existing_doc": "false", "doc_id": "33511-string-flag"}
        ]
    })
    .to_string();
    assert_eq!(
        scas_new_documents(&valid),
        vec!["33511-k00".to_owned(), "33511-k01".to_owned()]
    );
    assert!(scas_new_documents("not json").is_empty());
    assert!(scas_new_documents("{}").is_empty());
    assert!(scas_new_documents("[]").is_empty());
    assert!(scas_new_documents(r#"{"zips": []}"#).is_empty());
    assert!(scas_new_documents(r#"{"zips": {}}"#).is_empty());
    assert!(scas_new_documents(r#"{"zips": [{"ok": true}]}"#).is_empty());
}
