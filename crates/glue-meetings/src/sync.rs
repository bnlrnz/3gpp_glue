//! Mirko sync engine, lazy/eager downloads and artifact observations (S6-08/S6-09).
//!
//! This module is the Rust counterpart of legacy Mirko `mirko/sync.py`:
//!
//! * [`Syncer`] snapshots a [`MeetingFolder`]'s config (`paths`, `sync`,
//!   effective remote layout), opens the folder's SQLite database and
//!   [`BlobStore`], and syncs against an injected [`MeetingTransport`].
//! * The default sync paths are the configured drafts directory
//!   (`Inbox/Drafts`), inbox (`Inbox`) and meeting root (`""`), in that order
//!   with duplicates removed. Explicit paths can be supplied through
//!   [`SyncOptions::paths`].
//! * Each directory listing is diffed against the S6-06 manifest
//!   (`remote_entry` rows scoped by endpoint and path). New and changed
//!   entries are downloaded eagerly except inside the drafts directory when
//!   `sync.lazy_drafts` is true. Lazy drafts are recorded as remote artifacts
//!   with `blob_hash = NULL`, `fetch_state = 'pending'` and a `deferred`
//!   observation; they are not downloaded.
//! * Downloads are written to unique temporary files under `cache/`, added to
//!   the content-addressed [`BlobStore`] before any database transaction is
//!   opened, and then recorded in one short SQLite transaction per path.
//!   Identical content across paths reuses one blob.
//! * Artifact classification matches legacy Mirko: drafts are
//!   `working_draft` (ephemeral), configured agenda glob matches are
//!   `agenda_html`, configured Excel matches and root-level `.xlsx`/`.xls`
//!   files (except `~$` lock files) are `allocation_excel`, inbox entries are
//!   `inbox_document`, and everything else is `remote_file`.
//! * Observations are appended with legacy `change_kind` values: `created`,
//!   `changed`, `metadata_changed`, `deferred`, `fetch_failed`, `returned` and
//!   `missing`.
//!
//! Out of scope here (S6-09 and later): on-demand/lineage-neighbour fetching,
//! precise `MDTM` mtime refresh, retry state, mirror/export and HTTP/runtime
//! wiring. [`SyncReport`] carries `health` and `last_error` so the runtime
//! (S6-27) can persist `sync_state` with `manifest::record_sync_attempt`
//! after the full sync/ingest cycle, matching legacy `SyncWorker`.
//!
//! `Syncer::sync` returns a report even when individual listings or downloads
//! fail (the failure is recorded per path/entry and the remaining paths are
//! still processed). Only fatal local/DB errors are returned as [`SyncError`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::blobs::{BlobInfo, BlobStore};
use crate::config::{PathSettings, SourceSettings};
use crate::db::{MirkoDb, MirkoDbError};
use crate::folder::MeetingFolder;
use crate::manifest::{
    diff_manifest, format_timestamp, is_safe_remote_name, load_entries, mark_missing,
    normalize_remote_path, record_entry, FetchState, ManifestEntry, ManifestError,
    RemoteListingEntry, SyncHealth,
};
use crate::transport::{
    DownloadOptions, MeetingTransport, MeetingTransportConfig, MeetingTransportError,
    NativeMeetingTransport,
};

static NEXT_FETCH_ID: AtomicU64 = AtomicU64::new(0);

/// Typed errors from running the sync engine or constructing its transport.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Transport(#[from] MeetingTransportError),

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("invalid remote path {path:?}")]
    InvalidPath { path: String },
}

/// One failed download (or path-scoped failure) reported by sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SyncFailure {
    /// Remote logical path (`directory/name`, or the directory for a listing
    /// failure) that failed.
    pub path: String,
    pub error: String,
}

/// Per-artifact outcome recorded in a path sync result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ArtifactSyncResult {
    pub logical_path: String,
    pub name: String,
    /// Classified artifact kind.
    pub kind: String,
    /// Resulting (or, for dry runs, intended) artifact status.
    pub status: String,
    /// Observation change kind appended for this entry, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregate counts for one path or a whole sync report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SyncCounts {
    /// Number of safe file entries returned by the listing.
    pub listed: usize,
    /// Successful downloads of new/changed (or forced) entries
    /// (`new + changed`, legacy `SyncReport.fetched`).
    pub fetched: usize,
    /// New entries downloaded successfully.
    pub new: usize,
    /// Previously seen entries downloaded successfully.
    pub changed: usize,
    /// Listed entries that required no download.
    pub unchanged: usize,
    /// Lazy draft entries left pending.
    pub deferred: usize,
    /// Entries missing from the listing (including retained missing rows).
    pub missing: usize,
    /// Unsafe listing names skipped.
    pub skipped: usize,
    /// Download failures.
    pub failed: usize,
    /// Total `artifact_observation` rows appended.
    pub observations: usize,
    /// Observations with `change_kind = 'created'`.
    pub created: usize,
    /// Observations with `change_kind = 'changed'`.
    pub changed_observations: usize,
    /// Observations with `change_kind = 'metadata_changed'`.
    pub metadata_changed: usize,
    /// Observations with `change_kind = 'returned'`.
    pub returned: usize,
    /// Observations with `change_kind = 'deferred'`.
    pub deferred_observations: usize,
    /// Observations with `change_kind = 'fetch_failed'`.
    pub fetch_failed: usize,
    /// Observations with `change_kind = 'missing'`.
    pub missing_observations: usize,
}

