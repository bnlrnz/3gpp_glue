//! Central shared mail service: scan worker, reload, health/storage and
//! explicit prune (S7-18).
//!
//! [`CentralMailService`] (alias [`MailService`]) is the supervisor-owned
//! facade over the S7-14 central mail store, S7-15 named source configuration
//! and S7-17 central ingestor. It never talks to the network and never mutates
//! source mailboxes.
//!
//! # Lifecycle and serialization
//!
//! * [`CentralMailService::from_config`] resolves `[meetings]` paths with
//!   [`MeetingsPaths::from_config`] (default store `<state_dir>/mail`) and the
//!   configured `mail_scan_interval_secs` (default
//!   [`DEFAULT_MAIL_SCAN_INTERVAL_SECS`], must be greater than zero).
//! * [`CentralMailService::reload_sources`] calls S7-15 `reload_sources`,
//!   compares the deterministic configuration fingerprint with the cached
//!   snapshot, updates the snapshot/source health view and returns a typed
//!   [`SourceReloadOutcome`]. The initial load and any add/remove/edit/enable
//!   change report `changed = true`; repeating an unchanged load reports
//!   `changed = false`.
//! * [`CentralMailService::run_cycle`] (alias [`CentralMailService::scan_once`])
//!   reloads the source configuration and ingests every enabled source in
//!   deterministic source-name order via `CentralMailIngestor`. Cycles,
//!   on-demand named scans and prunes share one operation mutex, so the worker
//!   and operator requests never overlap.
//! * [`CentralMailService::scan_source`] is an explicit named scan that
//!   inherits S7-17 semantics: a named disabled source is still ingested,
//!   while automatic cycles only process enabled sources.
//! * [`CentralMailService::start_worker`] spawns a background scan thread
//!   ([`ScanWorkerHandle`], alias [`MailScanWorker`]). The worker runs one
//!   cycle immediately, then waits the configured interval between cycles.
//!   `stop_worker`/`shutdown` wake it immediately and join the thread; a stop
//!   requested while a cycle is running lets that cycle finish cleanly before
//!   exiting. Dropping the last service handle also stops and joins the
//!   worker.
//!
//! # Retention, health and prune
//!
//! Default retention is indefinite. Neither the worker nor a scan cycle ever
//! prunes. [`CentralMailService::health`] reports storage counts/bytes from
//! `CentralMailStore::storage_report`, live source health, last cycle/reload
//! status and worker state. Health also performs a cheap, metadata-only blob
//! presence audit (missing referenced files and unreferenced stored files);
//! it does **not** hash every blob. [`CentralMailService::verify_storage`] is
//! the explicit full audit: it streams and hashes every referenced blob via
//! `CentralMailStore::verify_blobs` and can be expensive on large stores, so
//! its summary is cached and shown in health as `last_verification`.
//!
//! Pruning is an explicit operator action only:
//! [`CentralMailService::prune_older_than`] (alias `prune`) requires
//! `confirm = true` even for a dry run and a validated RFC 3339 cutoff.
//! Messages with a parseable RFC 3339 `ingested_at` strictly earlier than the
//! cutoff are deleted in one transaction; tags and occurrences cascade via
//! the schema foreign keys. Messages at or after the cutoff, and messages
//! whose stored `ingested_at` cannot be parsed, are retained and invalid
//! timestamps are counted in the report. Source configurations and
//! `mail_source_files` cursors are never deleted: a pruned message will not
//! be re-ingested while its source cursor still covers it; resetting a cursor
//! or replacing/editing the source path/kind clears the cursor and can
//! re-ingest the same physical mail. After a real (non-dry-run) database
//! commit, unreferenced content-addressed blob files are removed from the
//! validated blob root (digest-validated paths only; symlinks, non-regular
//! entries and out-of-root paths are refused and reported). Any blob still
//! referenced by a remaining raw or body digest is preserved. Blob removal
//! errors are reported in the report and never panic.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use glue_core::config::{Config, MeetingsPaths, DEFAULT_MAIL_SCAN_INTERVAL_SECS};

use crate::blobs::is_valid_digest;
use crate::mail::blobs::MailBlobError;
use crate::mail::ingest::{
    CentralIngestBatch, CentralIngestError, CentralIngestResult, CentralMailIngestor,
};
use crate::mail::source::MailScanOptions;
use crate::mail::sources::{self as source_config, MailSource, MailSourceError, MailSourceKind};
use crate::mail::store::{BlobVerification, CentralMailStore, MailStoreError, StorageReport};

/// Minimum effective scan interval in seconds (config intervals must be > 0).
pub const MIN_MAIL_SCAN_INTERVAL_SECS: u64 = 1;
/// Maximum UTF-8 bytes retained per bounded service diagnostic string.
pub const MAX_SERVICE_ERROR_BYTES: usize = 1024;
/// Maximum bounded diagnostics retained in a health/report error list.
pub const MAX_SERVICE_DIAGNOSTICS: usize = 64;

type MailClock = Arc<dyn Fn() -> String + Send + Sync>;

fn default_clock() -> MailClock {
    Arc::new(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        match chrono::DateTime::<Utc>::from_timestamp(seconds, now.subsec_nanos()) {
            Some(moment) => moment.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            None => "1970-01-01T00:00:00.000000Z".to_owned(),
        }
    })
}

/// Typed errors from the central mail service.
#[derive(Debug, Error)]
pub enum MailServiceError {
    #[error(transparent)]
    Store(#[from] MailStoreError),

    #[error(transparent)]
    Blob(#[from] MailBlobError),

    #[error(transparent)]
    Source(#[from] MailSourceError),

    #[error(transparent)]
    Ingest(#[from] CentralIngestError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("invalid mail scan interval {0}: must be greater than 0")]
    InvalidScanInterval(u64),

    #[error("invalid prune cutoff: expected an RFC 3339 timestamp")]
    InvalidCutoff,

    #[error("mail prune requires explicit operator confirmation")]
    PruneConfirmationRequired,

    #[error("failed to spawn mail scan worker: {message}")]
    WorkerSpawn { message: String },
}

/// Outcome of a source configuration reload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceReloadOutcome {
    /// True on the initial load and whenever the configuration fingerprint
    /// changed since the cached snapshot.
    pub changed: bool,
    /// Previous cached configuration fingerprint, if any.
    pub previous_revision: Option<String>,
    /// Current deterministic configuration fingerprint.
    pub current_revision: String,
    /// Current sources ordered by name ascending.
    pub sources: Vec<MailSource>,
    pub source_count: usize,
    pub enabled_count: usize,
    pub reloaded_at: String,
}

/// Cached current source snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSnapshot {
    pub config_revision: String,
    pub sources: Vec<MailSource>,
    pub reloaded_at: String,
}

/// Result of one synchronous scan cycle (reload + ingest all enabled sources).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailScanCycleOutcome {
    pub started_at: String,
    pub finished_at: String,
    pub reload: SourceReloadOutcome,
    pub ingest: CentralIngestBatch,
    /// True when the reload succeeded and every processed source succeeded.
    pub success: bool,
    /// Bounded summary of failed sources when `success` is false.
    pub error: Option<String>,
}

/// Source health entry inside [`MailServiceHealth`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceHealth {
    pub name: String,
    pub enabled: bool,
    pub kind: MailSourceKind,
    pub healthy: bool,
    pub last_scan_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_error: Option<String>,
    pub config_revision: i64,
}

