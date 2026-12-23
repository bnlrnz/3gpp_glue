//! Shared, non-destructive helpers for legacy-state migrations.
//!
//! Legacy migration is a one-off, read-only operation on the source state:
//! source files and databases are opened read-only or copied, never modified.
//! Target writes are atomic per file (temporary sibling then rename) and
//! refuse to replace an existing target unless the caller explicitly allows
//! overwriting. SQLite databases are snapshotted with the online backup API so
//! a live legacy writer cannot leave a half-copied database.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Errors from shared migration helpers.
#[derive(Debug, Error)]
pub enum MigrateError {
    /// Filesystem access failed.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// A required source path does not exist.
    #[error("migration source not found: {path}")]
    SourceNotFound { path: PathBuf },

    /// A source path that must be a directory is not one.
    #[error("migration source is not a directory: {path}")]
    SourceNotDirectory { path: PathBuf },

    /// A source path or its contents are not safe to migrate.
    #[error("invalid migration source {path}: {reason}")]
    InvalidSource { path: PathBuf, reason: String },

    /// A target path already exists and overwrite was not requested.
    #[error("migration target already exists (use --overwrite to replace): {path}")]
    TargetConflict { path: PathBuf },

    /// A target path is a symlink, directory or otherwise unsafe.
    #[error("migration target path is not safe: {path}")]
    UnsafeTarget { path: PathBuf },

    /// SQLite returned an error.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The SQLite online backup API failed.
    #[error("SQLite backup at {path} failed: {source}")]
    SqliteBackup {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },

    /// SQLite integrity validation failed.
    #[error("SQLite integrity check failed for {path}: {detail}")]
    Integrity { path: PathBuf, detail: String },
}

/// Outcome of copying or snapshotting one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CopyStatus {
    /// The file was written to the target.
    Copied,
    /// A dry run would have written the file.
    WouldCopy,
    /// The target already held identical bytes; nothing was written.
    SkippedIdentical,
}

/// Result for one copied, planned or skipped file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyOutcome {
    pub status: CopyStatus,
    pub bytes: u64,
}

impl CopyOutcome {
    pub fn is_skipped(self) -> bool {
        self.status == CopyStatus::SkippedIdentical
    }
}

/// Accumulated file-copy totals for a migration report.
///
/// `planned` counts files that are being copied (or, in a dry run, would be
/// copied); `copied` counts files actually written; `skipped` counts identical
/// existing targets that were left untouched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyTotals {
    pub planned: u64,
    pub copied: u64,
    pub skipped: u64,
    pub planned_bytes: u64,
    pub copied_bytes: u64,
}

impl CopyTotals {
    /// Record one outcome.
    pub fn record(&mut self, outcome: CopyOutcome) {
        match outcome.status {
            CopyStatus::Copied => {
                self.planned += 1;
                self.copied += 1;
                self.planned_bytes = self.planned_bytes.saturating_add(outcome.bytes);
                self.copied_bytes = self.copied_bytes.saturating_add(outcome.bytes);
            }
            CopyStatus::WouldCopy => {
                self.planned += 1;
                self.planned_bytes = self.planned_bytes.saturating_add(outcome.bytes);
            }
            CopyStatus::SkippedIdentical => {
                self.skipped += 1;
            }
        }
    }

    /// Merge another totals object into this one.
    pub fn merge(&mut self, other: CopyTotals) {
        self.planned = self.planned.saturating_add(other.planned);
        self.copied = self.copied.saturating_add(other.copied);
        self.skipped = self.skipped.saturating_add(other.skipped);
        self.planned_bytes = self.planned_bytes.saturating_add(other.planned_bytes);
        self.copied_bytes = self.copied_bytes.saturating_add(other.copied_bytes);
    }
}

