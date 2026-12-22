//! Supervisor session models and input validation (S7-03).
//!
//! [`SessionRecord`] is the public shape of a supervisor registry row and
//! deliberately omits credential hashes: hashes live only in the registry's
//! `session_credentials` table, are wrapped by [`CredentialHash`] (redacted
//! `Debug`/`Display`) and are never part of session records, summaries,
//! serialized API payloads or event payloads.
//!
//! # Validation rules
//!
//! * Session ids are `1..=64` ASCII bytes of `[A-Za-z0-9_-]`, starting and
//!   ending with an ASCII alphanumeric character (legacy ids such as
//!   `SA3-130` are valid).
//! * Public slugs are `1..=64` ASCII bytes of lowercase `[a-z0-9-]`, starting
//!   and ending with an alphanumeric character, with no `--` runs. A fixed set
//!   of gateway-reserved names ([`RESERVED_SLUGS`]) is rejected.
//! * Folder, socket and trash paths must be absolute UTF-8 paths without
//!   `.`/`..` components, NUL or control characters, with a file name.
//!   Socket paths are additionally capped at [`MAX_SOCKET_PATH_BYTES`] bytes
//!   (below the Linux `sun_path` limit).
//! * Display names are trimmed, non-empty when provided, bounded to
//!   [`MAX_DISPLAY_NAME_LEN`] characters and free of control characters.
//! * Meeting tags are trimmed, non-empty, deduplicated in input order, at most
//!   [`MAX_MEETING_TAGS`] entries of at most [`MAX_MEETING_TAG_LEN`] characters
//!   and free of control characters. An empty input list for a new session
//!   defaults to `[id]` (legacy Mirko compatibility).
//! * Credential hashes are non-empty printable ASCII strings without
//!   whitespace, bounded to [`MAX_CREDENTIAL_HASH_LEN`] bytes. Validation errors
//!   never echo the rejected value.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum session id length in bytes.
pub const MAX_SESSION_ID_LEN: usize = 64;
/// Maximum readable public slug length in bytes.
pub const MAX_SLUG_LEN: usize = 64;
/// Maximum display-name length in characters.
pub const MAX_DISPLAY_NAME_LEN: usize = 200;
/// Maximum number of accepted meeting tags per session.
pub const MAX_MEETING_TAGS: usize = 64;
/// Maximum meeting tag length in characters.
pub const MAX_MEETING_TAG_LEN: usize = 128;
/// Maximum stored credential hash length in bytes.
pub const MAX_CREDENTIAL_HASH_LEN: usize = 512;
/// Maximum stored process start identifier length in characters.
pub const MAX_PROCESS_START_ID_LEN: usize = 128;
/// Maximum stored `last_error` size in bytes.
pub const MAX_ERROR_BYTES: usize = 2_000;
/// Maximum stored `log_tail` size in bytes.
pub const MAX_LOG_TAIL_BYTES: usize = 8_192;
/// Maximum path length in bytes.
pub const MAX_PATH_BYTES: usize = 4_096;
/// Maximum Unix socket path length in bytes.
pub const MAX_SOCKET_PATH_BYTES: usize = 100;

/// Slugs reserved by the public gateway (S7-13) and internal routes.
pub const RESERVED_SLUGS: &[&str] = &[
    "admin", "api", "assets", "favicon", "health", "healthz", "internal", "login", "logout",
    "metrics", "static",
];

/// Validation errors for supervisor session models.
///
/// Error messages describe what failed without echoing rejected credential
/// material, paths or IDs beyond a bounded field name.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelError {
    #[error("invalid session id: {0}")]
    InvalidSessionId(String),

    #[error("invalid session slug: {0}")]
    InvalidSlug(String),

    #[error("session slug {0:?} is reserved")]
    ReservedSlug(String),

    #[error("invalid {field}: {reason}")]
    InvalidPath { field: &'static str, reason: String },

    #[error("invalid display name: {0}")]
    InvalidDisplayName(String),

    #[error("invalid meeting tags: {0}")]
    InvalidMeetingTags(String),

    #[error("invalid credential hash: {0}")]
    InvalidCredentialHash(String),

    #[error("invalid process start id: {0}")]
    InvalidProcessStartId(String),

    #[error("invalid process id: {0}")]
    InvalidPid(i64),
}

/// Lifecycle state persisted for a supervisor session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Stopped,
    Starting,
    Running,
    Failed,
    Trashed,
}

impl SessionState {
    /// Stable lowercase database and API representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Failed => "failed",
            Self::Trashed => "trashed",
        }
    }

    /// True for states that should accept public gateway traffic.
    pub const fn is_routable(self) -> bool {
        matches!(self, Self::Starting | Self::Running)
    }

    /// True for the trashed state.
    pub const fn is_trashed(self) -> bool {
        matches!(self, Self::Trashed)
    }
}

