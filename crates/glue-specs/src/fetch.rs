//! Specs fetch status, document input validation, the background operation
//! service and the shared fetch/sync downloader pipeline.
//!
//! The pipeline mirrors `spec_downloader`/`sync_specs` semantics using the
//! native [`RemoteTransport`] and P1-08 archive preparation pieces. Fetch and
//! sync share one cross-process lock resource (`specs.download`) and one
//! bounded [`TaskRunner`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use glue_3gpp::downloader::{
    is_pdf_snapshot_dir, output_exists, select_downloads, ArchiveProcessor, ConvertError,
    DocConverter, PdfSource, ProcessOptions, ProcessorSummary,
};
use glue_3gpp::{
    parse_release_dir_letter, CatalogUpdateSelection, DownloadOptions, RemoteTransport,
    UpdateOutcome,
};
use glue_core::ops::Operation;
use glue_core::task::{SubmitOutcome, TaskRunner};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::operations::{
    now_rfc3339, open_runner, operation_event, FetchHistoryEntry, FetchHistoryRecord,
    RuntimeContext, SpecsControlStore, SpecsOpsError, SpecsStoreError, SPECS_DOWNLOAD_RESOURCE,
};
use crate::settings::{
    group_documents_by_series, normalize_document_numbers, FetchFlagOverrides, FetchOptions,
    SpecsFetchSettings, MAX_OUTPUT_TAIL_CHARS,
};

/// Error stored on a fetch interrupted by process exit and reconciled at
/// startup.
pub const RECONCILE_INTERRUPTED_ERROR: &str =
    "interrupted: fetch owner process exited before completion";

/// Fetch job state. Serializes to the legacy lowercase status strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchState {
    Idle,
    Running,
    Ok,
    Failed,
}

impl FetchState {
    /// Stable lowercase representation used in JSON, SQL and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for FetchState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for FetchState {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "idle" => Ok(Self::Idle),
            "running" => Ok(Self::Running),
            "ok" => Ok(Self::Ok),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown fetch status {other:?}")),
        }
    }
}

/// Legacy `/api/fetch/status` JSON shape.
///
/// Field names and order match the legacy dictionary: `status`, `documents`,
/// `started`, `finished`, `output`, `error`. Timestamps are UTC RFC 3339 with
/// millisecond precision and a `Z` suffix; `output` holds the last 4000
/// characters of combined progress/errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchStatus {
    pub status: FetchState,
    pub documents: Vec<String>,
    pub started: Option<String>,
    pub finished: Option<String>,
    pub output: String,
    pub error: Option<String>,
}

impl Default for FetchStatus {
    fn default() -> Self {
        Self::idle()
    }
}

impl FetchStatus {
    /// Initial status before any fetch has run.
    pub fn idle() -> Self {
        Self {
            status: FetchState::Idle,
            documents: Vec::new(),
            started: None,
            finished: None,
            output: String::new(),
            error: None,
        }
    }

    /// Status for a just-started running fetch.
    pub fn running(documents: Vec<String>, started: String) -> Self {
        Self {
            status: FetchState::Running,
            documents,
            started: Some(started),
            finished: None,
            output: String::new(),
            error: None,
        }
    }

    /// True when a fetch is currently marked running.
    pub fn is_running(&self) -> bool {
        self.status == FetchState::Running
    }
}

/// Document input accepted by the fetch API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentsInput {
    List(Vec<String>),
    Text(String),
}

impl From<Vec<String>> for DocumentsInput {
    fn from(value: Vec<String>) -> Self {
        Self::List(value)
    }
}

impl From<&str> for DocumentsInput {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for DocumentsInput {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// Errors parsing `/api/fetch`-style document input.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FetchInputError {
    #[error("documents must be a list or comma-separated string")]
    WrongType,

    #[error("{0}")]
    Invalid(String),
}

/// Parse and validate fetch document input.
///
/// Text input is comma-separated; every token is trimmed and empty tokens are
/// dropped. Validation is strict (`NN.NNN` or `NN.NNN-N`), duplicates are
/// removed and the result is sorted.
pub fn parse_fetch_documents(input: DocumentsInput) -> Result<Vec<String>, FetchInputError> {
    let tokens = match input {
        DocumentsInput::List(values) => values,
        DocumentsInput::Text(text) => text.split(',').map(str::to_owned).collect(),
    };
    normalize_document_numbers(tokens).map_err(FetchInputError::Invalid)
}

/// Parse a JSON value the way legacy `/api/fetch` accepts `documents`.
///
/// Strings are comma-separated tokens; arrays must contain strings. Other
/// JSON types return [`FetchInputError::WrongType`].
pub fn parse_fetch_documents_value(value: &Value) -> Result<Vec<String>, FetchInputError> {
    let input = match value {
        Value::String(text) => DocumentsInput::Text(text.clone()),
        Value::Array(items) => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(value) => list.push(value.clone()),
                    _ => return Err(FetchInputError::WrongType),
                }
            }
            DocumentsInput::List(list)
        }
        _ => return Err(FetchInputError::WrongType),
    };
    parse_fetch_documents(input)
}

