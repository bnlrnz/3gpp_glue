//! Typed supervisor session admin operations (S7-08).
//!
//! [`SupervisorRuntime`] from [`super::runtime`] implements the operator-facing
//! create/list/get/status/logs/edit/credential-reset/lifecycle/trash/purge and
//! operation-trigger API used by the Hub internal API (S7-09), CLI (S7-23) and
//! tests.
//!
//! # Secrets
//!
//! One-time passwords are returned only inside [`CreateSessionResult`] and
//! [`ResetCredentialResult`] and are never serializable, logged or written to
//! events/folders; only PBKDF2 hashes are stored in the supervisor registry.
//! Settings views returned by status/edit are redacted. Audit event payloads
//! contain only session identifiers, operation names and bounded error text.
//!
//! # Edit behavior
//!
//! Domain settings live canonically in portable `meeting.json`. An edit
//! validates the candidate configuration in memory, stops a `starting` /
//! `running` session through the lifecycle manager, atomically replaces
//! `meeting.json` (mode `0600`, preserving unknown keys) and then updates the
//! registry's cached metadata/routing. If the persistent write or registry
//! update fails the previous configuration is restored and a previously
//! running session is restarted; after a successful edit a previously running
//! session is restarted so it observes the new configuration. `id`, `slug`,
//! `meeting_tags` and `folder_path` are immutable.
//!
//! # Locking
//!
//! Every mutating admin operation takes the per-session `session-admin:<id>`
//! lock under `paths.locks_dir` and fails with [`SupervisorApiError::Locked`]
//! when busy. Lifecycle operations use the separate `session:<id>` lock, so
//! calling into the lifecycle manager while holding the admin lock cannot
//! self-deadlock (see [`super::runtime`]).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Datelike, Utc};
use glue_core::db as core_db;
use glue_core::events::Severity;
use glue_core::fs::atomic_write_private;
use glue_core::lock::LockError;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use super::credentials::{
    generate_one_time_password, hash_password_with_params, reset_session_credential_with_params,
    CredentialError, OneTimePassword,
};
use super::lifecycle::{read_log_tail, tail_excerpt, LifecycleError};
use super::models::{
    bound_text, normalize_display_name, normalize_meeting_tags, validate_session_id, validate_slug,
    DesiredState, NewSession, SessionRecord, SessionState, SessionSummary, MAX_ERROR_BYTES,
    MAX_LOG_TAIL_BYTES,
};
use super::registry::RegistryError;
use super::runtime::{validate_record_paths, SessionAdminError, SupervisorRuntime};
use super::trash::{PurgeConfirmation, PurgeCounts, TrashError};
use crate::config::{
    merge_config_json, ConfigError as MeetingConfigError, MeetingConfig, SCHEMA_VERSION,
};
use crate::db::open_mirko_db_read_only;
use crate::folder::{MeetingFolder, MeetingFolderError, CONFIG_FILENAME, DATABASE_FILENAME};
use crate::runtime::{MeetingCounts, CONTROL_DB_FILENAME};
use crate::settings::{
    LineageViewInput, LineageViewsUpdate, SettingsError, SettingsPatch, SettingsView,
};

/// Default bounded log tail length (bytes).
pub const DEFAULT_LOG_TAIL_LIMIT: usize = MAX_LOG_TAIL_BYTES;

/// Typed supervisor API errors with clear, secret-free messages.
#[derive(Debug, Error)]
pub enum SupervisorApiError {
    #[error("session not found: {0}")]
    NotFound(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("invalid input: {0}")]
    Invalid(String),

    #[error("session {0} is busy")]
    Locked(String),

    #[error(transparent)]
    Trash(TrashError),

    #[error(transparent)]
    Credential(CredentialError),

    #[error(transparent)]
    Lifecycle(LifecycleError),

    #[error(transparent)]
    Config(MeetingConfigError),

    #[error(transparent)]
    Folder(MeetingFolderError),

    #[error("session operation unavailable: {0}")]
    Unavailable(String),

    #[error("session operation failed: {0}")]
    OperationFailed(String),

    #[error("internal supervisor error: {0}")]
    Internal(String),
}

impl From<RegistryError> for SupervisorApiError {
    fn from(error: RegistryError) -> Self {
        match error {
            RegistryError::NotFound(id) => Self::NotFound(id),
            RegistryError::Conflict { field } => {
                Self::Conflict(format!("duplicate session {field}"))
            }
            RegistryError::ImmutableField { field } => {
                Self::Conflict(format!("session field {field} is immutable after creation"))
            }
            RegistryError::InvalidTransition { id, from, to } => Self::Conflict(format!(
                "session {id} cannot transition from {from} to {to}"
            )),
            RegistryError::UnexpectedDesiredState {
                id,
                desired,
                expected,
            } => Self::Conflict(format!(
                "session {id} is desired {desired}, expected {expected}"
            )),
            RegistryError::SessionTrashed { id } => {
                Self::Conflict(format!("session {id} is trashed"))
            }
            RegistryError::AlreadyTrashed { id } => {
                Self::Conflict(format!("session {id} is already trashed"))
            }
            RegistryError::NotTrashed { id, state } => Self::Conflict(format!(
                "session {id} must be trashed before purge (state is {state})"
            )),
            RegistryError::Validation(error) => Self::Invalid(error.to_string()),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<MeetingConfigError> for SupervisorApiError {
    fn from(error: MeetingConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<MeetingFolderError> for SupervisorApiError {
    fn from(error: MeetingFolderError) -> Self {
        Self::Folder(error)
    }
}

impl From<SettingsError> for SupervisorApiError {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Config(error) => Self::Config(error),
            SettingsError::Folder(error) => Self::Folder(error),
            SettingsError::UnknownField { field } => {
                Self::Invalid(format!("unknown settings field: {field}"))
            }
            SettingsError::ImmutableField { field } => {
                Self::Conflict(format!("immutable settings field: {field}"))
            }
            SettingsError::InvalidPatch { message } => Self::Invalid(message),
            SettingsError::LineageViewNotFound { id } => {
                Self::Invalid(format!("lineage view not found: {id}"))
            }
            SettingsError::DuplicateLineageView { id } => {
                Self::Conflict(format!("duplicate lineage view id: {id}"))
            }
        }
    }
}

impl From<CredentialError> for SupervisorApiError {
    fn from(error: CredentialError) -> Self {
        match error {
            CredentialError::Registry(error) => Self::from(error),
            CredentialError::InvalidCredentialHash(error) => Self::Invalid(error.to_string()),
            other => Self::Credential(other),
        }
    }
}

impl From<LifecycleError> for SupervisorApiError {
    fn from(error: LifecycleError) -> Self {
        match error {
            LifecycleError::Lock(lock_error) => Self::Locked(match lock_error {
                LockError::Busy { resource } => resource,
                other => other.to_string(),
            }),
            LifecycleError::Busy { id } => Self::Locked(id),
            LifecycleError::SessionNotFound { id } => Self::NotFound(id),
            LifecycleError::Registry(error) => Self::from(error),
            LifecycleError::Model(error) => Self::Invalid(error.to_string()),
            LifecycleError::SessionTrashed { id } => {
                Self::Conflict(format!("session {id} is trashed"))
            }
            LifecycleError::DesiredStopped { id } => {
                Self::Conflict(format!("session {id} is desired stopped"))
            }
            LifecycleError::AlreadyActive { id, state } => {
                Self::Conflict(format!("session {id} is already {state}"))
            }
            LifecycleError::UnexpectedState { id, state } => {
                Self::Conflict(format!("session {id} is in unexpected state {state}"))
            }
            other => Self::Lifecycle(other),
        }
    }
}

/// Current creation input for a new supervisor session.
///
/// `id`, `slug`, `meeting_tags` and `folder_path` become immutable after
/// creation. If `slug` is omitted it is derived from `id`; if `meeting_tags`
/// is empty the portable config's tags (or `[id]`) are used; if `config` is
/// omitted a minimal local meeting configuration is synthesized with
/// `meeting.id = id`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CreateSessionRequest {
    pub id: String,
    pub slug: Option<String>,
    pub display_name: Option<String>,
    pub meeting_tags: Vec<String>,
    pub folder_path: Option<PathBuf>,
    /// Partial/full `meeting.json` object. Missing `meeting.id` defaults to the
    /// session id and `meeting_tags` is filled from `meeting_tags`.
    pub config: Option<Value>,
    /// Desired lifecycle state (defaults to `running`, matching the registry
    /// creation default).
    pub desired_state: Option<DesiredState>,
    /// Spawn the session immediately after creation.
    pub auto_start: bool,
}

impl CreateSessionRequest {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ..Self::default()
        }
    }