/// Cheap metadata-only blob health summary computed by [`CentralMailService::health`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobHealthSummary {
    /// Always false in the metadata-only health snapshot; use
    /// [`CentralMailService::verify_storage`] to hash blob contents.
    pub contents_verified: bool,
    pub referenced_raw: u64,
    pub referenced_body: u64,
    /// Referenced digests with no regular blob file (metadata check).
    pub missing: u64,
    /// Corrupt referenced digests; `None` when contents were not verified.
    pub corrupt: Option<u64>,
    pub unreferenced: u64,
    pub unreferenced_bytes: u64,
    pub stored_files: u64,
    pub stored_bytes: u64,
}

/// Cached result summary of the last explicit [`CentralMailService::verify_storage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageVerificationSnapshot {
    pub verified_at: String,
    pub healthy: bool,
    pub referenced_raw: u64,
    pub referenced_body: u64,
    pub missing: u64,
    pub corrupt: u64,
    pub unreferenced: u64,
    pub stored_files: u64,
    pub stored_bytes: u64,
}

/// Result of an explicit full storage verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageVerificationReport {
    pub verified_at: String,
    pub healthy: bool,
    pub storage: StorageReport,
    pub verification: BlobVerification,
}

/// Overall service health status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailServiceHealthStatus {
    Healthy,
    Degraded,
}

/// Serde-friendly health/storage snapshot for operator APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailServiceHealth {
    pub status: MailServiceHealthStatus,
    pub healthy: bool,
    pub degraded_reasons: Vec<String>,
    pub warnings: Vec<String>,
    pub health_errors: Vec<String>,
    pub store_dir: String,
    pub scan_interval_secs: u64,
    pub worker_running: bool,
    pub config_revision: Option<String>,
    pub sources_total: usize,
    pub sources_enabled: usize,
    pub failing_sources: Vec<String>,
    pub sources: Vec<SourceHealth>,
    pub storage: Option<StorageReport>,
    pub blob_health: Option<BlobHealthSummary>,
    pub last_verification: Option<StorageVerificationSnapshot>,
    pub last_verification_error: Option<String>,
    pub last_reload_at: Option<String>,
    pub last_reload_changed: Option<bool>,
    pub last_reload_error: Option<String>,
    pub last_cycle_at: Option<String>,
    pub last_cycle_finished_at: Option<String>,
    pub last_cycle_success: Option<bool>,
    pub last_cycle_error: Option<String>,
    pub checked_at: String,
}

/// Explicit operator prune request.
///
/// `confirm` must be `true` even for a dry run; without it the request is
/// rejected with [`MailServiceError::PruneConfirmationRequired`] before any
/// database or filesystem access. `dry_run` computes exact counts without
/// mutating the database or blob files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneRequest {
    pub cutoff: DateTime<Utc>,
    pub dry_run: bool,
    pub confirm: bool,
}

impl PruneRequest {
    /// Construct a dry-run request for `cutoff` (unconfirmed; call
    /// [`Self::confirmed`] to supply the explicit confirmation).
    pub fn new(cutoff: DateTime<Utc>) -> Self {
        Self {
            cutoff,
            dry_run: true,
            confirm: false,
        }
    }

    /// Construct a destructive (non-dry-run) request for `cutoff`
    /// (unconfirmed; call [`Self::confirmed`]).
    pub fn execute(cutoff: DateTime<Utc>) -> Self {
        Self {
            cutoff,
            dry_run: false,
            confirm: false,
        }
    }

    /// Parse an RFC 3339 cutoff string.
    pub fn from_rfc3339(
        cutoff: &str,
        dry_run: bool,
        confirm: bool,
    ) -> Result<Self, MailServiceError> {
        if cutoff.is_empty() || cutoff.len() > 64 || cutoff.contains('\0') {
            return Err(MailServiceError::InvalidCutoff);
        }
        let parsed =
            DateTime::parse_from_rfc3339(cutoff).map_err(|_| MailServiceError::InvalidCutoff)?;
        Ok(Self {
            cutoff: parsed.with_timezone(&Utc),
            dry_run,
            confirm,
        })
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Supply the explicit operator confirmation.
    pub fn confirmed(mut self) -> Self {
        self.confirm = true;
        self
    }
}

/// Deterministic report of a prune (or dry-run prune).
///
/// In dry-run mode `*_deleted`, `blobs_deleted` and `bytes_freed` are exact
/// would-delete counts computed without mutating the database or blob files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub cutoff: String,
    pub messages_deleted: u64,
    pub tags_deleted: u64,
    pub occurrences_deleted: u64,
    pub blobs_deleted: u64,
    pub bytes_freed: u64,
    /// Messages whose stored `ingested_at` was not parseable and were retained.
    pub invalid_timestamps_retained: u64,
    /// Bounded blob removal/listing errors (DB prune still committed).
    pub blob_errors: Vec<String>,
    /// Remaining storage counts/bytes after the prune (or simulated for dry
    /// run); `None` when the post-prune report could not be read.
    pub remaining_storage: Option<StorageReport>,
    /// Error reading `remaining_storage`, if any.
    pub storage_error: Option<String>,
    pub completed_at: String,
}

/// Deterministic report of orphan-blob cleanup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneOrphanBlobsReport {
    pub dry_run: bool,
    pub blobs_deleted: u64,
    pub bytes_freed: u64,
    pub blob_errors: Vec<String>,
    pub remaining_storage: Option<StorageReport>,
    pub storage_error: Option<String>,
    pub completed_at: String,
}

