#![forbid(unsafe_code)]
//! Shared primitives for the Glue workspaces: configuration, paths, errors,
//! SQLite/migration helpers, atomic file operations, operations/tasks with
//! cross-process locks, per-role event logs, deterministic sidecars and a
//! bounded fixed-argv child-process runner.
//!
//! Domain-specific logic lives in the role crates; this crate contains no SA3,
//! SCAS, Stats or Mirko document rules.

pub mod config;
pub mod db;
pub mod error;
pub mod events;
pub mod fs;
pub mod lock;
pub mod migrate;
pub mod ops;
pub mod paths;
pub mod process;
pub mod sidecar;
pub mod task;

pub use config::{AppConfig, Config};
pub use db::{
    open, open_in_memory, open_read_only, open_read_only_with, open_with, run_migrations,
    ConnectionOptions, DbError, Migration, MigrationError, DEFAULT_BUSY_TIMEOUT,
};
pub use error::GlueError;
pub use events::{Event, EventLog, EventsError, NewEvent, Severity, MAX_PAYLOAD_BYTES};
pub use fs::{
    atomic_write, atomic_write_create_parents, atomic_write_private, read_to_string_limited,
    FsError,
};
pub use lock::{lock_file_name, lock_path, LockError, ResourceLock};
pub use ops::{
    core_migrations, process_is_alive, Operation, OperationStatus, OperationStore, OpsError,
    CORE_MIGRATIONS, INTERRUPTED_ERROR,
};
pub use process::{
    describe_exit, run_process, signal_name, ProcessError, ProcessOutcome, ProcessSpec,
    ProcessStatus,
};
pub use sidecar::{Sidecar, SidecarError, SEPARATOR as SIDECAR_SEPARATOR};
pub use task::{SubmitOutcome, TaskError, TaskRunner, DEFAULT_DB_FILENAME, DEFAULT_LOCK_DIRNAME};
