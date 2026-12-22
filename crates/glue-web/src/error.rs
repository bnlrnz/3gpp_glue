//! Typed errors returned by the web composition and listener modules.

use std::path::PathBuf;

use thiserror::Error;

/// Errors from building role routers, resolving credentials or binding and
/// serving HTTP listeners.
///
/// Error messages never contain a resolved secret value; credential errors
/// carry only the configuration reference and the underlying failure text.
#[derive(Debug, Error)]
pub enum WebError {
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("operator authentication is required for role `{0}` but `[auth]` is not configured")]
    MissingAuth(String),

    #[error("failed to resolve operator credential for role `{role}` ({reference}): {message}")]
    Credential {
        role: String,
        reference: String,
        message: String,
    },

    #[error("failed to initialize the Hub runtime: {0}")]
    HubRuntime(String),

    #[error("failed to initialize the Specs runtime: {0}")]
    SpecsRuntime(String),

    #[error("failed to initialize the SCAS runtime: {0}")]
    ScasRuntime(String),

    #[error("failed to initialize the Stats runtime: {0}")]
    StatsRuntime(String),

    #[error("failed to initialize the SA3 runtime: {0}")]
    Sa3Runtime(String),

    #[error("failed to initialize the Session runtime: {0}")]
    SessionRuntime(String),

    #[error("failed to initialize the Supervisor runtime: {0}")]
    SupervisorRuntime(String),

    #[error("failed to initialize the Mail service: {0}")]
    MailService(String),

    #[error("failed to bind listener {spec}: {source}")]
    Bind {
        spec: String,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to {action} {}: {source}", path.display())]
    ListenerIo {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("refusing to replace non-socket path {} for a Unix listener", path.display())]
    NonSocketPath { path: PathBuf },

    #[error("failed to read local address for {spec}: {source}")]
    LocalAddr {
        spec: String,
        #[source]
        source: std::io::Error,
    },

    #[error("public listener {0} is configured but the role has no public router")]
    MissingPublicRouter(String),

    #[error("listener has already been consumed")]
    ListenerConsumed,

    #[error("HTTP server error: {0}")]
    Serve(#[source] std::io::Error),

    #[error("server task failed: {0}")]
    Join(String),
}