/// Background scan worker handle.
///
/// The worker runs one cycle immediately after start, then waits the
/// configured interval between cycles. [`Self::stop`] wakes the wait
/// immediately and joins the thread; it is idempotent and a no-op if already
/// stopped. Dropping the handle stops and joins the worker.
pub struct ScanWorkerHandle {
    stop: Arc<(Mutex<bool>, Condvar)>,
    running: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
    interval_secs: u64,
}

/// Alias for [`ScanWorkerHandle`].
pub type MailScanWorker = ScanWorkerHandle;

impl ScanWorkerHandle {
    fn spawn(
        interval_secs: u64,
        service: Weak<ServiceInner>,
        running: Arc<AtomicBool>,
    ) -> Result<Self, MailServiceError> {
        if interval_secs == 0 {
            return Err(MailServiceError::InvalidScanInterval(0));
        }
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        let thread_running = Arc::clone(&running);
        let interval = Duration::from_secs(interval_secs);
        running.store(true, Ordering::Release);

        let spawned = thread::Builder::new()
            .name("glue-mail-scan".to_owned())
            .spawn(move || {
                let _guard = RunningGuard(thread_running);
                loop {
                    if *lock_stop(&thread_stop) {
                        break;
                    }
                    if let Some(inner) = service.upgrade() {
                        let service = CentralMailService { inner };
                        let _ = service.run_cycle();
                    } else {
                        break;
                    }
                    if *lock_stop(&thread_stop) {
                        break;
                    }
                    let guard = lock_stop(&thread_stop);
                    if *guard {
                        break;
                    }
                    let (guard, _) = thread_stop
                        .1
                        .wait_timeout(guard, interval)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        break;
                    }
                }
            });

        let join = match spawned {
            Ok(handle) => Some(handle),
            Err(error) => {
                running.store(false, Ordering::Release);
                return Err(MailServiceError::WorkerSpawn {
                    message: bound_error(&error.to_string()),
                });
            }
        };
        Ok(Self {
            stop,
            running,
            join: Mutex::new(join),
            interval_secs,
        })
    }

    /// Signal the worker to stop, wake it immediately and join the thread.
    /// Calling this more than once is harmless.
    pub fn stop(&self) {
        {
            let mut stop = self.stop.0.lock().unwrap_or_else(PoisonError::into_inner);
            *stop = true;
        }
        self.stop.1.notify_all();
        let join = {
            let mut slot = self.join.lock().unwrap_or_else(PoisonError::into_inner);
            slot.take()
        };
        if let Some(handle) = join {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
        self.running.store(false, Ordering::Release);
    }

    /// True while the worker thread is running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// True once the worker thread has stopped.
    pub fn is_stopped(&self) -> bool {
        !self.is_running()
    }

    /// Effective interval between worker cycles in seconds.
    pub fn interval_secs(&self) -> u64 {
        self.interval_secs
    }
}

impl Drop for ScanWorkerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct RunningGuard(Arc<AtomicBool>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn lock_stop(stop: &Arc<(Mutex<bool>, Condvar)>) -> MutexGuard<'_, bool> {
    stop.0.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct ServiceState {
    snapshot: Option<SourceSnapshot>,
    last_reload_at: Option<String>,
    last_reload_changed: Option<bool>,
    last_reload_error: Option<String>,
    last_cycle_at: Option<String>,
    last_cycle_finished_at: Option<String>,
    last_cycle_success: Option<bool>,
    last_cycle_error: Option<String>,
    last_verification: Option<StorageVerificationSnapshot>,
    last_verification_error: Option<String>,
}

struct ServiceInner {
    store: CentralMailStore,
    paths: Option<MeetingsPaths>,
    scan_interval_secs: u64,
    scan_options: MailScanOptions,
    clock: MailClock,
    ops: Mutex<()>,
    state: Mutex<ServiceState>,
    worker: Mutex<Option<ScanWorkerHandle>>,
    worker_running: Arc<AtomicBool>,
}

impl Drop for ServiceInner {
    fn drop(&mut self) {
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.stop();
        }
    }
}

/// Central shared mail service facade.
#[derive(Clone)]
pub struct CentralMailService {
    inner: Arc<ServiceInner>,
}

/// Alias for [`CentralMailService`].
pub type MailService = CentralMailService;

impl fmt::Debug for CentralMailService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CentralMailService")
            .field("store_dir", &self.store_dir())
            .field("scan_interval_secs", &self.inner.scan_interval_secs)
            .field("worker_running", &self.worker_running())
            .finish()
    }
}

impl CentralMailService {
    /// Opens the central mail service at `<mail_store_dir>/mail.sqlite` using
    /// paths and scan interval resolved from `config`.
    pub fn from_config(config: &Config) -> Result<Self, MailServiceError> {
        let paths = MeetingsPaths::from_config(config);
        let interval_secs = match config
            .meetings
            .as_ref()
            .and_then(|meetings| meetings.mail_scan_interval_secs)
        {
            Some(secs) => secs,
            None => DEFAULT_MAIL_SCAN_INTERVAL_SECS,
        };
        let store_dir = paths.mail_store_dir.clone();
        Self::open_with_paths(store_dir, Some(paths), interval_secs)
    }

    /// Opens the central mail service at `store_dir` with default scan
    /// options and interval.
    pub fn from_store_dir(dir: impl AsRef<Path>) -> Result<Self, MailServiceError> {
        Self::open_with_paths(
            dir.as_ref().to_path_buf(),
            None,
            DEFAULT_MAIL_SCAN_INTERVAL_SECS,
        )
    }

    fn open_with_paths(
        store_dir: PathBuf,
        paths: Option<MeetingsPaths>,
        scan_interval_secs: u64,
    ) -> Result<Self, MailServiceError> {
        if scan_interval_secs == 0 {
            return Err(MailServiceError::InvalidScanInterval(0));
        }
        let store = CentralMailStore::open(&store_dir)?;
        Ok(Self {
            inner: Arc::new(ServiceInner {
                store,
                paths,
                scan_interval_secs,
                scan_options: MailScanOptions::default(),
                clock: default_clock(),
                ops: Mutex::new(()),
                state: Mutex::new(ServiceState::default()),
                worker: Mutex::new(None),
                worker_running: Arc::new(AtomicBool::new(false)),
            }),
        })
    }

