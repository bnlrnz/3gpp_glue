//! Migration of legacy Mirko meeting folders into supervisor-managed
//! sessions.
//!
//! Each source folder is copied read-only into `<sessions_dir>/<session-id>`:
//! regular files are copied atomically (preserving modes) and the legacy
//! `mirko.sqlite` is snapshotted with SQLite's online backup API (so WAL/shm
//! sidecars are not copied). The copied folder is opened through
//! [`MeetingFolder::open`] (which applies embedded Mirko migrations on the
//! target copy), legacy `mail` settings are migrated into the central mail
//! store while preserving `meeting.json`'s legacy block, and a supervisor
//! registry row is created with a fresh one-time password. Legacy folders and
//! the legacy database are never modified.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::{Config, Role};
use glue_core::migrate::{
    copy_file, require_source_dir, require_source_file, snapshot_sqlite, CopyStatus, CopyTotals,
    MigrateError, SnapshotOutcome,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{ConfigError, LoadedConfig, MeetingConfig};
use crate::folder::{MeetingFolder, MeetingFolderError, DATABASE_FILENAME};
use crate::mail::migration::{migrate_legacy_mail_folder, MigrationError as MailMigrationError};
use crate::mail::store::{CentralMailStore, MailStoreError};
use crate::supervisor::api::{share_path_for, SupervisorApiError};
use crate::supervisor::credentials::{
    generate_one_time_password, hash_password_with_params, CredentialError,
};
use crate::supervisor::models::{
    validate_folder_under, validate_session_id, validate_slug, NewSession, SessionRecord,
};
use crate::supervisor::registry::RegistryError;
use crate::supervisor::runtime::{default_slug_for_id, SupervisorRuntime};

/// Options for [`migrate_meetings`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingsMigrationOptions {
    /// Legacy Mirko meetings root (or a single portable meeting folder, or a
    /// legacy Mirko checkout containing `meetings/`).
    pub source_root: PathBuf,
    /// Session id override (single source folder only).
    pub id_override: Option<String>,
    /// Public slug override (single source folder only).
    pub slug_override: Option<String>,
    /// Display name override (single source folder only).
    pub display_name_override: Option<String>,
    /// Meeting tag overrides; empty uses the folder's effective `meeting_tags`
    /// (synthesized `[meeting.id]` for legacy files).
    pub tags_override: Vec<String>,
    pub dry_run: bool,
    pub overwrite: bool,
    /// Timestamp recorded in registry rows and legacy source migration.
    pub now: Option<DateTime<Utc>>,
}

impl MeetingsMigrationOptions {
    pub fn with_source_root(source_root: impl Into<PathBuf>) -> Self {
        Self {
            source_root: source_root.into(),
            id_override: None,
            slug_override: None,
            display_name_override: None,
            tags_override: Vec::new(),
            dry_run: false,
            overwrite: false,
            now: None,
        }
    }
}