    pub fn with_slug(mut self, slug: impl Into<String>) -> Self {
        self.slug = Some(slug.into());
        self
    }

    pub fn with_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }

    pub fn with_meeting_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.meeting_tags = tags.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_folder_path(mut self, folder_path: impl Into<PathBuf>) -> Self {
        self.folder_path = Some(folder_path.into());
        self
    }

    pub fn with_config(mut self, config: Value) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_desired_state(mut self, desired_state: DesiredState) -> Self {
        self.desired_state = Some(desired_state);
        self
    }

    pub fn with_auto_start(mut self, auto_start: bool) -> Self {
        self.auto_start = auto_start;
        self
    }

    pub fn from_json_value(value: &Value) -> Result<Self, SupervisorApiError> {
        serde_json::from_value(value.clone()).map_err(invalid_json_error)
    }

    pub fn from_json_str(input: &str) -> Result<Self, SupervisorApiError> {
        serde_json::from_str(input).map_err(invalid_json_error)
    }
}

/// Result of creating a session. The one-time password is present only here
/// and is never serialized or logged (its `Debug` is redacted).
#[derive(Debug, Clone)]
pub struct CreateSessionResult {
    pub session: SessionSummary,
    pub password: OneTimePassword,
    /// Public path prefix (`/<slug>/`).
    pub share_path: String,
    /// Full URL when a public base URL is configured.
    pub share_url: Option<String>,
    /// True when `auto_start` successfully spawned the process.
    pub started: bool,
    /// Bounded start error when `auto_start` was requested but failed; the
    /// session remains registered with its visible lifecycle state.
    pub start_error: Option<String>,
}

impl CreateSessionResult {
    /// Exposes the one-time password for display to the operator once.
    pub fn expose_password(&self) -> &str {
        self.password.expose_secret()
    }
}

/// Typed edit request for an existing session.
///
/// Immutable fields are accepted in the JSON shape only so they can be
/// rejected explicitly with a typed conflict instead of a generic parse
/// error. Supply either `settings` or `lineage_views` (not both) plus an
/// optional `display_name` update.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditSessionRequest {
    /// `SettingsPatch` JSON (S6-26). Unknown/immutable settings are rejected.
    pub settings: Option<Value>,
    /// `LineageViewsUpdate` JSON (S6-26 replacement semantics).
    pub lineage_views: Option<Value>,
    /// Absent keeps the cached display name; `null` clears it; a string sets it.
    #[serde(default, deserialize_with = "double_option")]
    pub display_name: Option<Option<String>>,
    /// Immutable field probe; any present value is rejected.
    pub id: Option<Value>,
    /// Immutable field probe; any present value is rejected.
    pub slug: Option<Value>,
    /// Immutable field probe; any present value is rejected.
    pub meeting_tags: Option<Value>,
    /// Immutable field probe; any present value is rejected.
    pub folder_path: Option<Value>,
}

impl EditSessionRequest {
    pub fn with_settings(mut self, settings: Value) -> Self {
        self.settings = Some(settings);
        self
    }

    pub fn with_lineage_views(mut self, lineage_views: Value) -> Self {
        self.lineage_views = Some(lineage_views);
        self
    }

    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = Some(display_name);
        self
    }

    pub fn from_json_value(value: &Value) -> Result<Self, SupervisorApiError> {
        serde_json::from_value(value.clone()).map_err(invalid_json_error)
    }

    pub fn from_json_str(input: &str) -> Result<Self, SupervisorApiError> {
        serde_json::from_str(input).map_err(invalid_json_error)
    }
}

fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn invalid_json_error(error: serde_json::Error) -> SupervisorApiError {
    SupervisorApiError::Invalid(format!(
        "invalid request JSON at line {}, column {}",
        error.line(),
        error.column()
    ))
}

/// Result of editing a session. `settings` is the redacted persisted
/// configuration view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditSessionResult {
    pub session: SessionSummary,
    pub settings: Value,
    pub restarted: bool,
    pub restart_error: Option<String>,
}

/// Result of resetting a session credential. The one-time password is present
/// only here and is never serialized or logged (its `Debug` is redacted).
#[derive(Debug, Clone)]
pub struct ResetCredentialResult {
    pub session: SessionSummary,
    pub password: OneTimePassword,
    pub share_path: String,
    pub share_url: Option<String>,
    pub restarted: bool,
    pub restart_error: Option<String>,
}

