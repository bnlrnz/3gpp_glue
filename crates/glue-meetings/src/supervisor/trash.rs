//! Supervisor session trash and double-confirmed purge primitives (S7-07).
//!
//! This module implements the filesystem half of session deletion while the
//! registry ([`supervisor::registry`]) owns the durable state transitions and
//! audit events.
//!
//! # Trash flow
//!
//! [`trash_session`] validates an active session, verifies that its portable
//! folder is a real directory contained below the sessions root (no symlink
//! components or escapes), optionally invokes a caller-supplied stop hook, and
//! atomically renames the folder to a timestamped entry below the trash root:
//!
//! ```text
//! <trash-root>/<sanitized-session-id>-<UTC YYYYMMDDTHHMMSSZ>[-<n>]
//! ```
//!
//! A collision with an existing entry (or a second trash operation within the
//! same second after a purge/recreate) appends `-1`, `-2`, ... up to
//! [`MAX_TRASH_NAME_ATTEMPTS`]. The trash root is created if missing; a
//! symlink or non-directory root is rejected.
//!
//! The rename requires the sessions and trash roots to live on the same
//! filesystem. Cross-device moves fail with [`TrashError::CrossDevice`] before
//! the registry is changed; no copy/delete fallback is performed, so the
//! folder and registry row remain untouched on failure. Missing folders fail
//! with [`TrashError::FolderMissing`] and leave the session active.
//!
//! After the move succeeds, the registry transition records the trashed state,
//! trash path, timestamp, stopped desired state and cleared process/backoff
//! fields, and appends `session.trashed`. If the registry update fails, the
//! folder is moved back to its original path on a best-effort basis and the
//! error reports whether rollback succeeded ([`RollbackOutcome`]). If rollback
//! itself fails the folder stays at the reported trash path while the registry
//! row remains active; the caller must reconcile that exceptional state.
//!
//! # Purge flow
//!
//! Purge requires two separate operator actions: the session must already be
//! trashed, and the caller must pass a [`PurgeConfirmation`] whose value
//! exactly equals the session's public slug (no trimming, case folding or
//! alias). [`confirm_purge`] validates this without mutating anything and
//! returns [`TrashError::ConfirmationMismatch`] on a mismatch. Active sessions
//! are rejected with [`TrashError::NotTrashed`] and must be trashed first.
//!
//! The trash path is verified to be lexically and canonically contained below
//! the trash root. Intermediate symlinks, a symlink trash target, non-directory
//! targets and special files (sockets, FIFOs, devices) are rejected without
//! following them. Symlinks *inside* a real trash folder are unlinked as links
//! only; their targets are never touched. Regular files and directories are
//! removed recursively with bounded depth and entry counts. If the trash
//! folder (or trash root) is already missing, purge still succeeds with a
//! [`PurgeWarning::TrashFolderMissing`] warning so a trashed row can be cleaned
//! up after manual filesystem cleanup.
//!
//! The folder is removed *before* the registry row is purged. A folder
//! deletion failure leaves the registry row trashed (retryable; a partially
//! removed folder is removed on the next purge). If the registry purge fails
//! after the folder is gone, the row stays trashed with a missing folder and
//! the error reports `folder_removed = true`; a retry succeeds with the
//! missing-folder warning. Successful registry purge removes the row and
//! cascades its credential hash and appends `session.purged`.
//!
//! Trash and purge only ever touch paths below the configured sessions and
//! trash roots. Central mail stores, mail source directories, exports or any
//! sibling data are never inspected or deleted. No shell command is spawned
//! and no unsafe filesystem operation is used.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::config::MeetingsPaths;
use glue_core::paths as core_paths;
use thiserror::Error;

use super::models::{validate_path_text, SessionRecord, SessionState};
use super::registry::{RegistryError, SupervisorRegistry};

/// Chrono format used for the UTC timestamp suffix in trash folder names.
pub const TRASH_TIMESTAMP_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// Maximum bytes kept from a sanitized session-id component in trash names.
pub const MAX_TRASH_COMPONENT_LEN: usize = 64;

/// Maximum collision suffix attempts when allocating a trash destination.
pub const MAX_TRASH_NAME_ATTEMPTS: usize = 1_000;

