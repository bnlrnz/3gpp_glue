//! Specs role runtime assembly, catalog seed handling and startup
//! reconciliation.
//!
//! [`SpecsRuntime`] owns the archive index, optional watcher thread, control
//! database/task runner and fetch operations service for one Specs process.
//! Startup creates the role state directories, seeds the catalog when missing,
//! performs the initial synchronous scan, starts the watcher when enabled and
//! reconciles orphaned operations. Only fatal configuration, directory,
//! catalog-write or task-runner failures abort startup; index scan errors are
//! recorded in [`crate::store::IndexStatus`] and reconciliation failures are
//! retained for diagnostics.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use glue_3gpp::downloader::{DocConverter, SofficeConverter};
use glue_3gpp::{
    merge_packaged_seed, Catalog, CatalogError, NativeTransport, RemoteTransport, TransportConfig,
    TransportEndpoint, TransportError,
};
use glue_core::config::Config;
use glue_core::FsError;
use thiserror::Error;

use crate::config::{EnvMap, SpecsSettings, SpecsSettingsError};
use crate::events::{diff_events, ScanBaseline};
use crate::fetch::{ReconcileSummary, SpecsOperations};
use crate::operations::SpecsOpsError;
use crate::store::{IndexStatus, ScanListener, ScanUpdate, SpecIndex};
use crate::watcher::{start_watcher, WatcherHandle};

/// Outcome of catalog seed handling at startup or merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogSeedOutcome {
    /// The catalog file was missing and was created from the packaged seed.
    Created { entries: usize },
    /// The catalog file already existed and was left untouched.
    Existing,
    /// The packaged seed was merged into the existing catalog.
    Merged { entries: usize, changed: bool },
}

/// Typed errors from catalog seed handling.
#[derive(Debug, Error)]
pub enum CatalogSeedError {
    #[error("failed to load the packaged seed catalog: {0}")]
    Seed(#[from] CatalogError),

    #[error("failed to create catalog directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to inspect catalog {path}: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to write catalog {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: FsError,
    },

    #[error("existing catalog {path} is malformed: {message}")]
    MalformedExisting { path: PathBuf, message: String },
}

/// Create the catalog from the packaged seed when the file is missing.
///
/// Missing parent directories are created. An existing file is never parsed
/// or overwritten here; the index scan surfaces malformed catalog errors.
pub fn ensure_seed_catalog(
    catalog_path: impl AsRef<Path>,
) -> Result<CatalogSeedOutcome, CatalogSeedError> {
    let catalog_path = catalog_path.as_ref();
    match fs::metadata(catalog_path) {
        Ok(_) => return Ok(CatalogSeedOutcome::Existing),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(CatalogSeedError::Inspect {
                path: catalog_path.to_path_buf(),
                source,
            });
        }
    }

    ensure_catalog_parent(catalog_path)?;
    let seed = Catalog::packaged_seed()?;
    let entries = seed.count();
    seed.write_to(catalog_path)
        .map_err(|source| CatalogSeedError::Write {
            path: catalog_path.to_path_buf(),
            source,
        })?;
    Ok(CatalogSeedOutcome::Created { entries })
}

/// Merge the packaged seed into an existing catalog (Nix `preStart`
/// semantics: existing entries win, packaged seed fills gaps, series is the
/// sorted union and the newer `generated_at` wins).
///
/// A missing file is created from the seed. A malformed existing file returns
/// [`CatalogSeedError::MalformedExisting`] and is left untouched so callers
/// can log the problem without destroying user data.
pub fn merge_seed_catalog(
    catalog_path: impl AsRef<Path>,
) -> Result<CatalogSeedOutcome, CatalogSeedError> {
    let catalog_path = catalog_path.as_ref();
    match fs::metadata(catalog_path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return ensure_seed_catalog(catalog_path);
        }
        Err(source) => {
            return Err(CatalogSeedError::Inspect {
                path: catalog_path.to_path_buf(),
                source,
            });
        }
    }

    let load = Catalog::load_tolerant(catalog_path);
    if let Some(error) = load.error {
        return Err(CatalogSeedError::MalformedExisting {
            path: catalog_path.to_path_buf(),
            message: error,
        });
    }
    let existing = load.catalog;
    let packaged = Catalog::packaged_seed()?;
    let merged = merge_packaged_seed(&packaged, Some(&existing));
    let entries = merged.count();
    if merged == existing {
        return Ok(CatalogSeedOutcome::Merged {
            entries,
            changed: false,
        });
    }
    ensure_catalog_parent(catalog_path)?;
    merged
        .write_to(catalog_path)
        .map_err(|source| CatalogSeedError::Write {
            path: catalog_path.to_path_buf(),
            source,
        })?;
    Ok(CatalogSeedOutcome::Merged {
        entries,
        changed: true,
    })
}

