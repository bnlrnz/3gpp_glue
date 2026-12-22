//! Offline tests for the Mirko sync engine (S6-08).
//!
//! All tests use temporary folders and either `LocalMeetingTransport` over a
//! local source tree or an in-memory fake transport; no network is used.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_meetings::config::SourceSettings;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::manifest::{normalize_remote_path, SyncHealth};
use glue_meetings::sync::Syncer;
use glue_meetings::sync::{sync_once, sync_once_with_options, SyncError, SyncOptions, SyncReport};
use glue_meetings::transport::{
    DownloadOptions, DownloadOutcome, DownloadStatus, LocalMeetingTransport, MeetingListingEntry,
    MeetingTransport, MeetingTransportError, RemoteMetadata, TransportError,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::tempdir;

fn utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn config(base_path: &str, lazy_drafts: bool) -> Value {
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
            "base_path": base_path,
            "username": "anonymous"
        },
        "sync": {"lazy_drafts": lazy_drafts}
    })
}

fn make_folder(dir: &Path, base_path: &str, lazy_drafts: bool) -> MeetingFolder {
    MeetingFolder::create(dir.join("SA3-130"), config(base_path, lazy_drafts))
        .expect("create meeting folder")
}

fn set_mtime(path: &Path, moment: DateTime<Utc>) {
    let seconds = u64::try_from(moment.timestamp()).expect("positive timestamp");
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open file to set mtime");
    file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .expect("set file mtime");
}

fn write_source(root: &Path, relative: &str, content: &[u8], mtime: DateTime<Utc>) -> PathBuf {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create source dirs");
    }
    fs::write(&path, content).expect("write source file");
    set_mtime(&path, mtime);
    path
}

fn connection(folder: &MeetingFolder) -> Connection {
    folder
        .open_db()
        .expect("open mirko db")
        .connect()
        .expect("connect")
}

#[derive(Debug, Clone)]
struct ArtifactRow {
    kind: String,
    filename: String,
    tdoc_number: Option<String>,
    blob_hash: Option<String>,
    remote_size: Option<i64>,
    remote_mtime: Option<String>,
    first_seen_at: String,
    last_seen_at: String,
    source_kind: String,
    endpoint_id: Option<String>,
    is_ephemeral: i64,
    status: String,
    raw_meta: Option<String>,
}

fn artifacts_for_path(folder: &MeetingFolder, logical_path: &str) -> Vec<ArtifactRow> {
    let connection = connection(folder);
    let mut statement = connection
        .prepare(
            "SELECT kind, filename, tdoc_number, blob_hash, \
             remote_size, remote_mtime, first_seen_at, last_seen_at, source_kind, \
             endpoint_id, is_ephemeral, status, raw_meta \
             FROM artifact WHERE logical_path = ?1 ORDER BY id",
        )
        .expect("prepare artifact query");
    statement
        .query_map([logical_path], |row| {
            Ok(ArtifactRow {
                kind: row.get(0)?,
                filename: row.get(1)?,
                tdoc_number: row.get(2)?,
                blob_hash: row.get(3)?,
                remote_size: row.get(4)?,
                remote_mtime: row.get(5)?,
                first_seen_at: row.get(6)?,
                last_seen_at: row.get(7)?,
                source_kind: row.get(8)?,
                endpoint_id: row.get(9)?,
                is_ephemeral: row.get(10)?,
                status: row.get(11)?,
                raw_meta: row.get(12)?,
            })
        })
        .expect("query artifacts")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect artifacts")
}

fn artifact(folder: &MeetingFolder, logical_path: &str) -> ArtifactRow {
    let rows = artifacts_for_path(folder, logical_path);
    assert_eq!(rows.len(), 1, "expected one artifact for {logical_path}");
    rows.into_iter().next().expect("artifact")
}

#[derive(Debug, Clone)]
struct RemoteEntryRow {
    endpoint_id: String,
    path: String,
    name: String,
    size: Option<i64>,
    mtime: Option<String>,
    first_seen_at: String,
    last_seen_at: String,
    last_blob_hash: Option<String>,
    missing_since: Option<String>,
    fetch_state: String,
}

fn remote_entries(folder: &MeetingFolder) -> Vec<RemoteEntryRow> {
    let connection = connection(folder);
    let mut statement = connection
        .prepare(
            "SELECT endpoint_id, path, name, size, mtime, first_seen_at, \
             last_seen_at, last_blob_hash, missing_since, fetch_state \
             FROM remote_entry ORDER BY endpoint_id, path, name",
        )
        .expect("prepare manifest query");
    statement
        .query_map([], |row| {
            Ok(RemoteEntryRow {
                endpoint_id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                size: row.get(3)?,
                mtime: row.get(4)?,
                first_seen_at: row.get(5)?,
                last_seen_at: row.get(6)?,
                last_blob_hash: row.get(7)?,
                missing_since: row.get(8)?,
                fetch_state: row.get(9)?,
            })
        })
        .expect("query manifest")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect manifest")
}

fn remote_entry(folder: &MeetingFolder, path: &str, name: &str) -> RemoteEntryRow {
    let rows = remote_entries(folder);
    let matches = rows
        .into_iter()
        .filter(|row| row.path == path && row.name == name)
        .collect::<Vec<_>>();
    assert_eq!(matches.len(), 1, "expected one manifest row {path}/{name}");
    matches.into_iter().next().expect("manifest row")
}

#[derive(Debug, Clone)]
struct ObservationRow {
    observed_at: String,
    remote_size: Option<i64>,
    remote_mtime: Option<String>,
    blob_hash: Option<String>,
    change_kind: String,
}

fn observations(folder: &MeetingFolder) -> Vec<ObservationRow> {
    let connection = connection(folder);
    let mut statement = connection
        .prepare(
            "SELECT observed_at, remote_size, remote_mtime, \
             blob_hash, change_kind FROM artifact_observation ORDER BY id",
        )
        .expect("prepare observation query");
    statement
        .query_map([], |row| {
            Ok(ObservationRow {
                observed_at: row.get(0)?,
                remote_size: row.get(1)?,
                remote_mtime: row.get(2)?,
                blob_hash: row.get(3)?,
                change_kind: row.get(4)?,
            })
        })
        .expect("query observations")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect observations")
}

fn observation_kinds(folder: &MeetingFolder) -> Vec<String> {
    observations(folder)
        .into_iter()
        .map(|row| row.change_kind)
        .collect()
}

fn blob_count(folder: &MeetingFolder) -> i64 {
    connection(folder)
        .query_row("SELECT COUNT(*) FROM blob", [], |row| row.get(0))
        .expect("count blobs")
}

fn blob_files(folder: &MeetingFolder) -> usize {
    fs::read_dir(folder.blobs_dir())
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0)
}