    /// Injects a deterministic clock returning RFC 3339 timestamps.
    ///
    /// Builder-only: must be called before cloning or starting the worker.
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("mail service builder must be called before cloning or sharing");
        inner.clock = Arc::new(clock);
        self
    }

    /// Replaces the scan bounds used for every ingestion.
    ///
    /// Builder-only: must be called before cloning or starting the worker.
    pub fn with_scan_options(mut self, options: MailScanOptions) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("mail service builder must be called before cloning or sharing");
        inner.scan_options = options;
        self
    }

    /// Sets the worker/configured scan interval in seconds (must be > 0).
    ///
    /// Builder-only: must be called before cloning or starting the worker.
    pub fn with_scan_interval_secs(mut self, secs: u64) -> Result<Self, MailServiceError> {
        if secs == 0 {
            return Err(MailServiceError::InvalidScanInterval(0));
        }
        let inner = Arc::get_mut(&mut self.inner)
            .expect("mail service builder must be called before cloning or sharing");
        inner.scan_interval_secs = secs;
        Ok(self)
    }

    /// Underlying central mail store.
    pub fn store(&self) -> &CentralMailStore {
        &self.inner.store
    }

    /// Store directory (`<mail_store_dir>`).
    pub fn store_dir(&self) -> &Path {
        self.inner.store.store_dir()
    }

    /// Resolved meetings paths when constructed from a [`Config`].
    pub fn paths(&self) -> Option<&MeetingsPaths> {
        self.inner.paths.as_ref()
    }

    /// Effective scan interval in seconds.
    pub fn scan_interval_secs(&self) -> u64 {
        self.inner.scan_interval_secs
    }

    /// Scan/parse bounds used by ingestion.
    pub fn scan_options(&self) -> &MailScanOptions {
        &self.inner.scan_options
    }

    fn now(&self) -> String {
        (self.inner.clock)()
    }

    fn lock_ops(&self) -> MutexGuard<'_, ()> {
        self.inner
            .ops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_state(&self) -> MutexGuard<'_, ServiceState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn ingestor(&self) -> CentralMailIngestor<'_> {
        let clock = Arc::clone(&self.inner.clock);
        CentralMailIngestor::new(&self.inner.store)
            .with_options(self.inner.scan_options.clone())
            .with_clock(move || (clock)())
    }

    /// Current cached source snapshot, if [`Self::reload_sources`] or a cycle
    /// has run.
    pub fn sources_snapshot(&self) -> Option<SourceSnapshot> {
        self.lock_state().snapshot.clone()
    }

    /// Current cached configuration revision, if any.
    pub fn config_revision(&self) -> Option<String> {
        self.lock_state()
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.config_revision.clone())
    }

    /// Current cached sources, if any.
    pub fn current_sources(&self) -> Option<Vec<MailSource>> {
        self.lock_state()
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.sources.clone())
    }

    /// Reloads named sources, compares the configuration fingerprint with the
    /// cached snapshot and updates the cached snapshot/health view.
    pub fn reload_sources(&self) -> Result<SourceReloadOutcome, MailServiceError> {
        let _ops = self.lock_ops();
        self.reload_locked()
    }

    fn reload_locked(&self) -> Result<SourceReloadOutcome, MailServiceError> {
        let reloaded_at = self.now();
        let reload = match source_config::reload_sources(&self.inner.store) {
            Ok(reload) => reload,
            Err(error) => {
                let message = bound_error(&format!("source reload failed: {error}"));
                self.lock_state().last_reload_error = Some(message);
                return Err(error.into());
            }
        };
        let (previous_revision, changed) = {
            let mut state = self.lock_state();
            let previous = state
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.config_revision.clone());
            let changed = previous.as_deref() != Some(reload.config_revision.as_str());
            state.snapshot = Some(SourceSnapshot {
                config_revision: reload.config_revision.clone(),
                sources: reload.sources.clone(),
                reloaded_at: reloaded_at.clone(),
            });
            state.last_reload_at = Some(reloaded_at.clone());
            state.last_reload_changed = Some(changed);
            state.last_reload_error = None;
            (previous, changed)
        };
        let source_count = reload.sources.len();
        let enabled_count = reload
            .sources
            .iter()
            .filter(|source| source.enabled)
            .count();
        Ok(SourceReloadOutcome {
            changed,
            previous_revision,
            current_revision: reload.config_revision,
            sources: reload.sources,
            source_count,
            enabled_count,
            reloaded_at,
        })
    }

    /// Runs one synchronous cycle: reload sources and ingest every enabled
    /// source. Never prunes central mail.
    pub fn run_cycle(&self) -> Result<MailScanCycleOutcome, MailServiceError> {
        let _ops = self.lock_ops();
        self.run_cycle_locked()
    }

    /// Alias for [`Self::run_cycle`].
    pub fn scan_once(&self) -> Result<MailScanCycleOutcome, MailServiceError> {
        self.run_cycle()
    }

    fn run_cycle_locked(&self) -> Result<MailScanCycleOutcome, MailServiceError> {
        let started_at = self.now();
        let reload = match self.reload_locked() {
            Ok(reload) => reload,
            Err(error) => {
                let finished_at = self.now();
                let message = bound_error(&format!("source reload failed: {error}"));
                self.record_cycle(&started_at, Some(&finished_at), false, Some(message));
                return Err(error);
            }
        };

        let batch = match self.ingestor().ingest_all_enabled() {
            Ok(batch) => batch,
            Err(error) => {
                let finished_at = self.now();
                let message = bound_error(&format!("central ingest failed: {error}"));
                self.record_cycle(&started_at, Some(&finished_at), false, Some(message));
                return Err(error.into());
            }
        };

        let finished_at = self.now();
        let success = batch.all_succeeded;
        let error = if success {
            None
        } else {
            Some(summarize_batch_failure(&batch))
        };

        // Refresh the cached source health snapshot (scan results do not alter
        // the configuration revision).
        let latest = source_config::reload_sources(&self.inner.store).ok();
        {
            let mut state = self.lock_state();
            if let Some(latest) = latest {
                state.snapshot = Some(SourceSnapshot {
                    config_revision: latest.config_revision,
                    sources: latest.sources,
                    reloaded_at: finished_at.clone(),
                });
            }
            if batch.new_messages > 0 {
                state.last_verification = None;
            }
            state.last_cycle_at = Some(started_at.clone());
            state.last_cycle_finished_at = Some(finished_at.clone());
            state.last_cycle_success = Some(success);
            state.last_cycle_error = error.clone();
        }

        Ok(MailScanCycleOutcome {
            started_at,
            finished_at,
            reload,
            ingest: batch,
            success,
            error,
        })
    }

    fn record_cycle(
        &self,
        started_at: &str,
        finished_at: Option<&str>,
        success: bool,
        error: Option<String>,
    ) {
        let mut state = self.lock_state();
        state.last_cycle_at = Some(started_at.to_owned());
        state.last_cycle_finished_at = finished_at.map(str::to_owned);
        state.last_cycle_success = Some(success);
        state.last_cycle_error = error;
    }

    /// On-demand scan of one named source.
    ///
    /// Uses S7-17 `ingest_named`: an explicitly named disabled source is
    /// still ingested, while automatic cycles only process enabled sources.
    pub fn scan_source(&self, name: &str) -> Result<CentralIngestResult, MailServiceError> {
        let _ops = self.lock_ops();
        let result = self.ingestor().ingest_named(name)?;
        self.refresh_after_named_scan(&result);
        Ok(result)
    }

    /// Like [`Self::scan_source`] with an explicit RFC 3339 timestamp.
    pub fn scan_source_at(
        &self,
        name: &str,
        now: &str,
    ) -> Result<CentralIngestResult, MailServiceError> {
        let _ops = self.lock_ops();
        let result = self.ingestor().ingest_named_at(name, now)?;
        self.refresh_after_named_scan(&result);
        Ok(result)
    }

    fn refresh_after_named_scan(&self, result: &CentralIngestResult) {
        let latest = source_config::reload_sources(&self.inner.store).ok();
        let mut state = self.lock_state();
        if let Some(latest) = latest {
            let reloaded_at = state
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.reloaded_at.clone())
                .unwrap_or_else(|| self.now());
            state.snapshot = Some(SourceSnapshot {
                config_revision: latest.config_revision,
                sources: latest.sources,
                reloaded_at,
            });
        }
        if result.new_messages > 0 {
            state.last_verification = None;
        }
    }

    /// Starts the background scan worker if it is not already running.
    ///
    /// The worker runs one cycle immediately, then one cycle per configured
    /// interval. Calling this while the worker is already running is a no-op.
    pub fn start_worker(&self) -> Result<(), MailServiceError> {
        let mut slot = self
            .inner
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|handle| handle.is_running()) {
            return Ok(());
        }
        if let Some(old) = slot.take() {
            old.stop();
        }
        let handle = ScanWorkerHandle::spawn(
            self.inner.scan_interval_secs,
            Arc::downgrade(&self.inner),
            Arc::clone(&self.inner.worker_running),
        )?;
        *slot = Some(handle);
        Ok(())
    }

    /// Stops and joins the background worker. Idempotent.
    pub fn stop_worker(&self) {
        let handle = self
            .inner
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.stop();
        }
        self.inner.worker_running.store(false, Ordering::Release);
    }

    /// Alias for [`Self::stop_worker`].
    pub fn shutdown(&self) {
        self.stop_worker();
    }

    /// True while the background scan worker thread is running.
    pub fn worker_running(&self) -> bool {
        self.inner.worker_running.load(Ordering::Acquire)
    }

    /// Computes a health/storage snapshot, degrading gracefully on store or
    /// blob errors (reported in `health_errors`).
    ///
    /// Blob verification here is metadata-only (missing/unreferenced counts)
    /// and does not hash blob contents; call [`Self::verify_storage`] for the
    /// full digest audit. The snapshot never includes raw bytes or secrets.
    pub fn health(&self) -> MailServiceHealth {
        let checked_at = self.now();
        let mut health_errors = Vec::new();
        let mut degraded_reasons = Vec::new();
        let mut warnings = Vec::new();

        let live_sources = source_config::reload_sources(&self.inner.store);
        let (config_revision, sources) = match live_sources {
            Ok(reload) => (Some(reload.config_revision), reload.sources),
            Err(error) => {
                push_bounded(
                    &mut health_errors,
                    bound_error(&format!("failed to read mail sources: {error}")),
                );
                let snapshot = self.lock_state().snapshot.clone();
                match snapshot {
                    Some(snapshot) => (Some(snapshot.config_revision), snapshot.sources),
                    None => (None, Vec::new()),
                }
            }
        };

        let source_healths: Vec<SourceHealth> = sources
            .iter()
            .map(|source| SourceHealth {
                name: source.name.clone(),
                enabled: source.enabled,
                kind: source.kind,
                healthy: source.is_healthy(),
                last_scan_at: source.last_scan_at.clone(),
                last_success_at: source.last_success_at.clone(),
                last_error: source.last_error.as_deref().map(|error| {
                    if error.len() <= MAX_SERVICE_ERROR_BYTES {
                        error.to_owned()
                    } else {
                        bound_error(error)
                    }
                }),
                config_revision: source.config_revision,
            })
            .collect();
        let failing_sources: Vec<String> = source_healths
            .iter()
            .filter(|source| !source.healthy)
            .map(|source| source.name.clone())
            .collect();
        let sources_enabled = source_healths
            .iter()
            .filter(|source| source.enabled)
            .count();

        let storage = match self.inner.store.storage_report() {
            Ok(report) => Some(report),
            Err(error) => {
                push_bounded(
                    &mut health_errors,
                    bound_error(&format!("failed to compute storage report: {error}")),
                );
                None
            }
        };
        let blob_health = match quick_blob_health(&self.inner.store) {
            Ok(summary) => Some(summary),
            Err(error) => {
                push_bounded(
                    &mut health_errors,
                    bound_error(&format!("failed to inspect mail blobs: {error}")),
                );
                None
            }
        };

        let (
            last_reload_at,
            last_reload_changed,
            last_reload_error,
            last_cycle_at,
            last_cycle_finished_at,
            last_cycle_success,
            last_cycle_error,
            last_verification,
            last_verification_error,
        ) = {
            let state = self.lock_state();
            (
                state.last_reload_at.clone(),
                state.last_reload_changed,
                state.last_reload_error.clone(),
                state.last_cycle_at.clone(),
                state.last_cycle_finished_at.clone(),
                state.last_cycle_success,
                state.last_cycle_error.clone(),
                state.last_verification.clone(),
                state.last_verification_error.clone(),
            )
        };

        if let Some(error) = &last_reload_error {
            degraded_reasons.push(bound_error(&format!("last source reload failed: {error}")));
        }
        if last_cycle_success == Some(false) || last_cycle_error.is_some() {
            let detail = last_cycle_error.as_deref().unwrap_or("scan cycle failed");
            degraded_reasons.push(bound_error(&format!("last scan cycle failed: {detail}")));
        }
        if !failing_sources.is_empty() {
            degraded_reasons.push(bound_error(&format!(
                "failing mail sources: {}",
                failing_sources.join(", ")
            )));
        }
        if let Some(blob_health) = &blob_health {
            if blob_health.missing > 0 {
                degraded_reasons.push(bound_error(&format!(
                    "missing referenced mail blobs: {}",
                    blob_health.missing
                )));
            }
            if blob_health.unreferenced > 0 {
                warnings.push(bound_error(&format!(
                    "unreferenced mail blobs: {} ({} bytes)",
                    blob_health.unreferenced, blob_health.unreferenced_bytes
                )));
            }
        }
        if let Some(verification) = &last_verification {
            if !verification.healthy {
                degraded_reasons.push(bound_error(&format!(
                    "last storage verification unhealthy: {} missing, {} corrupt",
                    verification.missing, verification.corrupt
                )));
            }
        }
        if let Some(error) = &last_verification_error {
            degraded_reasons.push(bound_error(&format!(
                "last storage verification failed: {error}"
            )));
        }
        for error in &health_errors {
            degraded_reasons.push(bound_error(&format!("health check error: {error}")));
        }

        let healthy = degraded_reasons.is_empty();
        MailServiceHealth {
            status: if healthy {
                MailServiceHealthStatus::Healthy
            } else {
                MailServiceHealthStatus::Degraded
            },
            healthy,
            degraded_reasons,
            warnings,
            health_errors,
            store_dir: self.store_dir().to_string_lossy().into_owned(),
            scan_interval_secs: self.inner.scan_interval_secs,
            worker_running: self.worker_running(),
            config_revision,
            sources_total: source_healths.len(),
            sources_enabled,
            failing_sources,
            sources: source_healths,
            storage,
            blob_health,
            last_verification,
            last_verification_error,
            last_reload_at,
            last_reload_changed,
            last_reload_error,
            last_cycle_at,
            last_cycle_finished_at,
            last_cycle_success,
            last_cycle_error,
            checked_at,
        }
    }

    /// Alias for [`Self::health`].
    pub fn health_report(&self) -> MailServiceHealth {
        self.health()
    }

    /// Full storage verification: hashes every referenced raw/body blob via
    /// `CentralMailStore::verify_blobs` and returns missing/corrupt/
    /// unreferenced results. Can be expensive on large stores; the summary is
    /// cached for health reporting.
    pub fn verify_storage(&self) -> Result<StorageVerificationReport, MailServiceError> {
        let _ops = self.lock_ops();
        let verified_at = self.now();
        let result = (|| -> Result<StorageVerificationReport, MailServiceError> {
            let storage = self.inner.store.storage_report()?;
            let verification = self.inner.store.verify_blobs()?;
            let healthy = verification.is_healthy();
            let snapshot = StorageVerificationSnapshot {
                verified_at: verified_at.clone(),
                healthy,
                referenced_raw: verification.referenced_raw,
                referenced_body: verification.referenced_body,
                missing: verification.missing.len() as u64,
                corrupt: verification.corrupt.len() as u64,
                unreferenced: verification.unreferenced.len() as u64,
                stored_files: verification.stored_files,
                stored_bytes: verification.stored_bytes,
            };
            let mut state = self.lock_state();
            state.last_verification = Some(snapshot);
            state.last_verification_error = None;
            Ok(StorageVerificationReport {
                verified_at,
                healthy,
                storage,
                verification,
            })
        })();
        if let Err(error) = &result {
            self.lock_state().last_verification_error = Some(bound_error(&error.to_string()));
        }
        result
    }

    /// Prunes central messages ingested strictly before `request.cutoff`.
    ///
    /// Requires `request.confirm == true` even for dry runs; rejected
    /// requests perform no database or filesystem access. Never called by the
    /// worker or automatic cycles.
    pub fn prune_older_than(
        &self,
        request: &PruneRequest,
    ) -> Result<PruneReport, MailServiceError> {
        if !request.confirm {
            return Err(MailServiceError::PruneConfirmationRequired);
        }
        let _ops = self.lock_ops();
        let cutoff_text = cutoff_rfc3339(request.cutoff);
        let report = if request.dry_run {
            self.prune_dry_run(request.cutoff, &cutoff_text)?
        } else {
            self.prune_execute(request.cutoff, &cutoff_text)?
        };
        if !request.dry_run && (report.messages_deleted > 0 || report.blobs_deleted > 0) {
            self.lock_state().last_verification = None;
        }
        Ok(report)
    }

    /// Alias for [`Self::prune_older_than`].
    pub fn prune(&self, request: &PruneRequest) -> Result<PruneReport, MailServiceError> {
        self.prune_older_than(request)
    }

    /// Parses an RFC 3339 cutoff and runs [`Self::prune_older_than`].
    pub fn prune_cutoff_rfc3339(
        &self,
        cutoff: &str,
        dry_run: bool,
        confirm: bool,
    ) -> Result<PruneReport, MailServiceError> {
        let request = PruneRequest::from_rfc3339(cutoff, dry_run, confirm)?;
        self.prune_older_than(&request)
    }

    fn prune_dry_run(
        &self,
        cutoff: DateTime<Utc>,
        cutoff_text: &str,
    ) -> Result<PruneReport, MailServiceError> {
        let conn = self.inner.store.connect_read_only()?;
        let plan = plan_prune(&conn, cutoff)?;
        let pre = self.inner.store.storage_report()?;
        let blob_outcome = prune_unreferenced_blob_files(
            &self.inner.store,
            &plan.remaining_referenced_blobs,
            true,
        );
        let raw_bytes = sum_blob_sizes(&self.inner.store, &plan.remaining_raw_hashes)?;
        let body_bytes = sum_blob_sizes(&self.inner.store, &plan.remaining_body_hashes)?;
        let remaining_storage = StorageReport {
            messages: pre.messages.saturating_sub(plan.messages_to_delete),
            tags: pre.tags.saturating_sub(plan.tags_to_delete),
            occurrences: pre.occurrences.saturating_sub(plan.occurrences_to_delete),
            raw_blobs: plan.remaining_raw_hashes.len() as u64,
            body_blobs: plan.remaining_body_hashes.len() as u64,
            raw_bytes,
            body_bytes,
            total_blob_bytes: blob_outcome.remaining_stored_bytes,
            sources: pre.sources,
            source_files: pre.source_files,
        };
        Ok(PruneReport {
            dry_run: true,
            cutoff: cutoff_text.to_owned(),
            messages_deleted: plan.messages_to_delete,
            tags_deleted: plan.tags_to_delete,
            occurrences_deleted: plan.occurrences_to_delete,
            blobs_deleted: blob_outcome.deleted,
            bytes_freed: blob_outcome.bytes,
            invalid_timestamps_retained: plan.invalid_timestamps_retained,
            blob_errors: blob_outcome.errors,
            remaining_storage: Some(remaining_storage),
            storage_error: None,
            completed_at: self.now(),
        })
    }

    fn prune_execute(
        &self,
        cutoff: DateTime<Utc>,
        cutoff_text: &str,
    ) -> Result<PruneReport, MailServiceError> {
        let mut conn = self.inner.store.connect_writable()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let plan = plan_prune(&tx, cutoff)?;
        delete_prune_messages(&tx, &plan.deleted_raw_hashes)?;
        tx.commit()?;

        let blob_outcome = prune_unreferenced_blob_files(
            &self.inner.store,
            &plan.remaining_referenced_blobs,
            false,
        );
        let (remaining_storage, storage_error) = match self.inner.store.storage_report() {
            Ok(report) => (Some(report), None),
            Err(error) => (
                None,
                Some(bound_error(&format!(
                    "failed to compute remaining storage: {error}"
                ))),
            ),
        };
        Ok(PruneReport {
            dry_run: false,
            cutoff: cutoff_text.to_owned(),
            messages_deleted: plan.messages_to_delete,
            tags_deleted: plan.tags_to_delete,
            occurrences_deleted: plan.occurrences_to_delete,
            blobs_deleted: blob_outcome.deleted,
            bytes_freed: blob_outcome.bytes,
            invalid_timestamps_retained: plan.invalid_timestamps_retained,
            blob_errors: blob_outcome.errors,
            remaining_storage,
            storage_error,
            completed_at: self.now(),
        })
    }

    /// Removes unreferenced blob files under the validated blob root.
    ///
    /// Explicit operator action: requires `confirm == true`. Never called
    /// automatically. Referenced blobs (raw or body) are never removed.
    pub fn prune_orphan_blobs(
        &self,
        dry_run: bool,
        confirm: bool,
    ) -> Result<PruneOrphanBlobsReport, MailServiceError> {
        if !confirm {
            return Err(MailServiceError::PruneConfirmationRequired);
        }
        let _ops = self.lock_ops();
        let completed_at = self.now();
        let conn = self.inner.store.connect_read_only()?;
        let (raw_hashes, body_hashes) = digest_sets(&conn)?;
        let referenced: BTreeSet<String> = raw_hashes.into_iter().chain(body_hashes).collect();
        let outcome = prune_unreferenced_blob_files(&self.inner.store, &referenced, dry_run);
        let (remaining_storage, storage_error) = if dry_run {
            match self.inner.store.storage_report() {
                Ok(mut simulated) => {
                    simulated.total_blob_bytes = outcome.remaining_stored_bytes;
                    (Some(simulated), None)
                }
                Err(error) => (
                    None,
                    Some(bound_error(&format!(
                        "failed to compute remaining storage: {error}"
                    ))),
                ),
            }
        } else {
            match self.inner.store.storage_report() {
                Ok(report) => (Some(report), None),
                Err(error) => (
                    None,
                    Some(bound_error(&format!(
                        "failed to compute remaining storage: {error}"
                    ))),
                ),
            }
        };
        if !dry_run && outcome.deleted > 0 {
            self.lock_state().last_verification = None;
        }
        Ok(PruneOrphanBlobsReport {
            dry_run,
            blobs_deleted: outcome.deleted,
            bytes_freed: outcome.bytes,
            blob_errors: outcome.errors,
            remaining_storage,
            storage_error,
            completed_at,
        })
    }
}

