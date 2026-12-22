//! Portable meeting folder layout and atomic config writes (S6-02).
//!
//! Layout (legacy Mirko `meeting_folder.py`):
//!
//! ```text
//! <root>/
//!   meeting.json        mode 0600
//!   mirko.sqlite        embedded S6-03 migrations
//!   cache/blobs/
//!   cache/mirror/
//!   exports/
//!   imports/
//!   logs/
//! ```
//!
//! `MeetingFolder::create` validates the configuration before touching disk,
//! refuses a non-empty existing directory, creates the layout and database,
//! and atomically writes `meeting.json` with mode `0600` (Unix). On failure it
//! makes a best-effort cleanup of the files/directories it created in the
//! folder root.
//!
//! `MeetingFolder::open` requires an existing directory with `meeting.json`,
//! repairs missing layout directories, and opens/migrates `mirko.sqlite`. It
//! never rewrites `meeting.json`, so unknown keys and raw JSON stay intact.
//!
//! `MeetingFolder::update_config` validates the candidate first, merges typed
//! known fields into the existing raw `meeting.json` (preserving unknown keys
//! and unrelated fields), and atomically replaces the file with mode `0600`.
//! Validation or write failure leaves the previous file unchanged.
//!
//! Config and layout paths are checked for symlinks so a portable folder cannot
//! be redirected outside its root. No absolute folder paths are persisted in
//! `meeting.json`; relative `paths.*` values remain relative.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use glue_core::fs::{atomic_write_private, FsError};
use serde_json::Value;

use crate::config::{ConfigError, ConfigInput, LoadedConfig, MeetingConfig};
use crate::db::{open_mirko_db, open_mirko_db_read_only, MirkoDb, MirkoDbError, MIRKO_DB_FILENAME};
use crate::policy::SessionPolicy;

/// Portable config filename.
pub const CONFIG_FILENAME: &str = "meeting.json";
/// Portable database filename (matches [`MIRKO_DB_FILENAME`]).
pub const DATABASE_FILENAME: &str = MIRKO_DB_FILENAME;
/// Legacy layout directories relative to the meeting folder root.
pub const LAYOUT_DIRS: [&str; 5] = ["cache/blobs", "cache/mirror", "exports", "imports", "logs"];

/// Typed portable meeting folder errors.
#[derive(Debug, thiserror::Error)]
pub enum MeetingFolderError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Fs(#[from] FsError),

    #[error("meeting folder not found: {path}")]
    NotFound { path: PathBuf },

    #[error("not a directory: {path}")]
    NotADirectory { path: PathBuf },

    #[error("directory is not empty: {path}")]
    NotEmpty { path: PathBuf },

    #[error("missing meeting.json: {path}")]
    MissingConfig { path: PathBuf },

    #[error("refusing symlink at {path}")]
    Symlink { path: PathBuf },

    #[error("failed to {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// A portable meeting folder handle.
///
/// `Debug` delegates to the redacted [`LoadedConfig`] `Debug`, so literal
/// passwords never appear in debug output.
pub struct MeetingFolder {
    root: PathBuf,
    loaded: LoadedConfig,
}

impl fmt::Debug for MeetingFolder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MeetingFolder")
            .field("root", &self.root)
            .field("loaded", &self.loaded)
            .finish()
    }
}