/// Maximum directory nesting traversed while deleting a trash folder.
pub const MAX_PURGE_DEPTH: usize = 64;

/// Maximum files, directories and symlinks removed in one purge.
pub const MAX_PURGE_ENTRIES: usize = 100_000;

/// Stop hook invoked after validation and before the folder is moved.
///
/// S7-06 lifecycle code uses this seam to stop a running session process. Any
/// error returned by the hook aborts the trash operation before any filesystem
/// move or registry mutation.
pub type StopHook<'a> = dyn FnMut(&SessionRecord) -> Result<(), TrashError> + 'a;

/// Paths involved in a trash operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashLayout {
    pub sessions_root: PathBuf,
    pub trash_root: PathBuf,
    pub original_path: PathBuf,
    pub trash_path: PathBuf,
}

/// Handle over the sessions root and trash root used for trash and purge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashStore {
    sessions_root: PathBuf,
    trash_root: PathBuf,
}

impl TrashStore {
    /// Creates a store over explicit absolute sessions and trash roots.
    ///
    /// Roots must be absolute, normalized paths that are distinct and do not
    /// contain each other. No filesystem changes are made here.
    pub fn new(
        sessions_root: impl Into<PathBuf>,
        trash_root: impl Into<PathBuf>,
    ) -> Result<Self, TrashError> {
        let store = Self {
            sessions_root: sessions_root.into(),
            trash_root: trash_root.into(),
        };
        validate_root_pair(&store)?;
        Ok(store)
    }

    /// Creates a store from resolved [`MeetingsPaths`].
    pub fn from_paths(paths: &MeetingsPaths) -> Result<Self, TrashError> {
        Self::new(paths.sessions_dir.clone(), paths.trash_dir.clone())
    }

    /// Configured sessions root.
    pub fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    /// Configured trash root.
    pub fn trash_root(&self) -> &Path {
        &self.trash_root
    }

    /// Base (non-collision-resolved) trash path for a session and timestamp.
    ///
    /// The folder name is `<sanitized-session-id>-<UTC timestamp>`. Actual
    /// trash operations append a numeric suffix when this path already exists.
    pub fn trash_path_for(&self, session_id: &str, now: DateTime<Utc>) -> PathBuf {
        self.trash_root.join(format!(
            "{}-{}",
            sanitize_trash_component(session_id),
            format_trash_timestamp(now)
        ))
    }

    /// Computes the base trash layout for a session without touching disk.
    pub fn layout(&self, record: &SessionRecord, now: DateTime<Utc>) -> TrashLayout {
        TrashLayout {
            sessions_root: self.sessions_root.clone(),
            trash_root: self.trash_root.clone(),
            original_path: record.folder_path.clone(),
            trash_path: self.trash_path_for(&record.id, now),
        }
    }

    /// Creates the trash root if missing and verifies it is a real directory.
    pub fn ensure_trash_root(&self) -> Result<(), TrashError> {
        validate_root_pair(self)?;
        ensure_directory_root(&self.trash_root, "trash_root", true)?;
        Ok(())
    }
}

/// Outcome of the best-effort rollback move after a registry failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackOutcome {
    /// The folder was moved back to its original path.
    Restored,
    /// Moving the folder back failed; it remains at the reported trash path.
    Failed { path: PathBuf, error: String },
}

impl fmt::Display for RollbackOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Restored => formatter.write_str("folder restored to original path"),
            Self::Failed { path, error } => {
                write!(formatter, "rollback to {} failed: {error}", path.display())
            }
        }
    }
}

/// Typed errors from supervisor trash and purge operations.
#[derive(Debug, Error)]
pub enum TrashError {
    #[error("invalid {field} {path}: {reason}")]
    InvalidPath {
        field: &'static str,
        path: PathBuf,
        reason: String,
    },