fn cache_fetch_files(folder: &MeetingFolder) -> usize {
    fs::read_dir(folder.cache_dir())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("fetch-"))
                .count()
        })
        .unwrap_or(0)
}

fn path_names(report: &SyncReport) -> Vec<&str> {
    report.paths.iter().map(|path| path.path.as_str()).collect()
}

fn syncer_at<'a>(
    folder: &MeetingFolder,
    transport: &'a dyn MeetingTransport,
    now: DateTime<Utc>,
) -> Syncer<'a> {
    Syncer::new(folder, transport).with_now(now)
}

// ---------------------------------------------------------------------------
// In-memory fake transport for failure/unsafe/isolation tests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct FakeFile {
    content: Vec<u8>,
    mtime: String,
}

#[derive(Default)]
struct FakeState {
    files: BTreeMap<String, FakeFile>,
    extra_entries: BTreeMap<String, Vec<MeetingListingEntry>>,
    fail_list: BTreeSet<String>,
    fail_fetch: BTreeSet<String>,
    list_calls: Vec<String>,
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

    fn add_file(&self, logical_path: &str, content: &[u8], mtime: &str) {
        let normalized = normalize_remote_path(logical_path).expect("normalize fake path");
        self.state.lock().expect("lock fake state").files.insert(
            normalized,
            FakeFile {
                content: content.to_vec(),
                mtime: mtime.to_owned(),
            },
        );
    }

    fn remove_file(&self, logical_path: &str) {
        let normalized = normalize_remote_path(logical_path).expect("normalize fake path");
        self.state
            .lock()
            .expect("lock fake state")
            .files
            .remove(&normalized);
    }

    fn add_extra_entry(&self, directory: &str, entry: MeetingListingEntry) {
        let normalized = normalize_remote_path(directory).expect("normalize fake directory");
        self.state
            .lock()
            .expect("lock fake state")
            .extra_entries
            .entry(normalized)
            .or_default()
            .push(entry);
    }

    fn fail_list(&self, directory: &str) {
        self.state
            .lock()
            .expect("lock fake state")
            .fail_list
            .insert(directory.to_owned());
    }

    fn clear_fail_list(&self, directory: &str) {
        self.state
            .lock()
            .expect("lock fake state")
            .fail_list
            .remove(directory);
    }

    fn fail_fetch(&self, logical_path: &str) {
        self.state
            .lock()
            .expect("lock fake state")
            .fail_fetch
            .insert(logical_path.to_owned());
    }

    fn clear_fail_fetch(&self, logical_path: &str) {
        self.state
            .lock()
            .expect("lock fake state")
            .fail_fetch
            .remove(logical_path);
    }

    fn list_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("lock fake state")
            .list_calls
            .clone()
    }

    fn download_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("lock fake state")
            .download_calls
            .clone()
    }
}