impl SyncCounts {
    fn add_assign(&mut self, other: &Self) {
        self.listed += other.listed;
        self.fetched += other.fetched;
        self.new += other.new;
        self.changed += other.changed;
        self.unchanged += other.unchanged;
        self.deferred += other.deferred;
        self.missing += other.missing;
        self.skipped += other.skipped;
        self.failed += other.failed;
        self.observations += other.observations;
        self.created += other.created;
        self.changed_observations += other.changed_observations;
        self.metadata_changed += other.metadata_changed;
        self.returned += other.returned;
        self.deferred_observations += other.deferred_observations;
        self.fetch_failed += other.fetch_failed;
        self.missing_observations += other.missing_observations;
    }
}

/// Result of syncing one remote directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PathSyncResult {
    pub path: String,
    /// Number of safe file entries in the listing.
    pub listed: usize,
    /// New entry names downloaded successfully.
    pub new: Vec<String>,
    /// Changed (or forced) entry names downloaded successfully.
    pub changed: Vec<String>,
    /// Entry names requiring no download.
    pub unchanged: Vec<String>,
    /// Lazy draft names left pending.
    pub deferred: Vec<String>,
    /// Missing entry names (including already-missing rows).
    pub missing: Vec<String>,
    /// Download failures for this path.
    pub failures: Vec<SyncFailure>,
    /// Listing error, if the directory could not be listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unsafe listing names skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// Per-artifact results in deterministic processing order.
    #[serde(default)]
    pub results: Vec<ArtifactSyncResult>,
    /// Counts for this path.
    #[serde(default)]
    pub counts: SyncCounts,
}

/// Options controlling one sync run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SyncOptions {
    /// Re-download unchanged entries on eager (non-lazy) paths as well.
    #[serde(default)]
    pub force: bool,
    /// Compute the report without downloading or writing blobs/DB rows.
    #[serde(default)]
    pub dry_run: bool,
    /// Explicit relative paths to sync instead of the configured defaults.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// Override `sync.lazy_drafts` from config for this run.
    #[serde(default)]
    pub lazy_drafts: Option<bool>,
}

impl SyncOptions {
    /// Options syncing only the supplied paths.
    pub fn for_paths<I, S>(paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            paths: Some(paths.into_iter().map(Into::into).collect()),
            ..Self::default()
        }
    }

    /// Set the force flag.
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Set the dry-run flag.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Override the config lazy-drafts setting.
    pub fn with_lazy_drafts(mut self, lazy_drafts: bool) -> Self {
        self.lazy_drafts = Some(lazy_drafts);
        self
    }
}

/// Report of one sync run over one endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub endpoint_id: String,
    /// Legacy millisecond UTC timestamp (`YYYY-MM-DDTHH:MM:SS.sssZ`).
    pub observed_at: String,
    pub paths: Vec<PathSyncResult>,
    /// Aggregate counts.
    pub counts: SyncCounts,
    /// Successful downloads of new/changed entries (legacy property).
    pub fetched: usize,
    /// Deferred lazy-draft entries (legacy property).
    pub deferred: usize,
    /// Total observations appended.
    pub observations: usize,
    /// Observations with `change_kind = 'created'`.
    pub created: usize,
    /// Observations with `change_kind = 'changed'`.
    pub changed: usize,
    /// Observations with `change_kind = 'metadata_changed'`.
    pub metadata_changed: usize,
    /// Download failures.
    pub failed: usize,
    /// Missing entries reported across paths.
    pub missing: usize,
    /// Observations with `change_kind = 'returned'`.
    pub returned: usize,
    /// All download failures flattened in path order.
    pub failures: Vec<SyncFailure>,
    /// `ok` when no listing/download failure occurred, else `degraded`.
    pub health: SyncHealth,
    /// Joined failure/listing error text for S6-27 `sync_state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl SyncReport {
    /// Successful downloads of new/changed entries.
    pub fn fetched(&self) -> usize {
        self.fetched
    }

    /// Deferred lazy-draft entries.
    pub fn deferred(&self) -> usize {
        self.deferred
    }

    /// Flattened download failures.
    pub fn failures(&self) -> &[SyncFailure] {
        &self.failures
    }

    /// Whether any path or download failed.
    pub fn is_degraded(&self) -> bool {
        self.health == SyncHealth::Degraded
    }
}

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

enum TransportRef<'a> {
    Borrowed(&'a dyn MeetingTransport),
    Owned(Box<dyn MeetingTransport>),
}

impl TransportRef<'_> {
    fn get(&self) -> &dyn MeetingTransport {
        match self {
            Self::Borrowed(transport) => *transport,
            Self::Owned(transport) => transport.as_ref(),
        }
    }
}

/// Mirko sync engine over one portable meeting folder and remote endpoint.
///
/// Construction snapshots the folder configuration (paths, sync settings and
/// effective remote layout) so an in-flight sync is not affected by config
/// edits. The transport is injected; use [`Syncer::new`] with a test/local
/// transport or the `from_*` constructors to build a
/// [`NativeMeetingTransport`] from config/source settings without network I/O.
pub struct Syncer<'a> {
    transport: TransportRef<'a>,
    db: MirkoDb,
    blobs: BlobStore,
    cache_dir: PathBuf,
    paths: PathSettings,
    lazy_drafts: bool,
    clock: Clock,
    endpoint_id: String,
    source_kind: String,
}

impl fmt::Debug for Syncer<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Syncer")
            .field("endpoint_id", &self.endpoint_id)
            .field("source_kind", &self.source_kind)
            .field("paths", &self.paths)
            .field("lazy_drafts", &self.lazy_drafts)
            .field("cache_dir", &self.cache_dir)
            .field("blobs", &self.blobs)
            .finish()
    }
}

impl<'a> Syncer<'a> {
    /// Build a syncer over `folder` using an injected transport.
    ///
    /// The endpoint id and source kind are taken from the transport (which
    /// matches the folder source when built by the `from_*` constructors).
    /// Defaults: folder `cache/blobs`, system UTC clock.
    pub fn new(folder: &MeetingFolder, transport: &'a dyn MeetingTransport) -> Self {
        Self::with_transport_ref(folder, TransportRef::Borrowed(transport))
    }

