//! Stats portal fetch client, pagination and snapshot/import helpers (P4-05).
//!
//! Raw portal snapshots are immutable: `meetings.json` and `part_<Id>.json`
//! are written atomically into the raw snapshot directory and the exact file
//! bytes are stored in the canonical `snapshot` table (`kind = "meetings"`,
//! `key = "meetings"` for the meeting list; `kind = "participants"`,
//! `key = "<meeting id>"` for each participant file). Every attempt appends a
//! `fetch_log` row when a database connection/path is supplied. Repeated
//! identical bodies deduplicate on `(kind, key, sha256)` through P4-02's
//! [`crate::snapshots::store_snapshot`].
//!
//! The portal login/session flow mirrors `gpp_stats/fetch/client.py`:
//! fixed endpoints and headers, login accepting HTTP 200/302 with a
//! `.DOTNETNUKE` cookie, JSON POST with three attempts and exponential
//! backoff, no redirects and bounded response bodies. Credentials are supplied
//! through [`client::PortalCredentials`] from explicit values,
//! `GPPSTATS_USER`/`GPPSTATS_PASSWORD` or a config-referenced secret file.
//! There is no keyring fallback (SPEC §7 limits secrets to environment or
//! config-referenced files).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::settings::StatsPaths;
use crate::snapshots::{record_fetch_log, SnapshotError, SnapshotStore};

pub mod client;
pub mod import;
pub mod meetings;
pub mod participants;

pub use client::{
    is_retryable_status, PortalClient, PortalCredentials, PortalHttp, PortalHttpError,
    PortalHttpResponse, PortalSleeper, PortalTransport, SystemSleeper, UreqPortalHttp,
    DEFAULT_DELAY, DEFAULT_LOGIN_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_POST_TIMEOUT,
    DEFAULT_RETRIES, ENV_PASSWORD, ENV_USER, URL_LOGIN, URL_MEETINGS, URL_PARTICIPANTS, USER_AGENT,
};
pub use import::{import_legacy_raw_dir, ImportReport};
pub use meetings::{
    fetch_meetings, fetch_meetings_with_connection, meetings_body, normalize_portal_datetime,
    MeetingsFetchOptions, MeetingsFetchReport, DEFAULT_END, DEFAULT_START, MEETINGS_MAX_PAGES,
    MEETINGS_PAGE_SIZE,
};
pub use participants::{
    fetch_participants, fetch_participants_with_connection, participants_body, wanted,
    ParticipantsFetchOptions, ParticipantsFetchReport, GROUP_MARKERS, PARTICIPANTS_MAX_PAGES,
    PARTICIPANTS_PAGE_SIZE,
};

/// Maximum raw JSON file size accepted when reading/writing raw cache files.
pub const MAX_RAW_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Typed errors from portal fetch, raw-cache persistence and legacy import.
#[derive(Debug, Error)]
pub enum FetchError {
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),

    #[error(transparent)]
    Fs(#[from] glue_core::fs::FsError),

    #[error("portal credentials error: {0}")]
    Credentials(String),

    #[error("portal transport error for {url}: {message}")]
    Transport {
        url: String,
        message: String,
        retryable: bool,
    },

    #[error("portal response from {url} exceeds the limit of {limit} bytes")]
    ResponseTooLarge { url: String, limit: usize },

    #[error("portal response from {url} is not valid UTF-8: {message}")]
    InvalidResponseEncoding { url: String, message: String },

    #[error("portal request to {url} returned HTTP {status}")]
    HttpStatus { url: String, status: u16 },

    #[error("portal login failed: HTTP {status}")]
    LoginFailed { status: u16 },

    #[error("portal login returned no .DOTNETNUKE cookie")]
    MissingLoginCookie,

    #[error("portal response from {url} is not valid JSON: {message}")]
    InvalidJson { url: String, message: String },

    #[error("portal response from {url} has unexpected shape: {message}")]
    InvalidPortalData { url: String, message: String },

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("malformed JSON in {path}: {message}")]
    MalformedJson { path: PathBuf, message: String },

    #[error("missing raw file {path}")]
    MissingRawFile { path: PathBuf },

    #[error("invalid meeting id {id:?}")]
    InvalidMeetingId { id: String },

    #[error("raw path is not a directory: {path}")]
    NotDirectory { path: PathBuf },
}

impl FetchError {
    pub(crate) fn from_http_error(url: &str, error: client::PortalHttpError) -> Self {
        match error {
            client::PortalHttpError::Transport {
                url: error_url,
                message,
                retryable,
            } => FetchError::Transport {
                url: if error_url.is_empty() {
                    url.to_owned()
                } else {
                    error_url
                },
                message,
                retryable,
            },
            client::PortalHttpError::ResponseTooLarge {
                url: error_url,
                limit,
            } => FetchError::ResponseTooLarge {
                url: if error_url.is_empty() {
                    url.to_owned()
                } else {
                    error_url
                },
                limit,
            },
            client::PortalHttpError::InvalidUtf8 {
                url: error_url,
                message,
            } => FetchError::InvalidResponseEncoding {
                url: if error_url.is_empty() {
                    url.to_owned()
                } else {
                    error_url
                },
                message,
            },
        }
    }
}