    #[error("failed to {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("{field} {path} is a symlink")]
    RootSymlink { field: &'static str, path: PathBuf },

    #[error("{field} {path} is not a directory")]
    RootNotDirectory { field: &'static str, path: PathBuf },

    #[error(transparent)]
    Registry(#[from] RegistryError),

    #[error("session {0} not found")]
    SessionNotFound(String),

    #[error("session {id} is already trashed")]
    AlreadyTrashed { id: String },

    #[error("session {id} must be trashed before purge (state is {state}); delete it first")]
    NotTrashed { id: String, state: SessionState },

    #[error("session {id} has no trash path recorded")]
    MissingTrashPath { id: String },

    #[error("stop hook failed for session {session_id}: {message}")]
    StopHookFailed { session_id: String, message: String },

    #[error("session folder {path} does not exist")]
    FolderMissing { path: PathBuf },

    #[error("session folder {path} is not a directory")]
    FolderNotDirectory { path: PathBuf },

    #[error("path {path} is a symlink")]
    SymlinkPath { path: PathBuf },

    #[error(
        "cannot move session folder across filesystems from {original_path} to {trash_path}; \
         the trash root must be on the same filesystem as the sessions root"
    )]
    CrossDevice {
        original_path: PathBuf,
        trash_path: PathBuf,
    },

    #[error("failed to move session folder from {from} to {to}: {source}")]
    MoveFailed {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(
        "registry update failed after moving session folder from {original_path} to {trash_path}: \
         {source}; {rollback}"
    )]
    RegistryUpdateFailed {
        #[source]
        source: Box<RegistryError>,
        original_path: PathBuf,
        trash_path: PathBuf,
        rollback: RollbackOutcome,
    },

    #[error(
        "registry purge failed after removing trash folder {trash_path} \
         (folder_removed={folder_removed}): {source}"
    )]
    RegistryPurgeFailed {
        #[source]
        source: Box<RegistryError>,
        trash_path: PathBuf,
        folder_removed: bool,
    },

    #[error("could not allocate a unique trash path for session {session_id} under {trash_root}")]
    TrashNameExhausted {
        session_id: String,
        trash_root: PathBuf,
    },

    #[error("purge confirmation does not match session slug {expected_slug:?}")]
    ConfirmationMismatch { expected_slug: String },

    #[error("trash path {path} is not a directory")]
    TrashPathNotDirectory { path: PathBuf },

    #[error("refusing to delete special file {path} inside trash folder")]
    SpecialFile { path: PathBuf },

    #[error("trash folder nesting exceeds maximum depth {limit} at {path}")]
    PurgeDepthExceeded { path: PathBuf, limit: usize },

    #[error("trash folder exceeds maximum entry count {limit}")]
    PurgeEntryLimitExceeded { limit: usize },
}

/// Explicit second confirmation required to purge a trashed session.
///
/// The only accepted value is the session's exact public slug. Construction
/// does not validate; validation happens in [`confirm_purge`] or
/// [`purge_session`] against the persisted session record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeConfirmation(String);

impl PurgeConfirmation {
    /// Wraps a raw operator-supplied confirmation string verbatim.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Builds the exact confirmation value for a session (its public slug).
    pub fn for_session(session: &SessionRecord) -> Self {
        Self(session.slug.clone())
    }

    /// Returns the raw confirmation string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for PurgeConfirmation {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for PurgeConfirmation {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for PurgeConfirmation {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Display for PurgeConfirmation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Validates that `confirmation` exactly names `session` (its public slug).
///
/// This performs no filesystem, registry or event mutation, so callers can
/// validate operator input before displaying a final confirmation step.
pub fn confirm_purge(
    session: &SessionRecord,
    confirmation: &PurgeConfirmation,
) -> Result<(), TrashError> {
    if confirmation.as_str() == session.slug {
        Ok(())
    } else {
        Err(TrashError::ConfirmationMismatch {
            expected_slug: session.slug.clone(),
        })
    }
}

/// Result of a successful trash operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashResult {
    /// Updated registry row in the `trashed` state.
    pub record: SessionRecord,
    /// Original session folder path (now absent).
    pub original_path: PathBuf,
    /// Actual timestamped trash destination.
    pub trash_path: PathBuf,
    /// Whether a stop hook was supplied and completed successfully.
    pub stop_hook_called: bool,
}

/// Non-fatal warning emitted by a successful purge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeWarning {
    /// The recorded trash folder was already missing; purge continued.
    TrashFolderMissing { path: PathBuf },
}

