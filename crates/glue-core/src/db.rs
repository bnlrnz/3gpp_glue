//! SQLite connection and embedded migration helpers.
//!
//! Connections are short-lived and owned by the caller; this module does not
//! provide a pool. File databases use WAL, foreign keys and a configurable busy
//! timeout. Read-only connections reject all writes at the SQLite layer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags};
use thiserror::Error;

/// Default busy timeout applied to new connections.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Options for opening a writable SQLite connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionOptions {
    /// How long SQLite waits for a locked database before returning `BUSY`.
    pub busy_timeout: Duration,
    /// Enables WAL journal mode for file databases. In-memory databases ignore
    /// this setting.
    pub wal: bool,
}

impl Default for ConnectionOptions {
    fn default() -> Self {
        Self {
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
            wal: true,
        }
    }
}

/// Errors from opening or configuring a SQLite connection.
#[derive(Debug, Error)]
pub enum DbError {
    #[error("failed to open SQLite database {path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },

    #[error("failed to open SQLite database {path} read-only: {source}")]
    OpenReadOnly {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("could not enable WAL journal mode for {path}: got {mode:?}")]
    WalNotEnabled { path: PathBuf, mode: String },
}

/// A single embedded schema migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    /// Strictly increasing positive schema version.
    pub version: i64,
    /// Human-readable migration name recorded in `schema_migrations`.
    pub name: &'static str,
    /// SQL statements applied atomically in one transaction.
    pub sql: &'static str,
}

/// Errors from validating or applying migrations.
#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("migration {version} ({name}) has invalid version; versions must be >= 1")]
    InvalidVersion { version: i64, name: &'static str },

    #[error("migration {version} must have a non-empty name")]
    EmptyName { version: i64 },

    #[error("migration {version} duplicates version {previous} ({first} and {second})")]
    DuplicateVersion {
        version: i64,
        previous: i64,
        first: &'static str,
        second: &'static str,
    },

    #[error("migrations must be strictly ascending by version: {version} follows {previous}")]
    OutOfOrder { previous: i64, version: i64 },

    #[error("migration {version} ({name}) failed: {source}")]
    Apply {
        version: i64,
        name: &'static str,
        #[source]
        source: rusqlite::Error,
    },

    #[error(
        "migration {version} was already applied as {recorded:?}, but the migration list provides {provided:?}"
    )]
    NameMismatch {
        version: i64,
        recorded: String,
        provided: &'static str,
    },
}

/// Opens a writable connection with [`ConnectionOptions::default`].
pub fn open(path: impl AsRef<Path>) -> Result<Connection, DbError> {
    open_with(path, ConnectionOptions::default())
}

/// Opens a writable connection to `path` with explicit options.
///
/// For file databases this enables WAL (when requested), foreign keys and the
/// configured busy timeout. Passing `:memory:` creates an in-memory database
/// and skips WAL, since SQLite does not support it there.
pub fn open_with(
    path: impl AsRef<Path>,
    options: ConnectionOptions,
) -> Result<Connection, DbError> {
    let path = path.as_ref();
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|source| DbError::Open {
        path: path.to_path_buf(),
        source,
    })?;

    conn.busy_timeout(options.busy_timeout)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;

    if options.wal && !is_in_memory(path) {
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(DbError::WalNotEnabled {
                path: path.to_path_buf(),
                mode,
            });
        }
    }

    Ok(conn)
}

/// Opens a connection to an in-memory database.
pub fn open_in_memory() -> Result<Connection, DbError> {
    open(":memory:")
}

/// Opens a read-only connection with default busy timeout and foreign keys.
///
/// Uses `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`; writes are rejected by
/// SQLite. WAL is a database property and is not changed by this helper.
pub fn open_read_only(path: impl AsRef<Path>) -> Result<Connection, DbError> {
    open_read_only_with(path, ConnectionOptions::default())
}

/// Opens a read-only connection with an explicit busy timeout.
pub fn open_read_only_with(
    path: impl AsRef<Path>,
    options: ConnectionOptions,
) -> Result<Connection, DbError> {
    let path = path.as_ref();
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn =
        Connection::open_with_flags(path, flags).map_err(|source| DbError::OpenReadOnly {
            path: path.to_path_buf(),
            source,
        })?;

    conn.busy_timeout(options.busy_timeout)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(conn)
}

fn is_in_memory(path: &Path) -> bool {
    path.as_os_str().is_empty() || path == Path::new(":memory:")
}

/// Applies pending migrations to `conn`.
///
/// Rules:
/// - The supplied slice must already be strictly ascending by version. Duplicate
///   or descending versions are rejected before touching the database.
/// - Versions must be positive and names non-empty.
/// - Version gaps are allowed; pending migrations are identified by version.
/// - `schema_migrations` is created if missing.
/// - Each pending migration and its `schema_migrations` row commit in one
///   transaction. A failed migration rolls back only its own changes; earlier
///   committed migrations remain applied.
/// - Already applied versions are skipped only when the recorded name matches.
///   Reruns are no-ops.
/// - `applied_at` is recorded as UTC RFC 3339 with second precision.
pub fn run_migrations(
    conn: &mut Connection,
    migrations: &[Migration],
) -> Result<(), MigrationError> {
    validate_migrations(migrations)?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at TEXT NOT NULL
        );",
    )?;

    let applied: BTreeMap<i64, String> = {
        let mut statement = conn.prepare("SELECT version, name FROM schema_migrations")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut applied = BTreeMap::new();
        for row in rows {
            let (version, name) = row?;
            applied.insert(version, name);
        }
        applied
    };

    for migration in migrations {
        if let Some(recorded) = applied.get(&migration.version) {
            if recorded != migration.name {
                return Err(MigrationError::NameMismatch {
                    version: migration.version,
                    recorded: recorded.clone(),
                    provided: migration.name,
                });
            }
            continue;
        }

        let applied_at = utc_now_rfc3339();
        let transaction = conn.transaction()?;
        let result = transaction.execute_batch(migration.sql).and_then(|()| {
            transaction.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![migration.version, migration.name, applied_at],
            )
        });
        if let Err(source) = result {
            drop(transaction);
            return Err(MigrationError::Apply {
                version: migration.version,
                name: migration.name,
                source,
            });
        }
        transaction.commit()?;
    }

    Ok(())
}

fn validate_migrations(migrations: &[Migration]) -> Result<(), MigrationError> {
    let mut previous: Option<&Migration> = None;
    for migration in migrations {
        if migration.version < 1 {
            return Err(MigrationError::InvalidVersion {
                version: migration.version,
                name: migration.name,
            });
        }
        if migration.name.trim().is_empty() {
            return Err(MigrationError::EmptyName {
                version: migration.version,
            });
        }

        if let Some(previous) = previous {
            if migration.version == previous.version {
                return Err(MigrationError::DuplicateVersion {
                    version: migration.version,
                    previous: previous.version,
                    first: previous.name,
                    second: migration.name,
                });
            }
            if migration.version < previous.version {
                return Err(MigrationError::OutOfOrder {
                    previous: previous.version,
                    version: migration.version,
                });
            }
        }
        previous = Some(migration);
    }
    Ok(())
}

fn utc_now_rfc3339() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, now.subsec_nanos())
        .map(|timestamp| timestamp.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}
