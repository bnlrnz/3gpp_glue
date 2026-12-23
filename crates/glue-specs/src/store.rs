//! Thread-safe archive index store with immutable snapshots.
//!
//! The store mirrors the legacy Spec Butler `SpecIndex` behavior while
//! making the published index an immutable snapshot that is swapped
//! atomically:
//!
//! - the archive directory is rediscovered and the title catalog refreshed on
//!   every scan;
//! - unchanged archive signatures and catalog mtimes return early without
//!   bumping the revision;
//! - archive/read/metadata failures keep the previous snapshot and revision
//!   and record `last_error`;
//! - catalog parse/read failures keep the previous catalog, record
//!   `catalog.error`, and never degrade index health;
//! - concurrent readers only ever observe a complete old or new snapshot.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_3gpp::Catalog;
use serde::{Deserialize, Serialize};

use crate::index::{build_entries, discover_archive_files, ArchiveError, ArchiveFile, SpecEntry};
use crate::search::{search_entries, search_entries_with, SearchOptions, DEFAULT_CUTOFF};

/// Default periodic scan interval in seconds.
pub const DEFAULT_SCAN_INTERVAL: f64 = 60.0;

/// Minimum effective scan interval in seconds (legacy clamps to `0.5`).
pub const MIN_SCAN_INTERVAL: f64 = 0.5;

/// Immutable published view of the archive index.
///
/// A new snapshot is constructed completely before it is swapped into the
/// store; readers clone the `Arc` and therefore never see partial entries.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexSnapshot {
    /// Sorted, marked archive entries.
    pub entries: Arc<Vec<SpecEntry>>,
    /// Monotonic revision, bumped on every successful rebuild.
    pub revision: u64,
    /// Catalog used to build this snapshot.
    pub catalog: Arc<Catalog>,
    /// Catalog parse/read error observed when this snapshot was published.
    pub catalog_error: Option<String>,
}

impl IndexSnapshot {
    /// Archive entries in the snapshot.
    pub fn entries(&self) -> &[SpecEntry] {
        self.entries.as_slice()
    }

    /// Snapshot revision.
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// Catalog portion of [`IndexStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogStatus {
    pub path: String,
    pub count: usize,
    pub generated_at: Option<String>,
    pub source: Option<String>,
    pub error: Option<String>,
}

/// Serializable status shape matching the legacy `/api/status` keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexStatus {
    pub count: usize,
    pub pdf_count: usize,
    pub docx_count: usize,
    pub spec_count: usize,
    pub scan_count: u64,
    pub scanning: bool,
    pub scan_interval: f64,
    pub last_scan_epoch: Option<f64>,
    pub last_scan: Option<String>,
    pub revision: u64,
    pub last_error: Option<String>,
    pub static_dir: String,
    pub catalog: CatalogStatus,
    pub releases: Vec<u32>,
    pub series: Vec<String>,
}

impl IndexStatus {
    /// Timestamp used for the manifest `data.updated_at` field.
    pub fn updated_at(&self) -> Option<&str> {
        self.last_scan.as_deref()
    }

    /// Index health: archive errors degrade health, catalog errors do not.
    pub fn is_healthy(&self) -> bool {
        self.last_error.is_none()
    }
}

/// Result of one [`SpecIndex::scan`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    /// A new snapshot was built and swapped in.
    Updated { revision: u64, entries: usize },
    /// Nothing changed; the existing snapshot was kept.
    Unchanged { revision: u64, entries: usize },
    /// The scan failed; the previous snapshot was kept.
    Failed { revision: u64, error: String },
}

impl ScanOutcome {
    /// The revision visible after the scan.
    pub const fn revision(&self) -> u64 {
        match self {
            Self::Updated { revision, .. }
            | Self::Unchanged { revision, .. }
            | Self::Failed { revision, .. } => *revision,
        }
    }