/// Verifies that `path` exists and is a directory.
pub fn require_source_dir(path: &Path, label: &str) -> Result<(), MigrateError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(MigrateError::SourceNotDirectory {
            path: path.to_path_buf(),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(MigrateError::SourceNotFound {
                path: path.to_path_buf(),
            })
        }
        Err(source) => Err(MigrateError::Io {
            path: path.to_path_buf(),
            source,
        })
        .map_err(|error| match error {
            MigrateError::Io { path, source } => MigrateError::InvalidSource {
                path,
                reason: format!("cannot inspect {label}: {source}"),
            },
            other => other,
        }),
    }
}

/// Rejects a source path that is a symlink, directory or other non-regular file.
pub fn require_source_file(path: &Path) -> Result<(), MigrateError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(MigrateError::SourceNotFound {
                path: path.to_path_buf(),
            })
        }
        Err(source) => {
            return Err(MigrateError::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(MigrateError::InvalidSource {
            path: path.to_path_buf(),
            reason: "source is a symlink".to_owned(),
        });
    }
    if !metadata.is_file() {
        return Err(MigrateError::InvalidSource {
            path: path.to_path_buf(),
            reason: "source is not a regular file".to_owned(),
        });
    }
    Ok(())
}

/// Returns true when `path` exists as a regular file (not a symlink).
pub fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn reject_unsafe_target(target: &Path) -> Result<bool, MigrateError> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(MigrateError::UnsafeTarget {
                    path: target.to_path_buf(),
                });
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(MigrateError::Io {
            path: target.to_path_buf(),
            source,
        }),
    }
}

fn io_at(path: &Path, source: io::Error) -> MigrateError {
    MigrateError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn ensure_parent(target: &Path) -> Result<(), MigrateError> {
    let Some(parent) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    fs::create_dir_all(parent).map_err(|source| io_at(parent, source))
}

fn create_temp_sibling(target: &Path, label: &str) -> Result<(PathBuf, File), MigrateError> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("migrate");
    for _ in 0..32 {
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            ".glue-migrate-{label}-{file_name}.{}.{sequence}.tmp",
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(io_at(&temp, source)),
        }
    }
    Err(MigrateError::Io {
        path: target.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary migration file",
        ),
    })
}

/// Streams a SHA-256 digest for a regular file as lowercase hexadecimal.
pub fn sha256_file(path: &Path) -> Result<String, MigrateError> {
    let mut file = File::open(path).map_err(|source| io_at(path, source))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| io_at(path, source))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Returns the file modification time as UTC, if available.
pub fn modified_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    let seconds = i64::try_from(duration.as_secs()).ok()?;
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
}

fn files_identical(source: &Path, target: &Path) -> Result<bool, MigrateError> {
    let source_meta = fs::metadata(source).map_err(|error| io_at(source, error))?;
    let target_meta = fs::metadata(target).map_err(|error| io_at(target, error))?;
    if source_meta.len() != target_meta.len() {
        return Ok(false);
    }
    if sha256_file(source)? != sha256_file(target)? {
        return Ok(false);
    }
    Ok(true)
}

