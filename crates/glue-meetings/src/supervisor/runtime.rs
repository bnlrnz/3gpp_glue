//! Supervisor runtime/service facade (S7-08).
//!
//! [`SupervisorRuntime`] owns the supervisor composition root:
//!
//! * the durable [`SupervisorRegistry`] at `paths.registry_path`;
//! * the [`TrashStore`] over `paths.sessions_dir`/`paths.trash_dir`;
//! * the [`LifecycleManager`] that spawns, adopts, stops, restarts and
//!   supervises session processes; and
//! * an optional [`SessionAdminClient`] seam for triggering operations inside a
//!   running session process.
//!
//! # Paths
//!
//! Session portable folders live at `<sessions_dir>/<session-id>` (session ids
//! are validated single path components). Supervisor-owned Unix sockets live at
//! `<state_dir>/run/sessions/<slug>.sock`, never inside the portable folder.
//! Folders are checked lexically below the sessions root on every admin
//! operation; sockets are checked below `state_dir` and against the Unix socket
//! path length bound.
//!
//! # Serialization and locks
//!
//! Admin mutations serialize per session with an advisory [`ResourceLock`]
//! named `session-admin:<id>` under `paths.locks_dir`. The lifecycle manager
//! separately serializes process transitions with `session:<id>`. Because the
//! two resource names differ, admin operations may call into the lifecycle
//! manager while holding the admin lock without self-deadlocking; lifecycle
//! supervision cycles never take the admin lock, so periodic health checks are
//! not blocked by operator calls.
//!
//! # Lifecycle and background work
//!
//! There are no background threads. A service entry point calls
//! [`SupervisorRuntime::reconcile_startup`] once at startup and
//! [`SupervisorRuntime::supervise_once`] periodically on the configured
//! `health_check_interval_secs`. [`SupervisorRuntime::shutdown`] is an
//! idempotent no-op; dropping a runtime never stops running sessions.
//!
//! # Session-internal operations
//!
//! Operation triggers ([`api`](super::api) `trigger_*`) go through the
//! [`SessionAdminClient`] trait. Runtimes built from a role config/paths use
//! [`UnixSessionAdminClient`](super::admin_client::UnixSessionAdminClient),
//! which calls the session's internal `/internal/v1/supervisor/*` endpoints
//! over the session Unix socket (the socket boundary supplies isolation; no
//! plaintext session password is needed). Tests and custom wiring may inject
//! another client through [`RuntimeParts`] / [`SupervisorRuntime::with_admin_client`].

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use thiserror::Error;

use glue_core::config::{Config, MeetingsPaths, DEFAULT_MAX_SESSIONS};
use glue_core::events::{NewEvent, Severity};
use glue_core::lock::{LockError, ResourceLock};

use super::admin_client::UnixSessionAdminClient;
use super::api::SupervisorApiError;
use super::config::{default_supervisor_socket, GeneratedSessionConfigProvider};
use super::credentials::Pbkdf2Params;
use super::lifecycle::{
    CommandSessionSpawner, LifecycleConfig, LifecycleManager, LifecycleReport,
    UnixSocketHealthProbe,
};
use super::models::{
    validate_path_text, validate_session_id, validate_slug, validate_socket_path, ModelError,
    SessionRecord,
};
use super::registry::SupervisorRegistry;
use super::trash::{TrashError, TrashStore};

/// Relative directory under `state_dir` that holds supervisor session sockets.
pub const SOCKET_RUN_DIR: &str = "run/sessions";

/// Default socket suffix for a session public slug.
pub const SOCKET_SUFFIX: &str = ".sock";

/// Alias for [`SupervisorApiError`] exported from the runtime module.
pub use super::api::SupervisorApiError as RuntimeError;

/// Typed errors returned by a [`SessionAdminClient`].
///
/// Error text must be bounded and must never include credentials, hashes or
/// plaintext session passwords.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SessionAdminError {
    /// No client is configured or the session admin transport is unavailable.
    #[error("session admin client unavailable: {0}")]
    Unavailable(String),

    /// The request was sent but failed or returned an error response.
    #[error("session admin request failed: {0}")]
    Failed(String),
}

impl SessionAdminError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable(message.into())
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

/// Optional transport seam for operations executed inside a running session.
///
/// The supervisor does not know a session's plaintext password; the real
/// authenticated transport is defined by S7-11/S7-12 and wired by S7-27.
/// Tests inject deterministic fakes.
pub trait SessionAdminClient: Send + Sync {
    /// Trigger a full sync cycle in the running session.
    fn sync(&self, session_id: &str, session: &SessionRecord) -> Result<Value, SessionAdminError>;

