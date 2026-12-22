//! Offline tests for Mirko on-demand/lineage fetch, precise mtime refresh and
//! bounded retry (S6-09).
//!
//! Every test uses a temporary meeting folder and an in-memory fake
//! [`MeetingTransport`]; no network, real archive or external process is used.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::ingest::filename_ingest::FilenameIngestor;
use glue_meetings::manifest::normalize_remote_path;
use glue_meetings::sync::{
    fetch_artifact, fetch_missing_for_tdocs, refresh_precise_mtimes_for_paths,
    retry_failed_fetches_for_paths, retry_failed_fetches_for_tdocs, ArtifactFetchResult,
    FetchCounts, FetchOptions, FetchResult, FetchStatus, PreciseMtimeOptions, PreciseMtimeReport,
    PreciseMtimeStatus, RetryOptions, SyncError, Syncer,
};
use glue_meetings::transport::{
    DownloadOptions, DownloadOutcome, DownloadStatus, MeetingListingEntry, MeetingTransport,
    MeetingTransportError, RemoteMetadata, TransportError,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::tempdir;

fn utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn config(lazy_drafts: bool) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#130",
            "title": "SA3#130 Prague",
            "timezone": "Europe/Prague",
            "days": ["2026-10-12", "2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "10.10.10.10",
            "port": 21,
            "base_path": "/fake/source",
            "username": "anonymous"
        },
        "sync": {"lazy_drafts": lazy_drafts}
    })
}

fn make_folder(dir: &Path, lazy_drafts: bool) -> MeetingFolder {
    MeetingFolder::create(dir.join("SA3-130"), config(lazy_drafts)).expect("create folder")
}

fn setup(dir: &Path, lazy_drafts: bool) -> (MeetingFolder, FakeTransport) {
    let folder = make_folder(dir, lazy_drafts);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    (folder, transport)
}

fn connection(folder: &MeetingFolder) -> Connection {
    folder
        .open_db()
        .expect("open mirko db")
        .connect()
        .expect("connect db")
}

fn count(folder: &MeetingFolder, sql: &str) -> i64 {
    connection(folder)
        .query_row(sql, [], |row| row.get(0))
        .expect("count rows")
}

fn blob_count(folder: &MeetingFolder) -> i64 {
    count(folder, "SELECT COUNT(*) FROM blob")
}

fn blob_files(folder: &MeetingFolder) -> usize {
    fs::read_dir(folder.blobs_dir())
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0)
}

fn observation_kinds(folder: &MeetingFolder) -> Vec<String> {
    let connection = connection(folder);
    let mut statement = connection
        .prepare("SELECT change_kind FROM artifact_observation ORDER BY id")
        .expect("prepare observations");
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query observations")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect observations")
}