    fn with_transport_ref(folder: &MeetingFolder, transport: TransportRef<'a>) -> Self {
        let config = folder.config();
        let paths = effective_paths(config);
        let lazy_drafts = config.sync.lazy_drafts;
        let endpoint_id = transport.get().endpoint_id().to_owned();
        let source_kind = transport.get().source_kind().to_owned();
        Self {
            transport,
            db: MirkoDb::new(folder.db_path()),
            blobs: BlobStore::new(folder.blobs_dir()),
            cache_dir: folder.cache_dir(),
            paths,
            lazy_drafts,
            clock: Arc::new(system_now),
            endpoint_id,
            source_kind,
        }
    }

    /// Replace the blob store (defaults to the folder's `cache/blobs`).
    pub fn with_blobs(mut self, blobs: BlobStore) -> Self {
        self.blobs = blobs;
        self
    }

    /// Inject a clock used for all observation/DB timestamps.
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> DateTime<Utc> + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    /// Inject a fixed timestamp for deterministic syncs/tests.
    pub fn with_now(mut self, now: DateTime<Utc>) -> Self {
        self.clock = Arc::new(move || now);
        self
    }

    /// Stable endpoint identifier used for manifests and artifacts.
    pub fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    /// Legacy source kind (`local`, `remote`, `public`).
    pub fn source_kind(&self) -> &str {
        &self.source_kind
    }

    /// Blob store used by downloads.
    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// Sync the configured default paths (drafts, inbox, root).
    pub fn sync(&self) -> Result<SyncReport, SyncError> {
        self.sync_with_options(&SyncOptions::default())
    }