fn fake_listing_entry(
    endpoint_id: &str,
    path: &str,
    name: &str,
    size: Option<i64>,
    mtime: Option<&str>,
    is_dir: bool,
    is_symlink: bool,
) -> MeetingListingEntry {
    MeetingListingEntry {
        endpoint_id: endpoint_id.to_owned(),
        path: path.to_owned(),
        name: name.to_owned(),
        size,
        mtime: mtime.map(str::to_owned),
        is_dir,
        is_symlink,
        raw: String::new(),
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
        let mut state = self.state.lock().expect("lock fake state");
        state.list_calls.push(normalized.clone());
        if state.fail_list.contains(&normalized) {
            return Err(MeetingTransportError::Transport(TransportError::Protocol(
                format!("fake listing failure: {normalized}"),
            )));
        }
        let mut entries = Vec::new();
        for (full_path, file) in &state.files {
            let (parent, name) = full_path
                .rsplit_once('/')
                .unwrap_or(("", full_path.as_str()));
            if parent != normalized {
                continue;
            }
            entries.push(fake_listing_entry(
                &self.endpoint_id,
                &normalized,
                name,
                Some(i64::try_from(file.content.len()).unwrap_or(i64::MAX)),
                Some(&file.mtime),
                false,
                false,
            ));
        }
        if let Some(extra) = state.extra_entries.get(&normalized) {
            entries.extend(extra.iter().cloned());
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
        let state = self.state.lock().expect("lock fake state");
        let file = state
            .files
            .get(&normalized)
            .ok_or_else(|| MeetingTransportError::NotFound {
                path: normalized.clone(),
            })?;
        Ok(RemoteMetadata {
            size: Some(u64::try_from(file.content.len()).unwrap_or(u64::MAX)),
            modified: DateTime::parse_from_rfc3339(&format!("{}Z", file.mtime))
                .ok()
                .map(|value| value.with_timezone(&Utc)),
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
        let mut state = self.state.lock().expect("lock fake state");
        state.download_calls.push(normalized.clone());
        if state.fail_fetch.contains(&normalized) {
            return Err(MeetingTransportError::Transport(TransportError::Protocol(
                format!("fake fetch failure: {normalized}"),
            )));
        }
        let file = state.files.get(&normalized).cloned().ok_or_else(|| {
            MeetingTransportError::NotFound {
                path: normalized.clone(),
            }
        })?;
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn first_sync_lazy_drafts_defers_and_fetches_eager_paths() {
    let dir = tempdir().expect("tempdir");
    let source_root = dir.path().join("source");
    let mtime = utc("2026-10-16T14:37:00Z");
    write_source(
        &source_root,
        "Inbox/Drafts/draft S3-264314-r1.docx",
        b"draft",
        mtime,
    );
    write_source(&source_root, "Inbox/S3-264314.zip", b"zip", mtime);
    write_source(
        &source_root,
        "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
        b"<html>",
        mtime,
    );
    write_source(
        &source_root,
        "S3-26_meeting_allocation.xlsx",
        b"excel",
        mtime,
    );
    write_source(&source_root, "~$temp.xlsx", b"lock", mtime);
    write_source(&source_root, "Inbox/Sub/ignored.txt", b"ignored", mtime);

    let folder = make_folder(dir.path(), source_root.to_str().expect("source path"), true);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport =
        LocalMeetingTransport::new(&source_root, &endpoint_id).expect("local transport");
    let now = utc("2026-10-16T15:00:00Z");
    let report = Syncer::new(&folder, &transport)
        .with_now(now)
        .sync()
        .expect("sync");

    assert_eq!(report.endpoint_id, endpoint_id);
    assert_eq!(report.observed_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(report.health, SyncHealth::Ok);
    assert_eq!(report.last_error, None);
    assert_eq!(path_names(&report), vec!["Inbox/Drafts", "Inbox", ""]);
    assert_eq!(report.fetched, 4);
    assert_eq!(report.fetched(), 4);
    assert_eq!(report.deferred, 1);
    assert_eq!(report.deferred(), 1);
    assert_eq!(report.failures, Vec::new());
    assert_eq!(report.failures(), &[]);
    assert_eq!(report.observations, 5);
    assert_eq!(report.created, 4);
    assert_eq!(report.failed, 0);
    assert_eq!(report.missing, 0);

    let drafts = &report.paths[0];
    assert_eq!(drafts.listed, 1);
    assert_eq!(drafts.deferred, vec!["draft S3-264314-r1.docx"]);
    assert_eq!(drafts.counts.deferred, 1);
    assert_eq!(drafts.counts.deferred_observations, 1);
    assert_eq!(drafts.counts.fetched, 0);
    assert_eq!(drafts.counts.observations, 1);

    let inbox = &report.paths[1];
    assert_eq!(inbox.listed, 1);
    assert_eq!(inbox.new, vec!["S3-264314.zip"]);
    assert_eq!(inbox.counts.created, 1);
    assert_eq!(inbox.counts.observations, 1);

    let root = &report.paths[2];
    assert_eq!(root.listed, 3);
    assert_eq!(
        root.new,
        vec![
            "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
            "S3-26_meeting_allocation.xlsx",
            "~$temp.xlsx"
        ]
    );

    let draft = artifact(&folder, "Inbox/Drafts/draft S3-264314-r1.docx");
    assert_eq!(draft.kind, "working_draft");
    assert_eq!(draft.is_ephemeral, 1);
    assert_eq!(draft.status, "remote");
    assert_eq!(draft.blob_hash, None);
    assert_eq!(draft.tdoc_number, None);
    assert_eq!(draft.filename, "draft S3-264314-r1.docx");
    assert_eq!(draft.remote_size, Some(5));
    assert_eq!(draft.remote_mtime.as_deref(), Some("2026-10-16T14:37:00"));
    assert_eq!(draft.source_kind, "local");
    assert_eq!(draft.endpoint_id.as_deref(), Some(endpoint_id.as_str()));
    assert_eq!(draft.first_seen_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(draft.last_seen_at, "2026-10-16T15:00:00.000Z");
    let raw_meta: Value =
        serde_json::from_str(draft.raw_meta.as_deref().expect("raw_meta")).expect("raw_meta json");
    assert_eq!(
        raw_meta["remote_path"],
        "Inbox/Drafts/draft S3-264314-r1.docx"
    );
    assert_eq!(raw_meta["raw"], "");

    let draft_manifest = remote_entry(&folder, "Inbox/Drafts", "draft S3-264314-r1.docx");
    assert_eq!(draft_manifest.fetch_state, "pending");
    assert_eq!(draft_manifest.last_blob_hash, None);
    assert_eq!(draft_manifest.missing_since, None);
    assert_eq!(draft_manifest.size, Some(5));
    assert_eq!(draft_manifest.mtime.as_deref(), Some("2026-10-16T14:37:00"));

    let draft_observations = observations(&folder);
    assert_eq!(draft_observations.len(), 5);
    assert_eq!(draft_observations[0].change_kind, "deferred");
    assert_eq!(draft_observations[0].blob_hash, None);
    assert_eq!(draft_observations[0].remote_size, Some(5));
    assert_eq!(
        draft_observations[0].observed_at,
        "2026-10-16T15:00:00.000Z"
    );

    let inbox_artifact = artifact(&folder, "Inbox/S3-264314.zip");
    assert_eq!(inbox_artifact.kind, "inbox_document");
    assert_eq!(inbox_artifact.is_ephemeral, 0);
    assert_eq!(inbox_artifact.status, "present");
    assert!(inbox_artifact.blob_hash.is_some());
    let inbox_manifest = remote_entry(&folder, "Inbox", "S3-264314.zip");
    assert_eq!(inbox_manifest.fetch_state, "cached");
    assert_eq!(inbox_manifest.last_blob_hash, inbox_artifact.blob_hash);

    assert_eq!(
        artifact(&folder, "AgendaWithTdocAllocation_2026-10-16_14h37.htm").kind,
        "agenda_html"
    );
    assert_eq!(
        artifact(&folder, "S3-26_meeting_allocation.xlsx").kind,
        "allocation_excel"
    );
    assert_eq!(artifact(&folder, "~$temp.xlsx").kind, "remote_file");
    assert!(artifacts_for_path(&folder, "Inbox/Sub/ignored.txt").is_empty());

    assert_eq!(blob_count(&folder), 4);
    assert_eq!(blob_files(&folder), 4);
    assert_eq!(cache_fetch_files(&folder), 0);
    assert_eq!(observations(&folder).len(), 5);
}

#[test]
fn unchanged_second_sync_does_not_download_or_observe_but_updates_last_seen() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", true);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/Drafts/a.docx", b"draft", "2026-10-16T14:37:00");
    transport.add_file("Inbox/a.zip", b"content", "2026-10-16T14:37:00");
    let now1 = utc("2026-10-16T15:00:00Z");
    let now2 = utc("2026-10-16T16:00:00Z");

    let first = Syncer::new(&folder, &transport)
        .with_now(now1)
        .sync()
        .expect("first sync");
    assert_eq!(first.fetched, 1);
    assert_eq!(first.deferred, 1);
    assert_eq!(transport.download_calls(), vec!["Inbox/a.zip"]);
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(observations(&folder).len(), 2);

    let second = Syncer::new(&folder, &transport)
        .with_now(now2)
        .sync()
        .expect("second sync");
    assert_eq!(second.fetched, 0);
    assert_eq!(second.deferred, 0);
    assert_eq!(second.observations, 0);
    assert_eq!(second.counts.observations, 0);
    assert_eq!(transport.download_calls(), vec!["Inbox/a.zip"]);
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(observations(&folder).len(), 2);
    assert_eq!(
        second.paths[0].unchanged,
        vec!["a.docx".to_owned()],
        "pending lazy draft stays unchanged/pending"
    );
    assert_eq!(second.paths[0].deferred, Vec::<String>::new());
    assert_eq!(second.paths[1].unchanged, vec!["a.zip"]);

    let draft_manifest = remote_entry(&folder, "Inbox/Drafts", "a.docx");
    assert_eq!(draft_manifest.fetch_state, "pending");
    assert_eq!(draft_manifest.last_blob_hash, None);
    assert_eq!(draft_manifest.first_seen_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(draft_manifest.last_seen_at, "2026-10-16T16:00:00.000Z");

    let inbox_artifact = artifact(&folder, "Inbox/a.zip");
    assert_eq!(inbox_artifact.first_seen_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(inbox_artifact.last_seen_at, "2026-10-16T16:00:00.000Z");
    let inbox_manifest = remote_entry(&folder, "Inbox", "a.zip");
    assert_eq!(inbox_manifest.first_seen_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(inbox_manifest.last_seen_at, "2026-10-16T16:00:00.000Z");
    assert_eq!(inbox_manifest.fetch_state, "cached");
    assert_eq!(
        observations(&folder)[0].observed_at,
        "2026-10-16T15:00:00.000Z"
    );
}

#[test]
fn eager_config_downloads_drafts_and_option_override_fetches_pending_draft() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/Drafts/a.docx", b"draft", "2026-10-16T14:37:00");
    let now = utc("2026-10-16T15:00:00Z");

    let report = sync_once(&folder, &transport).expect("eager sync");
    assert_eq!(report.fetched, 1);
    assert_eq!(report.deferred, 0);
    assert_eq!(transport.download_calls(), vec!["Inbox/Drafts/a.docx"]);
    let draft = artifact(&folder, "Inbox/Drafts/a.docx");
    assert_eq!(draft.kind, "working_draft");
    assert_eq!(draft.is_ephemeral, 1);
    assert_eq!(draft.status, "present");
    assert!(draft.blob_hash.is_some());
    let manifest = remote_entry(&folder, "Inbox/Drafts", "a.docx");
    assert_eq!(manifest.fetch_state, "cached");
    assert_eq!(manifest.last_blob_hash, draft.blob_hash);
    assert_eq!(observation_kinds(&folder), vec!["created"]);

    // A lazy sync first records the draft pending; switching to eager later
    // downloads the unchanged pending entry.
    let dir2 = tempdir().expect("tempdir");
    let lazy_folder = make_folder(dir2.path(), "/fake/source", true);
    let lazy_endpoint = lazy_folder.config().source.endpoint_id();
    let lazy_transport = FakeTransport::new(&lazy_endpoint);
    lazy_transport.add_file("Inbox/Drafts/a.docx", b"draft", "2026-10-16T14:37:00");
    let first = Syncer::new(&lazy_folder, &lazy_transport)
        .with_now(now)
        .sync()
        .expect("lazy sync");
    assert_eq!(first.deferred, 1);
    assert_eq!(lazy_transport.download_calls(), Vec::<String>::new());
    assert_eq!(
        artifact(&lazy_folder, "Inbox/Drafts/a.docx").status,
        "remote"
    );

    let second = Syncer::new(&lazy_folder, &lazy_transport)
        .with_now(utc("2026-10-16T16:00:00Z"))
        .sync_with_options(&SyncOptions::default().with_lazy_drafts(false))
        .expect("eager override sync");
    assert_eq!(second.fetched, 1);
    assert_eq!(second.paths[0].changed, vec!["a.docx"]);
    assert_eq!(lazy_transport.download_calls(), vec!["Inbox/Drafts/a.docx"]);
    let draft = artifact(&lazy_folder, "Inbox/Drafts/a.docx");
    assert_eq!(draft.status, "present");
    assert!(draft.blob_hash.is_some());
    let manifest = remote_entry(&lazy_folder, "Inbox/Drafts", "a.docx");
    assert_eq!(manifest.fetch_state, "cached");
    assert_eq!(manifest.last_blob_hash, draft.blob_hash);
    assert_eq!(observation_kinds(&lazy_folder), vec!["deferred", "changed"]);
}

#[test]
fn changed_content_creates_new_blob_and_changed_observation() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"first", "2026-10-16T14:37:00");

    let first = syncer_at(&folder, &transport, utc("2026-10-16T15:00:00Z"))
        .sync()
        .expect("first sync");
    assert_eq!(first.fetched, 1);
    let old_hash = artifact(&folder, "Inbox/a.zip")
        .blob_hash
        .expect("first blob hash");
    assert_eq!(blob_count(&folder), 1);

    transport.add_file("Inbox/a.zip", b"second", "2026-10-16T15:30:00");
    let second = syncer_at(&folder, &transport, utc("2026-10-16T16:00:00Z"))
        .sync()
        .expect("second sync");
    assert_eq!(second.fetched, 1);
    assert_eq!(second.paths[1].changed, vec!["a.zip"]);
    assert_eq!(second.changed, 1);
    assert_eq!(second.counts.changed, 1);
    assert_eq!(second.counts.changed_observations, 1);
    assert_eq!(blob_count(&folder), 2);
    assert_eq!(blob_files(&folder), 2);
    let updated = artifact(&folder, "Inbox/a.zip");
    assert_ne!(updated.blob_hash.as_deref(), Some(old_hash.as_str()));
    assert_eq!(updated.remote_mtime.as_deref(), Some("2026-10-16T15:30:00"));
    assert_eq!(updated.remote_size, Some(6));
    let manifest = remote_entry(&folder, "Inbox", "a.zip");
    assert_eq!(manifest.last_blob_hash, updated.blob_hash);
    assert_eq!(manifest.fetch_state, "cached");
    assert_eq!(manifest.mtime.as_deref(), Some("2026-10-16T15:30:00"));
    assert_eq!(observation_kinds(&folder), vec!["created", "changed"]);
    assert_eq!(transport.download_calls().len(), 2);
}

#[test]
fn metadata_change_with_same_content_dedupes_blob() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"same", "2026-10-16T14:37:00");

    syncer_at(&folder, &transport, utc("2026-10-16T15:00:00Z"))
        .sync()
        .expect("first sync");
    let first_hash = artifact(&folder, "Inbox/a.zip")
        .blob_hash
        .expect("first hash");

    transport.add_file("Inbox/a.zip", b"same", "2026-10-16T16:00:00");
    let second = syncer_at(&folder, &transport, utc("2026-10-16T16:05:00Z"))
        .sync()
        .expect("second sync");

    assert_eq!(second.fetched, 1);
    assert_eq!(second.metadata_changed, 1);
    assert_eq!(second.counts.metadata_changed, 1);
    assert_eq!(second.paths[1].changed, vec!["a.zip"]);
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(blob_files(&folder), 1);
    let updated = artifact(&folder, "Inbox/a.zip");
    assert_eq!(updated.blob_hash.as_deref(), Some(first_hash.as_str()));
    assert_eq!(updated.remote_mtime.as_deref(), Some("2026-10-16T16:00:00"));
    let manifest = remote_entry(&folder, "Inbox", "a.zip");
    assert_eq!(
        manifest.last_blob_hash.as_deref(),
        Some(first_hash.as_str())
    );
    assert_eq!(manifest.fetch_state, "cached");
    assert_eq!(
        observation_kinds(&folder),
        vec!["created", "metadata_changed"]
    );
}

#[test]
fn same_content_at_different_paths_shares_one_blob() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.bin", b"same-bytes", "2026-10-16T14:37:00");
    transport.add_file("Inbox/b.bin", b"same-bytes", "2026-10-16T14:37:00");
    transport.add_file("root.bin", b"same-bytes", "2026-10-16T14:37:00");

    let report = sync_once(&folder, &transport).expect("sync");
    assert_eq!(report.fetched, 3);
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(blob_files(&folder), 1);
    let hash = artifact(&folder, "Inbox/a.bin").blob_hash;
    assert!(hash.is_some());
    assert_eq!(artifact(&folder, "Inbox/b.bin").blob_hash, hash);
    assert_eq!(artifact(&folder, "root.bin").blob_hash, hash);
    assert_eq!(transport.download_calls().len(), 3);
    for path in ["Inbox/a.bin", "Inbox/b.bin", "root.bin"] {
        assert_eq!(artifact(&folder, path).status, "present");
    }
    for (directory, name) in [("Inbox", "a.bin"), ("Inbox", "b.bin"), ("", "root.bin")] {
        let manifest = remote_entry(&folder, directory, name);
        assert_eq!(manifest.fetch_state, "cached");
        assert_eq!(manifest.last_blob_hash, hash);
    }
    assert_eq!(
        observation_kinds(&folder),
        vec!["created", "created", "created"]
    );
}

#[test]
fn failed_fetch_is_reported_observed_and_retried() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"content", "2026-10-16T14:37:00");
    transport.fail_fetch("Inbox/a.zip");

    let report = syncer_at(&folder, &transport, utc("2026-10-16T15:00:00Z"))
        .sync()
        .expect("failed sync report");
    assert_eq!(report.health, SyncHealth::Degraded);
    assert!(report.is_degraded());
    assert_eq!(report.failed, 1);
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures()[0].path, "Inbox/a.zip");
    assert!(report.failures()[0].error.contains("fake fetch failure"));
    let last_error = report.last_error.as_deref().expect("last error");
    assert!(last_error.contains("Inbox/a.zip: "));
    assert!(last_error.contains("fake fetch failure"));
    let inbox_path = &report.paths[1];
    assert_eq!(inbox_path.failures.len(), 1);
    assert_eq!(inbox_path.error, None);
    assert_eq!(inbox_path.counts.failed, 1);
    assert_eq!(inbox_path.counts.fetch_failed, 1);

    assert!(remote_entries(&folder).is_empty());
    assert_eq!(blob_count(&folder), 0);
    assert_eq!(blob_files(&folder), 0);
    assert_eq!(cache_fetch_files(&folder), 0);
    let failed = artifact(&folder, "Inbox/a.zip");
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.blob_hash, None);
    assert_eq!(failed.kind, "inbox_document");
    assert_eq!(failed.remote_size, Some(7));
    assert_eq!(failed.remote_mtime.as_deref(), Some("2026-10-16T14:37:00"));
    assert_eq!(failed.first_seen_at, "2026-10-16T15:00:00.000Z");
    let observed = observations(&folder);
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].change_kind, "fetch_failed");
    assert_eq!(observed[0].blob_hash, None);
    assert_eq!(observed[0].remote_size, Some(7));

    let json = serde_json::to_value(&report).expect("serialize report");
    assert_eq!(json["health"], "degraded");
    assert!(json["last_error"]
        .as_str()
        .expect("last_error string")
        .contains("Inbox/a.zip"));
    let round_trip: SyncReport = serde_json::from_value(json).expect("deserialize report");
    assert_eq!(round_trip, report);

    transport.clear_fail_fetch("Inbox/a.zip");
    let retried = syncer_at(&folder, &transport, utc("2026-10-16T16:00:00Z"))
        .sync()
        .expect("retry sync");
    assert_eq!(retried.health, SyncHealth::Ok);
    assert_eq!(retried.last_error, None);
    assert_eq!(retried.failures, Vec::new());
    assert_eq!(retried.fetched, 1);
    assert_eq!(retried.created, 1);
    let present = artifact(&folder, "Inbox/a.zip");
    assert_eq!(present.status, "present");
    assert!(present.blob_hash.is_some());
    let manifest = remote_entry(&folder, "Inbox", "a.zip");
    assert_eq!(manifest.fetch_state, "cached");
    assert_eq!(manifest.last_blob_hash, present.blob_hash);
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(observation_kinds(&folder), vec!["fetch_failed", "created"]);
    assert_eq!(transport.download_calls().len(), 2);
}