fn artifact_row(
    folder: &MeetingFolder,
    logical_path: &str,
) -> (String, Option<String>, Option<String>, Option<i64>) {
    connection(folder)
        .query_row(
            "SELECT status, blob_hash, remote_mtime, remote_size \
             FROM artifact WHERE logical_path = ?1 ORDER BY id LIMIT 1",
            [logical_path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("artifact row")
}

fn artifact_id(folder: &MeetingFolder, logical_path: &str) -> i64 {
    connection(folder)
        .query_row(
            "SELECT id FROM artifact WHERE logical_path = ?1 ORDER BY id LIMIT 1",
            [logical_path],
            |row| row.get(0),
        )
        .expect("artifact id")
}

fn manifest_row(
    folder: &MeetingFolder,
    path: &str,
    name: &str,
) -> (String, Option<String>, Option<String>, Option<String>) {
    connection(folder)
        .query_row(
            "SELECT fetch_state, last_blob_hash, mtime, missing_since \
             FROM remote_entry WHERE path = ?1 AND name = ?2",
            [path, name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("manifest row")
}

fn set_tracked(folder: &MeetingFolder, tdoc_number: &str) {
    let connection = connection(folder);
    let updated = connection
        .execute(
            "UPDATE tdoc SET is_tracked = 1 WHERE tdoc_number = ?1",
            [tdoc_number],
        )
        .expect("track tdoc");
    assert_eq!(updated, 1, "expected tdoc {tdoc_number} to exist");
}

fn set_missing_since(folder: &MeetingFolder, path: &str, name: &str, value: Option<&str>) {
    connection(folder)
        .execute(
            "UPDATE remote_entry SET missing_since = ?1 WHERE path = ?2 AND name = ?3",
            rusqlite::params![value, path, name],
        )
        .expect("set missing_since");
}

fn insert_lineage_edge(folder: &MeetingFolder, source: &str, target: &str) {
    connection(folder)
        .execute(
            "INSERT INTO assertion(subject_kind, subject_ref, predicate, \
             object_kind, object_ref, source, confidence, verified, active, \
             muted, observed_at) VALUES ('tdoc', ?1, 'revision_of', 'tdoc', \
             ?2, 'manual', 1.0, 1, 1, 0, '2026-10-16T15:00:00.000Z')",
            [source, target],
        )
        .expect("insert lineage assertion");
}

fn sync_lazy_and_ingest(folder: &MeetingFolder, transport: &FakeTransport, now: DateTime<Utc>) {
    Syncer::new(folder, transport)
        .with_now(now)
        .sync()
        .expect("initial lazy sync");
    FilenameIngestor::from_folder(folder)
        .expect("filename ingestor")
        .with_clock(move || now)
        .ingest()
        .expect("filename ingest");
}

// ---------------------------------------------------------------------------
// In-memory fake transport with failure injection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct FakeFile {
    content: Vec<u8>,
    mtime: String,
    list_mtime: Option<String>,
}

#[derive(Debug, Clone)]
enum FakeFetchError {
    Retryable(String),
    Permanent(String),
}

impl FakeFetchError {
    fn into_transport_error(self) -> MeetingTransportError {
        match self {
            Self::Retryable(message) => {
                MeetingTransportError::Transport(TransportError::TransientStatus {
                    protocol: "ftp",
                    status: Some(421),
                    message,
                })
            }
            Self::Permanent(message) => {
                MeetingTransportError::Transport(TransportError::PermanentStatus {
                    protocol: "ftp",
                    status: Some(550),
                    message,
                })
            }
        }
    }
}

#[derive(Default)]
struct FakeState {
    files: BTreeMap<String, FakeFile>,
    fail_list: BTreeSet<String>,
    fail_metadata: BTreeSet<String>,
    fetch_queues: BTreeMap<String, VecDeque<FakeFetchError>>,
    persistent_fetch_failures: BTreeMap<String, FakeFetchError>,
    list_calls: Vec<String>,
    metadata_calls: Vec<String>,
    download_calls: Vec<String>,
}

struct FakeTransport {
    endpoint_id: String,
    source_kind: String,
    state: Mutex<FakeState>,
}

impl FakeTransport {
    fn new(endpoint_id: &str) -> Self {
        Self {
            endpoint_id: endpoint_id.to_owned(),
            source_kind: "local".to_owned(),
            state: Mutex::new(FakeState::default()),
        }
    }

    fn normalize(&self, path: &str) -> String {
        normalize_remote_path(path).expect("normalize fake path")
    }

    fn add_file(&self, logical_path: &str, content: &[u8], mtime: &str) {
        self.add_file_with_mtimes(logical_path, content, mtime, None);
    }

    fn add_file_with_mtimes(
        &self,
        logical_path: &str,
        content: &[u8],
        mtime: &str,
        list_mtime: Option<&str>,
    ) {
        let normalized = self.normalize(logical_path);
        self.state.lock().expect("lock state").files.insert(
            normalized,
            FakeFile {
                content: content.to_vec(),
                mtime: mtime.to_owned(),
                list_mtime: list_mtime.map(str::to_owned),
            },
        );
    }

    fn fail_list(&self, directory: &str) {
        let normalized = self.normalize(directory);
        self.state
            .lock()
            .expect("lock state")
            .fail_list
            .insert(normalized);
    }

    fn fail_metadata(&self, logical_path: &str) {
        let normalized = self.normalize(logical_path);
        self.state
            .lock()
            .expect("lock state")
            .fail_metadata
            .insert(normalized);
    }

    fn fail_fetch_persistent(&self, logical_path: &str, error: FakeFetchError) {
        let normalized = self.normalize(logical_path);
        self.state
            .lock()
            .expect("lock state")
            .persistent_fetch_failures
            .insert(normalized, error);
    }

    fn clear_fetch_failure(&self, logical_path: &str) {
        let normalized = self.normalize(logical_path);
        let mut state = self.state.lock().expect("lock state");
        state.persistent_fetch_failures.remove(&normalized);
        state.fetch_queues.remove(&normalized);
    }

    fn queue_fetch_failure(&self, logical_path: &str, error: FakeFetchError) {
        let normalized = self.normalize(logical_path);
        self.state
            .lock()
            .expect("lock state")
            .fetch_queues
            .entry(normalized)
            .or_default()
            .push_back(error);
    }

    fn clear_metadata_calls(&self) {
        self.state
            .lock()
            .expect("lock state")
            .metadata_calls
            .clear();
    }

    fn clear_download_calls(&self) {
        self.state
            .lock()
            .expect("lock state")
            .download_calls
            .clear();
    }

    fn metadata_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("lock state")
            .metadata_calls
            .clone()
    }

    fn download_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("lock state")
            .download_calls
            .clone()
    }

    fn list_calls(&self) -> Vec<String> {
        self.state.lock().expect("lock state").list_calls.clone()
    }
}

impl MeetingTransport for FakeTransport {
    fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    fn source_kind(&self) -> &str {
        &self.source_kind
    }

    fn list_dir(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError> {
        let normalized = normalize_remote_path(remote_path).map_err(|_| {
            MeetingTransportError::InvalidRemotePath {
                path: remote_path.to_owned(),
            }
        })?;
        let mut state = self.state.lock().expect("lock state");
        state.list_calls.push(normalized.clone());
        if state.fail_list.contains(&normalized) {
            return Err(MeetingTransportError::Transport(
                TransportError::PermanentStatus {
                    protocol: "ftp",
                    status: Some(550),
                    message: format!("fake listing failure: {normalized}"),
                },
            ));
        }
        let mut entries = Vec::new();
        for (full_path, file) in &state.files {
            let (parent, name) = full_path.rsplit_once('/').unwrap_or(("", full_path));
            if parent != normalized {
                continue;
            }
            entries.push(MeetingListingEntry {
                endpoint_id: self.endpoint_id.clone(),
                path: normalized.clone(),
                name: name.to_owned(),
                size: Some(i64::try_from(file.content.len()).unwrap_or(i64::MAX)),
                mtime: Some(
                    file.list_mtime
                        .clone()
                        .unwrap_or_else(|| file.mtime.clone()),
                ),
                is_dir: false,
                is_symlink: false,
                raw: String::new(),
            });
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(entries)
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError> {
        let normalized = normalize_remote_path(remote_path).map_err(|_| {
            MeetingTransportError::InvalidRemotePath {
                path: remote_path.to_owned(),
            }
        })?;
        let mut state = self.state.lock().expect("lock state");
        state.metadata_calls.push(normalized.clone());
        if state.fail_metadata.contains(&normalized) {
            return Err(MeetingTransportError::Transport(
                TransportError::PermanentStatus {
                    protocol: "ftp",
                    status: Some(550),
                    message: format!("fake metadata failure: {normalized}"),
                },
            ));
        }
        let file = state
            .files
            .get(&normalized)
            .ok_or_else(|| MeetingTransportError::NotFound {
                path: normalized.clone(),
            })?;
        let modified = DateTime::parse_from_rfc3339(&format!("{}Z", file.mtime))
            .ok()
            .map(|value| value.with_timezone(&Utc));
        Ok(RemoteMetadata {
            size: Some(u64::try_from(file.content.len()).unwrap_or(u64::MAX)),
            modified,
        })
    }

    fn download(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError> {
        let _ = options;
        let normalized = normalize_remote_path(remote_path).map_err(|_| {
            MeetingTransportError::InvalidRemotePath {
                path: remote_path.to_owned(),
            }
        })?;
        let file = {
            let mut state = self.state.lock().expect("lock state");
            state.download_calls.push(normalized.clone());
            if let Some(queue) = state.fetch_queues.get_mut(&normalized) {
                if let Some(error) = queue.pop_front() {
                    return Err(error.into_transport_error());
                }
            }
            if let Some(error) = state.persistent_fetch_failures.get(&normalized).cloned() {
                return Err(error.into_transport_error());
            }
            state.files.get(&normalized).cloned().ok_or_else(|| {
                MeetingTransportError::NotFound {
                    path: normalized.clone(),
                }
            })?
        };
        fs::write(destination, &file.content).map_err(|source| MeetingTransportError::LocalIo {
            context: format!("writing fake download {normalized}"),
            source,
        })?;
        Ok(DownloadOutcome {
            path: destination.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: u64::try_from(file.content.len()).unwrap_or(u64::MAX),
            sha256: glue_3gpp::sha256_hex_bytes(&file.content),
        })
    }
}

fn captured_sleeper() -> (
    Arc<Mutex<Vec<Duration>>>,
    impl Fn(Duration) + Send + Sync + 'static,
) {
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&sleeps);
    (sleeps, move |delay: Duration| {
        captured.lock().expect("lock sleeps").push(delay);
    })
}

// ---------------------------------------------------------------------------
// On-demand and lineage fetch
// ---------------------------------------------------------------------------

#[test]
fn lazy_draft_fetch_downloads_once_and_updates_artifact_and_manifest() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let path = "Inbox/Drafts/draft S3-264314-r1.docx";
    transport.add_file(path, b"draft", "2026-10-16T14:37:00");
    let now = utc("2026-10-16T15:00:00Z");
    sync_lazy_and_ingest(&folder, &transport, now);

    let draft = artifact_row(&folder, path);
    assert_eq!(draft.0, "remote");
    assert_eq!(draft.1, None);
    let (state, hash, mtime, missing) =
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx");
    assert_eq!(state, "pending");
    assert_eq!(hash, None);
    assert_eq!(mtime.as_deref(), Some("2026-10-16T14:37:00"));
    assert_eq!(missing, None);
    assert!(transport.download_calls().is_empty());
    assert_eq!(observation_kinds(&folder), vec!["deferred"]);

    // Mark the pending manifest row missing briefly; a successful fetch clears it.
    set_missing_since(
        &folder,
        "Inbox/Drafts",
        "draft S3-264314-r1.docx",
        Some("2026-10-16T14:50:00.000Z"),
    );
    let syncer = Syncer::new(&folder, &transport).with_now(utc("2026-10-16T16:00:00Z"));
    let result = syncer
        .fetch_for_tdoc(
            "S3-264314",
            &FetchOptions::default().with_include_lineage(false),
        )
        .expect("fetch for tdoc");

    assert!(result.is_ok());
    assert_eq!(result.fetched, vec![path.to_owned()]);
    assert!(result.skipped.is_empty());
    assert!(result.failures.is_empty());
    assert_eq!(
        result.counts,
        FetchCounts {
            fetched: 1,
            skipped: 0,
            failed: 0,
            attempts: 1,
        }
    );
    assert_eq!(result.results.len(), 1);
    let fetched = &result.results[0];
    assert_eq!(fetched.status, FetchStatus::Fetched);
    assert_eq!(fetched.attempts, 1);
    assert!(fetched.attempt_errors.is_empty());
    assert_eq!(fetched.error, None);
    assert!(fetched.ok());
    assert_eq!(fetched.logical_path, path);
    let blob_hash = fetched.blob_hash.clone().expect("blob hash");
    assert_eq!(transport.download_calls(), vec![path.to_owned()]);
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(blob_files(&folder), 1);

    let draft = artifact_row(&folder, path);
    assert_eq!(draft.0, "present");
    assert_eq!(draft.1.as_deref(), Some(blob_hash.as_str()));
    assert_eq!(draft.2.as_deref(), Some("2026-10-16T14:37:00"));
    assert_eq!(draft.3, Some(5));

    let (state, hash, mtime, missing) =
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx");
    assert_eq!(state, "cached");
    assert_eq!(hash.as_deref(), Some(blob_hash.as_str()));
    assert_eq!(mtime.as_deref(), Some("2026-10-16T14:37:00"));
    assert_eq!(missing, None);
    assert_eq!(observation_kinds(&folder), vec!["deferred", "created"]);

    // A second TDoc fetch selects nothing and makes no download.
    transport.clear_download_calls();
    let second = syncer
        .fetch_for_tdoc(
            "S3-264314",
            &FetchOptions::default().with_include_lineage(false),
        )
        .expect("second fetch");
    assert!(second.is_empty());
    assert_eq!(second, FetchResult::default());
    assert!(transport.download_calls().is_empty());

    // Fetching the already-cached artifact directly is skipped without network.
    let id = artifact_id(&folder, path);
    let cached =
        fetch_artifact(&folder, &transport, id, &FetchOptions::default()).expect("cached fetch");
    assert_eq!(cached.status, FetchStatus::Skipped);
    assert_eq!(cached.blob_hash.as_deref(), Some(blob_hash.as_str()));
    assert_eq!(cached.attempts, 0);
    assert!(cached.is_skipped());
    assert!(cached.ok());
    assert!(transport.download_calls().is_empty());
    assert_eq!(observation_kinds(&folder), vec!["deferred", "created"]);

    // A later lazy sync keeps the cached row consistent and does not defer it again.
    let follow_up = Syncer::new(&folder, &transport)
        .with_now(utc("2026-10-16T17:00:00Z"))
        .sync()
        .expect("follow-up sync");
    assert_eq!(follow_up.fetched, 0);
    assert_eq!(follow_up.deferred, 0);
    assert!(transport.download_calls().is_empty());
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx").0,
        "cached"
    );
    assert_eq!(artifact_row(&folder, path).0, "present");
    assert_eq!(observation_kinds(&folder), vec!["deferred", "created"]);
}

#[test]
fn fetch_for_tdoc_fetches_multiple_artifacts_in_deterministic_order() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let first = "Inbox/Drafts/draft S3-264314-r1.docx";
    let second = "Inbox/Drafts/draft S3-264314-r2.docx";
    transport.add_file(second, b"second", "2026-10-16T14:37:00");
    transport.add_file(first, b"first", "2026-10-16T14:37:00");
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));
    assert_eq!(observation_kinds(&folder), vec!["deferred", "deferred"]);

    let result = Syncer::new(&folder, &transport)
        .with_now(utc("2026-10-16T16:00:00Z"))
        .fetch_for_tdoc(
            "S3-264314",
            &FetchOptions::default().with_include_lineage(false),
        )
        .expect("fetch multiple");

    assert_eq!(result.fetched, vec![first.to_owned(), second.to_owned()]);
    assert!(result.failures.is_empty());
    assert_eq!(result.counts.fetched, 2);
    assert_eq!(result.counts.attempts, 2);
    assert_eq!(
        transport.download_calls(),
        vec![first.to_owned(), second.to_owned()]
    );
    assert_eq!(blob_count(&folder), 2);
    assert_eq!(
        observation_kinds(&folder),
        vec!["deferred", "deferred", "created", "created"]
    );
}