    /// Sync explicit relative paths.
    pub fn sync_paths<I, S>(&self, paths: I) -> Result<SyncReport, SyncError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.sync_with_options(&SyncOptions::for_paths(paths))
    }

    /// Sync using explicit options.
    pub fn sync_with_options(&self, options: &SyncOptions) -> Result<SyncReport, SyncError> {
        let paths = NormalizedPaths::from_settings(&self.paths)?;
        let now = (self.clock)();
        let observed_at = format_timestamp(now);
        let directories = match &options.paths {
            Some(explicit) => explicit
                .iter()
                .map(|path| {
                    normalize_remote_path(path)
                        .map_err(|_| SyncError::InvalidPath { path: path.clone() })
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => default_paths(&paths),
        };
        let lazy_drafts = options.lazy_drafts.unwrap_or(self.lazy_drafts);
        let mut results = Vec::with_capacity(directories.len());
        for directory in directories {
            results.push(self.sync_path(
                &directory,
                &paths,
                observed_at.as_str(),
                lazy_drafts,
                options,
            )?);
        }

        let mut counts = SyncCounts::default();
        for path in &results {
            counts.add_assign(&path.counts);
        }
        let failures = results
            .iter()
            .flat_map(|path| path.failures.iter().cloned())
            .collect::<Vec<_>>();
        let mut errors = Vec::new();
        for path in &results {
            if let Some(error) = &path.error {
                errors.push(format!("{}: {}", path.path, error));
            }
            for failure in &path.failures {
                errors.push(format!("{}: {}", failure.path, failure.error));
            }
        }
        let (health, last_error) = if errors.is_empty() {
            (SyncHealth::Ok, None)
        } else {
            (SyncHealth::Degraded, Some(errors.join("; ")))
        };
        Ok(SyncReport {
            endpoint_id: self.endpoint_id.clone(),
            observed_at,
            paths: results,
            counts: counts.clone(),
            fetched: counts.fetched,
            deferred: counts.deferred,
            observations: counts.observations,
            created: counts.created,
            changed: counts.changed_observations,
            metadata_changed: counts.metadata_changed,
            failed: counts.failed,
            missing: counts.missing,
            returned: counts.returned,
            failures,
            health,
            last_error,
        })
    }

    fn sync_path(
        &self,
        directory: &str,
        paths: &NormalizedPaths,
        observed_at: &str,
        lazy_drafts: bool,
        options: &SyncOptions,
    ) -> Result<PathSyncResult, SyncError> {
        let listing = match self.transport.get().list_dir(directory) {
            Ok(listing) => listing,
            Err(error) => {
                return Ok(PathSyncResult {
                    path: directory.to_owned(),
                    error: Some(error.to_string()),
                    ..PathSyncResult::default()
                });
            }
        };

        let mut files = Vec::new();
        let mut skipped = Vec::new();
        for entry in listing {
            if entry.is_dir || entry.is_symlink {
                continue;
            }
            if !is_safe_remote_name(&entry.name) {
                skipped.push(entry.name);
                continue;
            }
            files.push(entry.into_manifest_entry());
        }

        let mut connection = self.db.connect()?;
        let existing = load_entries(&connection, &self.endpoint_id, directory)?;
        let existing_values = existing.values().cloned().collect::<Vec<_>>();
        let diff = diff_manifest(&existing_values, &files);
        let lazy = lazy_drafts && paths.is_lazy(directory);

        let mut to_fetch = diff.needs_fetch().into_iter().cloned().collect::<Vec<_>>();
        if !lazy {
            for entry in &diff.unchanged {
                if existing
                    .get(&entry.name)
                    .is_some_and(|previous| previous.fetch_state == FetchState::Pending)
                {
                    to_fetch.push(entry.clone());
                }
            }
            if options.force {
                for entry in &diff.unchanged {
                    if !to_fetch
                        .iter()
                        .any(|candidate| candidate.name == entry.name)
                    {
                        to_fetch.push(entry.clone());
                    }
                }
            }
        }
        let fetch_names = to_fetch
            .iter()
            .map(|entry| entry.name.clone())
            .collect::<BTreeSet<_>>();

        if options.dry_run {
            return Ok(self.dry_run_result(
                directory,
                paths,
                &files,
                skipped,
                &existing,
                &diff,
                &to_fetch,
                &fetch_names,
                lazy,
            ));
        }

        // Download everything before opening the write transaction. SQLite
        // allows a single writer, so holding a transaction across transport I/O
        // would block unrelated API writes until they time out.
        let mut downloaded: BTreeMap<String, Result<BlobInfo, String>> = BTreeMap::new();
        if !lazy {
            for entry in &to_fetch {
                let remote_path = join_remote_path(directory, &entry.name);
                let temporary = create_fetch_target(&self.cache_dir)?;
                let outcome = (|| -> Result<BlobInfo, String> {
                    self.transport
                        .get()
                        .download(&remote_path, &temporary.path, &DownloadOptions::default())
                        .map_err(|error| error.to_string())?;
                    self.blobs
                        .add_file(&temporary.path)
                        .map_err(|error| error.to_string())
                })();
                drop(temporary);
                downloaded.insert(entry.name.clone(), outcome);
            }
        }

        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let context = PathSyncContext {
            syncer: self,
            paths,
            directory,
            observed_at,
        };
        let mut result = PathSyncResult {
            path: directory.to_owned(),
            listed: files.len(),
            skipped,
            ..PathSyncResult::default()
        };
        let mut observations = ObservationCounts::default();

        for missing in &diff.missing {
            let logical_path = join_remote_path(directory, &missing.name);
            let (kind, _) = context.classify(&logical_path);
            let artifact_id = context.artifact_id(&transaction, &logical_path)?;
            let mut observation = None;
            if let Some(artifact_id) = artifact_id {
                transaction.execute(
                    "UPDATE artifact SET status = 'missing' WHERE id = ?1",
                    params![artifact_id],
                )?;
                if missing.missing_since.is_none() {
                    context.observe(
                        &transaction,
                        artifact_id,
                        missing.size,
                        missing.mtime.as_deref(),
                        None,
                        "missing",
                    )?;
                    observations.record("missing");
                    observation = Some("missing".to_owned());
                }
            }
            result.missing.push(missing.name.clone());
            result.results.push(ArtifactSyncResult {
                logical_path,
                name: missing.name.clone(),
                kind,
                status: "missing".to_owned(),
                observation,
                blob_hash: None,
                error: None,
            });
        }
        mark_missing(
            &transaction,
            &self.endpoint_id,
            directory,
            &diff.missing,
            observed_at,
        )?;

        for entry in &diff.unchanged {
            if fetch_names.contains(&entry.name) {
                continue;
            }
            let previous =
                existing
                    .get(&entry.name)
                    .ok_or_else(|| ManifestError::EntryNotFound {
                        endpoint_id: self.endpoint_id.clone(),
                        path: directory.to_owned(),
                        name: entry.name.clone(),
                    })?;
            let pending = lazy && previous.fetch_state == FetchState::Pending;
            let blob_hash = if pending {
                None
            } else {
                previous.last_blob_hash.clone()
            };
            let fetch_state = if pending {
                FetchState::Pending
            } else {
                FetchState::Cached
            };
            record_entry(
                &transaction,
                &self.endpoint_id,
                directory,
                entry,
                blob_hash.as_deref(),
                observed_at,
                fetch_state,
            )?;
            let logical_path = join_remote_path(directory, &entry.name);
            let (kind, _) = context.classify(&logical_path);
            let status = if pending { "remote" } else { "present" };
            let (artifact_id, created) =
                context.upsert_artifact(&transaction, entry, blob_hash.as_deref(), status)?;
            let observation = if previous.missing_since.is_some() {
                context.observe(
                    &transaction,
                    artifact_id,
                    entry.size,
                    entry.mtime.as_deref(),
                    blob_hash.as_deref(),
                    "returned",
                )?;
                observations.record("returned");
                Some("returned".to_owned())
            } else if created {
                context.observe(
                    &transaction,
                    artifact_id,
                    entry.size,
                    entry.mtime.as_deref(),
                    blob_hash.as_deref(),
                    "created",
                )?;
                observations.record("created");
                Some("created".to_owned())
            } else {
                None
            };
            result.unchanged.push(entry.name.clone());
            result.results.push(ArtifactSyncResult {
                logical_path,
                name: entry.name.clone(),
                kind,
                status: status.to_owned(),
                observation,
                blob_hash,
                error: None,
            });
        }

        for entry in &to_fetch {
            let logical_path = join_remote_path(directory, &entry.name);
            let previous = existing.get(&entry.name);
            let (kind, _) = context.classify(&logical_path);
            if lazy {
                record_entry(
                    &transaction,
                    &self.endpoint_id,
                    directory,
                    entry,
                    None,
                    observed_at,
                    FetchState::Pending,
                )?;
                let (artifact_id, _) =
                    context.upsert_artifact(&transaction, entry, None, "remote")?;
                let observation = if previous.is_none()
                    || previous.is_some_and(|value| value.missing_since.is_some())
                {
                    context.observe(
                        &transaction,
                        artifact_id,
                        entry.size,
                        entry.mtime.as_deref(),
                        None,
                        "deferred",
                    )?;
                    observations.record("deferred");
                    Some("deferred".to_owned())
                } else {
                    None
                };
                result.deferred.push(entry.name.clone());
                result.results.push(ArtifactSyncResult {
                    logical_path,
                    name: entry.name.clone(),
                    kind,
                    status: "remote".to_owned(),
                    observation,
                    blob_hash: None,
                    error: None,
                });
                continue;
            }

            let outcome = downloaded.remove(&entry.name).unwrap_or_else(|| {
                Err("download result missing after scheduling fetch".to_owned())
            });
            match outcome {
                Ok(blob) => {
                    let size = i64::try_from(blob.size).unwrap_or(i64::MAX);
                    transaction.execute(
                        "INSERT OR IGNORE INTO blob(hash, size, created_at) \
                         VALUES (?1, ?2, ?3)",
                        params![blob.hash, size, observed_at],
                    )?;
                    record_entry(
                        &transaction,
                        &self.endpoint_id,
                        directory,
                        entry,
                        Some(&blob.hash),
                        observed_at,
                        FetchState::Cached,
                    )?;
                    let change_kind = match previous {
                        None => "created",
                        Some(previous)
                            if previous.last_blob_hash.as_deref() == Some(blob.hash.as_str()) =>
                        {
                            "metadata_changed"
                        }
                        Some(_) => "changed",
                    };
                    let (artifact_id, _) = context.upsert_artifact(
                        &transaction,
                        entry,
                        Some(&blob.hash),
                        "present",
                    )?;
                    context.observe(
                        &transaction,
                        artifact_id,
                        entry.size,
                        entry.mtime.as_deref(),
                        Some(&blob.hash),
                        change_kind,
                    )?;
                    observations.record(change_kind);
                    if previous.is_none() {
                        result.new.push(entry.name.clone());
                    } else {
                        result.changed.push(entry.name.clone());
                    }
                    result.results.push(ArtifactSyncResult {
                        logical_path,
                        name: entry.name.clone(),
                        kind,
                        status: "present".to_owned(),
                        observation: Some(change_kind.to_owned()),
                        blob_hash: Some(blob.hash),
                        error: None,
                    });
                }
                Err(error) => {
                    let artifact_id = if let Some(previous) = previous {
                        match context.artifact_id(&transaction, &logical_path)? {
                            Some(existing_id) => {
                                transaction.execute(
                                    "UPDATE artifact SET status = 'failed' WHERE id = ?1",
                                    params![existing_id],
                                )?;
                                existing_id
                            }
                            None => {
                                let (id, _) = context.upsert_artifact(
                                    &transaction,
                                    entry,
                                    previous.last_blob_hash.as_deref(),
                                    "failed",
                                )?;
                                id
                            }
                        }
                    } else {
                        let (id, _) =
                            context.upsert_artifact(&transaction, entry, None, "failed")?;
                        id
                    };
                    let previous_hash = previous.and_then(|value| value.last_blob_hash.clone());
                    context.observe(
                        &transaction,
                        artifact_id,
                        entry.size,
                        entry.mtime.as_deref(),
                        previous_hash.as_deref(),
                        "fetch_failed",
                    )?;
                    observations.record("fetch_failed");
                    let remote_path = join_remote_path(directory, &entry.name);
                    result.failures.push(SyncFailure {
                        path: remote_path,
                        error: error.clone(),
                    });
                    result.results.push(ArtifactSyncResult {
                        logical_path,
                        name: entry.name.clone(),
                        kind,
                        status: "failed".to_owned(),
                        observation: Some("fetch_failed".to_owned()),
                        blob_hash: previous_hash,
                        error: Some(error),
                    });
                }
            }
        }

        transaction.commit()?;
        result.counts = SyncCounts::from_result(&result, &observations);
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn dry_run_result(
        &self,
        directory: &str,
        paths: &NormalizedPaths,
        files: &[RemoteListingEntry],
        skipped: Vec<String>,
        existing: &BTreeMap<String, ManifestEntry>,
        diff: &crate::manifest::ManifestDiff,
        to_fetch: &[RemoteListingEntry],
        fetch_names: &BTreeSet<String>,
        lazy: bool,
    ) -> PathSyncResult {
        let mut result = PathSyncResult {
            path: directory.to_owned(),
            listed: files.len(),
            skipped,
            ..PathSyncResult::default()
        };
        let context = PathSyncContext {
            syncer: self,
            paths,
            directory,
            observed_at: "",
        };
        for missing in &diff.missing {
            let logical_path = join_remote_path(directory, &missing.name);
            let (kind, _) = context.classify(&logical_path);
            result.missing.push(missing.name.clone());
            result.results.push(ArtifactSyncResult {
                logical_path,
                name: missing.name.clone(),
                kind,
                status: "missing".to_owned(),
                observation: None,
                blob_hash: None,
                error: None,
            });
        }
        for entry in &diff.unchanged {
            if fetch_names.contains(&entry.name) {
                continue;
            }
            let logical_path = join_remote_path(directory, &entry.name);
            let (kind, _) = context.classify(&logical_path);
            let previous = existing.get(&entry.name);
            let pending =
                lazy && previous.is_some_and(|value| value.fetch_state == FetchState::Pending);
            let status = if pending { "remote" } else { "present" };
            result.unchanged.push(entry.name.clone());
            result.results.push(ArtifactSyncResult {
                logical_path,
                name: entry.name.clone(),
                kind,
                status: status.to_owned(),
                observation: None,
                blob_hash: previous.and_then(|value| value.last_blob_hash.clone()),
                error: None,
            });
        }
        for entry in to_fetch {
            let logical_path = join_remote_path(directory, &entry.name);
            let (kind, _) = context.classify(&logical_path);
            let previous = existing.get(&entry.name);
            if lazy {
                result.deferred.push(entry.name.clone());
                result.results.push(ArtifactSyncResult {
                    logical_path,
                    name: entry.name.clone(),
                    kind,
                    status: "remote".to_owned(),
                    observation: None,
                    blob_hash: None,
                    error: None,
                });
            } else {
                if previous.is_none() {
                    result.new.push(entry.name.clone());
                } else {
                    result.changed.push(entry.name.clone());
                }
                result.results.push(ArtifactSyncResult {
                    logical_path,
                    name: entry.name.clone(),
                    kind,
                    status: "present".to_owned(),
                    observation: None,
                    blob_hash: previous.and_then(|value| value.last_blob_hash.clone()),
                    error: None,
                });
            }
        }
        result.counts = SyncCounts::from_result(&result, &ObservationCounts::default());
        result
    }
}

impl Syncer<'static> {
    /// Build a syncer with a [`NativeMeetingTransport`] from the folder's
    /// configured source, resolving `password_env` from the process
    /// environment. Performs no network I/O at construction.
    pub fn from_config(folder: &MeetingFolder) -> Result<Self, SyncError> {
        Self::from_config_with_env(folder, |name| std::env::var(name).ok())
    }

    /// Like [`Self::from_config`] with a caller-supplied environment lookup
    /// for `source.password_env`.
    pub fn from_config_with_env<F>(folder: &MeetingFolder, env: F) -> Result<Self, SyncError>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        let source = folder.config().source.clone();
        Self::from_source_with_env(folder, &source, env)
    }

    /// Build a syncer with a [`NativeMeetingTransport`] from explicit source
    /// settings. `password` overrides literal/env password resolution when
    /// supplied. Performs no network I/O at construction.
    pub fn from_source(
        folder: &MeetingFolder,
        source: &SourceSettings,
        password: Option<&str>,
    ) -> Result<Self, SyncError> {
        let config = MeetingTransportConfig::from_source(source, password)?;
        let transport = NativeMeetingTransport::new(config)?;
        Ok(Self::with_transport_ref(
            folder,
            TransportRef::Owned(Box::new(transport)),
        ))
    }

    /// Build a syncer from explicit source settings using a caller-supplied
    /// environment lookup for `source.password_env`. Performs no network I/O.
    pub fn from_source_with_env<F>(
        folder: &MeetingFolder,
        source: &SourceSettings,
        env: F,
    ) -> Result<Self, SyncError>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        let config = MeetingTransportConfig::from_source_with_env(source, env)?;
        let transport = NativeMeetingTransport::new(config)?;
        Ok(Self::with_transport_ref(
            folder,
            TransportRef::Owned(Box::new(transport)),
        ))
    }
}