#[test]
fn changed_fetch_failure_keeps_previous_blob_and_manifest() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"old", "2026-10-16T14:37:00");

    syncer_at(&folder, &transport, utc("2026-10-16T15:00:00Z"))
        .sync()
        .expect("first sync");
    let old_artifact = artifact(&folder, "Inbox/a.zip");
    let old_hash = old_artifact.blob_hash.clone();
    let old_size = old_artifact.remote_size;
    let old_mtime = old_artifact.remote_mtime.clone();

    transport.add_file("Inbox/a.zip", b"new content", "2026-10-16T16:00:00");
    transport.fail_fetch("Inbox/a.zip");
    let report = syncer_at(&folder, &transport, utc("2026-10-16T16:05:00Z"))
        .sync()
        .expect("failed changed sync");
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.health, SyncHealth::Degraded);

    let failed = artifact(&folder, "Inbox/a.zip");
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.blob_hash, old_hash);
    assert_eq!(failed.remote_size, old_size);
    assert_eq!(failed.remote_mtime, old_mtime);
    assert_eq!(failed.last_seen_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(blob_count(&folder), 1);
    let manifest = remote_entry(&folder, "Inbox", "a.zip");
    assert_eq!(manifest.last_blob_hash, old_hash);
    assert_eq!(manifest.size, Some(3));
    assert_eq!(manifest.mtime.as_deref(), Some("2026-10-16T14:37:00"));
    let observed = observations(&folder);
    assert_eq!(observed.len(), 2);
    assert_eq!(observed[1].change_kind, "fetch_failed");
    assert_eq!(observed[1].blob_hash, old_hash);
    assert_eq!(observed[1].remote_size, Some(11));
    assert_eq!(
        observed[1].remote_mtime.as_deref(),
        Some("2026-10-16T16:00:00")
    );

    transport.clear_fail_fetch("Inbox/a.zip");
    let retried = syncer_at(&folder, &transport, utc("2026-10-16T16:10:00Z"))
        .sync()
        .expect("retry sync");
    assert_eq!(retried.fetched, 1);
    assert_eq!(retried.paths[1].changed, vec!["a.zip"]);
    let updated = artifact(&folder, "Inbox/a.zip");
    assert_eq!(updated.status, "present");
    assert_ne!(updated.blob_hash, old_hash);
    assert_eq!(updated.remote_size, Some(11));
    let manifest = remote_entry(&folder, "Inbox", "a.zip");
    assert_eq!(manifest.last_blob_hash, updated.blob_hash);
    assert_eq!(manifest.size, Some(11));
    assert_eq!(blob_count(&folder), 2);
    assert_eq!(
        observation_kinds(&folder),
        vec!["created", "fetch_failed", "changed"]
    );
}