#[test]
fn blob_reuse_across_artifacts_and_tdoc_deduplication() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let first = "Inbox/Drafts/draft S3-264314-r1.docx";
    let second = "Inbox/Drafts/draft S3-264315-r1.docx";
    transport.add_file(first, b"same-content", "2026-10-16T14:37:00");
    transport.add_file(second, b"same-content", "2026-10-16T14:37:00");
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));

    let result = fetch_missing_for_tdocs(
        &folder,
        &transport,
        ["S3-264314", "S3-264315", "S3-264314", "S3-999999"],
        &FetchOptions::default(),
    )
    .expect("fetch missing for tdocs");

    assert_eq!(result.fetched, vec![first.to_owned(), second.to_owned()]);
    assert!(result.failures.is_empty());
    assert_eq!(result.results.len(), 2);
    assert_eq!(result.counts.fetched, 2);
    assert_eq!(result.counts.attempts, 2);
    assert_eq!(transport.download_calls().len(), 2);
    // Two paths were downloaded but identical bytes share one blob.
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(blob_files(&folder), 1);
    let first_hash = artifact_row(&folder, first).1.expect("first hash");
    let second_hash = artifact_row(&folder, second).1.expect("second hash");
    assert_eq!(first_hash, second_hash);
    assert_eq!(
        observation_kinds(&folder).last().map(String::as_str),
        Some("created")
    );
    assert_eq!(
        observation_kinds(&folder),
        vec!["deferred", "deferred", "created", "created"]
    );
}