impl MeetingFolder {
    /// Create a new portable meeting folder at `root`.
    ///
    /// The configuration is validated before any disk changes. A non-empty
    /// existing directory is rejected; an existing empty directory is allowed.
    pub fn create(
        root: impl AsRef<Path>,
        config: impl ConfigInput,
    ) -> Result<Self, MeetingFolderError> {
        let root = root.as_ref().to_path_buf();
        let validated = config.to_meeting_config()?;
        let persisted = config.to_persisted_json(&validated);
        let payload = pretty_payload(&persisted)?;

        let root_existed = match fs::metadata(&root) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(MeetingFolderError::NotADirectory { path: root });
                }
                let mut entries = fs::read_dir(&root).map_err(|source| MeetingFolderError::Io {
                    action: "read directory",
                    path: root.clone(),
                    source,
                })?;
                if entries.next().is_some() {
                    return Err(MeetingFolderError::NotEmpty { path: root });
                }
                true
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(MeetingFolderError::Io {
                    action: "inspect folder",
                    path: root,
                    source,
                });
            }
        };

        if !root_existed {
            fs::create_dir_all(&root).map_err(|source| MeetingFolderError::Io {
                action: "create folder",
                path: root.clone(),
                source,
            })?;
        }

        let result = (|| -> Result<Self, MeetingFolderError> {
            ensure_layout(&root)?;
            let config_path = root.join(CONFIG_FILENAME);
            reject_symlink(&config_path)?;
            atomic_write_private(&config_path, payload.as_bytes())?;
            let db_path = root.join(DATABASE_FILENAME);
            reject_symlink(&db_path)?;
            open_mirko_db(&db_path)?;
            let loaded = MeetingConfig::load_path(&config_path)?;
            Ok(Self {
                root: root.clone(),
                loaded,
            })
        })();

        match result {
            Ok(folder) => Ok(folder),
            Err(error) => {
                cleanup_partial_create(&root, root_existed);
                Err(error)
            }
        }
    }

    /// Open an existing portable meeting folder.
    ///
    /// Repairs missing layout directories and creates/migrates `mirko.sqlite`,
    /// but never rewrites `meeting.json`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, MeetingFolderError> {
        let root = root.as_ref().to_path_buf();
        match fs::metadata(&root) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(MeetingFolderError::NotADirectory { path: root });
                }
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(MeetingFolderError::NotFound { path: root });
            }
            Err(source) => {
                return Err(MeetingFolderError::Io {
                    action: "inspect folder",
                    path: root,
                    source,
                });
            }
        }

        let config_path = root.join(CONFIG_FILENAME);
        reject_symlink(&config_path)?;
        match fs::metadata(&config_path) {
            Ok(metadata) if metadata.is_file() => {}
            _ => return Err(MeetingFolderError::MissingConfig { path: root }),
        }
        let loaded = MeetingConfig::load_path(&config_path)?;
        ensure_layout(&root)?;
        let db_path = root.join(DATABASE_FILENAME);
        reject_symlink(&db_path)?;
        open_mirko_db(&db_path)?;
        Ok(Self { root, loaded })
    }

    /// Folder root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `meeting.json` path.
    pub fn config_path(&self) -> PathBuf {
        self.root.join(CONFIG_FILENAME)
    }

    /// `mirko.sqlite` path.
    pub fn db_path(&self) -> PathBuf {
        self.root.join(DATABASE_FILENAME)
    }

    /// Alias for [`Self::db_path`].
    pub fn database_path(&self) -> PathBuf {
        self.db_path()
    }

    /// `cache/` path.
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// `cache/blobs/` path.
    pub fn blobs_dir(&self) -> PathBuf {
        self.cache_dir().join("blobs")
    }

    /// `cache/mirror/` path.
    pub fn mirror_dir(&self) -> PathBuf {
        self.cache_dir().join("mirror")
    }

    /// `exports/` path.
    pub fn exports_dir(&self) -> PathBuf {
        self.root.join("exports")
    }

    /// `imports/` path.
    pub fn imports_dir(&self) -> PathBuf {
        self.root.join("imports")
    }

    /// `logs/` path.
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Loaded configuration and raw JSON snapshot from open/create/update.
    pub fn loaded(&self) -> &LoadedConfig {
        &self.loaded
    }

    /// Typed configuration snapshot.
    pub fn config(&self) -> &MeetingConfig {
        &self.loaded.config
    }

    /// Raw JSON value as read from disk (preserves unknown keys).
    pub fn raw_value(&self) -> &Value {
        &self.loaded.raw_value
    }

    /// Validation warnings from the last load.
    pub fn warnings(&self) -> &[String] {
        &self.loaded.warnings
    }

    /// Effective session policy for this folder's configuration.
    pub fn policy(&self) -> Result<SessionPolicy, ConfigError> {
        self.loaded.policy()
    }

    /// Open or create/migrate `mirko.sqlite`.
    pub fn open_db(&self) -> Result<MirkoDb, MeetingFolderError> {
        let path = self.db_path();
        reject_symlink(&path)?;
        Ok(open_mirko_db(path)?)
    }

    /// Open a read-only connection to the current-schema `mirko.sqlite`.
    pub fn open_db_read_only(&self) -> Result<rusqlite::Connection, MeetingFolderError> {
        let path = self.db_path();
        reject_symlink(&path)?;
        Ok(open_mirko_db_read_only(path)?)
    }

    /// Read and validate `meeting.json` from disk without mutating this handle.
    pub fn load_config(&self) -> Result<LoadedConfig, MeetingFolderError> {
        let path = self.config_path();
        reject_symlink(&path)?;
        Ok(MeetingConfig::load_path(path)?)
    }

    /// Reload `meeting.json` from disk into this handle.
    pub fn reload(&mut self) -> Result<(), MeetingFolderError> {
        self.loaded = self.load_config()?;
        Ok(())
    }

    /// Validate `input`, merge typed known fields into the existing raw
    /// `meeting.json` (preserving unknown keys), and atomically replace the
    /// file with mode `0600`.
    ///
    /// On any validation or write error the existing file is left unchanged.
    /// The returned [`LoadedConfig`] is the newly persisted document; call
    /// [`Self::reload`] to refresh this handle's cached snapshot.
    pub fn update_config(
        &self,
        input: impl ConfigInput,
    ) -> Result<LoadedConfig, MeetingFolderError> {
        let candidate = input.to_meeting_config()?;
        let config_path = self.config_path();
        reject_symlink(&config_path)?;
        let existing = MeetingConfig::load_path(&config_path)?;
        let merged = crate::config::merge_config_json(&existing.raw_value, &candidate);
        let validated = MeetingConfig::from_json_value(&merged)?;
        let payload = validated.to_json_string()?;
        reject_symlink(&config_path)?;
        atomic_write_private(&config_path, payload.as_bytes())?;
        Ok(validated)
    }

    /// Like [`Self::update_config`], then refresh the handle's cached snapshot.
    pub fn update_config_and_reload(
        &mut self,
        input: impl ConfigInput,
    ) -> Result<(), MeetingFolderError> {
        let loaded = self.update_config(input)?;
        self.loaded = loaded;
        Ok(())
    }
}