fn ensure_catalog_parent(catalog_path: &Path) -> Result<(), CatalogSeedError> {
    if let Some(parent) = catalog_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|source| CatalogSeedError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

/// Typed fatal errors assembling the Specs runtime.
#[derive(Debug, Error)]
pub enum SpecsRuntimeError {
    #[error(transparent)]
    Settings(#[from] SpecsSettingsError),

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Seed(#[from] CatalogSeedError),

    #[error("failed to build remote transport: {0}")]
    Transport(#[from] TransportError),

    #[error("failed to create Specs operations service: {0}")]
    Operations(#[from] SpecsOpsError),
}

/// Assembled Specs role runtime: index, watcher, operations service and
/// resolved settings.
///
/// The runtime is `Send + Sync` and intended to be stored in an `Arc` by the
/// HTTP/CLI role wiring. Dropping it stops and joins the watcher and shuts
/// down the task runner.
pub struct SpecsRuntime {
    settings: SpecsSettings,
    index: Arc<SpecIndex>,
    operations: SpecsOperations,
    watcher: Mutex<Option<WatcherHandle>>,
    seed_outcome: Option<CatalogSeedOutcome>,
    reconcile_summary: Option<ReconcileSummary>,
    reconcile_error: Option<String>,
}

impl SpecsRuntime {
    /// Assemble the runtime from a shared config and environment map.
    ///
    /// When `SPEC_DOWNLOADER` is non-empty a native HTTPS transport targeting
    /// `https://www.3gpp.org` is constructed (no connection is made during
    /// construction). The optional `soffice` converter is discovered from
    /// `PATH`; a missing converter is not an error.
    pub fn from_config(config: &Config, env: &EnvMap) -> Result<Self, SpecsRuntimeError> {
        let settings = SpecsSettings::from_config_and_env(config, env)?;
        let transport: Option<Arc<dyn RemoteTransport>> = if settings.fetch_enabled {
            let transport_config = TransportConfig::new(TransportEndpoint::Http {
                base_url: settings.transport_base_url.clone(),
            });
            let transport = NativeTransport::new(transport_config)?;
            Some(Arc::new(transport))
        } else {
            None
        };
        let converter: Option<Arc<dyn DocConverter>> =
            SofficeConverter::discover().map(|converter| Arc::new(converter) as _);
        Self::from_settings(settings, transport, converter)
    }

    /// Assemble the runtime from resolved settings with explicit transport and
    /// converter overrides.
    ///
    /// Passing `None` for the transport leaves the fetch capability disabled;
    /// passing a transport (including a test fake) enables it. The provided
    /// converter overrides `soffice` discovery.
    pub fn from_settings(
        settings: SpecsSettings,
        transport: Option<Arc<dyn RemoteTransport>>,
        converter: Option<Arc<dyn DocConverter>>,
    ) -> Result<Self, SpecsRuntimeError> {
        Self::from_settings_with_index(settings, transport, converter, None)
    }

    /// Like [`Self::from_settings`], with an optional pre-built index
    /// (primarily for injection in tests).
    pub fn from_settings_with_index(
        mut settings: SpecsSettings,
        transport: Option<Arc<dyn RemoteTransport>>,
        converter: Option<Arc<dyn DocConverter>>,
        index: Option<Arc<SpecIndex>>,
    ) -> Result<Self, SpecsRuntimeError> {
        // Effective capability follows the transport actually supplied.
        settings.fetch_enabled = transport.is_some();

        create_state_dirs(&settings)?;

        let seed_outcome = if settings.seed_catalog_on_startup {
            Some(ensure_seed_catalog(&settings.catalog_path)?)
        } else {
            None
        };

        let index = index.unwrap_or_else(|| {
            Arc::new(SpecIndex::with_scan_interval(
                settings.archive_dir.clone(),
                settings.catalog_path.clone(),
                settings.effective_scan_interval(),
            ))
        });
        // Initial scan is synchronous; archive/catalog errors are recorded in
        // index status rather than failing startup.
        let _ = index.scan();

        let mut fetch_settings = settings.to_fetch_settings();
        fetch_settings.transport = transport;
        fetch_settings.converter = converter;
        fetch_settings.index = Some(Arc::clone(&index));

        let operations = SpecsOperations::new(&settings.state_dir, fetch_settings)?;

        // Establish the scan baseline from the initial successful scan and
        // wire subsequent scan-change events into the Specs control DB. A
        // missing baseline records the first observation silently (legacy
        // first-scan behavior); a failed initial scan leaves any persisted
        // baseline untouched.
        let scan_store = operations.store.clone();
        if index.status().last_error.is_none() {
            let baseline = ScanBaseline::from_snapshot(&index.snapshot());
            scan_store
                .apply_scan_update(&baseline, |previous| diff_events(previous, &baseline))
                .map_err(SpecsOpsError::from)?;
        }
        let listener_store = scan_store;
        let listener: ScanListener = Arc::new(move |update: ScanUpdate| {
            let baseline = ScanBaseline::from_snapshot(&update.current);
            listener_store
                .apply_scan_update(&baseline, |previous| diff_events(previous, &baseline))
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        index.set_scan_listener(listener);

        let (reconcile_summary, reconcile_error) = match operations.reconcile_startup() {
            Ok(summary) => (Some(summary), None),
            Err(error) => (None, Some(error.to_string())),
        };

        let watcher = if settings.watcher_enabled {
            Some(start_watcher(
                Arc::clone(&index),
                settings.effective_scan_interval(),
            ))
        } else {
            None
        };

        Ok(Self {
            settings,
            index,
            operations,
            watcher: Mutex::new(watcher),
            seed_outcome,
            reconcile_summary,
            reconcile_error,
        })
    }

    /// Shared archive index.
    pub fn index(&self) -> Arc<SpecIndex> {
        Arc::clone(&self.index)
    }

    /// Cloned operations service (shares the task runner, status and settings).
    pub fn operations(&self) -> SpecsOperations {
        self.operations.clone()
    }

    /// Resolved role settings.
    pub fn settings(&self) -> &SpecsSettings {
        &self.settings
    }

    /// Current index status snapshot.
    pub fn status(&self) -> IndexStatus {
        self.index.status()
    }

    /// Currently loaded catalog (including retained previous catalog after a
    /// catalog parse error).
    pub fn catalog(&self) -> Arc<Catalog> {
        self.index.catalog()
    }

    /// True when the fetch/downloader capability has a transport configured.
    pub fn fetch_configured(&self) -> bool {
        self.operations.settings().transport.is_some()
    }

    /// True while the background watcher thread is running.
    pub fn watcher_running(&self) -> bool {
        self.watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(WatcherHandle::is_running)
    }

    /// Stop and join the watcher thread, if any. Idempotent.
    pub fn stop_watcher(&self) {
        let handle = self
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.stop();
        }
    }

    /// Stop the watcher and shut down the task runner. Idempotent.
    pub fn shutdown(&self) {
        self.stop_watcher();
        self.operations.runner().shutdown();
    }

    /// Catalog seed outcome produced at startup, if seeding ran.
    pub fn catalog_seed_outcome(&self) -> Option<&CatalogSeedOutcome> {
        self.seed_outcome.as_ref()
    }

    /// Startup reconciliation summary when reconciliation succeeded.
    pub fn reconcile_summary(&self) -> Option<&ReconcileSummary> {
        self.reconcile_summary.as_ref()
    }

    /// Startup reconciliation error message when reconciliation failed.
    pub fn reconcile_error(&self) -> Option<&str> {
        self.reconcile_error.as_deref()
    }
}

impl Drop for SpecsRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn create_state_dirs(settings: &SpecsSettings) -> Result<(), SpecsRuntimeError> {
    create_dir(&settings.state_dir)?;
    create_dir(&settings.archive_dir)?;
    if let Some(parent) = settings
        .catalog_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        create_dir(parent)?;
    }
    Ok(())
}

fn create_dir(path: &Path) -> Result<(), SpecsRuntimeError> {
    fs::create_dir_all(path).map_err(|source| SpecsRuntimeError::CreateDir {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_and_settings_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SpecsRuntime>();
        assert_send_sync::<SpecsSettings>();
        assert_send_sync::<CatalogSeedOutcome>();
    }
}
