//! SA3 meeting archive listing, in-memory cache/fallback and selection (S5-02).
//!
//! The legacy SA3 Document Manager listed the configured base directory over
//! FTP (`nlst`), parsed `TSGS3_<number>...` folder names, sorted newest meeting
//! number first and cached the list for later calls. This module keeps that
//! behavior behind an injectable [`MeetingListingSource`] so production code
//! uses the shared `glue-3gpp` transport while tests use an offline fake.
//!
//! [`MeetingArchive`] owns the resolved [`Sa3Settings`], the listing source and
//! an in-memory cache guarded by a mutex, so it can be shared across requests
//! (`&self` methods). Selection resolves bare identifiers against the current
//! cache only; it never performs a network listing. Callers that want the
//! remote archive populated before selecting should call
//! [`MeetingArchive::list_meetings`] or [`MeetingArchive::refresh_meetings`]
//! first.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use glue_3gpp::transport::{
    NativeTransport, RemoteEntry, RemoteTransport, TransportConfig, TransportEndpoint,
    TransportError,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{normalize_meeting_identifier, Sa3Settings};
use crate::model::{Sa3Error, Sa3Meeting};

/// Errors produced by SA3 meeting archive operations.
#[derive(Debug, Error)]
pub enum MeetingsError {
    /// The remote listing could not be fetched from the transport.
    #[error("failed to list SA3 meetings: {0}")]
    Transport(#[from] TransportError),

    /// The remote listing succeeded but contained no matching `TSGS3_` meeting
    /// folders (legacy treated this as an error and fell back to the cache).
    #[error("no TSGS3 meetings found at {base_path}")]
    NoMeetings { base_path: String },

    /// Meeting identifier validation or path derivation failed.
    #[error(transparent)]
    Sa3(#[from] Sa3Error),
}

/// Injectable directory listing source used by [`MeetingArchive`].
///
/// Production code normally uses [`RemoteTransportSource`] (or
/// [`MeetingArchive::from_settings`]); tests implement this trait directly
/// with an in-memory fake and never touch the network.
pub trait MeetingListingSource: Send + Sync {
    /// List entries directly inside `remote_dir`.
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError>;
}

/// Adapter exposing a shared [`RemoteTransport`] as a [`MeetingListingSource`].
pub struct RemoteTransportSource {
    transport: Arc<dyn RemoteTransport>,
}

impl RemoteTransportSource {
    /// Wrap an existing remote transport.
    pub fn new(transport: Arc<dyn RemoteTransport>) -> Self {
        Self { transport }
    }

    /// Build a native anonymous FTP transport from SA3 settings. Construction
    /// validates configuration only; no connection is opened until
    /// [`MeetingListingSource::list_dir`] is called.
    pub fn from_settings(settings: &Sa3Settings) -> Result<Self, MeetingsError> {
        let transport = transport_from_settings(settings)?;
        Ok(Self::new(Arc::new(transport)))
    }
}

impl MeetingListingSource for RemoteTransportSource {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.transport.list_dir(remote_dir)
    }
}

/// Construct the native FTP transport described by `settings`.
///
/// Uses the configured host, port and timeout with anonymous login (matching
/// the legacy `ftplib.FTP().login()` behavior) and does not connect until a
/// transport operation is invoked.
pub fn transport_from_settings(settings: &Sa3Settings) -> Result<NativeTransport, MeetingsError> {
    let endpoint = TransportEndpoint::Ftp {
        host: settings.ftp_server.clone(),
        port: settings.ftp_port,
        tls: false,
    };
    let mut config = TransportConfig::new(endpoint);
    config.timeout = settings.timeout();
    Ok(NativeTransport::new(config)?)
}

/// A meeting selection with derived archive paths and cached-index filename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedMeeting {
    /// Selected meeting folder and its derived docs paths/URL.
    pub meeting: Sa3Meeting,
    /// Local cached workbook filename (`meeting_index_<name>.xlsx`).
    pub index_filename: String,
}

#[derive(Debug, Default)]
struct ArchiveState {
    cached: Vec<Sa3Meeting>,
    last_error: Option<String>,
}

/// SA3 meeting archive client with in-memory listing cache and fallback.
///
/// All methods take `&self`; internal state is synchronized with a mutex so an
/// archive can be shared behind an `Arc` in a role process.
pub struct MeetingArchive {
    settings: Sa3Settings,
    source: Arc<dyn MeetingListingSource>,
    state: Mutex<ArchiveState>,
}