/// Sync `folder` once against `transport` with default options.
pub fn sync_once(
    folder: &MeetingFolder,
    transport: &dyn MeetingTransport,
) -> Result<SyncReport, SyncError> {
    Syncer::new(folder, transport).sync()
}

/// Sync `folder` once against `transport` with explicit options.
pub fn sync_once_with_options(
    folder: &MeetingFolder,
    transport: &dyn MeetingTransport,
    options: &SyncOptions,
) -> Result<SyncReport, SyncError> {
    Syncer::new(folder, transport).sync_with_options(options)
}

struct NormalizedPaths {
    drafts: String,
    inbox: String,
    agenda_glob: String,
    excel: String,
}

impl NormalizedPaths {
    fn from_settings(settings: &PathSettings) -> Result<Self, SyncError> {
        let drafts =
            normalize_remote_path(&settings.drafts).map_err(|_| SyncError::InvalidPath {
                path: settings.drafts.clone(),
            })?;
        let inbox = normalize_remote_path(&settings.inbox).map_err(|_| SyncError::InvalidPath {
            path: settings.inbox.clone(),
        })?;
        Ok(Self {
            drafts,
            inbox,
            agenda_glob: settings.agenda_glob.clone(),
            excel: settings.excel.clone(),
        })
    }

    fn is_lazy(&self, directory: &str) -> bool {
        directory == self.drafts || directory.starts_with(&format!("{}/", self.drafts))
    }