    /// True when the scan failed and retained the previous snapshot.
    pub const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSignature {
    filename: String,
    mtime_ns: i128,
    size: u64,
}

struct Inner {
    snapshot: Arc<IndexSnapshot>,
    catalog: Arc<Catalog>,
    /// File mtime of the last successfully loaded catalog (`None` = missing).
    catalog_mtime_ns: Option<i128>,
    /// Catalog mtime the current snapshot was built from.
    indexed_catalog_mtime_ns: Option<i128>,
    catalog_error: Option<String>,
    signature: Option<Vec<FileSignature>>,
    last_scan_epoch: Option<f64>,
    last_scan: Option<String>,
    scan_count: u64,
    scanning: bool,
    last_error: Option<String>,
    scan_interval: f64,
}

/// Previous and new immutable snapshots from one successful updated scan.
#[derive(Debug, Clone)]
pub struct ScanUpdate {
    pub previous: Arc<IndexSnapshot>,
    pub current: Arc<IndexSnapshot>,
}

/// Best-effort notification callback invoked after a successful scan updates
/// the snapshot. Errors and panics are ignored by the index.
pub type ScanListener = Arc<dyn Fn(ScanUpdate) -> Result<(), String> + Send + Sync>;

/// Thread-safe, atomically swapped archive index.
pub struct SpecIndex {
    archive_dir: PathBuf,
    catalog_path: PathBuf,
    scan_lock: Mutex<()>,
    listener: RwLock<Option<ScanListener>>,
    state: RwLock<Inner>,
}

impl SpecIndex {
    /// Create an empty index for `archive_dir` and `catalog_path`.
    ///
    /// The initial snapshot is empty with revision 0; call [`Self::scan`] to
    /// populate it. The default scan interval is [`DEFAULT_SCAN_INTERVAL`].
    pub fn new(archive_dir: impl Into<PathBuf>, catalog_path: impl Into<PathBuf>) -> Self {
        Self::with_scan_interval(archive_dir, catalog_path, DEFAULT_SCAN_INTERVAL)
    }

    /// Create an empty index with an explicit (clamped) scan interval.
    pub fn with_scan_interval(
        archive_dir: impl Into<PathBuf>,
        catalog_path: impl Into<PathBuf>,
        scan_interval_secs: f64,
    ) -> Self {
        let catalog = Arc::new(Catalog::empty());
        let snapshot = Arc::new(IndexSnapshot {
            entries: Arc::new(Vec::new()),
            revision: 0,
            catalog: Arc::clone(&catalog),
            catalog_error: None,
        });
        Self {
            archive_dir: archive_dir.into(),
            catalog_path: catalog_path.into(),
            scan_lock: Mutex::new(()),
            listener: RwLock::new(None),
            state: RwLock::new(Inner {
                snapshot,
                catalog,
                catalog_mtime_ns: None,
                indexed_catalog_mtime_ns: None,
                catalog_error: None,
                signature: None,
                last_scan_epoch: None,
                last_scan: None,
                scan_count: 0,
                scanning: false,
                last_error: None,
                scan_interval: clamp_scan_interval(scan_interval_secs),
            }),
        }
    }

    /// Configured archive directory.
    pub fn archive_dir(&self) -> &Path {
        &self.archive_dir
    }

    /// Configured catalog path.
    pub fn catalog_path(&self) -> &Path {
        &self.catalog_path
    }

    /// Effective (clamped) scan interval in seconds.
    pub fn scan_interval_secs(&self) -> f64 {
        self.read_state().scan_interval
    }

    /// Set the scan interval; values below [`MIN_SCAN_INTERVAL`] are clamped.
    /// Returns the effective interval.
    pub fn set_scan_interval_secs(&self, secs: f64) -> f64 {
        let effective = clamp_scan_interval(secs);
        self.write_state().scan_interval = effective;
        effective
    }

    /// Set the scan-change listener. The callback runs after a successful
    /// updated scan with the index state lock released; errors and panics are
    /// ignored so event persistence can never break or poison a scan.
    pub fn set_scan_listener(&self, listener: ScanListener) {
        *self
            .listener
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(listener);
    }

    /// Clone the current immutable snapshot.
    pub fn snapshot(&self) -> Arc<IndexSnapshot> {
        Arc::clone(&self.read_state().snapshot)
    }

    /// Clone the current entries `Arc`.
    pub fn entries(&self) -> Arc<Vec<SpecEntry>> {
        Arc::clone(&self.snapshot().entries)
    }

    /// Revision of the current snapshot.
    pub fn snapshot_revision(&self) -> u64 {
        self.read_state().snapshot.revision
    }

    /// Clone the currently loaded catalog, including a retained previous
    /// catalog when the latest refresh failed.
    pub fn catalog(&self) -> Arc<Catalog> {
        Arc::clone(&self.read_state().catalog)
    }

    /// Search the current snapshot (legacy default cutoff).
    pub fn search(&self, query: &str, latest_only: bool, release: Option<u32>) -> Vec<SpecEntry> {
        self.search_with(SearchOptions {
            query,
            latest_only,
            release,
            cutoff: DEFAULT_CUTOFF,
        })
    }

    /// Search the current snapshot with explicit options.
    pub fn search_with(&self, options: SearchOptions<'_>) -> Vec<SpecEntry> {
        let snapshot = self.snapshot();
        search_entries_with(snapshot.entries.as_slice(), options)
    }

