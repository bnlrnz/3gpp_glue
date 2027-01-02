//! Session-side central shared mail consumer (S7-21).
//!
//! Sessions never read the supervisor's central mail database or blob files.
//! [`CentralMailConsumer`] pulls tagged occurrences from a supervisor-side
//! mail API through the [`CentralMailClient`] abstraction, fetches the raw MIME
//! and decoded body blobs, reconstructs [`ParsedMailMessage`] values from the
//! stored central metadata (no MIME re-parsing), and feeds them to the regular
//! session [`MailIngestor`] so every session derives its own mentions,
//! assertions, threads, FTS rows, provisional TDocs and portable blob copies.
//!
//! # Tag matching and compatibility
//!
//! * Accepted tags come from the session's [`SessionPolicy`] (`meeting_tags`).
//!   They are canonicalized exactly like central subject tags (via
//!   [`crate::policy::canonical_meeting_tag`]) before querying the central
//!   occurrence endpoint. Tags that cannot be canonicalized are queried as
//!   trimmed text and simply match nothing.
//! * [`TagMatchMode::FirstDetected`] queries with `first_only=true`: only
//!   messages whose *first* detected subject tag is accepted are selected
//!   (initial compatibility mode). Every detected tag is still indexed
//!   centrally, so a later mode switch can find messages whose accepted tag
//!   appears later in the subject.
//! * [`TagMatchMode::AnyDetected`] queries with `first_only=false`: any
//!   detected accepted tag selects the message. The session's own policy is
//!   passed unchanged to [`MailIngestor`], which indexes every detected tag in
//!   `email.inference.meeting_tags` and applies the same acceptance mode.
//! * Untagged central mail never matches an accepted tag and never enters a
//!   session.
//!
//! # Source selection
//!
//! `MeetingConfig::mail_sources` selects source names:
//!
//! * empty -> all currently enabled sources reported by the client, including
//!   sources added later (the enabled set is resolved on every run);
//! * explicit names -> every name must exist and be enabled, otherwise a
//!   typed [`CentralMailConsumerError::UnknownSource`] or
//!   [`CentralMailConsumerError::DisabledSource`] is returned before any
//!   session data changes.
//!
//! Occurrences outside the selected source set are counted and skipped.
//!
//! # Durable cursors and backfill
//!
//! Cursor state is stored in the session's portable `meeting_meta` table under
//! [`CENTRAL_MAIL_STATE_KEY`] (`mail.central.state`), as a versioned
//! [`CentralMailCursorState`] JSON document containing one occurrence cursor
//! per canonical accepted tag plus the tag-match mode, explicit source
//! selection and a deterministic selection fingerprint.
//!
//! * A new session (no state) starts every tag cursor at `0` and backfills all
//!   historical matching central mail.
//! * Changing the tag-match mode or explicit source selection changes the
//!   fingerprint, resets tag cursors to `0` and backfills from the central
//!   store without rescanning any mailbox.
//! * An empty selection keeps the same fingerprint when the enabled source
//!   set changes, so cursors are preserved; newly enabled sources' new
//!   occurrences have higher central occurrence sequence numbers and flow in
//!   naturally.
//! * Cursor state is persisted after each successfully ingested page (and
//!   finally at the end of the run). If a crash happens after session emails
//!   commit but before the cursor write, replay is at-least-once safe:
//!   [`MailIngestor`] skips already stored `Message-ID`s (or the
//!   `mirko-{sha256}@local` fallback), so no duplicate emails, mentions or FTS
//!   rows are created.
//! * A malformed or unsupported stored state is reported as a warning and
//!   treated as a fresh backfill; replay stays idempotent.
//!
//! # Real client
//!
//! [`UnixCentralMailClient`] is a bounded blocking HTTP/1.1 client over the
//! supervisor's Unix mail socket (`[meetings] supervisor_mail_socket`, falling
//! back to `supervisor_socket` in the web wiring). It supports
//! `Content-Length`, chunked transfer decoding and connection-close bodies,
//! with read/write timeouts, maximum header/line sizes and maximum response
//! sizes. It never uses TCP or DNS and never depends on `glue-web`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::blobs::BlobStore;
use crate::config::ConfigError;
use crate::db::MirkoDbError;
use crate::folder::{MeetingFolder, MeetingFolderError};
use crate::mail::blobs::sha256_hex;
use crate::mail::ingest::{
    advance_mail_notification_baseline, ensure_mail_notification_baseline, MailIngestError,
    MailIngestor, PruneSummary,
};
use crate::mail::source::{MailSourceKind, ParseStatus, ParsedMailMessage};
use crate::mail::sources::{validate_source_name, MailSource, MailSourceError};
use crate::mail::store::{MailOccurrence, TaggedOccurrence};
use crate::policy::{canonical_meeting_tag, SessionPolicy, TagMatchMode};

/// Portable `meeting_meta` key holding the session's central mail cursors.
pub const CENTRAL_MAIL_STATE_KEY: &str = "mail.central.state";
/// Schema version of [`CentralMailCursorState`].
pub const CENTRAL_MAIL_STATE_VERSION: u32 = 1;
/// Default bounded page size for occurrence pulls.
pub const DEFAULT_CONSUME_PAGE_LIMIT: usize = 100;
/// Maximum accepted page size for occurrence pulls.
pub const MAX_CONSUME_PAGE_LIMIT: usize = 500;
/// Default block timeout for one supervisor Unix socket request.
pub const DEFAULT_CENTRAL_CLIENT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default maximum HTTP response body accepted from the supervisor.
pub const DEFAULT_CENTRAL_CLIENT_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum response header bytes accepted by the real client.
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
/// Maximum bytes in one HTTP status/header line.
const MAX_HTTP_LINE_BYTES: usize = 8192;
/// Maximum diagnostic string bytes retained in client errors.
const MAX_CLIENT_ERROR_BYTES: usize = 1024;
/// Maximum diagnostic strings retained in consumer reports.
const MAX_CONSUME_DIAGNOSTICS: usize = 64;
/// Maximum bytes retained per consumer diagnostic string.
const MAX_CONSUME_DIAGNOSTIC_BYTES: usize = 1024;