/// Summary returned by [`SpecsOperations::reconcile_startup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileSummary {
    /// Active operations orphaned by dead processes and marked interrupted.
    pub interrupted_operations: Vec<Operation>,
    /// True when a persisted running fetch status was marked failed.
    pub fetch_interrupted: bool,
    /// Final failed fetch status when [`Self::fetch_interrupted`] is true.
    pub fetch_status: Option<FetchStatus>,
}

impl ReconcileSummary {
    /// Number of orphaned operations marked interrupted.
    pub fn interrupted_count(&self) -> usize {
        self.interrupted_operations.len()
    }
}

/// Background Specs operations service (fetch/sync) backed by a shared
/// [`TaskRunner`] and the role control database.
///
/// Cloning is cheap and shares the runner, settings and control store.
#[derive(Clone)]
pub struct SpecsOperations {
    pub(crate) runner: Arc<TaskRunner>,
    pub(crate) settings: Arc<SpecsFetchSettings>,
    pub(crate) store: SpecsControlStore,
    pub(crate) status_lock: Arc<Mutex<()>>,
    pub(crate) source: String,
}

/// Alias matching the role-service terminology used by callers.
pub type FetchService = SpecsOperations;

impl SpecsOperations {
    /// Creates a service using `settings.jobs.max(1)` worker threads and
    /// source label `"specs"`.
    pub fn new(
        state_dir: impl AsRef<Path>,
        settings: SpecsFetchSettings,
    ) -> Result<Self, SpecsOpsError> {
        let concurrency = settings.jobs.max(1);
        Self::with_concurrency(state_dir, "specs", concurrency, settings)
    }

    /// Creates a service with an explicit source label and runner concurrency.
    pub fn with_concurrency(
        state_dir: impl AsRef<Path>,
        source: &str,
        concurrency: usize,
        mut settings: SpecsFetchSettings,
    ) -> Result<Self, SpecsOpsError> {
        let state_dir = state_dir.as_ref();
        settings.state_dir = state_dir.to_path_buf();
        let (runner, store) = open_runner(state_dir, source, concurrency)?;
        let source = runner.source().to_owned();
        Ok(Self {
            runner,
            settings: Arc::new(settings),
            store,
            status_lock: Arc::new(Mutex::new(())),
            source,
        })
    }