    /// Trigger finalization/export in the running session.
    fn finalize(
        &self,
        session_id: &str,
        session: &SessionRecord,
    ) -> Result<Value, SessionAdminError>;

    /// Trigger an artifact fetch in the running session.
    fn fetch(
        &self,
        _session_id: &str,
        _session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        Err(SessionAdminError::unavailable(
            "fetch is not supported by the configured session admin client",
        ))
    }

    /// Trigger a Markdown export in the running session.
    fn export(
        &self,
        _session_id: &str,
        _session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        Err(SessionAdminError::unavailable(
            "export is not supported by the configured session admin client",
        ))
    }
}

/// Default client used until an authenticated session transport is wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableSessionAdminClient;

impl SessionAdminClient for UnavailableSessionAdminClient {
    fn sync(
        &self,
        _session_id: &str,
        _session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        Err(SessionAdminError::unavailable(
            "no session admin client is configured",
        ))
    }

    fn finalize(
        &self,
        _session_id: &str,
        _session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        Err(SessionAdminError::unavailable(
            "no session admin client is configured",
        ))
    }
}

/// Per-session admin lock resource name (distinct from the lifecycle
/// `session:<id>` lock to avoid self-deadlocks).
pub fn admin_session_lock_resource(session_id: &str) -> String {
    format!("session-admin:{session_id}")
}

/// Resolved components for [`SupervisorRuntime::with_parts`].
pub struct RuntimeParts {
    pub paths: MeetingsPaths,
    pub registry: SupervisorRegistry,
    pub trash: TrashStore,
    pub lifecycle: LifecycleManager,
    pub admin_client: Arc<dyn SessionAdminClient>,
    pub admin_client_configured: bool,
    pub pbkdf2: Pbkdf2Params,
    pub max_sessions: usize,
    pub public_base_url: Option<String>,
}

impl RuntimeParts {
    /// Creates parts with the default unavailable admin client, production
    /// credential parameters, the default session limit and no public base URL.
    pub fn new(
        paths: MeetingsPaths,
        registry: SupervisorRegistry,
        trash: TrashStore,
        lifecycle: LifecycleManager,
    ) -> Self {
        Self {
            paths,
            registry,
            trash,
            lifecycle,
            admin_client: Arc::new(UnavailableSessionAdminClient),
            admin_client_configured: false,
            pbkdf2: Pbkdf2Params::default(),
            max_sessions: DEFAULT_MAX_SESSIONS,
            public_base_url: None,
        }
    }

    pub fn with_admin_client(mut self, client: Arc<dyn SessionAdminClient>) -> Self {
        self.admin_client = client;
        self.admin_client_configured = true;
        self
    }

    pub fn with_pbkdf2(mut self, pbkdf2: Pbkdf2Params) -> Self {
        self.pbkdf2 = pbkdf2;
        self
    }

    pub fn with_max_sessions(mut self, max_sessions: usize) -> Self {
        self.max_sessions = max_sessions.max(1);
        self
    }

    pub fn with_public_base_url(mut self, base_url: Option<String>) -> Self {
        self.public_base_url = base_url;
        self
    }
}

/// Supervisor runtime/service facade.
pub struct SupervisorRuntime {
    paths: MeetingsPaths,
    registry: SupervisorRegistry,
    trash: TrashStore,
    lifecycle: LifecycleManager,
    admin_client: Arc<dyn SessionAdminClient>,
    admin_client_configured: bool,
    pbkdf2: Pbkdf2Params,
    max_sessions: usize,
    public_base_url: Option<String>,
}

impl fmt::Debug for SupervisorRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SupervisorRuntime")
            .field("paths", &self.paths)
            .field("registry", &self.registry)
            .field("trash", &self.trash)
            .field("pbkdf2_iterations", &self.pbkdf2.iterations())
            .field("max_sessions", &self.max_sessions)
            .field("public_base_url", &self.public_base_url)
            .field("admin_client_configured", &self.has_admin_client())
            .finish_non_exhaustive()
    }
}

