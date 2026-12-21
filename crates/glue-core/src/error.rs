//! Typed error foundation shared by Glue crates.

use std::path::PathBuf;

use thiserror::Error;

use crate::config::ConfigError;
use crate::db::{DbError, MigrationError};
use crate::fs::FsError;
use crate::paths::PathError;
use crate::sidecar::SidecarError;

/// Top-level error type for operations that cross module boundaries.
#[derive(Debug, Error)]
pub enum GlueError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Path(#[from] PathError),

    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error(transparent)]
    Fs(#[from] FsError),

    #[error(transparent)]
    Sidecar(#[from] SidecarError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("I/O error at {path}: {source}")]
    IoAt {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("not implemented: {0}")]
    NotImplemented(String),
}

impl GlueError {
    /// Builds an error for an operation that exists in the architecture but is
    /// not implemented yet.
    pub fn not_implemented(what: impl Into<String>) -> Self {
        Self::NotImplemented(what.into())
    }

    /// Wraps an I/O error with the path it occurred at.
    pub fn io_at(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::IoAt {
            path: path.into(),
            source,
        }
    }
}
