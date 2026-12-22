//! Stats canonical database handle, validation and atomic rebuild/backup
//! helpers (P4-02).
//!
//! The rebuild workflow mirrors the SCAS contract:
//!
//! 1. Create a temporary work directory next to the canonical database.
//! 2. If the canonical database exists, snapshot it with `VACUUM INTO` over a
//!    read-only connection; this is a consistent single-file database that
//!    includes committed rows still living in a `-wal` sidecar.
//! 3. Run the caller's `build` closure on the staged file only.
//! 4. Normalize the staged file to a single-file `DELETE`-journal database
//!    (checkpointing any WAL written by the closure) and validate it with
//!    [`validate_stats_database`].
//! 5. If the canonical database existed, publish a consistent snapshot of the
//!    previous canonical database as `<canonical>.bak` ([`backup_path`]).
//! 6. Atomically rename the staged database over the canonical path, holding
//!    stale `-wal`/`-shm`/`-journal` sidecars aside so the new single-file
//!    database is never mixed with an old WAL.
//!
//! Any error removes the staging files and leaves the canonical database and
//! any existing `.bak` untouched. Rebuilds/replacements of one canonical
//! database still need to be serialized by the caller (for example with a
//! `TaskRunner` resource lock).

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use glue_core::db::{self, DbError, MigrationError};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tempfile::{Builder as TempBuilder, TempDir};
use thiserror::Error;

use crate::schema::{ensure_stats_schema, REQUIRED_TABLES};

/// Legacy backup path for a Stats database (`<path>.bak`).
pub fn backup_path(db_path: impl AsRef<Path>) -> PathBuf {
    let mut name = db_path.as_ref().as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

/// Typed errors from opening, validating, rebuilding and restoring Stats
/// databases.
#[derive(Debug, Error)]
pub enum StatsDbError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("invalid Stats database path: {path}")]
    InvalidPath { path: PathBuf },

    #[error("Stats database not found: {path}")]
    MissingDatabase { path: PathBuf },

    #[error("Stats database backup not found: {path}")]
    MissingBackup { path: PathBuf },

    #[error("Stats database path is not a regular file: {path}")]
    NotRegularFile { path: PathBuf },

    #[error("Stats database {path} is unreadable or corrupt: {message}")]
    Unreadable { path: PathBuf, message: String },

    #[error("Stats database {path} is missing tables: {missing}")]
    MissingTables { path: PathBuf, missing: String },

    #[error("Stats database {path} failed integrity check: {detail}")]
    Integrity { path: PathBuf, detail: String },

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

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to snapshot Stats database {source_path} to {destination}: {message}")]
    Snapshot {
        source_path: PathBuf,
        destination: PathBuf,
        message: String,
    },

    #[error("failed to finalize staged Stats database {path}: {message}")]
    Finalize { path: PathBuf, message: String },

    #[error("Stats rebuild failed: {0}")]
    Build(String),

    #[error("failed to publish {path}: {source}")]
    Publish {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Handle to the canonical Stats SQLite database.
///
/// Connections are short-lived and opened through [`glue_core::db::open`] or
/// [`glue_core::db::open_read_only`]. Opening the handle creates the schema
/// idempotently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsDb {
    path: PathBuf,
}

impl StatsDb {
    /// Create a handle without touching the filesystem.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Path to the Stats database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open or create the database, creating parent directories and applying
    /// the canonical schema idempotently.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StatsDbError> {
        let db = Self::new(path);
        validate_path(&db.path)?;
        let parent = parent_dir(&db.path);
        fs::create_dir_all(parent).map_err(|source| StatsDbError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
        let mut conn = db::open(&db.path)?;
        ensure_stats_schema(&mut conn)?;
        Ok(db)
    }

    /// Open a writable connection and ensure the canonical schema exists.
    pub fn connect_writable(&self) -> Result<Connection, StatsDbError> {
        let mut conn = db::open(&self.path)?;
        ensure_stats_schema(&mut conn)?;
        Ok(conn)
    }