impl SupervisorRuntime {
    /// Builds a runtime from a full supervisor role [`Config`].
    ///
    /// Uses the default fixed-argv command spawner (`glue meeting --session
    /// <id> --config <path>`), Unix socket health probe, `/proc` process table,
    /// system clock and [`GeneratedSessionConfigProvider`] writing runtime
    /// configs under `<state_dir>/run/sessions/<slug>.toml`. Generated
    /// `supervisor_socket`/`supervisor_mail_socket` fields use
    /// `config.internal_listener` (the supervisor internal listener).
    pub fn from_config(config: &Config) -> Result<Self, SupervisorApiError> {
        config.validate().map_err(|error| {
            SupervisorApiError::Invalid(format!("invalid supervisor configuration: {error}"))
        })?;
        let paths = MeetingsPaths::from_config(config);
        let meetings = config.meetings.clone();
        let lifecycle_config = LifecycleConfig::from_meetings(meetings.as_ref(), &paths);
        let max_sessions = meetings
            .as_ref()
            .and_then(|meetings| meetings.max_sessions)
            .unwrap_or(DEFAULT_MAX_SESSIONS)
            .max(1);
        Self::from_parts_with(
            paths,
            lifecycle_config,
            max_sessions,
            config.internal_listener.clone(),
            Arc::new(CommandSessionSpawner::default()),
            Arc::new(UnixSocketHealthProbe::default()),
            None,
            Pbkdf2Params::default(),
            Arc::new(UnixSessionAdminClient::new()),
        )
    }

    /// Builds a runtime from resolved [`MeetingsPaths`] using default
    /// lifecycle limits and real process seams. Generated session runtime
    /// configs point `supervisor_socket`/`supervisor_mail_socket` at
    /// `<state_dir>/run/supervisor.sock` (the default supervisor internal
    /// listener when no full role config is available).
    pub fn from_paths(paths: &MeetingsPaths) -> Result<Self, SupervisorApiError> {
        let lifecycle_config = LifecycleConfig::from_meetings(None, paths);
        let supervisor_socket = default_supervisor_socket(paths);
        Self::from_parts_with(
            paths.clone(),
            lifecycle_config,
            DEFAULT_MAX_SESSIONS,
            supervisor_socket,
            Arc::new(CommandSessionSpawner::default()),
            Arc::new(UnixSocketHealthProbe::default()),
            None,
            Pbkdf2Params::default(),
            Arc::new(UnixSessionAdminClient::new()),
        )
    }

