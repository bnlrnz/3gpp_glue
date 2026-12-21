//! Bounded task runner with per-resource locking and operation events.
//!
//! Each runner owns a fixed pool of worker threads (`max_concurrency`) reading
//! jobs from an in-memory queue. A submitted task holds its
//! [`ResourceLock`] from submission until the task finishes, so a second
//! submission for the same resource (from this or another process) is rejected
//! as busy rather than queued. Resource-less tasks skip the resource lock and
//! only consume a worker slot.
//!
//! Every operation transition is committed together with its event row in one
//! SQLite transaction. Panics in task closures are caught and recorded as
//! failures. Dropping or shutting down the runner waits for submitted jobs and
//! joins the worker threads.

use std::any::Any;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusqlite::TransactionBehavior;
use serde_json::json;
use thiserror::Error;

use crate::db;
use crate::error::GlueError;
use crate::events::{self, Event, EventLog, EventsError, NewEvent, Severity};
use crate::lock::{LockError, ResourceLock};
use crate::ops::{
    finish_operation, insert_operation, start_operation, Operation, OperationStatus,
    OperationStore, OpsError,
};

/// Default control database file name created under a state directory.
pub const DEFAULT_DB_FILENAME: &str = "operations.db";

/// Default lock directory name created under a state directory.
pub const DEFAULT_LOCK_DIRNAME: &str = "locks";

/// Errors from configuring or running the task runner.
#[derive(Debug, Error)]
pub enum TaskError {
    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Lock(#[from] LockError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid task runner configuration: {0}")]
    InvalidConfig(String),

    #[error("task runner is shut down")]
    Closed,
}

impl From<rusqlite::Error> for TaskError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Ops(OpsError::Sqlite(err))
    }
}

impl From<TaskError> for GlueError {
    fn from(err: TaskError) -> Self {
        match err {
            TaskError::Ops(e) => GlueError::from(e),
            TaskError::Events(e) => GlueError::from(e),
            TaskError::Lock(e) => GlueError::InvalidInput(e.to_string()),
            TaskError::Io(e) => GlueError::Io(e),
            TaskError::InvalidConfig(e) => GlueError::InvalidInput(e),
            TaskError::Closed => GlueError::InvalidInput(err.to_string()),
        }
    }
}

/// Result of submitting a task.
#[derive(Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// The operation row was created and the task was queued.
    Accepted(Operation),
    /// The resource is currently locked; no operation was created.
    Busy {
        resource: String,
        existing: Option<Operation>,
    },
}

type TaskFn = Box<dyn FnOnce() -> Result<Option<String>, String> + Send + 'static>;

struct Job {
    operation_id: i64,
    kind: String,
    resource: Option<String>,
    task: TaskFn,
    _lock: Option<ResourceLock>,
}

struct QueueState {
    jobs: VecDeque<Job>,
    stop: bool,
}

struct Shared {
    queue: Mutex<QueueState>,
    work_cv: Condvar,
    done: Mutex<HashSet<i64>>,
    done_cv: Condvar,
}

/// Bounded worker pool with persisted operations, events and resource locks.
pub struct TaskRunner {
    db_path: PathBuf,
    lock_dir: PathBuf,
    source: String,
    max_concurrency: usize,
    ops: OperationStore,
    events: EventLog,
    shared: Arc<Shared>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for TaskRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskRunner")
            .field("db_path", &self.db_path)
            .field("lock_dir", &self.lock_dir)
            .field("source", &self.source)
            .field("max_concurrency", &self.max_concurrency)
            .finish_non_exhaustive()
    }
}

impl TaskRunner {
    /// Creates a runner using `<state_dir>/operations.db` and
    /// `<state_dir>/locks`, starting `max_concurrency` worker threads.
    pub fn new(
        state_dir: impl AsRef<Path>,
        source: impl Into<String>,
        max_concurrency: usize,
    ) -> Result<Self, TaskError> {
        let state_dir = state_dir.as_ref();
        Self::with_paths(
            state_dir.join(DEFAULT_DB_FILENAME),
            state_dir.join(DEFAULT_LOCK_DIRNAME),
            source,
            max_concurrency,
        )
    }