    /// Creates a service around an existing runner (sharing its control DB).
    pub fn from_runner(
        runner: Arc<TaskRunner>,
        mut settings: SpecsFetchSettings,
    ) -> Result<Self, SpecsOpsError> {
        if let Some(parent) = runner
            .db_path()
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            settings.state_dir = parent.to_path_buf();
        }
        let store = SpecsControlStore::open(runner.db_path())?;
        let source = runner.source().to_owned();
        Ok(Self {
            runner,
            settings: Arc::new(settings),
            store,
            status_lock: Arc::new(Mutex::new(())),
            source,
        })
    }

    /// Service settings snapshot.
    pub fn settings(&self) -> &SpecsFetchSettings {
        &self.settings
    }

    /// Shared task runner.
    pub fn runner(&self) -> &Arc<TaskRunner> {
        &self.runner
    }

    /// Control database path.
    pub fn db_path(&self) -> &Path {
        self.store.path()
    }

    pub(crate) fn runtime(&self) -> RuntimeContext {
        RuntimeContext {
            settings: Arc::clone(&self.settings),
            store: self.store.clone(),
            status_lock: Arc::clone(&self.status_lock),
            source: self.source.clone(),
        }
    }

    /// Latest persisted fetch status, or the idle default when none exists.
    pub fn fetch_status(&self) -> FetchStatus {
        self.store
            .try_fetch_status()
            .unwrap_or_else(|_| FetchStatus::idle())
    }

    /// Fallible read of the latest persisted fetch status.
    pub fn try_fetch_status(&self) -> Result<FetchStatus, SpecsStoreError> {
        self.store.try_fetch_status()
    }

    /// Persisted fetch/sync history, newest first.
    pub fn history(&self, limit: usize) -> Result<Vec<FetchHistoryEntry>, SpecsOpsError> {
        Ok(self.store.history(None, limit)?)
    }

    /// Persisted fetch history rows, newest first.
    pub fn fetch_history(&self, limit: usize) -> Result<Vec<FetchHistoryEntry>, SpecsOpsError> {
        Ok(self.store.history(Some("fetch"), limit)?)
    }

    /// Persisted sync history rows, newest first.
    pub fn sync_history(&self, limit: usize) -> Result<Vec<FetchHistoryEntry>, SpecsOpsError> {
        Ok(self.store.history(Some("sync"), limit)?)
    }

    /// Reconciles startup state: orphaned operations are marked interrupted
    /// by the task runner, and a persisted running fetch status with no live
    /// download operation is marked failed with an interrupted message.
    pub fn reconcile_startup(&self) -> Result<ReconcileSummary, SpecsOpsError> {
        let interrupted_operations = self.runner.reconcile_startup()?;
        let active = self.runner.ops().list_active()?;
        let download_active = active
            .iter()
            .any(|operation| operation.resource.as_deref() == Some(SPECS_DOWNLOAD_RESOURCE));
        let mut summary = ReconcileSummary {
            interrupted_operations,
            fetch_interrupted: false,
            fetch_status: None,
        };
        if download_active {
            return Ok(summary);
        }

        let current = self.store.try_fetch_status()?;
        if current.status != FetchState::Running {
            return Ok(summary);
        }

        let finished = now_rfc3339();
        let mut failed = current;
        failed.status = FetchState::Failed;
        failed.finished = Some(finished.clone());
        failed.error = Some(RECONCILE_INTERRUPTED_ERROR.to_owned());
        let operation_id = summary
            .interrupted_operations
            .iter()
            .rev()
            .find(|operation| operation.kind == "specs.fetch")
            .map(|operation| operation.id);
        let record = FetchHistoryRecord {
            operation_id,
            kind: "fetch".to_owned(),
            documents: failed.documents.clone(),
            status: "failed".to_owned(),
            started_at: failed.started.clone(),
            finished_at: Some(finished.clone()),
            output: failed.output.clone(),
            error: failed.error.clone(),
        };
        let event = operation_event(
            "fetch",
            operation_id,
            &failed.documents,
            "failed",
            failed.error.as_deref(),
            Some(&finished),
            &self.source,
        );
        {
            let _guard = self
                .status_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.store.complete_fetch(&failed, &record, Some(&event))?;
        }
        summary.fetch_interrupted = true;
        summary.fetch_status = Some(failed);
        Ok(summary)
    }

    /// Starts a background fetch from `/api/fetch`-style input.
    pub fn start_fetch(&self, input: DocumentsInput) -> Result<Operation, SpecsOpsError> {
        let options = self.settings.fetch_options();
        self.start_fetch_with_options(input, options)
    }

    /// Starts a background fetch applying per-run downloader flag overrides.
    pub fn start_fetch_with_flags(
        &self,
        input: DocumentsInput,
        overrides: FetchFlagOverrides,
    ) -> Result<Operation, SpecsOpsError> {
        let options = overrides.apply(self.settings.fetch_options());
        self.start_fetch_with_options(input, options)
    }

    /// Starts a background fetch with explicit downloader flags.
    pub fn start_fetch_with_options(
        &self,
        input: DocumentsInput,
        options: FetchOptions,
    ) -> Result<Operation, SpecsOpsError> {
        if self.settings.transport.is_none() {
            return Err(SpecsOpsError::NoDownloaderConfigured);
        }
        let documents = parse_fetch_documents(input)
            .map_err(|error| SpecsOpsError::InvalidInput(error.to_string()))?;
        self.start_fetch_validated(documents, options)
    }

    /// Starts a background fetch from a list of document tokens.
    pub fn start_fetch_documents(
        &self,
        documents: Vec<String>,
    ) -> Result<Operation, SpecsOpsError> {
        self.start_fetch(DocumentsInput::List(documents))
    }

    /// Starts a background fetch from a comma-separated document string.
    pub fn start_fetch_text(&self, text: &str) -> Result<Operation, SpecsOpsError> {
        self.start_fetch(DocumentsInput::Text(text.to_owned()))
    }

    /// Starts a background fetch from a JSON `documents` value.
    pub fn start_fetch_value(&self, value: &Value) -> Result<Operation, SpecsOpsError> {
        if self.settings.transport.is_none() {
            return Err(SpecsOpsError::NoDownloaderConfigured);
        }
        let documents = parse_fetch_documents_value(value)
            .map_err(|error| SpecsOpsError::InvalidInput(error.to_string()))?;
        self.start_fetch_validated(documents, self.settings.fetch_options())
    }

    fn start_fetch_validated(
        &self,
        documents: Vec<String>,
        options: FetchOptions,
    ) -> Result<Operation, SpecsOpsError> {
        if self.settings.transport.is_none() {
            return Err(SpecsOpsError::NoDownloaderConfigured);
        }
        let started = now_rfc3339();
        let running = FetchStatus::running(documents.clone(), started);
        let params = json!({
            "documents": documents,
            "latest_only": options.latest_only,
            "extract": options.extract,
            "pdf": options.pdf,
            "purge": options.purge,
            "prefer_pdf": options.prefer_pdf,
            "force": options.force,
            "dry_run": options.dry_run,
        });
        self.submit_background(
            RunKind::Fetch,
            documents,
            options,
            Some(running),
            true,
            params,
        )
    }

    /// Reads the persisted operation row for `id`.
    pub fn operation(&self, id: i64) -> Result<Option<Operation>, SpecsOpsError> {
        Ok(self.runner.operation(id)?)
    }

    /// Lists newest persisted operations, at most `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, SpecsOpsError> {
        Ok(self.runner.ops().list(limit)?)
    }

    /// Waits up to `timeout` for an operation to reach a terminal status.
    pub fn wait(
        &self,
        operation_id: i64,
        timeout: Duration,
    ) -> Result<Option<Operation>, SpecsOpsError> {
        Ok(self.runner.wait(operation_id, timeout)?)
    }

    /// Waits up to `timeout` for an operation to reach a terminal status.
    pub fn wait_operation(
        &self,
        operation_id: i64,
        timeout: Duration,
    ) -> Result<Option<Operation>, SpecsOpsError> {
        self.wait(operation_id, timeout)
    }

    /// Convenience wrapper around [`Self::wait_operation`].
    pub fn wait_fetch(&self, operation_id: i64, timeout: Duration) -> Option<Operation> {
        self.wait_operation(operation_id, timeout).ok().flatten()
    }

    pub(crate) fn submit_background(
        &self,
        run_kind: RunKind,
        documents: Vec<String>,
        options: FetchOptions,
        initial_fetch_status: Option<FetchStatus>,
        wait_started: bool,
        params: Value,
    ) -> Result<Operation, SpecsOpsError> {
        let params_json = serde_json::to_string(&params)
            .map_err(|error| SpecsOpsError::InvalidInput(error.to_string()))?;
        let operation_kind = run_kind.operation_kind();
        let operation_slot = new_operation_slot();
        let started_signal = wait_started.then(new_start_signal);
        let context = self.runtime();
        let task_slot = Arc::clone(&operation_slot);
        let task_signal = started_signal.clone();
        let task_documents = documents;
        let task_options = options;
        let task_status = initial_fetch_status;

        let outcome = self.runner.submit(
            operation_kind,
            Some(SPECS_DOWNLOAD_RESOURCE),
            Some(&params_json),
            None,
            move || {
                let operation_id = wait_for_operation_id(&task_slot);
                execute_operation(
                    context,
                    operation_id,
                    run_kind,
                    task_documents,
                    task_options,
                    task_status,
                    task_signal,
                )
            },
        )?;

        match outcome {
            SubmitOutcome::Accepted(operation) => {
                complete_operation_slot(&operation_slot, operation.id);
                if let Some(signal) = started_signal {
                    wait_for_started(&signal);
                }
                Ok(operation)
            }
            SubmitOutcome::Busy { existing, .. } => Err(SpecsOpsError::Busy {
                existing: existing.map(Box::new),
            }),
        }
    }
}

