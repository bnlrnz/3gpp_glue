//! Hub jobs and actions engine over the Hub [`TaskRunner`].
//!
//! [`HubActions`] holds a shared [`HubRuntime`] plus the validated
//! [`HubConfig`] and exposes the small typed surface used by the Hub operator
//! routes (HUB-06) and the daily orchestrator (HUB-04):
//!
//! - [`HubActions::submit_job`] runs a configured `command`, `scas` or
//!   `specs` job.
//! - [`HubActions::submit_action`] runs a configured `command`, `job` or
//!   allow-listed `http` action, enforcing `confirm`.
//! - [`HubActions::latest_job`], [`HubActions::latest_action`],
//!   [`HubActions::active_operation_for`], [`HubActions::operation`] and
//!   [`HubActions::wait`] cover status polling and waiting.
//! - [`scas_new_documents`] extracts newly ingested document ids from a
//!   succeeded SCAS update job result.
//!
//! ## Operations, resources and locks
//!
//! Every run is submitted through the Hub's bounded [`TaskRunner`] with a
//! persisted operation row and `operation.queued`/`operation.started`/
//! `operation.succeeded`/`operation.failed` audit events from source `hub`.
//! The runner holds a cross-process [`ResourceLock`](glue_core::lock::ResourceLock)
//! per resource from submission until completion, so a second run of the same
//! resource is rejected with [`HubActionsError::Busy`] before any operation
//! row is created.
//!
//! - Direct jobs use kind [`HUB_JOB_OPERATION_KIND`] and resource
//!   [`job_resource`] (`hub.job:<name>`).
//! - Actions use kind [`HUB_ACTION_OPERATION_KIND`]. Standalone `command` and
//!   `http` actions use resource [`action_resource`] (`hub.action:<name>`).
//!   A `type = "job"` action uses the wrapped job's [`job_resource`], so it is
//!   mutually exclusive with direct runs of that job (and with other job
//!   actions wrapping the same job). Latest action status for job actions is
//!   therefore keyed by the job resource and shared by wrappers of that job.
//!
//! ## Confirmation
//!
//! `confirm = true` actions return [`HubActionsError::ConfirmationRequired`]
//! without creating an operation or taking a lock unless the caller passes
//! `confirmed = true`. The HTTP action configuration (absolute URL, allow-listed
//! method, header names/values and forbidden hop-by-hop headers) is also
//! validated before submission and returns [`HubActionsError::InvalidConfig`]
//! without sending a request.
//!
//! ## Execution semantics
//!
//! - `command` jobs/actions are fixed `argv`, never a shell. They run through
//!   [`glue_core::process::run_process`] with the configured timeout and an
//!   8 KiB output tail. Non-zero exits, signals and timeouts use
//!   [`glue_core::process::describe_exit`].
//! - `scas` jobs call the SCAS role's internal Unix-socket API from
//!   `[hub.peers] scas`, submit an update/AIS report operation, then poll
//!   `GET /internal/v1/scas/operations/{id}` until the operation is terminal
//!   or the job timeout elapses. A timeout never cancels the remote SCAS
//!   operation; it only fails the Hub operation with a bounded error.
//! - `specs` jobs call the Specs role's internal Unix-socket API from
//!   `[hub.peers] specs`, submit a `sync`/`fetch` operation with optional
//!   documents and flag overrides, then poll
//!   `GET /internal/v1/specs/operations/{id}` with the same bounded timeout
//!   and no-remote-cancel semantics as SCAS jobs. The Hub never writes Specs
//!   archive/catalog files directly.
//! - `http` actions use blocking `ureq` with the configured timeout and a
//!   bounded response read. They never echo configured header values or the
//!   request body in errors.
//!
//! All operation results/errors are bounded and secrets from configuration are
//! never included.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use glue_core::config::{
    Config, HubAction, HubActionType, HubConfig, HubJob, HubJobType, HubScasOperation,
    HubSpecsOperation, MAX_HUB_HEADER_NAME_BYTES,
};
use glue_core::ops::{Operation, OpsError};
use glue_core::process::{describe_exit, run_process, ProcessSpec};
use glue_core::task::{SubmitOutcome, TaskError};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::hub::HubRuntime;
use crate::internal_http;

/// Operation kind for direct Hub job runs.
pub const HUB_JOB_OPERATION_KIND: &str = "hub.job";
/// Operation kind for Hub action runs (including `type = "job"` actions).
pub const HUB_ACTION_OPERATION_KIND: &str = "hub.action";

/// Resource name shared by direct runs of job `name` and job actions wrapping it.
pub fn job_resource(name: &str) -> String {
    format!("hub.job:{name}")
}

/// Resource name for standalone `command`/`http` action `name`.
pub fn action_resource(name: &str) -> String {
    format!("hub.action:{name}")
}

/// Maximum trigger/requested-by bytes stored on an operation.
pub const MAX_TRIGGER_BYTES: usize = 64;

/// Maximum captured process output and HTTP response output tail (8 KiB).
pub const MAX_OUTPUT_TAIL_BYTES: usize = 8 * 1024;

/// Maximum bytes retained for any bounded error string.
pub const MAX_ERROR_BYTES: usize = 16 * 1024;