impl MeetingArchive {
    /// Build an archive from settings and an injectable listing source.
    pub fn new(settings: Sa3Settings, source: Arc<dyn MeetingListingSource>) -> Self {
        Self {
            settings,
            source,
            state: Mutex::new(ArchiveState::default()),
        }
    }

    /// Build an archive backed by the native FTP transport from `settings`.
    /// No connection is opened by this constructor.
    pub fn from_settings(settings: Sa3Settings) -> Result<Self, MeetingsError> {
        let source = Arc::new(RemoteTransportSource::from_settings(&settings)?);
        Ok(Self::new(settings, source))
    }

    /// Resolved SA3 settings used for listing and path derivation.
    pub fn settings(&self) -> &Sa3Settings {
        &self.settings
    }

    /// Return the cached meeting list (possibly empty) without contacting the
    /// remote archive.
    pub fn cached_meetings(&self) -> Vec<Sa3Meeting> {
        self.lock_state().cached.clone()
    }

    /// Most recent listing failure message, if any.
    ///
    /// Set whenever a remote listing fails (transport error or an empty
    /// `TSGS3_` result), including when the failure is masked by a cache
    /// fallback. Cleared when a remote listing succeeds. A cache hit from
    /// [`MeetingArchive::list_meetings`] leaves it untouched so callers can
    /// still observe the earlier fallback warning.
    pub fn last_error(&self) -> Option<String> {
        self.lock_state().last_error.clone()
    }

    /// Clear the recorded last listing error.
    pub fn clear_last_error(&self) {
        self.lock_state().last_error = None;
    }

    /// List available SA3 meetings.
    ///
    /// Legacy semantics: when `use_cache` is true and the cache is non-empty,
    /// return the cached list without contacting the source. Otherwise list
    /// `settings.base_path`, parse `TSGS3_` folders, replace the cache with the
    /// full parsed list and return the first `limit` meetings (`limit == 0`
    /// means all).
    ///
    /// On a transport error or an empty parsed listing, the cache is left
    /// untouched and the error is recorded in [`MeetingArchive::last_error`]:
    /// if the cache is non-empty the cached list (limited by `limit`) is
    /// returned instead; otherwise the error is returned.
    pub fn list_meetings(
        &self,
        use_cache: bool,
        limit: usize,
    ) -> Result<Vec<Sa3Meeting>, MeetingsError> {
        if use_cache {
            let cached = self.cached_meetings();
            if !cached.is_empty() {
                return Ok(apply_limit(cached, limit));
            }
        }
        self.fetch_remote(limit)
    }

    /// Bypass the cache and refresh the meeting list from the remote archive.
    ///
    /// A successful refresh replaces the cache and clears `last_error`. A
    /// failed refresh records the error and falls back to a non-empty cache
    /// exactly like [`MeetingArchive::list_meetings`].
    pub fn refresh_meetings(&self, limit: usize) -> Result<Vec<Sa3Meeting>, MeetingsError> {
        self.list_meetings(false, limit)
    }

    /// Select a meeting by full folder name (`TSGS3_...`) or bare identifier.
    ///
    /// The identifier is trimmed and validated with
    /// [`normalize_meeting_identifier`]. Full names starting with `TSGS3_` are
    /// used verbatim. Any other identifier is resolved against the cached
    /// meeting list with the legacy substring rule: the first cached meeting
    /// (in cached, newest-first order) containing `TSGS3_<identifier>` wins;
    /// if none matches, `TSGS3_<identifier>` is fabricated. Selection never
    /// contacts the remote archive.
    pub fn select_meeting(&self, identifier: &str) -> Result<SelectedMeeting, MeetingsError> {
        let normalized = normalize_meeting_identifier(identifier)?;
        let meeting = if normalized.starts_with("TSGS3_") {
            build_meeting(&self.settings, &normalized)?
        } else {
            let needle = format!("TSGS3_{normalized}");
            let cached_match = self
                .cached_meetings()
                .into_iter()
                .find(|meeting| meeting.name.contains(&needle));
            match cached_match {
                Some(meeting) => meeting,
                None => build_meeting(&self.settings, &needle)?,
            }
        };
        let index_filename = self.settings.meeting_index_filename(&meeting.name)?;
        Ok(SelectedMeeting {
            meeting,
            index_filename,
        })
    }