/// Operation kind used by the shared pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunKind {
    Fetch,
    Sync,
}

impl RunKind {
    pub(crate) const fn operation_kind(self) -> &'static str {
        match self {
            Self::Fetch => "specs.fetch",
            Self::Sync => "specs.sync",
        }
    }

    pub(crate) const fn history_kind(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Sync => "sync",
        }
    }
}

type OperationSlot = Arc<(Mutex<Option<i64>>, Condvar)>;
type StartSignal = Arc<(Mutex<bool>, Condvar)>;

fn new_operation_slot() -> OperationSlot {
    Arc::new((Mutex::new(None), Condvar::new()))
}

fn complete_operation_slot(slot: &OperationSlot, operation_id: i64) {
    let mut guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some(operation_id);
    slot.1.notify_all();
}

fn wait_for_operation_id(slot: &OperationSlot) -> i64 {
    let mut guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if let Some(operation_id) = *guard {
            return operation_id;
        }
        guard = slot.1.wait(guard).unwrap_or_else(PoisonError::into_inner);
    }
}

fn new_start_signal() -> StartSignal {
    Arc::new((Mutex::new(false), Condvar::new()))
}

fn signal_started(signal: &StartSignal) {
    let mut guard = signal.0.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = true;
    signal.1.notify_all();
}

fn wait_for_started(signal: &StartSignal) {
    let mut guard = signal.0.lock().unwrap_or_else(PoisonError::into_inner);
    while !*guard {
        guard = signal.1.wait(guard).unwrap_or_else(PoisonError::into_inner);
    }
}