/// Maximum response bytes read from a Hub HTTP action (64 KiB hard cap).
pub const MAX_HTTP_READ_BYTES: usize = 64 * 1024;

/// Maximum first-line error detail from an HTTP action (300 characters).
pub const MAX_HTTP_ERROR_LINE_CHARS: usize = 300;

/// Maximum response bytes accepted from the SCAS internal API (1 MiB).
pub const MAX_SCAS_RESPONSE_BYTES: usize = 1024 * 1024;

/// Maximum SCAS update result tail retained on an operation (64 KiB).
///
/// Larger than the 8 KiB command/HTTP output tail so typical SCAS update
/// outcome JSON remains parseable by [`scas_new_documents`] while staying
/// safely below the event payload size limit.
pub const MAX_SCAS_RESULT_BYTES: usize = 64 * 1024;

/// Per-request timeout cap for SCAS internal calls.
const MAX_SCAS_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default interval between SCAS operation status polls.
pub const DEFAULT_SCAS_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum detail characters included from a non-success SCAS HTTP response.
const MAX_SCAS_ERROR_SNIPPET: usize = 300;

/// Unique key used for the SCAS peer internal socket in `[hub.peers]`.
pub const SCAS_PEER_NAME: &str = "scas";

/// Unique key used for the Specs peer internal socket in `[hub.peers]`.
pub const SPECS_PEER_NAME: &str = "specs";

/// Maximum response bytes accepted from the Specs internal API (1 MiB).
pub const MAX_SPECS_RESPONSE_BYTES: usize = 1024 * 1024;

/// Maximum Specs operation result tail retained on an operation (64 KiB).
pub const MAX_SPECS_RESULT_BYTES: usize = 64 * 1024;

/// Per-request timeout cap for Specs internal calls.
const MAX_SPECS_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default interval between Specs operation status polls.
pub const DEFAULT_SPECS_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum detail characters included from a non-success Specs HTTP response.
const MAX_SPECS_ERROR_SNIPPET: usize = 300;

/// Errors from constructing or using [`HubActions`].
#[derive(Debug, Error)]
pub enum HubActionsError {
    #[error("Hub configuration is missing the [hub] section")]
    MissingHubConfig,

    #[error("unknown Hub job {0:?}")]
    UnknownJob(String),

    #[error("unknown Hub action {0:?}")]
    UnknownAction(String),

    #[error("unknown Hub job or action {0:?}")]
    UnknownOperation(String),

    #[error("action requires confirmation before it can run")]
    ConfirmationRequired,

    #[error("resource {resource} is busy")]
    Busy {
        resource: String,
        operation_id: Option<i64>,
    },

    #[error("invalid Hub action configuration: {0}")]
    InvalidConfig(String),