fn pretty_payload(value: &Value) -> Result<String, ConfigError> {
    let mut text = serde_json::to_string_pretty(value).map_err(|error| {
        ConfigError::single("", format!("cannot serialize configuration: {error}"))
    })?;
    text.push('\n');
    Ok(text)
}

fn reject_symlink(path: &Path) -> Result<(), MeetingFolderError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(MeetingFolderError::Symlink {
            path: path.to_path_buf(),
        }),
        Ok(_) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(MeetingFolderError::Io {
            action: "inspect",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn ensure_layout(root: &Path) -> Result<(), MeetingFolderError> {
    for relative in LAYOUT_DIRS {
        ensure_dir_chain(root, relative)?;
    }
    Ok(())
}

fn ensure_dir_chain(root: &Path, relative: &str) -> Result<(), MeetingFolderError> {
    let mut current = root.to_path_buf();
    for component in relative.split('/') {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(MeetingFolderError::Symlink { path: current });
                }
                if !metadata.is_dir() {
                    return Err(MeetingFolderError::NotADirectory { path: current });
                }
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| MeetingFolderError::Io {
                    action: "create directory",
                    path: current.clone(),
                    source,
                })?;
            }
            Err(source) => {
                return Err(MeetingFolderError::Io {
                    action: "inspect directory",
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(())
}

fn cleanup_partial_create(root: &Path, root_existed: bool) {
    if !root_existed {
        let _ = fs::remove_dir_all(root);
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => {
                let _ = fs::remove_dir_all(path);
            }
            _ => {
                let _ = fs::remove_file(path);
            }
        }
    }
}