impl fmt::Display for SessionState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SessionState {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "stopped" => Ok(Self::Stopped),
            "starting" => Ok(Self::Starting),
            "running" => Ok(Self::Running),
            "failed" => Ok(Self::Failed),
            "trashed" => Ok(Self::Trashed),
            other => Err(format!("unknown session state {other:?}")),
        }
    }
}

/// Operator-desired lifecycle state for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Running,
    Stopped,
}

impl DesiredState {
    /// Stable lowercase database and API representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
        }
    }
}

impl fmt::Display for DesiredState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for DesiredState {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "running" => Ok(Self::Running),
            "stopped" => Ok(Self::Stopped),
            other => Err(format!("unknown desired state {other:?}")),
        }
    }
}

/// An opaque credential hash stored only in the supervisor registry.
///
/// `Debug` and `Display` are redacted. Callers that verify a credential
/// (S7-04) use [`CredentialHash::as_str`] and must not log the result.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CredentialHash(String);

impl CredentialHash {
    /// Validates and wraps a stored credential hash string.
    pub fn new(raw: impl Into<String>) -> Result<Self, ModelError> {
        let raw = raw.into();
        validate_credential_hash(&raw)?;
        Ok(Self(raw))
    }

    /// Exposes the hash string for storage or verification.
    ///
    /// Never include this value in events, logs, errors or API responses.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the wrapper and returns the hash string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for CredentialHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("CredentialHash")
            .field(&"<redacted>")
            .finish()
    }
}

impl fmt::Display for CredentialHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialHash(<redacted>)")
    }
}

/// Input for creating a new supervisor session.
///
/// `id`, `slug`, `folder_path` and `meeting_tags` are immutable after
/// creation. `display_name` is editable via the registry display cache;
/// credentials are stored only in the registry's credential table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSession {
    pub id: String,
    pub slug: String,
    pub folder_path: PathBuf,
    pub socket_path: PathBuf,
    pub display_name: Option<String>,
    pub meeting_tags: Vec<String>,
    pub credential_hash: Option<CredentialHash>,
}

/// Alias for session creation input.
pub type SessionInput = NewSession;

impl NewSession {
    /// Creates input with the required immutable identity fields.
    pub fn new(
        id: impl Into<String>,
        slug: impl Into<String>,
        folder_path: impl Into<PathBuf>,
        socket_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            slug: slug.into(),
            folder_path: folder_path.into(),
            socket_path: socket_path.into(),
            display_name: None,
            meeting_tags: Vec::new(),
            credential_hash: None,
        }
    }

    /// Sets the editable display name cache.
    pub fn with_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }

    /// Sets the accepted meeting tags (empty defaults to `[id]` on validate).
    pub fn with_meeting_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.meeting_tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Attaches a validated initial credential hash.
    pub fn with_credential_hash(mut self, credential_hash: CredentialHash) -> Self {
        self.credential_hash = Some(credential_hash);
        self
    }

    /// Validates and normalizes this input for persistence.
    pub fn validate(&self) -> Result<ValidatedNewSession, ModelError> {
        validate_session_id(&self.id)?;
        validate_slug(&self.slug)?;
        validate_absolute_path("folder_path", &self.folder_path)?;
        validate_socket_path(&self.socket_path)?;
        let display_name = normalize_display_name(self.display_name.as_deref())?;
        let mut meeting_tags = normalize_meeting_tags(&self.meeting_tags)?;
        if meeting_tags.is_empty() {
            meeting_tags.push(self.id.clone());
        }
        Ok(ValidatedNewSession {
            id: self.id.clone(),
            slug: self.slug.clone(),
            folder_path: self.folder_path.clone(),
            socket_path: self.socket_path.clone(),
            display_name,
            meeting_tags,
            credential_hash: self.credential_hash.clone(),
        })
    }
}

/// Normalized session creation input returned by [`NewSession::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedNewSession {
    pub id: String,
    pub slug: String,
    pub folder_path: PathBuf,
    pub socket_path: PathBuf,
    pub display_name: Option<String>,
    pub meeting_tags: Vec<String>,
    pub credential_hash: Option<CredentialHash>,
}

/// Complete public supervisor session row (never includes a credential hash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub slug: String,
    pub folder_path: PathBuf,
    pub socket_path: PathBuf,
    pub state: SessionState,
    pub desired_state: DesiredState,
    pub pid: Option<i64>,
    pub process_start_id: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub last_health_at: Option<DateTime<Utc>>,
    pub last_exit_code: Option<i32>,
    pub last_error: Option<String>,
    pub log_tail: Option<String>,
    pub restart_count: i64,
    pub next_restart_at: Option<DateTime<Utc>>,
    pub display_name: Option<String>,
    pub meeting_tags: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub trashed_at: Option<DateTime<Utc>>,
    pub trash_path: Option<PathBuf>,
}