    /// Search the current snapshot with legacy positional parameters.
    pub fn search_entries(
        &self,
        query: &str,
        latest_only: bool,
        release: Option<u32>,
        cutoff: f64,
    ) -> Vec<SpecEntry> {
        let snapshot = self.snapshot();
        search_entries(
            snapshot.entries.as_slice(),
            query,
            latest_only,
            release,
            cutoff,
        )
    }

    /// Rescan the archive and catalog, swapping in a new snapshot on change.
    ///
    /// This never panics on I/O or parse errors: failures are recorded in
    /// status and the previous snapshot is retained.
    pub fn scan(&self) -> ScanOutcome {
        let _serial = self
            .scan_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let mut state = self.write_state();
            state.scanning = true;
        }

        let guard = ScanFinalizeGuard {
            index: self,
            finished: false,
        };
        let outcome = self.scan_inner();
        guard.finish();
        outcome
    }

    fn scan_inner(&self) -> ScanOutcome {
        self.refresh_catalog();

        let files = match discover_archive_files(&self.archive_dir) {
            Ok(files) => files,
            Err(error) => return self.fail_scan(&error),
        };

        let signature = match self.compute_signature(&files) {
            Ok(signature) => signature,
            Err(error) => return self.fail_scan(&error),
        };

        let (catalog, catalog_error, unchanged, snapshot_revision, snapshot_entries) = {
            let state = self.read_state();
            let unchanged = state.last_error.is_none()
                && state.signature.as_deref() == Some(signature.as_slice())
                && state.indexed_catalog_mtime_ns == state.catalog_mtime_ns;
            (
                Arc::clone(&state.catalog),
                state.catalog_error.clone(),
                unchanged,
                state.snapshot.revision,
                state.snapshot.entries.len(),
            )
        };
        if unchanged {
            return ScanOutcome::Unchanged {
                revision: snapshot_revision,
                entries: snapshot_entries,
            };
        }

        // Build the complete replacement snapshot before taking the write lock.
        let entries = Arc::new(build_entries(&files, catalog.as_ref()));
        let count = entries.len();
        let (revision, previous_snapshot, current_snapshot) = {
            let mut state = self.write_state();
            let revision = state.snapshot.revision + 1;
            let previous = Arc::clone(&state.snapshot);
            let current = Arc::new(IndexSnapshot {
                entries: Arc::clone(&entries),
                revision,
                catalog: Arc::clone(&catalog),
                catalog_error: catalog_error.clone(),
            });
            state.snapshot = Arc::clone(&current);
            state.signature = Some(signature);
            state.indexed_catalog_mtime_ns = state.catalog_mtime_ns;
            state.last_error = None;
            (revision, previous, current)
        };
        self.notify_scan(ScanUpdate {
            previous: previous_snapshot,
            current: current_snapshot,
        });
        ScanOutcome::Updated {
            revision,
            entries: count,
        }
    }

    fn fail_scan(&self, error: &ArchiveError) -> ScanOutcome {
        let message = format_archive_error(error);
        let revision = {
            let mut state = self.write_state();
            state.last_error = Some(message.clone());
            state.snapshot.revision
        };
        ScanOutcome::Failed {
            revision,
            error: message,
        }
    }

    fn refresh_catalog(&self) {
        let observed_mtime = match observe_catalog_mtime(&self.catalog_path) {
            Ok(mtime) => mtime,
            Err(message) => {
                let mut state = self.write_state();
                state.catalog_error = Some(message);
                return;
            }
        };

        let needs_reload = {
            let state = self.read_state();
            observed_mtime != state.catalog_mtime_ns || state.catalog_error.is_some()
        };
        if !needs_reload {
            return;
        }

        let load = Catalog::load_tolerant(&self.catalog_path);
        if let Some(error) = load.error {
            let mut state = self.write_state();
            state.catalog_error = Some(error);
            return;
        }

        let mut state = self.write_state();
        state.catalog = Arc::new(load.catalog);
        state.catalog_mtime_ns = if load.existed { observed_mtime } else { None };
        state.catalog_error = None;
    }

    fn compute_signature(&self, files: &[ArchiveFile]) -> Result<Vec<FileSignature>, ArchiveError> {
        let mut signature = Vec::with_capacity(files.len());
        for file in files {
            let path = self.archive_dir.join(&file.filename);
            let metadata = fs::metadata(&path).map_err(|source| ArchiveError::Metadata {
                path: path.clone(),
                source,
            })?;
            let mtime_ns =
                metadata_mtime_ns(&metadata).map_err(|source| ArchiveError::Metadata {
                    path: path.clone(),
                    source,
                })?;
            signature.push(FileSignature {
                filename: file.filename.clone(),
                mtime_ns,
                size: metadata.len(),
            });
        }
        signature.sort_by(|left, right| left.filename.cmp(&right.filename));
        Ok(signature)
    }