#[test]
fn missing_file_is_retained_then_returned() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/Drafts/a.docx", b"content", "2026-10-16T14:37:00");

    syncer_at(&folder, &transport, utc("2026-10-16T15:00:00Z"))
        .sync()
        .expect("first sync");
    let original = artifact(&folder, "Inbox/Drafts/a.docx");
    let original_hash = original.blob_hash.clone();
    assert_eq!(blob_count(&folder), 1);

    transport.remove_file("Inbox/Drafts/a.docx");
    let missing = syncer_at(&folder, &transport, utc("2026-10-16T16:00:00Z"))
        .sync()
        .expect("missing sync");
    assert_eq!(missing.missing, 1);
    assert_eq!(missing.paths[0].missing, vec!["a.docx"]);
    assert_eq!(missing.health, SyncHealth::Ok);
    let manifest = remote_entry(&folder, "Inbox/Drafts", "a.docx");
    assert_eq!(
        manifest.missing_since.as_deref(),
        Some("2026-10-16T16:00:00.000Z")
    );
    assert_eq!(manifest.last_blob_hash, original_hash);
    assert_eq!(manifest.fetch_state, "cached");
    assert_eq!(manifest.last_seen_at, "2026-10-16T15:00:00.000Z");
    let marked = artifact(&folder, "Inbox/Drafts/a.docx");
    assert_eq!(marked.status, "missing");
    assert_eq!(marked.blob_hash, original_hash);
    assert_eq!(marked.last_seen_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(blob_count(&folder), 1);
    assert_eq!(blob_files(&folder), 1);
    let observed = observations(&folder);
    assert_eq!(observation_kinds(&folder), vec!["created", "missing"]);
    assert_eq!(observed[1].blob_hash, None);
    assert_eq!(observed[1].remote_size, Some(7));
    assert_eq!(
        observed[1].remote_mtime.as_deref(),
        Some("2026-10-16T14:37:00")
    );

    // Still missing on the next listing: retain the first missing_since and do
    // not append another missing observation.
    let still_missing = syncer_at(&folder, &transport, utc("2026-10-16T17:00:00Z"))
        .sync()
        .expect("still missing sync");
    assert_eq!(still_missing.missing, 1);
    assert_eq!(still_missing.paths[0].missing, vec!["a.docx"]);
    let manifest = remote_entry(&folder, "Inbox/Drafts", "a.docx");
    assert_eq!(
        manifest.missing_since.as_deref(),
        Some("2026-10-16T16:00:00.000Z")
    );
    assert_eq!(observation_kinds(&folder), vec!["created", "missing"]);

    transport.add_file("Inbox/Drafts/a.docx", b"content", "2026-10-16T14:37:00");
    let returned = syncer_at(&folder, &transport, utc("2026-10-16T18:00:00Z"))
        .sync()
        .expect("returned sync");
    assert_eq!(returned.fetched, 0);
    assert_eq!(returned.returned, 1);
    assert_eq!(returned.paths[0].unchanged, vec!["a.docx"]);
    let manifest = remote_entry(&folder, "Inbox/Drafts", "a.docx");
    assert_eq!(manifest.missing_since, None);
    assert_eq!(manifest.last_seen_at, "2026-10-16T18:00:00.000Z");
    assert_eq!(manifest.last_blob_hash, original_hash);
    assert_eq!(manifest.fetch_state, "cached");
    let restored = artifact(&folder, "Inbox/Drafts/a.docx");
    assert_eq!(restored.status, "present");
    assert_eq!(restored.blob_hash, original_hash);
    assert_eq!(restored.last_seen_at, "2026-10-16T18:00:00.000Z");
    assert_eq!(
        observation_kinds(&folder),
        vec!["created", "missing", "returned"]
    );
    let returned_obs = observations(&folder);
    let last = returned_obs.last().expect("returned observation");
    assert_eq!(last.change_kind, "returned");
    assert_eq!(last.blob_hash, original_hash);
}

