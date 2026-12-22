//! SA3 role runtime/service facade.
//!
//! [`Sa3Runtime`] owns the resolved SA3 settings/paths, the SA3 control store
//! (`<state_dir>/operations.db`), the meeting archive client, the index cache
//! and the in-memory selected-meeting state for one process. It never touches
//! another role's state.
//!
//! ## Selection state
//!
//! The selected meeting and its loaded [`MeetingIndex`] live in an in-memory
//! [`Mutex`] only. Selection is deliberately **not persisted**: each process
//! starts with no selected meeting, and restarting the process clears it.
//! Clients re-select a meeting (which reuses the on-disk cached workbook)
//! after a restart.
//!
//! ## Operations, locks and events
//!
//! Read-only read models (meeting listing/cache reads, cached index loading,
//! filter options/rows, contribution-table rendering, search/fetch and status)
//! create no operation rows and take no locks. They open short-lived read-only
//! SQLite connections when they query the control database.
//!
//! Mutating/network operations are synchronous and caller-driven, following
//! the Stats role pattern: acquire cross-process [`ResourceLock`]s in the
//! documented order, persist a `queued -> running -> terminal` operation row,
//! catch panics, record one SA3 event (success kind = operation kind; failure
//! kind = `<kind>.failed` with a bounded error message) and return the typed
//! outcome with the operation id. Locks are released on every exit path. A
//! busy resource returns [`Sa3OpsError::Locked`] without creating an operation
//! row. No background worker threads are spawned; [`Sa3Runtime::shutdown`] is
//! an idempotent no-op kept for lifecycle symmetry.
//!
//! Lock resources:
//! - [`SA3_WORKBOOKS_RESOURCE`] (`sa3.workbooks`) — meeting cache refresh,
//!   index selection/load, manual upload and cached-index removal.
//! - [`SA3_DOWNLOADS_RESOURCE`] (`sa3.downloads`) — document downloads and
//!   saved contribution tables under the downloads directory.
//!
//! When an operation ever needs both resources, it must acquire
//! `sa3.workbooks` before `sa3.downloads`.
//!
//! Startup reconciliation marks orphaned active operations from dead owners
//! as `interrupted` and appends `operation.interrupted` events with source
//! `"sa3"`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use glue_3gpp::transport::RemoteTransport;
use glue_core::config::{Config, Role};
use glue_core::events::{Event, NewEvent, Severity};
use glue_core::lock::ResourceLock;
use glue_core::ops::{Operation, OperationStatus};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Sa3Settings;
use crate::control::{Sa3ControlStore, SA3_SOURCE};
use crate::index::MeetingIndex;
use crate::index_cache::{IndexCache, IndexLoadOutcome, IndexManifest};
use crate::meetings::{
    transport_from_settings, MeetingArchive, RemoteTransportSource, SelectedMeeting,
};
use crate::operations::{Sa3OperationOutcome, Sa3OpsError};
use crate::paths::Sa3Paths;
use crate::status::{
    collect_status, collect_typed_status, Sa3SelectedMeeting, Sa3StatusManifest, Sa3TypedStatus,
};

/// Cross-process resource name for meeting workbook/index cache mutations.
pub const SA3_WORKBOOKS_RESOURCE: &str = "sa3.workbooks";
/// Cross-process resource name for downloads/table exports.
pub const SA3_DOWNLOADS_RESOURCE: &str = "sa3.downloads";

/// In-memory selected meeting state: selection plus the loaded index, manifest
/// and outcome metadata. Not persisted across process restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedMeetingState {
    pub selection: SelectedMeeting,
    pub index: MeetingIndex,
    pub manifest: IndexManifest,
    pub workbook_path: PathBuf,
    pub cached: bool,
    pub downloaded: bool,
    pub fallback: bool,
    pub manual_upload: bool,
    pub remote_filename: Option<String>,
    pub remote_mtime: Option<DateTime<Utc>>,
    pub warnings: Vec<String>,
    pub last_error: Option<String>,
}

impl SelectedMeetingState {
    fn from_outcome(selection: SelectedMeeting, outcome: &IndexLoadOutcome) -> Self {
        Self {
            selection,
            index: outcome.index.clone(),
            manifest: outcome.manifest.clone(),
            workbook_path: outcome.workbook_path.clone(),
            cached: outcome.cached,
            downloaded: outcome.downloaded,
            fallback: outcome.fallback,
            manual_upload: outcome.manual_upload,
            remote_filename: outcome.remote_filename.clone(),
            remote_mtime: outcome.remote_mtime,
            warnings: outcome.warnings.clone(),
            last_error: outcome.last_error.clone(),
        }
    }