/// Copies one regular source file to `target` atomically.
///
/// - Identical existing targets are skipped without writing.
/// - Conflicting existing targets fail unless `overwrite` is true.
/// - Existing symlink or directory targets always fail.
/// - `dry_run` validates the copy and reports [`CopyStatus::WouldCopy`] without
///   creating directories or files.
pub fn copy_file(
    source: &Path,
    target: &Path,
    overwrite: bool,
    dry_run: bool,
) -> Result<CopyOutcome, MigrateError> {
    require_source_file(source)?;
    let bytes = fs::metadata(source)
        .map_err(|error| io_at(source, error))?
        .len();
    let target_exists = reject_unsafe_target(target)?;
    if target_exists {
        if files_identical(source, target)? {
            return Ok(CopyOutcome {
                status: CopyStatus::SkippedIdentical,
                bytes,
            });
        }
        if !overwrite {
            return Err(MigrateError::TargetConflict {
                path: target.to_path_buf(),
            });
        }
    }
    if dry_run {
        return Ok(CopyOutcome {
            status: CopyStatus::WouldCopy,
            bytes,
        });
    }
    ensure_parent(target)?;
    let (temp, mut temp_file) = create_temp_sibling(target, "copy")?;
    let result = (|| -> Result<u64, MigrateError> {
        let mut source_file = File::open(source).map_err(|error| io_at(source, error))?;
        let copied =
            io::copy(&mut source_file, &mut temp_file).map_err(|error| io_at(&temp, error))?;
        temp_file.sync_all().map_err(|error| io_at(&temp, error))?;
        drop(temp_file);
        if let Ok(metadata) = fs::metadata(source) {
            fs::set_permissions(&temp, metadata.permissions())
                .map_err(|error| io_at(&temp, error))?;
        }
        fs::rename(&temp, target).map_err(|error| io_at(target, error))?;
        Ok(copied)
    })();
    match result {
        Ok(copied) => Ok(CopyOutcome {
            status: CopyStatus::Copied,
            bytes: copied,
        }),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// Runs SQLite's `PRAGMA integrity_check` against `path` read-only.
pub fn verify_sqlite_integrity(path: &Path) -> Result<(), MigrateError> {
    require_source_file(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(MigrateError::Sqlite)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let mut statement = conn.prepare("PRAGMA integrity_check")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut details = Vec::new();
    for row in rows {
        let detail = row?;
        if !detail.eq_ignore_ascii_case("ok") {
            details.push(detail);
        }
    }
    if details.is_empty() {
        Ok(())
    } else {
        Err(MigrateError::Integrity {
            path: path.to_path_buf(),
            detail: details.join("; "),
        })
    }
}

/// Result of snapshotting a SQLite database into the target state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotOutcome {
    pub status: CopyStatus,
    pub bytes: u64,
}

/// Copies a SQLite database using the online backup API.
///
/// The source is opened read-only; SQLite's backup API takes a consistent
/// snapshot even while a legacy writer keeps the source database open. The
/// snapshot is written to a temporary sibling, checked with
/// `PRAGMA integrity_check`, and only then renamed over `target`. Non-ok
/// integrity results or any error remove the temporary file and leave an
/// existing target untouched.
pub fn snapshot_sqlite(
    source: &Path,
    target: &Path,
    overwrite: bool,
    dry_run: bool,
) -> Result<SnapshotOutcome, MigrateError> {
    require_source_file(source)?;
    let source_bytes = fs::metadata(source)
        .map_err(|error| io_at(source, error))?
        .len();
    let target_exists = reject_unsafe_target(target)?;
    if target_exists {
        if dry_run && !overwrite {
            return Err(MigrateError::TargetConflict {
                path: target.to_path_buf(),
            });
        }
        if !overwrite {
            return Err(MigrateError::TargetConflict {
                path: target.to_path_buf(),
            });
        }
    }
    if dry_run {
        verify_sqlite_integrity(source)?;
        return Ok(SnapshotOutcome {
            status: CopyStatus::WouldCopy,
            bytes: source_bytes,
        });
    }
    ensure_parent(target)?;
    let (temp, _temp_file) = create_temp_sibling(target, "sqlite")?;
    drop(_temp_file);
    let result = (|| -> Result<u64, MigrateError> {
        let source_conn = Connection::open_with_flags(
            source,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(MigrateError::Sqlite)?;
        source_conn.busy_timeout(Duration::from_secs(5))?;
        let mut target_conn = Connection::open(&temp).map_err(MigrateError::Sqlite)?;
        {
            let backup = Backup::new(&source_conn, &mut target_conn).map_err(|source| {
                MigrateError::SqliteBackup {
                    path: temp.clone(),
                    source,
                }
            })?;
            backup
                .run_to_completion(100, Duration::from_millis(5), None)
                .map_err(|source| MigrateError::SqliteBackup {
                    path: temp.clone(),
                    source,
                })?;
        }
        drop(target_conn);
        drop(source_conn);
        verify_sqlite_integrity(&temp)?;
        let bytes = fs::metadata(&temp)
            .map_err(|error| io_at(&temp, error))?
            .len();
        fs::rename(&temp, target).map_err(|error| io_at(target, error))?;
        remove_sqlite_sidecars(&temp);
        Ok(bytes)
    })();
    match result {
        Ok(bytes) => Ok(SnapshotOutcome {
            status: CopyStatus::Copied,
            bytes,
        }),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            remove_sqlite_sidecars(&temp);
            Err(error)
        }
    }
}

fn remove_sqlite_sidecars(path: &Path) {
    let base = path.as_os_str().to_string_lossy();
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(format!("{base}{suffix}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn copy_file_refuses_conflict_skips_identical_and_honors_dry_run() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.bin");
        fs::write(&source, b"payload").unwrap();
        let target = dir.path().join("nested/target.bin");

        let planned = copy_file(&source, &target, false, true).unwrap();
        assert_eq!(planned.status, CopyStatus::WouldCopy);
        assert!(!target.exists());

        let copied = copy_file(&source, &target, false, false).unwrap();
        assert_eq!(copied.status, CopyStatus::Copied);
        assert_eq!(fs::read(&target).unwrap(), b"payload");

        let skipped = copy_file(&source, &target, false, false).unwrap();
        assert_eq!(skipped.status, CopyStatus::SkippedIdentical);

        fs::write(&source, b"changed").unwrap();
        let error = copy_file(&source, &target, false, false).unwrap_err();
        assert!(matches!(error, MigrateError::TargetConflict { .. }));
        let overwritten = copy_file(&source, &target, true, false).unwrap();
        assert_eq!(overwritten.status, CopyStatus::Copied);
        assert_eq!(fs::read(&target).unwrap(), b"changed");
    }

    #[test]
    fn copy_file_rejects_symlink_source_and_target() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("real");
        fs::write(&source, b"a").unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"b").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = dir.path().join("link");
            symlink(&source, &link).unwrap();
            assert!(matches!(
                copy_file(&link, &dir.path().join("out"), false, false),
                Err(MigrateError::InvalidSource { .. })
            ));
            let target_link = dir.path().join("target-link");
            symlink(&target, &target_link).unwrap();
            assert!(matches!(
                copy_file(&source, &target_link, true, false),
                Err(MigrateError::UnsafeTarget { .. })
            ));
        }
    }

    #[test]
    fn snapshot_sqlite_copies_wal_database_read_only_and_validates() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.db");
        let conn = Connection::open(&source).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT); \
             INSERT INTO items(name) VALUES ('alpha'), ('beta');",
        )
        .unwrap();
        let target = dir.path().join("out/target.db");
        let outcome = snapshot_sqlite(&source, &target, false, false).unwrap();
        assert_eq!(outcome.status, CopyStatus::Copied);
        let copied = Connection::open(&target).unwrap();
        let count: i64 = copied
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);

        let conflict = snapshot_sqlite(&source, &target, false, false).unwrap_err();
        assert!(matches!(conflict, MigrateError::TargetConflict { .. }));
        // The source database remains usable and untouched by the copy.
        conn.execute("INSERT INTO items(name) VALUES ('gamma')", [])
            .unwrap();
        let planned =
            snapshot_sqlite(&source, &dir.path().join("planned.db"), false, true).unwrap();
        assert_eq!(planned.status, CopyStatus::WouldCopy);
        assert!(!dir.path().join("planned.db").exists());
        // Backup WAL/shm sidecars of the temporary sibling must not leak into
        // the target directory after the snapshot is renamed into place.
        let leftovers: Vec<_> = fs::read_dir(dir.path().join("out"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".glue-migrate-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn snapshot_sqlite_rejects_corrupt_source_without_leaving_target() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("bad.db");
        fs::write(&source, b"not a sqlite database").unwrap();
        let target = dir.path().join("target.db");
        assert!(snapshot_sqlite(&source, &target, false, false).is_err());
        assert!(!target.exists());
    }
}