#[test]
fn unsafe_names_and_directories_are_skipped_and_invalid_paths_error() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"zip", "2026-10-16T14:37:00");
    transport.add_extra_entry(
        "Inbox",
        fake_listing_entry(&endpoint_id, "Inbox", "Sub", None, None, true, false),
    );
    transport.add_extra_entry(
        "Inbox",
        fake_listing_entry(
            &endpoint_id,
            "Inbox",
            "link",
            Some(1),
            Some("2026-10-16T14:37:00"),
            false,
            true,
        ),
    );
    for unsafe_name in ["-rf", "a/b", "bad\u{7f}name"] {
        transport.add_extra_entry(
            "Inbox",
            fake_listing_entry(
                &endpoint_id,
                "Inbox",
                unsafe_name,
                Some(1),
                Some("2026-10-16T14:37:00"),
                false,
                false,
            ),
        );
    }
    let syncer = Syncer::new(&folder, &transport).with_now(utc("2026-10-16T15:00:00Z"));

    let report = syncer.sync().expect("sync");
    let inbox = &report.paths[1];
    assert_eq!(inbox.listed, 1);
    assert_eq!(inbox.new, vec!["a.zip"]);
    assert_eq!(inbox.skipped.len(), 3);
    for unsafe_name in ["-rf", "a/b", "bad\u{7f}name"] {
        assert!(
            inbox.skipped.iter().any(|name| name == unsafe_name),
            "missing skipped {unsafe_name:?}: {:?}",
            inbox.skipped
        );
    }
    assert_eq!(inbox.counts.skipped, 3);
    assert_eq!(transport.download_calls(), vec!["Inbox/a.zip"]);
    assert_eq!(remote_entries(&folder).len(), 1);
    let mut artifacts = artifacts_for_path(&folder, "Inbox/a.zip");
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts.pop().expect("artifact").status, "present");
    assert!(artifacts_for_path(&folder, "Inbox/-rf").is_empty());
    assert!(artifacts_for_path(&folder, "Inbox/Sub").is_empty());
    assert!(artifacts_for_path(&folder, "Inbox/link").is_empty());

    let error = syncer
        .sync_paths(["../escape"])
        .expect_err("unsafe explicit path");
    assert!(matches!(error, SyncError::InvalidPath { ref path } if path == "../escape"));
    let error = syncer
        .sync_paths(["/absolute"])
        .expect_err("absolute explicit path");
    assert!(matches!(error, SyncError::InvalidPath { ref path } if path == "/absolute"));
}