impl fmt::Display for PurgeWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TrashFolderMissing { path } => {
                write!(
                    formatter,
                    "trash folder {} was already missing",
                    path.display()
                )
            }
        }
    }
}

/// Counts of entries removed from the trash folder during purge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PurgeCounts {
    pub files: usize,
    pub directories: usize,
    pub symlinks: usize,
}

/// Result of a successful purge operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeResult {
    /// Registry row returned by the purge transition.
    pub record: SessionRecord,
    /// Caller-supplied operation timestamp.
    pub purged_at: DateTime<Utc>,
    /// Trash path recorded on the session and removed (or found missing).
    pub trash_path: PathBuf,
    /// Whether the trash folder existed and was removed.
    pub folder_removed: bool,
    /// Removed entry counts.
    pub counts: PurgeCounts,
    /// Non-fatal warnings.
    pub warnings: Vec<PurgeWarning>,
}

/// Trashes a session: optional stop hook, folder move, registry transition.
///
/// See the module documentation for ordering, failure and rollback semantics.
pub fn trash_session(
    registry: &SupervisorRegistry,
    store: &TrashStore,
    session_id: &str,
    now: DateTime<Utc>,
    stop_hook: Option<&mut StopHook<'_>>,
) -> Result<TrashResult, TrashError> {
    validate_root_pair(store)?;

    let record = registry
        .get_session(session_id)?
        .ok_or_else(|| TrashError::SessionNotFound(session_id.to_owned()))?;
    if record.is_trashed() {
        return Err(TrashError::AlreadyTrashed { id: record.id });
    }

    inspect_session_folder(store, &record.folder_path)?;
    ensure_directory_root(&store.trash_root, "trash_root", true)?;

    let stop_hook_called = stop_hook.is_some();
    if let Some(hook) = stop_hook {
        hook(&record)?;
    }

    let trash_path = allocate_trash_path(store, &record.id, now)?;
    match fs::rename(&record.folder_path, &trash_path) {
        Ok(()) => {}
        Err(source) if is_cross_device(&source) => {
            return Err(TrashError::CrossDevice {
                original_path: record.folder_path,
                trash_path,
            });
        }
        Err(source) => {
            return Err(TrashError::MoveFailed {
                from: record.folder_path,
                to: trash_path,
                source,
            });
        }
    }

    match registry.trash_session(&record.id, &trash_path, now) {
        Ok(updated) => Ok(TrashResult {
            record: updated,
            original_path: record.folder_path,
            trash_path,
            stop_hook_called,
        }),
        Err(source) => {
            let rollback = match fs::rename(&trash_path, &record.folder_path) {
                Ok(()) => RollbackOutcome::Restored,
                Err(error) => RollbackOutcome::Failed {
                    path: record.folder_path.clone(),
                    error: error.to_string(),
                },
            };
            Err(TrashError::RegistryUpdateFailed {
                source: Box::new(source),
                original_path: record.folder_path,
                trash_path,
                rollback,
            })
        }
    }
}

/// Permanently purges a trashed session after exact double confirmation.
///
/// The confirmation must exactly equal the session slug. The trash folder is
/// deleted recursively without following symlinks, then the registry row,
/// credential hash and events are updated through the registry purge
/// transition. See the module documentation for failure and missing-folder
/// semantics.
pub fn purge_session(
    registry: &SupervisorRegistry,
    store: &TrashStore,
    session_id: &str,
    confirmation: &PurgeConfirmation,
    now: DateTime<Utc>,
) -> Result<PurgeResult, TrashError> {
    validate_root_pair(store)?;

    let record = registry
        .get_session(session_id)?
        .ok_or_else(|| TrashError::SessionNotFound(session_id.to_owned()))?;
    if !record.is_trashed() {
        return Err(TrashError::NotTrashed {
            id: record.id,
            state: record.state,
        });
    }
    confirm_purge(&record, confirmation)?;

    let trash_path = record
        .trash_path
        .clone()
        .ok_or_else(|| TrashError::MissingTrashPath {
            id: record.id.clone(),
        })?;
    validate_contained_path(&store.trash_root, &trash_path, "trash_path")?;

    let mut warnings = Vec::new();
    let mut counts = PurgeCounts::default();
    let folder_removed = match inspect_trash_target(store, &trash_path)? {
        DirState::Missing => {
            warnings.push(PurgeWarning::TrashFolderMissing {
                path: trash_path.clone(),
            });
            false
        }
        DirState::Directory => {
            delete_trash_tree(&trash_path, &mut counts)?;
            true
        }
        DirState::NotDirectory => {
            return Err(TrashError::TrashPathNotDirectory { path: trash_path });
        }
    };

    let purged = match registry.purge_session(session_id) {
        Ok(record) => record,
        Err(source) => {
            return Err(TrashError::RegistryPurgeFailed {
                source: Box::new(source),
                trash_path,
                folder_removed,
            });
        }
    };

    Ok(PurgeResult {
        record: purged,
        purged_at: now,
        trash_path,
        folder_removed,
        counts,
        warnings,
    })
}