    fn notify_scan(&self, update: ScanUpdate) {
        let listener = self
            .listener
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(listener) = listener else {
            return;
        };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _ = listener(update);
        }));
    }

    fn finish_scan(&self) {
        let (epoch, timestamp) = now_timestamp();
        let mut state = self.write_state();
        state.scanning = false;
        state.last_scan_epoch = Some(epoch);
        state.last_scan = Some(timestamp);
        state.scan_count += 1;
    }

    /// Snapshot status matching the legacy JSON keys and types.
    pub fn status(&self) -> IndexStatus {
        let state = self.read_state();
        let snapshot = &state.snapshot;
        let entries = snapshot.entries.as_slice();
        let docx_count = entries.iter().filter(|entry| entry.fallback).count();
        let pdf_count = entries.len() - docx_count;
        let spec_keys: BTreeSet<&str> = entries
            .iter()
            .filter(|entry| !entry.doc_key.is_empty())
            .map(|entry| entry.doc_key.as_str())
            .collect();
        let releases: BTreeSet<u32> = entries.iter().filter_map(|entry| entry.release).collect();
        let series: BTreeSet<&str> = entries
            .iter()
            .filter(|entry| !entry.series.is_empty())
            .map(|entry| entry.series.as_str())
            .collect();

        IndexStatus {
            count: entries.len(),
            pdf_count,
            docx_count,
            spec_count: spec_keys.len(),
            scan_count: state.scan_count,
            scanning: state.scanning,
            scan_interval: state.scan_interval,
            last_scan_epoch: state.last_scan_epoch,
            last_scan: state.last_scan.clone(),
            revision: snapshot.revision,
            last_error: state.last_error.clone(),
            static_dir: self.archive_dir.to_string_lossy().into_owned(),
            catalog: CatalogStatus {
                path: self.catalog_path.to_string_lossy().into_owned(),
                count: state.catalog.count(),
                generated_at: state.catalog.generated_at.clone(),
                source: state.catalog.source.clone(),
                error: state.catalog_error.clone(),
            },
            releases: releases.into_iter().collect(),
            series: series.into_iter().map(str::to_owned).collect(),
        }
    }

    fn read_state(&self) -> RwLockReadGuard<'_, Inner> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, Inner> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }
}

struct ScanFinalizeGuard<'a> {
    index: &'a SpecIndex,
    finished: bool,
}

impl ScanFinalizeGuard<'_> {
    fn finish(mut self) {
        self.finished = true;
        self.index.finish_scan();
    }
}

impl Drop for ScanFinalizeGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.index.finish_scan();
        }
    }
}

/// Clamp a configured interval the way legacy `max(value, 0.5)` does.
pub(crate) fn clamp_scan_interval(secs: f64) -> f64 {
    if secs.is_nan() || secs < MIN_SCAN_INTERVAL {
        MIN_SCAN_INTERVAL
    } else if !secs.is_finite() {
        DEFAULT_SCAN_INTERVAL
    } else {
        secs
    }
}

fn format_archive_error(error: &ArchiveError) -> String {
    match error {
        ArchiveError::ReadDir { .. } => format!("ArchiveError::ReadDir: {error}"),
        ArchiveError::Metadata { .. } => format!("ArchiveError::Metadata: {error}"),
    }
}

/// Observed catalog file mtime (`None` when the file is missing).
///
/// Other metadata errors are returned as legacy-style catalog error strings.
fn observe_catalog_mtime(path: &Path) -> Result<Option<i128>, String> {
    match fs::metadata(path) {
        Ok(metadata) => metadata_mtime_ns(&metadata)
            .map(Some)
            .map_err(|error| format!("cannot read metadata catalog {}: {error}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "cannot read metadata catalog {}: {error}",
            path.display()
        )),
    }
}

fn metadata_mtime_ns(metadata: &fs::Metadata) -> io::Result<i128> {
    let modified = metadata.modified()?;
    Ok(match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos())
        }
        Err(error) => {
            let duration = error.duration();
            -(i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos()))
        }
    })
}

fn now_timestamp() -> (f64, String) {
    let (seconds, nanos, epoch) = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => (
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
            duration.subsec_nanos(),
            duration.as_secs_f64(),
        ),
        Err(error) => {
            let duration = error.duration();
            let whole = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            let nanos = duration.subsec_nanos();
            let epoch = -duration.as_secs_f64();
            if nanos == 0 {
                (-whole, 0, epoch)
            } else {
                (-whole - 1, 1_000_000_000 - nanos, epoch)
            }
        }
    };
    let timestamp = DateTime::<Utc>::from_timestamp(seconds, nanos)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"));
    (
        epoch,
        timestamp.to_rfc3339_opts(SecondsFormat::Micros, true),
    )
}