impl ResetCredentialResult {
    /// Exposes the one-time password for display to the operator once.
    pub fn expose_password(&self) -> &str {
        self.password.expose_secret()
    }
}

/// Result of deleting a session into the trash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteSessionResult {
    pub session: SessionSummary,
    pub original_path: PathBuf,
    pub trash_path: PathBuf,
    pub trashed_at: Option<DateTime<Utc>>,
    pub stop_hook_called: bool,
}

/// Removed-entry counts for a permanent purge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeCountsView {
    pub files: usize,
    pub directories: usize,
    pub symlinks: usize,
}

impl From<PurgeCounts> for PurgeCountsView {
    fn from(counts: PurgeCounts) -> Self {
        Self {
            files: counts.files,
            directories: counts.directories,
            symlinks: counts.symlinks,
        }
    }
}

/// Result of permanently purging a trashed session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeSessionResult {
    pub session_id: String,
    pub slug: String,
    pub purged_at: DateTime<Utc>,
    pub trash_path: PathBuf,
    pub folder_removed: bool,
    pub counts: PurgeCountsView,
    pub warnings: Vec<String>,
}

/// Result of triggering an operation inside a running session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionOperationResult {
    pub session_id: String,
    pub slug: String,
    pub operation: String,
    pub result: Value,
}

/// Bounded tail of a session supervisor log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLogView {
    pub session_id: String,
    pub slug: String,
    pub tail: String,
    pub truncated: bool,
    pub limit: usize,
}

/// Lifecycle/domain health summary for one session status view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHealthView {
    pub ok: bool,
    pub detail: String,
    #[serde(default)]
    pub degraded_reasons: Vec<String>,
}

/// Detailed status view for one session (S7-09).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStatusView {
    pub session: SessionSummary,
    pub routable: bool,
    pub credential_configured: bool,
    pub started_at: Option<DateTime<Utc>>,
    pub last_health_at: Option<DateTime<Utc>>,
    pub next_restart_at: Option<DateTime<Utc>>,
    pub health: SessionHealthView,
    pub log_tail: Option<String>,
    /// Redacted portable settings summary (`null` when the folder is unreadable
    /// or the session is trashed).
    pub settings: Option<Value>,
    pub counts: MeetingCounts,
    pub finalized: bool,
    pub finalized_at: Option<String>,
    pub export_path: Option<String>,
}

/// Per-state session counts for supervisor status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCounts {
    pub total: usize,
    pub active: usize,
    pub trashed: usize,
    pub running: usize,
    pub starting: usize,
    pub stopped: usize,
    pub failed: usize,
}

/// Supervisor-wide status summary for the Hub overview (S7-09).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorStatusSummary {
    pub counts: SessionCounts,
    pub max_sessions: usize,
    pub available_slots: usize,
    pub healthy: bool,
    pub detail: String,
}

impl SupervisorRuntime {
    /// Creates a new session atomically: validates the request, creates the
    /// portable meeting folder and `mirko.sqlite`, hashes the one-time
    /// password and registers the session with the credential hash.
    ///
    /// If registry insertion fails, the newly created folder is rolled back
    /// (removed, or restored to its pre-existing empty state) so no partial
    /// registration remains. The returned one-time password is the only copy
    /// of the plaintext credential.
    pub fn create_session(
        &self,
        request: &CreateSessionRequest,
        now: DateTime<Utc>,
    ) -> Result<CreateSessionResult, SupervisorApiError> {
        validate_session_id(&request.id)?;
        let id = request.id.clone();
        let slug = match &request.slug {
            Some(slug) => {
                validate_slug(slug)?;
                slug.clone()
            }
            None => {
                let slug = super::runtime::default_slug_for_id(&id);
                validate_slug(&slug)?;
                slug
            }
        };
        let request_display = normalize_display_name(request.display_name.as_deref())?;
        let desired_state = request.desired_state.unwrap_or(DesiredState::Running);
        if request.auto_start && desired_state == DesiredState::Stopped {
            return Err(SupervisorApiError::Invalid(
                "auto_start cannot be combined with desired_state stopped".to_owned(),
            ));
        }
        let tags = resolve_create_tags(request, &id)?;
        let folder_path = match &request.folder_path {
            Some(path) => {
                super::models::validate_folder_under(&self.paths().sessions_dir, path)?;
                path.clone()
            }
            None => self.folder_path_for(&id)?,
        };
        reject_symlink_folder(&folder_path)?;
        let socket_path = self.socket_path_for(&slug)?;
        let _lock = self.acquire_admin_lock(&id)?;

        // Preflight duplicate and capacity checks before touching disk.
        let existing = self.registry().list_sessions(true)?;
        if existing.iter().any(|record| record.id == id) {
            return Err(SupervisorApiError::Conflict(
                "duplicate session id".to_owned(),
            ));
        }
        if existing.iter().any(|record| record.slug == slug) {
            return Err(SupervisorApiError::Conflict(
                "duplicate session slug".to_owned(),
            ));
        }
        if existing
            .iter()
            .any(|record| record.folder_path == folder_path)
        {
            return Err(SupervisorApiError::Conflict(
                "duplicate session folder_path".to_owned(),
            ));
        }
        if existing
            .iter()
            .any(|record| record.socket_path == socket_path)
        {
            return Err(SupervisorApiError::Conflict(
                "duplicate session socket_path".to_owned(),
            ));
        }
        let active_count = existing
            .iter()
            .filter(|record| !record.is_trashed())
            .count();
        if active_count >= self.max_sessions() {
            return Err(SupervisorApiError::Conflict(format!(
                "session limit of {} reached",
                self.max_sessions()
            )));
        }

        let raw_config = resolve_create_config(request, &id, &tags, now)?;
        let password = generate_one_time_password()?;
        let hash = hash_password_with_params(password.expose_secret(), self.pbkdf2_params())?;

        let folder_existed = folder_path.exists();
        let folder = MeetingFolder::create(&folder_path, &raw_config)?;
        let loaded = folder.loaded().clone();
        let display_name = request_display.or_else(|| Some(loaded.config.meeting.title.clone()));
        let mut input = NewSession::new(&id, &slug, &folder_path, &socket_path)
            .with_meeting_tags(loaded.config.meeting_tags.iter().cloned())
            .with_credential_hash(hash);
        if let Some(display_name) = display_name {
            input = input.with_display_name(display_name);
        }

        // The folder handle is no longer needed; closing it keeps rollback
        // simple and avoids keeping any handle open across registry writes.
        drop(folder);

        let mut record = match self.registry().create_session(&input, now) {
            Ok(record) => record,
            Err(error) => {
                rollback_created_folder(&folder_path, folder_existed);
                return Err(error.into());
            }
        };

        if desired_state == DesiredState::Stopped {
            record = self
                .registry()
                .set_desired_state(&record.id, DesiredState::Stopped, now)?;
        }

        let mut started = false;
        let mut start_error = None;
        if request.auto_start {
            match self.lifecycle().spawn_session(&record.id) {
                Ok(updated) => {
                    record = updated;
                    started = true;
                }
                Err(error) => {
                    start_error = Some(bound_text(&error.to_string(), 512));
                    if let Some(current) = self.registry().get_session(&record.id)? {
                        record = current;
                    }
                }
            }
        }

        let share_path = share_path_for(&record.slug);
        let share_url = self.share_url_for(&record.slug);
        Ok(CreateSessionResult {
            session: record.summary(),
            password,
            share_path,
            share_url,
            started,
            start_error,
        })
    }

