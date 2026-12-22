//! Mirko session runtime/service facade (S6-27).
//!
//! [`SessionRuntime`] (aliased as [`MeetingRuntime`]) owns one portable
//! meeting folder for one session process:
//!
//! * the portable convention (`meeting.json`, `mirko.sqlite`, `cache/blobs`,
//!   `cache/mirror`, `exports`, `imports`, `logs`) from S6-02..S6-26;
//! * a portable sidecar control database at `<folder>/operations.db` holding
//!   only the shared `glue-core` `operations` and `events` schema
//!   (`CORE_MIGRATIONS`, no schema v8 migration of `mirko.sqlite`); and
//! * a cross-process lock directory at `<folder>/logs/locks`.
//!
//! Both the sidecar database and lock directory live **inside** the meeting
//! folder. The sidecar is created lazily/opened on construction, is
//! deterministic and portable (operation params/results and event payloads
//! contain logical folder-relative paths and domain identifiers, never the
//! absolute folder path), and is safe to delete: deleting it loses only
//! runtime operation/event history, never meeting data. No absolute folder
//! path is written into `meeting.json` or ordinary `mirko.sqlite` rows by this
//! module. No `mirko.sqlite` schema migration is introduced.
//!
//! # Operations, locks and events
//!
//! Mutating/sync/network operations are synchronous and caller-driven,
//! following the Stats/SA3 runtime pattern:
//!
//! 1. Acquire the cross-process [`ResourceLock`] for the session resource
//!    [`SESSION_RESOURCE`] (`"session"`) under `<folder>/logs/locks`. If it is
//!    held elsewhere, return [`MeetingOpsError::Locked`] with the active
//!    operation id (when one can be read) and create **no** operation row.
//! 2. Persist a `queued -> running -> terminal` operation row in
//!    `<folder>/operations.db`, recording the owning PID.
//! 3. Run the work, catching panics. On success store the serialized summary
//!    in `operations.result` and append one event whose kind is the operation
//!    kind (`meeting.sync`, `meeting.fetch.artifact`, ...). On failure store a
//!    bounded error (at most [`MAX_OPERATION_ERROR_CHARS`] characters) and
//!    append one `<kind>.failed` event with a bounded payload.
//! 4. Release the lock on every exit path.
//!
//! Operation rows use the core clock (`glue-core`). Domain timestamps (sync
//! attempts, observations, ingest/export/finalize timestamps, status
//! `server_time`) use the injected runtime clock, defaulting to UTC now;
//! [`SessionRuntime::with_now`] and [`SessionRuntime::with_clock`] make tests
//! and callers deterministic.
//!
//! # Sync cycle
//!
//! [`SessionRuntime::sync_cycle`] mirrors legacy Mirko `SyncWorker.run`:
//!
//! 1. sync the configured remote paths through [`crate::sync::Syncer`];
//! 2. ingest the newest cached `allocation_excel` workbook;
//! 3. ingest the newest cached `agenda_html` artifact selected by filename
//!    timestamp;
//! 4. ingest filename hints/drafts (`FilenameIngestor`);
//! 5. ingest configured mail (`MailIngestor`).
//!
//! Ingestion failures are recorded in the report and degrade `sync_state`
//! (`health = degraded`, `last_error`, preserved `last_success_at`) while
//! keeping previous projections and continuing the remaining steps, matching
//! legacy `SyncWorker`. `next_due_at` is computed through the S6-10 scheduler
//! helpers using the poll settings and meeting window (deterministic zero
//! jitter). A fatal sync-engine error is recorded the same way and fails the
//! operation.
//!
//! # Read-only status
//!
//! [`SessionRuntime::status`] / [`SessionRuntime::health`] take no lock, create
//! no operation/event rows and never touch the network. They read the meeting
//! database and sidecar through short-lived read-only connections and degrade
//! safely (reporting reasons) when either database is missing/corrupt.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_core::db as core_db;
use glue_core::events::{Event, EventLog, EventsError, NewEvent, Severity};
use glue_core::lock::{LockError, ResourceLock};
use glue_core::ops::{Operation, OperationStatus, OperationStore, OpsError};
use glue_core::CORE_MIGRATIONS;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::blobs::{write_contained_file_private, BlobError, BlobStore, ContainmentError};
use crate::config::{ConfigError, ConfigInput, MailSettings, MeetingConfig};
use crate::db::{MirkoDb, MirkoDbError};
use crate::export::{
    self, ExportError, ExportOptions, FinalizeOptions, FinalizeResult, MarkdownExport, MirrorReport,
};
use crate::folder::{MeetingFolder, MeetingFolderError};
use crate::ingest::agenda::{
    self, format_utc_timestamp, AgendaIngestError, AgendaIngestResult, AgendaIngestor,
    IngestOptions, EXCEL_KIND, INGEST_KIND,
};
use crate::ingest::filename_ingest::{FilenameIngestError, FilenameIngestResult, FilenameIngestor};
use crate::mail::consumer::{
    CentralMailClient, CentralMailConsumeReport, CentralMailConsumer, CentralMailConsumerError,
};
use crate::mail::ingest::{MailIngestError, MailIngestResult, MailIngestor};
use crate::manifest::{
    format_timestamp, load_sync_state, record_sync_attempt, set_sync_next_due, ManifestError,
    SyncHealth, SyncState,
};
use crate::scheduler::{meeting_is_active, schedule_next_due, NoJitter, SchedulerError};
use crate::sync::{
    ArtifactFetchResult, FetchOptions, FetchResult, SyncError, SyncOptions, SyncReport, Syncer,
};
use crate::transport::{MeetingTransport, MeetingTransportError, NativeMeetingTransport};

/// Event source label used by session control-database rows.
pub const MEETING_SOURCE: &str = "meeting";

/// Cross-process resource name serializing all mutating session operations.
pub const SESSION_RESOURCE: &str = "session";

/// Portable sidecar control database filename inside the meeting folder.
pub const CONTROL_DB_FILENAME: &str = "operations.db";

/// Relative lock directory inside the meeting folder (`logs/locks`).
pub const LOCK_DIR_RELATIVE: &str = "logs/locks";

/// Stable role identifier reported in status.
pub const SESSION_ROLE: &str = "meeting";

/// Display name reported in status.
pub const SESSION_STATUS_NAME: &str = "Mirko Meeting Session";

/// Crate version reported in status.
pub const SESSION_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Capabilities advertised by the session runtime.
pub const SESSION_CAPABILITIES: &[&str] = &[
    "sync",
    "ingest",
    "fetch",
    "upload",
    "export",
    "finalize",
    "mirror",
    "mail",
    "lineage",
    "conflicts",
    "notes",
    "status",
];

/// Maximum characters retained in operation error rows and failed events.
pub const MAX_OPERATION_ERROR_CHARS: usize = 2048;

/// Maximum characters retained in a success event summary before the payload
/// is replaced by a bounded preview (the core event limit is 256 KiB).
pub const MAX_EVENT_SUMMARY_CHARS: usize = 8192;

/// Operation/event kind for a full sync + ingest cycle.
pub const OP_SYNC: &str = "meeting.sync";
/// Alias for [`OP_SYNC`] (legacy `POST /api/sync` / "sync now").
pub const OP_SYNC_NOW: &str = OP_SYNC;
/// Operation/event kind for fetching pending artifacts for one TDoc.
pub const OP_FETCH_TDOC: &str = "meeting.fetch.tdoc";
/// Operation/event kind for fetching one artifact by id.
pub const OP_FETCH_ARTIFACT: &str = "meeting.fetch.artifact";
/// Operation/event kind for fetching pending artifacts for lineage neighbours.
pub const OP_FETCH_NEIGHBOURS: &str = "meeting.fetch.neighbours";
/// Operation/event kind for uploading an Excel allocation workbook into
/// `imports/` and ingesting it.
pub const OP_EXCEL_UPLOAD: &str = "meeting.excel.upload";
/// Operation/event kind for ingesting Excel bytes directly.
pub const OP_EXCEL_INGEST: &str = "meeting.excel.ingest";
/// Operation/event kind for uploading agenda HTML into `imports/` and
/// ingesting it.
pub const OP_AGENDA_UPLOAD: &str = "meeting.agenda.upload";
/// Operation/event kind for ingesting agenda HTML bytes directly.
pub const OP_AGENDA_INGEST: &str = "meeting.agenda.ingest";
/// Operation/event kind for ingesting configured mail.
pub const OP_MAIL_INGEST: &str = "meeting.mail.ingest";
/// Operation/event kind for consuming central shared mail through the
/// supervisor internal mail API.
pub const OP_CENTRAL_MAIL_INGEST: &str = "meeting.mail.central.ingest";
/// Operation/event kind for writing a deterministic Markdown export.
pub const OP_EXPORT_MARKDOWN: &str = "meeting.export.markdown";
/// Operation/event kind for finalizing a meeting.
pub const OP_FINALIZE: &str = "meeting.finalize";
/// Operation/event kind for materializing the mirror symlinks.
pub const OP_MATERIALIZE_MIRROR: &str = "meeting.mirror.materialize";

type RuntimeClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Resolved portable-folder and runtime sidecar paths for one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingRuntimePaths {
    /// Meeting folder root (`<folder>`).
    pub folder_root: PathBuf,
    /// Portable `meeting.json`.
    pub config_path: PathBuf,
    /// Portable `mirko.sqlite`.
    pub database_path: PathBuf,
    /// Content-addressed blob cache (`cache/blobs`).
    pub blobs_dir: PathBuf,
    /// Mirror symlink root (`cache/mirror`).
    pub mirror_dir: PathBuf,
    /// Export output directory (`exports`).
    pub exports_dir: PathBuf,
    /// Import/upload input directory (`imports`).
    pub imports_dir: PathBuf,
    /// Logs directory (`logs`).
    pub logs_dir: PathBuf,
    /// Portable sidecar control database (`<folder>/operations.db`).
    pub control_db_path: PathBuf,
    /// Cross-process lock directory (`<folder>/logs/locks`).
    pub lock_dir: PathBuf,
}

impl MeetingRuntimePaths {
    /// Derive all runtime paths from an open meeting folder.
    pub fn from_folder(folder: &MeetingFolder) -> Self {
        let root = folder.root().to_path_buf();
        Self {
            folder_root: root.clone(),
            config_path: folder.config_path(),
            database_path: folder.db_path(),
            blobs_dir: folder.blobs_dir(),
            mirror_dir: folder.mirror_dir(),
            exports_dir: folder.exports_dir(),
            imports_dir: folder.imports_dir(),
            logs_dir: folder.logs_dir(),
            control_db_path: root.join(CONTROL_DB_FILENAME),
            lock_dir: root.join(LOCK_DIR_RELATIVE),
        }
    }
}

/// Errors from the session sidecar control database (`operations.db`).
#[derive(Debug, Error)]
pub enum MeetingControlError {
    #[error(transparent)]
    Db(#[from] glue_core::db::DbError),

    #[error(transparent)]
    Migration(#[from] glue_core::db::MigrationError),

    #[error("invalid control database path: {0}")]
    InvalidPath(PathBuf),

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Ops(#[from] OpsError),
}

/// Portable session sidecar control store (`<folder>/operations.db`).
///
/// Applies [`CORE_MIGRATIONS`] idempotently and stores only operations/events.
/// Every helper opens a short-lived connection; no background threads exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingControlStore {
    path: PathBuf,
}

impl MeetingControlStore {
    /// Opens or creates the sidecar control database and applies core
    /// migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MeetingControlError> {
        let path = path.as_ref().to_path_buf();
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Err(MeetingControlError::InvalidPath(path));
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|source| MeetingControlError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut conn = core_db::open(&path)?;
        core_db::run_migrations(&mut conn, CORE_MIGRATIONS)?;
        Ok(Self { path })
    }

    /// Sidecar database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Canonical sidecar path for a portable meeting folder root.
    pub fn path_for_folder(folder_root: impl AsRef<Path>) -> PathBuf {
        folder_root.as_ref().join(CONTROL_DB_FILENAME)
    }

    /// Opens the operation store over this sidecar.
    pub fn operation_store(&self) -> Result<OperationStore, MeetingControlError> {
        Ok(OperationStore::open(&self.path)?)
    }

    /// Opens the event log over this sidecar.
    pub fn event_log(&self) -> Result<EventLog, MeetingControlError> {
        Ok(EventLog::open(&self.path)?)
    }

    /// Appends one event to this sidecar.
    pub fn append_event(&self, event: &NewEvent) -> Result<Event, MeetingControlError> {
        Ok(self.event_log()?.append(event)?)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, MeetingControlError> {
        Ok(self.operation_store()?.list(limit)?)
    }

    /// Lists events with `id > after_id`, oldest first.
    pub fn list_events_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, MeetingControlError> {
        Ok(self.event_log()?.list_after(after_id, limit)?)
    }

    /// Marks active operations with dead/missing owners as `interrupted` and
    /// appends one `operation.interrupted` event per newly interrupted row.
    pub fn reconcile_startup(&self) -> Result<Vec<Operation>, MeetingControlError> {
        let operations = self.operation_store()?;
        let interrupted = operations.reconcile_orphans()?;
        if interrupted.is_empty() {
            return Ok(interrupted);
        }
        let events = self.event_log()?;
        for operation in &interrupted {
            let payload = json!({
                "operation_id": operation.id,
                "kind": operation.kind,
                "resource": operation.resource,
                "status": operation.status.as_str(),
                "error": operation.error,
            });
            let mut event = NewEvent::new(
                "operation.interrupted",
                MEETING_SOURCE,
                Severity::Warning,
                payload,
            )
            .with_operation_id(operation.id);
            if let Some(resource) = &operation.resource {
                event = event.with_key(resource.clone());
            }
            events.append(&event)?;
        }
        Ok(interrupted)
    }
}

/// Typed errors from session runtime construction, operations and persistence.
#[derive(Debug, Error)]
pub enum MeetingOpsError {
    /// Invalid runtime/session configuration or argument.
    #[error("meeting runtime configuration error: {0}")]
    InvalidConfig(String),

    /// The session resource lock is held by another operation.
    #[error(
        "meeting resource `{resource}` is locked by another operation{}",
        .existing_operation
            .map(|id| format!(" (operation {id})"))
            .unwrap_or_default()
    )]
    Locked {
        resource: String,
        existing_operation: Option<i64>,
    },