/// Lists all trashed sessions in registry order (`created_at`, then `id`).
pub fn list_trashed(registry: &SupervisorRegistry) -> Result<Vec<SessionRecord>, TrashError> {
    let mut sessions = registry.list_sessions(true)?;
    sessions.retain(SessionRecord::is_trashed);
    Ok(sessions)
}

/// Alias for [`list_trashed`] for purge administration views.
pub fn purge_candidates(registry: &SupervisorRegistry) -> Result<Vec<SessionRecord>, TrashError> {
    list_trashed(registry)
}

/// Formats a UTC timestamp for use in a trash folder name.
pub fn format_trash_timestamp(now: DateTime<Utc>) -> String {
    now.format(TRASH_TIMESTAMP_FORMAT).to_string()
}

/// Sanitizes a session id into a single safe path component.
///
/// ASCII alphanumerics, `-` and `_` are kept; other characters become `_`.
/// The result is bounded to [`MAX_TRASH_COMPONENT_LEN`] bytes, has no leading
/// or trailing separators, and falls back to `session` when empty.
pub fn sanitize_trash_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_TRASH_COMPONENT_LEN));
    for ch in raw.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            ch
        } else {
            '_'
        };
        if out.len() + mapped.len_utf8() > MAX_TRASH_COMPONENT_LEN {
            break;
        }
        out.push(mapped);
    }
    let trimmed = out.trim_matches(|ch| ch == '_' || ch == '-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.to_owned()
    }
}

enum DirState {
    Directory,
    Missing,
    NotDirectory,
}

fn validate_root_pair(store: &TrashStore) -> Result<(), TrashError> {
    validate_root_path("sessions_root", &store.sessions_root)?;
    validate_root_path("trash_root", &store.trash_root)?;
    if store.sessions_root == store.trash_root {
        return Err(TrashError::InvalidPath {
            field: "trash_root",
            path: store.trash_root.clone(),
            reason: "must differ from the sessions root".to_owned(),
        });
    }
    if core_paths::ensure_under(&store.sessions_root, &store.trash_root).is_ok() {
        return Err(TrashError::InvalidPath {
            field: "trash_root",
            path: store.trash_root.clone(),
            reason: "must not be inside the sessions root".to_owned(),
        });
    }
    if core_paths::ensure_under(&store.trash_root, &store.sessions_root).is_ok() {
        return Err(TrashError::InvalidPath {
            field: "sessions_root",
            path: store.sessions_root.clone(),
            reason: "must not be inside the trash root".to_owned(),
        });
    }
    Ok(())
}

fn validate_root_path(field: &'static str, path: &Path) -> Result<(), TrashError> {
    validate_path_text(field, path)
        .map(|_| ())
        .map_err(|error| TrashError::InvalidPath {
            field,
            path: path.to_path_buf(),
            reason: error.to_string(),
        })
}

fn validate_contained_path(
    root: &Path,
    path: &Path,
    field: &'static str,
) -> Result<(), TrashError> {
    validate_root_path(field, path)?;
    let contained =
        core_paths::ensure_under(root, path).map_err(|error| TrashError::InvalidPath {
            field,
            path: path.to_path_buf(),
            reason: error.to_string(),
        })?;
    if contained == root {
        return Err(TrashError::InvalidPath {
            field,
            path: path.to_path_buf(),
            reason: "must be below the root".to_owned(),
        });
    }
    Ok(())
}