    fn classify(&self, logical_path: &str, directory: &str) -> (String, bool) {
        if self.is_lazy(directory) {
            return ("working_draft".to_owned(), true);
        }
        if glob_match(&self.agenda_glob, logical_path) {
            return ("agenda_html".to_owned(), false);
        }
        if glob_match(&self.excel, logical_path) {
            return ("allocation_excel".to_owned(), false);
        }
        if !logical_path.contains('/') {
            let lowercase = logical_path.to_lowercase();
            if (lowercase.ends_with(".xlsx") || lowercase.ends_with(".xls"))
                && !logical_path.starts_with("~$")
            {
                return ("allocation_excel".to_owned(), false);
            }
        }
        if directory == self.inbox || directory.starts_with(&format!("{}/", self.inbox)) {
            return ("inbox_document".to_owned(), false);
        }
        ("remote_file".to_owned(), false)
    }
}

fn effective_paths(config: &crate::config::MeetingConfig) -> PathSettings {
    if let Some(remote) = config
        .policy
        .as_ref()
        .and_then(|policy| policy.remote.as_ref())
    {
        PathSettings {
            drafts: remote.drafts.clone(),
            inbox: remote.inbox.clone(),
            agenda_glob: remote.agenda_glob.clone(),
            excel: remote.excel.clone(),
        }
    } else {
        config.paths.clone()
    }
}

fn system_now() -> DateTime<Utc> {
    DateTime::<Utc>::from(std::time::SystemTime::now())
}

fn default_paths(paths: &NormalizedPaths) -> Vec<String> {
    let candidates = [paths.drafts.as_str(), paths.inbox.as_str(), ""];
    let mut directories: Vec<String> = Vec::new();
    for candidate in candidates {
        if !directories.iter().any(|value| value == candidate) {
            directories.push(candidate.to_owned());
        }
    }
    directories
}

