//! Mirko SQLite connection setup and embedded migrations (S6-03).
//!
//! [`MirkoDb`] is a short-lived-connection handle to a portable meeting
//! folder's `mirko.sqlite`. Every connection applies the legacy Mirko
//! pragmas:
//!
//! - `PRAGMA foreign_keys = ON`
//! - `PRAGMA journal_mode = WAL` (file databases)
//! - `PRAGMA synchronous = NORMAL`
//! - `PRAGMA busy_timeout = 5000`
//!
//! Writable opens create missing parent directories (the meeting folder is
//! normally created by `folder`, so this is only a convenience for isolated
//! databases and tests). Empty paths, `:memory:` and paths ending in no file
//! name are rejected as [`MirkoDbError::InvalidPath`]; existing directories
//! are rejected as [`MirkoDbError::NotRegularFile`].
//!
//! Open helpers:
//!
//! - [`open_mirko_db`] / [`MirkoDb::open`] apply pending migrations by default
//!   and validate the full schema.
//! - [`open_mirko_db_with_migrations`] / [`MirkoDb::open_with_migrations`]
//!   allow opening without migrating (`migrate = false`), for diagnostics and
//!   upgrade tests.
//! - [`open_mirko_db_read_only`] / [`open_read_only`] /
//!   [`MirkoDb::connect_read_only`] open a read-only connection for query
//!   paths. They require an existing regular file, verify that the effective
//!   schema version (legacy `schema_migration` rows and `PRAGMA user_version`)
//!   is exactly [`LATEST_SCHEMA_VERSION`] and that the required schema
//!   objects exist, and never migrate or repair metadata.
//! - [`MirkoDb::connect`] opens a configured writable connection for a
//!   short-lived transaction without re-running migrations; callers should
//!   have opened the handle with migrations first.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use glue_core::db::{self as core_db, ConnectionOptions, DbError};
use rusqlite::Connection;
use thiserror::Error;

use crate::migrations::{self, MigrationError, LATEST_SCHEMA_VERSION};

/// Default busy timeout, matching legacy Mirko (`busy_timeout = 5000`).
pub const MIRKO_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Portable meeting folder database filename.
pub const MIRKO_DB_FILENAME: &str = "mirko.sqlite";

/// Typed errors from opening, configuring or migrating a Mirko database.
#[derive(Debug, Error)]
pub enum MirkoDbError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("invalid Mirko database path: {path:?}")]
    InvalidPath { path: PathBuf },

    #[error("Mirko database not found: {path}")]
    MissingDatabase { path: PathBuf },

    #[error("Mirko database path is not a regular file: {path}")]
    NotRegularFile { path: PathBuf },

    #[error("failed to inspect {path}: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Handle to a Mirko SQLite database (portable meeting folder store).
///
/// The handle stores only the path; all operations open short-lived
/// connections with the Mirko pragmas applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirkoDb {
    path: PathBuf,
}

impl MirkoDb {
    /// Create a handle without touching the filesystem.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Path to the Mirko SQLite database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open or create the database, applying pending migrations by default.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, MirkoDbError> {
        open_mirko_db(path.into())
    }

    /// Open or create the database, optionally applying pending migrations.
    pub fn open_with_migrations(
        path: impl Into<PathBuf>,
        migrate: bool,
    ) -> Result<Self, MirkoDbError> {
        open_mirko_db_with_migrations(path.into(), migrate)
    }

    /// Open a configured writable connection for a short-lived operation.
    ///
    /// Creates missing parent directories and applies the writable pragmas,
    /// but does not run migrations. Prefer opening the handle with
    /// [`MirkoDb::open`] or calling [`MirkoDb::apply_migrations`] first.
    pub fn connect(&self) -> Result<Connection, MirkoDbError> {
        open_writable_connection(&self.path)
    }

    /// Alias for [`MirkoDb::connect`] for explicit callers.
    pub fn connect_writable(&self) -> Result<Connection, MirkoDbError> {
        self.connect()
    }

    /// Open a read-only query connection, verifying the schema is current.
    ///
    /// Missing files return [`MirkoDbError::MissingDatabase`]; directories
    /// return [`MirkoDbError::NotRegularFile`]; older/newer or incomplete
    /// schemas return the corresponding migration error.
    pub fn connect_read_only(&self) -> Result<Connection, MirkoDbError> {
        let conn = open_read_only_connection(&self.path)?;
        verify_current_schema(&conn)?;
        Ok(conn)
    }

    /// Alias for [`MirkoDb::connect_read_only`].
    pub fn open_read_only(&self) -> Result<Connection, MirkoDbError> {
        self.connect_read_only()
    }

    /// Raw `PRAGMA user_version` from a read-only connection.
    ///
    /// Does not migrate, repair legacy metadata or check the schema objects.
    pub fn schema_version(&self) -> Result<i64, MirkoDbError> {
        let conn = open_read_only_connection(&self.path)?;
        Ok(migrations::schema_version(&conn)?)
    }

    /// Effective schema version (`max(user_version, schema_migration max)`).
    pub fn current_schema_version(&self) -> Result<i64, MirkoDbError> {
        let conn = open_read_only_connection(&self.path)?;
        Ok(migrations::current_schema_version(&conn)?)
    }

    /// Apply pending embedded migrations using a short-lived connection and
    /// validate the resulting schema.
    pub fn apply_migrations(&self) -> Result<Vec<i64>, MirkoDbError> {
        let mut conn = self.connect()?;
        let applied = migrations::apply_migrations(&mut conn)?;
        Ok(applied)
    }

    /// Validate that all required schema objects exist without modifying the
    /// database.
    pub fn validate_schema(&self) -> Result<(), MirkoDbError> {
        let conn = open_read_only_connection(&self.path)?;
        migrations::validate_schema(&conn)?;
        Ok(())
    }
}