pub(crate) fn utc_now_rfc3339() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, now.subsec_nanos())
        .map(|timestamp| timestamp.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

pub(crate) fn record_error_fetch_log(
    conn: Option<&Connection>,
    kind: &str,
    key: &str,
    error: &FetchError,
) {
    if let Some(conn) = conn {
        let fetched_at = utc_now_rfc3339();
        let _ = record_fetch_log(
            conn,
            kind,
            key,
            "error",
            &fetched_at,
            Some(&error.to_string()),
        );
    }
}

/// Convenience path-level service combining a portal client, raw directory
/// and canonical Stats database for snapshot/fetch-log persistence.
///
/// The service does not log in implicitly; call [`PortalFetchService::login`]
/// once (or use [`PortalFetchService::fetch_all`], which logs in first).
pub struct PortalFetchService<C: PortalTransport> {
    client: C,
    raw_dir: PathBuf,
    store: Option<SnapshotStore>,
}

impl<C: PortalTransport> PortalFetchService<C> {
    /// Create a service backed by a canonical database path. Opening the store
    /// creates parent directories and applies the Stats schema.
    pub fn new(
        client: C,
        raw_dir: impl Into<PathBuf>,
        database_path: impl Into<PathBuf>,
    ) -> Result<Self, FetchError> {
        let store = SnapshotStore::open(database_path)?;
        Ok(Self {
            client,
            raw_dir: raw_dir.into(),
            store: Some(store),
        })
    }

    /// Create a service from resolved [`StatsPaths`].
    pub fn from_paths(client: C, paths: &StatsPaths) -> Result<Self, FetchError> {
        Self::new(client, &paths.snapshots_dir, &paths.database_path)
    }

    /// Create a service without database snapshot/fetch-log persistence.
    pub fn without_database(client: C, raw_dir: impl Into<PathBuf>) -> Self {
        Self {
            client,
            raw_dir: raw_dir.into(),
            store: None,
        }
    }

    /// Borrow the underlying portal client.
    pub fn client(&self) -> &C {
        &self.client
    }

    /// Mutably borrow the underlying portal client.
    pub fn client_mut(&mut self) -> &mut C {
        &mut self.client
    }

    /// Raw snapshot directory.
    pub fn raw_dir(&self) -> &Path {
        &self.raw_dir
    }

    /// Authenticate the portal session.
    pub fn login(&mut self) -> Result<(), FetchError> {
        self.client.login()
    }

    /// Fetch meetings and persist raw file plus snapshot/fetch log.
    pub fn fetch_meetings(
        &mut self,
        options: &MeetingsFetchOptions,
    ) -> Result<MeetingsFetchReport, FetchError> {
        match &self.store {
            Some(store) => {
                let conn = store.connect_writable()?;
                fetch_meetings_with_connection(&mut self.client, &conn, &self.raw_dir, options)
            }
            None => fetch_meetings(&mut self.client, &self.raw_dir, options),
        }
    }

    /// Fetch participants and persist raw files plus snapshots/fetch log.
    pub fn fetch_participants(
        &mut self,
        options: &ParticipantsFetchOptions,
    ) -> Result<ParticipantsFetchReport, FetchError> {
        match &self.store {
            Some(store) => {
                let conn = store.connect_writable()?;
                fetch_participants_with_connection(&mut self.client, &conn, &self.raw_dir, options)
            }
            None => fetch_participants(&mut self.client, &self.raw_dir, options),
        }
    }

    /// Log in once, then fetch meetings and participants in legacy order.
    pub fn fetch_all(
        &mut self,
        meetings_options: &MeetingsFetchOptions,
        participants_options: &ParticipantsFetchOptions,
    ) -> Result<(MeetingsFetchReport, ParticipantsFetchReport), FetchError> {
        self.login()?;
        let meetings = self.fetch_meetings(meetings_options)?;
        let participants = self.fetch_participants(participants_options)?;
        Ok((meetings, participants))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RawMeetingSummary {
    pub(crate) pages: usize,
    pub(crate) fetched: usize,
    pub(crate) existing: usize,
    pub(crate) entries: usize,
    pub(crate) merged: usize,
    pub(crate) skipped: usize,
    pub(crate) truncated: bool,
}

pub(crate) fn meeting_notes(summary: &RawMeetingSummary) -> String {
    format!(
        "pages={} fetched={} existing={} entries={} merged={} skipped={} truncated={}",
        summary.pages,
        summary.fetched,
        summary.existing,
        summary.entries,
        summary.merged,
        summary.skipped,
        summary.truncated
    )
}