/// Typed errors from Mirko folder migration.
#[derive(Debug, Error)]
pub enum MeetingsMigrateError {
    #[error(transparent)]
    Migrate(#[from] MigrateError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    MailMigration(#[from] MailMigrationError),

    #[error(transparent)]
    MailStore(#[from] MailStoreError),

    #[error(transparent)]
    Api(#[from] SupervisorApiError),

    #[error(transparent)]
    Registry(#[from] RegistryError),

    #[error(transparent)]
    Credential(#[from] CredentialError),

    #[error("mirko migration validation failed: {0}")]
    Validation(String),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Database snapshot summary for one imported portable folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirkoDatabaseMigration {
    pub status: CopyStatus,
    pub bytes: u64,
}

/// One migrated session report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedSessionReport {
    pub id: String,
    pub slug: String,
    pub source_folder: PathBuf,
    pub folder_path: PathBuf,
    pub display_name: Option<String>,
    pub meeting_tags: Vec<String>,
    pub share_path: String,
    /// One-time password shown only once on a real migration (never persisted).
    pub one_time_password: Option<String>,
    pub files: CopyTotals,
    pub database: MirkoDatabaseMigration,
    pub mail_sources: Vec<String>,
    pub warnings: Vec<String>,
}

/// Serializable result of a Mirko folder migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingsMigrationReport {
    pub role: String,
    pub dry_run: bool,
    pub source_root: PathBuf,
    pub sessions: Vec<ImportedSessionReport>,
    pub warnings: Vec<String>,
}

fn current_utc() -> DateTime<Utc> {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"))
}

fn list_sorted_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, MeetingsMigrateError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| MeetingsMigrateError::Io {
        path: dir.to_path_buf(),
        source,
    })? {
        entries.push(entry.map_err(|source| MeetingsMigrateError::Io {
            path: dir.to_path_buf(),
            source,
        })?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn is_folder_dir(path: &Path) -> bool {
    path.is_dir() && path.join("meeting.json").is_file()
}

fn discover_session_folders(source_root: &Path) -> Result<Vec<PathBuf>, MeetingsMigrateError> {
    require_source_dir(source_root, "Mirko source")?;
    if is_folder_dir(source_root) {
        return Ok(vec![source_root.to_path_buf()]);
    }
    if source_root.join("meeting.json").is_file() {
        return Err(MeetingsMigrateError::Validation(format!(
            "source folder {} has meeting.json as a non-directory or not a folder",
            source_root.display()
        )));
    }
    let mut root = source_root.to_path_buf();
    let nested = source_root.join("meetings");
    if nested.is_dir() {
        root = nested;
    }
    let mut folders = Vec::new();
    for entry in list_sorted_entries(&root)? {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            if path.join("meeting.json").is_file() {
                folders.push(path);
            } else {
                return Err(MeetingsMigrateError::Validation(format!(
                    "sessions root {} contains a directory without meeting.json: {}",
                    root.display(),
                    path.display()
                )));
            }
        }
    }
    if folders.is_empty() {
        return Err(MeetingsMigrateError::Validation(format!(
            "no legacy Mirko meeting folders found under {}",
            source_root.display()
        )));
    }
    Ok(folders)
}

fn copy_folder_files(
    source: &Path,
    target: &Path,
    overwrite: bool,
    dry_run: bool,
    totals: &mut CopyTotals,
    warnings: &mut Vec<String>,
) -> Result<(), MeetingsMigrateError> {
    for entry in list_sorted_entries(source)? {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            warnings.push("skipped non-UTF-8 entry in legacy Mirko folder".to_owned());
            continue;
        };
        if is_sqlite_sidecar(name_text) {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|source| MeetingsMigrateError::Io {
            path: path.clone(),
            source,
        })?;
        let target_path = target.join(name_text);
        if metadata.file_type().is_symlink() {
            warnings.push(format!(
                "skipped symlink `{name_text}` in legacy Mirko folder"
            ));
            continue;
        }
        if metadata.is_dir() {
            if !dry_run {
                fs::create_dir_all(&target_path).map_err(|source| MeetingsMigrateError::Io {
                    path: target_path.clone(),
                    source,
                })?;
            }
            copy_folder_files(&path, &target_path, overwrite, dry_run, totals, warnings)?;
            continue;
        }
        if !metadata.is_file() {
            warnings.push(format!(
                "skipped non-regular entry `{name_text}` in legacy Mirko folder"
            ));
            continue;
        }
        let outcome = copy_file(&path, &target_path, overwrite, dry_run)?;
        totals.record(outcome);
    }
    Ok(())
}

fn is_sqlite_sidecar(name: &str) -> bool {
    name == DATABASE_FILENAME
        || name == format!("{DATABASE_FILENAME}-wal")
        || name == format!("{DATABASE_FILENAME}-shm")
        || name == format!("{DATABASE_FILENAME}-journal")
}

fn existing_sessions(
    registry_path: &Path,
) -> Result<Vec<(String, String, PathBuf, bool)>, MeetingsMigrateError> {
    if !registry_path.is_file() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(
        registry_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| {
        MeetingsMigrateError::Validation(format!(
            "cannot read supervisor registry {}: {error}",
            registry_path.display()
        ))
    })?;
    let has_sessions: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| {
            MeetingsMigrateError::Validation(format!(
                "cannot inspect supervisor registry {}: {error}",
                registry_path.display()
            ))
        })?;
    if !has_sessions {
        return Ok(Vec::new());
    }
    let mut statement = conn
        .prepare("SELECT id, slug, folder_path, state <> 'trashed' FROM sessions")
        .map_err(|error| {
            MeetingsMigrateError::Validation(format!(
                "cannot query supervisor registry {}: {error}",
                registry_path.display()
            ))
        })?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                PathBuf::from(row.get::<_, String>(2)?),
                row.get::<_, bool>(3)?,
            ))
        })
        .map_err(|error| MeetingsMigrateError::Validation(error.to_string()))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| MeetingsMigrateError::Validation(error.to_string()))?);
    }
    Ok(out)
}

