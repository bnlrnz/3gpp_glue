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

use chrono::{DateTime, SecondsFormat, Utc};
use glue_3gpp::downloader::{DocConverter, SofficeConverter};
use glue_3gpp::{
    check_catalog as check_catalog_documents, merge_packaged_seed, Catalog, CatalogError,
    CatalogUpdateSelection, NativeTitleSource, NativeTransport, RemoteTransport, SelectionError,
    TitlePageSource, TransportConfig, TransportEndpoint, TransportError, UpdateOutcome,
    DEFAULT_TITLE_SOURCE_BASE_URL,
};
use glue_core::config::Config;
use glue_core::lock::ResourceLock;
use glue_core::FsError;
use thiserror::Error;

use crate::config::{EnvMap, SpecsSettings, SpecsSettingsError};
use crate::events::{diff_events, ScanBaseline};
use crate::fetch::{ReconcileSummary, SpecsOperations};
use crate::operations::{SpecsOpsError, SPECS_CATALOG_RESOURCE};
use crate::store::{IndexStatus, ScanListener, ScanUpdate, SpecIndex};
use crate::watcher::{start_watcher, WatcherHandle};

/// Maximum characters retained in a catalog-operation error detail.
const MAX_CATALOG_ERROR_CHARS: usize = 512;

/// Typed errors from Specs catalog refresh/check operations.
///
/// Selection errors (`--series`/`--documents` validation, missing static
/// directory) are returned as `Ok(update outcome with exit_code 2)` to match
/// the library updater. This error is reserved for lock acquisition, catalog
/// load and catalog write failures so callers never overwrite a malformed or
/// concurrently modified catalog.
#[derive(Debug, Error)]
pub enum SpecsCatalogError {
    /// Another process or caller holds the `specs.catalog` resource lock.
    #[error("a catalog update is already running")]
    Busy,

    /// The catalog lock could not be acquired because of an I/O error.
    #[error("failed to lock title catalog: {0}")]
    Lock(String),

    /// The existing catalog file exists but could not be read or parsed.
    #[error("failed to load title catalog {path}: {message}")]
    Load { path: PathBuf, message: String },

    /// The updated catalog could not be written atomically.
    #[error("failed to write title catalog {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: FsError,
    },
}