#[test]
fn fetch_for_tdoc_follows_lineage_by_default_and_can_skip_lineage() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let path_a = "Inbox/Drafts/draft S3-264314-r1.docx";
    let path_b = "Inbox/Drafts/draft S3-264315-r1.docx";
    transport.add_file(path_a, b"a", "2026-10-16T14:37:00");
    transport.add_file(path_b, b"b", "2026-10-16T14:37:00");
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));
    insert_lineage_edge(&folder, "S3-264314", "S3-264315");

    let syncer = Syncer::new(&folder, &transport).with_now(utc("2026-10-16T16:00:00Z"));
    assert_eq!(
        syncer.lineage_component("S3-264314").expect("lineage"),
        vec!["S3-264314".to_owned(), "S3-264315".to_owned()]
    );

    // Without lineage only the requested TDoc's artifact is fetched.
    let only = syncer
        .fetch_for_tdoc(
            "S3-264314",
            &FetchOptions::default().with_include_lineage(false),
        )
        .expect("non-lineage fetch");
    assert_eq!(only.fetched, vec![path_a.to_owned()]);

    // With lineage the neighbour's pending artifact is fetched too.
    let lineage = syncer
        .fetch_for_tdoc("S3-264314", &FetchOptions::default())
        .expect("lineage fetch");
    assert_eq!(lineage.fetched, vec![path_b.to_owned()]);
    assert_eq!(artifact_row(&folder, path_a).0, "present");
    assert_eq!(artifact_row(&folder, path_b).0, "present");
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx").0,
        "cached"
    );
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264315-r1.docx").0,
        "cached"
    );
}