// ---------------------------------------------------------------------------
// Client abstraction and models
// ---------------------------------------------------------------------------

/// One occurrence page query for the supervisor internal mail API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CentralOccurrenceQuery {
    /// Canonical meeting tag (`SA3#130`).
    pub tag: String,
    /// Return occurrences with sequence strictly greater than this value.
    pub after: i64,
    /// Bounded page size.
    pub limit: usize,
    /// Match only the first detected subject tag (`FirstDetected` mode).
    pub first_only: bool,
    /// Optional source-name filter.
    pub source: Option<String>,
}

/// Response of `GET /internal/v1/meetings/mail/occurrences`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CentralOccurrencePage {
    pub occurrences: Vec<TaggedOccurrence>,
    pub count: usize,
    pub limit: usize,
    pub after: i64,
    pub next_after: i64,
    pub has_more: bool,
}

/// Typed client errors from the supervisor internal mail API.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CentralMailClientError {
    #[error("central mail socket path is empty")]
    InvalidSocket,

    #[error("invalid central mail request: {0}")]
    InvalidRequest(String),

    #[error("failed to connect to central mail socket: {0}")]
    Connect(String),

    #[error("central mail request timed out")]
    Timeout,

    #[error("central mail transport error: {0}")]
    Transport(String),

    #[error("central mail response exceeds {limit} bytes")]
    ResponseTooLarge { limit: usize },

    #[error("invalid central mail response: {0}")]
    Protocol(String),

    #[error("central mail HTTP error {status} ({code}): {message}")]
    Http {
        status: u16,
        code: String,
        message: String,
    },
}

/// Supervisor-mediated central mail API used by the session consumer.
pub trait CentralMailClient: Send + Sync {
    /// Lists all configured central mail sources (enabled and disabled).
    fn list_sources(&self) -> Result<Vec<MailSource>, CentralMailClientError>;

    /// Fetches one bounded page of tagged occurrences.
    fn list_occurrences(
        &self,
        query: &CentralOccurrenceQuery,
    ) -> Result<CentralOccurrencePage, CentralMailClientError>;

    /// Fetches raw MIME bytes for central message `message_seq`.
    fn fetch_raw(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError>;

    /// Fetches decoded plain-text body bytes for central message `message_seq`.
    fn fetch_body(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError>;
}

/// Real bounded blocking HTTP/1.1 client over the supervisor Unix socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixCentralMailClient {
    socket: PathBuf,
    timeout: Duration,
    max_response_bytes: usize,
}

impl UnixCentralMailClient {
    /// Builds a client for `socket` with the default timeout and size bound.
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            timeout: DEFAULT_CENTRAL_CLIENT_TIMEOUT,
            max_response_bytes: DEFAULT_CENTRAL_CLIENT_MAX_RESPONSE_BYTES,
        }
    }

    /// Replaces the per-request read/write timeout. Zero is ignored.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.timeout = timeout;
        }
        self
    }

    /// Replaces the maximum response body size. Zero is ignored.
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        if max_response_bytes > 0 {
            self.max_response_bytes = max_response_bytes;
        }
        self
    }

    /// Configured Unix socket path.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Configured per-request timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Configured maximum response body size.
    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    fn request(&self, path: &str) -> Result<HttpReply, CentralMailClientError> {
        if self.socket.as_os_str().is_empty() {
            return Err(CentralMailClientError::InvalidSocket);
        }
        if !path.starts_with('/') || path.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) {
            return Err(CentralMailClientError::InvalidRequest(
                "request path must be an absolute HTTP path".to_owned(),
            ));
        }
        let mut stream = UnixStream::connect(&self.socket)
            .map_err(|error| CentralMailClientError::Connect(bounded_diag(&error.to_string())))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(map_client_io)?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(map_client_io)?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(map_client_io)?;
        stream.flush().map_err(map_client_io)?;

        let mut reader = BufReader::new(stream);
        let status_line = read_http_line(&mut reader, MAX_HTTP_LINE_BYTES)?;
        let mut parts = status_line.split_whitespace();
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/") {
            return Err(CentralMailClientError::Protocol(
                "invalid HTTP status line".to_owned(),
            ));
        }
        let status = parts
            .next()
            .and_then(|value| value.parse::<u16>().ok())
            .ok_or_else(|| {
                CentralMailClientError::Protocol("invalid HTTP status code".to_owned())
            })?;

        let mut content_length: Option<usize> = None;
        let mut chunked = false;
        let mut header_bytes = 0usize;
        loop {
            let line = read_http_line(&mut reader, MAX_HTTP_LINE_BYTES)?;
            header_bytes = header_bytes.saturating_add(line.len().saturating_add(2));
            if header_bytes > MAX_HTTP_HEADER_BYTES {
                return Err(CentralMailClientError::Protocol(
                    "HTTP response headers exceed limit".to_owned(),
                ));
            }
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" {
                if content_length.is_some() {
                    return Err(CentralMailClientError::Protocol(
                        "duplicate Content-Length header".to_owned(),
                    ));
                }
                let length = value.parse::<u64>().map_err(|_| {
                    CentralMailClientError::Protocol("invalid Content-Length header".to_owned())
                })?;
                if length > self.max_response_bytes as u64 {
                    return Err(CentralMailClientError::ResponseTooLarge {
                        limit: self.max_response_bytes,
                    });
                }
                content_length = Some(length as usize);
            } else if name == "transfer-encoding"
                && value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
            {
                chunked = true;
            }
        }

        let body = if chunked {
            read_chunked_body(&mut reader, self.max_response_bytes)?
        } else if let Some(length) = content_length {
            let mut body = vec![0u8; length];
            if let Err(error) = reader.read_exact(&mut body) {
                return Err(map_response_io(error));
            }
            body
        } else {
            let mut body = Vec::new();
            reader
                .by_ref()
                .take(self.max_response_bytes as u64 + 1)
                .read_to_end(&mut body)
                .map_err(map_response_io)?;
            if body.len() > self.max_response_bytes {
                return Err(CentralMailClientError::ResponseTooLarge {
                    limit: self.max_response_bytes,
                });
            }
            body
        };
        if body.len() > self.max_response_bytes {
            return Err(CentralMailClientError::ResponseTooLarge {
                limit: self.max_response_bytes,
            });
        }
        Ok(HttpReply { status, body })
    }

    fn get_checked(&self, path: &str) -> Result<Vec<u8>, CentralMailClientError> {
        let reply = self.request(path)?;
        if (200..300).contains(&reply.status) {
            return Ok(reply.body);
        }
        let (code, message) = parse_api_error(&reply.body);
        Err(CentralMailClientError::Http {
            status: reply.status,
            code,
            message,
        })
    }

    fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, CentralMailClientError> {
        let body = self.get_checked(path)?;
        serde_json::from_slice::<T>(&body).map_err(|error| {
            CentralMailClientError::Protocol(format!("invalid JSON response: {error}"))
        })
    }
}