fn bounded_catalog_error(message: impl AsRef<str>) -> String {
    let text = message.as_ref();
    let mut chars = text.chars();
    let mut bounded: String = chars.by_ref().take(MAX_CATALOG_ERROR_CHARS).collect();
    if chars.next().is_some() {
        bounded.push_str("...");
    }
    bounded
}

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
        let title_source: Arc<dyn TitlePageSource> = Arc::new(NativeTitleSource::new());
        Self::from_settings_with_index_and_title_source(
            settings,
            transport,
            converter,
            None,
            Some(title_source),
        )
    }

    /// Assemble the runtime from resolved settings with explicit transport and
    /// converter overrides.
    ///
    /// Passing `None` for the transport leaves the fetch capability disabled;
    /// passing a transport (including a test fake) enables it. The provided
    /// converter overrides `soffice` discovery. Post-fetch title refresh is
    /// disabled unless a title source is injected via
    /// [`Self::from_settings_with_title_source`].
    pub fn from_settings(
        settings: SpecsSettings,
        transport: Option<Arc<dyn RemoteTransport>>,
        converter: Option<Arc<dyn DocConverter>>,
    ) -> Result<Self, SpecsRuntimeError> {
        Self::from_settings_with_index_and_title_source(settings, transport, converter, None, None)
    }

    /// Like [`Self::from_settings`], with an explicit post-fetch title-source
    /// override.
    ///
    /// `None` disables post-fetch title refresh; production callers inject
    /// `NativeTitleSource::new()` (construction performs no network I/O).
    pub fn from_settings_with_title_source(
        settings: SpecsSettings,
        transport: Option<Arc<dyn RemoteTransport>>,
        converter: Option<Arc<dyn DocConverter>>,
        title_source: Option<Arc<dyn TitlePageSource>>,
    ) -> Result<Self, SpecsRuntimeError> {
        Self::from_settings_with_index_and_title_source(
            settings,
            transport,
            converter,
            None,
            title_source,
        )
    }

    /// Like [`Self::from_settings`], with an optional pre-built index
    /// (primarily for injection in tests).
    pub fn from_settings_with_index(
        settings: SpecsSettings,
        transport: Option<Arc<dyn RemoteTransport>>,
        converter: Option<Arc<dyn DocConverter>>,
        index: Option<Arc<SpecIndex>>,
    ) -> Result<Self, SpecsRuntimeError> {
        Self::from_settings_with_index_and_title_source(settings, transport, converter, index, None)
    }

    fn from_settings_with_index_and_title_source(
        mut settings: SpecsSettings,
        transport: Option<Arc<dyn RemoteTransport>>,
        converter: Option<Arc<dyn DocConverter>>,
        index: Option<Arc<SpecIndex>>,
        title_source: Option<Arc<dyn TitlePageSource>>,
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
        fetch_settings.title_source = title_source;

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

    /// Refresh the title catalog using the native 3GPP series-page source.
    ///
    /// Construction of the native source does no network I/O; it only
    /// connects when a series page is actually fetched. Check-only selections
    /// (`--check` without `--series`/`--all-series`/`--documents`) never fetch,
    /// write or rescan.
    pub fn update_catalog(
        &self,
        selection: &CatalogUpdateSelection,
    ) -> Result<UpdateOutcome, SpecsCatalogError> {
        let source = NativeTitleSource::new();
        self.update_catalog_with_source(selection, &source)
    }

    /// Refresh the title catalog using an injected series-page source.
    ///
    /// The `specs.catalog` cross-process lock is held across catalog load,
    /// fetch/merge, atomic write and index rescan. Missing catalogs load as
    /// empty; malformed catalogs return [`SpecsCatalogError::Load`] without
    /// overwriting the file. Selection validation errors are reported as an
    /// `Ok(UpdateOutcome)` with `exit_code == 2` like the library updater.
    pub fn update_catalog_with_source<S>(
        &self,
        selection: &CatalogUpdateSelection,
        source: &S,
    ) -> Result<UpdateOutcome, SpecsCatalogError>
    where
        S: TitlePageSource + ?Sized,
    {
        self.update_catalog_with_fetch(selection, |series| source.fetch_series(series))
    }

    /// Check the catalog against the configured static directory without
    /// fetching or writing when no refresh selector is given.
    ///
    /// This sets `check = true` on a copy of `selection` and delegates to
    /// [`Self::update_catalog`]. With explicit `--series`/`--all-series`/
    /// `--documents` the refresh still runs first (legacy `--check` behavior)
    /// and keeps the library check outcome in `check_missing`/`exit_code`.
    pub fn check_catalog(
        &self,
        selection: &CatalogUpdateSelection,
    ) -> Result<UpdateOutcome, SpecsCatalogError> {
        let mut check_selection = selection.clone();
        check_selection.check = true;
        self.update_catalog(&check_selection)
    }

    fn update_catalog_with_fetch<F>(
        &self,
        selection: &CatalogUpdateSelection,
        fetch: F,
    ) -> Result<UpdateOutcome, SpecsCatalogError>
    where
        F: FnMut(&str) -> Result<String, String>,
    {
        update_catalog_locked(
            &self.settings.state_dir,
            &self.settings.catalog_path,
            Some(self.index.as_ref()),
            selection,
            fetch,
        )
    }
}