fn join_remote_path(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

struct PathSyncContext<'a, 'b> {
    syncer: &'a Syncer<'b>,
    paths: &'a NormalizedPaths,
    directory: &'a str,
    observed_at: &'a str,
}

impl PathSyncContext<'_, '_> {
    fn classify(&self, logical_path: &str) -> (String, bool) {
        self.paths.classify(logical_path, self.directory)
    }

    fn artifact_id(
        &self,
        connection: &Connection,
        logical_path: &str,
    ) -> Result<Option<i64>, SyncError> {
        let id = connection
            .query_row(
                "SELECT id FROM artifact WHERE endpoint_id = ?1 AND logical_path = ?2 \
                 ORDER BY id LIMIT 1",
                params![self.syncer.endpoint_id, logical_path],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        Ok(id)
    }

    fn upsert_artifact(
        &self,
        connection: &Connection,
        entry: &RemoteListingEntry,
        blob_hash: Option<&str>,
        status: &str,
    ) -> Result<(i64, bool), SyncError> {
        let logical_path = join_remote_path(self.directory, &entry.name);
        let (kind, ephemeral) = self.classify(&logical_path);
        let raw_meta = format!(
            "{{\"remote_path\": {}, \"raw\": {}}}",
            serde_json::Value::String(logical_path.clone()),
            serde_json::Value::String(entry.raw.clone()),
        );
        if let Some(artifact_id) = self.artifact_id(connection, &logical_path)? {
            connection.execute(
                "UPDATE artifact SET kind = ?1, filename = ?2, blob_hash = ?3, \
                 remote_size = ?4, remote_mtime = ?5, last_seen_at = ?6, \
                 source_kind = ?7, is_ephemeral = ?8, status = ?9, raw_meta = ?10 \
                 WHERE id = ?11",
                params![
                    kind,
                    entry.name,
                    blob_hash,
                    entry.size,
                    entry.mtime,
                    self.observed_at,
                    self.syncer.source_kind,
                    if ephemeral { 1_i64 } else { 0_i64 },
                    status,
                    raw_meta,
                    artifact_id,
                ],
            )?;
            return Ok((artifact_id, false));
        }
        connection.execute(
            "INSERT INTO artifact(\
                kind, logical_path, filename, blob_hash, remote_size, \
                remote_mtime, first_seen_at, last_seen_at, source_kind, \
                endpoint_id, is_ephemeral, status, raw_meta\
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                kind,
                logical_path,
                entry.name,
                blob_hash,
                entry.size,
                entry.mtime,
                self.observed_at,
                self.observed_at,
                self.syncer.source_kind,
                self.syncer.endpoint_id,
                if ephemeral { 1_i64 } else { 0_i64 },
                status,
                raw_meta,
            ],
        )?;
        Ok((connection.last_insert_rowid(), true))
    }

    #[allow(clippy::too_many_arguments)]
    fn observe(
        &self,
        connection: &Connection,
        artifact_id: i64,
        remote_size: Option<i64>,
        remote_mtime: Option<&str>,
        blob_hash: Option<&str>,
        change_kind: &str,
    ) -> Result<(), SyncError> {
        connection.execute(
            "INSERT INTO artifact_observation(\
                artifact_id, observed_at, remote_size, remote_mtime, \
                blob_hash, change_kind\
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                artifact_id,
                self.observed_at,
                remote_size,
                remote_mtime,
                blob_hash,
                change_kind,
            ],
        )?;
        Ok(())
    }
}

#[derive(Default)]
struct ObservationCounts {
    observations: usize,
    created: usize,
    changed: usize,
    metadata_changed: usize,
    returned: usize,
    deferred: usize,
    fetch_failed: usize,
    missing: usize,
}

impl ObservationCounts {
    fn record(&mut self, kind: &str) {
        self.observations += 1;
        match kind {
            "created" => self.created += 1,
            "changed" => self.changed += 1,
            "metadata_changed" => self.metadata_changed += 1,
            "returned" => self.returned += 1,
            "deferred" => self.deferred += 1,
            "fetch_failed" => self.fetch_failed += 1,
            "missing" => self.missing += 1,
            _ => {}
        }
    }
}

impl SyncCounts {
    fn from_result(result: &PathSyncResult, observations: &ObservationCounts) -> Self {
        Self {
            listed: result.listed,
            fetched: result.new.len() + result.changed.len(),
            new: result.new.len(),
            changed: result.changed.len(),
            unchanged: result.unchanged.len(),
            deferred: result.deferred.len(),
            missing: result.missing.len(),
            skipped: result.skipped.len(),
            failed: result.failures.len(),
            observations: observations.observations,
            created: observations.created,
            changed_observations: observations.changed,
            metadata_changed: observations.metadata_changed,
            returned: observations.returned,
            deferred_observations: observations.deferred,
            fetch_failed: observations.fetch_failed,
            missing_observations: observations.missing,
        }
    }
}

struct FetchTemp {
    path: PathBuf,
}

impl Drop for FetchTemp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn create_fetch_target(cache_dir: &Path) -> Result<FetchTemp, SyncError> {
    fs::create_dir_all(cache_dir)?;
    for _ in 0..32 {
        let id = NEXT_FETCH_ID.fetch_add(1, Ordering::Relaxed);
        let path = cache_dir.join(format!("fetch-{}-{id}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                drop(file);
                fs::remove_file(&path)?;
                return Ok(FetchTemp { path });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(SyncError::Io(error)),
        }
    }
    Err(SyncError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique fetch temporary file",
    )))
}

// ---------------------------------------------------------------------------
// Legacy fnmatch.fnmatchcase-compatible glob matching
// ---------------------------------------------------------------------------