    /// Open a read-only connection to this database.
    pub fn connect_read_only(&self) -> Result<Connection, StatsDbError> {
        Ok(db::open_read_only(&self.path)?)
    }

    /// Ensure the canonical schema exists on the database file.
    pub fn ensure_schema(&self) -> Result<(), StatsDbError> {
        let mut conn = db::open(&self.path)?;
        ensure_stats_schema(&mut conn)?;
        Ok(())
    }

    /// Validate the canonical database (see [`validate_stats_database`]).
    pub fn validate(&self) -> Result<StatsDatabaseValidation, StatsDbError> {
        validate_stats_database(&self.path)
    }
}

/// Result of validating one Stats database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsDatabaseValidation {
    /// Path that was validated (the canonical path in [`StatsRebuildOutcome`]).
    pub path: PathBuf,
    /// Main database file size in bytes.
    pub file_size: u64,
    /// Required tables found in `sqlite_master`, sorted by name.
    pub required_tables: Vec<String>,
    /// Row count in `snapshot`.
    pub snapshot_count: u64,
    /// Row count in `fetch_log`.
    pub fetch_log_count: u64,
    /// Row count in `meeting`.
    pub meeting_count: u64,
    /// Row count in `person`.
    pub person_count: u64,
    /// Row count in `org`.
    pub org_count: u64,
    /// Row count in `org_alias`.
    pub org_alias_count: u64,
    /// Row count in `org_ownership`.
    pub org_ownership_count: u64,
    /// Row count in `attendance`.
    pub attendance_count: u64,
}

/// Successful rebuild outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsRebuildOutcome {
    pub canonical_path: PathBuf,
    /// `Some(<canonical>.bak)` when a previous canonical database existed.
    pub backup_path: Option<PathBuf>,
    pub validation: StatsDatabaseValidation,
}

/// Validates a Stats database without modifying it.
///
/// Checks that `path` is an existing regular file, opens it read-only,
/// verifies [`REQUIRED_TABLES`] in `sqlite_master`, runs
/// `PRAGMA integrity_check` (requiring the first result `"ok"`) and reads row
/// counts for the canonical tables. Missing files, non-files, corrupt SQLite
/// files, missing tables (listed in sorted order) and integrity failures return
/// distinct typed errors.
pub fn validate_stats_database(
    path: impl AsRef<Path>,
) -> Result<StatsDatabaseValidation, StatsDbError> {
    let path = path.as_ref();
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(StatsDbError::MissingDatabase {
                path: path.to_path_buf(),
            });
        }
        Err(source) => {
            return Err(StatsDbError::Inspect {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.is_file() {
        return Err(StatsDbError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let file_size = metadata.len();

    // Declared before the connection so the connection closes first and any
    // sidecars created by our read-only open are removed afterwards.
    let _journal_cleanup = JournalCleanup::new(path);
    let conn = db::open_read_only(path).map_err(|error| unreadable(path, error.to_string()))?;

    let tables: std::collections::BTreeSet<String> = {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|error| unreadable(path, error.to_string()))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| unreadable(path, error.to_string()))?;
        let mut tables = std::collections::BTreeSet::new();
        for row in rows {
            tables.insert(row.map_err(|error| unreadable(path, error.to_string()))?);
        }
        tables
    };

    let mut missing: Vec<&str> = REQUIRED_TABLES
        .iter()
        .copied()
        .filter(|table| !tables.contains(*table))
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        return Err(StatsDbError::MissingTables {
            path: path.to_path_buf(),
            missing: missing.join(", "),
        });
    }

    let integrity: Vec<String> = {
        let mut statement = conn
            .prepare("PRAGMA integrity_check")
            .map_err(|error| unreadable(path, error.to_string()))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| unreadable(path, error.to_string()))?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(|error| unreadable(path, error.to_string()))?);
        }
        results
    };
    match integrity.first() {
        Some(first) if first == "ok" => {}
        Some(_) => {
            return Err(StatsDbError::Integrity {
                path: path.to_path_buf(),
                detail: integrity.join("; "),
            });
        }
        None => {
            return Err(StatsDbError::Integrity {
                path: path.to_path_buf(),
                detail: "integrity_check returned no rows".to_owned(),
            });
        }
    }

    let snapshot_count = table_count(&conn, path, "snapshot")?;
    let fetch_log_count = table_count(&conn, path, "fetch_log")?;
    let meeting_count = table_count(&conn, path, "meeting")?;
    let person_count = table_count(&conn, path, "person")?;
    let org_count = table_count(&conn, path, "org")?;
    let org_alias_count = table_count(&conn, path, "org_alias")?;
    let org_ownership_count = table_count(&conn, path, "org_ownership")?;
    let attendance_count = table_count(&conn, path, "attendance")?;

    let mut required_tables: Vec<String> = REQUIRED_TABLES
        .iter()
        .filter(|table| tables.contains(**table))
        .map(|table| (*table).to_owned())
        .collect();
    required_tables.sort();

    Ok(StatsDatabaseValidation {
        path: path.to_path_buf(),
        file_size,
        required_tables,
        snapshot_count,
        fetch_log_count,
        meeting_count,
        person_count,
        org_count,
        org_alias_count,
        org_ownership_count,
        attendance_count,
    })
}