fn ensure_directory_root(
    root: &Path,
    field: &'static str,
    create: bool,
) -> Result<bool, TrashError> {
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(TrashError::RootSymlink {
                    field,
                    path: root.to_path_buf(),
                });
            }
            if !metadata.is_dir() {
                return Err(TrashError::RootNotDirectory {
                    field,
                    path: root.to_path_buf(),
                });
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(false);
            }
            fs::create_dir_all(root).map_err(|source| TrashError::Io {
                action: "create directory",
                path: root.to_path_buf(),
                source,
            })?;
            let metadata = fs::symlink_metadata(root).map_err(|source| TrashError::Io {
                action: "inspect",
                path: root.to_path_buf(),
                source,
            })?;
            if metadata.file_type().is_symlink() {
                return Err(TrashError::RootSymlink {
                    field,
                    path: root.to_path_buf(),
                });
            }
            if !metadata.is_dir() {
                return Err(TrashError::RootNotDirectory {
                    field,
                    path: root.to_path_buf(),
                });
            }
            Ok(true)
        }
        Err(source) => Err(TrashError::Io {
            action: "inspect",
            path: root.to_path_buf(),
            source,
        }),
    }
}

fn inspect_session_folder(store: &TrashStore, folder: &Path) -> Result<(), TrashError> {
    validate_contained_path(&store.sessions_root, folder, "folder_path")?;
    if !ensure_directory_root(&store.sessions_root, "sessions_root", false)? {
        return Err(TrashError::FolderMissing {
            path: folder.to_path_buf(),
        });
    }
    match inspect_relative_dirs(&store.sessions_root, folder)? {
        DirState::Directory => {
            verify_canonical_under(&store.sessions_root, folder, "folder_path")?;
            Ok(())
        }
        DirState::Missing => Err(TrashError::FolderMissing {
            path: folder.to_path_buf(),
        }),
        DirState::NotDirectory => Err(TrashError::FolderNotDirectory {
            path: folder.to_path_buf(),
        }),
    }
}

fn inspect_trash_target(store: &TrashStore, trash_path: &Path) -> Result<DirState, TrashError> {
    if !ensure_directory_root(&store.trash_root, "trash_root", false)? {
        return Ok(DirState::Missing);
    }
    match inspect_relative_dirs(&store.trash_root, trash_path)? {
        DirState::Directory => {
            verify_canonical_under(&store.trash_root, trash_path, "trash_path")?;
            Ok(DirState::Directory)
        }
        DirState::Missing => Ok(DirState::Missing),
        DirState::NotDirectory => Err(TrashError::TrashPathNotDirectory {
            path: trash_path.to_path_buf(),
        }),
    }
}

