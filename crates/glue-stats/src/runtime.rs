//! Stats role runtime/service facade (P4-17a).
//!
//! [`StatsRuntime`] owns the resolved Stats paths, the Stats control store
//! (`<state_dir>/operations.db`) and the immutable run store under
//! `<artifacts_dir>`. It never touches another role's state.
//!
//! Typed operations are synchronous and caller-driven: each operation
//! acquires cross-process [`ResourceLock`]s for its resource(s), persists an
//! operation row through `glue_core::ops` (`queued -> running -> terminal`),
//! appends one `stats` event (success kind = operation kind; failure kind =
//! `<kind>.failed` with a bounded error message) and returns the typed
//! outcome together with the operation id. Locks are released on every exit
//! path. No background worker threads are spawned; [`StatsRuntime::shutdown`]
//! is an idempotent no-op kept for lifecycle symmetry.
//!
//! Startup reconciliation marks orphaned active operations from dead owners as
//! `interrupted` and appends `operation.interrupted` events, matching the
//! P4-16a task runner behavior.

use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use glue_core::config::{Config, Role};
use glue_core::events::{Event, NewEvent, Severity};
use glue_core::lock::ResourceLock;
use glue_core::ops::{Operation, OperationStatus};
use serde::Serialize;
use serde_json::{json, Value};

use crate::control::{StatsControlStore, STATS_SOURCE};
use crate::operations::{StatsOperationOutcome, StatsOpsError, MAX_OPERATION_ERROR_CHARS};
use crate::runs::RunStore;
use crate::settings::{EnvMap, StatsPaths, StatsSettings};
use crate::status::{collect_status, StatsStatus};

/// Cross-process resource name for portal fetch operations.
pub const STATS_FETCH_RESOURCE: &str = "fetch";
/// Cross-process resource name for canonical database mutations.
pub const STATS_DB_RESOURCE: &str = "db";
/// Cross-process resource name for immutable run/artifact mutations.
pub const STATS_RUNS_RESOURCE: &str = "runs";
/// Cross-process resource name for resolution workflow operations.
pub const STATS_RESOLVE_RESOURCE: &str = "resolve";

/// Stats role runtime: resolved settings, control store and run store.
///
/// `StatsRuntime` is `Send + Sync + Clone`; cloned handles share the same
/// configured directories and coordinate through the cross-process locks and
/// SQLite control database. Dropping the runtime performs no cleanup because
/// no worker threads or processes are owned.
#[derive(Debug, Clone)]
pub struct StatsRuntime {
    settings: StatsSettings,
    control: StatsControlStore,
    runs: RunStore,
}

impl StatsRuntime {
    /// Assembles the runtime from the `stats` role configuration and process
    /// environment (`GPPSTATS_*` legacy fallbacks through [`EnvMap`]).
    ///
    /// Rejects configurations for other roles so a process cannot open another
    /// role's state directory by mistake.
    pub fn from_config(config: &Config) -> Result<Self, StatsOpsError> {
        if config.role != Role::Stats {
            return Err(StatsOpsError::Config(format!(
                "Stats runtime requires role `stats`, got `{}`",
                config.role
            )));
        }
        let env = EnvMap::from_process_env();
        let settings = StatsSettings::from_config_and_env(config, &env);
        Self::from_settings(settings)
    }

    /// Assembles the runtime from resolved settings.
    ///
    /// Creates the role state/lock/snapshot/resolution directories, opens or
    /// creates `<state_dir>/operations.db` through [`StatsControlStore`], and
    /// opens the run store over `<artifacts_dir>`. Orphaned active operations
    /// from dead owners are reconciled before returning.
    pub fn from_settings(settings: StatsSettings) -> Result<Self, StatsOpsError> {
        let paths = &settings.paths;
        create_dir(&paths.state_dir)?;
        create_dir(&paths.lock_dir)?;
        create_dir(&paths.snapshots_dir)?;
        create_dir(&paths.resolution_dir)?;
        let control = StatsControlStore::open(&paths.control_db_path)?;
        let runs = RunStore::open(&paths.artifacts_dir, &paths.control_db_path)?;
        let runtime = Self {
            settings,
            control,
            runs,
        };
        runtime.reconcile_startup()?;
        Ok(runtime)
    }

    /// Assembles the runtime from explicit [`StatsSettings`] via paths.
    pub fn from_paths(paths: StatsPaths) -> Result<Self, StatsOpsError> {
        Self::from_settings(StatsSettings { paths })
    }

    /// Resolved Stats settings.
    pub fn settings(&self) -> &StatsSettings {
        &self.settings
    }

    /// Resolved Stats paths.
    pub fn paths(&self) -> &StatsPaths {
        &self.settings.paths
    }

    /// Role state directory.
    pub fn state_dir(&self) -> &Path {
        &self.settings.paths.state_dir
    }

    /// Stats control store (`operations.db`).
    pub fn control_store(&self) -> &StatsControlStore {
        &self.control
    }

    /// Immutable run/artifact store.
    pub fn run_store(&self) -> &RunStore {
        &self.runs
    }