#[test]
fn unknown_tdoc_and_artifact_edges() {
    let dir = tempdir().expect("tempdir");
    let (_folder, transport) = setup(dir.path(), true);
    let syncer = Syncer::new(&_folder, &transport);

    let unknown = syncer
        .fetch_for_tdoc("S3-999999", &FetchOptions::default())
        .expect("unknown tdoc is empty success");
    assert!(unknown.is_empty());
    assert!(unknown.is_ok());
    assert_eq!(unknown, FetchResult::default());

    let empty = syncer
        .fetch_missing_for_tdocs(Vec::<String>::new(), &FetchOptions::default())
        .expect("empty tdocs");
    assert_eq!(empty, FetchResult::default());

    let error = syncer
        .fetch_artifact(12345, &FetchOptions::default())
        .expect_err("unknown artifact");
    assert!(matches!(
        error,
        SyncError::ArtifactNotFound { artifact_id: 12345 }
    ));
    assert!(transport.download_calls().is_empty());
    assert!(transport.metadata_calls().is_empty());
}

#[test]
fn fetch_failure_marks_failed_continues_and_can_be_retried() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let r1 = "Inbox/Drafts/draft S3-264314-r1.docx";
    let r2 = "Inbox/Drafts/draft S3-264314-r2.docx";
    transport.add_file(r1, b"first", "2026-10-16T14:37:00");
    transport.add_file(r2, b"second", "2026-10-16T14:37:00");
    transport.fail_fetch_persistent(r2, FakeFetchError::Permanent("gone".to_owned()));
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));

    let syncer = Syncer::new(&folder, &transport).with_now(utc("2026-10-16T16:00:00Z"));
    let result = syncer
        .fetch_for_tdoc(
            "S3-264314",
            &FetchOptions::default().with_include_lineage(false),
        )
        .expect("mixed fetch");

    assert_eq!(result.fetched, vec![r1.to_owned()]);
    assert_eq!(result.failures.len(), 1);
    assert_eq!(result.failures[0].path, r2);
    assert!(result.failures[0].error.contains("gone"));
    assert_eq!(result.counts.fetched, 1);
    assert_eq!(result.counts.failed, 1);
    assert_eq!(result.counts.attempts, 2);
    assert_eq!(result.results.len(), 2);
    assert_eq!(result.results[0].status, FetchStatus::Fetched);
    assert_eq!(result.results[1].status, FetchStatus::Failed);
    assert_eq!(result.results[1].attempts, 1);
    assert_eq!(result.results[1].attempt_errors.len(), 1);
    assert!(result.results[1].error.is_some());
    assert!(!result.results[1].ok());

    assert_eq!(artifact_row(&folder, r1).0, "present");
    assert_eq!(artifact_row(&folder, r2).0, "failed");
    assert_eq!(artifact_row(&folder, r2).1, None);
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx").0,
        "cached"
    );
    // The failed pending artifact stays pending in the manifest for retry.
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r2.docx").0,
        "pending"
    );
    assert_eq!(
        observation_kinds(&folder),
        vec!["deferred", "deferred", "created", "fetch_failed"]
    );

    transport.clear_fetch_failure(r2);
    let retried = retry_failed_fetches_for_paths(
        &folder,
        &transport,
        [r2],
        &FetchOptions::default().with_include_lineage(false),
    )
    .expect("retry by path");
    assert_eq!(retried.fetched, vec![r2.to_owned()]);
    assert!(retried.failures.is_empty());
    assert_eq!(artifact_row(&folder, r2).0, "present");
    let r2_hash = artifact_row(&folder, r2).1.expect("r2 hash");
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r2.docx").0,
        "cached"
    );
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r2.docx")
            .1
            .as_deref(),
        Some(r2_hash.as_str())
    );
    assert_eq!(
        observation_kinds(&folder),
        vec!["deferred", "deferred", "created", "fetch_failed", "created"]
    );
}

// ---------------------------------------------------------------------------
// Bounded retry
// ---------------------------------------------------------------------------

#[test]
fn bounded_retry_succeeds_after_transient_failures_with_backoff_sequence() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let path = "Inbox/Drafts/draft S3-264314-r1.docx";
    transport.add_file(path, b"draft", "2026-10-16T14:37:00");
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));
    transport.queue_fetch_failure(path, FakeFetchError::Retryable("transient-1".to_owned()));
    transport.queue_fetch_failure(path, FakeFetchError::Retryable("transient-2".to_owned()));

    let (sleeps, sleeper) = captured_sleeper();
    let options = FetchOptions::default()
        .with_include_lineage(false)
        .with_retry(
            RetryOptions::new(3)
                .with_delays_millis(100, 1_000)
                .with_multiplier(2.0),
        );
    let result = Syncer::new(&folder, &transport)
        .with_now(utc("2026-10-16T16:00:00Z"))
        .with_sleeper(sleeper)
        .fetch_for_tdoc("S3-264314", &options)
        .expect("retry fetch");

    assert_eq!(result.fetched, vec![path.to_owned()]);
    assert!(result.failures.is_empty());
    assert_eq!(result.counts.fetched, 1);
    assert_eq!(result.counts.failed, 0);
    assert_eq!(result.counts.attempts, 3);
    assert_eq!(result.results[0].attempts, 3);
    assert_eq!(
        result.results[0].attempt_errors,
        vec![
            "ftp transient error (status Some(421)): transient-1".to_owned(),
            "ftp transient error (status Some(421)): transient-2".to_owned()
        ]
    );
    assert_eq!(
        *sleeps.lock().expect("sleeps"),
        vec![Duration::from_millis(100), Duration::from_millis(200),]
    );
    assert_eq!(transport.download_calls().len(), 3);
    assert_eq!(observation_kinds(&folder), vec!["deferred", "created"]);
    assert_eq!(artifact_row(&folder, path).0, "present");
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx").0,
        "cached"
    );
}