#[test]
fn listing_failure_keeps_previous_manifest_degrades_health_and_continues() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"zip", "2026-10-16T14:37:00");

    syncer_at(&folder, &transport, utc("2026-10-16T15:00:00Z"))
        .sync()
        .expect("first sync");
    let manifest_before = remote_entries(&folder);

    transport.add_file(
        "AgendaWithTdocAllocation_2026-10-16.htm",
        b"<html>",
        "2026-10-16T15:30:00",
    );
    transport.fail_list("Inbox");
    let report = syncer_at(&folder, &transport, utc("2026-10-16T16:00:00Z"))
        .sync()
        .expect("degraded sync");
    assert_eq!(report.health, SyncHealth::Degraded);
    assert!(report.is_degraded());
    let error_text = report.last_error.as_deref().expect("last error");
    assert!(error_text.contains("Inbox: "));
    assert!(error_text.contains("fake listing failure"));
    let inbox = &report.paths[1];
    assert_eq!(inbox.path, "Inbox");
    assert_eq!(
        inbox
            .error
            .as_deref()
            .map(|text| text.contains("fake listing failure")),
        Some(true)
    );
    assert_eq!(inbox.listed, 0);
    assert_eq!(inbox.missing, Vec::<String>::new());
    assert_eq!(inbox.failures, Vec::new());
    assert_eq!(
        report.paths[2].new,
        vec!["AgendaWithTdocAllocation_2026-10-16.htm"]
    );
    assert_eq!(report.fetched, 1);

    // The failed path's previous manifest and artifact are untouched (not
    // marked missing), while the other path still synced.
    let after = remote_entries(&folder);
    let inbox_before = manifest_before
        .iter()
        .find(|row| row.path == "Inbox")
        .expect("inbox manifest before");
    let inbox_after = after
        .iter()
        .find(|row| row.path == "Inbox")
        .expect("inbox manifest after");
    assert_eq!(inbox_before.missing_since, None);
    assert_eq!(inbox_after.missing_since, None);
    assert_eq!(inbox_after.last_seen_at, inbox_before.last_seen_at);
    assert_eq!(artifact(&folder, "Inbox/a.zip").status, "present");
    assert_eq!(
        artifact(&folder, "AgendaWithTdocAllocation_2026-10-16.htm").kind,
        "agenda_html"
    );

    transport.clear_fail_list("Inbox");
    let recovered = syncer_at(&folder, &transport, utc("2026-10-16T17:00:00Z"))
        .sync()
        .expect("recovered sync");
    assert_eq!(recovered.health, SyncHealth::Ok);
    assert_eq!(recovered.last_error, None);
    assert_eq!(recovered.paths[1].unchanged, vec!["a.zip"]);
}

#[test]
fn endpoint_and_path_scope_are_isolated() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let transport_a = FakeTransport::new("ftp://endpoint-a/SA3");
    transport_a.add_file("Inbox/a.zip", b"from-a", "2026-10-16T14:37:00");
    transport_a.add_file("root.txt", b"root-a", "2026-10-16T14:37:00");
    let transport_b = FakeTransport::new("ftp://endpoint-b/SA3");
    transport_b.add_file("Inbox/a.zip", b"from-b", "2026-10-16T14:37:00");

    let now1 = utc("2026-10-16T15:00:00Z");
    syncer_at(&folder, &transport_a, now1)
        .sync()
        .expect("sync a");
    syncer_at(&folder, &transport_b, now1)
        .sync()
        .expect("sync b");

    let artifacts = artifacts_for_path(&folder, "Inbox/a.zip");
    assert_eq!(artifacts.len(), 2);
    assert_eq!(
        artifacts[0].endpoint_id.as_deref(),
        Some("ftp://endpoint-a/SA3")
    );
    assert_eq!(
        artifacts[1].endpoint_id.as_deref(),
        Some("ftp://endpoint-b/SA3")
    );
    assert_ne!(artifacts[0].blob_hash, artifacts[1].blob_hash);
    assert_eq!(blob_count(&folder), 3);

    let manifests = remote_entries(&folder);
    assert_eq!(
        manifests
            .iter()
            .filter(|row| row.path == "Inbox" && row.name == "a.zip")
            .count(),
        2
    );
    assert_eq!(
        manifests
            .iter()
            .filter(|row| row.endpoint_id == "ftp://endpoint-a/SA3")
            .count(),
        2
    );
    assert_eq!(
        manifests
            .iter()
            .filter(|row| row.endpoint_id == "ftp://endpoint-b/SA3")
            .count(),
        1
    );

    // Syncing only Inbox for endpoint A must not mark its root entry missing.
    let now2 = utc("2026-10-16T16:00:00Z");
    let scoped = syncer_at(&folder, &transport_a, now2)
        .sync_paths(["Inbox"])
        .expect("scoped sync");
    assert_eq!(path_names(&scoped), vec!["Inbox"]);
    assert_eq!(scoped.paths[0].unchanged, vec!["a.zip"]);
    let root_manifest = remote_entries(&folder)
        .into_iter()
        .find(|row| row.endpoint_id == "ftp://endpoint-a/SA3" && row.path.is_empty())
        .expect("root manifest");
    assert_eq!(root_manifest.missing_since, None);
    assert_eq!(root_manifest.last_seen_at, "2026-10-16T15:00:00.000Z");
    assert_eq!(artifact(&folder, "root.txt").status, "present");
    // Endpoint B's manifest and artifact were not touched either.
    let b_manifest = remote_entries(&folder)
        .into_iter()
        .find(|row| row.endpoint_id == "ftp://endpoint-b/SA3")
        .expect("endpoint b manifest");
    assert_eq!(b_manifest.missing_since, None);
}

#[test]
fn policy_remote_layout_override_controls_paths_and_classification() {
    let dir = tempdir().expect("tempdir");
    let mut data = config("/fake/source", true);
    data["policy"] = json!({
        "remote": {
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "drafts": "Custom/Drafts",
            "inbox": "Custom/Inbox",
            "agenda_glob": "Agenda_*.htm",
            "excel": "custom.xlsx"
        }
    });
    let folder = MeetingFolder::create(dir.path().join("SA3-130"), data).expect("folder");
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Custom/Drafts/draft.docx", b"draft", "2026-10-16T14:37:00");
    transport.add_file("Custom/Inbox/doc.zip", b"zip", "2026-10-16T14:37:00");
    transport.add_file("Agenda_2026.htm", b"<html>", "2026-10-16T14:37:00");
    transport.add_file("custom.xlsx", b"excel", "2026-10-16T14:37:00");
    transport.add_file("other.xls", b"excel", "2026-10-16T14:37:00");

    let report = sync_once(&folder, &transport).expect("sync");
    assert_eq!(
        path_names(&report),
        vec!["Custom/Drafts", "Custom/Inbox", ""]
    );
    assert_eq!(
        transport.list_calls(),
        vec!["Custom/Drafts", "Custom/Inbox", ""]
    );
    assert_eq!(report.deferred, 1);
    assert_eq!(report.fetched, 4);
    assert_eq!(
        artifact(&folder, "Custom/Drafts/draft.docx").kind,
        "working_draft"
    );
    assert_eq!(
        artifact(&folder, "Custom/Inbox/doc.zip").kind,
        "inbox_document"
    );
    assert_eq!(artifact(&folder, "Agenda_2026.htm").kind, "agenda_html");
    assert_eq!(artifact(&folder, "custom.xlsx").kind, "allocation_excel");
    assert_eq!(artifact(&folder, "other.xls").kind, "allocation_excel");
}