/// Atomically rebuilds the canonical Stats database using `build` on a staged
/// copy.
///
/// When `canonical_path` exists, the staging database begins as a consistent
/// SQLite snapshot of it (including committed WAL contents). When it does not
/// exist, staging starts absent and `build` is expected to create the schema
/// (for example with [`crate::schema::ensure_stats_schema`]). On success the
/// previous canonical database is retained as `<canonical>.bak` only if it
/// existed; a pre-existing `.bak` is left untouched when rebuilding a missing
/// canonical path. Every error discards the staging files and leaves the
/// canonical database and any existing backup untouched.
pub fn rebuild_stats_database<F>(
    canonical_path: impl AsRef<Path>,
    build: F,
) -> Result<StatsRebuildOutcome, StatsDbError>
where
    F: FnOnce(&Path) -> Result<(), StatsDbError>,
{
    let canonical = canonical_path.as_ref();
    validate_path(canonical)?;
    let parent = parent_dir(canonical);
    fs::create_dir_all(parent).map_err(|source| StatsDbError::CreateDir {
        path: parent.to_path_buf(),
        source,
    })?;

    let canonical_existed = match fs::metadata(canonical) {
        Ok(metadata) if metadata.is_file() => true,
        Ok(_) => {
            return Err(StatsDbError::NotRegularFile {
                path: canonical.to_path_buf(),
            });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(StatsDbError::Inspect {
                path: canonical.to_path_buf(),
                source,
            });
        }
    };

    let work = create_work_dir(parent)?;
    let stage = work.path().join("stats.db");
    let holding = work.path().join("held");
    fs::create_dir_all(&holding).map_err(|source| StatsDbError::Io {
        path: holding.clone(),
        source,
    })?;

    if canonical_existed {
        snapshot_database(canonical, &stage)?;
    }

    build(&stage)?;

    match normalize_staging(&stage) {
        Ok(()) => {}
        Err(normalize_error) => {
            // Prefer the specific validation error (for example corrupt or
            // missing stage output) over a generic finalize failure.
            return match validate_stats_database(&stage) {
                Err(validation_error) => Err(validation_error),
                Ok(_) => Err(normalize_error),
            };
        }
    }

    let mut validation = validate_stats_database(&stage)?;

    let mut backup_published: Option<PathBuf> = None;
    let mut held_previous_backup: Vec<(PathBuf, PathBuf)> = Vec::new();

    if canonical_existed {
        let backup = backup_path(canonical);
        let backup_stage = work.path().join("backup.db");
        snapshot_database(canonical, &backup_stage)?;
        sync_file(&backup_stage)?;

        held_previous_backup = hold_file_and_sidecars(&backup, &holding, "previous-bak")?;
        if let Err(source) = fs::rename(&backup_stage, &backup) {
            restore_held(&held_previous_backup);
            return Err(StatsDbError::Io {
                path: backup,
                source,
            });
        }
        backup_published = Some(backup);
        sync_parent_dir(parent);
    }

    if let Err(error) = publish_staged(&stage, canonical, work.path()) {
        if let Some(backup) = backup_published {
            let _ = fs::remove_file(&backup);
        }
        restore_held(&held_previous_backup);
        return Err(error);
    }

    validation.path = canonical.to_path_buf();
    drop(work);

    Ok(StatsRebuildOutcome {
        canonical_path: canonical.to_path_buf(),
        backup_path: backup_published,
        validation,
    })
}