#[test]
fn bounded_retry_stops_at_max_attempts_and_does_not_retry_permanent_errors() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let path = "Inbox/Drafts/draft S3-264314-r1.docx";
    transport.add_file(path, b"draft", "2026-10-16T14:37:00");
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));
    for index in 0..5 {
        transport.queue_fetch_failure(
            path,
            FakeFetchError::Retryable(format!("transient-{index}")),
        );
    }
    let (sleeps, sleeper) = captured_sleeper();
    let options = FetchOptions::default().with_retry(
        RetryOptions::new(3)
            .with_delays_millis(50, 80)
            .with_multiplier(2.0),
    );
    let failed = Syncer::new(&folder, &transport)
        .with_now(utc("2026-10-16T16:00:00Z"))
        .with_sleeper(sleeper)
        .fetch_for_tdoc("S3-264314", &options)
        .expect("exhausted retry");

    assert_eq!(failed.counts.failed, 1);
    assert_eq!(failed.counts.attempts, 3);
    assert_eq!(failed.failures.len(), 1);
    assert_eq!(failed.results[0].attempts, 3);
    assert_eq!(failed.results[0].status, FetchStatus::Failed);
    assert_eq!(failed.results[0].attempt_errors.len(), 3);
    // Delays are capped at max_delay_ms (50ms, then 80ms cap).
    assert_eq!(
        *sleeps.lock().expect("sleeps"),
        vec![Duration::from_millis(50), Duration::from_millis(80)]
    );
    assert_eq!(transport.download_calls().len(), 3);
    assert_eq!(observation_kinds(&folder), vec!["deferred", "fetch_failed"]);
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx").0,
        "pending"
    );

    // Clear the failures and retry the failed artifact by TDoc.
    transport.clear_fetch_failure(path);
    let retried = retry_failed_fetches_for_tdocs(
        &folder,
        &transport,
        ["S3-264314"],
        &FetchOptions::default().with_include_lineage(false),
    )
    .expect("retry failed tdoc");
    assert_eq!(retried.fetched, vec![path.to_owned()]);
    assert!(retried.failures.is_empty());
    assert_eq!(artifact_row(&folder, path).0, "present");
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx").0,
        "cached"
    );

    // Non-retryable permanent errors stop after one attempt and never sleep.
    let dir2 = tempdir().expect("tempdir");
    let (folder2, transport2) = setup(dir2.path(), true);
    let path2 = "Inbox/Drafts/draft S3-264315-r1.docx";
    transport2.add_file(path2, b"draft", "2026-10-16T14:37:00");
    sync_lazy_and_ingest(&folder2, &transport2, utc("2026-10-16T15:00:00Z"));
    transport2.fail_fetch_persistent(path2, FakeFetchError::Permanent("not found".to_owned()));
    let (sleeps2, sleeper2) = captured_sleeper();
    let permanent = Syncer::new(&folder2, &transport2)
        .with_now(utc("2026-10-16T16:00:00Z"))
        .with_sleeper(sleeper2)
        .fetch_for_tdoc(
            "S3-264315",
            &FetchOptions::default()
                .with_include_lineage(false)
                .with_max_attempts(5),
        )
        .expect("permanent failure result");
    assert_eq!(permanent.results[0].attempts, 1);
    assert_eq!(permanent.results[0].status, FetchStatus::Failed);
    assert_eq!(permanent.results[0].attempt_errors.len(), 1);
    assert!(sleeps2.lock().expect("sleeps").is_empty());
    assert_eq!(transport2.download_calls().len(), 1);
    assert_eq!(artifact_row(&folder2, path2).0, "failed");
}

// ---------------------------------------------------------------------------
// Precise mtime refresh
// ---------------------------------------------------------------------------