enum GlobToken {
    Literal(char),
    AnyChar,
    AnySeq,
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

enum ClassItem {
    Char(char),
    Range(char, char),
}

fn parse_glob(pattern: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                while index + 1 < chars.len() && chars[index + 1] == '*' {
                    index += 1;
                }
                tokens.push(GlobToken::AnySeq);
                index += 1;
            }
            '?' => {
                tokens.push(GlobToken::AnyChar);
                index += 1;
            }
            '[' => {
                let start = index + 1;
                let mut cursor = start;
                if cursor < chars.len() && (chars[cursor] == '!' || chars[cursor] == '^') {
                    cursor += 1;
                }
                if cursor < chars.len() && chars[cursor] == ']' {
                    cursor += 1;
                }
                let mut end = None;
                while cursor < chars.len() {
                    if chars[cursor] == ']' {
                        end = Some(cursor);
                        break;
                    }
                    cursor += 1;
                }
                if let Some(end) = end {
                    let mut inner_start = start;
                    let mut negated = false;
                    if inner_start < end && (chars[inner_start] == '!' || chars[inner_start] == '^')
                    {
                        negated = true;
                        inner_start += 1;
                    }
                    let inner = &chars[inner_start..end];
                    let mut items = Vec::new();
                    let mut item_index = 0;
                    while item_index < inner.len() {
                        if item_index + 2 < inner.len() && inner[item_index + 1] == '-' {
                            items.push(ClassItem::Range(inner[item_index], inner[item_index + 2]));
                            item_index += 3;
                        } else {
                            items.push(ClassItem::Char(inner[item_index]));
                            item_index += 1;
                        }
                    }
                    tokens.push(GlobToken::Class { negated, items });
                    index = end + 1;
                } else {
                    tokens.push(GlobToken::Literal('['));
                    index += 1;
                }
            }
            other => {
                tokens.push(GlobToken::Literal(other));
                index += 1;
            }
        }
    }
    tokens
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let tokens = parse_glob(pattern);
    let chars: Vec<char> = text.chars().collect();
    let mut memo: HashMap<(usize, usize), bool> = HashMap::new();
    fn matches(
        tokens: &[GlobToken],
        chars: &[char],
        token_index: usize,
        char_index: usize,
        memo: &mut HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(cached) = memo.get(&(token_index, char_index)) {
            return *cached;
        }
        let result = if token_index == tokens.len() {
            char_index == chars.len()
        } else {
            match &tokens[token_index] {
                GlobToken::AnySeq => {
                    matches(tokens, chars, token_index + 1, char_index, memo)
                        || (char_index < chars.len()
                            && matches(tokens, chars, token_index, char_index + 1, memo))
                }
                GlobToken::AnyChar => {
                    char_index < chars.len()
                        && matches(tokens, chars, token_index + 1, char_index + 1, memo)
                }
                GlobToken::Literal(expected) => {
                    char_index < chars.len()
                        && chars[char_index] == *expected
                        && matches(tokens, chars, token_index + 1, char_index + 1, memo)
                }
                GlobToken::Class { negated, items } => {
                    if char_index >= chars.len() {
                        false
                    } else {
                        let current = chars[char_index];
                        let hit = items.iter().any(|item| match item {
                            ClassItem::Char(value) => current == *value,
                            ClassItem::Range(start, end) => current >= *start && current <= *end,
                        });
                        let allowed = if *negated { !hit } else { hit };
                        allowed && matches(tokens, chars, token_index + 1, char_index + 1, memo)
                    }
                }
            }
        };
        memo.insert((token_index, char_index), result);
        result
    }
    matches(&tokens, &chars, 0, 0, &mut memo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_matches_legacy_globs() {
        assert!(glob_match(
            "AgendaWithTdocAllocation_*.htm",
            "AgendaWithTdocAllocation_2026.htm"
        ));
        assert!(glob_match("Agenda_*.htm", "Agenda_2026-10-16.htm"));
        assert!(!glob_match("Agenda_*.htm", "agenda_2026.htm"));
        assert!(glob_match("file?.txt", "file1.txt"));
        assert!(!glob_match("file?.txt", "file10.txt"));
        assert!(glob_match("[ab]*.xlsx", "allocation.xlsx"));
        assert!(!glob_match("[!ab]*.xlsx", "allocation.xlsx"));
        assert!(glob_match("a*b*c", "abc"));
        assert!(glob_match("*", "anything/with/slash"));
        assert!(glob_match("literal[", "literal["));
    }

    #[test]
    fn classification_matches_legacy_rules() {
        let paths = NormalizedPaths {
            drafts: "Inbox/Drafts".to_owned(),
            inbox: "Inbox".to_owned(),
            agenda_glob: "AgendaWithTdocAllocation_*.htm".to_owned(),
            excel: "S3-26_meeting_allocation.xlsx".to_owned(),
        };
        assert_eq!(
            paths.classify("Inbox/Drafts/draft.docx", "Inbox/Drafts"),
            ("working_draft".to_owned(), true)
        );
        assert_eq!(
            paths.classify("AgendaWithTdocAllocation_2026-10-16_14h37.htm", ""),
            ("agenda_html".to_owned(), false)
        );
        assert_eq!(
            paths.classify("S3-26_meeting_allocation.xlsx", ""),
            ("allocation_excel".to_owned(), false)
        );
        assert_eq!(
            paths.classify("TDoc_List_Meeting_SA3#130.xls", ""),
            ("allocation_excel".to_owned(), false)
        );
        assert_eq!(
            paths.classify("~$TDoc_List_Meeting_SA3#130.xlsx", ""),
            ("remote_file".to_owned(), false)
        );
        assert_eq!(
            paths.classify("Inbox/S3-264314.zip", "Inbox"),
            ("inbox_document".to_owned(), false)
        );
        assert_eq!(
            paths.classify("Inbox/other.xlsx", "Inbox"),
            ("inbox_document".to_owned(), false)
        );
        assert_eq!(
            paths.classify("misc/notes.txt", "misc"),
            ("remote_file".to_owned(), false)
        );
    }
}