/// Restores the canonical Stats database from its legacy `.bak` companion.
///
/// The backup must exist and pass [`validate_stats_database`]. A consistent
/// copy is staged and atomically published over the canonical path using the
/// same stale-WAL-safe replacement as [`rebuild_stats_database`]. The `.bak`
/// file is kept (read-only) as the legacy restore does. Errors leave both the
/// canonical database and the backup untouched.
pub fn restore_stats_backup(
    canonical_path: impl AsRef<Path>,
) -> Result<StatsDatabaseValidation, StatsDbError> {
    let canonical = canonical_path.as_ref();
    validate_path(canonical)?;
    let backup = backup_path(canonical);

    match fs::metadata(&backup) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(StatsDbError::NotRegularFile { path: backup });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(StatsDbError::MissingBackup { path: backup });
        }
        Err(source) => {
            return Err(StatsDbError::Inspect {
                path: backup,
                source,
            });
        }
    }
    validate_stats_database(&backup)?;

    match fs::metadata(canonical) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(StatsDbError::NotRegularFile {
                path: canonical.to_path_buf(),
            });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(StatsDbError::Inspect {
                path: canonical.to_path_buf(),
                source,
            });
        }
    }

    let parent = parent_dir(canonical);
    fs::create_dir_all(parent).map_err(|source| StatsDbError::CreateDir {
        path: parent.to_path_buf(),
        source,
    })?;
    let work = create_work_dir(parent)?;
    let stage = work.path().join("restore.db");
    snapshot_database(&backup, &stage)?;
    sync_file(&stage)?;
    publish_staged(&stage, canonical, work.path())?;
    drop(work);
    validate_stats_database(canonical)
}