fn cutoff_rfc3339(cutoff: DateTime<Utc>) -> String {
    cutoff.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn summarize_batch_failure(batch: &CentralIngestBatch) -> String {
    let mut summary = format!(
        "{} of {} mail source(s) failed",
        batch.sources_failed, batch.sources_processed
    );
    if !batch.errors.is_empty() {
        summary.push_str(": ");
        summary.push_str(&batch.errors.join("; "));
    }
    bound_error(&summary)
}

fn bound_error(text: &str) -> String {
    let sanitized: String = text
        .chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect();
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return "mail service error".to_owned();
    }
    if trimmed.len() <= MAX_SERVICE_ERROR_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_SERVICE_ERROR_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

fn push_bounded(items: &mut Vec<String>, message: String) {
    if items.len() < MAX_SERVICE_DIAGNOSTICS {
        items.push(bound_error(&message));
    }
}

fn quick_blob_health(store: &CentralMailStore) -> Result<BlobHealthSummary, MailServiceError> {
    let conn = store.connect_read_only()?;
    let (raw_hashes, body_hashes) = digest_sets(&conn)?;
    let referenced: BTreeSet<String> = raw_hashes
        .iter()
        .chain(body_hashes.iter())
        .cloned()
        .collect();
    let stored = store.blobs().list_hashes()?;
    let stored_set: BTreeSet<String> = stored.iter().cloned().collect();
    let missing = referenced
        .iter()
        .filter(|hash| !stored_set.contains(*hash))
        .count() as u64;
    let mut unreferenced = 0u64;
    let mut unreferenced_bytes = 0u64;
    let mut stored_bytes = 0u64;
    for hash in &stored {
        let size = store.blobs().size(hash)?.unwrap_or(0);
        stored_bytes = stored_bytes.saturating_add(size);
        if !referenced.contains(hash) {
            unreferenced += 1;
            unreferenced_bytes = unreferenced_bytes.saturating_add(size);
        }
    }
    Ok(BlobHealthSummary {
        contents_verified: false,
        referenced_raw: raw_hashes.len() as u64,
        referenced_body: body_hashes.len() as u64,
        missing,
        corrupt: None,
        unreferenced,
        unreferenced_bytes,
        stored_files: stored.len() as u64,
        stored_bytes,
    })
}

fn digest_sets(
    conn: &Connection,
) -> Result<(BTreeSet<String>, BTreeSet<String>), MailServiceError> {
    let mut raw = BTreeSet::new();
    let mut statement = conn.prepare("SELECT DISTINCT raw_sha256 FROM mail_messages")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        raw.insert(row?);
    }
    drop(statement);

    let mut body = BTreeSet::new();
    let mut statement = conn
        .prepare("SELECT DISTINCT body_sha256 FROM mail_messages WHERE body_sha256 IS NOT NULL")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        body.insert(row?);
    }
    Ok((raw, body))
}