    /// Builds a runtime from injected parts (tests and alternate transport
    /// wiring).
    pub fn with_parts(parts: RuntimeParts) -> Result<Self, SupervisorApiError> {
        if parts.trash.sessions_root() != parts.paths.sessions_dir
            || parts.trash.trash_root() != parts.paths.trash_dir
        {
            return Err(SupervisorApiError::Invalid(
                "trash store roots must match the runtime sessions and trash paths".to_owned(),
            ));
        }
        validate_runtime_paths(&parts.paths)?;
        ensure_runtime_dirs(&parts.paths, &parts.trash)?;
        Ok(Self {
            paths: parts.paths,
            registry: parts.registry,
            trash: parts.trash,
            lifecycle: parts.lifecycle,
            admin_client: parts.admin_client,
            admin_client_configured: parts.admin_client_configured,
            pbkdf2: parts.pbkdf2,
            max_sessions: parts.max_sessions.max(1),
            public_base_url: parts.public_base_url,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts_with(
        paths: MeetingsPaths,
        lifecycle_config: LifecycleConfig,
        max_sessions: usize,
        supervisor_socket: PathBuf,
        spawner: Arc<dyn super::lifecycle::SessionSpawner>,
        probe: Arc<dyn super::lifecycle::HealthProbe>,
        public_base_url: Option<String>,
        pbkdf2: Pbkdf2Params,
        admin_client: Arc<dyn SessionAdminClient>,
    ) -> Result<Self, SupervisorApiError> {
        validate_runtime_paths(&paths)?;
        let trash = TrashStore::from_paths(&paths)?;
        ensure_runtime_dirs(&paths, &trash)?;
        let registry = SupervisorRegistry::open(&paths.registry_path)?;
        let config_provider = Arc::new(GeneratedSessionConfigProvider::new(
            paths.clone(),
            registry.clone(),
            supervisor_socket,
        ));
        let lifecycle = LifecycleManager::new(registry.clone(), lifecycle_config, spawner, probe)
            .with_config_provider(config_provider);
        Ok(Self {
            paths,
            registry,
            trash,
            lifecycle,
            admin_client,
            admin_client_configured: true,
            pbkdf2,
            max_sessions: max_sessions.max(1),
            public_base_url,
        })
    }

    /// Replaces the session admin client (builder style).
    pub fn with_admin_client(mut self, client: Arc<dyn SessionAdminClient>) -> Self {
        self.admin_client = client;
        self.admin_client_configured = true;
        self
    }

    /// Replaces credential hashing parameters (builder style; tests use a low
    /// iteration count).
    pub fn with_pbkdf2_params(mut self, params: Pbkdf2Params) -> Self {
        self.pbkdf2 = params;
        self
    }

    /// Sets the optional public base URL used to derive share links.
    pub fn with_public_base_url(mut self, base_url: Option<String>) -> Self {
        self.public_base_url = base_url;
        self
    }

    /// Resolved supervisor paths.
    pub fn paths(&self) -> &MeetingsPaths {
        &self.paths
    }

    /// Supervisor registry store.
    pub fn registry(&self) -> &SupervisorRegistry {
        &self.registry
    }

    /// Trash store over configured sessions/trash roots.
    pub fn trash_store(&self) -> &TrashStore {
        &self.trash
    }

    /// Lifecycle manager.
    pub fn lifecycle(&self) -> &LifecycleManager {
        &self.lifecycle
    }

    /// Lifecycle configuration.
    pub fn lifecycle_config(&self) -> &LifecycleConfig {
        self.lifecycle.config()
    }

    /// Supervisor health check interval in seconds.
    pub fn health_check_interval_secs(&self) -> u64 {
        self.lifecycle.config().health_check_interval_secs
    }

    /// Maximum number of non-trashed sessions.
    pub fn max_sessions(&self) -> usize {
        self.max_sessions
    }

    /// Configured credential hashing parameters.
    pub fn pbkdf2_params(&self) -> Pbkdf2Params {
        self.pbkdf2
    }

    /// Optional public base URL for share links.
    pub fn public_base_url(&self) -> Option<&str> {
        self.public_base_url.as_deref()
    }

    /// Configured session admin client.
    pub fn admin_client(&self) -> &dyn SessionAdminClient {
        self.admin_client.as_ref()
    }

    /// True when a session admin client was configured (including the default
    /// unavailable client in `with_parts`).
    pub fn has_admin_client(&self) -> bool {
        self.admin_client_configured
    }

    /// Default portable session folder path below the sessions root.
    pub fn folder_path_for(&self, session_id: &str) -> Result<PathBuf, SupervisorApiError> {
        validate_session_id(session_id)?;
        let path = self.paths.sessions_dir.join(session_id);
        super::models::validate_folder_under(&self.paths.sessions_dir, &path)?;
        Ok(path)
    }

    /// Default supervisor-owned Unix socket path for a public slug:
    /// `<state_dir>/run/sessions/<slug>.sock`.
    pub fn socket_path_for(&self, slug: &str) -> Result<PathBuf, SupervisorApiError> {
        validate_slug(slug)?;
        let path = socket_dir(&self.paths).join(format!("{slug}{SOCKET_SUFFIX}"));
        validate_socket_path(&path)?;
        Ok(path)
    }

    /// Directory holding supervisor-owned session sockets.
    pub fn socket_dir(&self) -> PathBuf {
        socket_dir(&self.paths)
    }

    /// Startup reconciliation: adopts healthy live processes, stops undesired
    /// sessions, cleans stale sockets and schedules/restarts missing sessions.
    pub fn reconcile_startup(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<LifecycleReport, SupervisorApiError> {
        Ok(self.lifecycle.reconcile_startup(now)?)
    }

    /// Periodic supervision cycle over every non-trashed session.
    pub fn supervise_once(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<LifecycleReport, SupervisorApiError> {
        Ok(self.lifecycle.supervise_once(now)?)
    }

    /// Idempotent shutdown no-op. There are no background threads to join; a
    /// dropped runtime never stops running session processes.
    pub fn shutdown(&self) {}

    /// Acquires the per-session admin lock, returning [`SupervisorApiError::Locked`]
    /// when another admin mutation is already in progress.
    pub(crate) fn acquire_admin_lock(
        &self,
        session_id: &str,
    ) -> Result<ResourceLock, SupervisorApiError> {
        let resource = admin_session_lock_resource(session_id);
        match ResourceLock::try_acquire(&self.paths.locks_dir, &resource) {
            Ok(Some(lock)) => Ok(lock),
            Ok(None) => Err(SupervisorApiError::Locked(session_id.to_owned())),
            Err(LockError::Busy { resource }) => Err(SupervisorApiError::Locked(resource)),
            Err(error) => Err(SupervisorApiError::Internal(format!(
                "failed to acquire admin lock for session {session_id}: {error}"
            ))),
        }
    }

    /// Appends one supervisor audit event to the registry event log.
    pub(crate) fn append_audit_event(
        &self,
        kind: &str,
        severity: Severity,
        session_id: &str,
        payload: Value,
    ) -> Result<(), SupervisorApiError> {
        let event = NewEvent::new(kind, super::registry::SUPERVISOR_SOURCE, severity, payload)
            .with_key(session_id);
        self.registry.append_event(&event)?;
        Ok(())
    }
}

/// Derives the default public slug for a session id: lowercase ASCII
/// alphanumerics with single `-` separators, bounded to 64 bytes, falling back
/// to `"session"`.
pub fn default_slug_for_id(id: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in id.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            if slug.len() >= 64 {
                break;
            }
            slug.push(lower);
            last_dash = false;
        } else if !last_dash && !slug.is_empty() && slug.len() < 64 {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Supervisor-owned socket directory for resolved paths.
pub fn socket_dir(paths: &MeetingsPaths) -> PathBuf {
    paths.state_dir.join(SOCKET_RUN_DIR)
}

/// Validates that `record.folder_path` is below the sessions root and
/// `record.socket_path` is a valid socket path below `state_dir`.
pub(crate) fn validate_record_paths(
    paths: &MeetingsPaths,
    record: &SessionRecord,
) -> Result<(), SupervisorApiError> {
    super::models::validate_folder_under(&paths.sessions_dir, &record.folder_path)?;
    validate_socket_path(&record.socket_path)?;
    let contained =
        glue_core::paths::ensure_under(&paths.state_dir, &record.socket_path).map_err(|error| {
            SupervisorApiError::Invalid(format!(
                "session {} socket path is outside the supervisor state directory: {error}",
                record.id
            ))
        })?;
    if contained == paths.state_dir {
        return Err(SupervisorApiError::Invalid(format!(
            "session {} socket path must be below the supervisor state directory",
            record.id
        )));
    }
    Ok(())
}

fn validate_runtime_paths(paths: &MeetingsPaths) -> Result<(), SupervisorApiError> {
    let fields: [(&'static str, &Path); 7] = [
        ("state_dir", &paths.state_dir),
        ("sessions_dir", &paths.sessions_dir),
        ("mail_store_dir", &paths.mail_store_dir),
        ("registry_path", &paths.registry_path),
        ("trash_dir", &paths.trash_dir),
        ("logs_dir", &paths.logs_dir),
        ("locks_dir", &paths.locks_dir),
    ];
    for (field, path) in fields {
        validate_path_text(field, path)?;
    }
    Ok(())
}

fn ensure_runtime_dirs(
    paths: &MeetingsPaths,
    trash: &TrashStore,
) -> Result<(), SupervisorApiError> {
    ensure_directory(&paths.state_dir, "state_dir", false)?;
    ensure_directory(&paths.sessions_dir, "sessions_dir", true)?;
    ensure_directory(&paths.logs_dir, "logs_dir", true)?;
    ensure_directory(&paths.locks_dir, "locks_dir", true)?;
    ensure_directory(&socket_dir(paths), "socket_dir", true)?;
    trash.ensure_trash_root()?;
    if let Some(parent) = paths.registry_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| {
                SupervisorApiError::Internal(format!(
                    "failed to create registry directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn ensure_directory(
    path: &Path,
    field: &'static str,
    reject_symlink: bool,
) -> Result<(), SupervisorApiError> {
    fs::create_dir_all(path).map_err(|error| {
        SupervisorApiError::Internal(format!(
            "failed to create {field} directory {}: {error}",
            path.display()
        ))
    })?;
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        SupervisorApiError::Internal(format!(
            "failed to inspect {field} directory {}: {error}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() && reject_symlink {
        return Err(SupervisorApiError::Invalid(format!(
            "{field} directory {} must not be a symlink",
            path.display()
        )));
    }
    if !metadata.is_dir() {
        return Err(SupervisorApiError::Invalid(format!(
            "{field} path {} is not a directory",
            path.display()
        )));
    }
    Ok(())
}

impl From<ModelError> for SupervisorApiError {
    fn from(error: ModelError) -> Self {
        SupervisorApiError::Invalid(error.to_string())
    }
}

impl From<TrashError> for SupervisorApiError {
    fn from(error: TrashError) -> Self {
        SupervisorApiError::Trash(error)
    }
}