    /// Lists sessions in deterministic registry order (`created_at`, `id`).
    pub fn list_sessions(
        &self,
        include_trashed: bool,
    ) -> Result<Vec<SessionSummary>, SupervisorApiError> {
        let records = self.registry().list_sessions(include_trashed)?;
        Ok(records.iter().map(SessionSummary::from).collect())
    }

    /// Fetches one session by id or public slug. Includes trashed rows.
    pub fn get_session(&self, id_or_slug: &str) -> Result<SessionRecord, SupervisorApiError> {
        self.resolve_record(id_or_slug)
    }

    /// Updates cached mail-filter tags after the session process persisted a
    /// new `meeting_tags` list. Does not restart the session or rewrite its
    /// portable config.
    pub fn update_session_mail_tags(
        &self,
        id_or_slug: &str,
        tags: &[String],
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, SupervisorApiError> {
        let record = self.resolve_session_for_mutation(id_or_slug)?;
        let updated = self.registry().update_cached_metadata(
            &record.id,
            record.display_name.as_deref(),
            Some(tags),
            now,
        )?;
        self.append_audit_event(
            "session.mail_tags_updated",
            Severity::Info,
            &record.id,
            json!({
                "session_id": record.id,
                "slug": record.slug,
                "meeting_tags": updated.meeting_tags,
            }),
        )?;
        Ok(updated)
    }

    /// Detailed status for one session (lifecycle, health, redacted settings,
    /// counts, finalized metadata, cached log tail, credential flag).
    pub fn session_status(
        &self,
        id_or_slug: &str,
    ) -> Result<SessionStatusView, SupervisorApiError> {
        let record = self.resolve_record(id_or_slug)?;
        validate_record_paths(self.paths(), &record)?;
        let credential_configured = self.registry().get_credential_hash(&record.id)?.is_some();

        let mut reasons = Vec::new();
        match record.state {
            SessionState::Failed => reasons.push(format!(
                "session is failed: {}",
                record.last_error.as_deref().unwrap_or("unknown error")
            )),
            SessionState::Trashed => reasons.push("session is trashed".to_owned()),
            SessionState::Stopped | SessionState::Starting | SessionState::Running => {}
        }

        let data = if record.is_trashed() {
            FolderStatusData::default()
        } else {
            collect_folder_status(&record)
        };
        reasons.extend(data.reasons.iter().cloned());

        let ok = reasons.is_empty();
        let detail = if ok {
            "Session state is healthy".to_owned()
        } else {
            reasons.join("; ")
        };
        Ok(SessionStatusView {
            routable: record.is_routable(),
            credential_configured,
            started_at: record.started_at,
            last_health_at: record.last_health_at,
            next_restart_at: record.next_restart_at,
            log_tail: record.log_tail.clone(),
            settings: data.settings,
            counts: data.counts,
            finalized: data.finalized,
            finalized_at: data.finalized_at,
            export_path: data.export_path,
            health: SessionHealthView {
                ok,
                detail,
                degraded_reasons: reasons,
            },
            session: record.summary(),
        })
    }

    /// Bounded tail of the supervisor log for a session.
    ///
    /// Reads `<logs_dir>/<id>.log` when present, otherwise falls back to the
    /// registry's cached bounded log tail. `tail_limit` is clamped to
    /// [`MAX_LOG_TAIL_BYTES`]; zero is rejected.
    pub fn session_logs(
        &self,
        id_or_slug: &str,
        tail_limit: usize,
    ) -> Result<SessionLogView, SupervisorApiError> {
        if tail_limit == 0 {
            return Err(SupervisorApiError::Invalid(
                "tail_limit must be greater than zero".to_owned(),
            ));
        }
        let record = self.resolve_record(id_or_slug)?;
        validate_session_id(&record.id)?;
        let limit = tail_limit.min(MAX_LOG_TAIL_BYTES);
        let path = self.paths().logs_dir.join(format!("{}.log", record.id));
        let (tail, truncated) = match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {
                let text = read_log_tail(&path, limit).unwrap_or_default();
                (text, metadata.len() > limit as u64)
            }
            _ => match &record.log_tail {
                Some(cached) => {
                    let text = tail_excerpt(cached, limit);
                    let truncated = cached.len() > limit || text.len() < cached.len();
                    (text, truncated)
                }
                None => (String::new(), false),
            },
        };
        Ok(SessionLogView {
            session_id: record.id,
            slug: record.slug,
            tail,
            truncated,
            limit,
        })
    }