fn sum_blob_sizes(
    store: &CentralMailStore,
    hashes: &BTreeSet<String>,
) -> Result<u64, MailServiceError> {
    let mut total = 0u64;
    for hash in hashes {
        if let Some(size) = store.blobs().size(hash)? {
            total = total.saturating_add(size);
        }
    }
    Ok(total)
}

#[derive(Default)]
struct PrunePlan {
    deleted_raw_hashes: Vec<String>,
    messages_to_delete: u64,
    tags_to_delete: u64,
    occurrences_to_delete: u64,
    invalid_timestamps_retained: u64,
    remaining_raw_hashes: BTreeSet<String>,
    remaining_body_hashes: BTreeSet<String>,
    remaining_referenced_blobs: BTreeSet<String>,
}

fn plan_prune(conn: &Connection, cutoff: DateTime<Utc>) -> Result<PrunePlan, MailServiceError> {
    let mut statement = conn.prepare(
        "SELECT raw_sha256, body_sha256, ingested_at FROM mail_messages ORDER BY seq ASC",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);

    let mut tag_statement =
        conn.prepare("SELECT COUNT(*) FROM mail_message_tags WHERE raw_sha256 = ?1")?;
    let mut occurrence_statement =
        conn.prepare("SELECT COUNT(*) FROM mail_occurrences WHERE raw_sha256 = ?1")?;
    let mut plan = PrunePlan::default();
    for (raw_sha256, body_sha256, ingested_at) in rows {
        let parsed = DateTime::parse_from_rfc3339(&ingested_at)
            .ok()
            .map(|parsed| parsed.with_timezone(&Utc));
        match parsed {
            Some(instant) if instant < cutoff => {
                let tags: i64 = tag_statement.query_row([&raw_sha256], |row| row.get(0))?;
                let occurrences: i64 =
                    occurrence_statement.query_row([&raw_sha256], |row| row.get(0))?;
                plan.messages_to_delete += 1;
                plan.tags_to_delete += u64::try_from(tags).unwrap_or(0);
                plan.occurrences_to_delete += u64::try_from(occurrences).unwrap_or(0);
                plan.deleted_raw_hashes.push(raw_sha256);
            }
            other => {
                if other.is_none() {
                    plan.invalid_timestamps_retained += 1;
                }
                if let Some(body_sha256) = body_sha256 {
                    plan.remaining_body_hashes.insert(body_sha256);
                }
                plan.remaining_raw_hashes.insert(raw_sha256);
            }
        }
    }
    plan.remaining_referenced_blobs.extend(
        plan.remaining_raw_hashes
            .iter()
            .chain(plan.remaining_body_hashes.iter())
            .cloned(),
    );
    Ok(plan)
}