fn inspect_relative_dirs(root: &Path, path: &Path) -> Result<DirState, TrashError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| TrashError::InvalidPath {
            field: "path",
            path: path.to_path_buf(),
            reason: format!("is outside root {}", root.display()),
        })?;
    let mut names = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => names.push(name),
            _ => {
                return Err(TrashError::InvalidPath {
                    field: "path",
                    path: path.to_path_buf(),
                    reason: "must contain only normal path components below the root".to_owned(),
                });
            }
        }
    }
    if names.is_empty() {
        return Err(TrashError::InvalidPath {
            field: "path",
            path: path.to_path_buf(),
            reason: "must be below the root".to_owned(),
        });
    }

    let mut current = root.to_path_buf();
    for name in names {
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(TrashError::SymlinkPath { path: current });
                }
                if !metadata.is_dir() {
                    return Ok(DirState::NotDirectory);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(DirState::Missing);
            }
            Err(source) => {
                return Err(TrashError::Io {
                    action: "inspect",
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(DirState::Directory)
}

fn verify_canonical_under(root: &Path, path: &Path, field: &'static str) -> Result<(), TrashError> {
    let canonical_root = fs::canonicalize(root).map_err(|source| TrashError::Io {
        action: "canonicalize",
        path: root.to_path_buf(),
        source,
    })?;
    let canonical_path = fs::canonicalize(path).map_err(|source| TrashError::Io {
        action: "canonicalize",
        path: path.to_path_buf(),
        source,
    })?;
    if canonical_path == canonical_root || !canonical_path.starts_with(&canonical_root) {
        return Err(TrashError::InvalidPath {
            field,
            path: path.to_path_buf(),
            reason: "canonical path escapes its root".to_owned(),
        });
    }
    Ok(())
}

fn allocate_trash_path(
    store: &TrashStore,
    session_id: &str,
    now: DateTime<Utc>,
) -> Result<PathBuf, TrashError> {
    let base = store.trash_path_for(session_id, now);
    let base_name = base
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| TrashError::InvalidPath {
            field: "trash_path",
            path: base.clone(),
            reason: "trash path has no UTF-8 file name".to_owned(),
        })?
        .to_owned();

    for attempt in 0..MAX_TRASH_NAME_ATTEMPTS {
        let candidate = if attempt == 0 {
            base.clone()
        } else {
            store.trash_root.join(format!("{base_name}-{attempt}"))
        };
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Err(source) => {
                return Err(TrashError::Io {
                    action: "inspect trash destination",
                    path: candidate,
                    source,
                });
            }
        }
    }

    Err(TrashError::TrashNameExhausted {
        session_id: session_id.to_owned(),
        trash_root: store.trash_root.clone(),
    })
}

fn is_cross_device(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices
}

fn delete_trash_tree(path: &Path, counts: &mut PurgeCounts) -> Result<(), TrashError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| TrashError::Io {
        action: "inspect",
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(TrashError::SymlinkPath {
            path: path.to_path_buf(),
        });
    }
    if !metadata.is_dir() {
        return Err(TrashError::TrashPathNotDirectory {
            path: path.to_path_buf(),
        });
    }
    delete_dir_contents(path, 0, counts)?;
    fs::remove_dir(path).map_err(|source| TrashError::Io {
        action: "remove directory",
        path: path.to_path_buf(),
        source,
    })?;
    counts.directories = counts.directories.saturating_add(1);
    bump_entry_count(counts)?;
    Ok(())
}

fn delete_dir_contents(
    dir: &Path,
    depth: usize,
    counts: &mut PurgeCounts,
) -> Result<(), TrashError> {
    if depth >= MAX_PURGE_DEPTH {
        return Err(TrashError::PurgeDepthExceeded {
            path: dir.to_path_buf(),
            limit: MAX_PURGE_DEPTH,
        });
    }
    let entries = fs::read_dir(dir).map_err(|source| TrashError::Io {
        action: "read directory",
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| TrashError::Io {
            action: "read directory entry",
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|source| TrashError::Io {
            action: "inspect",
            path: path.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            fs::remove_file(&path).map_err(|source| TrashError::Io {
                action: "remove symlink",
                path: path.clone(),
                source,
            })?;
            counts.symlinks = counts.symlinks.saturating_add(1);
            bump_entry_count(counts)?;
        } else if metadata.is_dir() {
            delete_dir_contents(&path, depth + 1, counts)?;
            fs::remove_dir(&path).map_err(|source| TrashError::Io {
                action: "remove directory",
                path: path.clone(),
                source,
            })?;
            counts.directories = counts.directories.saturating_add(1);
            bump_entry_count(counts)?;
        } else if metadata.is_file() {
            fs::remove_file(&path).map_err(|source| TrashError::Io {
                action: "remove file",
                path: path.clone(),
                source,
            })?;
            counts.files = counts.files.saturating_add(1);
            bump_entry_count(counts)?;
        } else {
            return Err(TrashError::SpecialFile { path });
        }
    }
    Ok(())
}

fn bump_entry_count(counts: &PurgeCounts) -> Result<(), TrashError> {
    let total = counts
        .files
        .saturating_add(counts.directories)
        .saturating_add(counts.symlinks);
    if total > MAX_PURGE_ENTRIES {
        Err(TrashError::PurgeEntryLimitExceeded {
            limit: MAX_PURGE_ENTRIES,
        })
    } else {
        Ok(())
    }
}
