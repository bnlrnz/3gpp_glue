//! Shared application state: loaded config, resolved operator credential and
//! the in-memory operator session store.
//!
//! Session IDs and CSRF tokens are generated from the OS random source. The
//! credential and session values are held behind a redacted `Debug`
//! implementation so they cannot be accidentally logged.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use glue_core::config::{AuthConfig, Config, Role};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::consumer::UnixCentralMailClient;
use glue_meetings::mail::service::CentralMailService;
use glue_meetings::runtime::SessionRuntime;
use glue_meetings::supervisor::runtime::SupervisorRuntime;
use glue_sa3::Sa3Runtime;
use glue_scas::operations::ScasRuntime;
use glue_scas::ScasPaths;
use glue_specs::{EnvMap, SpecsRuntime};
use glue_stats::StatsRuntime;

use crate::auth::constant_time_eq;
use crate::error::WebError;
use crate::hub::HubRuntime;

/// Lifetime of an operator/anonymous browser session (12 hours).
pub const SESSION_TTL_SECONDS: u64 = 12 * 60 * 60;
const SESSION_TTL: Duration = Duration::from_secs(SESSION_TTL_SECONDS);

/// Resolved operator credential with a redacting `Debug` implementation.
pub(crate) struct OperatorCredential(String);

impl OperatorCredential {
    fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn verify(&self, candidate: &str) -> bool {
        constant_time_eq(&self.0, candidate)
    }
}

impl fmt::Debug for OperatorCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OperatorCredential(<redacted>)")
    }
}

/// A server-side operator/anonymous session.
#[derive(Clone)]
pub struct Session {
    authenticated: bool,
    csrf_token: String,
    expires_at: Instant,
}

impl Session {
    fn new(authenticated: bool) -> Self {
        Self {
            authenticated,
            csrf_token: random_token(),
            expires_at: Instant::now() + SESSION_TTL,
        }
    }

    /// Whether this session has completed operator login.
    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    /// The CSRF token bound to this session.
    pub fn csrf_token(&self) -> &str {
        &self.csrf_token
    }

    fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("authenticated", &self.authenticated)
            .field("csrf_token", &"<redacted>")
            .finish()
    }
}

pub(crate) struct NewSession {
    pub(crate) id: String,
    pub(crate) session: Session,
}

pub(crate) struct Inner {
    config: Config,
    credential: Option<OperatorCredential>,
    sessions: Mutex<HashMap<String, Session>>,
    hub: Option<Arc<HubRuntime>>,
    specs: Option<Arc<SpecsRuntime>>,
    scas: Option<Arc<ScasPaths>>,
    scas_runtime: Option<Arc<ScasRuntime>>,
    stats: Option<Arc<StatsRuntime>>,
    sa3: Option<Arc<Sa3Runtime>>,
    session: Option<Arc<SessionRuntime>>,
    supervisor: Option<Arc<SupervisorRuntime>>,
    mail: Option<Arc<CentralMailService>>,
}

/// Cloneable shared state for all role routers.
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

impl AppState {
    /// Builds state from a validated role configuration, resolving the operator
    /// credential when `[auth]` is present.
    ///
    /// Required roles fail closed when auth is missing, the secret reference
    /// cannot be resolved, or the resolved value is empty. When `role` is
    /// `specs` the role runtime is assembled from config and the process
    /// environment.
    pub fn from_config(config: Config) -> Result<Self, WebError> {
        Self::from_config_with_runtimes(config, None, None, None, None, None, None, None)
    }

    /// Like [`Self::from_config`], with an optional pre-built Specs runtime
    /// for embedding/tests. Passing `None` for role `specs` assembles the
    /// runtime from config and the process environment as usual.
    pub fn from_config_with_specs(
        config: Config,
        specs: Option<SpecsRuntime>,
    ) -> Result<Self, WebError> {
        Self::from_config_with_runtimes(config, specs, None, None, None, None, None, None)
    }

    /// Like [`Self::from_config`], with optional pre-resolved SCAS paths for
    /// embedding/tests. Passing `None` for role `scas` resolves canonical
    /// paths from config and the process environment (`SCAS_DB`,
    /// `SCAS_UPDATE_LOG`).
    pub fn from_config_with_scas_paths(
        config: Config,
        scas_paths: impl Into<Option<ScasPaths>>,
    ) -> Result<Self, WebError> {
        Self::from_config_with_runtimes(
            config,
            None,
            scas_paths.into(),
            None,
            None,
            None,
            None,
            None,
        )
    }

    /// Like [`Self::from_config`], with an optional pre-built Stats runtime
    /// for embedding/tests. Passing `None` for role `stats` assembles the
    /// runtime from config and the process environment (`GPPSTATS_*` legacy
    /// fallbacks). Supplying a Stats runtime for any other role is rejected.
    pub fn from_config_with_stats(
        config: Config,
        stats: Option<StatsRuntime>,
    ) -> Result<Self, WebError> {
        Self::from_config_with_runtimes(config, None, None, stats, None, None, None, None)
    }