#[test]
fn precise_mtime_refresh_updates_coarse_entries_only_and_tolerates_errors() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let coarse_tracked = "Inbox/Drafts/draft S3-264314-r1.docx";
    let precise_tracked = "Inbox/Drafts/draft S3-264315-r1.docx";
    let coarse_untracked = "Inbox/Drafts/draft S3-264316-r1.docx";
    let failing_tracked = "Inbox/Drafts/draft S3-264317-r1.docx";
    transport.add_file_with_mtimes(
        coarse_tracked,
        b"a",
        "2026-10-16T14:37:42",
        Some("2026-10-16T14:37:00"),
    );
    transport.add_file(precise_tracked, b"b", "2026-10-16T14:38:11");
    transport.add_file_with_mtimes(
        coarse_untracked,
        b"c",
        "2026-10-16T14:39:20",
        Some("2026-10-16T14:39:00"),
    );
    transport.add_file_with_mtimes(
        failing_tracked,
        b"d",
        "2026-10-16T14:40:33",
        Some("2026-10-16T14:40:00"),
    );
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));
    for tdoc in ["S3-264314", "S3-264315", "S3-264317"] {
        set_tracked(&folder, tdoc);
    }
    transport.fail_metadata(failing_tracked);
    assert!(transport.metadata_calls().is_empty());

    let syncer = Syncer::new(&folder, &transport);
    // Public in-memory apply helper mutates only the coarse tracked listing rows.
    let mut listing = transport
        .list_dir("Inbox/Drafts")
        .expect("list drafts")
        .into_iter()
        .map(MeetingListingEntry::into_manifest_entry)
        .collect::<Vec<_>>();
    let applied = syncer
        .apply_precise_mtimes("Inbox/Drafts", &mut listing)
        .expect("apply precise");
    assert_eq!(
        transport.metadata_calls(),
        vec![coarse_tracked.to_owned(), failing_tracked.to_owned()]
    );
    let by_name = applied
        .iter()
        .map(|result| (result.name.as_str(), result))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        by_name["draft S3-264314-r1.docx"].status,
        PreciseMtimeStatus::Updated
    );
    assert_eq!(
        by_name["draft S3-264315-r1.docx"].status,
        PreciseMtimeStatus::Skipped
    );
    assert_eq!(
        by_name["draft S3-264316-r1.docx"].status,
        PreciseMtimeStatus::Skipped
    );
    assert_eq!(
        by_name["draft S3-264317-r1.docx"].status,
        PreciseMtimeStatus::Failed
    );
    assert!(by_name["draft S3-264314-r1.docx"].metadata_called);
    assert!(!by_name["draft S3-264315-r1.docx"].metadata_called);
    let mutated = listing
        .iter()
        .find(|entry| entry.name == "draft S3-264314-r1.docx")
        .expect("coarse entry");
    assert_eq!(mutated.mtime.as_deref(), Some("2026-10-16T14:37:42"));
    // In-memory apply does not touch the database.
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx")
            .2
            .as_deref(),
        Some("2026-10-16T14:37:00")
    );

    transport.clear_metadata_calls();
    let report: PreciseMtimeReport = refresh_precise_mtimes_for_paths(
        &folder,
        &transport,
        ["Inbox/Drafts"],
        &PreciseMtimeOptions::default(),
    )
    .expect("refresh precise");
    assert_eq!(
        transport.metadata_calls(),
        vec![coarse_tracked.to_owned(), failing_tracked.to_owned()]
    );
    assert_eq!(report.endpoint_id, folder.config().source.endpoint_id());
    assert_eq!(report.paths.len(), 1);
    assert_eq!(report.examined, 4);
    assert_eq!(report.updated, 1);
    assert_eq!(report.unchanged, 0);
    assert_eq!(report.skipped, 2);
    assert_eq!(report.failed, 1);
    assert_eq!(report.metadata_calls, 2);
    assert!(report.is_degraded());
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].path, failing_tracked);
    assert!(report.failures[0].error.contains("fake metadata failure"));
    let path_report = &report.paths[0];
    assert_eq!(path_report.path, "Inbox/Drafts");
    assert_eq!(path_report.error, None);
    assert_eq!(path_report.results.len(), 4);
    assert_eq!(path_report.metadata_calls, 2);
    let result_by_name = path_report
        .results
        .iter()
        .map(|result| (result.name.as_str(), result))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        result_by_name["draft S3-264314-r1.docx"]
            .resolved_mtime
            .as_deref(),
        Some("2026-10-16T14:37:42")
    );
    assert_eq!(
        result_by_name["draft S3-264317-r1.docx"].status,
        PreciseMtimeStatus::Failed
    );

    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx")
            .2
            .as_deref(),
        Some("2026-10-16T14:37:42")
    );
    assert_eq!(
        artifact_row(&folder, coarse_tracked).2.as_deref(),
        Some("2026-10-16T14:37:42")
    );
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264315-r1.docx")
            .2
            .as_deref(),
        Some("2026-10-16T14:38:11")
    );
    assert_eq!(
        artifact_row(&folder, precise_tracked).2.as_deref(),
        Some("2026-10-16T14:38:11")
    );
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264316-r1.docx")
            .2
            .as_deref(),
        Some("2026-10-16T14:39:00")
    );
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264317-r1.docx")
            .2
            .as_deref(),
        Some("2026-10-16T14:40:00")
    );
    assert_eq!(
        artifact_row(&folder, failing_tracked).2.as_deref(),
        Some("2026-10-16T14:40:00")
    );
    // Refining mtimes does not append observations or download content.
    assert_eq!(
        observation_kinds(&folder),
        vec!["deferred", "deferred", "deferred", "deferred"]
    );
    assert!(transport.download_calls().is_empty());

    let json = serde_json::to_value(&report).expect("serialize report");
    assert_eq!(json["updated"], 1);
    assert_eq!(json["skipped"], 2);
    assert_eq!(json["failed"], 1);
    assert_eq!(json["metadata_calls"], 2);
    assert_eq!(json["paths"][0]["results"][0]["status"], "updated");
    let round_trip: PreciseMtimeReport = serde_json::from_value(json).expect("deserialize report");
    assert_eq!(round_trip, report);
}

#[test]
fn sync_refreshes_tracked_coarse_mtime_without_refetch_and_tolerates_errors() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let path = "Inbox/Drafts/draft S3-264314-r1.docx";
    transport.add_file_with_mtimes(
        path,
        b"draft",
        "2026-10-16T14:37:42",
        Some("2026-10-16T14:37:00"),
    );
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));
    set_tracked(&folder, "S3-264314");
    transport.clear_metadata_calls();
    transport.clear_download_calls();

    let syncer = Syncer::new(&folder, &transport).with_now(utc("2026-10-16T16:00:00Z"));
    let report = syncer.sync().expect("sync with precise mtime");
    assert_eq!(report.failures, Vec::new());
    assert_eq!(report.fetched, 0);
    assert_eq!(report.deferred, 0);
    assert_eq!(transport.metadata_calls(), vec![path.to_owned()]);
    assert!(transport.download_calls().is_empty());
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx")
            .2
            .as_deref(),
        Some("2026-10-16T14:37:42")
    );
    assert_eq!(
        artifact_row(&folder, path).2.as_deref(),
        Some("2026-10-16T14:37:42")
    );
    // Still pending: refining mtime neither downloads nor observes.
    assert_eq!(artifact_row(&folder, path).0, "remote");
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx").0,
        "pending"
    );
    assert_eq!(observation_kinds(&folder), vec!["deferred"]);

    // A metadata failure falls back to the listing timestamp without failing sync.
    transport.fail_metadata(path);
    let degraded_fallback = syncer.sync().expect("sync with metadata failure");
    assert_eq!(degraded_fallback.failures, Vec::new());
    assert_eq!(
        degraded_fallback.health,
        glue_meetings::manifest::SyncHealth::Ok
    );
    assert_eq!(transport.metadata_calls().len(), 2);
    assert!(transport.download_calls().is_empty());
    assert_eq!(
        manifest_row(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx")
            .2
            .as_deref(),
        Some("2026-10-16T14:37:00")
    );
    assert_eq!(observation_kinds(&folder), vec!["deferred"]);
}