    fn apply_outcome(&mut self, outcome: &IndexLoadOutcome) {
        self.index = outcome.index.clone();
        self.manifest = outcome.manifest.clone();
        self.workbook_path = outcome.workbook_path.clone();
        self.cached = outcome.cached;
        self.downloaded = outcome.downloaded;
        self.fallback = outcome.fallback;
        self.manual_upload = outcome.manual_upload;
        self.remote_filename = outcome.remote_filename.clone();
        self.remote_mtime = outcome.remote_mtime;
        self.warnings = outcome.warnings.clone();
        self.last_error = outcome.last_error.clone();
    }
}

/// SA3 role runtime facade.
///
/// Cloned runtimes share the same configured paths and in-memory selected
/// meeting state; cross-process coordination uses the control database and
/// advisory locks. Dropping a runtime performs no cleanup because no worker
/// threads or child processes are owned.
#[derive(Clone)]
pub struct Sa3Runtime {
    settings: Sa3Settings,
    control: Sa3ControlStore,
    transport: Arc<dyn RemoteTransport>,
    archive: Arc<MeetingArchive>,
    index_cache: Arc<IndexCache>,
    selected: Arc<Mutex<Option<SelectedMeetingState>>>,
}

impl std::fmt::Debug for Sa3Runtime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sa3Runtime")
            .field("settings", &self.settings)
            .field("control", &self.control)
            .field("selected", &self.selected_state().is_some())
            .finish_non_exhaustive()
    }
}

impl Sa3Runtime {
    /// Assembles the runtime from the shared SA3 role configuration using the
    /// native FTP transport derived from settings. Construction validates
    /// configuration and directories only; no FTP connection is opened.
    ///
    /// Rejects configurations for other roles so a process cannot open another
    /// role's state directory by mistake.
    pub fn from_config(config: &Config) -> Result<Self, Sa3OpsError> {
        if config.role != Role::Sa3 {
            return Err(Sa3OpsError::Config(format!(
                "SA3 runtime requires role `sa3`, got `{}`",
                config.role
            )));
        }
        let settings = Sa3Settings::from_config(config);
        Self::from_settings(settings)
    }

    /// Assembles the runtime from the role configuration with an injected
    /// transport (used by offline tests and alternate transport adapters).
    pub fn from_config_with_transport(
        config: &Config,
        transport: Arc<dyn RemoteTransport>,
    ) -> Result<Self, Sa3OpsError> {
        if config.role != Role::Sa3 {
            return Err(Sa3OpsError::Config(format!(
                "SA3 runtime requires role `sa3`, got `{}`",
                config.role
            )));
        }
        let settings = Sa3Settings::from_config(config);
        Self::from_settings_with_transport(settings, transport)
    }

    /// Assembles the runtime from resolved settings with the native FTP
    /// transport. No connection is opened during construction.
    pub fn from_settings(settings: Sa3Settings) -> Result<Self, Sa3OpsError> {
        let native = transport_from_settings(&settings)?;
        let transport: Arc<dyn RemoteTransport> = Arc::new(native);
        Self::from_settings_with_transport(settings, transport)
    }

    /// Assembles the runtime from resolved settings and an injected transport.
    ///
    /// Creates the state/workbooks/downloads/lock directories, opens or
    /// creates `<state_dir>/operations.db` (applying migrations idempotently),
    /// builds the archive and index cache without connecting and reconciles
    /// orphaned active operations.
    pub fn from_settings_with_transport(
        settings: Sa3Settings,
        transport: Arc<dyn RemoteTransport>,
    ) -> Result<Self, Sa3OpsError> {
        settings.paths.validate()?;
        let paths = &settings.paths;
        create_dir(&paths.state_dir)?;
        create_dir(&paths.lock_dir)?;
        create_dir(&paths.workbooks_dir)?;
        create_dir(&paths.downloads_dir)?;

        let control = Sa3ControlStore::open(&paths.control_db_path)?;
        let archive = Arc::new(MeetingArchive::new(
            settings.clone(),
            Arc::new(RemoteTransportSource::new(Arc::clone(&transport))),
        ));
        let index_cache = Arc::new(IndexCache::new(settings.clone(), Arc::clone(&transport)));
        let runtime = Self {
            settings,
            control,
            transport,
            archive,
            index_cache,
            selected: Arc::new(Mutex::new(None)),
        };
        runtime.reconcile_startup()?;
        Ok(runtime)
    }

