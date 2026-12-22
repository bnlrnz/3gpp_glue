//! Atomic SCAS database rebuild, validation and backup/restore helpers (S3-05).
//!
//! # Rebuild workflow
//!
//! [`rebuild_scas_database`] never writes the canonical database in place:
//!
//! 1. It creates a temporary work directory next to the canonical file.
//! 2. If the canonical file exists, it is snapshotted into the work directory
//!    with `VACUUM INTO` over a read-only connection. The snapshot is a
//!    consistent single-file database that includes committed rows still
//!    residing in a `-wal` sidecar.
//! 3. The caller's `build` closure operates only on the staged file.
//! 4. The staged file is normalized to a single-file `DELETE`-journal database
//!    (checkpointing any WAL written by the closure) and validated with
//!    [`validate_scas_database`].
//! 5. If the canonical file existed, a consistent snapshot of the previous
//!    canonical database is atomically published as `<canonical>.bak`
//!    ([`backup_path`]). A missing canonical file does not create or remove a
//!    `.bak` file.
//! 6. The staged database is atomically renamed over the canonical path and
//!    the parent directory is synced. Stale `-wal`, `-shm` and `-journal`
//!    sidecars for the canonical path are moved aside before the rename and
//!    restored on failure, so a replace never mixes an old WAL with the new
//!    single-file database. On success those stale sidecars are discarded.
//!
//! Any error (snapshot, closure, finalize, validation, backup or rename)
//! removes the staged files and leaves the canonical bytes and any existing
//! `.bak` untouched. Callers should still serialize rebuilds/replacements for
//! one canonical database (for example with a `TaskRunner` resource lock):
//! replacing the main file while another process holds an open WAL connection
//! cannot be made safe by file operations alone.
//!
//! Validation opens the database read-only, checks the legacy required tables
//! and `PRAGMA integrity_check`, and removes any `-wal`/`-shm` sidecars that its
//! own read-only open created.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use glue_core::db;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tempfile::{Builder as TempBuilder, TempDir};
use thiserror::Error;

/// Legacy SCAS tables that a rebuilt database must contain.
pub const REQUIRED_TABLES: &[&str] = &["doc", "test", "test_to_doc"];