impl CentralMailClient for UnixCentralMailClient {
    fn list_sources(&self) -> Result<Vec<MailSource>, CentralMailClientError> {
        #[derive(Deserialize)]
        struct SourceListPayload {
            sources: Vec<MailSource>,
        }
        let payload: SourceListPayload = self.get_json("/internal/v1/meetings/mail/sources")?;
        Ok(payload.sources)
    }

    fn list_occurrences(
        &self,
        query: &CentralOccurrenceQuery,
    ) -> Result<CentralOccurrencePage, CentralMailClientError> {
        let mut path = format!(
            "/internal/v1/meetings/mail/occurrences?tag={}&after={}&limit={}&first_only={}",
            percent_encode(&query.tag),
            query.after,
            query.limit,
            if query.first_only { "true" } else { "false" }
        );
        if let Some(source) = &query.source {
            path.push_str("&source=");
            path.push_str(&percent_encode(source));
        }
        self.get_json(&path)
    }

    fn fetch_raw(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        if message_seq <= 0 {
            return Err(CentralMailClientError::InvalidRequest(
                "message sequence must be positive".to_owned(),
            ));
        }
        self.get_checked(&format!(
            "/internal/v1/meetings/mail/messages/{message_seq}/raw"
        ))
    }

    fn fetch_body(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        if message_seq <= 0 {
            return Err(CentralMailClientError::InvalidRequest(
                "message sequence must be positive".to_owned(),
            ));
        }
        self.get_checked(&format!(
            "/internal/v1/meetings/mail/messages/{message_seq}/body"
        ))
    }
}

struct HttpReply {
    status: u16,
    body: Vec<u8>,
}

fn read_http_line<R: BufRead>(
    reader: &mut R,
    limit: usize,
) -> Result<String, CentralMailClientError> {
    let mut bytes = Vec::new();
    let read = reader
        .by_ref()
        .take(limit as u64 + 2)
        .read_until(b'\n', &mut bytes)
        .map_err(map_response_io)?;
    if read == 0 {
        return Err(CentralMailClientError::Protocol(
            "unexpected end of HTTP response".to_owned(),
        ));
    }
    if bytes.len() > limit.saturating_add(2) || !bytes.ends_with(b"\n") {
        return Err(CentralMailClientError::Protocol(
            "HTTP response line exceeds limit".to_owned(),
        ));
    }
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|_| {
        CentralMailClientError::Protocol("HTTP response header is not UTF-8".to_owned())
    })
}

fn read_chunked_body<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, CentralMailClientError> {
    let mut out = Vec::new();
    loop {
        let line = read_http_line(reader, 1024)?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| CentralMailClientError::Protocol("invalid chunk size".to_owned()))?;
        if size == 0 {
            for _ in 0..64 {
                let trailer = read_http_line(reader, MAX_HTTP_LINE_BYTES)?;
                if trailer.is_empty() {
                    return Ok(out);
                }
            }
            return Err(CentralMailClientError::Protocol(
                "too many HTTP chunk trailers".to_owned(),
            ));
        }
        let new_len = out
            .len()
            .checked_add(size)
            .ok_or(CentralMailClientError::ResponseTooLarge { limit: max_bytes })?;
        if new_len > max_bytes {
            return Err(CentralMailClientError::ResponseTooLarge { limit: max_bytes });
        }
        let start = out.len();
        out.resize(new_len, 0);
        reader
            .read_exact(&mut out[start..])
            .map_err(map_response_io)?;
        let mut terminator = [0u8; 2];
        reader
            .read_exact(&mut terminator)
            .map_err(map_response_io)?;
        if terminator != *b"\r\n" {
            return Err(CentralMailClientError::Protocol(
                "invalid HTTP chunk terminator".to_owned(),
            ));
        }
    }
}