    /// Resolved SA3 settings.
    pub fn settings(&self) -> &Sa3Settings {
        &self.settings
    }

    /// Resolved SA3 paths.
    pub fn paths(&self) -> &Sa3Paths {
        &self.settings.paths
    }

    /// Role state directory.
    pub fn state_dir(&self) -> &Path {
        &self.settings.paths.state_dir
    }

    /// Meeting-index workbook cache directory.
    pub fn workbooks_dir(&self) -> &Path {
        &self.settings.paths.workbooks_dir
    }

    /// Selected document downloads/table export directory.
    pub fn downloads_dir(&self) -> &Path {
        &self.settings.paths.downloads_dir
    }

    /// SA3 control store (`operations.db`).
    pub fn control_store(&self) -> &Sa3ControlStore {
        &self.control
    }

    /// Meeting archive listing/selection client.
    pub fn archive(&self) -> &MeetingArchive {
        &self.archive
    }

    /// Meeting index cache client.
    pub fn index_cache(&self) -> &IndexCache {
        &self.index_cache
    }

    /// Injected remote transport used for listing, index downloads and
    /// document downloads.
    pub fn transport(&self) -> &Arc<dyn RemoteTransport> {
        &self.transport
    }

    /// Fetches one persisted operation row.
    pub fn operation(&self, id: i64) -> Result<Option<Operation>, Sa3OpsError> {
        Ok(self.control.operation_store()?.get(id)?)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, Sa3OpsError> {
        Ok(self.control.list_operations(limit)?)
    }

    /// Lists events linked to one operation, oldest first.
    pub fn events_for_operation(
        &self,
        operation_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, Sa3OpsError> {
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
    ) -> Result<Vec<Event>, Sa3OpsError> {
        Ok(self.control.list_events_after(after_id, limit)?)
    }

    /// Returns a clone of the current in-memory selected meeting state.
    pub fn selected_state(&self) -> Option<SelectedMeetingState> {
        self.lock_selected().clone()
    }

    /// Returns the selected meeting selection metadata (meeting folder plus
    /// canonical index filename), if one is currently selected.
    pub fn selected_meeting(&self) -> Option<SelectedMeeting> {
        self.lock_selected()
            .as_ref()
            .map(|state| state.selection.clone())
    }

    /// Returns the loaded index of the selected meeting, if any.
    pub fn selected_index(&self) -> Option<MeetingIndex> {
        self.lock_selected()
            .as_ref()
            .map(|state| state.index.clone())
    }

    /// Clears the in-memory selected meeting/index. Returns true when a
    /// selection existed.
    pub fn clear_selected(&self) -> bool {
        self.lock_selected().take().is_some()
    }

    /// Reconciles orphaned active operations from dead owners.
    ///
    /// Called automatically by [`Sa3Runtime::from_settings_with_transport`];
    /// exposed for explicit re-runs and tests. Emits one `operation.interrupted`
    /// event per newly interrupted operation with source `"sa3"`.
    pub fn reconcile_startup(&self) -> Result<Vec<Operation>, Sa3OpsError> {
        Ok(self.control.reconcile_startup()?)
    }

    /// Legacy-compatible SA3 status manifest, filesystem-only and read-only.
    ///
    /// The optional `now` parameter is accepted for signature symmetry with
    /// the typed manifest; the legacy manifest derives `updated_at` only from
    /// cached-index mtimes.
    pub fn status(&self, _now: Option<DateTime<Utc>>) -> Sa3StatusManifest {
        collect_status(&self.settings.paths)
    }

    /// Typed SA3 role status manifest. Read-only, filesystem/control-DB only
    /// and degraded-safe: missing/unreadable state is reported in `health`
    /// instead of returning an error. Never contacts the network or mutates
    /// state.
    pub fn typed_status(&self, now: Option<DateTime<Utc>>) -> Sa3TypedStatus {
        let selected = self.selected_state().map(|state| {
            let SelectedMeetingState {
                selection,
                index,
                manifest,
                cached,
                downloaded,
                fallback,
                manual_upload,
                warnings,
                last_error,
                ..
            } = state;
            Sa3SelectedMeeting {
                meeting: selection.meeting,
                index_filename: selection.index_filename,
                rows: index.rows.len(),
                columns: index.headers.len(),
                source: manifest.source,
                cached,
                downloaded,
                fallback,
                manual_upload,
                warnings,
                last_error,
            }
        });
        collect_typed_status(&self.settings.paths, selected, now)
    }

    /// Stops the runtime. Operations are synchronous and no worker threads are
    /// owned, so this is an idempotent no-op kept for lifecycle symmetry.
    pub fn shutdown(&self) {}

    pub(crate) fn store_selected(&self, selection: SelectedMeeting, outcome: &IndexLoadOutcome) {
        *self.lock_selected() = Some(SelectedMeetingState::from_outcome(selection, outcome));
    }

    pub(crate) fn refresh_selected_if_meeting(
        &self,
        meeting: &str,
        outcome: &IndexLoadOutcome,
    ) -> bool {
        let mut guard = self.lock_selected();
        if let Some(state) = guard.as_mut() {
            if state.selection.meeting.name == meeting {
                state.apply_outcome(outcome);
                return true;
            }
        }
        false
    }

    pub(crate) fn clear_selected_if_meeting(&self, meeting: &str) -> bool {
        let mut guard = self.lock_selected();
        if guard
            .as_ref()
            .is_some_and(|state| state.selection.meeting.name == meeting)
        {
            *guard = None;
            true
        } else {
            false
        }
    }

    fn lock_selected(&self) -> MutexGuard<'_, Option<SelectedMeetingState>> {
        self.selected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Acquires the requested cross-process resource locks in caller-provided
    /// order and returns the held guards. Returns [`Sa3OpsError::Locked`]
    /// without creating an operation when any resource is held elsewhere.
    fn acquire_locks(&self, resources: &[&'static str]) -> Result<Vec<ResourceLock>, Sa3OpsError> {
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
                    return Err(Sa3OpsError::Locked {
                        resource: (*resource).to_owned(),
                        existing_operation,
                    });
                }
            }
        }
        Ok(locks)
    }