impl SessionRecord {
    /// True when this row is in the trashed state.
    pub fn is_trashed(&self) -> bool {
        self.state.is_trashed()
    }

    /// True when the public gateway should route this session.
    pub fn is_routable(&self) -> bool {
        self.state.is_routable() && self.trashed_at.is_none() && self.trash_path.is_none()
    }

    /// Builds the compact list/admin summary for this row.
    pub fn summary(&self) -> SessionSummary {
        SessionSummary::from(self)
    }
}

/// Compact session list model for the Hub admin UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub slug: String,
    pub display_name: Option<String>,
    pub meeting_tags: Vec<String>,
    pub state: SessionState,
    pub desired_state: DesiredState,
    pub pid: Option<i64>,
    pub restart_count: i64,
    pub last_error: Option<String>,
    pub trashed: bool,
    pub trashed_at: Option<DateTime<Utc>>,
    pub trash_path: Option<PathBuf>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SessionSummary {
    /// Public path prefix served by the gateway for this session.
    pub fn public_path(&self) -> String {
        format!("/{}/", self.slug)
    }
}

impl From<&SessionRecord> for SessionSummary {
    fn from(record: &SessionRecord) -> Self {
        Self {
            id: record.id.clone(),
            slug: record.slug.clone(),
            display_name: record.display_name.clone(),
            meeting_tags: record.meeting_tags.clone(),
            state: record.state,
            desired_state: record.desired_state,
            pid: record.pid,
            restart_count: record.restart_count,
            last_error: record.last_error.clone(),
            trashed: record.is_trashed(),
            trashed_at: record.trashed_at,
            trash_path: record.trash_path.clone(),
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

impl From<SessionRecord> for SessionSummary {
    fn from(record: SessionRecord) -> Self {
        Self::from(&record)
    }
}

/// Validates a session id: `[A-Za-z0-9_-]`, length 1..=64, alphanumeric ends.
pub fn validate_session_id(id: &str) -> Result<(), ModelError> {
    if id.is_empty() || id.len() > MAX_SESSION_ID_LEN {
        return Err(ModelError::InvalidSessionId(format!(
            "length must be between 1 and {MAX_SESSION_ID_LEN} bytes"
        )));
    }
    let bytes = id.as_bytes();
    let valid = bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_');
    let alnum_ends = bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric);
    if !valid || !alnum_ends {
        return Err(ModelError::InvalidSessionId(
            "must use ASCII letters, digits, '-' or '_' and start/end alphanumeric".to_owned(),
        ));
    }
    Ok(())
}

/// Validates a public slug: lowercase `[a-z0-9-]`, 1..=64 bytes, no `--`,
/// alphanumeric ends and not in [`RESERVED_SLUGS`].
pub fn validate_slug(slug: &str) -> Result<(), ModelError> {
    if slug.is_empty() || slug.len() > MAX_SLUG_LEN {
        return Err(ModelError::InvalidSlug(format!(
            "length must be between 1 and {MAX_SLUG_LEN} bytes"
        )));
    }
    let bytes = slug.as_bytes();
    let valid = bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-');
    let alnum_ends = bytes
        .first()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes
            .last()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    if !valid || !alnum_ends || slug.contains("--") {
        return Err(ModelError::InvalidSlug(
            "must use lowercase ASCII letters, digits or single '-' separators and start/end alphanumeric"
                .to_owned(),
        ));
    }
    if RESERVED_SLUGS.contains(&slug) {
        return Err(ModelError::ReservedSlug(slug.to_owned()));
    }
    Ok(())
}

/// Validates and returns the database string for an absolute, normalized path.
pub fn validate_path_text(field: &'static str, path: &Path) -> Result<String, ModelError> {
    let invalid = |reason: &str| ModelError::InvalidPath {
        field,
        reason: reason.to_owned(),
    };
    let text = path
        .to_str()
        .ok_or_else(|| invalid("must be valid UTF-8"))?;
    if text.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if text.len() > MAX_PATH_BYTES {
        return Err(invalid("exceeds maximum path length"));
    }
    if !path.is_absolute() {
        return Err(invalid("must be absolute"));
    }
    if text.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(invalid("must not contain NUL or control characters"));
    }
    if path.file_name().is_none() {
        return Err(invalid("must end with a file or directory name"));
    }
    if text
        .split(std::path::MAIN_SEPARATOR)
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(invalid("must not contain '.' or '..' path segments"));
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(_) => has_normal = true,
            Component::ParentDir => return Err(invalid("must not contain parent traversal")),
            Component::CurDir => return Err(invalid("must not contain '.' components")),
            Component::Prefix(_) => return Err(invalid("must not contain a path prefix")),
        }
    }
    if !has_normal {
        return Err(invalid("must contain a name below the root"));
    }
    Ok(text.to_owned())
}

