#![forbid(unsafe_code)]
//! Shared primitives for the Glue workspaces: configuration, paths, errors,
//! SQLite/migration helpers, atomic file operations and deterministic sidecars.
//!
//! Domain-specific logic lives in the role crates; this crate contains no SA3,
//! SCAS, Stats or Mirko document rules.

pub mod config;
pub mod db;
pub mod error;
pub mod fs;
pub mod paths;
pub mod sidecar;

pub use config::{AppConfig, Config};
pub use db::{
    open, open_in_memory, open_read_only, open_read_only_with, open_with, run_migrations,
    ConnectionOptions, DbError, Migration, MigrationError, DEFAULT_BUSY_TIMEOUT,
};
pub use error::GlueError;
pub use fs::{
    atomic_write, atomic_write_create_parents, atomic_write_private, read_to_string_limited,
    FsError,
};
pub use sidecar::{Sidecar, SidecarError, SEPARATOR as SIDECAR_SEPARATOR};