fn validate_source_folder(
    folder: &Path,
    options: &MeetingsMigrationOptions,
) -> Result<(String, String, LoadedConfig), MeetingsMigrateError> {
    let config_path = folder.join("meeting.json");
    require_source_file(&config_path)?;
    let loaded = MeetingConfig::load_path(&config_path)?;
    loaded.policy()?;
    let db_path = folder.join(DATABASE_FILENAME);
    require_source_file(&db_path)?;

    let id = match &options.id_override {
        Some(id) => id.clone(),
        None => folder
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                MeetingsMigrateError::Validation(format!(
                    "cannot derive a session id from folder {}; pass --id",
                    folder.display()
                ))
            })?,
    };
    validate_session_id(&id).map_err(|error| {
        MeetingsMigrateError::Validation(format!(
            "legacy folder {} does not yield a valid session id ({error}); pass --id for a single folder",
            folder.display()
        ))
    })?;
    let slug = options
        .slug_override
        .clone()
        .unwrap_or_else(|| default_slug_for_id(&id));
    validate_slug(&slug).map_err(|error| {
        MeetingsMigrateError::Validation(format!(
            "derived session slug {slug:?} is invalid: {error}"
        ))
    })?;
    Ok((id, slug, loaded))
}

/// Migrates legacy Mirko meeting folders into supervisor-managed sessions.
pub fn migrate_meetings(
    config: &Config,
    options: &MeetingsMigrationOptions,
) -> Result<MeetingsMigrationReport, MeetingsMigrateError> {
    if config.role != Role::MeetingsSupervisor {
        return Err(MeetingsMigrateError::Validation(format!(
            "Meetings migration requires a role `meetings-supervisor` configuration, got `{}`",
            config.role
        )));
    }
    let now = options.now.unwrap_or_else(current_utc);
    let paths = glue_core::config::MeetingsPaths::from_config(config);
    let source_folders = discover_session_folders(&options.source_root)?;
    if source_folders.len() > 1
        && (options.id_override.is_some()
            || options.slug_override.is_some()
            || options.display_name_override.is_some()
            || !options.tags_override.is_empty())
    {
        return Err(MeetingsMigrateError::Validation(
            "--id/--slug/--display-name/--tag overrides require a single source folder".to_owned(),
        ));
    }

    let runtime = if options.dry_run {
        None
    } else {
        Some(SupervisorRuntime::from_config(config)?)
    };
    let sessions_dir = runtime
        .as_ref()
        .map(|runtime| runtime.paths().sessions_dir.clone())
        .unwrap_or_else(|| paths.sessions_dir.clone());
    let registry_path = runtime
        .as_ref()
        .map(|runtime| runtime.paths().registry_path.clone())
        .unwrap_or_else(|| paths.registry_path.clone());
    let existing: Vec<(String, String, PathBuf, bool)> = match &runtime {
        Some(runtime) => runtime
            .registry()
            .list_sessions(true)?
            .into_iter()
            .map(|record| {
                (
                    record.id,
                    record.slug,
                    record.folder_path,
                    !record.state.is_trashed(),
                )
            })
            .collect(),
        None => existing_sessions(&registry_path)?,
    };
    let max_sessions = config
        .meetings
        .as_ref()
        .and_then(|meetings| meetings.max_sessions)
        .unwrap_or(glue_core::config::DEFAULT_MAX_SESSIONS)
        .max(1);
    let active_existing = existing.iter().filter(|(_, _, _, active)| *active).count();
    if active_existing + source_folders.len() > max_sessions {
        return Err(MeetingsMigrateError::Validation(format!(
            "session limit of {max_sessions} would be exceeded ({} existing, {} to import)",
            active_existing,
            source_folders.len()
        )));
    }

    // Preflight every folder before touching target state.
    struct Planned {
        source_folder: PathBuf,
        id: String,
        slug: String,
        loaded: LoadedConfig,
        folder_path: PathBuf,
        socket_path: Option<PathBuf>,
    }
    let mut planned = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_slugs = BTreeSet::new();
    let mut seen_folders = BTreeSet::new();
    for folder in &source_folders {
        let (id, slug, loaded) = validate_source_folder(folder, options)?;
        if !seen_ids.insert(id.clone()) {
            return Err(MeetingsMigrateError::Validation(format!(
                "duplicate session id {id:?} derived from source folders"
            )));
        }
        if !seen_slugs.insert(slug.clone()) {
            return Err(MeetingsMigrateError::Validation(format!(
                "duplicate session slug {slug:?} derived from source folders"
            )));
        }
        let folder_path = sessions_dir.join(&id);
        validate_folder_under(&sessions_dir, &folder_path).map_err(|error| {
            MeetingsMigrateError::Validation(format!(
                "session folder path {} is invalid: {error}",
                folder_path.display()
            ))
        })?;
        if !seen_folders.insert(folder_path.clone()) {
            return Err(MeetingsMigrateError::Validation(format!(
                "duplicate session folder path {}",
                folder_path.display()
            )));
        }
        if existing
            .iter()
            .any(|(existing_id, _, _, _)| *existing_id == id)
        {
            return Err(MeetingsMigrateError::Validation(format!(
                "supervisor registry already contains session id {id:?}"
            )));
        }
        if existing
            .iter()
            .any(|(_, existing_slug, _, _)| *existing_slug == slug)
        {
            return Err(MeetingsMigrateError::Validation(format!(
                "supervisor registry already contains session slug {slug:?}"
            )));
        }
        if existing
            .iter()
            .any(|(_, _, existing_folder, _)| *existing_folder == folder_path)
        {
            return Err(MeetingsMigrateError::Validation(format!(
                "supervisor registry already contains folder {}",
                folder_path.display()
            )));
        }
        if folder_path.exists() {
            if !options.overwrite {
                return Err(MeetingsMigrateError::Validation(format!(
                    "target session folder already exists (use --overwrite to replace): {}",
                    folder_path.display()
                )));
            }
            if !folder_path.is_dir() {
                return Err(MeetingsMigrateError::Validation(format!(
                    "target session folder path is not a directory: {}",
                    folder_path.display()
                )));
            }
            if fs::symlink_metadata(&folder_path)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(false)
            {
                return Err(MeetingsMigrateError::Validation(format!(
                    "target session folder path must not be a symlink: {}",
                    folder_path.display()
                )));
            }
        }
        let socket_path = runtime
            .as_ref()
            .map(|runtime| runtime.socket_path_for(&slug))
            .transpose()?;
        planned.push(Planned {
            source_folder: folder.clone(),
            id,
            slug,
            loaded,
            folder_path,
            socket_path,
        });
    }

    let mail_store = if options.dry_run {
        None
    } else {
        Some(CentralMailStore::open(&paths.mail_store_dir)?)
    };

    let mut sessions = Vec::new();
    let warnings = Vec::new();
    for item in planned {
        let _lock = match &runtime {
            Some(runtime) => Some(runtime.acquire_admin_lock(&item.id)?),
            None => None,
        };
        if item.folder_path.exists() && !options.dry_run {
            fs::remove_dir_all(&item.folder_path).map_err(|source| MeetingsMigrateError::Io {
                path: item.folder_path.clone(),
                source,
            })?;
        }
        let mut files = CopyTotals::default();
        let mut session_warnings = item.loaded.warnings.clone();
        if !options.dry_run {
            fs::create_dir_all(&item.folder_path).map_err(|source| MeetingsMigrateError::Io {
                path: item.folder_path.clone(),
                source,
            })?;
        }
        copy_folder_files(
            &item.source_folder,
            &item.folder_path,
            true,
            options.dry_run,
            &mut files,
            &mut session_warnings,
        )?;
        let source_db = item.source_folder.join(DATABASE_FILENAME);
        let target_db = item.folder_path.join(DATABASE_FILENAME);
        let snapshot: SnapshotOutcome =
            snapshot_sqlite(&source_db, &target_db, true, options.dry_run)?;

        let (record, password, mail_sources): (Option<SessionRecord>, Option<String>, Vec<String>) =
            if options.dry_run {
                let tags = if options.tags_override.is_empty() {
                    let mut tags = item.loaded.config.meeting_tags.clone();
                    if tags.is_empty() {
                        tags.push(item.id.clone());
                    }
                    tags
                } else {
                    options.tags_override.clone()
                };
                let _ = tags;
                (None, None, Vec::new())
            } else {
                let folder = MeetingFolder::open(&item.folder_path)?;
                let loaded = folder.loaded().clone();
                loaded.policy()?;
                let now_text = now.to_rfc3339_opts(SecondsFormat::Secs, true);
                let mail_store = mail_store
                    .as_ref()
                    .expect("mail store is opened for non-dry-run migrations");
                let mail_outcome =
                    migrate_legacy_mail_folder(mail_store, &folder, &item.id, &now_text, true)?;
                let mail_names = mail_outcome.migration.source_names();
                session_warnings.extend(mail_outcome.migration.warnings.iter().cloned());
                let password = generate_one_time_password()?;
                let hash = hash_password_with_params(
                    password.expose_secret(),
                    if let Some(runtime) = &runtime {
                        runtime.pbkdf2_params()
                    } else {
                        Default::default()
                    },
                )?;
                let slug = item.slug.clone();
                let socket_path = item
                    .socket_path
                    .clone()
                    .expect("runtime supplies a socket path");
                let mut input = NewSession::new(&item.id, &slug, &item.folder_path, socket_path)
                    .with_credential_hash(hash);
                let tags = if options.tags_override.is_empty() {
                    loaded.config.meeting_tags.clone()
                } else {
                    options.tags_override.clone()
                };
                if !tags.is_empty() {
                    input = input.with_meeting_tags(tags);
                } else {
                    // Preserve the legacy meeting.id tag when present; otherwise
                    // registry default [id] applies.
                    if !item.loaded.config.meeting.id.trim().is_empty() {
                        input =
                            input.with_meeting_tags(vec![item.loaded.config.meeting.id.clone()]);
                    }
                }
                let display_name = options
                    .display_name_override
                    .clone()
                    .or_else(|| Some(loaded.config.meeting.title.clone()))
                    .filter(|name| !name.trim().is_empty());
                if let Some(display_name) = display_name {
                    input = input.with_display_name(display_name);
                }
                let registry = runtime
                    .as_ref()
                    .expect("runtime is opened for non-dry-run migrations")
                    .registry();
                match registry.create_session(&input, now) {
                    Ok(record) => {
                        let _ = folder;
                        (
                            Some(record),
                            Some(password.expose_secret().to_owned()),
                            mail_names,
                        )
                    }
                    Err(error) => {
                        let _ = fs::remove_dir_all(&item.folder_path);
                        return Err(error.into());
                    }
                }
            };

        let display_name = record
            .as_ref()
            .map(|record| record.display_name.clone())
            .unwrap_or_else(|| {
                options
                    .display_name_override
                    .clone()
                    .or_else(|| Some(item.loaded.config.meeting.title.clone()))
                    .filter(|name| !name.trim().is_empty())
            });
        let meeting_tags = record
            .as_ref()
            .map(|record| record.meeting_tags.clone())
            .unwrap_or_else(|| {
                if !options.tags_override.is_empty() {
                    options.tags_override.clone()
                } else if !item.loaded.config.meeting_tags.is_empty() {
                    item.loaded.config.meeting_tags.clone()
                } else if !item.loaded.config.meeting.id.trim().is_empty() {
                    vec![item.loaded.config.meeting.id.clone()]
                } else {
                    vec![item.id.clone()]
                }
            });
        sessions.push(ImportedSessionReport {
            id: item.id.clone(),
            slug: item.slug.clone(),
            source_folder: item.source_folder,
            folder_path: record
                .as_ref()
                .map(|record| record.folder_path.clone())
                .unwrap_or_else(|| item.folder_path.clone()),
            display_name,
            meeting_tags,
            share_path: share_path_for(&item.slug),
            one_time_password: password,
            files,
            database: MirkoDatabaseMigration {
                status: snapshot.status,
                bytes: snapshot.bytes,
            },
            mail_sources,
            warnings: session_warnings,
        });
    }

    Ok(MeetingsMigrationReport {
        role: "meetings".to_owned(),
        dry_run: options.dry_run,
        source_root: options.source_root.clone(),
        sessions,
        warnings,
    })
}