fn delete_prune_messages(conn: &Connection, raw_hashes: &[String]) -> Result<(), MailServiceError> {
    let mut statement = conn.prepare("DELETE FROM mail_messages WHERE raw_sha256 = ?1")?;
    for raw_sha256 in raw_hashes {
        statement.execute([raw_sha256])?;
    }
    Ok(())
}

#[derive(Default)]
struct BlobRemovalOutcome {
    deleted: u64,
    bytes: u64,
    errors: Vec<String>,
    remaining_stored_bytes: u64,
}

fn prune_unreferenced_blob_files(
    store: &CentralMailStore,
    remaining_referenced: &BTreeSet<String>,
    dry_run: bool,
) -> BlobRemovalOutcome {
    let mut outcome = BlobRemovalOutcome::default();
    let blobs = store.blobs();
    let stored = match blobs.list_hashes() {
        Ok(stored) => stored,
        Err(error) => {
            push_bounded(
                &mut outcome.errors,
                format!("failed to list blob files: {error}"),
            );
            return outcome;
        }
    };
    let root = blobs.root();
    if !stored.is_empty() {
        match fs::symlink_metadata(root) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
            Ok(_) => {
                push_bounded(
                    &mut outcome.errors,
                    format!("blob root is not a normal directory: {}", root.display()),
                );
                return outcome;
            }
            Err(error) => {
                push_bounded(
                    &mut outcome.errors,
                    format!("failed to inspect blob root {}: {error}", root.display()),
                );
                return outcome;
            }
        }
    }

    for hash in stored {
        let size = match blobs.size(&hash) {
            Ok(Some(size)) => size,
            Ok(None) => continue,
            Err(error) => {
                push_bounded(
                    &mut outcome.errors,
                    format!("failed to inspect blob {hash}: {error}"),
                );
                continue;
            }
        };
        if remaining_referenced.contains(&hash) {
            outcome.remaining_stored_bytes = outcome.remaining_stored_bytes.saturating_add(size);
            continue;
        }
        if !is_valid_digest(&hash) {
            push_bounded(
                &mut outcome.errors,
                format!("refusing invalid blob digest name: {hash}"),
            );
            continue;
        }
        let path = match blobs.path_for(&hash) {
            Ok(path) => path,
            Err(error) => {
                push_bounded(
                    &mut outcome.errors,
                    format!("refusing blob path for {hash}: {error}"),
                );
                continue;
            }
        };
        if path.parent() != Some(root) {
            push_bounded(
                &mut outcome.errors,
                format!("refusing blob path outside validated root: {hash}"),
            );
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                push_bounded(
                    &mut outcome.errors,
                    format!("failed to inspect blob {hash}: {error}"),
                );
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            push_bounded(
                &mut outcome.errors,
                format!("refusing to remove symlink blob: {hash}"),
            );
            continue;
        }
        if !metadata.is_file() {
            push_bounded(
                &mut outcome.errors,
                format!("refusing to remove non-regular blob: {hash}"),
            );
            continue;
        }
        let file_size = metadata.len();
        if dry_run {
            outcome.deleted += 1;
            outcome.bytes = outcome.bytes.saturating_add(file_size);
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                outcome.deleted += 1;
                outcome.bytes = outcome.bytes.saturating_add(file_size);
            }
            Err(error) => {
                push_bounded(
                    &mut outcome.errors,
                    format!("failed to remove blob {hash}: {error}"),
                );
            }
        }
    }
    outcome
}