fn parse_api_error(body: &[u8]) -> (String, String) {
    #[derive(Deserialize)]
    struct ApiErrorBody {
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        message: Option<String>,
    }
    match serde_json::from_slice::<ApiErrorBody>(body) {
        Ok(parsed) => {
            let code = parsed
                .error
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "http_error".to_owned());
            let message = parsed
                .message
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "central mail request failed".to_owned());
            (bounded_error(&code, 128), bounded_error(&message, 512))
        }
        Err(_) => (
            "http_error".to_owned(),
            "central mail request failed".to_owned(),
        ),
    }
}

fn map_client_io(error: io::Error) -> CentralMailClientError {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => CentralMailClientError::Timeout,
        _ => CentralMailClientError::Transport(bounded_diag(&error.to_string())),
    }
}

fn map_response_io(error: io::Error) -> CentralMailClientError {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => CentralMailClientError::Timeout,
        io::ErrorKind::UnexpectedEof => {
            CentralMailClientError::Protocol("truncated HTTP response".to_owned())
        }
        _ => CentralMailClientError::Transport(bounded_diag(&error.to_string())),
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(*byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

fn bounded_diag(message: &str) -> String {
    bounded_error(message, MAX_CLIENT_ERROR_BYTES)
}

fn bounded_error(message: &str, max_bytes: usize) -> String {
    if message.len() <= max_bytes {
        return message.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

// ---------------------------------------------------------------------------
// Cursor state and report models
// ---------------------------------------------------------------------------

/// Durable session-side central mail cursor document stored in `meeting_meta`
/// under [`CENTRAL_MAIL_STATE_KEY`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CentralMailCursorState {
    /// Document schema version ([`CENTRAL_MAIL_STATE_VERSION`]).
    pub version: u32,
    /// Deterministic fingerprint of mode + explicit source selection.
    pub fingerprint: String,
    /// Tag match mode used for the cursors.
    pub mode: TagMatchMode,
    /// True when explicit `mail_sources` names were configured.
    pub explicit_selection: bool,
    /// Explicit configured source names (empty for all-enabled selection).
    pub selection_sources: Vec<String>,
    /// Last resolved selected source names (enabled/validated).
    #[serde(default)]
    pub selected_sources: Vec<String>,
    /// Last processed central occurrence sequence per canonical tag.
    pub cursors: BTreeMap<String, i64>,
    /// Timestamp of the last completed consume run, if any.
    #[serde(default)]
    pub last_run_at: Option<String>,
}

/// Serde-friendly report of one central mail consume run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CentralMailConsumeReport {
    /// Tag match mode used for this run.
    pub mode: TagMatchMode,
    /// True when explicit source names were configured.
    pub explicit_selection: bool,
    /// Resolved selected source names (configured order for explicit, sorted
    /// by name for all-enabled).
    pub selected_sources: Vec<String>,
    /// Canonical accepted tags queried.
    pub accepted_tags: Vec<String>,
    /// Occurrences returned by central queries and examined.
    pub examined: usize,
    /// New session email rows created.
    pub new_messages: usize,
    /// Occurrences not producing a new session email (`examined - new`).
    pub skipped: usize,
    /// Selected-source occurrences fetched and passed to session ingest.
    pub occurrences_processed: usize,
    /// Occurrences skipped because their source is not selected/enabled.
    pub occurrences_skipped_source: usize,
    /// Selected occurrences skipped because the same central message was
    /// already handled earlier in this run.
    pub occurrences_deduplicated: usize,
    /// Raw/body fetch pairs obtained for selected occurrences.
    pub messages_fetched: usize,
    /// Messages skipped by session `MailIngestor` (duplicate Message-ID or
    /// foreign/untagged under the session policy).
    pub messages_skipped: usize,
    /// Mention rows created for new emails.
    pub mentions: usize,
    /// Threads created for new emails.
    pub threads_created: usize,
    /// New provisional TDoc numbers created, first-seen order.
    pub provisional: Vec<String>,
    /// Occurrence pages fetched from the client.
    pub pages_fetched: usize,
    /// Number of accepted tags processed.
    pub tags_processed: usize,
    /// Rows removed by the session foreign-mail prune.
    pub pruned: PruneSummary,
    /// Cursor state after the run (also persisted to `meeting_meta`).
    pub cursor_state: CentralMailCursorState,
    /// True when the run started from occurrence 0 (new session, mode/selection
    /// change or malformed state reset).
    pub backfill: bool,
    /// Reason cursors were reset/backfilled, when `backfill` is true.
    #[serde(default)]
    pub reset_reason: Option<String>,
    /// Non-fatal per-occurrence/ingest errors (bounded).
    #[serde(default)]
    pub errors: Vec<String>,
    /// Non-fatal warnings (bounded).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Injected timestamp when the run started.
    pub started_at: String,
    /// Injected timestamp when the run finished.
    pub finished_at: String,
}

/// Typed errors from central mail consumption.
#[derive(Debug, Error)]
pub enum CentralMailConsumerError {
    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Ingest(#[from] MailIngestError),

    #[error(transparent)]
    Client(#[from] CentralMailClientError),

    #[error("invalid mail source selection name {name:?}: {reason}")]
    InvalidSelectionName { name: String, reason: String },

    #[error("unknown mail source: {name:?}")]
    UnknownSource { name: String },

    #[error("mail source is disabled: {name:?}")]
    DisabledSource { name: String },

    #[error("duplicate mail source in selection: {name:?}")]
    DuplicateSource { name: String },
}

// ---------------------------------------------------------------------------
// Session central mail consumer
// ---------------------------------------------------------------------------

type ConsumerClock = Arc<dyn Fn() -> String + Send + Sync>;

fn default_clock() -> ConsumerClock {
    Arc::new(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        match chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, now.subsec_nanos()) {
            Some(moment) => moment.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            None => "1970-01-01T00:00:00.000000Z".to_owned(),
        }
    })
}

/// Session-side consumer pulling matching central mail into one portable
/// meeting folder.
pub struct CentralMailConsumer<'a> {
    folder: &'a MeetingFolder,
    client: Arc<dyn CentralMailClient>,
    policy_override: Option<SessionPolicy>,
    mode_override: Option<TagMatchMode>,
    clock: ConsumerClock,
    page_limit: usize,
}

/// Alias matching the session naming.
pub type SessionMailConsumer<'a> = CentralMailConsumer<'a>;

impl<'a> CentralMailConsumer<'a> {
    /// Builds a consumer over a portable meeting folder and central client.
    /// The session policy is resolved from the folder unless overridden with
    /// [`Self::with_policy`].
    pub fn new(folder: &'a MeetingFolder, client: Arc<dyn CentralMailClient>) -> Self {
        Self {
            folder,
            client,
            policy_override: None,
            mode_override: None,
            clock: default_clock(),
            page_limit: DEFAULT_CONSUME_PAGE_LIMIT,
        }
    }

    /// Replaces the session policy used for tag matching and ingestion.
    pub fn with_policy(mut self, policy: SessionPolicy) -> Self {
        self.policy_override = Some(policy);
        self
    }

    /// Overrides `TagMatchMode` on the effective policy (used by tests and
    /// future explicit settings wiring).
    pub fn with_tag_match_mode(mut self, mode: TagMatchMode) -> Self {
        self.mode_override = Some(mode);
        self
    }

    /// Injects a deterministic timestamp clock returning the legacy
    /// microsecond UTC timestamp shape.
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    /// Bounds the occurrence page size (clamped to `1..=500`).
    pub fn with_page_limit(mut self, page_limit: usize) -> Self {
        self.page_limit = page_limit.clamp(1, MAX_CONSUME_PAGE_LIMIT);
        self
    }

    /// Alias for [`Self::consume`].
    pub fn run(&self) -> Result<CentralMailConsumeReport, CentralMailConsumerError> {
        self.consume()
    }

    /// Alias for [`Self::consume`].
    pub fn ingest(&self) -> Result<CentralMailConsumeReport, CentralMailConsumerError> {
        self.consume()
    }

    /// Runs one bounded central mail consume pass.
    pub fn consume(&self) -> Result<CentralMailConsumeReport, CentralMailConsumerError> {
        let started_at = (self.clock)();
        // Reload meeting.json so source-selection and mail-filter tag changes
        // saved by the session API/UI take effect without restarting.
        let loaded_config = self.folder.load_config()?;
        let config = loaded_config.config.clone();
        let mut policy = match &self.policy_override {
            Some(policy) => policy.clone(),
            None => loaded_config.policy()?,
        };
        if let Some(mode) = self.mode_override {
            policy.identity.tag_match_mode = mode;
        }
        let mode = policy.identity.tag_match_mode;
        let accepted_tags = accepted_tag_norms(&policy);

        // Resolve source selection before touching any session cursor state.
        let explicit = !config.mail_sources.is_empty();
        let selection_sources = config.mail_sources.clone();
        let mut all_sources = self.client.list_sources()?;
        all_sources.sort_by(|left, right| left.name.cmp(&right.name));
        let selected_sources =
            resolve_selected_sources(explicit, &selection_sources, &all_sources)?;
        let selected_name_vec: Vec<String> = selected_sources
            .iter()
            .map(|source| source.name.clone())
            .collect();
        let selected_names: BTreeSet<String> = selected_name_vec.iter().cloned().collect();
        let source_kinds: BTreeMap<String, MailSourceKind> = selected_sources
            .iter()
            .map(|source| (source.name.clone(), source.kind))
            .collect();

        let fingerprint = central_mail_fingerprint(mode, &selection_sources);
        let stored_raw = load_state_raw(self.folder)?;
        let mut warnings: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut backfill = false;
        let mut reset_reason: Option<String> = None;
        let mut stored_cursors: BTreeMap<String, i64> = BTreeMap::new();
        match stored_raw {
            None => {
                backfill = true;
                reset_reason = Some("initial backfill (no stored cursor state)".to_owned());
            }
            Some(raw) => match serde_json::from_str::<CentralMailCursorState>(&raw) {
                Ok(stored) if stored.version == CENTRAL_MAIL_STATE_VERSION => {
                    let mode_matches = stored.mode == mode;
                    let explicit_matches = stored.explicit_selection == explicit;
                    let selection_matches = normalized_selection(&stored.selection_sources)
                        == normalized_selection(&selection_sources);
                    let has_negative = stored.cursors.values().any(|cursor| *cursor < 0);
                    if stored.fingerprint != fingerprint
                        || !mode_matches
                        || !explicit_matches
                        || !selection_matches
                    {
                        backfill = true;
                        let reason = "tag match mode or source selection changed; resetting cursors for backfill".to_owned();
                        push_diag(&mut warnings, reason.clone());
                        reset_reason = Some(reason);
                    } else if has_negative {
                        backfill = true;
                        let reason = "stored cursor state contains negative cursors; resetting cursors for backfill".to_owned();
                        push_diag(&mut warnings, reason.clone());
                        reset_reason = Some(reason);
                    } else {
                        stored_cursors = stored.cursors;
                        for tag in &accepted_tags {
                            if !stored_cursors.contains_key(tag) {
                                push_diag(
                                    &mut warnings,
                                    format!(
                                        "accepted tag {tag} has no stored cursor; starting from occurrence 0"
                                    ),
                                );
                            }
                        }
                    }
                }
                Ok(stored) => {
                    backfill = true;
                    let reason = format!(
                        "unsupported central mail cursor state version {}; resetting for backfill",
                        stored.version
                    );
                    push_diag(&mut warnings, reason.clone());
                    reset_reason = Some(reason);
                }
                Err(error) => {
                    backfill = true;
                    let reason =
                        "stored central mail cursor state is malformed; resetting for backfill"
                            .to_owned();
                    push_diag(
                        &mut warnings,
                        format!(
                            "stored cursor state at {CENTRAL_MAIL_STATE_KEY} is malformed: {error}"
                        ),
                    );
                    reset_reason = Some(reason);
                }
            },
        }

        let mut cursors: BTreeMap<String, i64> = BTreeMap::new();
        for tag in &accepted_tags {
            let cursor = if backfill {
                0
            } else {
                stored_cursors.get(tag).copied().unwrap_or(0).max(0)
            };
            cursors.insert(tag.clone(), cursor);
        }
        let mut state = CentralMailCursorState {
            version: CENTRAL_MAIL_STATE_VERSION,
            fingerprint,
            mode,
            explicit_selection: explicit,
            selection_sources: selection_sources.clone(),
            selected_sources: selected_name_vec,
            cursors,
            last_run_at: Some(started_at.clone()),
        };

        let db = self.folder.open_db()?;
        let blobs = BlobStore::new(self.folder.blobs_dir());
        let clock = Arc::clone(&self.clock);
        let ingestor = MailIngestor::from_parts(db, blobs, policy).with_clock(move || (clock)());

        let first_only = mode == TagMatchMode::FirstDetected;
        let page_limit = self.page_limit.clamp(1, MAX_CONSUME_PAGE_LIMIT);
        let mut pages_fetched = 0usize;
        let mut occurrences_examined = 0usize;
        let mut occurrences_processed = 0usize;
        let mut occurrences_skipped_source = 0usize;
        let mut occurrences_deduplicated = 0usize;
        let mut messages_fetched = 0usize;
        let mut messages_skipped = 0usize;
        let mut new_messages = 0usize;
        let mut mentions = 0usize;
        let mut threads_created = 0usize;
        let mut provisional: Vec<String> = Vec::new();
        let mut pruned = PruneSummary::default();
        let mut seen_message_seqs: BTreeSet<i64> = BTreeSet::new();

        // Prune foreign rows once per run, matching regular mail ingest.
        let initial_prune = ingestor.ingest_messages(&[])?;
        add_prune(&mut pruned, &initial_prune.pruned);
        extend_diagnostics(&mut errors, &initial_prune.errors);
        extend_diagnostics(&mut warnings, &initial_prune.warnings);
        if !backfill {
            // Incremental sync: freeze the baseline before inserting new rows
            // so exactly the messages pulled in this run become new-mail
            // notifications.
            let database = self.folder.open_db()?;
            let connection = database.connect()?;
            ensure_mail_notification_baseline(&connection)?;
        }

        for tag in &accepted_tags {
            let mut after = state.cursors.get(tag).copied().unwrap_or(0).max(0);
            loop {
                let query = CentralOccurrenceQuery {
                    tag: tag.clone(),
                    after,
                    limit: page_limit,
                    first_only,
                    source: None,
                };
                let page = self.client.list_occurrences(&query)?;
                pages_fetched += 1;
                if page.occurrences.is_empty() {
                    break;
                }
                let page_last_seq = page
                    .occurrences
                    .iter()
                    .map(|tagged| tagged.occurrence.seq)
                    .max()
                    .unwrap_or(after);
                let mut batch: Vec<ParsedMailMessage> = Vec::new();
                let mut safe_seq = after;
                let mut failed = false;
                for tagged in &page.occurrences {
                    let occurrence_seq = tagged.occurrence.seq;
                    occurrences_examined += 1;
                    if occurrence_seq <= after {
                        continue;
                    }
                    if !selected_names.contains(&tagged.occurrence.source_name) {
                        occurrences_skipped_source += 1;
                        if occurrence_seq > safe_seq {
                            safe_seq = occurrence_seq;
                        }
                        continue;
                    }
                    let message_seq = tagged.message.seq;
                    if !seen_message_seqs.insert(message_seq) {
                        occurrences_deduplicated += 1;
                        if occurrence_seq > safe_seq {
                            safe_seq = occurrence_seq;
                        }
                        continue;
                    }
                    let kind = source_kinds
                        .get(&tagged.occurrence.source_name)
                        .copied()
                        .unwrap_or(MailSourceKind::Mbox);
                    match build_parsed_message(self.client.as_ref(), tagged, kind) {
                        Ok((parsed, warning)) => {
                            if let Some(warning) = warning {
                                push_diag(&mut warnings, warning);
                            }
                            batch.push(parsed);
                            occurrences_processed += 1;
                            messages_fetched += 1;
                            if occurrence_seq > safe_seq {
                                safe_seq = occurrence_seq;
                            }
                        }
                        Err(error) => {
                            seen_message_seqs.remove(&message_seq);
                            push_diag(
                                &mut errors,
                                format!(
                                    "tag {tag} occurrence {occurrence_seq} (message {message_seq}): {error}"
                                ),
                            );
                            failed = true;
                            break;
                        }
                    }
                }

                if !batch.is_empty() {
                    let result = ingestor.ingest_messages(&batch)?;
                    new_messages += result.new_messages;
                    messages_skipped += result.skipped;
                    mentions += result.mentions;
                    threads_created += result.threads_created;
                    for tdoc in result.provisional {
                        if !provisional.contains(&tdoc) {
                            provisional.push(tdoc);
                        }
                    }
                    add_prune(&mut pruned, &result.pruned);
                    extend_diagnostics(&mut errors, &result.errors);
                    extend_diagnostics(&mut warnings, &result.warnings);
                    if backfill {
                        // Historical backfill must not surface as a batch of
                        // new-mail notifications.
                        let database = self.folder.open_db()?;
                        let connection = database.connect()?;
                        advance_mail_notification_baseline(&connection)?;
                    }
                }

                let advance_to = if failed {
                    safe_seq
                } else {
                    page_last_seq.max(safe_seq)
                };
                let current = state.cursors.get(tag).copied().unwrap_or(0);
                if advance_to > current {
                    state.cursors.insert(tag.clone(), advance_to);
                }
                state.last_run_at = Some(started_at.clone());
                write_state(self.folder, &state)?;

                if failed || advance_to <= after {
                    break;
                }
                let page_more = page.has_more || page.occurrences.len() >= page_limit;
                after = advance_to;
                if !page_more {
                    break;
                }
            }
        }

        let finished_at = (self.clock)();
        state.last_run_at = Some(finished_at.clone());
        write_state(self.folder, &state)?;
        if backfill {
            let database = self.folder.open_db()?;
            let connection = database.connect()?;
            advance_mail_notification_baseline(&connection)?;
        }

        let examined = occurrences_examined;
        let skipped = occurrences_examined.saturating_sub(new_messages);
        Ok(CentralMailConsumeReport {
            mode,
            explicit_selection: explicit,
            selected_sources: state.selected_sources.clone(),
            accepted_tags,
            examined,
            new_messages,
            skipped,
            occurrences_processed,
            occurrences_skipped_source,
            occurrences_deduplicated,
            messages_fetched,
            messages_skipped,
            mentions,
            threads_created,
            provisional,
            pages_fetched,
            tags_processed: state.cursors.len(),
            pruned,
            cursor_state: state,
            backfill,
            reset_reason,
            errors,
            warnings,
            started_at,
            finished_at,
        })
    }
}

/// Deterministic fingerprint of tag-match mode plus explicit source selection.
///
/// Empty selection (`selection_sources` empty) fingerprints as `all`, without
/// the current enabled-source list, so enabling/disabling sources does not
/// reset session cursors. Explicit selections are sorted and deduplicated.
pub fn central_mail_fingerprint(mode: TagMatchMode, selection_sources: &[String]) -> String {
    let mode_text = match mode {
        TagMatchMode::FirstDetected => "first_detected",
        TagMatchMode::AnyDetected => "any_detected",
    };
    let explicit = usize::from(!selection_sources.is_empty());
    let mut text = format!("v1\nmode={mode_text}\nexplicit={explicit}\n");
    if explicit == 1 {
        let mut names: Vec<&str> = selection_sources.iter().map(String::as_str).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            text.push_str(name);
            text.push('\n');
        }
    }
    sha256_hex(text.as_bytes())
}