    /// Like [`Self::from_config`], with an optional pre-built SA3 runtime for
    /// embedding/tests. Passing `None` for role `sa3` assembles the runtime
    /// from config; supplying an SA3 runtime for any other role is rejected.
    pub fn from_config_with_sa3(config: Config, sa3: Option<Sa3Runtime>) -> Result<Self, WebError> {
        Self::from_config_with_runtimes(config, None, None, None, sa3, None, None, None)
    }

    /// Like [`Self::from_config`], with an optional pre-built Session runtime
    /// for embedding/tests. Passing `None` for role `session` opens the
    /// portable meeting folder at `config.state_dir` and builds the runtime
    /// there; supplying a Session runtime for any other role is rejected.
    /// Role `session` fails closed when no `[auth]` credential is configured.
    pub fn from_config_with_session(
        config: Config,
        session: Option<SessionRuntime>,
    ) -> Result<Self, WebError> {
        Self::from_config_with_runtimes(config, None, None, None, None, session, None, None)
    }

    /// Like [`Self::from_config`], with an optional pre-built Supervisor
    /// runtime for embedding/tests. Passing `None` for role
    /// `meetings-supervisor` assembles the runtime from config; supplying a
    /// Supervisor runtime for any other role is rejected.
    ///
    /// State construction only opens the supervisor registry and ensures its
    /// state directories exist. It never spawns session processes and starts no
    /// background supervision loop; the service entry point calls
    /// [`SupervisorRuntime::reconcile_startup`] once at startup and
    /// [`SupervisorRuntime::supervise_once`] periodically (S7-26/S7-27).
    pub fn from_config_with_supervisor(
        config: Config,
        supervisor: Option<SupervisorRuntime>,
    ) -> Result<Self, WebError> {
        Self::from_config_with_supervisor_and_mail(config, supervisor, None)
    }

