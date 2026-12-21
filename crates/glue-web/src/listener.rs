//! Unix/TCP listener binding and role server lifecycle.
//!
//! `bind_listener` creates parent directories, replaces only a stale socket
//! file when the path already exists, and sets Unix socket mode `0660`.
//! `serve_bound_listeners` / `serve_public_and_internal` run the public and
//! internal routers until the supplied shutdown future resolves, then clean up
//! Unix sockets.

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::Router;
use glue_core::config::{Config, ListenerSpec};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::error::WebError;
use crate::RoleApp;

/// Actual bound address of a listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundAddr {
    Unix(PathBuf),
    Tcp(SocketAddr),
}

impl fmt::Display for BoundAddr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BoundAddr::Unix(path) => write!(formatter, "unix:{}", path.display()),
            BoundAddr::Tcp(address) => write!(formatter, "{address}"),
        }
    }
}

enum BoundInner {
    Unix {
        listener: UnixListener,
        path: PathBuf,
    },
    Tcp {
        listener: TcpListener,
        address: SocketAddr,
    },
}

/// A bound listener that removes its Unix socket path when dropped or after
/// graceful shutdown.
pub struct BoundListener {
    inner: Option<BoundInner>,
}

impl BoundListener {
    /// The actual bound address (including the assigned port when binding TCP
    /// port `0`).
    pub fn address(&self) -> BoundAddr {
        match self.inner.as_ref() {
            Some(BoundInner::Unix { path, .. }) => BoundAddr::Unix(path.clone()),
            Some(BoundInner::Tcp { address, .. }) => BoundAddr::Tcp(*address),
            None => unreachable!("bound listener is consumed only by serve"),
        }
    }

    /// Serves a router on this listener until `shutdown` resolves.
    pub async fn serve<F>(mut self, router: Router, shutdown: F) -> Result<(), WebError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let inner = self.inner.take().ok_or(WebError::ListenerConsumed)?;
        match inner {
            BoundInner::Unix { listener, path } => {
                let _cleanup = UnixSocketGuard { path };
                axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown)
                    .await
                    .map_err(WebError::Serve)
            }
            BoundInner::Tcp { listener, .. } => axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await
                .map_err(WebError::Serve),
        }
    }
}

impl Drop for BoundListener {
    fn drop(&mut self) {
        if let Some(BoundInner::Unix { path, .. }) = &self.inner {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct UnixSocketGuard {
    path: PathBuf,
}

impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Binds a Unix or TCP listener from a validated config spec.
pub async fn bind_listener(spec: &ListenerSpec) -> Result<BoundListener, WebError> {
    match spec {
        ListenerSpec::Unix(path) => bind_unix(path),
        ListenerSpec::Tcp { host, port } => {
            let listener = TcpListener::bind((host.as_str(), *port))
                .await
                .map_err(|source| WebError::Bind {
                    spec: spec.to_string(),
                    source,
                })?;
            let address = listener
                .local_addr()
                .map_err(|source| WebError::LocalAddr {
                    spec: spec.to_string(),
                    source,
                })?;
            Ok(BoundListener {
                inner: Some(BoundInner::Tcp { listener, address }),
            })
        }
    }
}

fn bind_unix(path: &Path) -> Result<BoundListener, WebError> {
    use std::os::unix::fs::FileTypeExt;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|source| WebError::ListenerIo {
                action: "create parent directory for Unix listener at",
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }

    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_socket() {
                std::fs::remove_file(path).map_err(|source| WebError::ListenerIo {
                    action: "remove stale Unix socket at",
                    path: path.to_path_buf(),
                    source,
                })?;
            } else {
                return Err(WebError::NonSocketPath {
                    path: path.to_path_buf(),
                });
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(WebError::ListenerIo {
                action: "inspect Unix listener path at",
                path: path.to_path_buf(),
                source,
            })
        }
    }

    let listener = UnixListener::bind(path).map_err(|source| WebError::Bind {
        spec: format!("unix:{}", path.display()),
        source,
    })?;

    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o660);
        if let Err(source) = std::fs::set_permissions(path, permissions) {
            let _ = std::fs::remove_file(path);
            return Err(WebError::ListenerIo {
                action: "set mode 0660 on Unix socket at",
                path: path.to_path_buf(),
                source,
            });
        }
    }