/// Legacy backup path for a SCAS database (`<path>.bak`, e.g. `scas.db.bak`).
pub fn backup_path(db_path: impl AsRef<Path>) -> PathBuf {
    let mut name = db_path.as_ref().as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

/// Typed errors from validation, rebuild and restore.
#[derive(Debug, Error)]
pub enum RebuildError {
    #[error("invalid SCAS database path: {path}")]
    InvalidPath { path: PathBuf },

    #[error("SCAS database not found: {path}")]
    MissingDatabase { path: PathBuf },

    #[error("SCAS database backup not found: {path}")]
    MissingBackup { path: PathBuf },

    #[error("SCAS database path is not a regular file: {path}")]
    NotRegularFile { path: PathBuf },

    #[error("SCAS database {path} is unreadable or corrupt: {message}")]
    Unreadable { path: PathBuf, message: String },

    #[error("SCAS database {path} is missing tables: {missing}")]
    MissingTables { path: PathBuf, missing: String },

    #[error("SCAS database {path} failed integrity check: {detail}")]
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

    #[error("failed to snapshot SCAS database {source_path} to {destination}: {message}")]
    Snapshot {
        source_path: PathBuf,
        destination: PathBuf,
        message: String,
    },

    #[error("failed to finalize staged SCAS database {path}: {message}")]
    Finalize { path: PathBuf, message: String },

    #[error("SCAS rebuild failed: {0}")]
    Build(String),

    #[error("failed to publish {path}: {source}")]
    Publish {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Result of validating one SCAS database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseValidation {
    /// Path that was validated (the canonical path in [`RebuildOutcome`]).
    pub path: PathBuf,
    /// Main database file size in bytes.
    pub file_size: u64,
    /// Required tables found in `sqlite_master`, sorted by name.
    pub required_tables: Vec<String>,
    /// Row count in `doc`.
    pub doc_count: u64,
    /// Row count in `test`.
    pub test_count: u64,
    /// Row count in `test_to_doc`.
    pub test_to_doc_count: u64,
}

/// Successful rebuild outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebuildOutcome {
    pub canonical_path: PathBuf,
    /// `Some(<canonical>.bak)` when a previous canonical database existed.
    pub backup_path: Option<PathBuf>,
    pub validation: DatabaseValidation,
}

/// Validates a SCAS database without modifying it.
///
/// Checks that `path` is an existing regular file, opens it read-only, verifies
/// [`REQUIRED_TABLES`] in `sqlite_master`, runs `PRAGMA integrity_check`
/// (requiring the first result `"ok"`) and reads row counts for the required
/// tables. Missing files, non-files, corrupt SQLite files, missing tables
/// (listed in sorted order) and integrity failures return distinct typed
/// errors.
pub fn validate_scas_database(path: impl AsRef<Path>) -> Result<DatabaseValidation, RebuildError> {
    let path = path.as_ref();
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(RebuildError::MissingDatabase {
                path: path.to_path_buf(),
            });
        }
        Err(source) => {
            return Err(RebuildError::Inspect {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.is_file() {
        return Err(RebuildError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let file_size = metadata.len();

    // Declared before the connection so the connection closes first and any
    // sidecars created by our read-only open are removed afterwards.
    let _journal_cleanup = JournalCleanup::new(path);
    let conn = db::open_read_only(path).map_err(|error| unreadable(path, error.to_string()))?;

    let tables: BTreeSet<String> = {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|error| unreadable(path, error.to_string()))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| unreadable(path, error.to_string()))?;
        let mut tables = BTreeSet::new();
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
        return Err(RebuildError::MissingTables {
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
            return Err(RebuildError::Integrity {
                path: path.to_path_buf(),
                detail: integrity.join("; "),
            });
        }
        None => {
            return Err(RebuildError::Integrity {
                path: path.to_path_buf(),
                detail: "integrity_check returned no rows".to_owned(),
            });
        }
    }

    let doc_count = table_count(&conn, path, "doc")?;
    let test_count = table_count(&conn, path, "test")?;
    let test_to_doc_count = table_count(&conn, path, "test_to_doc")?;

    let mut required_tables: Vec<String> = REQUIRED_TABLES
        .iter()
        .filter(|table| tables.contains(**table))
        .map(|table| (*table).to_owned())
        .collect();
    required_tables.sort();

    Ok(DatabaseValidation {
        path: path.to_path_buf(),
        file_size,
        required_tables,
        doc_count,
        test_count,
        test_to_doc_count,
    })
}

/// Atomically rebuilds the canonical SCAS database using `build` on a staged
/// copy.
///
/// When `canonical_path` exists, the staging database begins as a consistent
/// SQLite snapshot of it (including committed WAL contents). When it does not
/// exist, staging starts absent and `build` is expected to create the schema
/// (for example with [`crate::ingest::ensure_core_schema`]). On success the
/// previous canonical database is retained as `<canonical>.bak` only if it
/// existed; a pre-existing `.bak` is left untouched when rebuilding a missing
/// canonical path. Every error discards the staging files and leaves the
/// canonical database and any existing backup untouched.
pub fn rebuild_scas_database<F>(
    canonical_path: impl AsRef<Path>,
    build: F,
) -> Result<RebuildOutcome, RebuildError>
where
    F: FnOnce(&Path) -> Result<(), RebuildError>,
{
    let canonical = canonical_path.as_ref();
    validate_path(canonical)?;
    let parent = parent_dir(canonical);
    fs::create_dir_all(parent).map_err(|source| RebuildError::CreateDir {
        path: parent.to_path_buf(),
        source,
    })?;

    let canonical_existed = match fs::metadata(canonical) {
        Ok(metadata) if metadata.is_file() => true,
        Ok(_) => {
            return Err(RebuildError::NotRegularFile {
                path: canonical.to_path_buf(),
            });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(RebuildError::Inspect {
                path: canonical.to_path_buf(),
                source,
            });
        }
    };

    let work = create_work_dir(parent)?;
    let stage = work.path().join("scas.db");
    let holding = work.path().join("held");
    fs::create_dir_all(&holding).map_err(|source| RebuildError::Io {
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
            return match validate_scas_database(&stage) {
                Err(validation_error) => Err(validation_error),
                Ok(_) => Err(normalize_error),
            };
        }
    }

    let mut validation = validate_scas_database(&stage)?;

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
            return Err(RebuildError::Io {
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

    Ok(RebuildOutcome {
        canonical_path: canonical.to_path_buf(),
        backup_path: backup_published,
        validation,
    })
}

/// Restores the canonical SCAS database from its legacy `.bak` companion.
///
/// The backup must exist and pass [`validate_scas_database`]. A consistent
/// copy is staged and atomically published over the canonical path using the
/// same stale-WAL-safe replacement as [`rebuild_scas_database`]. The `.bak`
/// file is kept (read-only) as the legacy restore does. Errors leave both the
/// canonical database and the backup untouched.
pub fn restore_scas_backup(
    canonical_path: impl AsRef<Path>,
) -> Result<DatabaseValidation, RebuildError> {
    let canonical = canonical_path.as_ref();
    validate_path(canonical)?;
    let backup = backup_path(canonical);

    match fs::metadata(&backup) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(RebuildError::NotRegularFile { path: backup });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(RebuildError::MissingBackup { path: backup });
        }
        Err(source) => {
            return Err(RebuildError::Inspect {
                path: backup,
                source,
            });
        }
    }
    validate_scas_database(&backup)?;

    match fs::metadata(canonical) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(RebuildError::NotRegularFile {
                path: canonical.to_path_buf(),
            });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(RebuildError::Inspect {
                path: canonical.to_path_buf(),
                source,
            });
        }
    }

    let parent = parent_dir(canonical);
    fs::create_dir_all(parent).map_err(|source| RebuildError::CreateDir {
        path: parent.to_path_buf(),
        source,
    })?;
    let work = create_work_dir(parent)?;
    let stage = work.path().join("restore.db");
    snapshot_database(&backup, &stage)?;
    sync_file(&stage)?;
    publish_staged(&stage, canonical, work.path())?;
    drop(work);
    validate_scas_database(canonical)
}

fn table_count(conn: &Connection, path: &Path, table: &str) -> Result<u64, RebuildError> {
    let count: i64 = conn
        .query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
            row.get(0)
        })
        .map_err(|error| unreadable(path, error.to_string()))?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn unreadable(path: &Path, message: impl Into<String>) -> RebuildError {
    RebuildError::Unreadable {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

fn validate_path(path: &Path) -> Result<(), RebuildError> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") || path.file_name().is_none() {
        return Err(RebuildError::InvalidPath {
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

fn create_work_dir(parent: &Path) -> Result<TempDir, RebuildError> {
    TempBuilder::new()
        .prefix(".scas-rebuild-")
        .tempdir_in(parent)
        .map_err(|source| RebuildError::Io {
            path: parent.to_path_buf(),
            source,
        })
}

fn snapshot_database(source: &Path, destination: &Path) -> Result<(), RebuildError> {
    let destination_str = destination
        .to_str()
        .ok_or_else(|| RebuildError::InvalidPath {
            path: destination.to_path_buf(),
        })?;
    let _journal_cleanup = JournalCleanup::new(source);
    let conn = db::open_read_only(source).map_err(|error| unreadable(source, error.to_string()))?;
    conn.execute("VACUUM INTO ?1", params![destination_str])
        .map_err(|error| RebuildError::Snapshot {
            source_path: source.to_path_buf(),
            destination: destination.to_path_buf(),
            message: error.to_string(),
        })?;
    Ok(())
}

fn normalize_staging(stage: &Path) -> Result<(), RebuildError> {
    if !stage.exists() {
        return Ok(());
    }
    let finalize_error = |message: String| RebuildError::Finalize {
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
            fs::remove_file(&sidecar).map_err(|source| RebuildError::Io {
                path: sidecar,
                source,
            })?;
        }
    }
    sync_file(stage)?;
    Ok(())
}

fn sync_file(path: &Path) -> Result<(), RebuildError> {
    let file = File::open(path).map_err(|source| RebuildError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(|source| RebuildError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn publish_staged(staged: &Path, canonical: &Path, work_root: &Path) -> Result<(), RebuildError> {
    let holding = work_root.join("held");
    fs::create_dir_all(&holding).map_err(|source| RebuildError::Io {
        path: holding.clone(),
        source,
    })?;
    let held_sidecars = hold_sidecars(canonical, &holding, "canonical")?;
    if let Err(source) = fs::rename(staged, canonical) {
        restore_held(&held_sidecars);
        return Err(RebuildError::Publish {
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
) -> Result<Vec<(PathBuf, PathBuf)>, RebuildError> {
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
) -> Result<Vec<(PathBuf, PathBuf)>, RebuildError> {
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
) -> Result<Vec<(PathBuf, PathBuf)>, RebuildError> {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (index, original) in candidates.into_iter().enumerate() {
        match fs::symlink_metadata(&original) {
            Ok(_) => {
                let held = holding.join(format!("{tag}-{index}"));
                if let Err(source) = fs::rename(&original, &held) {
                    restore_held(&moved);
                    return Err(RebuildError::Io {
                        path: original,
                        source,
                    });
                }
                moved.push((original, held));
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                restore_held(&moved);
                return Err(RebuildError::Inspect {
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
