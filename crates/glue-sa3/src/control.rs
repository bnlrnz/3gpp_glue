//! SA3 control database, operations/events and startup reconciliation.
//!
//! The SA3 control database is the role's `operations.db` under the resolved
//! state directory. Its core schema comes from [`glue_core::CORE_MIGRATIONS`]
//! (version 1: `operations`, `events` and `schema_migrations`). SA3 currently
//! needs no additional persisted tables, so [`SA3_MIGRATIONS`] is empty and
//! [`sa3_migrations`] returns an empty slice; opening a store still applies all
//! core migrations in ascending, idempotent order. Later SA3 features can add
//! a version 2 migration here without disturbing existing rows.
//!
//! All helper methods open short-lived SQLite connections. No background
//! threads are started by this module.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use glue_core::db::{self, DbError, Migration, MigrationError};
use glue_core::events::{Event, EventLog, EventsError, NewEvent, Severity};
use glue_core::ops::{Operation, OperationStore, OpsError};
use serde_json::json;
use thiserror::Error;

/// Event source label used by SA3 control-database rows.
pub const SA3_SOURCE: &str = "sa3";

/// SA3 role migrations, starting at version 2 (version 1 is core).
///
/// Empty for now: operations and events are fully owned by the core schema.
pub const SA3_MIGRATIONS: &[Migration] = &[];

/// Returns the embedded SA3 migrations (version 2 and later).
pub fn sa3_migrations() -> &'static [Migration] {
    SA3_MIGRATIONS
}

/// Errors from the SA3 control database and its helpers.
#[derive(Debug, Error)]
pub enum ControlError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SA3 control I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Ops(#[from] OpsError),
}

/// Persisted SA3 control store (`operations.db`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sa3ControlStore {
    path: PathBuf,
}

impl Sa3ControlStore {
    /// Opens or creates the control database and applies core + SA3
    /// migrations in ascending order.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ControlError> {
        let path = path.as_ref().to_path_buf();
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Err(ControlError::Ops(OpsError::InvalidInput(
                "control database requires a file-backed path".to_owned(),
            )));
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|source| ControlError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut conn = db::open(&path)?;
        let mut all: Vec<Migration> =
            Vec::with_capacity(glue_core::CORE_MIGRATIONS.len() + SA3_MIGRATIONS.len());
        all.extend_from_slice(glue_core::CORE_MIGRATIONS);
        all.extend_from_slice(SA3_MIGRATIONS);
        db::run_migrations(&mut conn, &all)?;
        Ok(Self { path })
    }

    /// Control database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Canonical control database path under `state_dir`.
    pub fn path_for_state_dir(state_dir: impl AsRef<Path>) -> PathBuf {
        state_dir.as_ref().join("operations.db")
    }

    /// Opens the operation store over this control database.
    pub fn operation_store(&self) -> Result<OperationStore, ControlError> {
        Ok(OperationStore::open(&self.path)?)
    }

    /// Opens the event log over this control database.
    pub fn event_log(&self) -> Result<EventLog, ControlError> {
        Ok(EventLog::open(&self.path)?)
    }

    /// Appends one event to this control database.
    pub fn append_event(&self, event: &NewEvent) -> Result<Event, ControlError> {
        Ok(self.event_log()?.append(event)?)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, ControlError> {
        Ok(self.operation_store()?.list(limit)?)
    }

    /// Returns up to `limit` events with `id > after_id`, oldest first.
    pub fn list_events_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, ControlError> {
        Ok(self.event_log()?.list_after(after_id, limit)?)
    }

    /// Marks active operations with dead owners as `interrupted` and appends
    /// one `operation.interrupted` event per newly interrupted operation.
    pub fn reconcile_startup(&self) -> Result<Vec<Operation>, ControlError> {
        let store = self.operation_store()?;
        let interrupted = store.reconcile_orphans()?;
        if interrupted.is_empty() {
            return Ok(interrupted);
        }
        let events = self.event_log()?;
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
                SA3_SOURCE,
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
}