/// Open or create a Mirko database at `path`, applying pending migrations.
pub fn open_mirko_db(path: impl AsRef<Path>) -> Result<MirkoDb, MirkoDbError> {
    open_mirko_db_with_migrations(path, true)
}

/// Open or create a Mirko database at `path`, optionally applying migrations.
///
/// With `migrate = true` the connection settings are applied, pending embedded
/// migrations run atomically, and the full required schema is validated before
/// returning the handle. With `migrate = false` only connection setup occurs;
/// the handle can later call [`MirkoDb::apply_migrations`].
pub fn open_mirko_db_with_migrations(
    path: impl AsRef<Path>,
    migrate: bool,
) -> Result<MirkoDb, MirkoDbError> {
    let path = path.as_ref();
    validate_path(path)?;
    let mut conn = open_writable_connection(path)?;
    if migrate {
        migrations::apply_migrations(&mut conn)?;
    }
    drop(conn);
    Ok(MirkoDb::new(path))
}

/// Open a read-only connection to an existing current-schema Mirko database.
///
/// Verifies that the effective schema version is [`LATEST_SCHEMA_VERSION`]
/// and that the required tables, views and indexes exist. Never migrates or
/// repairs metadata. SQLite rejects writes on the returned connection.
pub fn open_mirko_db_read_only(path: impl AsRef<Path>) -> Result<Connection, MirkoDbError> {
    let path = path.as_ref();
    let conn = open_read_only_connection(path)?;
    verify_current_schema(&conn)?;
    Ok(conn)
}

/// Alias for [`open_mirko_db_read_only`].
pub fn open_read_only(path: impl AsRef<Path>) -> Result<Connection, MirkoDbError> {
    open_mirko_db_read_only(path)
}

fn validate_path(path: &Path) -> Result<(), MirkoDbError> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") || path.file_name().is_none() {
        return Err(MirkoDbError::InvalidPath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn ensure_parent_dir(path: &Path) -> Result<(), MirkoDbError> {
    let parent = parent_dir(path);
    fs::create_dir_all(parent).map_err(|source| MirkoDbError::CreateDir {
        path: parent.to_path_buf(),
        source,
    })
}

fn ensure_not_directory(path: &Path) -> Result<(), MirkoDbError> {
    match fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => Err(MirkoDbError::NotRegularFile {
            path: path.to_path_buf(),
        }),
        Ok(_) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(MirkoDbError::Inspect {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn open_writable_connection(path: &Path) -> Result<Connection, MirkoDbError> {
    validate_path(path)?;
    ensure_parent_dir(path)?;
    ensure_not_directory(path)?;
    let conn = core_db::open_with(
        path,
        ConnectionOptions {
            busy_timeout: MIRKO_BUSY_TIMEOUT,
            wal: true,
        },
    )?;
    configure_connection(&conn)?;
    Ok(conn)
}

fn open_read_only_connection(path: &Path) -> Result<Connection, MirkoDbError> {
    validate_path(path)?;
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(MirkoDbError::MissingDatabase {
                path: path.to_path_buf(),
            });
        }
        Err(source) => {
            return Err(MirkoDbError::Inspect {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.is_file() {
        return Err(MirkoDbError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let conn = core_db::open_read_only_with(
        path,
        ConnectionOptions {
            busy_timeout: MIRKO_BUSY_TIMEOUT,
            wal: true,
        },
    )?;
    configure_connection(&conn)?;
    Ok(conn)
}

fn configure_connection(conn: &Connection) -> Result<(), MirkoDbError> {
    // glue-core already enables foreign keys, WAL (for writable file
    // connections) and the 5s busy timeout; synchronous mode is set here.
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;",
    )?;
    Ok(())
}

fn verify_current_schema(conn: &Connection) -> Result<(), MirkoDbError> {
    let current = migrations::current_schema_version(conn)?;
    let latest = LATEST_SCHEMA_VERSION;
    if current > latest {
        return Err(MigrationError::NewerSchema {
            found: current,
            latest,
        }
        .into());
    }
    if current < latest {
        return Err(MigrationError::OutdatedSchema {
            found: current,
            latest,
        }
        .into());
    }
    migrations::validate_schema(conn)?;
    Ok(())
}