#[test]
fn precise_refresh_reports_listing_failure_without_aborting_other_paths() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    transport.add_file("Inbox/a.zip", b"zip", "2026-10-16T14:37:00");
    transport.fail_list("Inbox/Drafts");
    let report = refresh_precise_mtimes_for_paths(
        &folder,
        &transport,
        ["Inbox/Drafts", "Inbox"],
        &PreciseMtimeOptions::default(),
    )
    .expect("refresh with listing failure");
    assert_eq!(report.paths.len(), 2);
    assert_eq!(report.paths[0].path, "Inbox/Drafts");
    assert!(report.paths[0]
        .error
        .as_deref()
        .unwrap()
        .contains("fake listing failure"));
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].path, "Inbox/Drafts");
    assert_eq!(report.paths[1].path, "Inbox");
    assert_eq!(report.paths[1].error, None);
    assert!(report.is_degraded());
}

// ---------------------------------------------------------------------------
// Reports / options serde
// ---------------------------------------------------------------------------

#[test]
fn fetch_reports_and_options_round_trip_through_json() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let path = "Inbox/Drafts/draft S3-264314-r1.docx";
    transport.add_file(path, b"draft", "2026-10-16T14:37:00");
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));

    let options = FetchOptions::default()
        .with_include_lineage(false)
        .with_retry(
            RetryOptions::new(2)
                .with_delays_millis(25, 100)
                .with_multiplier(1.5),
        )
        .with_max_bytes(4096);
    let options_json = serde_json::to_value(&options).expect("serialize options");
    assert_eq!(options_json["include_lineage"], false);
    assert_eq!(options_json["retry"]["max_attempts"], 2);
    assert_eq!(options_json["max_bytes"], 4096);
    let parsed_options: FetchOptions =
        serde_json::from_value(options_json).expect("deserialize options");
    assert_eq!(parsed_options, options);

    let result = Syncer::new(&folder, &transport)
        .with_now(utc("2026-10-16T16:00:00Z"))
        .fetch_for_tdoc("S3-264314", &options)
        .expect("fetch for serde");
    let value = serde_json::to_value(&result).expect("serialize fetch result");
    assert_eq!(value["fetched"][0], path);
    assert_eq!(value["counts"]["fetched"], 1);
    assert_eq!(value["counts"]["skipped"], 0);
    assert_eq!(value["counts"]["failed"], 0);
    assert_eq!(value["counts"]["attempts"], 1);
    assert_eq!(value["results"][0]["status"], "fetched");
    assert_eq!(value["results"][0]["attempts"], 1);
    assert_eq!(value["results"][0]["logical_path"], path);
    let round_trip: FetchResult = serde_json::from_value(value).expect("deserialize fetch result");
    assert_eq!(round_trip, result);
    assert_eq!(round_trip.fetched_count(), 1);

    let id = artifact_id(&folder, path);
    let skipped: ArtifactFetchResult =
        fetch_artifact(&folder, &transport, id, &FetchOptions::default())
            .expect("skipped artifact");
    let skipped_value = serde_json::to_value(&skipped).expect("serialize skipped");
    assert_eq!(skipped_value["status"], "skipped");
    assert_eq!(skipped_value["attempts"], 0);
    let parsed_skipped: ArtifactFetchResult =
        serde_json::from_value(skipped_value).expect("deserialize skipped");
    assert_eq!(parsed_skipped, skipped);

    let report = Syncer::new(&folder, &transport)
        .refresh_precise_mtimes(&PreciseMtimeOptions::default())
        .expect("empty precise refresh");
    assert_eq!(report.endpoint_id, folder.config().source.endpoint_id());
    assert!(!report.is_degraded());
    assert_eq!(transport.list_calls().last().map(String::as_str), Some(""));
}

#[test]
fn retry_failed_fetches_selects_all_failed_artifacts() {
    let dir = tempdir().expect("tempdir");
    let (folder, transport) = setup(dir.path(), true);
    let path = "Inbox/Drafts/draft S3-264314-r1.docx";
    transport.add_file(path, b"draft", "2026-10-16T14:37:00");
    transport.fail_fetch_persistent(path, FakeFetchError::Permanent("offline".to_owned()));
    sync_lazy_and_ingest(&folder, &transport, utc("2026-10-16T15:00:00Z"));
    let failed = Syncer::new(&folder, &transport)
        .fetch_for_tdoc(
            "S3-264314",
            &FetchOptions::default().with_include_lineage(false),
        )
        .expect("initial failure");
    assert_eq!(failed.counts.failed, 1);
    assert_eq!(artifact_row(&folder, path).0, "failed");

    transport.clear_fetch_failure(path);
    let retried =
        glue_meetings::sync::retry_failed_fetches(&folder, &transport, &FetchOptions::default())
            .expect("retry all failed");
    assert_eq!(retried.fetched, vec![path.to_owned()]);
    assert!(retried.failures.is_empty());
    assert_eq!(artifact_row(&folder, path).0, "present");
    assert!(retried.results[0].ok());
    // No failed artifacts remain.
    let none =
        glue_meetings::sync::retry_failed_fetches(&folder, &transport, &FetchOptions::default())
            .expect("no failed artifacts");
    assert!(none.is_empty());
}