    fn fetch_remote(&self, limit: usize) -> Result<Vec<Sa3Meeting>, MeetingsError> {
        let entries = match self.source.list_dir(&self.settings.base_path) {
            Ok(entries) => entries,
            Err(error) => {
                return self.record_failure_or_fallback(MeetingsError::Transport(error), limit)
            }
        };
        let meetings = parse_meeting_entries(&entries, &self.settings);
        if meetings.is_empty() {
            let error = MeetingsError::NoMeetings {
                base_path: self.settings.base_path.clone(),
            };
            return self.record_failure_or_fallback(error, limit);
        }

        let mut state = self.lock_state();
        state.cached = meetings.clone();
        state.last_error = None;
        drop(state);
        Ok(apply_limit(meetings, limit))
    }

    fn record_failure_or_fallback(
        &self,
        error: MeetingsError,
        limit: usize,
    ) -> Result<Vec<Sa3Meeting>, MeetingsError> {
        let mut state = self.lock_state();
        state.last_error = Some(error.to_string());
        if state.cached.is_empty() {
            return Err(error);
        }
        Ok(apply_limit(state.cached.clone(), limit))
    }

    fn lock_state(&self) -> MutexGuard<'_, ArchiveState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Parse remote directory entries into SA3 meetings sorted newest-first.
///
/// Pure and network-free. Each entry's basename (after stripping a path
/// prefix and any trailing `/`) must start with `TSGS3_` and contain a
/// `TSGS3_(\d+)` match, matching the legacy `parse_ftp_directory_for_meetings`
/// behavior (including accepting a numeric prefix followed by other suffix
/// text). Non-matching names, missing digits, numbers that overflow `u32` and
/// names that cannot be normalized as a safe path segment are ignored.
/// Non-directory entries are accepted because FTP `NLST` listings are flat,
/// and duplicate folder names are collapsed to one entry.
///
/// Sorting is deterministic: meeting number descending, then folder name
/// ascending as a byte-wise tie-break.
pub fn parse_meeting_entries(entries: &[RemoteEntry], settings: &Sa3Settings) -> Vec<Sa3Meeting> {
    let mut seen = HashSet::new();
    let mut parsed = Vec::new();
    for entry in entries {
        let Some((name, number)) = parse_entry_name(&entry.name) else {
            continue;
        };
        if seen.insert(name.clone()) {
            parsed.push((name, number));
        }
    }
    parsed.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    parsed
        .into_iter()
        .filter_map(|(name, number)| build_meeting_with_number(settings, &name, Some(number)).ok())
        .collect()
}

fn parse_entry_name(raw: &str) -> Option<(String, u32)> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let basename = trimmed.rsplit('/').next()?;
    if !basename.starts_with("TSGS3_") {
        return None;
    }
    let number = meeting_number_from_name(basename)?;
    let name = normalize_meeting_identifier(basename).ok()?;
    Some((name, number))
}

fn meeting_number_from_name(name: &str) -> Option<u32> {
    static MEETING_NUMBER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let regex = MEETING_NUMBER_RE
        .get_or_init(|| Regex::new(r"TSGS3_(\d+)").ok())
        .as_ref()?;
    let captures = regex.captures(name)?;
    captures.get(1)?.as_str().parse::<u32>().ok()
}

fn build_meeting(settings: &Sa3Settings, name: &str) -> Result<Sa3Meeting, MeetingsError> {
    build_meeting_with_number(settings, name, meeting_number_from_name(name))
}

fn build_meeting_with_number(
    settings: &Sa3Settings,
    name: &str,
    number: Option<u32>,
) -> Result<Sa3Meeting, MeetingsError> {
    let docs_ftp_path = settings.meeting_docs_path(name)?;
    let docs_https_url = settings.meeting_docs_https_url(name)?;
    Ok(Sa3Meeting {
        name: name.to_owned(),
        number,
        docs_ftp_path,
        docs_https_url,
    })
}

fn apply_limit(mut meetings: Vec<Sa3Meeting>, limit: usize) -> Vec<Sa3Meeting> {
    if limit > 0 && meetings.len() > limit {
        meetings.truncate(limit);
    }
    meetings
}