#[test]
fn dry_run_makes_no_changes_and_force_refetches_unchanged_entries() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"zip", "2026-10-16T14:37:00");
    syncer_at(&folder, &transport, utc("2026-10-16T15:00:00Z"))
        .sync()
        .expect("first sync");
    assert_eq!(transport.download_calls().len(), 1);

    transport.add_file("Inbox/b.zip", b"zip2", "2026-10-16T15:30:00");
    let dry = syncer_at(&folder, &transport, utc("2026-10-16T16:00:00Z"))
        .sync_with_options(&SyncOptions::default().with_dry_run(true))
        .expect("dry run");
    assert_eq!(dry.fetched, 1);
    assert_eq!(dry.observations, 0);
    assert_eq!(dry.paths[1].new, vec!["b.zip"]);
    assert_eq!(transport.download_calls().len(), 1);
    assert_eq!(blob_count(&folder), 1);
    assert!(artifacts_for_path(&folder, "Inbox/b.zip").is_empty());
    assert_eq!(remote_entries(&folder).len(), 1);
    assert_eq!(observations(&folder).len(), 1);

    let forced = syncer_at(&folder, &transport, utc("2026-10-16T17:00:00Z"))
        .sync_with_options(&SyncOptions::default().with_force(true))
        .expect("forced sync");
    assert_eq!(forced.fetched, 2);
    assert_eq!(forced.paths[1].new, vec!["b.zip"]);
    assert_eq!(forced.paths[1].changed, vec!["a.zip"]);
    assert_eq!(forced.metadata_changed, 1);
    assert_eq!(forced.created, 1);
    assert_eq!(transport.download_calls().len(), 3);
    assert_eq!(blob_count(&folder), 2);
    assert_eq!(
        observation_kinds(&folder),
        vec!["created", "created", "metadata_changed"]
    );
    assert_eq!(artifact(&folder, "Inbox/b.zip").status, "present");
}

#[test]
fn convenience_constructors_resolve_passwords_without_network_and_report_serde_roundtrips() {
    let dir = tempdir().expect("tempdir");
    let source_root = dir.path().join("source");
    write_source(
        &source_root,
        "Inbox/doc.zip",
        b"zip",
        utc("2026-10-16T14:37:00Z"),
    );
    fs::create_dir_all(source_root.join("Inbox/Drafts")).expect("create drafts dir");
    let mut data = config(source_root.to_str().expect("source path"), false);
    data["source"]["password_env"] = json!("MIRKO_SYNC_TEST_PASSWORD");
    let folder = MeetingFolder::create(dir.path().join("SA3-130"), data).expect("folder");

    let missing = Syncer::from_config_with_env(&folder, |_| None).expect_err("missing password");
    assert!(matches!(missing, SyncError::Transport(_)));

    let syncer = Syncer::from_config_with_env(&folder, |name| {
        (name == "MIRKO_SYNC_TEST_PASSWORD").then(|| "secret-value".to_owned())
    })
    .expect("construct local transport")
    .with_now(utc("2026-10-16T15:00:00Z"));
    assert_eq!(syncer.endpoint_id(), folder.config().source.endpoint_id());
    assert_eq!(syncer.source_kind(), "local");
    let report = syncer.sync().expect("sync via convenience constructor");
    assert_eq!(report.fetched, 1);
    assert_eq!(artifact(&folder, "Inbox/doc.zip").status, "present");

    // Remote source construction performs no network I/O.
    let remote_source = SourceSettings {
        kind: "remote".to_owned(),
        protocol: "ftp".to_owned(),
        host: "archive.example.test".to_owned(),
        port: None,
        base_path: "/SA3".to_owned(),
        username: Some("operator".to_owned()),
        password: None,
        password_env: Some("MIRKO_REMOTE_TEST_PASSWORD".to_owned()),
        tls: "none".to_owned(),
    };
    let remote = Syncer::from_source_with_env(&folder, &remote_source, |name| {
        (name == "MIRKO_REMOTE_TEST_PASSWORD").then(|| "secret".to_owned())
    })
    .expect("construct remote transport without connecting");
    assert_eq!(remote.endpoint_id(), "ftp://archive.example.test:21/SA3");
    assert_eq!(remote.source_kind(), "remote");
    let remote_missing =
        Syncer::from_source_with_env(&folder, &remote_source, |_| None).expect_err("missing env");
    assert!(matches!(remote_missing, SyncError::Transport(_)));

    let serialized = serde_json::to_string(&report).expect("serialize report");
    let parsed: SyncReport = serde_json::from_str(&serialized).expect("deserialize report");
    assert_eq!(parsed, report);
    let value: Value = serde_json::from_str(&serialized).expect("report json");
    assert_eq!(value["health"], "ok");
    assert_eq!(value["fetched"], 1);
    assert_eq!(value["counts"]["created"], 1);
    assert_eq!(value["counts"]["observations"], 1);
    assert_eq!(value["paths"][1]["new"][0], "doc.zip");
    assert_eq!(report.fetched(), 1);
    assert_eq!(report.deferred(), 0);
    assert_eq!(report.failures(), &[]);
}

#[test]
fn sync_once_with_options_and_empty_explicit_paths() {
    let dir = tempdir().expect("tempdir");
    let folder = make_folder(dir.path(), "/fake/source", false);
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = FakeTransport::new(&endpoint_id);
    transport.add_file("Inbox/a.zip", b"zip", "2026-10-16T14:37:00");

    let report = sync_once_with_options(&folder, &transport, &SyncOptions::for_paths(["Inbox"]))
        .expect("sync explicit path");
    assert_eq!(path_names(&report), vec!["Inbox"]);
    assert_eq!(report.fetched, 1);

    let empty = sync_once_with_options(
        &folder,
        &transport,
        &SyncOptions {
            paths: Some(Vec::new()),
            ..SyncOptions::default()
        },
    )
    .expect("empty explicit paths");
    assert!(empty.paths.is_empty());
    assert_eq!(empty.health, SyncHealth::Ok);
    assert_eq!(empty.fetched, 0);
}