    /// Applies an edit to an existing session.
    ///
    /// See the module documentation for the stop/write/restart ordering,
    /// rollback behavior and locking rules.
    pub fn edit_session(
        &self,
        id_or_slug: &str,
        request: &EditSessionRequest,
        now: DateTime<Utc>,
    ) -> Result<EditSessionResult, SupervisorApiError> {
        for (field, value) in [
            ("id", &request.id),
            ("slug", &request.slug),
            ("meeting_tags", &request.meeting_tags),
            ("folder_path", &request.folder_path),
        ] {
            if value.is_some() {
                return Err(SupervisorApiError::Conflict(format!(
                    "session field {field} is immutable after creation"
                )));
            }
        }
        if request.settings.is_some() && request.lineage_views.is_some() {
            return Err(SupervisorApiError::Invalid(
                "provide either settings or lineage_views, not both".to_owned(),
            ));
        }
        if request.settings.is_none()
            && request.lineage_views.is_none()
            && request.display_name.is_none()
        {
            return Err(SupervisorApiError::Invalid(
                "no editable fields supplied".to_owned(),
            ));
        }
        let explicit_display = match &request.display_name {
            Some(value) => Some(normalize_display_name(value.as_deref())?),
            None => None,
        };

        let initial = self.resolve_record(id_or_slug)?;
        if initial.is_trashed() {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is trashed",
                initial.id
            )));
        }
        validate_record_paths(self.paths(), &initial)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;

        let record = self.resolve_record(&initial.id)?;
        if record.is_trashed() {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is trashed",
                record.id
            )));
        }
        validate_record_paths(self.paths(), &record)?;

        if request.settings.is_none() && request.lineage_views.is_none() {
            let new_display = explicit_display.unwrap_or_else(|| record.display_name.clone());
            let updated = self.registry().update_cached_metadata(
                &record.id,
                new_display.as_deref(),
                None,
                now,
            )?;
            let settings = load_public_settings(&record).unwrap_or(Value::Null);
            let sections = request_sections(request);
            self.append_audit_event(
                "session.edited",
                Severity::Info,
                &record.id,
                json!({
                    "session_id": record.id,
                    "slug": record.slug,
                    "sections": sections,
                    "restarted": false,
                }),
            )?;
            return Ok(EditSessionResult {
                session: updated.summary(),
                settings,
                restarted: false,
                restart_error: None,
            });
        }

        let folder = MeetingFolder::open(&record.folder_path)?;
        let current = folder.load_config()?;
        let candidate = match (&request.settings, &request.lineage_views) {
            (Some(settings_value), None) => {
                let patch = SettingsPatch::from_json_value(settings_value)?;
                patch.apply(&current)?
            }
            (None, Some(lineage_value)) => {
                let update = LineageViewsUpdate::from_json_value(lineage_value)?;
                let mut config = current.config.clone();
                config.ui.lineage_views =
                    update.views.iter().map(LineageViewInput::to_view).collect();
                config.ui.active_lineage_view =
                    update.active_id.clone().filter(|value| !value.is_empty());
                let merged = merge_config_json(&current.raw_value, &config);
                MeetingConfig::from_json_value(&merged)?
            }
            _ => unreachable!("handled above"),
        };
        if candidate.config.meeting.id != current.config.meeting.id {
            return Err(SupervisorApiError::Conflict(
                "session field meeting.id is immutable after creation".to_owned(),
            ));
        }

        let current_title = current.config.meeting.title.clone();
        let new_title = candidate.config.meeting.title.clone();
        let config_path = folder.config_path();
        let original_bytes = fs::read(&config_path).map_err(|source| {
            SupervisorApiError::Folder(MeetingFolderError::Io {
                action: "read config",
                path: config_path.clone(),
                source,
            })
        })?;
        let was_active = matches!(record.state, SessionState::Starting | SessionState::Running);
        if was_active {
            self.lifecycle()
                .stop_session(&record.id, "edit configuration")?;
        }

        let persisted = match folder.update_config(&candidate) {
            Ok(loaded) => loaded,
            Err(error) => {
                if was_active {
                    let _ = self.lifecycle().restart_session(&record.id);
                }
                return Err(error.into());
            }
        };
        let next_display = match &explicit_display {
            Some(explicit) => explicit.clone(),
            None => {
                let cached = record.display_name.clone();
                if cached.is_none() || cached.as_deref() == Some(current_title.as_str()) {
                    Some(new_title)
                } else {
                    cached
                }
            }
        };
        let updated = match self.registry().update_cached_metadata(
            &record.id,
            next_display.as_deref(),
            Some(&persisted.config.meeting_tags),
            now,
        ) {
            Ok(updated) => updated,
            Err(error) => {
                let _ = atomic_write_private(&config_path, &original_bytes);
                if was_active {
                    let _ = self.lifecycle().restart_session(&record.id);
                }
                return Err(error.into());
            }
        };

        let mut restarted = false;
        let mut restart_error = None;
        let final_record = if was_active {
            match self.lifecycle().restart_session(&record.id) {
                Ok(restarted_record) => {
                    restarted = true;
                    restarted_record
                }
                Err(error) => {
                    restart_error = Some(bound_text(&error.to_string(), MAX_ERROR_BYTES));
                    self.registry().get_session(&record.id)?.unwrap_or(updated)
                }
            }
        } else {
            updated
        };
        let settings = persisted.public_json();
        let sections = request_sections(request);
        self.append_audit_event(
            "session.edited",
            Severity::Info,
            &record.id,
            json!({
                "session_id": record.id,
                "slug": record.slug,
                "sections": sections,
                "restarted": restarted,
            }),
        )?;
        Ok(EditSessionResult {
            session: final_record.summary(),
            settings,
            restarted,
            restart_error,
        })
    }

    /// Resets a session credential to a new one-time password.
    ///
    /// Only the new PBKDF2 hash is stored; the old password stops verifying
    /// immediately. A running session is restarted so any process-local auth
    /// state/cookies are invalidated and the new hash is picked up (cookie and
    /// gateway handling is completed by S7-11/S7-12). The returned one-time
    /// password is the only copy of the plaintext credential.
    pub fn reset_credential(
        &self,
        id_or_slug: &str,
        now: DateTime<Utc>,
    ) -> Result<ResetCredentialResult, SupervisorApiError> {
        let initial = self.resolve_record(id_or_slug)?;
        if initial.is_trashed() {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is trashed",
                initial.id
            )));
        }
        validate_record_paths(self.paths(), &initial)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;

        let record = self.resolve_record(&initial.id)?;
        if record.is_trashed() {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is trashed",
                record.id
            )));
        }
        validate_record_paths(self.paths(), &record)?;

        let password = reset_session_credential_with_params(
            self.registry(),
            &record.id,
            self.pbkdf2_params(),
            now,
        )?;

        let was_active = matches!(record.state, SessionState::Starting | SessionState::Running);
        let mut restarted = false;
        let mut restart_error = None;
        let final_record = if was_active {
            match self.lifecycle().restart_session(&record.id) {
                Ok(updated) => {
                    restarted = true;
                    updated
                }
                Err(error) => {
                    restart_error = Some(bound_text(&error.to_string(), MAX_ERROR_BYTES));
                    self.registry().get_session(&record.id)?.unwrap_or(record)
                }
            }
        } else {
            self.registry().get_session(&record.id)?.unwrap_or(record)
        };
        let slug = final_record.slug.clone();
        let share_path = share_path_for(&slug);
        let share_url = self.share_url_for(&slug);
        Ok(ResetCredentialResult {
            session: final_record.summary(),
            password,
            share_path,
            share_url,
            restarted,
            restart_error,
        })
    }

    /// Starts a stopped/failed session (sets desired state `running` if needed
    /// and delegates spawning to the lifecycle manager).
    pub fn start_session(
        &self,
        id_or_slug: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, SupervisorApiError> {
        let initial = self.resolve_session_for_mutation(id_or_slug)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;
        let record = self.resolve_session_for_mutation(&initial.id)?;
        if matches!(record.state, SessionState::Starting | SessionState::Running) {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is already {}",
                record.id, record.state
            )));
        }
        if record.desired_state != DesiredState::Running {
            self.registry()
                .set_desired_state(&record.id, DesiredState::Running, now)?;
        }
        Ok(self.lifecycle().spawn_session(&record.id)?)
    }

    /// Stops a session (idempotent when already stopped).
    pub fn stop_session(&self, id_or_slug: &str) -> Result<SessionRecord, SupervisorApiError> {
        let initial = self.resolve_session_for_mutation(id_or_slug)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;
        let record = self.resolve_session_for_mutation(&initial.id)?;
        Ok(self.lifecycle().stop_session(&record.id, "operator stop")?)
    }

    /// Restarts a session: stops any active process, resets backoff/restart
    /// count, sets desired state `running` and spawns a fresh process.
    pub fn restart_session(&self, id_or_slug: &str) -> Result<SessionRecord, SupervisorApiError> {
        let initial = self.resolve_session_for_mutation(id_or_slug)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;
        let record = self.resolve_session_for_mutation(&initial.id)?;
        Ok(self.lifecycle().restart_session(&record.id)?)
    }

    /// Retries a failed/stopped session: resets the restart counter and
    /// backoff, sets desired state `running` and spawns a fresh attempt.
    /// Active sessions must use restart or stop/start instead.
    pub fn retry_session(
        &self,
        id_or_slug: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, SupervisorApiError> {
        let initial = self.resolve_session_for_mutation(id_or_slug)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;
        let record = self.resolve_session_for_mutation(&initial.id)?;
        if matches!(record.state, SessionState::Starting | SessionState::Running) {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is {}; use restart instead",
                record.id, record.state
            )));
        }
        if record.desired_state != DesiredState::Running {
            self.registry()
                .set_desired_state(&record.id, DesiredState::Running, now)?;
        }
        self.registry().reset_restart_count(&record.id, now)?;
        self.append_audit_event(
            "session.retry_requested",
            Severity::Info,
            &record.id,
            json!({
                "session_id": record.id,
                "slug": record.slug,
                "previous_state": record.state.as_str(),
            }),
        )?;
        Ok(self.lifecycle().spawn_session(&record.id)?)
    }

    /// Stops then moves the session folder to timestamped trash and marks the
    /// registry row `trashed`. Central mail stores are never touched.
    pub fn delete_session(
        &self,
        id_or_slug: &str,
        now: DateTime<Utc>,
    ) -> Result<DeleteSessionResult, SupervisorApiError> {
        let initial = self.resolve_record(id_or_slug)?;
        if initial.is_trashed() {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is already trashed",
                initial.id
            )));
        }
        validate_record_paths(self.paths(), &initial)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;
        let record = self.resolve_record(&initial.id)?;
        if record.is_trashed() {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is already trashed",
                record.id
            )));
        }
        validate_record_paths(self.paths(), &record)?;

        let lifecycle = self.lifecycle();
        let mut stop_hook = |session: &SessionRecord| -> Result<(), TrashError> {
            lifecycle
                .stop_session(&session.id, "delete")
                .map(|_| ())
                .map_err(|error| TrashError::StopHookFailed {
                    session_id: session.id.clone(),
                    message: bound_text(&error.to_string(), MAX_ERROR_BYTES),
                })
        };
        let result = super::trash::trash_session(
            self.registry(),
            self.trash_store(),
            &record.id,
            now,
            Some(&mut stop_hook),
        )?;
        Ok(DeleteSessionResult {
            session: result.record.summary(),
            original_path: result.original_path,
            trash_path: result.trash_path,
            trashed_at: result.record.trashed_at,
            stop_hook_called: result.stop_hook_called,
        })
    }

    /// Permanently purges a trashed session after exact slug confirmation.
    /// Active sessions are rejected; deleting a session never deletes central
    /// mail.
    pub fn purge_session(
        &self,
        id_or_slug: &str,
        confirm_slug: &str,
        now: DateTime<Utc>,
    ) -> Result<PurgeSessionResult, SupervisorApiError> {
        let initial = self.resolve_record(id_or_slug)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;
        let record = self.resolve_record(&initial.id)?;
        let confirmation = PurgeConfirmation::new(confirm_slug);
        let result = super::trash::purge_session(
            self.registry(),
            self.trash_store(),
            &record.id,
            &confirmation,
            now,
        )?;
        Ok(PurgeSessionResult {
            session_id: result.record.id,
            slug: result.record.slug,
            purged_at: result.purged_at,
            trash_path: result.trash_path,
            folder_removed: result.folder_removed,
            counts: result.counts.into(),
            warnings: result.warnings.iter().map(ToString::to_string).collect(),
        })
    }

    /// Triggers a full sync cycle inside a running session via the configured
    /// [`super::runtime::SessionAdminClient`].
    pub fn trigger_sync(
        &self,
        id_or_slug: &str,
    ) -> Result<SessionOperationResult, SupervisorApiError> {
        self.trigger_operation(id_or_slug, "sync")
    }

    /// Triggers finalization inside a running session.
    pub fn trigger_finalize(
        &self,
        id_or_slug: &str,
    ) -> Result<SessionOperationResult, SupervisorApiError> {
        self.trigger_operation(id_or_slug, "finalize")
    }

    /// Triggers an artifact fetch inside a running session.
    pub fn trigger_fetch(
        &self,
        id_or_slug: &str,
    ) -> Result<SessionOperationResult, SupervisorApiError> {
        self.trigger_operation(id_or_slug, "fetch")
    }

    /// Triggers a Markdown export inside a running session.
    pub fn trigger_export(
        &self,
        id_or_slug: &str,
    ) -> Result<SessionOperationResult, SupervisorApiError> {
        self.trigger_operation(id_or_slug, "export")
    }

    /// Supervisor-wide session counts and health summary for S7-09.
    pub fn status_summary(&self) -> Result<SupervisorStatusSummary, SupervisorApiError> {
        let sessions = self.registry().list_sessions(true)?;
        let mut counts = SessionCounts {
            total: sessions.len(),
            ..SessionCounts::default()
        };
        for record in &sessions {
            if record.is_trashed() {
                counts.trashed += 1;
                continue;
            }
            counts.active += 1;
            match record.state {
                SessionState::Running => counts.running += 1,
                SessionState::Starting => counts.starting += 1,
                SessionState::Stopped => counts.stopped += 1,
                SessionState::Failed => counts.failed += 1,
                SessionState::Trashed => {}
            }
        }
        let max_sessions = self.max_sessions();
        let available_slots = max_sessions.saturating_sub(counts.active);
        let healthy = counts.failed == 0;
        let detail = if healthy {
            "all sessions are healthy".to_owned()
        } else {
            format!("{} failed session(s)", counts.failed)
        };
        Ok(SupervisorStatusSummary {
            counts,
            max_sessions,
            available_slots,
            healthy,
            detail,
        })
    }

    fn trigger_operation(
        &self,
        id_or_slug: &str,
        operation: &'static str,
    ) -> Result<SessionOperationResult, SupervisorApiError> {
        let initial = self.resolve_session_for_mutation(id_or_slug)?;
        let _lock = self.acquire_admin_lock(&initial.id)?;
        let record = self.resolve_session_for_mutation(&initial.id)?;
        if record.state != SessionState::Running {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is not running (state is {})",
                record.id, record.state
            )));
        }
        let client = self.admin_client();
        let call_result = match operation {
            "sync" => client.sync(&record.id, &record),
            "finalize" => client.finalize(&record.id, &record),
            "fetch" => client.fetch(&record.id, &record),
            "export" => client.export(&record.id, &record),
            _ => unreachable!("fixed trigger operation"),
        };
        match call_result {
            Ok(value) => {
                self.append_audit_event(
                    &format!("session.{operation}_requested"),
                    Severity::Info,
                    &record.id,
                    json!({
                        "session_id": record.id,
                        "slug": record.slug,
                        "operation": operation,
                        "ok": true,
                    }),
                )?;
                Ok(SessionOperationResult {
                    session_id: record.id,
                    slug: record.slug,
                    operation: operation.to_owned(),
                    result: value,
                })
            }
            Err(error) => {
                let message = bound_text(&error.to_string(), 512);
                let _ = self.append_audit_event(
                    &format!("session.{operation}_failed"),
                    Severity::Warning,
                    &record.id,
                    json!({
                        "session_id": record.id,
                        "slug": record.slug,
                        "operation": operation,
                        "error": message,
                    }),
                );
                match error {
                    SessionAdminError::Unavailable(message) => {
                        Err(SupervisorApiError::Unavailable(bound_text(&message, 512)))
                    }
                    SessionAdminError::Failed(message) => Err(SupervisorApiError::OperationFailed(
                        bound_text(&message, 512),
                    )),
                }
            }
        }
    }

    fn resolve_record(&self, id_or_slug: &str) -> Result<SessionRecord, SupervisorApiError> {
        if let Some(record) = self.registry().get_session(id_or_slug)? {
            return Ok(record);
        }
        if let Some(record) = self.registry().get_session_by_slug(id_or_slug)? {
            return Ok(record);
        }
        Err(SupervisorApiError::NotFound(id_or_slug.to_owned()))
    }

    fn resolve_session_for_mutation(
        &self,
        id_or_slug: &str,
    ) -> Result<SessionRecord, SupervisorApiError> {
        let record = self.resolve_record(id_or_slug)?;
        if record.is_trashed() {
            return Err(SupervisorApiError::Conflict(format!(
                "session {} is trashed",
                record.id
            )));
        }
        validate_record_paths(self.paths(), &record)?;
        Ok(record)
    }

    fn share_url_for(&self, slug: &str) -> Option<String> {
        self.public_base_url()
            .map(|base| format!("{}{}", base.trim_end_matches('/'), share_path_for(slug)))
    }
}