    /// Fetches one persisted operation row.
    pub fn operation(&self, id: i64) -> Result<Option<Operation>, StatsOpsError> {
        Ok(self.control.operation_store()?.get(id)?)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, StatsOpsError> {
        Ok(self.control.list_operations(limit)?)
    }

    /// Lists events linked to one operation, oldest first.
    pub fn events_for_operation(
        &self,
        operation_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, StatsOpsError> {
        Ok(self
            .control
            .event_log()?
            .for_operation(operation_id, limit)?)
    }

    /// Lists events with `id > after_id`, oldest first.
    pub fn list_events_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, StatsOpsError> {
        Ok(self.control.list_events_after(after_id, limit)?)
    }

    /// Reconciles orphaned active operations from dead owners.
    ///
    /// Called automatically by [`StatsRuntime::from_settings`]; exposed for
    /// explicit re-runs and tests. Emits one `operation.interrupted` event per
    /// newly interrupted operation with source `"stats"`.
    pub fn reconcile_startup(&self) -> Result<Vec<Operation>, StatsOpsError> {
        let store = self.control.operation_store()?;
        let interrupted = store.reconcile_orphans()?;
        if interrupted.is_empty() {
            return Ok(interrupted);
        }
        let events = self.control.event_log()?;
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
                STATS_SOURCE,
                Severity::Warning,
                payload,
            )
            .with_operation_id(operation.id);
            if let Some(resource) = &operation.resource {
                event = event.with_key(resource.clone());
            }
            events.append(&event)?;
        }
        Ok(interrupted)
    }

    /// Collects the read-only status manifest, optionally with an injected
    /// clock for deterministic `updated_at` derivation.
    pub fn status(&self, now: Option<DateTime<Utc>>) -> StatsStatus {
        collect_status(&self.settings, now)
    }

    /// Stops the runtime. Operations are synchronous and no worker threads are
    /// owned, so this is an idempotent no-op kept for lifecycle symmetry.
    pub fn shutdown(&self) {}

    /// Acquires the requested cross-process resource locks in caller-provided
    /// order and returns the held guards. Returns [`StatsOpsError::Locked`]
    /// without creating an operation when any resource is held elsewhere.
    fn acquire_locks(
        &self,
        resources: &[&'static str],
    ) -> Result<Vec<ResourceLock>, StatsOpsError> {
        let mut locks = Vec::with_capacity(resources.len());
        for resource in resources {
            match ResourceLock::try_acquire(&self.settings.paths.lock_dir, resource)? {
                Some(lock) => locks.push(lock),
                None => {
                    let existing_operation = self
                        .control
                        .operation_store()
                        .ok()
                        .and_then(|store| store.active_for_resource(resource).ok().flatten())
                        .map(|operation| operation.id);
                    return Err(StatsOpsError::Locked {
                        resource: (*resource).to_owned(),
                        existing_operation,
                    });
                }
            }
        }
        Ok(locks)
    }

    /// Runs one typed operation with locking, persistence and event emission.
    ///
    /// `lock_resources` must list resources in a consistent global order
    /// (`db` before `fetch`/`resolve`, `runs` alone) to avoid deadlocks;
    /// `resource` is the primary resource recorded on the operation row and
    /// event key.
    pub(crate) fn run_operation<T, F>(
        &self,
        kind: &'static str,
        resource: &'static str,
        lock_resources: &[&'static str],
        params: &Value,
        requested_by: Option<&str>,
        work: F,
    ) -> Result<StatsOperationOutcome<T>, StatsOpsError>
    where
        T: Serialize,
        F: FnOnce() -> Result<(T, Value), StatsOpsError>,
    {
        let _locks = self.acquire_locks(lock_resources)?;
        let params_json = serde_json::to_string(params)?;
        let operations = self.control.operation_store()?;
        let operation =
            operations.create(kind, Some(resource), Some(&params_json), requested_by)?;
        operations.start(operation.id, i64::from(std::process::id()))?;

        let work_result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
            Ok(result) => result,
            Err(payload) => Err(StatsOpsError::Panicked(panic_message(payload.as_ref()))),
        };

        match work_result {
            Ok((outcome, summary)) => {
                let result_json = serde_json::to_string(&summary)?;
                let event_payload = match summary {
                    Value::Object(mut map) => {
                        map.insert("operation_id".to_owned(), Value::from(operation.id));
                        Value::Object(map)
                    }
                    other => json!({
                        "operation_id": operation.id,
                        "summary": other,
                    }),
                };
                operations.finish(
                    operation.id,
                    OperationStatus::Succeeded,
                    Some(&result_json),
                    None,
                )?;
                let event = NewEvent::new(kind, STATS_SOURCE, Severity::Info, event_payload)
                    .with_operation_id(operation.id)
                    .with_key(resource);
                self.control.append_event(&event)?;
                Ok(StatsOperationOutcome {
                    operation_id: operation.id,
                    outcome,
                })
            }
            Err(error) => {
                let message = bounded_message(&error.to_string());
                let finish =
                    operations.finish(operation.id, OperationStatus::Failed, None, Some(&message));
                let event = NewEvent::new(
                    format!("{kind}.failed"),
                    STATS_SOURCE,
                    Severity::Error,
                    json!({
                        "operation_id": operation.id,
                        "kind": kind,
                        "resource": resource,
                        "status": "failed",
                        "error": message,
                    }),
                )
                .with_operation_id(operation.id)
                .with_key(resource);
                let appended = self.control.append_event(&event);
                if let Err(finish_error) = finish {
                    return Err(StatsOpsError::Ops(finish_error));
                }
                if let Err(event_error) = appended {
                    return Err(StatsOpsError::Control(event_error));
                }
                Err(error)
            }
        }
    }
}

fn create_dir(path: &Path) -> Result<(), StatsOpsError> {
    fs::create_dir_all(path).map_err(|source| StatsOpsError::CreateDir {
        path: path.to_path_buf(),
        source,
    })
}

/// Bounds an error message to [`MAX_OPERATION_ERROR_CHARS`] Unicode scalars.
pub fn bounded_message(message: &str) -> String {
    message.chars().take(MAX_OPERATION_ERROR_CHARS).collect()
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}