    Ok(BoundListener {
        inner: Some(BoundInner::Unix {
            listener,
            path: path.to_path_buf(),
        }),
    })
}

/// Listeners bound from a role configuration.
pub struct BoundListeners {
    pub public: Option<BoundListener>,
    pub internal: BoundListener,
}

impl BoundListeners {
    pub fn public_addr(&self) -> Option<BoundAddr> {
        self.public.as_ref().map(BoundListener::address)
    }

    pub fn internal_addr(&self) -> BoundAddr {
        self.internal.address()
    }
}

/// Binds the configured public (if any) and internal listeners.
pub async fn bind_config_listeners(config: &Config) -> Result<BoundListeners, WebError> {
    let public = match &config.public_listener {
        Some(spec) => Some(bind_listener(spec).await?),
        None => None,
    };
    let internal = match bind_listener(&ListenerSpec::Unix(config.internal_listener.clone())).await
    {
        Ok(listener) => listener,
        Err(error) => {
            drop(public);
            return Err(error);
        }
    };
    Ok(BoundListeners { public, internal })
}

async fn wait_for_shutdown(mut receiver: watch::Receiver<bool>) {
    if *receiver.borrow() {
        return;
    }
    while receiver.changed().await.is_ok() {
        if *receiver.borrow() {
            return;
        }
    }
}

/// Serves already-bound listeners until `shutdown` resolves, then removes
/// Unix sockets.
pub async fn serve_bound_listeners<F>(
    listeners: BoundListeners,
    app: RoleApp,
    shutdown: F,
) -> Result<(), WebError>
where
    F: Future<Output = ()>,
{
    let BoundListeners {
        public: public_listener,
        internal: internal_listener,
    } = listeners;

    let public_pair = match (public_listener, app.public) {
        (Some(listener), Some(router)) => Some((listener, router)),
        (Some(listener), None) => {
            let address = listener.address().to_string();
            drop(listener);
            drop(internal_listener);
            return Err(WebError::MissingPublicRouter(address));
        }
        (None, _) => None,
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    if let Some((listener, router)) = public_pair {
        let receiver = shutdown_rx.clone();
        tasks.spawn(async move { listener.serve(router, wait_for_shutdown(receiver)).await });
    }
    {
        let receiver = shutdown_rx.clone();
        tasks.spawn(async move {
            internal_listener
                .serve(app.internal, wait_for_shutdown(receiver))
                .await
        });
    }
    drop(shutdown_rx);

    let mut shutdown = std::pin::pin!(shutdown);
    let mut shutdown_started = false;
    let mut first_error: Option<WebError> = None;

    while !tasks.is_empty() {
        tokio::select! {
            _ = &mut shutdown, if !shutdown_started => {
                shutdown_started = true;
                let _ = shutdown_tx.send(true);
            }
            joined = tasks.join_next() => {
                match joined {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(error))) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                        if !shutdown_started {
                            shutdown_started = true;
                            let _ = shutdown_tx.send(true);
                        }
                    }
                    Some(Err(error)) => {
                        if first_error.is_none() {
                            first_error = Some(WebError::Join(error.to_string()));
                        }
                        if !shutdown_started {
                            shutdown_started = true;
                            let _ = shutdown_tx.send(true);
                        }
                    }
                    None => break,
                }
            }
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Binds the listeners from `app.state.config()` and serves the role until
/// `shutdown` resolves.
pub async fn serve_public_and_internal<F>(app: RoleApp, shutdown: F) -> Result<(), WebError>
where
    F: Future<Output = ()>,
{
    let listeners = bind_config_listeners(app.state.config()).await?;
    serve_bound_listeners(listeners, app, shutdown).await
}