    /// Runs one typed synchronous operation with locking, persistence and
    /// event emission.
    ///
    /// `lock_resources` must list resources in the documented global order
    /// (`sa3.workbooks` before `sa3.downloads`) to avoid deadlocks; `resource`
    /// is the primary resource recorded on the operation row and event key.
    pub(crate) fn run_operation<T, F>(
        &self,
        kind: &'static str,
        resource: &'static str,
        lock_resources: &[&'static str],
        params: &Value,
        work: F,
    ) -> Result<Sa3OperationOutcome<T>, Sa3OpsError>
    where
        T: Serialize,
        F: FnOnce() -> Result<(T, Value), Sa3OpsError>,
    {
        let _locks = self.acquire_locks(lock_resources)?;
        let params_json = serde_json::to_string(params)?;
        let operations = self.control.operation_store()?;
        let operation = operations.create(kind, Some(resource), Some(&params_json), None)?;
        operations.start(operation.id, i64::from(std::process::id()))?;

        let work_result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
            Ok(result) => result,
            Err(payload) => Err(Sa3OpsError::Panicked(panic_message(payload.as_ref()))),
        };

        match work_result {
            Ok((outcome, summary)) => {
                let result_json = serde_json::to_string(&summary)?;
                let event_payload = match summary {
                    Value::Object(mut map) => {
                        map.insert("operation_id".to_owned(), Value::from(operation.id));
                        map.insert("kind".to_owned(), Value::from(kind));
                        map.insert("resource".to_owned(), Value::from(resource));
                        map.insert("status".to_owned(), Value::from("succeeded"));
                        Value::Object(map)
                    }
                    other => json!({
                        "operation_id": operation.id,
                        "kind": kind,
                        "resource": resource,
                        "status": "succeeded",
                        "summary": other,
                    }),
                };
                operations.finish(
                    operation.id,
                    OperationStatus::Succeeded,
                    Some(&result_json),
                    None,
                )?;
                let event = NewEvent::new(kind, SA3_SOURCE, Severity::Info, event_payload)
                    .with_operation_id(operation.id)
                    .with_key(resource);
                self.control.append_event(&event)?;
                Ok(Sa3OperationOutcome {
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
                    SA3_SOURCE,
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
                    return Err(Sa3OpsError::Ops(finish_error));
                }
                if let Err(event_error) = appended {
                    return Err(Sa3OpsError::Control(event_error));
                }
                Err(error)
            }
        }
    }
}

fn create_dir(path: &Path) -> Result<(), Sa3OpsError> {
    fs::create_dir_all(path).map_err(|source| Sa3OpsError::CreateDir {
        path: path.to_path_buf(),
        source,
    })
}

/// Bounds an error message to [`crate::operations::MAX_OPERATION_ERROR_CHARS`]
/// Unicode scalars.
pub fn bounded_message(message: &str) -> String {
    message
        .chars()
        .take(crate::operations::MAX_OPERATION_ERROR_CHARS)
        .collect()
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