/// Background task entry point shared by fetch and sync.
pub(crate) fn execute_operation(
    context: RuntimeContext,
    operation_id: i64,
    run_kind: RunKind,
    documents: Vec<String>,
    options: FetchOptions,
    initial_fetch_status: Option<FetchStatus>,
    start_signal: Option<StartSignal>,
) -> Result<Option<String>, String> {
    let started_at = initial_fetch_status
        .as_ref()
        .and_then(|status| status.started.clone())
        .unwrap_or_else(now_rfc3339);
    let mut recorder = Recorder::new(
        context.clone(),
        operation_id,
        run_kind,
        documents,
        started_at,
        initial_fetch_status,
    );

    let mut initial_error = None;
    if run_kind == RunKind::Fetch {
        if let Some(status) = recorder.fetch_status.as_ref() {
            let _guard = context
                .status_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Err(error) = context.store.upsert_fetch_status(status) {
                initial_error = Some(format!("failed to persist fetch status: {error}"));
            }
        }
    }
    if let Some(signal) = start_signal {
        signal_started(&signal);
    }
    if let Some(error) = initial_error {
        return recorder.finish(Err(error));
    }

    let documents_snapshot = recorder.documents.clone();
    let outcome = run_pipeline(
        &mut recorder,
        &context.settings,
        &options,
        &documents_snapshot,
    );
    let success = outcome.is_ok();
    if success && !options.dry_run {
        if run_kind == RunKind::Fetch && !recorder.documents.is_empty() {
            refresh_titles_after_fetch(&mut recorder, &context.settings);
        }
        if let Some(index) = &context.settings.index {
            index.scan();
        }
    }
    recorder.finish(outcome)
}

/// Maximum characters retained in one post-fetch title-refresh warning line.
const MAX_TITLE_REFRESH_WARNING_CHARS: usize = 500;

/// Refresh catalog titles for the fetched documents after a successful
/// non-dry-run fetch (legacy `_after_fetch` hook).
///
/// Uses the shared locked catalog update path with the injected series-page
/// source. Every failure is reported as a single bounded warning line on the
/// fetch output and never fails the fetch itself.
fn refresh_titles_after_fetch(recorder: &mut Recorder, settings: &SpecsFetchSettings) {
    let Some(source) = settings.title_source.as_deref() else {
        recorder.line("warning: title refresh after fetch skipped: no title source configured");
        return;
    };
    let selection = CatalogUpdateSelection {
        documents: recorder.documents.clone(),
        ..CatalogUpdateSelection::default()
    };
    let result = crate::runtime::update_catalog_locked(
        &settings.state_dir,
        &settings.catalog_path,
        settings.index.as_deref(),
        &selection,
        |series| source.fetch_series(series),
    );
    match result {
        Ok(outcome) => {
            if let Some(warning) = title_refresh_outcome_warning(&outcome) {
                recorder.line(bounded_title_refresh_warning(&warning));
            }
        }
        Err(error) => {
            let warning = format!("warning: title refresh after fetch failed: {error}");
            recorder.line(bounded_title_refresh_warning(&warning));
        }
    }
}

fn title_refresh_outcome_warning(outcome: &UpdateOutcome) -> Option<String> {
    if outcome.exit_code == 0 && outcome.warnings.is_empty() && outcome.error.is_none() {
        return None;
    }
    let mut details = Vec::new();
    if let Some(error) = &outcome.error {
        details.push(error.clone());
    }
    details.extend(outcome.warnings.iter().cloned());
    if details.is_empty() {
        details.push(format!("exit code {}", outcome.exit_code));
    }
    Some(format!(
        "warning: title refresh after fetch completed with exit code {}: {}",
        outcome.exit_code,
        details.join("; ")
    ))
}

fn bounded_title_refresh_warning(message: &str) -> String {
    let single_line: String = message
        .chars()
        .map(|character| match character {
            '\n' | '\r' => ' ',
            other => other,
        })
        .collect();
    let mut chars = single_line.chars();
    let mut bounded: String = chars
        .by_ref()
        .take(MAX_TITLE_REFRESH_WARNING_CHARS)
        .collect();
    if chars.next().is_some() {
        bounded.push_str("...");
    }
    bounded
}

struct Recorder {
    context: RuntimeContext,
    operation_id: i64,
    kind: RunKind,
    documents: Vec<String>,
    started_at: String,
    output: String,
    fetch_status: Option<FetchStatus>,
}

impl Recorder {
    fn new(
        context: RuntimeContext,
        operation_id: i64,
        kind: RunKind,
        documents: Vec<String>,
        started_at: String,
        fetch_status: Option<FetchStatus>,
    ) -> Self {
        let output = fetch_status
            .as_ref()
            .map(|status| status.output.clone())
            .unwrap_or_default();
        Self {
            context,
            operation_id,
            kind,
            documents,
            started_at,
            output,
            fetch_status,
        }
    }