    /// Like [`Self::from_config_with_supervisor`], with an optional pre-built
    /// central mail service for embedding/tests. Passing `None` for role
    /// `meetings-supervisor` opens the central mail store under the resolved
    /// `[meetings]` mail store directory; supplying a mail service for any
    /// other role is rejected.
    ///
    /// State construction only opens the store/schema and never starts the
    /// background mail scan worker or runs an initial scan. Startup wiring of
    /// the worker is owned by the service entry point (S7-26/S7-27); operator
    /// requests can also start/stop it explicitly via the internal mail API.
    pub fn from_config_with_supervisor_and_mail(
        config: Config,
        supervisor: Option<SupervisorRuntime>,
        mail: Option<CentralMailService>,
    ) -> Result<Self, WebError> {
        Self::from_config_with_runtimes(config, None, None, None, None, None, supervisor, mail)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_config_with_runtimes(
        config: Config,
        specs: Option<SpecsRuntime>,
        scas_paths: Option<ScasPaths>,
        stats: Option<StatsRuntime>,
        sa3: Option<Sa3Runtime>,
        session: Option<SessionRuntime>,
        supervisor: Option<SupervisorRuntime>,
        mail: Option<CentralMailService>,
    ) -> Result<Self, WebError> {
        let credential = match &config.auth {
            Some(auth) => {
                let reference = auth.operator_credential.reference();
                let value =
                    auth.operator_credential
                        .resolve()
                        .map_err(|error| WebError::Credential {
                            role: config.role.as_str().to_owned(),
                            reference: reference.clone(),
                            message: error.to_string(),
                        })?;
                if value.trim().is_empty() {
                    return Err(WebError::Credential {
                        role: config.role.as_str().to_owned(),
                        reference,
                        message: "resolved secret is empty".to_owned(),
                    });
                }
                Some(OperatorCredential::new(value))
            }
            None => None,
        };

        if config.role.requires_operator_auth() && credential.is_none() {
            return Err(WebError::MissingAuth(config.role.as_str().to_owned()));
        }
        if config.role == Role::Session && credential.is_none() {
            return Err(WebError::MissingAuth(config.role.as_str().to_owned()));
        }

        let hub = if config.role == Role::Hub {
            Some(Arc::new(
                HubRuntime::from_config(&config)
                    .map_err(|error| WebError::HubRuntime(error.to_string()))?,
            ))
        } else {
            None
        };

        let specs = if config.role == Role::Specs {
            let runtime = match specs {
                Some(runtime) => runtime,
                None => SpecsRuntime::from_config(&config, &EnvMap::from_process_env())
                    .map_err(|error| WebError::SpecsRuntime(error.to_string()))?,
            };
            Some(Arc::new(runtime))
        } else {
            if specs.is_some() {
                return Err(WebError::InvalidConfig(
                    "a Specs runtime was supplied for a non-specs role".to_owned(),
                ));
            }
            None
        };

        let (scas, scas_runtime) = if config.role == Role::Scas {
            let runtime = match scas_paths {
                Some(paths) => ScasRuntime::from_paths(paths)
                    .map_err(|error| WebError::ScasRuntime(error.to_string()))?,
                None => ScasRuntime::from_config(&config)
                    .map_err(|error| WebError::ScasRuntime(error.to_string()))?,
            };
            let paths = runtime.paths().clone();
            (Some(Arc::new(paths)), Some(Arc::new(runtime)))
        } else {
            if scas_paths.is_some() {
                return Err(WebError::InvalidConfig(
                    "SCAS paths were supplied for a non-scas role".to_owned(),
                ));
            }
            (None, None)
        };

        let stats = if config.role == Role::Stats {
            let runtime = match stats {
                Some(runtime) => runtime,
                None => StatsRuntime::from_config(&config)
                    .map_err(|error| WebError::StatsRuntime(error.to_string()))?,
            };
            Some(Arc::new(runtime))
        } else {
            if stats.is_some() {
                return Err(WebError::InvalidConfig(
                    "a Stats runtime was supplied for a non-stats role".to_owned(),
                ));
            }
            None
        };

        let sa3 = if config.role == Role::Sa3 {
            let runtime = match sa3 {
                Some(runtime) => runtime,
                None => Sa3Runtime::from_config(&config)
                    .map_err(|error| WebError::Sa3Runtime(error.to_string()))?,
            };
            Some(Arc::new(runtime))
        } else {
            if sa3.is_some() {
                return Err(WebError::InvalidConfig(
                    "an SA3 runtime was supplied for a non-sa3 role".to_owned(),
                ));
            }
            None
        };

        let session = if config.role == Role::Session {
            let mut runtime = match session {
                Some(runtime) => runtime,
                None => {
                    let folder = MeetingFolder::open(&config.state_dir)
                        .map_err(|error| WebError::SessionRuntime(error.to_string()))?;
                    SessionRuntime::from_folder(folder)
                        .map_err(|error| WebError::SessionRuntime(error.to_string()))?
                }
            };
            if runtime.central_mail_client().is_none() {
                if let Some(socket) = config.meetings.as_ref().and_then(|meetings| {
                    meetings
                        .supervisor_mail_socket
                        .as_ref()
                        .or(meetings.supervisor_socket.as_ref())
                }) {
                    runtime = runtime.with_central_mail_client(Arc::new(
                        UnixCentralMailClient::new(socket.clone()),
                    ));
                }
            }
            Some(Arc::new(runtime))
        } else {
            if session.is_some() {
                return Err(WebError::InvalidConfig(
                    "a Session runtime was supplied for a non-session role".to_owned(),
                ));
            }
            None
        };

        let supervisor = if config.role == Role::MeetingsSupervisor {
            let runtime = match supervisor {
                Some(runtime) => runtime,
                None => SupervisorRuntime::from_config(&config)
                    .map_err(|error| WebError::SupervisorRuntime(error.to_string()))?,
            };
            Some(Arc::new(runtime))
        } else {
            if supervisor.is_some() {
                return Err(WebError::InvalidConfig(
                    "a Supervisor runtime was supplied for a non-meetings-supervisor role"
                        .to_owned(),
                ));
            }
            None
        };

        let mail = if config.role == Role::MeetingsSupervisor {
            let service = match mail {
                Some(service) => service,
                None => CentralMailService::from_config(&config)
                    .map_err(|error| WebError::MailService(error.to_string()))?,
            };
            Some(Arc::new(service))
        } else {
            if mail.is_some() {
                return Err(WebError::InvalidConfig(
                    "a Mail service was supplied for a non-meetings-supervisor role".to_owned(),
                ));
            }
            None
        };

        Ok(Self {
            inner: Arc::new(Inner {
                config,
                credential,
                sessions: Mutex::new(HashMap::new()),
                hub,
                specs,
                scas,
                scas_runtime,
                stats,
                sa3,
                session,
                supervisor,
                mail,
            }),
        })
    }

    /// Hub runtime, present only for the Hub role.
    pub fn hub(&self) -> Option<&Arc<HubRuntime>> {
        self.inner.hub.as_ref()
    }

    /// Specs runtime, present only for the Specs role.
    pub fn specs_runtime(&self) -> Option<&Arc<SpecsRuntime>> {
        self.inner.specs.as_ref()
    }

    /// Resolved SCAS paths, present only for the SCAS role.
    pub fn scas_paths(&self) -> Option<&Arc<ScasPaths>> {
        self.inner.scas.as_ref()
    }

    /// SCAS role runtime (control store and bounded task runner), present only
    /// for the SCAS role.
    pub fn scas_runtime(&self) -> Option<&Arc<ScasRuntime>> {
        self.inner.scas_runtime.as_ref()
    }

    /// Stats role runtime (control store, immutable run store and typed
    /// operations), present only for the Stats role.
    pub fn stats_runtime(&self) -> Option<&Arc<StatsRuntime>> {
        self.inner.stats.as_ref()
    }

    /// SA3 role runtime (control store, archive client, index cache and
    /// selected-meeting state), present only for the SA3 role.
    pub fn sa3_runtime(&self) -> Option<&Arc<Sa3Runtime>> {
        self.inner.sa3.as_ref()
    }

    /// Mirko session runtime (portable meeting folder, typed operations,
    /// sync/fetch/export, artifact store and sidecar control log), present
    /// only for the Session role.
    pub fn session_runtime(&self) -> Option<&Arc<SessionRuntime>> {
        self.inner.session.as_ref()
    }

    /// Alias for [`Self::session_runtime`].
    pub fn meeting_runtime(&self) -> Option<&Arc<SessionRuntime>> {
        self.session_runtime()
    }

    /// Meetings supervisor runtime (registry, lifecycle manager, trash store
    /// and session admin client), present only for the
    /// `meetings-supervisor` role.
    pub fn supervisor_runtime(&self) -> Option<&Arc<SupervisorRuntime>> {
        self.inner.supervisor.as_ref()
    }

    /// Supervisor-owned central shared mail service (store, named sources,
    /// ingestion, health and explicit prune), present only for the
    /// `meetings-supervisor` role.
    pub fn mail_service(&self) -> Option<&Arc<CentralMailService>> {
        self.inner.mail.as_ref()
    }

    /// The role configuration used to build this state.
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// The process role.
    pub fn role(&self) -> Role {
        self.inner.config.role
    }

    /// Operator auth configuration, when the role has it enabled.
    pub fn auth_config(&self) -> Option<&AuthConfig> {
        self.inner.config.auth.as_ref()
    }

    /// Whether a non-empty operator credential is loaded.
    pub fn has_operator_credential(&self) -> bool {
        self.inner.credential.is_some()
    }

    /// Constant-time check of a candidate operator token.
    pub fn verify_operator_token(&self, candidate: &str) -> bool {
        match &self.inner.credential {
            Some(credential) => credential.verify(candidate),
            None => false,
        }
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<String, Session>> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn prune_expired(sessions: &mut HashMap<String, Session>, now: Instant) {
        sessions.retain(|_, session| !session.is_expired(now));
    }

    pub(crate) fn session_for_id(&self, id: &str) -> Option<(String, Session)> {
        let mut sessions = self.sessions();
        let now = Instant::now();
        match sessions.get(id) {
            Some(session) if !session.is_expired(now) => Some((id.to_owned(), session.clone())),
            Some(_) => {
                sessions.remove(id);
                None
            }
            None => None,
        }
    }

    pub(crate) fn session_for_headers(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> Option<(String, Session)> {
        let auth = self.inner.config.auth.as_ref()?;
        let id = crate::cookies::cookie_value(headers, &auth.cookie_name)?;
        self.session_for_id(&id)
    }

    pub(crate) fn create_anonymous_session(&self) -> NewSession {
        let mut sessions = self.sessions();
        let now = Instant::now();
        Self::prune_expired(&mut sessions, now);
        let id = loop {
            let candidate = random_token();
            if !sessions.contains_key(&candidate) {
                break candidate;
            }
        };
        let session = Session::new(false);
        sessions.insert(id.clone(), session.clone());
        NewSession { id, session }
    }

    pub(crate) fn rotate_to_operator(&self, previous_id: Option<&str>) -> NewSession {
        let mut sessions = self.sessions();
        let now = Instant::now();
        Self::prune_expired(&mut sessions, now);
        if let Some(previous_id) = previous_id {
            sessions.remove(previous_id);
        }
        let id = loop {
            let candidate = random_token();
            if !sessions.contains_key(&candidate) {
                break candidate;
            }
        };
        let session = Session::new(true);
        sessions.insert(id.clone(), session.clone());
        NewSession { id, session }
    }

    pub(crate) fn remove_session(&self, id: &str) {
        self.sessions().remove(id);
    }
}

/// Generates a 256-bit opaque token encoded as lowercase hex.
pub(crate) fn random_token() -> String {
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes).expect("operating system random source unavailable");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[usize::from(byte >> 4)] as char);
        output.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_credential_debug_is_redacted() {
        let secret = "super-secret-token-value";
        let credential = OperatorCredential::new(secret.to_owned());
        let rendered = format!("{credential:?}");
        assert!(!rendered.contains(secret));
        assert!(rendered.contains("redacted"));
        assert!(credential.verify(secret));
        assert!(!credential.verify("wrong-token"));
    }
}