fn normalized_selection(names: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = names
        .iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

fn accepted_tag_norms(policy: &SessionPolicy) -> Vec<String> {
    let mut tags = Vec::new();
    let mut seen = BTreeSet::new();
    for tag in &policy.identity.accepted_tags {
        let canonical = canonical_meeting_tag(tag)
            .unwrap_or_else(|| tag.split_whitespace().collect::<Vec<_>>().join(" "));
        if canonical.is_empty() {
            continue;
        }
        if seen.insert(canonical.clone()) {
            tags.push(canonical);
        }
    }
    tags
}

fn resolve_selected_sources(
    explicit: bool,
    selection_sources: &[String],
    all_sources: &[MailSource],
) -> Result<Vec<MailSource>, CentralMailConsumerError> {
    if !explicit {
        return Ok(all_sources
            .iter()
            .filter(|source| source.enabled)
            .cloned()
            .collect());
    }
    let by_name: BTreeMap<&str, &MailSource> = all_sources
        .iter()
        .map(|source| (source.name.as_str(), source))
        .collect();
    let mut seen = BTreeSet::new();
    let mut selected = Vec::with_capacity(selection_sources.len());
    for name in selection_sources {
        validate_source_name(name).map_err(|error: MailSourceError| {
            CentralMailConsumerError::InvalidSelectionName {
                name: name.clone(),
                reason: bounded_error(&error.to_string(), 256),
            }
        })?;
        if !seen.insert(name.as_str()) {
            return Err(CentralMailConsumerError::DuplicateSource { name: name.clone() });
        }
        let Some(source) = by_name.get(name.as_str()) else {
            return Err(CentralMailConsumerError::UnknownSource { name: name.clone() });
        };
        if !source.enabled {
            return Err(CentralMailConsumerError::DisabledSource { name: name.clone() });
        }
        selected.push((*source).clone());
    }
    Ok(selected)
}

fn build_parsed_message(
    client: &dyn CentralMailClient,
    tagged: &TaggedOccurrence,
    source_kind: MailSourceKind,
) -> Result<(ParsedMailMessage, Option<String>), String> {
    let occurrence: &MailOccurrence = &tagged.occurrence;
    let message = &tagged.message;
    let raw = client.fetch_raw(message.seq).map_err(|error| {
        bounded_error(
            &format!(
                "failed to fetch raw MIME for message {}: {error}",
                message.seq
            ),
            MAX_CONSUME_DIAGNOSTIC_BYTES,
        )
    })?;
    let actual_raw = sha256_hex(&raw);
    if actual_raw != message.raw_sha256 {
        return Err(format!(
            "raw MIME digest mismatch for central message {} (occurrence {})",
            message.seq, occurrence.seq
        ));
    }
    let body = match message.body_sha256.as_deref() {
        Some(expected) => {
            let bytes = client.fetch_body(message.seq).map_err(|error| {
                bounded_error(
                    &format!(
                        "failed to fetch decoded body for message {}: {error}",
                        message.seq
                    ),
                    MAX_CONSUME_DIAGNOSTIC_BYTES,
                )
            })?;
            let actual = sha256_hex(&bytes);
            if actual != expected {
                return Err(format!(
                    "body blob digest mismatch for central message {} (occurrence {})",
                    message.seq, occurrence.seq
                ));
            }
            let text = String::from_utf8(bytes).map_err(|_| {
                format!(
                    "body blob for central message {} is not valid UTF-8",
                    message.seq
                )
            })?;
            text
        }
        None => String::new(),
    };

    let mut thread_references: Vec<String> = Vec::new();
    for reference in &message.references {
        if !thread_references.contains(reference) {
            thread_references.push(reference.clone());
        }
    }
    if let Some(parent) = &message.in_reply_to {
        if !thread_references.contains(parent) {
            thread_references.push(parent.clone());
        }
    }
    let (status, status_warning) = match message.parse_status.as_str() {
        "ok" => (ParseStatus::Ok, None),
        "recovered" => (ParseStatus::Recovered, None),
        other => (
            ParseStatus::Recovered,
            Some(format!(
                "central message {} has unknown parse status {other:?}; treating as recovered",
                message.seq
            )),
        ),
    };
    let source_file = occurrence.file_key.clone();
    let source_key = occurrence
        .message_key
        .clone()
        .unwrap_or_else(|| occurrence.file_key.clone());
    let parsed = ParsedMailMessage {
        source_kind,
        source_path: format!("central:{}", occurrence.source_name),
        source_file,
        offset: None,
        source_key,
        raw_size: raw.len() as u64,
        raw_sha256: message.raw_sha256.clone(),
        raw,
        subject: message.subject.clone().unwrap_or_default(),
        from: message.from_addr.clone().unwrap_or_default(),
        to: message.to_addrs.clone().unwrap_or_default(),
        cc: message.cc_addrs.clone().unwrap_or_default(),
        date_raw: String::new(),
        date_utc: message.date_utc.clone(),
        message_id: message.message_id.clone(),
        references: message.references.clone(),
        in_reply_to: message.in_reply_to.clone(),
        thread_references,
        content_type: "text/plain".to_owned(),
        body,
        attachments: Vec::new(),
        parse_errors: if status == ParseStatus::Recovered {
            vec!["central parse status: recovered".to_owned()]
        } else {
            Vec::new()
        },
        status,
        truncated: false,
    };
    let warning = status_warning;
    Ok((parsed, warning))
}

/// Reads the persisted session central-mail cursor document from
/// `meeting_meta` (`mail.central.state`).
///
/// Returns `Ok(None)` when the session has not consumed central mail yet and a
/// typed error (including JSON parse errors for malformed stored state) when
/// the stored document cannot be read or parsed.
pub fn load_central_mail_state(
    folder: &MeetingFolder,
) -> Result<Option<CentralMailCursorState>, CentralMailConsumerError> {
    match load_state_raw(folder)? {
        None => Ok(None),
        Some(raw) => Ok(Some(serde_json::from_str::<CentralMailCursorState>(&raw)?)),
    }
}

fn load_state_raw(folder: &MeetingFolder) -> Result<Option<String>, CentralMailConsumerError> {
    let connection = folder.open_db_read_only()?;
    let raw: Option<String> = connection
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            params![CENTRAL_MAIL_STATE_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw)
}

fn write_state(
    folder: &MeetingFolder,
    state: &CentralMailCursorState,
) -> Result<(), CentralMailConsumerError> {
    let encoded = serde_json::to_string(state)?;
    let database = folder.open_db()?;
    let mut connection = database.connect()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "INSERT INTO meeting_meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![CENTRAL_MAIL_STATE_KEY, encoded],
    )?;
    transaction.commit()?;
    Ok(())
}

fn add_prune(total: &mut PruneSummary, part: &PruneSummary) {
    total.emails = total.emails.saturating_add(part.emails);
    total.mentions = total.mentions.saturating_add(part.mentions);
    total.fts_rows = total.fts_rows.saturating_add(part.fts_rows);
    total.threads = total.threads.saturating_add(part.threads);
    total.tdocs = total.tdocs.saturating_add(part.tdocs);
}

fn push_diag(buffer: &mut Vec<String>, message: String) {
    if buffer.len() >= MAX_CONSUME_DIAGNOSTICS {
        return;
    }
    buffer.push(bounded_error(&message, MAX_CONSUME_DIAGNOSTIC_BYTES));
}

fn extend_diagnostics(buffer: &mut Vec<String>, messages: &[String]) {
    for message in messages {
        if buffer.len() >= MAX_CONSUME_DIAGNOSTICS {
            break;
        }
        buffer.push(bounded_error(message, MAX_CONSUME_DIAGNOSTIC_BYTES));
    }
}