    #[error(transparent)]
    Task(#[from] TaskError),

    #[error(transparent)]
    Ops(#[from] OpsError),
}

/// Hub jobs/actions engine bound to one Hub runtime and configuration.
#[derive(Debug, Clone)]
pub struct HubActions {
    runtime: Arc<HubRuntime>,
    hub: HubConfig,
    scas_poll_interval: Duration,
    specs_poll_interval: Duration,
}

impl HubActions {
    /// Creates the engine from a validated Hub configuration and runtime.
    ///
    /// Returns [`HubActionsError::MissingHubConfig`] when `config.hub` is unset.
    pub fn new(config: &Config, runtime: Arc<HubRuntime>) -> Result<Self, HubActionsError> {
        let hub = config
            .hub
            .clone()
            .ok_or(HubActionsError::MissingHubConfig)?;
        Ok(Self {
            runtime,
            hub,
            scas_poll_interval: DEFAULT_SCAS_POLL_INTERVAL,
            specs_poll_interval: DEFAULT_SPECS_POLL_INTERVAL,
        })
    }

    /// Alias for [`HubActions::new`] with explicit configurability for callers
    /// that already built a runtime.
    pub fn from_config(config: &Config, runtime: Arc<HubRuntime>) -> Result<Self, HubActionsError> {
        Self::new(config, runtime)
    }

    /// Overrides the SCAS status poll interval (used by tests for fast
    /// timeouts). A zero interval is treated as 1 ms.
    pub fn with_scas_poll_interval(mut self, interval: Duration) -> Self {
        self.scas_poll_interval = if interval.is_zero() {
            Duration::from_millis(1)
        } else {
            interval
        };
        self
    }

    /// Overrides the Specs status poll interval (used by tests for fast
    /// timeouts). A zero interval is treated as 1 ms.
    pub fn with_specs_poll_interval(mut self, interval: Duration) -> Self {
        self.specs_poll_interval = if interval.is_zero() {
            Duration::from_millis(1)
        } else {
            interval
        };
        self
    }

    /// The shared Hub runtime backing this engine.
    pub fn runtime(&self) -> &HubRuntime {
        &self.runtime
    }

    /// The cloned Hub configuration used to resolve jobs and actions.
    pub fn hub_config(&self) -> &HubConfig {
        &self.hub
    }

    /// Submits direct job `name` with a trigger label (`operator`, `daily`,
    /// etc.). Returns the accepted queued operation, or a typed error.
    pub fn submit_job(&self, name: &str, trigger: &str) -> Result<Operation, HubActionsError> {
        let job = self
            .hub
            .jobs
            .get(name)
            .cloned()
            .ok_or_else(|| HubActionsError::UnknownJob(name.to_owned()))?;
        let trigger = sanitize_trigger(trigger);
        let resource = job_resource(name);
        let params_json = json!({
            "job": name,
            "trigger": trigger,
        })
        .to_string();
        let scas_socket = self.hub.peers.get(SCAS_PEER_NAME).cloned();
        let specs_socket = self.hub.peers.get(SPECS_PEER_NAME).cloned();
        let scas_poll_interval = self.scas_poll_interval;
        let specs_poll_interval = self.specs_poll_interval;
        let job_name = name.to_owned();
        let task = move || {
            run_job(
                &job_name,
                &job,
                scas_socket.as_deref(),
                specs_socket.as_deref(),
                scas_poll_interval,
                specs_poll_interval,
            )
        };
        self.submit(
            HUB_JOB_OPERATION_KIND,
            &resource,
            &params_json,
            &trigger,
            task,
        )
    }

    /// Submits action `name`. Confirmation-gated actions refuse before any
    /// operation/lock is created unless `confirmed` is true.
    pub fn submit_action(
        &self,
        name: &str,
        trigger: &str,
        confirmed: bool,
    ) -> Result<Operation, HubActionsError> {
        let action = self
            .hub
            .actions
            .get(name)
            .cloned()
            .ok_or_else(|| HubActionsError::UnknownAction(name.to_owned()))?;
        if action.confirm && !confirmed {
            return Err(HubActionsError::ConfirmationRequired);
        }
        let trigger = sanitize_trigger(trigger);
        let resource = action_resource_for(name, &action)?;
        let action_type = action_type_str(action.kind);

        let (params_json, task) = match action.kind {
            HubActionType::Job => {
                let job_name = action.job.as_deref().ok_or_else(|| {
                    HubActionsError::InvalidConfig(format!(
                        "job action {name:?} requires a configured `job`"
                    ))
                })?;
                let job = self
                    .hub
                    .jobs
                    .get(job_name)
                    .cloned()
                    .ok_or_else(|| HubActionsError::UnknownJob(job_name.to_owned()))?;
                let params = json!({
                    "action": name,
                    "type": action_type,
                    "trigger": trigger,
                    "job": job_name,
                });
                let task = ActionTask::Job {
                    name: job_name.to_owned(),
                    job,
                    scas_socket: self.hub.peers.get(SCAS_PEER_NAME).cloned(),
                    specs_socket: self.hub.peers.get(SPECS_PEER_NAME).cloned(),
                    scas_poll_interval: self.scas_poll_interval,
                    specs_poll_interval: self.specs_poll_interval,
                };
                (params.to_string(), task)
            }
            HubActionType::Command => {
                if action.command.is_empty() {
                    return Err(HubActionsError::InvalidConfig(format!(
                        "command action {name:?} requires a non-empty command"
                    )));
                }
                let params = json!({
                    "action": name,
                    "type": action_type,
                    "trigger": trigger,
                });
                let task = ActionTask::Command(CommandTask {
                    command: action.command.clone(),
                    cwd: action.cwd.clone(),
                    env: action.env.clone(),
                    timeout: action.timeout,
                });
                (params.to_string(), task)
            }
            HubActionType::Http => {
                validate_http_action(&action).map_err(|message| {
                    HubActionsError::InvalidConfig(format!("HTTP action {name:?}: {message}"))
                })?;
                let params = json!({
                    "action": name,
                    "type": action_type,
                    "trigger": trigger,
                });
                let task = ActionTask::Http(action);
                (params.to_string(), task)
            }
        };

        let task = move || task.run();
        self.submit(
            HUB_ACTION_OPERATION_KIND,
            &resource,
            &params_json,
            &trigger,
            task,
        )
    }

    fn submit<F>(
        &self,
        kind: &str,
        resource: &str,
        params_json: &str,
        trigger: &str,
        task: F,
    ) -> Result<Operation, HubActionsError>
    where
        F: FnOnce() -> Result<Option<String>, String> + Send + 'static,
    {
        match self.runtime.runner().submit(
            kind,
            Some(resource),
            Some(params_json),
            Some(trigger),
            task,
        )? {
            SubmitOutcome::Accepted(operation) => Ok(operation),
            SubmitOutcome::Busy { resource, existing } => Err(HubActionsError::Busy {
                resource,
                operation_id: existing.map(|operation| operation.id),
            }),
        }
    }

    /// Latest operation for direct job `name` (any status).
    pub fn latest_job(&self, name: &str) -> Result<Option<Operation>, HubActionsError> {
        if !self.hub.jobs.contains_key(name) {
            return Err(HubActionsError::UnknownJob(name.to_owned()));
        }
        Ok(self
            .runtime
            .operations()
            .latest_for(HUB_JOB_OPERATION_KIND, &job_resource(name))?)
    }

    /// Latest operation for action `name` (any status).
    ///
    /// Job actions share the wrapped job's resource, so multiple job actions
    /// wrapping the same job observe the same latest action status.
    pub fn latest_action(&self, name: &str) -> Result<Option<Operation>, HubActionsError> {
        let action = self
            .hub
            .actions
            .get(name)
            .ok_or_else(|| HubActionsError::UnknownAction(name.to_owned()))?;
        let resource = action_resource_for(name, action)?;
        Ok(self
            .runtime
            .operations()
            .latest_for(HUB_ACTION_OPERATION_KIND, &resource)?)
    }

    /// Active (`queued`/`running`) operation for direct job `name`, if any.
    pub fn active_job(&self, name: &str) -> Result<Option<Operation>, HubActionsError> {
        if !self.hub.jobs.contains_key(name) {
            return Err(HubActionsError::UnknownJob(name.to_owned()));
        }
        Ok(self
            .runtime
            .operations()
            .active_for_resource(&job_resource(name))?)
    }

    /// Active (`queued`/`running`) operation for action `name`, if any.
    pub fn active_action(&self, name: &str) -> Result<Option<Operation>, HubActionsError> {
        let action = self
            .hub
            .actions
            .get(name)
            .ok_or_else(|| HubActionsError::UnknownAction(name.to_owned()))?;
        let resource = action_resource_for(name, action)?;
        Ok(self.runtime.operations().active_for_resource(&resource)?)
    }

    /// Active operation for an operator-facing row name.
    ///
    /// Action names take precedence over job names if both exist. Use
    /// [`HubActions::active_job`]/[`HubActions::active_action`] when the
    /// operation kind is already known.
    pub fn active_operation_for(&self, name: &str) -> Result<Option<Operation>, HubActionsError> {
        if self.hub.actions.contains_key(name) {
            return self.active_action(name);
        }
        if self.hub.jobs.contains_key(name) {
            return self.active_job(name);
        }
        Err(HubActionsError::UnknownOperation(name.to_owned()))
    }

    /// Looks up one operation by id through the Hub runner.
    pub fn operation(&self, operation_id: i64) -> Result<Option<Operation>, HubActionsError> {
        Ok(self.runtime.runner().operation(operation_id)?)
    }

    /// Waits up to `timeout` for operation `operation_id` to finish.
    pub fn wait(
        &self,
        operation_id: i64,
        timeout: Duration,
    ) -> Result<Option<Operation>, HubActionsError> {
        Ok(self.runtime.runner().wait(operation_id, timeout)?)
    }
}

enum ActionTask {
    Job {
        name: String,
        job: HubJob,
        scas_socket: Option<PathBuf>,
        specs_socket: Option<PathBuf>,
        scas_poll_interval: Duration,
        specs_poll_interval: Duration,
    },
    Command(CommandTask),
    Http(HubAction),
}

impl ActionTask {
    fn run(self) -> Result<Option<String>, String> {
        match self {
            Self::Job {
                name,
                job,
                scas_socket,
                specs_socket,
                scas_poll_interval,
                specs_poll_interval,
            } => run_job(
                &name,
                &job,
                scas_socket.as_deref(),
                specs_socket.as_deref(),
                scas_poll_interval,
                specs_poll_interval,
            ),
            Self::Command(task) => run_command_task(&task).map(Some),
            Self::Http(action) => run_http_action(&action).map(Some),
        }
    }
}

struct CommandTask {
    command: Vec<String>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    timeout: u64,
}

fn action_type_str(kind: HubActionType) -> &'static str {
    match kind {
        HubActionType::Command => "command",
        HubActionType::Job => "job",
        HubActionType::Http => "http",
    }
}

fn action_resource_for(name: &str, action: &HubAction) -> Result<String, HubActionsError> {
    match action.kind {
        HubActionType::Job => {
            let job = action
                .job
                .as_deref()
                .filter(|job| !job.is_empty())
                .ok_or_else(|| {
                    HubActionsError::InvalidConfig(format!(
                        "job action {name:?} requires a configured `job`"
                    ))
                })?;
            Ok(job_resource(job))
        }
        HubActionType::Command | HubActionType::Http => Ok(action_resource(name)),
    }
}

/// Strips ASCII control characters and truncates to 64 bytes; empty becomes
/// `"unknown"`.
pub fn sanitize_trigger(raw: &str) -> String {
    let mut out = String::new();
    for character in raw.chars().filter(|ch| !ch.is_ascii_control()) {
        if out.len() + character.len_utf8() > MAX_TRIGGER_BYTES {
            break;
        }
        out.push(character);
    }
    if out.is_empty() {
        "unknown".to_owned()
    } else {
        out
    }
}

fn run_job(
    name: &str,
    job: &HubJob,
    scas_socket: Option<&std::path::Path>,
    specs_socket: Option<&std::path::Path>,
    scas_poll_interval: Duration,
    specs_poll_interval: Duration,
) -> Result<Option<String>, String> {
    match job.kind {
        HubJobType::Command => {
            run_command_fields(&job.command, job.cwd.as_deref(), &job.env, job.timeout).map(Some)
        }
        HubJobType::Scas => run_scas_job(name, job, scas_socket, scas_poll_interval).map(Some),
        HubJobType::Specs => run_specs_job(name, job, specs_socket, specs_poll_interval).map(Some),
    }
}

fn run_command_task(task: &CommandTask) -> Result<String, String> {
    run_command_fields(&task.command, task.cwd.as_deref(), &task.env, task.timeout)
}

fn program_label(program: &str) -> String {
    std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(program)
        .to_owned()
}

fn run_command_fields(
    command: &[String],
    cwd: Option<&std::path::Path>,
    env: &BTreeMap<String, String>,
    timeout_secs: u64,
) -> Result<String, String> {
    let Some(program) = command.first() else {
        return Err("command is empty".to_owned());
    };
    let label = program_label(program);
    let timeout = Duration::from_secs(timeout_secs);
    let mut spec = ProcessSpec::new(program.clone(), command[1..].iter().cloned())
        .with_timeout(timeout)
        .with_max_output_bytes(MAX_OUTPUT_TAIL_BYTES);
    if let Some(cwd) = cwd {
        spec = spec.with_cwd(cwd.to_path_buf());
    }
    for (key, value) in env {
        spec = spec.with_env(key.clone(), value.clone());
    }
    match run_process(&spec) {
        Ok(outcome) if outcome.success => Ok(outcome.output),
        Ok(outcome) => Err(bound_error(describe_exit(
            &label,
            &outcome,
            timeout,
            outcome.duration,
        ))),
        Err(error) => Err(bound_error(format!("{label} failed to run: {error}"))),
    }
}

fn remaining_timeout(timeout: Duration, started: Instant) -> Duration {
    timeout.saturating_sub(started.elapsed())
}

fn scas_timeout_error(name: &str, timeout_secs: u64) -> String {
    format!("scas job {name} timed out after {timeout_secs}s")
}

#[derive(Debug, Default, Deserialize)]
struct RemoteScasOperation {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn bounded_single_line(bytes: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let flattened: String = text
        .chars()
        .map(|ch| {
            if ch == '\r' || ch == '\n' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let trimmed = flattened.trim();
    let mut out = String::new();
    for character in trimmed.chars() {
        if out.len() + character.len_utf8() > limit {
            break;
        }
        out.push(character);
    }
    out
}

fn scas_http_error(method: &str, path: &str, status: u16, body: &[u8]) -> String {
    let snippet = bounded_single_line(body, MAX_SCAS_ERROR_SNIPPET);
    if snippet.is_empty() {
        bound_error(format!("SCAS {method} {path} failed with HTTP {status}"))
    } else {
        bound_error(format!(
            "SCAS {method} {path} failed with HTTP {status}: {snippet}"
        ))
    }
}

fn run_scas_job(
    name: &str,
    job: &HubJob,
    socket: Option<&std::path::Path>,
    poll_interval: Duration,
) -> Result<String, String> {
    let Some(socket) = socket else {
        return Err(format!(
            "SCAS peer socket is not configured; set hub.peers.{SCAS_PEER_NAME}"
        ));
    };
    let timeout = Duration::from_secs(job.timeout);
    let started = Instant::now();

    let (path, request_body) = match job.scas_operation() {
        HubScasOperation::Update => {
            let mut body = Map::new();
            body.insert("run_etsi".to_owned(), json!(job.run_etsi));
            if let Some(latest_only) = job.latest_only {
                body.insert("latest_only".to_owned(), json!(latest_only));
            }
            ("/internal/v1/scas/operations/update", Value::Object(body))
        }
        HubScasOperation::AisReportUpdate => (
            "/internal/v1/scas/operations/ais-report-update",
            json!({ "refresh_verzeichnisse": job.refresh_verzeichnisse }),
        ),
    };
    let body = serde_json::to_vec(&request_body)
        .map_err(|error| bound_error(format!("failed to encode SCAS request: {error}")))?;

    let remaining = remaining_timeout(timeout, started);
    if remaining.is_zero() {
        return Err(scas_timeout_error(name, job.timeout));
    }
    let response = internal_http::request_unix(
        socket,
        "POST",
        path,
        Some(&body),
        Some("application/json"),
        remaining.min(MAX_SCAS_REQUEST_TIMEOUT),
        MAX_SCAS_RESPONSE_BYTES,
    )
    .map_err(|error| {
        if started.elapsed() >= timeout {
            scas_timeout_error(name, job.timeout)
        } else {
            bound_error(format!("SCAS POST {path} failed: {error}"))
        }
    })?;

    match response.status {
        202 => {}
        409 => {
            let detail = bounded_single_line(&response.body, MAX_SCAS_ERROR_SNIPPET);
            return Err(bound_error(if detail.is_empty() {
                "SCAS operation is busy (HTTP 409)".to_owned()
            } else {
                format!("SCAS operation is busy (HTTP 409): {detail}")
            }));
        }
        status => return Err(scas_http_error("POST", path, status, &response.body)),
    }

    let posted: RemoteScasOperation = serde_json::from_slice(&response.body)
        .map_err(|error| format!("invalid SCAS operation response: {error}"))?;
    let remote_id = posted
        .id
        .ok_or_else(|| "SCAS operation response is missing an integer id".to_owned())?;
    let poll_path = format!("/internal/v1/scas/operations/{remote_id}");

    loop {
        let remaining = remaining_timeout(timeout, started);
        if remaining.is_zero() {
            return Err(scas_timeout_error(name, job.timeout));
        }
        let response = internal_http::request_unix(
            socket,
            "GET",
            &poll_path,
            None,
            None,
            remaining.min(MAX_SCAS_REQUEST_TIMEOUT),
            MAX_SCAS_RESPONSE_BYTES,
        )
        .map_err(|error| {
            if started.elapsed() >= timeout {
                scas_timeout_error(name, job.timeout)
            } else {
                bound_error(format!("SCAS GET {poll_path} failed: {error}"))
            }
        })?;
        if response.status != 200 {
            return Err(scas_http_error(
                "GET",
                &poll_path,
                response.status,
                &response.body,
            ));
        }
        let remote: RemoteScasOperation = serde_json::from_slice(&response.body)
            .map_err(|error| bound_error(format!("invalid SCAS operation response: {error}")))?;
        let status = remote
            .status
            .as_deref()
            .ok_or_else(|| format!("SCAS operation {remote_id} response is missing status"))?;
        match status {
            "succeeded" => {
                let result = remote.result.unwrap_or_default();
                return Ok(if result.len() > MAX_SCAS_RESULT_BYTES {
                    tail_bytes(&result, MAX_SCAS_RESULT_BYTES)
                } else {
                    result
                });
            }
            "failed" | "interrupted" | "cancelled" => {
                let detail = remote
                    .error
                    .filter(|error| !error.trim().is_empty())
                    .unwrap_or_else(|| format!("SCAS operation {remote_id} {status}"));
                return Err(bound_error(detail));
            }
            "queued" | "running" => {}
            other => {
                return Err(format!(
                    "SCAS operation {remote_id} returned unknown status {other:?}"
                ));
            }
        }
        let remaining = remaining_timeout(timeout, started);
        if remaining.is_zero() {
            return Err(scas_timeout_error(name, job.timeout));
        }
        thread::sleep(poll_interval.min(remaining));
    }
}

fn specs_timeout_error(name: &str, timeout_secs: u64) -> String {
    format!("specs job {name} timed out after {timeout_secs}s")
}

#[derive(Debug, Default, Deserialize)]
struct RemoteSpecsDownloadResponse {
    #[serde(default)]
    operation: Option<RemoteSpecsOperation>,
    #[serde(default)]
    status: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct RemoteSpecsOperation {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn specs_http_error(method: &str, path: &str, status: u16, body: &[u8]) -> String {
    let snippet = bounded_single_line(body, MAX_SPECS_ERROR_SNIPPET);
    let reason = match status {
        400 => "invalid request",
        503 => "service unavailable",
        _ => "failed",
    };
    if snippet.is_empty() {
        bound_error(format!("Specs {method} {path} {reason} (HTTP {status})"))
    } else {
        bound_error(format!(
            "Specs {method} {path} {reason} (HTTP {status}): {snippet}"
        ))
    }
}

fn run_specs_job(
    name: &str,
    job: &HubJob,
    socket: Option<&std::path::Path>,
    poll_interval: Duration,
) -> Result<String, String> {
    let Some(socket) = socket else {
        return Err(format!(
            "Specs peer socket is not configured; set hub.peers.{SPECS_PEER_NAME}"
        ));
    };
    let timeout = Duration::from_secs(job.timeout);
    let started = Instant::now();

    let (path, request_body) = match job.specs_operation() {
        HubSpecsOperation::Sync => ("/internal/v1/specs/sync", specs_request_body(job)),
        HubSpecsOperation::Fetch => {
            if job.documents.is_empty() {
                return Err("specs fetch job requires at least one document".to_owned());
            }
            ("/internal/v1/specs/fetch", specs_request_body(job))
        }
    };
    let body = serde_json::to_vec(&request_body)
        .map_err(|error| bound_error(format!("failed to encode Specs request: {error}")))?;

    let remaining = remaining_timeout(timeout, started);
    if remaining.is_zero() {
        return Err(specs_timeout_error(name, job.timeout));
    }
    let response = internal_http::request_unix(
        socket,
        "POST",
        path,
        Some(&body),
        Some("application/json"),
        remaining.min(MAX_SPECS_REQUEST_TIMEOUT),
        MAX_SPECS_RESPONSE_BYTES,
    )
    .map_err(|error| {
        if started.elapsed() >= timeout {
            specs_timeout_error(name, job.timeout)
        } else {
            bound_error(format!("Specs POST {path} failed: {error}"))
        }
    })?;

    match response.status {
        202 => {}
        409 => {
            let detail = bounded_single_line(&response.body, MAX_SPECS_ERROR_SNIPPET);
            return Err(bound_error(if detail.is_empty() {
                "Specs operation is busy (HTTP 409)".to_owned()
            } else {
                format!("Specs operation is busy (HTTP 409): {detail}")
            }));
        }
        status => return Err(specs_http_error("POST", path, status, &response.body)),
    }

    let posted: RemoteSpecsDownloadResponse = serde_json::from_slice(&response.body)
        .map_err(|error| bound_error(format!("invalid Specs operation response: {error}")))?;
    if posted.status.is_none() {
        return Err("Specs download response is missing status".to_owned());
    }
    let posted_operation = posted
        .operation
        .ok_or_else(|| "Specs download response is missing an operation".to_owned())?;
    let remote_id = posted_operation
        .id
        .ok_or_else(|| "Specs operation response is missing an integer id".to_owned())?;
    let poll_path = format!("/internal/v1/specs/operations/{remote_id}");

    loop {
        let remaining = remaining_timeout(timeout, started);
        if remaining.is_zero() {
            return Err(specs_timeout_error(name, job.timeout));
        }
        let response = internal_http::request_unix(
            socket,
            "GET",
            &poll_path,
            None,
            None,
            remaining.min(MAX_SPECS_REQUEST_TIMEOUT),
            MAX_SPECS_RESPONSE_BYTES,
        )
        .map_err(|error| {
            if started.elapsed() >= timeout {
                specs_timeout_error(name, job.timeout)
            } else {
                bound_error(format!("Specs GET {poll_path} failed: {error}"))
            }
        })?;
        if response.status != 200 {
            return Err(specs_http_error(
                "GET",
                &poll_path,
                response.status,
                &response.body,
            ));
        }
        let remote: RemoteSpecsOperation = serde_json::from_slice(&response.body)
            .map_err(|error| bound_error(format!("invalid Specs operation response: {error}")))?;
        if let Some(returned_id) = remote.id {
            if returned_id != remote_id {
                return Err(bound_error(format!(
                    "Specs operation {remote_id} response has mismatched id {returned_id}"
                )));
            }
        }
        let status = remote
            .status
            .as_deref()
            .ok_or_else(|| format!("Specs operation {remote_id} response is missing status"))?;
        match status {
            "succeeded" => {
                let result = remote.result.unwrap_or_default();
                return Ok(if result.len() > MAX_SPECS_RESULT_BYTES {
                    tail_bytes(&result, MAX_SPECS_RESULT_BYTES)
                } else {
                    result
                });
            }
            "failed" | "interrupted" | "cancelled" => {
                let detail = remote
                    .error
                    .filter(|error| !error.trim().is_empty())
                    .unwrap_or_else(|| format!("Specs operation {remote_id} {status}"));
                return Err(bound_error(detail));
            }
            "queued" | "running" => {}
            other => {
                return Err(format!(
                    "Specs operation {remote_id} returned unknown status {other:?}"
                ));
            }
        }
        let remaining = remaining_timeout(timeout, started);
        if remaining.is_zero() {
            return Err(specs_timeout_error(name, job.timeout));
        }
        thread::sleep(poll_interval.min(remaining));
    }
}

fn specs_request_body(job: &HubJob) -> Value {
    let mut body = Map::new();
    if !job.documents.is_empty() {
        body.insert("documents".to_owned(), json!(job.documents));
    }
    for (name, value) in [
        ("purge", job.purge),
        ("prefer_pdf", job.prefer_pdf),
        ("force", job.force),
        ("dry_run", job.dry_run),
    ] {
        if let Some(value) = value {
            body.insert(name.to_owned(), json!(value));
        }
    }
    Value::Object(body)
}

/// Parses a SCAS update job result and returns sorted, deduplicated document
/// ids for ZIP entries that ingested successfully and were not already in the
/// SCAS database (`ok == true && existing_doc == false` and non-empty
/// `doc_id`).
///
/// Legacy Hub compared SCAS document rows before/after the update; the Rust
/// SCAS update returns per-ZIP ingest summaries (`ScasUpdateOutcome::zips`), so
/// newly ingested document ids are treated as new document rows. Malformed
/// JSON or absent fields yield an empty list rather than an error.
pub fn scas_new_documents(result_json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<Value>(result_json) else {
        return Vec::new();
    };
    let Some(zips) = value.get("zips").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut ids = BTreeSet::new();
    for entry in zips {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if entry.get("ok").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if entry.get("existing_doc").and_then(Value::as_bool) != Some(false) {
            continue;
        }
        let Some(doc_id) = entry.get("doc_id").and_then(Value::as_str) else {
            continue;
        };
        let doc_id = doc_id.trim();
        if doc_id.is_empty() {
            continue;
        }
        ids.insert(doc_id.to_owned());
    }
    ids.into_iter().collect()
}

fn is_allowed_http_method(method: &str) -> bool {
    ["GET", "POST", "PUT", "PATCH", "DELETE"]
        .into_iter()
        .any(|allowed| method.eq_ignore_ascii_case(allowed))
}

fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_forbidden_http_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn safe_preview(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for character in text.chars() {
        let rendered = if character.is_control() {
            '?'
        } else {
            character
        };
        if out.len() + rendered.len_utf8() > limit {
            break;
        }
        out.push(rendered);
    }
    out
}

fn validate_http_action(action: &HubAction) -> Result<(), String> {
    if !is_allowed_http_method(&action.method) {
        return Err(format!(
            "unsupported HTTP method {:?}; expected GET, POST, PUT, PATCH or DELETE",
            safe_preview(&action.method, 32)
        ));
    }
    validate_http_url(&action.url)?;
    if action.json.is_some() && !action.body.is_empty() {
        return Err("`json` and `body` must not be set together".to_owned());
    }
    for (name, value) in &action.headers {
        if name.is_empty()
            || name.len() > MAX_HUB_HEADER_NAME_BYTES
            || !name.bytes().all(is_http_token_byte)
        {
            return Err(format!("invalid header name {:?}", safe_preview(name, 64)));
        }
        if value.chars().any(|character| {
            character == '\r' || character == '\n' || character == '\0' || character.is_control()
        }) {
            return Err(format!(
                "header {name:?} value must not contain CR/LF, NUL or control characters"
            ));
        }
        if is_forbidden_http_header(name) {
            return Err(format!(
                "header {name:?} is not allowed (hop-by-hop, Host and Content-Length headers are managed internally)"
            ));
        }
    }
    Ok(())
}

fn validate_http_url(url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Err("URL must not be empty".to_owned());
    }
    if url
        .chars()
        .any(|character| character.is_control() || character.is_whitespace() || character == '\\')
    {
        return Err(
            "URL must not contain whitespace, control characters or backslashes".to_owned(),
        );
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err("URL must be an absolute http:// or https:// URL".to_owned());
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(format!(
            "unsupported URL scheme {scheme:?}; expected http or https"
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("absolute URL must include a host".to_owned());
    }
    Ok(())
}

fn run_http_action(action: &HubAction) -> Result<String, String> {
    validate_http_action(action)
        .map_err(|message| bound_error(format!("invalid HTTP action configuration: {message}")))?;
    let timeout = Duration::from_secs(action.timeout);
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .timeout_connect(timeout)
        .build();
    let method = action.method.to_ascii_uppercase();
    let mut request = agent.request(&method, &action.url);
    for (name, value) in &action.headers {
        request = request.set(name, value);
    }
    let has_content_type = action
        .headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-type"));

    let result = if let Some(json_body) = &action.json {
        let encoded = serde_json::to_vec(json_body)
            .map_err(|error| bound_error(format!("failed to encode JSON body: {error}")))?;
        if !has_content_type {
            request = request.set("Content-Type", "application/json");
        }
        request.send_bytes(&encoded)
    } else if !action.body.is_empty() {
        if !has_content_type {
            request = request.set("Content-Type", "text/plain; charset=utf-8");
        }
        request.send_bytes(action.body.as_bytes())
    } else {
        request.call()
    };

    match result {
        Ok(response) => handle_http_response(response),
        Err(ureq::Error::Status(code, response)) => {
            let body = read_http_response_body(response).map_err(|error| {
                bound_error(format!("HTTP {code}: response body read failed: {error}"))
            })?;
            Err(bound_error(http_status_error(code, &body)))
        }
        Err(ureq::Error::Transport(transport)) => {
            Err(bound_error(format!("request failed: {}", transport.kind())))
        }
    }
}

fn read_http_response_body(response: ureq::Response) -> Result<Vec<u8>, std::io::Error> {
    let mut body = Vec::new();
    let mut reader = response.into_reader().take(MAX_HTTP_READ_BYTES as u64);
    reader.read_to_end(&mut body)?;
    Ok(body)
}

fn handle_http_response(response: ureq::Response) -> Result<String, String> {
    let code = response.status();
    let body = read_http_response_body(response)
        .map_err(|error| bound_error(format!("HTTP {code}: response body read failed: {error}")))?;
    if code >= 400 {
        return Err(bound_error(http_status_error(code, &body)));
    }
    let text = String::from_utf8_lossy(&body);
    let combined = format!("HTTP {code}\n{text}");
    Ok(tail_bytes(&combined, MAX_OUTPUT_TAIL_BYTES))
}

fn http_status_error(code: u16, body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    let first_line = trimmed.lines().next().unwrap_or("");
    let mut snippet = String::new();
    for character in first_line.chars() {
        if snippet.len() + character.len_utf8() > MAX_HTTP_ERROR_LINE_CHARS {
            break;
        }
        snippet.push(character);
    }
    format!("HTTP {code}: {snippet}")
}

fn tail_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn bound_error(mut text: String) -> String {
    if text.len() <= MAX_ERROR_BYTES {
        return text;
    }
    let limit = MAX_ERROR_BYTES.saturating_sub(3);
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("...");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_trigger_strips_control_and_bounds_bytes() {
        assert_eq!(sanitize_trigger("operator"), "operator");
        assert_eq!(sanitize_trigger("oper\u{0}\n\t\u{7}ator"), "operator");
        assert_eq!(sanitize_trigger("\n\t\u{0}"), "unknown");
        assert_eq!(sanitize_trigger(""), "unknown");
        let long = "a".repeat(100);
        assert_eq!(sanitize_trigger(&long), "a".repeat(MAX_TRIGGER_BYTES));
        let unicode = "é".repeat(40);
        let truncated = sanitize_trigger(&unicode);
        assert!(truncated.len() <= MAX_TRIGGER_BYTES);
        assert!(truncated.chars().all(|ch| ch == 'é'));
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
                {"ok": true, "existing_doc": "false", "doc_id": "33511-string-flag"},
                "not-an-object"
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
}