/// Validates an absolute, traversal-free path.
pub fn validate_absolute_path(field: &'static str, path: &Path) -> Result<(), ModelError> {
    validate_path_text(field, path).map(|_| ())
}

/// Validates an absolute Unix socket path and its byte-length bound.
pub fn validate_socket_path(path: &Path) -> Result<(), ModelError> {
    let text = validate_path_text("socket_path", path)?;
    if text.len() > MAX_SOCKET_PATH_BYTES {
        return Err(ModelError::InvalidPath {
            field: "socket_path",
            reason: format!("exceeds {MAX_SOCKET_PATH_BYTES} byte Unix socket path limit"),
        });
    }
    Ok(())
}

/// Validates that `folder` is an absolute, lexically contained path under
/// `root` (for the supervisor session root check performed by S7-08).
pub fn validate_folder_under(root: &Path, folder: &Path) -> Result<(), ModelError> {
    validate_path_text("root", root)?;
    validate_path_text("folder_path", folder)?;
    let contained =
        glue_core::paths::ensure_under(root, folder).map_err(|error| ModelError::InvalidPath {
            field: "folder_path",
            reason: error.to_string(),
        })?;
    if contained == root {
        return Err(ModelError::InvalidPath {
            field: "folder_path",
            reason: "must be below the sessions root".to_owned(),
        });
    }
    Ok(())
}

/// Normalizes a display name: trims whitespace, rejects empty/control/oversize.
pub fn normalize_display_name(input: Option<&str>) -> Result<Option<String>, ModelError> {
    let Some(raw) = input else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ModelError::InvalidDisplayName(
            "must not be empty when provided".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_DISPLAY_NAME_LEN {
        return Err(ModelError::InvalidDisplayName(format!(
            "must be at most {MAX_DISPLAY_NAME_LEN} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ModelError::InvalidDisplayName(
            "must not contain control characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Normalizes accepted meeting tags, preserving order and deduplicating.
pub fn normalize_meeting_tags(tags: &[String]) -> Result<Vec<String>, ModelError> {
    if tags.len() > MAX_MEETING_TAGS {
        return Err(ModelError::InvalidMeetingTags(format!(
            "at most {MAX_MEETING_TAGS} tags are allowed"
        )));
    }
    let mut normalized = Vec::with_capacity(tags.len());
    for raw in tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ModelError::InvalidMeetingTags(
                "tags must not be empty".to_owned(),
            ));
        }
        if trimmed.chars().count() > MAX_MEETING_TAG_LEN {
            return Err(ModelError::InvalidMeetingTags(format!(
                "tags must be at most {MAX_MEETING_TAG_LEN} characters"
            )));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(ModelError::InvalidMeetingTags(
                "tags must not contain control characters".to_owned(),
            ));
        }
        let tag = trimmed.to_owned();
        if !normalized.contains(&tag) {
            normalized.push(tag);
        }
    }
    Ok(normalized)
}

/// Validates a credential hash without echoing its value in errors.
pub fn validate_credential_hash(raw: &str) -> Result<(), ModelError> {
    if raw.is_empty() {
        return Err(ModelError::InvalidCredentialHash(
            "must not be empty".to_owned(),
        ));
    }
    if raw.len() > MAX_CREDENTIAL_HASH_LEN {
        return Err(ModelError::InvalidCredentialHash(format!(
            "must be at most {MAX_CREDENTIAL_HASH_LEN} bytes"
        )));
    }
    if !raw
        .bytes()
        .all(|byte| byte.is_ascii_graphic() && !byte.is_ascii_whitespace())
    {
        return Err(ModelError::InvalidCredentialHash(
            "must contain only printable ASCII characters without whitespace".to_owned(),
        ));
    }
    Ok(())
}

/// Normalizes an optional process start identifier (for example `/proc` start
/// time or systemd invocation id).
pub fn validate_process_start_id(raw: Option<&str>) -> Result<Option<String>, ModelError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ModelError::InvalidProcessStartId(
            "must not be empty when provided".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_PROCESS_START_ID_LEN {
        return Err(ModelError::InvalidProcessStartId(format!(
            "must be at most {MAX_PROCESS_START_ID_LEN} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ModelError::InvalidProcessStartId(
            "must not contain control characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Bounds a cached text field to `limit` bytes on a UTF-8 boundary and strips
/// NUL characters.
pub fn bound_text(raw: &str, limit: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(limit));
    for ch in raw.chars() {
        if ch == '\0' {
            continue;
        }
        if cleaned.len() + ch.len_utf8() > limit {
            break;
        }
        cleaned.push(ch);
    }
    cleaned
}