    fn line(&mut self, text: impl AsRef<str>) {
        self.output.push_str(text.as_ref());
        self.output.push('\n');
        self.output = truncate_tail(&self.output, MAX_OUTPUT_TAIL_CHARS);
        if let Some(status) = self.fetch_status.as_mut() {
            status.output = self.output.clone();
            let _guard = self
                .context
                .status_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let _ = self.context.store.upsert_fetch_status(status);
        }
    }

    fn finish(mut self, outcome: Result<(), String>) -> Result<Option<String>, String> {
        let finished = now_rfc3339();
        let status_str = if outcome.is_ok() { "ok" } else { "failed" };
        let error = outcome.err();
        let history_output = truncate_tail(&self.output, MAX_OUTPUT_TAIL_CHARS);
        if let Some(status) = self.fetch_status.as_mut() {
            status.status = if error.is_none() {
                FetchState::Ok
            } else {
                FetchState::Failed
            };
            status.finished = Some(finished.clone());
            status.error = error.clone();
            status.output = history_output.clone();
        }
        let record = FetchHistoryRecord {
            operation_id: Some(self.operation_id),
            kind: self.kind.history_kind().to_owned(),
            documents: self.documents.clone(),
            status: status_str.to_owned(),
            started_at: Some(self.started_at.clone()),
            finished_at: Some(finished.clone()),
            output: history_output,
            error: error.clone(),
        };
        let event = operation_event(
            self.kind.history_kind(),
            Some(self.operation_id),
            &self.documents,
            status_str,
            error.as_deref(),
            Some(&finished),
            &self.context.source,
        );
        let persist = {
            let _guard = self
                .context
                .status_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match (self.kind, self.fetch_status.as_ref()) {
                (RunKind::Fetch, Some(status)) => self
                    .context
                    .store
                    .complete_fetch(status, &record, Some(&event))
                    .map(|_| ()),
                _ => self
                    .context
                    .store
                    .record_history(&record, Some(&event))
                    .map(|_| ()),
            }
        };
        if let Err(error) = persist {
            return Err(format!(
                "failed to persist {} result: {error}",
                self.kind.history_kind()
            ));
        }
        match error {
            Some(error) => Err(error),
            None => Ok(Some(
                json!({
                    "kind": self.kind.history_kind(),
                    "status": "ok",
                    "documents": self.documents,
                })
                .to_string(),
            )),
        }
    }
}

struct MissingConverter;

impl DocConverter for MissingConverter {
    fn convert(
        &self,
        _doc_path: &Path,
        _timeout: Duration,
    ) -> Result<std::path::PathBuf, ConvertError> {
        Err(ConvertError::NotFound)
    }
}

fn truncate_tail(value: &str, max_chars: usize) -> String {
    let count = value.chars().count();
    if count <= max_chars {
        value.to_owned()
    } else {
        value.chars().skip(count - max_chars).collect()
    }
}

fn format_timeout_seconds(timeout: Duration) -> String {
    let seconds = timeout.as_secs_f64();
    if seconds.fract() == 0.0 {
        format!("{}", timeout.as_secs())
    } else {
        format!("{seconds}")
    }
}

fn timeout_message(timeout: Duration) -> String {
    format!("fetch timed out after {}s", format_timeout_seconds(timeout))
}

fn timed_out(started: Instant, timeout: Duration) -> bool {
    started.elapsed() > timeout
}

fn timeout_failure(recorder: &mut Recorder, timeout: Duration) -> Result<(), String> {
    let message = timeout_message(timeout);
    recorder.line(&message);
    Err(message)
}

fn discover_pdf_source(
    settings: &SpecsFetchSettings,
    transport: &dyn RemoteTransport,
    recorder: &mut Recorder,
) -> Option<PdfSource> {
    let root = settings.pdf_root.trim_end_matches('/');
    let entries = match transport.list_dir(root) {
        Ok(entries) => entries
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<String>>(),
        Err(error) => {
            recorder.line(format!(
                "PDF source unavailable ({error}); using archive conversion"
            ));
            return None;
        }
    };
    let mut snapshots: Vec<String> = entries
        .into_iter()
        .filter(|entry| is_pdf_snapshot_dir(entry))
        .collect();
    snapshots.sort();
    let snapshot = snapshots.pop()?;
    let snapshot_path = format!("{root}/{snapshot}");
    let entries = match transport.list_dir(&snapshot_path) {
        Ok(entries) => entries
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>(),
        Err(error) => {
            recorder.line(format!(
                "Failed to list PDF snapshot {snapshot_path} ({error}); using archive conversion"
            ));
            return None;
        }
    };
    let mut releases: Vec<String> = entries
        .into_iter()
        .filter(|entry| {
            let Some(letter) = parse_release_dir_letter(entry) else {
                return false;
            };
            if settings.major_versions.is_empty() {
                return true;
            }
            let letter = letter.to_string();
            settings.major_versions.iter().any(|major| major == &letter)
        })
        .collect();
    releases.sort();
    if releases.is_empty() {
        return None;
    }
    Some(PdfSource::new(snapshot_path, releases))
}