    #[error(transparent)]
    Lock(#[from] LockError),

    #[error(transparent)]
    Control(#[from] MeetingControlError),

    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Sync(#[from] SyncError),

    #[error(transparent)]
    Agenda(#[from] AgendaIngestError),

    #[error(transparent)]
    Filename(#[from] FilenameIngestError),

    #[error(transparent)]
    Mail(#[from] MailIngestError),

    #[error(transparent)]
    CentralMail(#[from] CentralMailConsumerError),

    #[error(transparent)]
    Export(#[from] ExportError),

    #[error(transparent)]
    Blob(#[from] BlobError),

    #[error(transparent)]
    Containment(#[from] ContainmentError),

    #[error(transparent)]
    Transport(#[from] MeetingTransportError),

    #[error(transparent)]
    Scheduler(#[from] SchedulerError),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// The operation work panicked (caught and recorded as a failed op).
    #[error("meeting operation panicked: {0}")]
    Panicked(String),
}

/// Result of a typed session operation together with its persisted row id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingOperationOutcome<T> {
    /// Sidecar operation row id.
    pub operation_id: i64,
    /// Typed operation outcome.
    pub outcome: T,
}

/// Outcome of one full sync + ingest cycle (legacy `SyncCycleResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleReport {
    /// `"ok"`, `"degraded"` (completed with recorded failures) or `"error"`
    /// (fatal sync failure; returned as a failed operation error instead).
    pub status: String,
    /// Successful downloads from sync (`sync.fetched`).
    pub fetched: usize,
    /// Deferred lazy drafts from sync.
    pub deferred: usize,
    /// Sync report, when the sync engine completed.
    #[serde(default)]
    pub sync: Option<SyncReport>,
    /// Excel ingest status (`ingested`/`unchanged`/`stale`/`None`).
    #[serde(default)]
    pub excel: Option<String>,
    /// Agenda ingest status (`ingested`/`unchanged`/`stale`/`None`).
    #[serde(default)]
    pub agenda: Option<String>,
    /// Structured Excel ingest result when ingest ran successfully.
    #[serde(default)]
    pub excel_ingest: Option<AgendaIngestResult>,
    /// Structured agenda ingest result when ingest ran successfully.
    #[serde(default)]
    pub agenda_ingest: Option<AgendaIngestResult>,
    /// Filename ingest summary.
    #[serde(default)]
    pub drafts: Option<FilenameIngestResult>,
    /// Mail ingest summary.
    #[serde(default)]
    pub mail: Option<MailIngestResult>,
    /// Central shared mail consumer summary when a central mail client is
    /// configured for the session (omitted from JSON when absent to preserve
    /// legacy S6 payloads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub central_mail: Option<CentralMailConsumeReport>,
    /// Collected errors (sync failures/path errors and `"excel: ..."`,
    /// `"agenda: ..."`, `"drafts: ..."`, `"mail: ..."` entries).
    #[serde(default)]
    pub errors: Vec<String>,
    /// Recorded `sync_state.health` (`"ok"`/`"degraded"`).
    pub health: String,
    /// Recorded `sync_state.last_error`.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Injected attempt timestamp (legacy microsecond UTC form).
    pub attempted_at: String,
    /// Computed `sync_state.next_due_at` (millisecond UTC form).
    #[serde(default)]
    pub next_due_at: Option<String>,
}

impl CycleReport {
    /// Successful downloads from sync.
    pub fn fetched(&self) -> usize {
        self.fetched
    }

    /// Whether failures degraded the cycle.
    pub fn is_degraded(&self) -> bool {
        self.status != "ok"
    }
}

/// Sync-state summary embedded in status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingSyncState {
    #[serde(default)]
    pub source_kind: Option<String>,
    pub endpoint_id: String,
    pub health: String,
    #[serde(default)]
    pub last_attempt_at: Option<String>,
    #[serde(default)]
    pub last_success_at: Option<String>,
    #[serde(default)]
    pub next_due_at: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Counts reported in status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingCounts {
    pub tdocs: u64,
    pub tracked: u64,
    pub artifacts: u64,
    pub emails: u64,
    pub open_conflicts: u64,
    pub notes: u64,
    pub operations: u64,
    pub events: u64,
}

/// Health summary in the status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingHealth {
    /// True when no degraded reason was observed.
    pub ok: bool,
    /// Human-readable summary (`Meeting state is healthy` or joined reasons).
    pub detail: String,
    /// Individual degraded reasons (empty when healthy).
    #[serde(default)]
    pub degraded_reasons: Vec<String>,
}

/// Read-only status manifest for one session runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingStatus {
    pub name: String,
    pub role: String,
    pub version: String,
    pub meeting_id: String,
    /// `"ok"` or `"degraded"`.
    pub status: String,
    pub health: MeetingHealth,
    pub sync: MeetingSyncState,
    pub finalized: bool,
    #[serde(default)]
    pub finalized_at: Option<String>,
    #[serde(default)]
    pub export_path: Option<String>,
    pub counts: MeetingCounts,
    pub capabilities: Vec<String>,
    pub server_time: String,
}

/// Mirko session runtime facade for one portable meeting folder.
///
/// `SessionRuntime` is `Send + Sync`. It threads no background threads and
/// [`Self::shutdown`] is an idempotent no-op; cross-process coordination is
/// performed by the persisted sidecar operations/events and the per-session
/// advisory [`ResourceLock`]. Cloning is not provided because the owned
/// [`MeetingFolder`] snapshot is not shared/mutable; callers may wrap a
/// runtime in `Arc` for concurrent read/status access.
pub struct SessionRuntime {
    folder: MeetingFolder,
    paths: MeetingRuntimePaths,
    control: MeetingControlStore,
    transport: Arc<dyn MeetingTransport>,
    clock: RuntimeClock,
    mail_override: Option<Option<MailSettings>>,
    central_mail_client: Option<Arc<dyn CentralMailClient>>,
}

/// Alias matching the [Meetings] role naming.
pub type MeetingRuntime = SessionRuntime;

impl fmt::Debug for SessionRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionRuntime")
            .field("folder", &self.folder)
            .field("paths", &self.paths)
            .field("control", &self.control)
            .field(
                "has_central_mail_client",
                &self.central_mail_client.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl SessionRuntime {
    /// Open a runtime for `folder`, building the default native transport from
    /// the folder's configured source (no network I/O during construction).
    pub fn from_folder(folder: MeetingFolder) -> Result<Self, MeetingOpsError> {
        let transport = NativeMeetingTransport::from_source(&folder.config().source)?;
        Self::from_folder_with_transport(folder, Arc::new(transport))
    }

    /// Create a portable meeting folder at `root` from a validated meeting
    /// configuration and open its runtime (native transport).
    pub fn from_config(
        root: impl AsRef<Path>,
        config: impl ConfigInput,
    ) -> Result<Self, MeetingOpsError> {
        let folder = MeetingFolder::create(root, config)?;
        Self::from_folder(folder)
    }

    /// Open a runtime for `folder` with an injected transport (offline tests
    /// and alternate adapters).
    ///
    /// Creates `<folder>/logs/locks`, opens/creates `<folder>/operations.db`
    /// (applying core migrations) and reconciles orphaned active operations.
    pub fn from_folder_with_transport(
        folder: MeetingFolder,
        transport: Arc<dyn MeetingTransport>,
    ) -> Result<Self, MeetingOpsError> {
        let paths = MeetingRuntimePaths::from_folder(&folder);
        fs::create_dir_all(&paths.lock_dir).map_err(|source| MeetingOpsError::CreateDir {
            path: paths.lock_dir.clone(),
            source,
        })?;
        let control = MeetingControlStore::open(&paths.control_db_path)?;
        let runtime = Self {
            folder,
            paths,
            control,
            transport,
            clock: Arc::new(system_now),
            mail_override: None,
            central_mail_client: None,
        };
        runtime.reconcile_startup()?;
        Ok(runtime)
    }

    /// Inject a UTC clock for all domain timestamps.
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> DateTime<Utc> + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    /// Inject a fixed UTC timestamp for deterministic sync/ingest/export/status.
    pub fn with_now(mut self, now: DateTime<Utc>) -> Self {
        self.clock = Arc::new(move || now);
        self
    }

    /// Override the folder's configured `mail` settings for runtime mail
    /// ingest. Passing `None` disables mail ingest even when `meeting.json`
    /// configures a source.
    pub fn with_mail_settings(mut self, mail: Option<MailSettings>) -> Self {
        self.mail_override = Some(mail);
        self
    }

    /// Attach the supervisor-mediated central shared mail client (S7-21).
    ///
    /// When configured, sync cycles consume central mail through this client
    /// instead of scanning a local mailbox source; when absent, existing
    /// legacy local `MailIngestor` behavior is unchanged.
    pub fn with_central_mail_client(mut self, client: Arc<dyn CentralMailClient>) -> Self {
        self.central_mail_client = Some(client);
        self
    }

    /// Attached central shared mail client, if any.
    pub fn central_mail_client(&self) -> Option<&Arc<dyn CentralMailClient>> {
        self.central_mail_client.as_ref()
    }

    /// The owned portable meeting folder handle.
    pub fn folder(&self) -> &MeetingFolder {
        &self.folder
    }

    /// Current cached meeting configuration snapshot.
    pub fn config(&self) -> &MeetingConfig {
        self.folder.config()
    }

    /// Handle to the folder's `mirko.sqlite` database.
    pub fn db(&self) -> MirkoDb {
        MirkoDb::new(self.folder.db_path())
    }

    /// Resolved portable-folder and sidecar paths.
    pub fn paths(&self) -> &MeetingRuntimePaths {
        &self.paths
    }

    /// Portable sidecar control store (`operations.db`).
    pub fn control_store(&self) -> &MeetingControlStore {
        &self.control
    }

    /// Injected meeting transport.
    pub fn transport(&self) -> &Arc<dyn MeetingTransport> {
        &self.transport
    }

    /// Idempotent shutdown no-op (operations are synchronous; no threads).
    pub fn shutdown(&self) {}

    /// Current time from the injected runtime clock.
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    /// Effective mail settings used by mail ingest.
    pub fn effective_mail_settings(&self) -> Option<MailSettings> {
        match &self.mail_override {
            Some(mail) => mail.clone(),
            None => self.folder.config().mail.clone(),
        }
    }

    /// Fetch one persisted operation row.
    pub fn operation(&self, id: i64) -> Result<Option<Operation>, MeetingOpsError> {
        Ok(self.control.operation_store()?.get(id)?)
    }

    /// List persisted operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, MeetingOpsError> {
        Ok(self.control.list_operations(limit)?)
    }

    /// List events linked to one operation, oldest first.
    pub fn events_for_operation(
        &self,
        operation_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, MeetingOpsError> {
        Ok(self
            .control
            .event_log()?
            .for_operation(operation_id, limit)?)
    }

    /// List events with `id > after_id`, oldest first.
    pub fn list_events_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, MeetingOpsError> {
        Ok(self.control.list_events_after(after_id, limit)?)
    }

    /// Reconcile active operations whose owners are missing/dead as
    /// `interrupted`, appending one `operation.interrupted` event per row.
    pub fn reconcile_startup(&self) -> Result<Vec<Operation>, MeetingOpsError> {
        Ok(self.control.reconcile_startup()?)
    }

    /// Run one typed synchronous operation under the session lock.
    ///
    /// `work` returns `(outcome, summary)`: `outcome` is returned to the
    /// caller and `summary` (a bounded JSON view) is persisted in
    /// `operations.result` and used for the success event payload. Errors and
    /// panics are persisted as failed operations with a `<kind>.failed` event
    /// and a bounded error message. A busy lock returns
    /// [`MeetingOpsError::Locked`] without creating an operation row.
    pub fn run_operation<T, F>(
        &self,
        kind: &str,
        params: &Value,
        requested_by: Option<&str>,
        work: F,
    ) -> Result<MeetingOperationOutcome<T>, MeetingOpsError>
    where
        F: FnOnce() -> Result<(T, Value), MeetingOpsError>,
    {
        let _lock = match ResourceLock::try_acquire(&self.paths.lock_dir, SESSION_RESOURCE)? {
            Some(lock) => lock,
            None => {
                let existing_operation = self
                    .control
                    .operation_store()
                    .ok()
                    .and_then(|store| store.active_for_resource(SESSION_RESOURCE).ok().flatten())
                    .map(|operation| operation.id);
                return Err(MeetingOpsError::Locked {
                    resource: SESSION_RESOURCE.to_owned(),
                    existing_operation,
                });
            }
        };
        let params_json = serde_json::to_string(params)?;
        let operations = self.control.operation_store()?;
        let operation = operations.create(
            kind,
            Some(SESSION_RESOURCE),
            Some(&params_json),
            requested_by,
        )?;
        operations.start(operation.id, i64::from(std::process::id()))?;

        let work_result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
            Ok(result) => result,
            Err(payload) => Err(MeetingOpsError::Panicked(panic_message(payload.as_ref()))),
        };

        match work_result {
            Ok((outcome, summary)) => {
                let result_json = serde_json::to_string(&summary)?;
                let event_payload = success_payload(operation.id, kind, &summary);
                operations.finish(
                    operation.id,
                    OperationStatus::Succeeded,
                    Some(&result_json),
                    None,
                )?;
                let event = NewEvent::new(kind, MEETING_SOURCE, Severity::Info, event_payload)
                    .with_operation_id(operation.id)
                    .with_key(SESSION_RESOURCE);
                self.control.append_event(&event)?;
                Ok(MeetingOperationOutcome {
                    operation_id: operation.id,
                    outcome,
                })
            }
            Err(error) => {
                let message = bounded_message(&error.to_string());
                let finish =
                    operations.finish(operation.id, OperationStatus::Failed, None, Some(&message));
                let event = NewEvent::new(
                    format!("{kind}.failed"),
                    MEETING_SOURCE,
                    Severity::Error,
                    json!({
                        "operation_id": operation.id,
                        "kind": kind,
                        "resource": SESSION_RESOURCE,
                        "status": "failed",
                        "error": message,
                    }),
                )
                .with_operation_id(operation.id)
                .with_key(SESSION_RESOURCE);
                let appended = self.control.append_event(&event);
                if let Err(finish_error) = finish {
                    return Err(MeetingOpsError::Ops(finish_error));
                }
                if let Err(event_error) = appended {
                    return Err(MeetingOpsError::Control(event_error));
                }
                Err(error)
            }
        }
    }

    // ---------------------------------------------------------------------
    // Sync cycle
    // ---------------------------------------------------------------------

    /// Run one serial sync + ingest cycle (legacy `SyncWorker.run`).
    pub fn sync_cycle(&self) -> Result<MeetingOperationOutcome<CycleReport>, MeetingOpsError> {
        self.sync_cycle_with_options(&SyncOptions::default())
    }

    /// Alias for [`Self::sync_cycle`] (legacy "sync now").
    pub fn sync_now(&self) -> Result<MeetingOperationOutcome<CycleReport>, MeetingOpsError> {
        self.sync_cycle()
    }

    /// Alias for [`Self::sync_cycle`].
    pub fn run_cycle(&self) -> Result<MeetingOperationOutcome<CycleReport>, MeetingOpsError> {
        self.sync_cycle()
    }

    /// Run the cycle with explicit sync options (still followed by the legacy
    /// ingest steps).
    pub fn sync_cycle_with_options(
        &self,
        options: &SyncOptions,
    ) -> Result<MeetingOperationOutcome<CycleReport>, MeetingOpsError> {
        let options = options.clone();
        let params = json!({
            "mode": "cycle",
            "options": serde_json::to_value(&options)?,
        });
        self.run_operation(OP_SYNC, &params, None, move || {
            let attempted_at = self.now();
            let attempted_text = format_utc_timestamp(attempted_at);
            let mut errors: Vec<String> = Vec::new();
            let sync_report: SyncReport = match self.syncer().sync_with_options(&options) {
                Ok(report) => {
                    for failure in &report.failures {
                        errors.push(format!("{}: {}", failure.path, failure.error));
                    }
                    for path in &report.paths {
                        if let Some(error) = &path.error {
                            errors.push(format!("{}: {}", path.path, error));
                        }
                    }
                    report
                }
                Err(error) => {
                    let message = error.to_string();
                    let fatal_errors = vec![message];
                    let _ = self.record_sync_state(attempted_at, true, &fatal_errors)?;
                    return Err(MeetingOpsError::Sync(error));
                }
            };

            let mut excel_status = None;
            let mut excel_ingest = None;
            match self.ingest_latest_excel() {
                Ok(Some(result)) => {
                    excel_status = Some(result.status.as_str().to_owned());
                    excel_ingest = Some(result);
                }
                Ok(None) => {}
                Err(error) => {
                    errors.push(format!("excel: {error}"));
                    excel_status = Some("stale".to_owned());
                }
            }

            let mut agenda_status = None;
            let mut agenda_ingest = None;
            match self.ingest_latest_agenda() {
                Ok(Some(result)) => {
                    agenda_status = Some(result.status.as_str().to_owned());
                    agenda_ingest = Some(result);
                }
                Ok(None) => {}
                Err(error) => {
                    errors.push(format!("agenda: {error}"));
                    agenda_status = Some("stale".to_owned());
                }
            }

            let mut drafts = None;
            let drafts_result = (|| -> Result<FilenameIngestResult, MeetingOpsError> {
                let clock = Arc::clone(&self.clock);
                let ingestor =
                    FilenameIngestor::from_folder(&self.folder)?.with_clock(move || clock());
                Ok(ingestor.ingest()?)
            })();
            match drafts_result {
                Ok(result) => {
                    errors.extend(result.issues.iter().cloned());
                    drafts = Some(result);
                }
                Err(error) => errors.push(format!("drafts: {error}")),
            }

            let mut mail = None;
            let mut central_mail = None;
            if let Some(client) = self.central_mail_client.clone() {
                match self.central_mail_consume_core(client) {
                    Ok(report) => {
                        errors.extend(report.errors.iter().cloned());
                        central_mail = Some(report);
                    }
                    Err(error) => errors.push(format!("mail: {error}")),
                }
            } else {
                let mail_result = (|| -> Result<MailIngestResult, MeetingOpsError> {
                    let clock = Arc::clone(&self.clock);
                    let ingestor = MailIngestor::new(&self.folder)?
                        .with_mail_settings(self.effective_mail_settings())
                        .with_clock(move || format_utc_timestamp(clock()));
                    Ok(ingestor.ingest()?)
                })();
                match mail_result {
                    Ok(result) => {
                        errors.extend(result.errors.iter().cloned());
                        mail = Some(result);
                    }
                    Err(error) => errors.push(format!("mail: {error}")),
                }
            }

            let failed = !errors.is_empty();
            let recorded = self.record_sync_state(attempted_at, failed, &errors)?;
            let fetched = sync_report.fetched;
            let deferred = sync_report.deferred;
            let report = CycleReport {
                status: if failed { "degraded" } else { "ok" }.to_owned(),
                fetched,
                deferred,
                sync: Some(sync_report),
                excel: excel_status,
                agenda: agenda_status,
                excel_ingest,
                agenda_ingest,
                drafts,
                mail,
                central_mail,
                errors,
                health: recorded.health.as_str().to_owned(),
                last_error: recorded.last_error.clone(),
                attempted_at: attempted_text,
                next_due_at: recorded.next_due_at.clone(),
            };
            let mail_kind = if report.central_mail.is_some() {
                None
            } else {
                self.effective_mail_settings().map(|mail| mail.kind)
            };
            let mut summary = cycle_summary(&report, mail_kind.as_deref());
            if let Some(central) = &report.central_mail {
                if let Value::Object(map) = &mut summary {
                    map.insert("central_mail".to_owned(), serde_json::to_value(central)?);
                }
            }
            Ok((report, summary))
        })
    }

    /// Whether automatic sync is due at `now` according to `poll.auto_sync`
    /// and the persisted `sync_state.next_due_at` (initial state is due).
    ///
    /// Read-only: creates no operation and takes no lock.
    pub fn due(&self, now: DateTime<Utc>) -> Result<bool, MeetingOpsError> {
        let config = self.folder.config();
        if !config.poll.auto_sync {
            return Ok(false);
        }
        let connection = self.folder.open_db_read_only()?;
        let next_due: Option<Option<String>> = connection
            .query_row(
                "SELECT next_due_at FROM sync_state \
                 WHERE source_kind = ?1 AND endpoint_id = ?2",
                params![config.source.kind, config.source.endpoint_id()],
                |row| row.get(0),
            )
            .optional()?;
        match next_due {
            None | Some(None) => Ok(true),
            Some(Some(raw)) if raw.is_empty() => Ok(true),
            Some(Some(raw)) => Ok(match DateTime::parse_from_rfc3339(&raw) {
                Ok(due_at) => now >= due_at.with_timezone(&Utc),
                Err(_) => true,
            }),
        }
    }

    /// Run the sync cycle when [`Self::due`] is true, otherwise return `None`.
    ///
    /// The cycle's domain timestamps still come from the injected runtime
    /// clock; `now` is the scheduler decision time.
    pub fn tick(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Option<MeetingOperationOutcome<CycleReport>>, MeetingOpsError> {
        if !self.due(now)? {
            return Ok(None);
        }
        Ok(Some(self.sync_cycle()?))
    }

    // ---------------------------------------------------------------------
    // On-demand fetch
    // ---------------------------------------------------------------------

    /// Fetch pending/failed artifacts attached to `tdoc_number` (with lineage
    /// expansion governed by `options.include_lineage`).
    pub fn fetch_tdoc(
        &self,
        tdoc_number: &str,
        options: &FetchOptions,
    ) -> Result<MeetingOperationOutcome<FetchResult>, MeetingOpsError> {
        let tdoc = tdoc_number.to_owned();
        let options = options.clone();
        let params = json!({
            "tdoc_number": tdoc,
            "options": serde_json::to_value(&options)?,
        });
        self.run_operation(OP_FETCH_TDOC, &params, None, move || {
            let result = self.syncer().fetch_for_tdoc(&tdoc, &options)?;
            let summary = fetch_summary(&tdoc, &result);
            Ok((result, summary))
        })
    }

    /// Fetch one artifact by id on demand.
    pub fn fetch_artifact(
        &self,
        artifact_id: i64,
        options: &FetchOptions,
    ) -> Result<MeetingOperationOutcome<ArtifactFetchResult>, MeetingOpsError> {
        let options = options.clone();
        let params = json!({
            "artifact_id": artifact_id,
            "options": serde_json::to_value(&options)?,
        });
        self.run_operation(OP_FETCH_ARTIFACT, &params, None, move || {
            let result = self.syncer().fetch_artifact(artifact_id, &options)?;
            let summary = serde_json::to_value(&result)?;
            Ok((result, summary))
        })
    }

    /// Fetch pending/failed artifacts for the lineage neighbours of
    /// `tdoc_number` (the undirected lineage component excluding the TDoc
    /// itself).
    pub fn fetch_neighbours(
        &self,
        tdoc_number: &str,
        options: &FetchOptions,
    ) -> Result<MeetingOperationOutcome<FetchResult>, MeetingOpsError> {
        let tdoc = tdoc_number.to_owned();
        let options = options.clone();
        let params = json!({
            "tdoc_number": tdoc,
            "options": serde_json::to_value(&options)?,
        });
        self.run_operation(OP_FETCH_NEIGHBOURS, &params, None, move || {
            let syncer = self.syncer();
            let component = syncer.lineage_component(&tdoc)?;
            let neighbours: Vec<String> = component
                .into_iter()
                .filter(|member| member != &tdoc)
                .collect();
            let mut local_options = options;
            local_options.include_lineage = false;
            let result = if neighbours.is_empty() {
                FetchResult::default()
            } else {
                syncer.fetch_missing_for_tdocs(
                    neighbours.iter().map(String::as_str),
                    &local_options,
                )?
            };
            let mut summary = fetch_summary(&tdoc, &result);
            if let Value::Object(map) = &mut summary {
                map.insert("neighbours".to_owned(), json!(neighbours));
            }
            Ok((result, summary))
        })
    }

    // ---------------------------------------------------------------------
    // Uploads / ingest
    // ---------------------------------------------------------------------

    /// Upload an Excel allocation workbook into `<folder>/imports/<filename>`
    /// and ingest it through S6-14/S6-13.
    ///
    /// `filename` must be a plain `.xlsx`/`.xls` basename (no path
    /// components). The persisted operation summary contains only the
    /// folder-relative filename.
    pub fn upload_excel(
        &self,
        filename: &str,
        bytes: impl AsRef<[u8]>,
        force: bool,
    ) -> Result<MeetingOperationOutcome<AgendaIngestResult>, MeetingOpsError> {
        let filename = filename.to_owned();
        let bytes = bytes.as_ref();
        let params = json!({
            "filename": filename,
            "force": force,
            "bytes": bytes.len(),
        });
        self.run_operation(OP_EXCEL_UPLOAD, &params, None, move || {
            self.upload_excel_core(&filename, bytes, force)
        })
    }

    /// Upload an Excel workbook read from a local file path, deriving the
    /// plain filename from the source basename unless overridden.
    pub fn upload_excel_file(
        &self,
        source: impl AsRef<Path>,
        filename: Option<&str>,
        force: bool,
    ) -> Result<MeetingOperationOutcome<AgendaIngestResult>, MeetingOpsError> {
        let source = source.as_ref().to_path_buf();
        let filename = filename
            .map(str::to_owned)
            .or_else(|| {
                source
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let params = json!({
            "filename": filename,
            "force": force,
            "source": "file",
        });
        self.run_operation(OP_EXCEL_UPLOAD, &params, None, move || {
            validate_plain_filename(&filename, &[".xlsx", ".xls"], "excel")?;
            let bytes = fs::read(&source).map_err(|error| {
                MeetingOpsError::InvalidInput(format!(
                    "failed to read {}: {}",
                    filename,
                    error.kind()
                ))
            })?;
            self.upload_excel_core(&filename, &bytes, force)
        })
    }

    /// Ingest Excel allocation workbook bytes without saving an import copy.
    pub fn ingest_excel(
        &self,
        bytes: impl AsRef<[u8]>,
        path: Option<&str>,
        force: bool,
    ) -> Result<MeetingOperationOutcome<AgendaIngestResult>, MeetingOpsError> {
        let path = path.map(str::to_owned);
        let bytes = bytes.as_ref();
        let params = json!({
            "path": path,
            "force": force,
            "bytes": bytes.len(),
        });
        self.run_operation(OP_EXCEL_INGEST, &params, None, move || {
            if bytes.is_empty() {
                return Err(MeetingOpsError::InvalidInput("empty workbook".to_owned()));
            }
            let result = self.agenda_ingestor()?.ingest_excel(
                bytes,
                path.as_deref(),
                &IngestOptions::default().with_force(force),
            )?;
            let summary = ingest_summary(path.as_deref(), &result);
            Ok((result, summary))
        })
    }

    /// Upload an agenda HTML file into `<folder>/imports/<filename>` and
    /// ingest it through S6-11/S6-12/S6-13.
    pub fn upload_agenda(
        &self,
        filename: &str,
        bytes: impl AsRef<[u8]>,
        force: bool,
    ) -> Result<MeetingOperationOutcome<AgendaIngestResult>, MeetingOpsError> {
        let filename = filename.to_owned();
        let bytes = bytes.as_ref();
        let params = json!({
            "filename": filename,
            "force": force,
            "bytes": bytes.len(),
        });
        self.run_operation(OP_AGENDA_UPLOAD, &params, None, move || {
            self.upload_agenda_core(&filename, bytes, force)
        })
    }

    /// Upload an agenda HTML file read from a local file path.
    pub fn upload_agenda_file(
        &self,
        source: impl AsRef<Path>,
        filename: Option<&str>,
        force: bool,
    ) -> Result<MeetingOperationOutcome<AgendaIngestResult>, MeetingOpsError> {
        let source = source.as_ref().to_path_buf();
        let filename = filename
            .map(str::to_owned)
            .or_else(|| {
                source
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let params = json!({
            "filename": filename,
            "force": force,
            "source": "file",
        });
        self.run_operation(OP_AGENDA_UPLOAD, &params, None, move || {
            validate_plain_filename(&filename, &[".htm", ".html"], "agenda")?;
            let bytes = fs::read(&source).map_err(|error| {
                MeetingOpsError::InvalidInput(format!(
                    "failed to read {}: {}",
                    filename,
                    error.kind()
                ))
            })?;
            self.upload_agenda_core(&filename, &bytes, force)
        })
    }

    /// Ingest agenda HTML bytes without saving an import copy.
    pub fn ingest_agenda(
        &self,
        bytes: impl AsRef<[u8]>,
        path: Option<&str>,
        force: bool,
    ) -> Result<MeetingOperationOutcome<AgendaIngestResult>, MeetingOpsError> {
        let path = path.map(str::to_owned);
        let bytes = bytes.as_ref();
        let params = json!({
            "path": path,
            "force": force,
            "bytes": bytes.len(),
        });
        self.run_operation(OP_AGENDA_INGEST, &params, None, move || {
            if bytes.is_empty() {
                return Err(MeetingOpsError::InvalidInput("empty agenda".to_owned()));
            }
            let result = self.agenda_ingestor()?.ingest_html(
                bytes,
                path.as_deref(),
                &IngestOptions::default().with_force(force),
            )?;
            let summary = ingest_summary(path.as_deref(), &result);
            Ok((result, summary))
        })
    }

    /// Ingest mail using the effective mail settings (runtime override or
    /// `meeting.json` `mail` section).
    pub fn ingest_mail(
        &self,
    ) -> Result<MeetingOperationOutcome<MailIngestResult>, MeetingOpsError> {
        let mail = self.effective_mail_settings();
        let params = json!({
            "kind": mail.as_ref().map(|settings| settings.kind.as_str()),
        });
        self.run_operation(OP_MAIL_INGEST, &params, None, move || {
            let clock = Arc::clone(&self.clock);
            let ingestor = MailIngestor::new(&self.folder)?
                .with_mail_settings(mail)
                .with_clock(move || format_utc_timestamp(clock()));
            let result = ingestor.ingest()?;
            let summary = mail_summary(&result);
            Ok((result, summary))
        })
    }

    /// Consume central shared mail through the attached
    /// [`CentralMailClient`], updating durable per-session occurrence cursors
    /// and ingesting new matching emails into the portable folder.
    ///
    /// Returns a typed configuration error when no central mail client was
    /// attached.
    pub fn ingest_central_mail(
        &self,
    ) -> Result<MeetingOperationOutcome<CentralMailConsumeReport>, MeetingOpsError> {
        let client = self.central_mail_client.clone().ok_or_else(|| {
            MeetingOpsError::InvalidConfig(
                "central mail client is not configured for this session".to_owned(),
            )
        })?;
        let params = json!({ "mode": "central" });
        self.run_operation(OP_CENTRAL_MAIL_INGEST, &params, None, move || {
            let report = self.central_mail_consume_core(client)?;
            let summary = serde_json::to_value(&report)?;
            Ok((report, summary))
        })
    }

    // ---------------------------------------------------------------------
    // Export / finalize / mirror
    // ---------------------------------------------------------------------

    /// Write a deterministic Markdown export; `now` defaults to the injected
    /// runtime clock.
    pub fn export_markdown(
        &self,
        options: &ExportOptions,
        now: Option<DateTime<Utc>>,
    ) -> Result<MeetingOperationOutcome<MarkdownExport>, MeetingOpsError> {
        let moment = now.unwrap_or_else(|| self.now());
        let options = options.clone();
        let params = serde_json::to_value(&options)?;
        self.run_operation(OP_EXPORT_MARKDOWN, &params, None, move || {
            let exported = export::export_markdown(&self.folder, &options, moment)?;
            // Keep the persisted summary folder-relative (never the absolute
            // transient path in `MarkdownExport::path`).
            let summary = json!({
                "relative_path": exported.relative_path,
                "bytes": exported.markdown.len(),
                "generated_at": format_utc_timestamp(moment),
            });
            Ok((exported, summary))
        })
    }

    /// Finalize the meeting (reingest latest agenda, export all TDocs,
    /// optionally mirror, persist metadata); `now` defaults to the runtime
    /// clock.
    pub fn finalize(
        &self,
        options: &FinalizeOptions,
        now: Option<DateTime<Utc>>,
    ) -> Result<MeetingOperationOutcome<FinalizeResult>, MeetingOpsError> {
        let moment = now.unwrap_or_else(|| self.now());
        let options = options.clone();
        let params = serde_json::to_value(&options)?;
        self.run_operation(OP_FINALIZE, &params, None, move || {
            let result = export::finalize(&self.folder, &options, moment)?;
            let summary = serde_json::to_value(&result)?;
            Ok((result, summary))
        })
    }

    /// Materialize (or refresh) the Markdown mirror symlinks under
    /// `cache/mirror`.
    pub fn materialize_mirror(
        &self,
    ) -> Result<MeetingOperationOutcome<MirrorReport>, MeetingOpsError> {
        self.run_operation(OP_MATERIALIZE_MIRROR, &json!({}), None, move || {
            let result = export::materialize_mirror(&self.folder)?;
            let summary = serde_json::to_value(&result)?;
            Ok((result, summary))
        })
    }

    // ---------------------------------------------------------------------
    // Status / health
    // ---------------------------------------------------------------------

    /// Read-only session status manifest (no lock, no operation row, no
    /// network, no mutation). Missing/corrupt state degrades safely.
    pub fn status(&self) -> MeetingStatus {
        collect_status(&self.folder, &self.paths, self.now())
    }

    /// Alias for [`Self::status`] returning the same read-only manifest.
    pub fn health(&self) -> MeetingStatus {
        self.status()
    }

    // ---------------------------------------------------------------------
    // Internal helpers
    // ---------------------------------------------------------------------

    fn central_mail_consume_core(
        &self,
        client: Arc<dyn CentralMailClient>,
    ) -> Result<CentralMailConsumeReport, MeetingOpsError> {
        let clock = Arc::clone(&self.clock);
        let consumer = CentralMailConsumer::new(&self.folder, client)
            .with_clock(move || format_utc_timestamp(clock()));
        Ok(consumer.consume()?)
    }

    fn syncer(&self) -> Syncer<'_> {
        let clock = Arc::clone(&self.clock);
        Syncer::new(&self.folder, self.transport.as_ref())
            .with_blobs(BlobStore::new(self.folder.blobs_dir()))
            .with_clock(move || clock())
    }

    fn agenda_ingestor(&self) -> Result<AgendaIngestor, MeetingOpsError> {
        let clock = Arc::clone(&self.clock);
        Ok(AgendaIngestor::from_folder(&self.folder)?.with_clock(move || clock()))
    }

    fn upload_excel_core(
        &self,
        filename: &str,
        bytes: &[u8],
        force: bool,
    ) -> Result<(AgendaIngestResult, Value), MeetingOpsError> {
        validate_plain_filename(filename, &[".xlsx", ".xls"], "excel")?;
        if bytes.is_empty() {
            return Err(MeetingOpsError::InvalidInput("empty workbook".to_owned()));
        }
        let relative = format!("imports/{filename}");
        write_contained_file_private(self.folder.root(), &relative, bytes)?;
        let result = self.agenda_ingestor()?.ingest_excel(
            bytes,
            Some(filename),
            &IngestOptions::default().with_force(force),
        )?;
        let summary = ingest_summary(Some(filename), &result);
        Ok((result, summary))
    }

    fn upload_agenda_core(
        &self,
        filename: &str,
        bytes: &[u8],
        force: bool,
    ) -> Result<(AgendaIngestResult, Value), MeetingOpsError> {
        validate_plain_filename(filename, &[".htm", ".html"], "agenda")?;
        if bytes.is_empty() {
            return Err(MeetingOpsError::InvalidInput("empty agenda".to_owned()));
        }
        let relative = format!("imports/{filename}");
        write_contained_file_private(self.folder.root(), &relative, bytes)?;
        let result = self.agenda_ingestor()?.ingest_html(
            bytes,
            Some(filename),
            &IngestOptions::default().with_force(force),
        )?;
        let summary = ingest_summary(Some(filename), &result);
        Ok((result, summary))
    }

    fn ingest_latest_excel(&self) -> Result<Option<AgendaIngestResult>, MeetingOpsError> {
        let (logical_path, blob_hash) = {
            let connection = self.folder.open_db_read_only()?;
            let row: Option<(String, String)> = connection
                .query_row(
                    "SELECT logical_path, blob_hash FROM artifact \
                     WHERE kind = ?1 AND blob_hash IS NOT NULL \
                     ORDER BY id DESC LIMIT 1",
                    [EXCEL_KIND],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((logical_path, blob_hash)) = row else {
                return Ok(None);
            };
            (logical_path, blob_hash)
        };
        let raw = BlobStore::new(self.folder.blobs_dir()).read_bytes(&blob_hash)?;
        let result = self.agenda_ingestor()?.ingest_excel(
            &raw,
            Some(&logical_path),
            &IngestOptions::default(),
        )?;
        Ok(Some(result))
    }

    fn ingest_latest_agenda(&self) -> Result<Option<AgendaIngestResult>, MeetingOpsError> {
        let (logical_path, blob_hash) = {
            let connection = self.folder.open_db_read_only()?;
            let mut statement = connection.prepare(
                "SELECT logical_path, filename, blob_hash FROM artifact \
                 WHERE kind = ?1 AND blob_hash IS NOT NULL ORDER BY id DESC",
            )?;
            let rows = statement.query_map([INGEST_KIND], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut by_name: BTreeMap<String, (String, String)> = BTreeMap::new();
            for row in rows {
                let (logical_path, filename, blob_hash) = row?;
                let name = if filename.is_empty() {
                    logical_path.clone()
                } else {
                    filename
                };
                by_name.insert(name, (logical_path, blob_hash));
            }
            let Some(latest) = agenda::select_latest_agenda(by_name.keys().map(String::as_str))
            else {
                return Ok(None);
            };
            let Some(entry) = by_name.get(&latest) else {
                return Ok(None);
            };
            entry.clone()
        };
        let raw = BlobStore::new(self.folder.blobs_dir()).read_bytes(&blob_hash)?;
        let result = self.agenda_ingestor()?.ingest_html(
            &raw,
            Some(&logical_path),
            &IngestOptions::default(),
        )?;
        Ok(Some(result))
    }

    fn record_sync_state(
        &self,
        attempted_at: DateTime<Utc>,
        failed: bool,
        errors: &[String],
    ) -> Result<SyncState, MeetingOpsError> {
        let config = self.folder.config();
        let source_kind = config.source.kind.as_str();
        let endpoint_id = config.source.endpoint_id();
        let error_text = if failed {
            Some(bounded_message(&errors.join("; ")))
        } else {
            None
        };
        let active = meeting_is_active(&config.meeting, attempted_at).unwrap_or(false);
        let database = self.folder.open_db()?;
        let mut connection = database.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = load_sync_state(&transaction, source_kind, &endpoint_id)?;
        let failures = if failed {
            if previous
                .as_ref()
                .is_some_and(|state| state.health == SyncHealth::Degraded)
            {
                2
            } else {
                1
            }
        } else {
            0
        };
        let mut jitter = NoJitter;
        let next_due =
            schedule_next_due(&config.poll, active, failures, attempted_at, &mut jitter)?;
        let next_due_text = next_due.map(format_timestamp);
        let mut state = record_sync_attempt(
            &transaction,
            source_kind,
            &endpoint_id,
            attempted_at,
            error_text.as_deref(),
        )?;
        set_sync_next_due(
            &transaction,
            source_kind,
            &endpoint_id,
            next_due_text.as_deref(),
        )?;
        transaction.commit()?;
        state.next_due_at = next_due_text;
        Ok(state)
    }
}

fn system_now() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos()).unwrap_or_else(|| {
        DateTime::<Utc>::from_timestamp(0, 0).expect("Unix epoch is a valid UTC timestamp")
    })
}

/// Bounds an error message to [`MAX_OPERATION_ERROR_CHARS`] Unicode scalars.
pub fn bounded_message(message: &str) -> String {
    message.chars().take(MAX_OPERATION_ERROR_CHARS).collect()
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

fn success_payload(operation_id: i64, kind: &str, summary: &Value) -> Value {
    let bounded = bounded_summary(summary);
    json!({
        "operation_id": operation_id,
        "kind": kind,
        "resource": SESSION_RESOURCE,
        "status": "succeeded",
        "summary": bounded,
    })
}

fn bounded_summary(summary: &Value) -> Value {
    let text = serde_json::to_string(summary).unwrap_or_default();
    if text.len() <= MAX_EVENT_SUMMARY_CHARS {
        summary.clone()
    } else {
        json!({
            "truncated": true,
            "original_bytes": text.len(),
            "preview": text.chars().take(MAX_EVENT_SUMMARY_CHARS).collect::<String>(),
        })
    }
}

fn validate_plain_filename(
    filename: &str,
    extensions: &[&str],
    label: &str,
) -> Result<(), MeetingOpsError> {
    if filename.trim().is_empty()
        || filename.len() > 255
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
        || filename.chars().any(|character| character.is_control())
    {
        return Err(MeetingOpsError::InvalidInput(format!(
            "{label} filename must be a plain file name"
        )));
    }
    let lowercase = filename.to_ascii_lowercase();
    if !extensions
        .iter()
        .any(|extension| lowercase.ends_with(extension))
    {
        return Err(MeetingOpsError::InvalidInput(format!(
            "{label} filename must end with {}",
            extensions.join(" or ")
        )));
    }
    Ok(())
}

fn ingest_summary(path: Option<&str>, result: &AgendaIngestResult) -> Value {
    json!({
        "status": result.status.as_str(),
        "path": path,
        "ingest_run_id": result.ingest_run_id,
        "content_hash": result.content_hash,
        "row_count": result.row_count,
        "edge_count": result.edge_count,
        "issue_count": result.issue_count,
        "source_timestamp": result.source_timestamp,
    })
}

fn fetch_summary(tdoc_number: &str, result: &FetchResult) -> Value {
    json!({
        "tdoc_number": tdoc_number,
        "fetched": result.fetched,
        "skipped": result.skipped,
        "failures": result.failures,
        "counts": result.counts,
        "result_count": result.results.len(),
    })
}

fn drafts_summary(result: &FilenameIngestResult) -> Value {
    json!({
        "processed": result.processed,
        "attached": result.attached,
        "provisional": result.provisional,
        "hints": result.hints,
        "unfiled_count": result.unfiled.len(),
        "issue_count": result.issues.len(),
    })
}

fn mail_summary(result: &MailIngestResult) -> Value {
    json!({
        "kind": result.kind.as_ref().map(|kind| kind.as_str()),
        "examined": result.examined,
        "new_messages": result.new_messages,
        "skipped": result.skipped,
        "mentions": result.mentions,
        "provisional": result.provisional,
        "threads_created": result.threads_created,
        "error_count": result.errors.len(),
        "warning_count": result.warnings.len(),
        "pruned": result.pruned,
    })
}

fn cycle_summary(report: &CycleReport, mail_kind: Option<&str>) -> Value {
    // Deliberately excludes `MailIngestResult.path` and other absolute source
    // locations so the portable sidecar never stores them.
    json!({
        "status": report.status,
        "fetched": report.fetched,
        "deferred": report.deferred,
        "excel": report.excel,
        "agenda": report.agenda,
        "excel_ingest": report.excel_ingest.as_ref().map(|result| ingest_summary(None, result)),
        "agenda_ingest": report.agenda_ingest.as_ref().map(|result| ingest_summary(None, result)),
        "drafts": report.drafts.as_ref().map(drafts_summary),
        "mail": report.mail.as_ref().map(mail_summary),
        "mail_source_kind": mail_kind,
        "errors": report.errors,
        "health": report.health,
        "last_error": report.last_error,
        "attempted_at": report.attempted_at,
        "next_due_at": report.next_due_at,
        "sync_observed_at": report.sync.as_ref().map(|sync| sync.observed_at.as_str()),
        "sync_health": report.sync.as_ref().map(|sync| sync.health.as_str()),
        "failed_count": report.sync.as_ref().map(|sync| sync.failed).unwrap_or(0),
    })
}

fn collect_status(
    folder: &MeetingFolder,
    paths: &MeetingRuntimePaths,
    now: DateTime<Utc>,
) -> MeetingStatus {
    let mut reasons: Vec<String> = Vec::new();
    let mut counts = MeetingCounts::default();
    let config = folder.config();
    let mut sync_state = MeetingSyncState {
        source_kind: Some(config.source.kind.clone()),
        endpoint_id: config.source.endpoint_id(),
        health: "unknown".to_owned(),
        last_attempt_at: None,
        last_success_at: None,
        next_due_at: None,
        last_error: None,
    };
    let mut finalized = false;
    let mut finalized_at = None;
    let mut export_path = None;

    if let Err(error) = folder.load_config() {
        reasons.push(format!("meeting configuration unreadable: {error}"));
    }

    let database = MirkoDb::new(&paths.database_path);
    match database.connect_read_only() {
        Ok(connection) => {
            match load_sync_state_summary(&connection, &config.source.kind, &sync_state.endpoint_id)
            {
                Ok(Some(state)) => {
                    sync_state = state;
                    if sync_state.health == "degraded" {
                        match sync_state.last_error.as_deref() {
                            Some(error) => {
                                reasons.push(format!("sync health degraded: {error}"));
                            }
                            None => reasons.push("sync health degraded".to_owned()),
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => reasons.push(format!("sync state unreadable: {error}")),
            }
            match load_finalize_meta(&connection) {
                Ok((flag, at, path)) => {
                    finalized = flag;
                    finalized_at = at;
                    export_path = path;
                }
                Err(error) => reasons.push(format!("meeting metadata unreadable: {error}")),
            }
            match load_meeting_counts(&connection) {
                Ok(values) => {
                    counts.tdocs = values[0];
                    counts.tracked = values[1];
                    counts.artifacts = values[2];
                    counts.emails = values[3];
                    counts.open_conflicts = values[4];
                    counts.notes = values[5];
                }
                Err(error) => reasons.push(format!("meeting counts unreadable: {error}")),
            }
        }
        Err(error) => reasons.push(format!("meeting database degraded: {error}")),
    }

    match core_db::open_read_only(&paths.control_db_path) {
        Ok(connection) => match (
            count_rows(&connection, "operations"),
            count_rows(&connection, "events"),
        ) {
            (Ok(operations), Ok(events)) => {
                counts.operations = operations;
                counts.events = events;
            }
            (Err(error), _) => reasons.push(format!(
                "control database degraded: operation counts unreadable: {error}"
            )),
            (_, Err(error)) => reasons.push(format!(
                "control database degraded: event counts unreadable: {error}"
            )),
        },
        Err(error) => reasons.push(format!("control database degraded: {error}")),
    }

    if let Ok(metadata) = fs::metadata(&paths.lock_dir) {
        if !metadata.is_dir() {
            reasons.push("lock directory is not a directory".to_owned());
        }
    } else {
        reasons.push("lock directory missing".to_owned());
    }

    let ok = reasons.is_empty();
    let detail = if ok {
        "Meeting state is healthy".to_owned()
    } else {
        reasons.join("; ")
    };
    MeetingStatus {
        name: SESSION_STATUS_NAME.to_owned(),
        role: SESSION_ROLE.to_owned(),
        version: SESSION_VERSION.to_owned(),
        meeting_id: config.meeting.id.clone(),
        status: if ok { "ok" } else { "degraded" }.to_owned(),
        health: MeetingHealth {
            ok,
            detail,
            degraded_reasons: reasons,
        },
        sync: sync_state,
        finalized,
        finalized_at,
        export_path,
        counts,
        capabilities: SESSION_CAPABILITIES
            .iter()
            .map(|capability| (*capability).to_owned())
            .collect(),
        server_time: format_utc_timestamp(now),
    }
}

type SyncStateColumns = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn load_sync_state_summary(
    connection: &Connection,
    source_kind: &str,
    endpoint_id: &str,
) -> Result<Option<MeetingSyncState>, rusqlite::Error> {
    let row: Option<SyncStateColumns> = connection
        .query_row(
            "SELECT health, last_attempt_at, last_success_at, last_error, next_due_at \
                 FROM sync_state WHERE source_kind = ?1 AND endpoint_id = ?2",
            params![source_kind, endpoint_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    Ok(row.map(
        |(health, last_attempt_at, last_success_at, last_error, next_due_at)| MeetingSyncState {
            source_kind: Some(source_kind.to_owned()),
            endpoint_id: endpoint_id.to_owned(),
            health,
            last_attempt_at,
            last_success_at,
            next_due_at,
            last_error,
        },
    ))
}

fn load_finalize_meta(
    connection: &Connection,
) -> Result<(bool, Option<String>, Option<String>), rusqlite::Error> {
    let flag = meta_value(connection, "finalized")?;
    let finalized_at = meta_value(connection, "finalized_at")?;
    let export_path = meta_value(connection, "export_path")?;
    let finalized = matches!(flag.as_deref(), Some("1") | Some("true") | Some("TRUE"));
    Ok((finalized, finalized_at, export_path))
}

fn meta_value(connection: &Connection, key: &str) -> Result<Option<String>, rusqlite::Error> {
    connection
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
}

fn count_rows(connection: &Connection, table: &str) -> Result<u64, rusqlite::Error> {
    let value: i64 = connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })?;
    Ok(u64::try_from(value).unwrap_or(0))
}

fn count_rows_where(
    connection: &Connection,
    table: &str,
    predicate: &str,
) -> Result<u64, rusqlite::Error> {
    let value: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE {predicate}"),
        [],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(value).unwrap_or(0))
}

fn load_meeting_counts(connection: &Connection) -> Result<[u64; 6], rusqlite::Error> {
    Ok([
        count_rows(connection, "tdoc")?,
        count_rows_where(connection, "tdoc", "is_tracked = 1")?,
        count_rows(connection, "artifact")?,
        count_rows(connection, "email")?,
        count_rows_where(connection, "conflict", "status = 'open'")?,
        count_rows(connection, "note")?,
    ])
}