/// Shared locked catalog update/check implementation used by the Specs
/// runtime command/API path and the post-fetch title refresh hook.
///
/// Acquires the cross-process `specs.catalog` lock under
/// `<state_dir>/locks`, loads the existing catalog tolerantly (malformed
/// catalogs return [`SpecsCatalogError::Load`] without overwrite or fetch),
/// runs [`glue_3gpp::update_catalog`], writes via [`Catalog::write_to`] only
/// when the outcome reports `wrote_catalog`, and rescans `index` when given.
pub(crate) fn update_catalog_locked<F>(
    state_dir: &Path,
    catalog_path: &Path,
    index: Option<&SpecIndex>,
    selection: &CatalogUpdateSelection,
    fetch: F,
) -> Result<UpdateOutcome, SpecsCatalogError>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let lock_dir = state_dir.join("locks");
    let _lock = match ResourceLock::try_acquire(&lock_dir, SPECS_CATALOG_RESOURCE) {
        Ok(Some(lock)) => lock,
        Ok(None) => return Err(SpecsCatalogError::Busy),
        Err(error) => {
            return Err(SpecsCatalogError::Lock(bounded_catalog_error(
                error.to_string(),
            )));
        }
    };

    let load = Catalog::load_tolerant(catalog_path);
    if let Some(message) = load.error {
        return Err(SpecsCatalogError::Load {
            path: catalog_path.to_path_buf(),
            message: bounded_catalog_error(message),
        });
    }
    let existing = load.catalog;

    if is_check_only(selection) {
        return Ok(check_only_outcome(existing, selection));
    }

    let outcome = glue_3gpp::update_catalog(
        &existing,
        selection,
        fetch,
        DEFAULT_TITLE_SOURCE_BASE_URL,
        catalog_timestamp(),
    );

    if outcome.wrote_catalog {
        outcome
            .catalog
            .write_to(catalog_path)
            .map_err(|source| SpecsCatalogError::Write {
                path: catalog_path.to_path_buf(),
                source,
            })?;
        // A catalog update is a normal scan input; archive/catalog scan
        // errors are recorded in the index status rather than failing the
        // update after the catalog has already been written.
        if let Some(index) = index {
            let _ = index.scan();
        }
    }

    Ok(outcome)
}

fn is_check_only(selection: &CatalogUpdateSelection) -> bool {
    selection.check
        && selection.series.iter().all(|token| token.trim().is_empty())
        && selection
            .documents
            .iter()
            .all(|token| token.trim().is_empty())
        && !selection.all_series
}

fn catalog_timestamp() -> String {
    // Workspace chrono has no clock feature; derive UTC from SystemTime like
    // the store/operations timestamp helpers and format legacy-style seconds.
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    let timestamp = DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"));
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn check_only_outcome(existing: Catalog, selection: &CatalogUpdateSelection) -> UpdateOutcome {
    let Some(static_dir) = selection.static_dir.as_deref() else {
        return selection_failure_outcome(existing, SelectionError::CheckStaticDirMissing);
    };
    if let Err(error) = fs::read_dir(static_dir) {
        return selection_failure_outcome(
            existing,
            SelectionError::StaticDir {
                path: static_dir.to_path_buf(),
                message: error.to_string(),
            },
        );
    }
    let check_missing = check_catalog_documents(&existing, static_dir);
    let exit_code = if check_missing.is_empty() { 0 } else { 1 };
    UpdateOutcome {
        catalog: existing,
        fetched_series: Vec::new(),
        failed_series: Vec::new(),
        warnings: Vec::new(),
        missing_requested: Vec::new(),
        check_missing,
        wrote_catalog: false,
        exit_code,
        error: None,
    }
}

fn selection_failure_outcome(existing: Catalog, error: SelectionError) -> UpdateOutcome {
    let message = error.to_string();
    UpdateOutcome {
        catalog: existing,
        fetched_series: Vec::new(),
        failed_series: Vec::new(),
        warnings: vec![message.clone()],
        missing_requested: Vec::new(),
        check_missing: Vec::new(),
        wrote_catalog: false,
        exit_code: 2,
        error: Some(message),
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