/// Public path prefix for a session slug.
pub fn share_path_for(slug: &str) -> String {
    format!("/{slug}/")
}

fn resolve_create_tags(
    request: &CreateSessionRequest,
    id: &str,
) -> Result<Vec<String>, SupervisorApiError> {
    let tags = if !request.meeting_tags.is_empty() {
        normalize_meeting_tags(&request.meeting_tags)?
    } else if let Some(Value::Array(items)) = request
        .config
        .as_ref()
        .and_then(|config| config.get("meeting_tags"))
    {
        let raw: Vec<String> = items
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect();
        if raw.len() != items.len() {
            return Err(SupervisorApiError::Invalid(
                "meeting_tags must be an array of strings".to_owned(),
            ));
        }
        normalize_meeting_tags(&raw)?
    } else {
        Vec::new()
    };
    if tags.is_empty() {
        Ok(vec![id.to_owned()])
    } else {
        Ok(tags)
    }
}

fn resolve_create_config(
    request: &CreateSessionRequest,
    id: &str,
    tags: &[String],
    now: DateTime<Utc>,
) -> Result<Value, SupervisorApiError> {
    let mut raw = match &request.config {
        Some(Value::Object(object)) => Value::Object(object.clone()),
        Some(_) => {
            return Err(SupervisorApiError::Invalid(
                "config must be a JSON object".to_owned(),
            ));
        }
        None => default_config_value(id, tags, now),
    };
    let root = raw.as_object_mut().expect("config root is an object");
    match root.get_mut("meeting") {
        Some(Value::Object(meeting)) => {
            let missing_id = match meeting.get("id") {
                Some(Value::String(value)) if !value.trim().is_empty() => false,
                Some(Value::String(_)) | None | Some(Value::Null) => true,
                Some(_) => false,
            };
            if missing_id {
                meeting.insert("id".to_owned(), Value::String(id.to_owned()));
            }
            let missing_title = match meeting.get("title") {
                Some(Value::String(value)) if !value.trim().is_empty() => false,
                Some(Value::String(_)) | None | Some(Value::Null) => true,
                Some(_) => false,
            };
            if missing_title {
                meeting.insert("title".to_owned(), Value::String(id.to_owned()));
            }
        }
        Some(_) => {}
        None => {
            root.insert("meeting".to_owned(), default_meeting_value(id, now));
        }
    }
    root.insert(
        "meeting_tags".to_owned(),
        Value::Array(tags.iter().cloned().map(Value::String).collect()),
    );
    let loaded = MeetingConfig::from_json_value(&raw)?;
    loaded.policy()?;
    Ok(raw)
}