fn table_count(conn: &Connection, path: &Path, table: &str) -> Result<u64, StatsDbError> {
    let count: i64 = conn
        .query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
            row.get(0)
        })
        .map_err(|error| unreadable(path, error.to_string()))?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn unreadable(path: &Path, message: impl Into<String>) -> StatsDbError {
    StatsDbError::Unreadable {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

fn validate_path(path: &Path) -> Result<(), StatsDbError> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") || path.file_name().is_none() {
        return Err(StatsDbError::InvalidPath {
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

fn create_work_dir(parent: &Path) -> Result<TempDir, StatsDbError> {
    TempBuilder::new()
        .prefix(".stats-rebuild-")
        .tempdir_in(parent)
        .map_err(|source| StatsDbError::Io {
            path: parent.to_path_buf(),
            source,
        })
}

fn snapshot_database(source: &Path, destination: &Path) -> Result<(), StatsDbError> {
    let destination_str = destination
        .to_str()
        .ok_or_else(|| StatsDbError::InvalidPath {
            path: destination.to_path_buf(),
        })?;
    let _journal_cleanup = JournalCleanup::new(source);
    let conn = db::open_read_only(source).map_err(|error| unreadable(source, error.to_string()))?;
    conn.execute("VACUUM INTO ?1", params![destination_str])
        .map_err(|error| StatsDbError::Snapshot {
            source_path: source.to_path_buf(),
            destination: destination.to_path_buf(),
            message: error.to_string(),
        })?;
    Ok(())
}

fn normalize_staging(stage: &Path) -> Result<(), StatsDbError> {
    if !stage.exists() {
        return Ok(());
    }
    let finalize_error = |message: String| StatsDbError::Finalize {
        path: stage.to_path_buf(),
        message,
    };

    let conn = Connection::open_with_flags(
        stage,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| finalize_error(error.to_string()))?;

    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(|error| finalize_error(error.to_string()))?;
    if mode.eq_ignore_ascii_case("wal") {
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|error| finalize_error(error.to_string()))?;
    }
    let _: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .map_err(|error| finalize_error(error.to_string()))?;
    drop(conn);

    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(stage, suffix);
        if sidecar.exists() {
            fs::remove_file(&sidecar).map_err(|source| StatsDbError::Io {
                path: sidecar,
                source,
            })?;
        }
    }
    sync_file(stage)?;
    Ok(())
}

fn sync_file(path: &Path) -> Result<(), StatsDbError> {
    let file = File::open(path).map_err(|source| StatsDbError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(|source| StatsDbError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn publish_staged(staged: &Path, canonical: &Path, work_root: &Path) -> Result<(), StatsDbError> {
    let holding = work_root.join("held");
    fs::create_dir_all(&holding).map_err(|source| StatsDbError::Io {
        path: holding.clone(),
        source,
    })?;
    let held_sidecars = hold_sidecars(canonical, &holding, "canonical")?;
    if let Err(source) = fs::rename(staged, canonical) {
        restore_held(&held_sidecars);
        return Err(StatsDbError::Publish {
            path: canonical.to_path_buf(),
            source,
        });
    }
    sync_parent_dir(parent_dir(canonical));
    Ok(())
}

fn hold_sidecars(
    target: &Path,
    holding: &Path,
    tag: &str,
) -> Result<Vec<(PathBuf, PathBuf)>, StatsDbError> {
    let candidates = [
        sidecar_path(target, "-wal"),
        sidecar_path(target, "-shm"),
        sidecar_path(target, "-journal"),
    ];
    hold_candidates(candidates, holding, tag)
}

fn hold_file_and_sidecars(
    target: &Path,
    holding: &Path,
    tag: &str,
) -> Result<Vec<(PathBuf, PathBuf)>, StatsDbError> {
    let candidates = [
        target.to_path_buf(),
        sidecar_path(target, "-wal"),
        sidecar_path(target, "-shm"),
        sidecar_path(target, "-journal"),
    ];
    hold_candidates(candidates, holding, tag)
}

fn hold_candidates(
    candidates: impl IntoIterator<Item = PathBuf>,
    holding: &Path,
    tag: &str,
) -> Result<Vec<(PathBuf, PathBuf)>, StatsDbError> {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (index, original) in candidates.into_iter().enumerate() {
        match fs::symlink_metadata(&original) {
            Ok(_) => {
                let held = holding.join(format!("{tag}-{index}"));
                if let Err(source) = fs::rename(&original, &held) {
                    restore_held(&moved);
                    return Err(StatsDbError::Io {
                        path: original,
                        source,
                    });
                }
                moved.push((original, held));
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                restore_held(&moved);
                return Err(StatsDbError::Inspect {
                    path: original,
                    source,
                });
            }
        }
    }
    Ok(moved)
}

fn restore_held(moved: &[(PathBuf, PathBuf)]) {
    for (original, held) in moved.iter().rev() {
        let _ = fs::rename(held, original);
    }
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn sync_parent_dir(parent: &Path) {
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
}

/// Removes `-wal`/`-shm`/`-journal` sidecars that were absent before a
/// read-only open and created by SQLite for that open.
struct JournalCleanup {
    path: PathBuf,
    remove_wal: bool,
    remove_shm: bool,
    remove_journal: bool,
}

impl JournalCleanup {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            remove_wal: !sidecar_path(path, "-wal").exists(),
            remove_shm: !sidecar_path(path, "-shm").exists(),
            remove_journal: !sidecar_path(path, "-journal").exists(),
        }
    }
}

impl Drop for JournalCleanup {
    fn drop(&mut self) {
        let sidecars = [
            ("-wal", self.remove_wal),
            ("-shm", self.remove_shm),
            ("-journal", self.remove_journal),
        ];
        for (suffix, remove) in sidecars {
            if remove {
                let _ = fs::remove_file(sidecar_path(&self.path, suffix));
            }
        }
    }
}