    /// Creates a runner with explicit database and lock directory paths.
    pub fn with_paths(
        db_path: impl AsRef<Path>,
        lock_dir: impl AsRef<Path>,
        source: impl Into<String>,
        max_concurrency: usize,
    ) -> Result<Self, TaskError> {
        let source = source.into();
        if source.trim().is_empty() {
            return Err(TaskError::InvalidConfig(
                "event source must not be empty".to_owned(),
            ));
        }
        if max_concurrency == 0 {
            return Err(TaskError::InvalidConfig(
                "max_concurrency must be at least 1".to_owned(),
            ));
        }

        let db_path = db_path.as_ref().to_path_buf();
        let lock_dir = lock_dir.as_ref().to_path_buf();
        fs::create_dir_all(&lock_dir)?;

        let ops = OperationStore::open(&db_path)?;
        let events = EventLog::open(&db_path)?;

        let shared = Arc::new(Shared {
            queue: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                stop: false,
            }),
            work_cv: Condvar::new(),
            done: Mutex::new(HashSet::new()),
            done_cv: Condvar::new(),
        });

        let mut workers = Vec::with_capacity(max_concurrency);
        for index in 0..max_concurrency {
            let worker_db = db_path.clone();
            let worker_source = source.clone();
            let worker_shared = Arc::clone(&shared);
            let spawn = thread::Builder::new()
                .name(format!("glue-task-{index}"))
                .spawn(move || worker_loop(worker_db, worker_source, worker_shared));
            match spawn {
                Ok(handle) => workers.push(handle),
                Err(err) => {
                    stop_and_join(&shared, workers);
                    return Err(TaskError::Io(err));
                }
            }
        }

        Ok(Self {
            db_path,
            lock_dir,
            source,
            max_concurrency,
            ops,
            events,
            shared,
            workers: Mutex::new(workers),
        })
    }

    /// Path to the control database.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Path to the resource lock directory.
    pub fn lock_dir(&self) -> &Path {
        &self.lock_dir
    }

    /// Event source label used by this runner.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Configured worker count.
    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    /// The underlying operation store.
    pub fn ops(&self) -> &OperationStore {
        &self.ops
    }

    /// The underlying event log.
    pub fn events(&self) -> &EventLog {
        &self.events
    }

    /// Fetches the latest persisted row for an operation.
    pub fn operation(&self, id: i64) -> Result<Option<Operation>, TaskError> {
        Ok(self.ops.get(id)?)
    }

    /// Submits a task for asynchronous execution.
    ///
    /// If `resource` is set, a cross-process lock is acquired before the
    /// operation row is created. When the lock is held by another open handle,
    /// returns [`SubmitOutcome::Busy`] without creating an operation row.
    /// Otherwise creates a `queued` operation plus an `operation.queued` event
    /// atomically and enqueues the closure.
    pub fn submit<F>(
        &self,
        kind: &str,
        resource: Option<&str>,
        params_json: Option<&str>,
        requested_by: Option<&str>,
        task: F,
    ) -> Result<SubmitOutcome, TaskError>
    where
        F: FnOnce() -> Result<Option<String>, String> + Send + 'static,
    {
        {
            let queue = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if queue.stop {
                return Err(TaskError::Closed);
            }
        }

        let lock = match resource {
            Some(resource) => match ResourceLock::try_acquire(&self.lock_dir, resource) {
                Ok(Some(lock)) => Some(lock),
                Ok(None) => {
                    let existing = self.ops.active_for_resource(resource)?;
                    return Ok(SubmitOutcome::Busy {
                        resource: resource.to_owned(),
                        existing,
                    });
                }
                Err(err) => return Err(TaskError::Lock(err)),
            },
            None => None,
        };

        // Hold the queue mutex while creating the operation and enqueuing it so
        // a concurrent shutdown cannot observe an accepted operation without a
        // worker job.
        let mut queue = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if queue.stop {
            return Err(TaskError::Closed);
        }

        let mut conn = db::open(&self.db_path).map_err(OpsError::from)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let operation = insert_operation(&tx, kind, resource, params_json, requested_by)?;
        let payload = json!({
            "operation_id": operation.id,
            "kind": operation.kind,
            "resource": operation.resource,
            "status": operation.status.as_str(),
        });
        let mut event = NewEvent::new("operation.queued", &self.source, Severity::Info, payload)
            .with_operation_id(operation.id);
        if let Some(resource) = resource {
            event = event.with_key(resource);
        }
        events::insert_event(&tx, &event)?;
        tx.commit()?;

        queue.jobs.push_back(Job {
            operation_id: operation.id,
            kind: operation.kind.clone(),
            resource: operation.resource.clone(),
            task: Box::new(task),
            _lock: lock,
        });
        drop(queue);
        self.shared.work_cv.notify_one();

        Ok(SubmitOutcome::Accepted(operation))
    }

    /// Waits up to `timeout` for an operation to reach a terminal status.
    ///
    /// Returns `Ok(Some(operation))` once terminal, or `Ok(None)` on timeout or
    /// when the operation does not exist.
    pub fn wait(
        &self,
        operation_id: i64,
        timeout: Duration,
    ) -> Result<Option<Operation>, TaskError> {
        let deadline = Instant::now().checked_add(timeout);
        loop {
            let current = match self.ops.get(operation_id)? {
                Some(operation) => operation,
                None => return Ok(None),
            };
            if current.status.is_terminal() {
                return Ok(Some(current));
            }

            let done = self
                .shared
                .done
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if done.contains(&operation_id) {
                // The worker finished; re-read once so the transition just
                // committed is visible. If the final transaction failed the
                // row stays active instead of spinning.
                drop(done);
                return Ok(self.ops.get(operation_id)?);
            }

            let now = Instant::now();
            let remaining = match deadline {
                Some(deadline) => match deadline.checked_duration_since(now) {
                    Some(remaining) if !remaining.is_zero() => remaining,
                    _ => return Ok(None),
                },
                None => Duration::MAX,
            };
            let (guard, _timeout) = self
                .shared
                .done_cv
                .wait_timeout(done, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            drop(guard);
        }
    }

    /// Reconciles operations orphaned by dead processes at startup.
    ///
    /// Marks active operations with missing or dead owners `interrupted`,
    /// appends an `operation.interrupted` event for each, and returns them.
    pub fn reconcile_startup(&self) -> Result<Vec<Operation>, TaskError> {
        let interrupted = self.ops.reconcile_orphans()?;
        for operation in &interrupted {
            let payload = json!({
                "operation_id": operation.id,
                "kind": operation.kind,
                "resource": operation.resource,
                "status": operation.status.as_str(),
                "error": operation.error,
            });
            let mut event = NewEvent::new(
                "operation.interrupted",
                &self.source,
                Severity::Warning,
                payload,
            )
            .with_operation_id(operation.id);
            if let Some(resource) = &operation.resource {
                event = event.with_key(resource.clone());
            }
            self.events.append(&event)?;
        }
        Ok(interrupted)
    }

    /// Stops accepting submissions, lets queued jobs finish, and joins workers.
    ///
    /// Safe to call more than once. Also called by `Drop`.
    pub fn shutdown(&self) {
        let handles = {
            let mut queue = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            queue.stop = true;
            self.shared.work_cv.notify_all();
            let mut workers = self
                .workers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *workers)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for TaskRunner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn stop_and_join(shared: &Shared, workers: Vec<JoinHandle<()>>) {
    {
        let mut queue = shared
            .queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        queue.stop = true;
        shared.work_cv.notify_all();
    }
    for handle in workers {
        let _ = handle.join();
    }
}

fn worker_loop(db_path: PathBuf, source: String, shared: Arc<Shared>) {
    loop {
        let job = {
            let mut queue = shared
                .queue
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            loop {
                if let Some(job) = queue.jobs.pop_front() {
                    break Some(job);
                }
                if queue.stop {
                    break None;
                }
                queue = shared
                    .work_cv
                    .wait(queue)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        };
        let Some(job) = job else {
            return;
        };
        let operation_id = job.operation_id;
        execute_job(&db_path, &source, job);

        {
            let mut done = shared
                .done
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            done.insert(operation_id);
            shared.done_cv.notify_all();
        }
    }
}

fn execute_job(db_path: &Path, source: &str, job: Job) {
    let Job {
        operation_id,
        kind,
        resource,
        task,
        _lock,
    } = job;

    let pid = i64::from(std::process::id());
    if let Err(err) = start_with_event(
        db_path,
        source,
        operation_id,
        &kind,
        resource.as_deref(),
        pid,
    ) {
        let payload = json!({
            "operation_id": operation_id,
            "kind": kind,
            "resource": resource,
            "error": err.to_string(),
        });
        let mut event = NewEvent::new("operation.start_failed", source, Severity::Error, payload)
            .with_operation_id(operation_id);
        if let Some(resource) = &resource {
            event = event.with_key(resource.clone());
        }
        let _ = append_event_best_effort(db_path, &event);
        return;
    }

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
    let (status, result, error, severity, event_kind) = match outcome {
        Ok(Ok(result)) => (
            OperationStatus::Succeeded,
            result,
            None,
            Severity::Info,
            "operation.succeeded",
        ),
        Ok(Err(error)) => (
            OperationStatus::Failed,
            None,
            Some(error),
            Severity::Error,
            "operation.failed",
        ),
        Err(payload) => (
            OperationStatus::Failed,
            None,
            Some(format!("panic: {}", panic_message(payload.as_ref()))),
            Severity::Error,
            "operation.failed",
        ),
    };

    if let Err(err) = finish_with_event(
        db_path,
        source,
        operation_id,
        &kind,
        resource.as_deref(),
        status,
        result.as_deref(),
        error.as_deref(),
        severity,
        event_kind,
    ) {
        let payload = json!({
            "operation_id": operation_id,
            "kind": kind,
            "resource": resource,
            "error": err.to_string(),
        });
        let mut event = NewEvent::new(
            "operation.finalize_failed",
            source,
            Severity::Error,
            payload,
        )
        .with_operation_id(operation_id);
        if let Some(resource) = &resource {
            event = event.with_key(resource.clone());
        }
        let _ = append_event_best_effort(db_path, &event);
    }
}

fn start_with_event(
    db_path: &Path,
    source: &str,
    operation_id: i64,
    kind: &str,
    resource: Option<&str>,
    pid: i64,
) -> Result<Operation, TaskError> {
    let mut conn = db::open(db_path).map_err(OpsError::from)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let operation = start_operation(&tx, operation_id, pid)?;
    let payload = json!({
        "operation_id": operation.id,
        "kind": kind,
        "resource": resource,
        "status": operation.status.as_str(),
        "owner_pid": pid,
    });
    let mut event = NewEvent::new("operation.started", source, Severity::Info, payload)
        .with_operation_id(operation.id);
    if let Some(resource) = resource {
        event = event.with_key(resource);
    }
    events::insert_event(&tx, &event)?;
    tx.commit()?;
    Ok(operation)
}

#[allow(clippy::too_many_arguments)]
fn finish_with_event(
    db_path: &Path,
    source: &str,
    operation_id: i64,
    kind: &str,
    resource: Option<&str>,
    status: OperationStatus,
    result: Option<&str>,
    error: Option<&str>,
    severity: Severity,
    event_kind: &str,
) -> Result<Operation, TaskError> {
    let mut conn = db::open(db_path).map_err(OpsError::from)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let operation = finish_operation(&tx, operation_id, status, result, error)?;
    let payload = json!({
        "operation_id": operation.id,
        "kind": kind,
        "resource": resource,
        "status": operation.status.as_str(),
        "result": result,
        "error": error,
    });
    let mut event =
        NewEvent::new(event_kind, source, severity, payload).with_operation_id(operation.id);
    if let Some(resource) = resource {
        event = event.with_key(resource);
    }
    events::insert_event(&tx, &event)?;
    tx.commit()?;
    Ok(operation)
}

fn append_event_best_effort(db_path: &Path, event: &NewEvent) -> Result<Event, TaskError> {
    let mut conn = db::open(db_path).map_err(OpsError::from)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let stored = events::insert_event(&tx, event)?;
    tx.commit()?;
    Ok(stored)
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}