fn default_config_value(id: &str, tags: &[String], now: DateTime<Utc>) -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "meeting": default_meeting_value(id, now),
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "localhost",
            "base_path": "/",
            "tls": "none",
        },
        "meeting_tags": tags,
    })
}

fn default_meeting_value(id: &str, now: DateTime<Utc>) -> Value {
    let day = format!("{:04}-{:02}-{:02}", now.year(), now.month(), now.day());
    json!({
        "id": id,
        "title": id,
        "timezone": "UTC",
        "days": [day],
        "hours": { "start": "09:00", "end": "18:00" },
        "tdoc_series_prefix": "S3-26",
    })
}

fn reject_symlink_folder(folder: &std::path::Path) -> Result<(), SupervisorApiError> {
    match fs::symlink_metadata(folder) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(SupervisorApiError::Invalid(
            "session folder must not be a symlink".to_owned(),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SupervisorApiError::Internal(format!(
            "failed to inspect session folder: {error}"
        ))),
    }
}

fn rollback_created_folder(folder: &std::path::Path, existed: bool) {
    if !existed {
        let _ = fs::remove_dir_all(folder);
        return;
    }
    let Ok(entries) = fs::read_dir(folder) else {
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

fn request_sections(request: &EditSessionRequest) -> Vec<String> {
    let mut sections = BTreeSet::new();
    if let Some(Value::Object(object)) = &request.settings {
        for key in object.keys() {
            sections.insert(key.clone());
        }
    }
    if request.lineage_views.is_some() {
        sections.insert("lineage_views".to_owned());
    }
    if request.display_name.is_some() {
        sections.insert("display_name".to_owned());
    }
    sections.into_iter().collect()
}

fn load_public_settings(record: &SessionRecord) -> Option<Value> {
    let path = record.folder_path.join(CONFIG_FILENAME);
    MeetingConfig::load_path(path)
        .ok()
        .map(|loaded| SettingsView::from_loaded(&loaded).to_json_value())
}

#[derive(Default)]
struct FolderStatusData {
    settings: Option<Value>,
    counts: MeetingCounts,
    finalized: bool,
    finalized_at: Option<String>,
    export_path: Option<String>,
    reasons: Vec<String>,
}

fn collect_folder_status(record: &SessionRecord) -> FolderStatusData {
    let mut data = FolderStatusData::default();
    let config_path = record.folder_path.join(CONFIG_FILENAME);
    let loaded_config = match MeetingConfig::load_path(&config_path) {
        Ok(loaded) => {
            data.settings = Some(SettingsView::from_loaded(&loaded).to_json_value());
            Some(loaded.config)
        }
        Err(error) => {
            data.reasons
                .push(format!("meeting configuration unreadable: {error}"));
            None
        }
    };
    let db_path = record.folder_path.join(DATABASE_FILENAME);
    if db_path.is_file() {
        match open_mirko_db_read_only(&db_path) {
            Ok(connection) => {
                if let Some(config) = &loaded_config {
                    let sync_row: Result<Option<(String, Option<String>)>, rusqlite::Error> =
                        connection
                            .query_row(
                                "SELECT health, last_error FROM sync_state \
                                 WHERE source_kind = ?1 AND endpoint_id = ?2",
                                rusqlite::params![
                                    config.source.kind.as_str(),
                                    config.source.endpoint_id()
                                ],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )
                            .optional();
                    match sync_row {
                        Ok(Some((health, last_error))) if health == "degraded" => {
                            reasons_push_sync_degraded(&mut data.reasons, last_error.as_deref());
                        }
                        Ok(_) => {}
                        Err(error) => data.reasons.push(format!("sync state unreadable: {error}")),
                    }
                }
                match load_finalize_meta(&connection) {
                    Ok((finalized, finalized_at, export_path)) => {
                        data.finalized = finalized;
                        data.finalized_at = finalized_at;
                        data.export_path = export_path;
                    }
                    Err(error) => data
                        .reasons
                        .push(format!("meeting metadata unreadable: {error}")),
                }
                match load_counts(&connection) {
                    Ok(counts) => data.counts = counts,
                    Err(error) => data
                        .reasons
                        .push(format!("meeting counts unreadable: {error}")),
                }
            }
            Err(error) => data
                .reasons
                .push(format!("meeting database degraded: {error}")),
        }
    } else {
        data.reasons.push("meeting database missing".to_owned());
    }
    let control_path = record.folder_path.join(CONTROL_DB_FILENAME);
    if control_path.is_file() {
        match core_db::open_read_only(&control_path) {
            Ok(connection) => {
                match (
                    count_rows(&connection, "operations"),
                    count_rows(&connection, "events"),
                ) {
                    (Ok(operations), Ok(events)) => {
                        data.counts.operations = operations;
                        data.counts.events = events;
                    }
                    (Err(error), _) | (_, Err(error)) => data
                        .reasons
                        .push(format!("control database degraded: {error}")),
                }
            }
            Err(error) => data
                .reasons
                .push(format!("control database degraded: {error}")),
        }
    }
    data
}

fn reasons_push_sync_degraded(reasons: &mut Vec<String>, last_error: Option<&str>) {
    match last_error {
        Some(error) if !error.trim().is_empty() => {
            reasons.push(format!("sync health degraded: {error}"))
        }
        _ => reasons.push("sync health degraded".to_owned()),
    }
}

fn load_finalize_meta(
    connection: &rusqlite::Connection,
) -> rusqlite::Result<(bool, Option<String>, Option<String>)> {
    let flag = meta_value(connection, "finalized")?;
    let finalized_at = meta_value(connection, "finalized_at")?;
    let export_path = meta_value(connection, "export_path")?;
    let finalized = matches!(flag.as_deref(), Some("1") | Some("true") | Some("TRUE"));
    Ok((finalized, finalized_at, export_path))
}

fn meta_value(connection: &rusqlite::Connection, key: &str) -> rusqlite::Result<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
}

fn load_counts(connection: &rusqlite::Connection) -> rusqlite::Result<MeetingCounts> {
    Ok(MeetingCounts {
        tdocs: count_rows(connection, "tdoc")?,
        tracked: count_rows_where(connection, "tdoc", "is_tracked = 1")?,
        artifacts: count_rows(connection, "artifact")?,
        emails: count_rows(connection, "email")?,
        open_conflicts: count_rows_where(connection, "conflict", "status = 'open'")?,
        notes: count_rows(connection, "note")?,
        operations: 0,
        events: 0,
    })
}

fn count_rows(connection: &rusqlite::Connection, table: &str) -> rusqlite::Result<u64> {
    let value: i64 = connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })?;
    Ok(u64::try_from(value).unwrap_or(0))
}

fn count_rows_where(
    connection: &rusqlite::Connection,
    table: &str,
    predicate: &str,
) -> rusqlite::Result<u64> {
    let value: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE {predicate}"),
        [],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(value).unwrap_or(0))
}
