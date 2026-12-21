//! Atomic file replacement and bounded file reads.
//!
//! `atomic_write` and its variants write a uniquely named temporary file in the
//! destination directory, sync it, then rename it over the destination and
//! best-effort fsync the parent directory on Unix. A failed write never leaves a
//! partial destination and removes its temporary file.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Errors from atomic writes and bounded reads.
#[derive(Debug, Error)]
pub enum FsError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("destination {path} is a directory")]
    DestinationIsDirectory { path: PathBuf },

    #[error("destination {path} has no file name")]
    InvalidDestination { path: PathBuf },

    #[error("file {path} exceeds the limit of {limit} bytes")]
    TooLarge { path: PathBuf, limit: usize },

    #[error("file {path} is not valid UTF-8: {source}")]
    InvalidUtf8 {
        path: PathBuf,
        #[source]
        source: std::string::FromUtf8Error,
    },
}

/// Atomically replaces `path` with `bytes`.
///
/// The parent directory must already exist. If `path` is an existing regular
/// file, its permissions are preserved on the replacement.
pub fn atomic_write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> Result<(), FsError> {
    atomic_write_impl(path.as_ref(), bytes.as_ref(), false, false)
}

/// Like [`atomic_write`], but creates missing parent directories first.
pub fn atomic_write_create_parents(
    path: impl AsRef<Path>,
    bytes: impl AsRef<[u8]>,
) -> Result<(), FsError> {
    atomic_write_impl(path.as_ref(), bytes.as_ref(), false, true)
}

/// Like [`atomic_write`], but always sets mode `0600` on Unix.
///
/// The parent directory must already exist.
pub fn atomic_write_private(
    path: impl AsRef<Path>,
    bytes: impl AsRef<[u8]>,
) -> Result<(), FsError> {
    atomic_write_impl(path.as_ref(), bytes.as_ref(), true, false)
}

/// Reads a UTF-8 file, failing if it is larger than `max_bytes`.
pub fn read_to_string_limited(path: impl AsRef<Path>, max_bytes: usize) -> Result<String, FsError> {
    let path = path.as_ref();
    let file = File::open(path).map_err(|source| FsError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let read_limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    file.take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|source| FsError::Io {
            path: path.to_path_buf(),
            source,
        })?;

    if bytes.len() > max_bytes {
        return Err(FsError::TooLarge {
            path: path.to_path_buf(),
            limit: max_bytes,
        });
    }

    String::from_utf8(bytes).map_err(|source| FsError::InvalidUtf8 {
        path: path.to_path_buf(),
        source,
    })
}

fn atomic_write_impl(
    path: &Path,
    bytes: &[u8],
    private: bool,
    create_parents: bool,
) -> Result<(), FsError> {
    let file_name = path
        .file_name()
        .ok_or_else(|| FsError::InvalidDestination {
            path: path.to_path_buf(),
        })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    if create_parents {
        fs::create_dir_all(parent).map_err(|source| FsError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let existing_permissions = match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Err(FsError::DestinationIsDirectory {
                    path: path.to_path_buf(),
                });
            }
            Some(metadata.permissions())
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(FsError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let (temp_path, mut file) = create_temp_file(parent, file_name)?;
    let mut guard = TempGuard {
        path: temp_path.clone(),
        keep: false,
    };

    let write_result = write_temp(
        &temp_path,
        &mut file,
        bytes,
        private,
        existing_permissions.as_ref(),
    );
    drop(file);
    if let Err(source) = write_result {
        return Err(FsError::Io {
            path: temp_path,
            source,
        });
    }

    fs::rename(&temp_path, path).map_err(|source| FsError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    guard.keep = true;
    sync_parent_dir(parent);
    Ok(())
}

fn create_temp_file(
    parent: &Path,
    file_name: &std::ffi::OsStr,
) -> Result<(PathBuf, File), FsError> {
    const MAX_ATTEMPTS: usize = 32;
    for _ in 0..MAX_ATTEMPTS {
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let mut temp_name = OsString::from(".");
        temp_name.push(file_name);
        temp_name.push(format!(".tmp.{}.{sequence}.{nanos}", std::process::id()));
        let temp_path = parent.join(temp_name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(FsError::Io {
                    path: temp_path,
                    source,
                });
            }
        }
    }

    Err(FsError::Io {
        path: parent.join(file_name),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary file name",
        ),
    })
}

fn write_temp(
    temp_path: &Path,
    file: &mut File,
    bytes: &[u8],
    private: bool,
    existing_permissions: Option<&Permissions>,
) -> std::io::Result<()> {
    apply_permissions(temp_path, private, existing_permissions)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(unix)]
fn apply_permissions(
    path: &Path,
    private: bool,
    existing_permissions: Option<&Permissions>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if private {
        fs::set_permissions(path, Permissions::from_mode(0o600))
    } else if let Some(permissions) = existing_permissions {
        fs::set_permissions(path, permissions.clone())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
fn apply_permissions(
    _path: &Path,
    _private: bool,
    _existing_permissions: Option<&Permissions>,
) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) {
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) {}

struct TempGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}