fn strip_final_four(value: &str) -> String {
    let count = value.chars().count();
    if count < 4 {
        String::new()
    } else {
        value.chars().take(count - 4).collect()
    }
}

fn archive_stem(filename: &str) -> String {
    Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename)
        .to_owned()
}

fn close_processor(processor: &mut Option<ArchiveProcessor>) -> Option<ProcessorSummary> {
    processor.take().map(ArchiveProcessor::close)
}

fn run_pipeline(
    recorder: &mut Recorder,
    settings: &SpecsFetchSettings,
    options: &FetchOptions,
    documents: &[String],
) -> Result<(), String> {
    if documents.is_empty() {
        recorder.line(format!(
            "No PDF document numbers found in {}",
            settings.archive_dir.display()
        ));
        return Ok(());
    }
    if options.dry_run {
        let releases = if settings.major_versions.is_empty() {
            "latest only".to_owned()
        } else {
            settings.major_versions.join(",")
        };
        recorder.line(format!(
            "Dry run: tracking {} document(s) ({releases})",
            documents.len()
        ));
        recorder.line(format!("Dry run: documents {}", documents.join(",")));
        recorder.line(format!(
            "Dry run: output directory {}",
            settings.archive_dir.display()
        ));
        return Ok(());
    }

    let transport = settings
        .transport
        .as_deref()
        .ok_or_else(|| "no downloader configured (set SPEC_DOWNLOADER)".to_owned())?;
    let started = Instant::now();
    let timeout = settings.timeout;
    if timed_out(started, timeout) {
        return timeout_failure(recorder, timeout);
    }
    if let Err(error) = fs::create_dir_all(&settings.archive_dir) {
        let message = format!(
            "failed to create archive directory {}: {error}",
            settings.archive_dir.display()
        );
        recorder.line(&message);
        return Err(message);
    }

    let grouped = match group_documents_by_series(documents) {
        Ok(grouped) => grouped,
        Err(error) => {
            recorder.line(&error);
            return Err(error);
        }
    };
    let pdf_source = if options.pdf && !options.extract {
        discover_pdf_source(settings, transport, recorder)
    } else {
        None
    };
    let needs_processor = options.extract || options.pdf;
    let process_options = ProcessOptions {
        extract: options.extract,
        pdf: options.pdf,
        purge: options.purge,
        timeout: settings.timeout,
        limits: settings.zip_limits.clone(),
    };
    let converter: Option<Arc<dyn DocConverter>> = if needs_processor {
        match &settings.converter {
            Some(converter) => Some(Arc::clone(converter)),
            None if options.pdf => None,
            None => Some(Arc::new(MissingConverter)),
        }
    } else {
        None
    };

    let mut failures = 0usize;
    let mut details: Vec<String> = Vec::new();

    for (series, requested) in grouped {
        if timed_out(started, timeout) {
            return timeout_failure(recorder, timeout);
        }
        let series_dir = settings.archive_series_dir(&series);
        let entries = match transport.list_dir(&series_dir) {
            Ok(entries) => entries
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>(),
            Err(error) => {
                recorder.line(format!("Failed to list series {series}: {error}"));
                failures += 1;
                details.push(format!("series {series}: {error}"));
                continue;
            }
        };
        if timed_out(started, timeout) {
            return timeout_failure(recorder, timeout);
        }
        let series_documents = crate::settings::filter_series_documents(&entries, &requested);

        let mut processor = match (converter.as_ref(), needs_processor) {
            (Some(converter), true) => Some(
                ArchiveProcessor::new(
                    settings.jobs.max(1),
                    Arc::clone(converter),
                    process_options.clone(),
                )
                .map_err(|error| {
                    let message = format!("failed to start archive processor: {error}");
                    recorder.line(&message);
                    message
                })?,
            ),
            _ => None,
        };

        let mut timeout_hit: Option<String> = None;
        'documents: for (series_number, document_number) in series_documents {
            if timed_out(started, timeout) {
                timeout_hit = Some(timeout_message(timeout));
                break;
            }
            let query = settings.archive_document_dir(&series, &series_number, &document_number);
            recorder.line(&query);
            let names = match transport.list_dir(&query) {
                Ok(entries) => entries
                    .into_iter()
                    .map(|entry| entry.name)
                    .collect::<Vec<_>>(),
                Err(error) => {
                    recorder.line(format!("Failed to list {query}: {error}"));
                    failures += 1;
                    details.push(format!(
                        "{series}.{document_number}: listing failed: {error}"
                    ));
                    continue;
                }
            };
            if timed_out(started, timeout) {
                timeout_hit = Some(timeout_message(timeout));
                break;
            }

            let pdf_paths: BTreeMap<String, String> = if let Some(source) = &pdf_source {
                match source.for_document(transport, &series, &series_number, &document_number) {
                    Ok(map) => map,
                    Err(error) => {
                        recorder.line(format!(
                            "Failed to list PDF source for {series}.{document_number}: \
                             {error}; falling back to archives"
                        ));
                        BTreeMap::new()
                    }
                }
            } else {
                BTreeMap::new()
            };
            let pdf_names: Vec<String> = pdf_paths.keys().cloned().collect();
            let selected = select_downloads(
                &names,
                &pdf_names,
                &settings.major_versions,
                options.latest_only,
                options.prefer_pdf,
            );
            if selected.is_empty() {
                recorder.line(format!("No matching versions found in {query}"));
                continue;
            }

            for filename in selected {
                if timed_out(started, timeout) {
                    timeout_hit = Some(timeout_message(timeout));
                    break 'documents;
                }
                let base_name = strip_final_four(&filename);
                if !options.force
                    && output_exists(
                        &base_name,
                        &settings.archive_dir,
                        options.extract,
                        options.pdf,
                    )
                {
                    recorder.line(format!(
                        "Requested artifact for {filename} exists in {}. Skipping...",
                        settings.archive_dir.display()
                    ));
                    continue;
                }
                let destination = settings.archive_dir.join(&filename);
                let remote_path = pdf_paths
                    .get(&filename)
                    .cloned()
                    .unwrap_or_else(|| format!("{query}/{filename}"));
                if destination.exists() && !options.force {
                    recorder.line(format!("Using existing {filename}"));
                } else {
                    let download_options = DownloadOptions {
                        force: options.force,
                        skip_unchanged: true,
                        expected_sha256: None,
                        max_bytes: None,
                    };
                    match transport.download(&remote_path, &destination, &download_options) {
                        Ok(outcome) => {
                            if !destination.exists() {
                                recorder.line(format!(
                                    "Failed to download {filename}: destination missing after \
                                     transport status {:?}",
                                    outcome.status
                                ));
                                failures += 1;
                                details.push(format!(
                                    "{filename}: download failed: destination missing"
                                ));
                                continue;
                            }
                            recorder.line(format!("{} downloaded", destination.display()));
                        }
                        Err(error) => {
                            recorder.line(format!("Failed to download {filename}: {error}"));
                            failures += 1;
                            details.push(format!("{filename}: download failed: {error}"));
                            continue;
                        }
                    }
                }
                if timed_out(started, timeout) {
                    timeout_hit = Some(timeout_message(timeout));
                    break 'documents;
                }
                if filename.to_lowercase().ends_with(".pdf") {
                    continue;
                }
                if !needs_processor {
                    continue;
                }
                if options.pdf && settings.converter.is_none() {
                    failures += 1;
                    let stem = archive_stem(&filename);
                    recorder.line(format!("Failed to process {filename}: soffice not found"));
                    details.push(format!("{stem}: soffice not found"));
                    continue;
                }
                let Some(active_processor) = processor.as_ref() else {
                    failures += 1;
                    let stem = archive_stem(&filename);
                    details.push(format!("{stem}: archive processor unavailable"));
                    continue;
                };
                if let Err(error) = active_processor.submit(&destination, &settings.archive_dir) {
                    failures += 1;
                    let stem = archive_stem(&filename);
                    recorder.line(format!("Failed to process {filename}: {error}"));
                    details.push(format!("{stem}: {error}"));
                }
            }
        }

        if let Some(processor) = close_processor(&mut processor) {
            if timeout_hit.is_none() {
                failures += processor.failed;
                details.extend(processor.failures);
            }
        }
        if let Some(message) = timeout_hit {
            recorder.line(&message);
            return Err(message);
        }
        if timed_out(started, timeout) {
            return timeout_failure(recorder, timeout);
        }
    }

    if failures > 0 {
        recorder.line(format!("Finished with {failures} error(s)."));
        let unique = dedupe_preserve_order(details);
        for detail in &unique {
            recorder.line(format!("  - {detail}"));
        }
        let first = unique
            .first()
            .map(String::as_str)
            .unwrap_or("unknown error");
        return Err(format!("finished with {failures} error(s): {first}"));
    }
    Ok(())
}

fn dedupe_preserve_order(details: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for detail in details {
        if seen.insert(detail.clone()) {
            unique.push(detail);
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_details_dedupe_preserving_first_order() {
        let details = vec![
            "b: failed".to_owned(),
            "a: failed".to_owned(),
            "b: failed".to_owned(),
            "c: failed".to_owned(),
            "a: failed".to_owned(),
        ];
        assert_eq!(
            dedupe_preserve_order(details),
            vec!["b: failed", "a: failed", "c: failed"]
        );
    }
}
