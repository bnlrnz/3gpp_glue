//! Central shared mail store API (S7-14).
//!
//! [`CentralMailStore`] (alias [`MailStore`]) owns `<mail_store_dir>`:
//!
//! * `<mail_store_dir>/mail.sqlite` — schema/migrations from
//!   [`crate::mail::schema`], metadata, threading fields, tag index, source/file
//!   cursor state and occurrences;
//! * `<mail_store_dir>/blobs` — content-addressed raw MIME and body blobs from
//!   [`crate::mail::blobs`].
//!
//! # Insert semantics
//!
//! [`CentralMailStore::insert_message`] validates the input (including that
//! the supplied raw and body SHA-256 digests match the bytes), publishes the
//! raw and optional body blobs atomically before opening a database
//! transaction, then in one `BEGIN IMMEDIATE` transaction:
//!
//! 1. inserts the message row and all tags in ordinal order if
//!    `raw_sha256` is new;
//! 2. reuses the existing message row/seq/tags if `raw_sha256` was already
//!    stored (first ingest wins; metadata and tags are never overwritten);
//! 3. inserts an occurrence unless the same
//!    `(source_name, file_key, message_key, raw_sha256)` occurrence exists,
//!    in which case the existing occurrence seq is returned.
//!
//! Same raw MIME seen in another source/file/offset therefore creates a new
//! occurrence without duplicating the message or its tags. Re-ingesting the
//! same occurrence is idempotent. All messages, including untagged mail and
//! recovered parses, are retained; there is no automatic pruning in this
//! layer.
//!
//! # Tag ordering
//!
//! Tags must be supplied in ordinal order `0..n` with `is_first = true` on
//! ordinal 0 only (the legacy first-detected-tag compatibility tag). An empty
//! tag list is allowed for untagged mail. Violations fail validation before
//! any blob or row is written.
//!
//! # Storage accounting
//!
//! [`CentralMailStore::storage_report`] returns row counts and blob byte
//! totals: `raw_blobs`/`body_blobs` count distinct referenced digests,
//! `raw_bytes`/`body_bytes` sum their on-disk sizes (missing referenced blobs
//! contribute zero), and `total_blob_bytes` sums every regular valid-named
//! blob file on disk once, including unreferenced blobs. Use
//! [`CentralMailStore::verify_blobs`] to detect missing, corrupt or
//! unreferenced blobs.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::DateTime;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::blobs::is_valid_digest;
use crate::ingest::mail_subject::{normalize_subject, SubjectMeetingTag};
use crate::mail::blobs::{sha256_hex, BlobStatus, MailBlobError, MailBlobStore};
use crate::mail::schema::{self, SchemaError};
use crate::mail::source::{ParseStatus, ParsedMailMessage};

/// Default bounded page size for list queries.
pub const DEFAULT_QUERY_LIMIT: usize = 100;
/// Maximum allowed page size for list queries.
pub const MAX_QUERY_LIMIT: usize = 1000;

const MAX_SOURCE_NAME_BYTES: usize = 256;
const MAX_FILE_KEY_BYTES: usize = 4096;
const MAX_MESSAGE_KEY_BYTES: usize = 4096;
const MAX_TAG_RAW_BYTES: usize = 512;
const MAX_TAG_NORM_BYTES: usize = 256;
const MAX_PARSE_STATUS_BYTES: usize = 64;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const MAX_REFERENCES: usize = 10_000;

const MESSAGE_COLUMNS: &str = "seq, raw_sha256, body_sha256, message_id, subject, \
    normalized_subject, from_addr, to_addrs, cc_addrs, date_utc, references_json, \
    in_reply_to, parse_status, size_bytes, ingested_at";

const MESSAGE_COLUMNS_PREFIXED: &str = "m.seq, m.raw_sha256, m.body_sha256, m.message_id, \
    m.subject, m.normalized_subject, m.from_addr, m.to_addrs, m.cc_addrs, m.date_utc, \
    m.references_json, m.in_reply_to, m.parse_status, m.size_bytes, m.ingested_at";

const OCCURRENCE_COLUMNS: &str =
    "seq, raw_sha256, source_name, file_key, message_key, discovered_at";

const SOURCE_FILE_COLUMNS: &str = "source_name, file_key, inode, size_bytes, mtime_ns, \
    prefix_sha256, last_complete_offset, status, error, updated_at";

/// Typed errors from opening, mutating or querying the central mail store.
#[derive(Debug, Error)]
pub enum MailStoreError {
    #[error(transparent)]
    Schema(#[from] SchemaError),

    #[error(transparent)]
    Blob(#[from] MailBlobError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("failed to encode/decode JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("mail store directory must not be empty")]
    EmptyStoreDir,

    #[error("path is a symlink: {path}")]
    SymlinkPath { path: PathBuf },

    #[error("path is not a directory: {path}")]
    NotDirectory { path: PathBuf },

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to inspect {path}: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("invalid input field {field}: {reason}")]
    Validation {
        field: &'static str,
        reason: &'static str,
    },

    #[error("raw SHA-256 mismatch: expected {expected}, computed {actual}")]
    RawHashMismatch { expected: String, actual: String },

    #[error("body SHA-256 mismatch: expected {expected}, computed {actual}")]
    BodyHashMismatch { expected: String, actual: String },

    #[error("tag ordinal mismatch: expected {expected}, got {actual}")]
    TagOrdinalMismatch { expected: usize, actual: usize },

    #[error("tag at ordinal {ordinal} has an invalid is_first flag")]
    TagFirstFlag { ordinal: usize },

    #[error("invalid query limit {limit}: must be between 1 and {max}")]
    InvalidLimit { limit: usize, max: usize },
}

/// Alias for the central shared mail store.
pub type MailStore = CentralMailStore;

/// One detected subject tag for a new central message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMailTag {
    /// Original spelling in the raw subject.
    pub raw: String,
    /// Normalized canonical tag used for matching/indexing.
    pub norm: String,
    /// Zero-based detection order.
    pub ordinal: usize,
    /// True only for ordinal 0 (legacy first-tag compatibility).
    pub is_first: bool,
}

impl NewMailTag {
    /// Convenience constructor.
    pub fn new(
        raw: impl Into<String>,
        norm: impl Into<String>,
        ordinal: usize,
        is_first: bool,
    ) -> Self {
        Self {
            raw: raw.into(),
            norm: norm.into(),
            ordinal,
            is_first,
        }
    }

    /// Converts an S6-17 [`SubjectMeetingTag`] (canonical form becomes norm).
    pub fn from_subject_tag(tag: &SubjectMeetingTag) -> Self {
        Self {
            raw: tag.raw.clone(),
            norm: tag.canonical.clone(),
            ordinal: tag.ordinal,
            is_first: tag.first,
        }
    }
}

/// Converts all detected subject tags in subject order.
pub fn tags_from_subject(tags: &[SubjectMeetingTag]) -> Vec<NewMailTag> {
    tags.iter().map(NewMailTag::from_subject_tag).collect()
}

/// Returns the canonical stored string for an S6-18 parse status.
pub fn parse_status_str(status: ParseStatus) -> &'static str {
    match status {
        ParseStatus::Ok => "ok",
        ParseStatus::Recovered => "recovered",
    }
}

/// Input for inserting one parsed message plus its source occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCentralMessage {
    /// Raw MIME bytes (must be non-empty and match `raw_sha256`).
    pub raw_bytes: Vec<u8>,
    /// Expected lowercase SHA-256 of `raw_bytes` (verified).
    pub raw_sha256: String,
    /// Optional decoded plain-text body.
    pub body_text: Option<String>,
    /// Optional expected SHA-256 of `body_text` (verified when supplied).
    pub body_sha256: Option<String>,
    pub message_id: Option<String>,
    pub subject: Option<String>,
    pub normalized_subject: Option<String>,
    pub from_addr: Option<String>,
    pub to_addrs: Option<String>,
    pub cc_addrs: Option<String>,
    pub date_utc: Option<String>,
    /// Threading `References` IDs in order.
    pub references: Vec<String>,
    pub in_reply_to: Option<String>,
    /// Parse status string (`ok`, `recovered`, ...); must be non-empty.
    pub parse_status: String,
    /// All detected subject tags in ordinal order.
    pub tags: Vec<NewMailTag>,
    /// Logical source name (from `mail_sources.name`).
    pub source_name: String,
    /// File key inside the source (relative path or cursor file key).
    pub file_key: String,
    /// Stable message key inside the file (for example `file@offset`).
    pub message_key: Option<String>,
    /// RFC 3339 timestamp when the occurrence was discovered.
    pub discovered_at: String,
    /// RFC 3339 timestamp when the message was ingested.
    pub ingested_at: String,
}

impl NewCentralMessage {
    /// Builds an input from an S6-18 [`ParsedMailMessage`] plus S6-17 tags and
    /// source occurrence metadata.
    pub fn from_parsed(
        parsed: &ParsedMailMessage,
        tags: Vec<NewMailTag>,
        source_name: impl Into<String>,
        file_key: impl Into<String>,
        message_key: Option<String>,
        discovered_at: impl Into<String>,
        ingested_at: impl Into<String>,
    ) -> Self {
        Self {
            raw_bytes: parsed.raw.clone(),
            raw_sha256: parsed.raw_sha256.clone(),
            body_text: Some(parsed.body.clone()),
            body_sha256: None,
            message_id: parsed.message_id.clone(),
            subject: Some(parsed.subject.clone()),
            normalized_subject: Some(normalize_subject(&parsed.subject)),
            from_addr: Some(parsed.from.clone()),
            to_addrs: Some(parsed.to.clone()),
            cc_addrs: Some(parsed.cc.clone()),
            date_utc: parsed.date_utc.clone(),
            references: parsed.references.clone(),
            in_reply_to: parsed.in_reply_to.clone(),
            parse_status: parse_status_str(parsed.status).to_owned(),
            tags,
            source_name: source_name.into(),
            file_key: file_key.into(),
            message_key,
            discovered_at: discovered_at.into(),
            ingested_at: ingested_at.into(),
        }
    }
}

/// Result of storing one message occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    /// `mail_messages.seq` (stable across deduplicated re-ingests).
    pub seq: i64,
    pub raw_sha256: String,
    /// True when this call created the `mail_messages` row.
    pub created: bool,
    /// `mail_occurrences.seq` (existing or newly inserted).
    pub occurrence_seq: i64,
    /// Total tag rows stored for the message.
    pub tags_count: usize,
}

/// Result of storing one message occurrence inside a caller-owned transaction.
///
/// Like [`StoredMessage`], plus `occurrence_created` so batch ingestion can
/// count only newly inserted source/file occurrences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessageTx {
    /// `mail_messages.seq` (stable across deduplicated re-ingests).
    pub seq: i64,
    pub raw_sha256: String,
    /// True when this call created the `mail_messages` row.
    pub created: bool,
    /// `mail_occurrences.seq` (existing or newly inserted).
    pub occurrence_seq: i64,
    /// True when this call created the `mail_occurrences` row.
    pub occurrence_created: bool,
    /// Total tag rows stored for the message.
    pub tags_count: usize,
}

impl StoredMessageTx {
    /// Drops the `occurrence_created` flag for the legacy [`StoredMessage`]
    /// shape returned by [`CentralMailStore::insert_message`].
    pub fn into_stored(self) -> StoredMessage {
        StoredMessage {
            seq: self.seq,
            raw_sha256: self.raw_sha256,
            created: self.created,
            occurrence_seq: self.occurrence_seq,
            tags_count: self.tags_count,
        }
    }
}

/// A validated central message whose raw/body blobs have already been
/// published content-addressed, ready to insert inside a caller-owned
/// transaction.
///
/// Raw MIME and body bytes are intentionally not retained here: only the
/// verified digests and metadata needed by the database rows remain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCentralMessage {
    raw_sha256: String,
    body_sha256: Option<String>,
    message_id: Option<String>,
    subject: Option<String>,
    normalized_subject: Option<String>,
    from_addr: Option<String>,
    to_addrs: Option<String>,
    cc_addrs: Option<String>,
    date_utc: Option<String>,
    references_json: String,
    in_reply_to: Option<String>,
    parse_status: String,
    size_bytes: i64,
    tags: Vec<NewMailTag>,
    source_name: String,
    file_key: String,
    message_key: Option<String>,
    discovered_at: String,
    ingested_at: String,
}

/// Stored central message metadata (never raw MIME/body bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CentralMessage {
    pub seq: i64,
    pub raw_sha256: String,
    pub body_sha256: Option<String>,
    pub message_id: Option<String>,
    pub subject: Option<String>,
    pub normalized_subject: Option<String>,
    pub from_addr: Option<String>,
    pub to_addrs: Option<String>,
    pub cc_addrs: Option<String>,
    pub date_utc: Option<String>,
    pub references: Vec<String>,
    pub in_reply_to: Option<String>,
    pub parse_status: String,
    pub size_bytes: u64,
    pub ingested_at: String,
}

/// Stored subject tag row for a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailMessageTag {
    pub raw_sha256: String,
    pub tag_raw: String,
    pub tag_norm: String,
    pub ordinal: usize,
    pub is_first: bool,
}

/// Stored source occurrence row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailOccurrence {
    pub seq: i64,
    pub raw_sha256: String,
    pub source_name: String,
    pub file_key: String,
    pub message_key: Option<String>,
    pub discovered_at: String,
}

/// Occurrence joined with its central message (used for tag/cursor pulls).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaggedOccurrence {
    pub occurrence: MailOccurrence,
    pub message: CentralMessage,
}

/// Durable reader cursor/status state for one source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFileState {
    pub source_name: String,
    pub file_key: String,
    pub inode: Option<i64>,
    pub size_bytes: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub prefix_sha256: Option<String>,
    pub last_complete_offset: u64,
    pub status: String,
    pub error: Option<String>,
    pub updated_at: String,
}

/// Bounded filters/pagination for [`CentralMailStore::list_messages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageQuery {
    pub after_seq: Option<i64>,
    pub limit: usize,
    pub source_name: Option<String>,
    pub tag_norm: Option<String>,
    pub parse_status: Option<String>,
    pub message_id: Option<String>,
}

impl Default for MessageQuery {
    fn default() -> Self {
        Self {
            after_seq: None,
            limit: DEFAULT_QUERY_LIMIT,
            source_name: None,
            tag_norm: None,
            parse_status: None,
            message_id: None,
        }
    }
}

impl MessageQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn after_seq(mut self, after_seq: i64) -> Self {
        self.after_seq = Some(after_seq);
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    pub fn source_name(mut self, source_name: impl Into<String>) -> Self {
        self.source_name = Some(source_name.into());
        self
    }

    pub fn tag_norm(mut self, tag_norm: impl Into<String>) -> Self {
        self.tag_norm = Some(tag_norm.into());
        self
    }

    pub fn parse_status(mut self, parse_status: impl Into<String>) -> Self {
        self.parse_status = Some(parse_status.into());
        self
    }

    pub fn message_id(mut self, message_id: impl Into<String>) -> Self {
        self.message_id = Some(message_id.into());
        self
    }
}

/// Storage accounting snapshot for the central mail store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StorageReport {
    pub messages: u64,
    pub tags: u64,
    pub occurrences: u64,
    /// Distinct raw blob digests referenced by message rows.
    pub raw_blobs: u64,
    /// Distinct body blob digests referenced by message rows.
    pub body_blobs: u64,
    /// On-disk bytes of referenced raw blobs (missing blobs contribute zero).
    pub raw_bytes: u64,
    /// On-disk bytes of referenced body blobs (missing blobs contribute zero).
    pub body_bytes: u64,
    /// On-disk bytes of all regular blob files, counted once each.
    pub total_blob_bytes: u64,
    pub sources: u64,
    pub source_files: u64,
}

/// Result of auditing all referenced blobs against the blob directory.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BlobVerification {
    pub referenced_raw: u64,
    pub referenced_body: u64,
    /// Referenced digests with no blob file, sorted ascending.
    pub missing: Vec<String>,
    /// Referenced digests whose blob bytes no longer match, sorted ascending.
    pub corrupt: Vec<String>,
    /// Blob files on disk not referenced by any message, sorted ascending.
    pub unreferenced: Vec<String>,
    pub stored_files: u64,
    pub stored_bytes: u64,
}

impl BlobVerification {
    /// True when no referenced blob is missing or corrupt.
    pub fn is_healthy(&self) -> bool {
        self.missing.is_empty() && self.corrupt.is_empty()
    }
}

/// Central shared mail store rooted at `<mail_store_dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CentralMailStore {
    store_dir: PathBuf,
    db_path: PathBuf,
    blobs: MailBlobStore,
}

impl CentralMailStore {
    /// Opens or creates `<store_dir>`, `<store_dir>/blobs` and
    /// `<store_dir>/mail.sqlite`, applying/validating migrations.
    ///
    /// Safe and idempotent on existing stores. Rejects empty paths, symlink or
    /// non-directory store/blob paths and non-regular database paths.
    pub fn open(store_dir: impl AsRef<Path>) -> Result<Self, MailStoreError> {
        let store_dir = store_dir.as_ref().to_path_buf();
        if store_dir.as_os_str().is_empty() {
            return Err(MailStoreError::EmptyStoreDir);
        }
        ensure_directory(&store_dir)?;
        let blobs_dir = schema::mail_blobs_dir(&store_dir);
        ensure_directory(&blobs_dir)?;
        let db_path = schema::mail_db_path(&store_dir);
        {
            let _conn = schema::open_writable(&db_path)?;
        }
        let blobs = MailBlobStore::for_store_dir(&store_dir);
        // Validates that the blob root is a real directory with no invalid
        // named entries; also warms nothing else.
        let _ = blobs.list_hashes()?;
        Ok(Self {
            store_dir,
            db_path,
            blobs,
        })
    }

    /// Store root directory (`<mail_store_dir>`).
    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// Database path (`<mail_store_dir>/mail.sqlite`).
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Alias for [`Self::db_path`].
    pub fn path(&self) -> &Path {
        &self.db_path
    }

    /// Content-addressed blob store under `<mail_store_dir>/blobs`.
    pub fn blobs(&self) -> &MailBlobStore {
        &self.blobs
    }

    /// Alias for [`Self::blobs`].
    pub fn blob_store(&self) -> &MailBlobStore {
        &self.blobs
    }

    /// Opens a read-only query connection (schema validated).
    pub fn connect_read_only(&self) -> Result<Connection, MailStoreError> {
        Ok(schema::connect_read_only(&self.db_path)?)
    }

    /// Opens a configured writable connection without re-running migrations.
    ///
    /// Callers own transactions and should prefer the typed store methods.
    pub fn connect_writable(&self) -> Result<Connection, MailStoreError> {
        Ok(schema::connect_writable(&self.db_path)?)
    }

    /// Inserts a parsed message (deduplicating by `raw_sha256`) and its
    /// source occurrence in one transaction.
    ///
    /// Blobs are published before the transaction; invalid input or blob
    /// errors leave the database unchanged. Existing message metadata/tags are
    /// never overwritten (first ingest wins); a new occurrence is appended
    /// unless the same occurrence is already recorded.
    pub fn insert_message(
        &self,
        message: NewCentralMessage,
    ) -> Result<StoredMessage, MailStoreError> {
        let prepared = self.prepare_message(message)?;
        let mut conn = self.connect_writable()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored = self.insert_prepared_message_tx(&tx, prepared)?;
        tx.commit()?;
        Ok(stored.into_stored())
    }

    /// Validates a message and publishes its raw/body blobs content-addressed
    /// without opening a database transaction.
    ///
    /// Intended for batch ingestion: prepare every message of a scan first
    /// (publishing all blobs before the transaction), then insert all prepared
    /// messages and cursor updates inside one caller-owned `BEGIN IMMEDIATE`
    /// transaction via [`Self::insert_prepared_message_tx`]. A failure after
    /// preparation can leave valid, unreferenced blobs on disk; the store's
    /// [`Self::verify_blobs`] audit reports them.
    pub fn prepare_message(
        &self,
        message: NewCentralMessage,
    ) -> Result<PreparedCentralMessage, MailStoreError> {
        let validated = validate_new_message(&message)?;
        let stored_blobs = self
            .blobs
            .store_message_blobs(&message.raw_bytes, message.body_text.as_deref())?;
        Ok(PreparedCentralMessage {
            raw_sha256: stored_blobs.raw_sha256,
            body_sha256: stored_blobs.body_sha256,
            message_id: message.message_id,
            subject: message.subject,
            normalized_subject: message.normalized_subject,
            from_addr: message.from_addr,
            to_addrs: message.to_addrs,
            cc_addrs: message.cc_addrs,
            date_utc: message.date_utc,
            references_json: validated.references_json,
            in_reply_to: message.in_reply_to,
            parse_status: message.parse_status,
            size_bytes: validated.size_bytes,
            tags: message.tags,
            source_name: message.source_name,
            file_key: message.file_key,
            message_key: message.message_key,
            discovered_at: message.discovered_at,
            ingested_at: message.ingested_at,
        })
    }

    /// Inserts one prepared message and its source occurrence on `conn`
    /// without opening or committing a transaction.
    ///
    /// `conn` must already be inside a transaction (typically
    /// `BEGIN IMMEDIATE`) owned by the caller. Dedup semantics match
    /// [`Self::insert_message`]: existing message metadata/tags win, an
    /// existing identical occurrence is reused, and `occurrence_created`
    /// reports whether this call inserted a new occurrence row.
    pub fn insert_prepared_message_tx(
        &self,
        conn: &Connection,
        prepared: PreparedCentralMessage,
    ) -> Result<StoredMessageTx, MailStoreError> {
        let PreparedCentralMessage {
            raw_sha256,
            body_sha256,
            message_id,
            subject,
            normalized_subject,
            from_addr,
            to_addrs,
            cc_addrs,
            date_utc,
            references_json,
            in_reply_to,
            parse_status,
            size_bytes,
            tags,
            source_name,
            file_key,
            message_key,
            discovered_at,
            ingested_at,
        } = prepared;

        let existing_seq: Option<i64> = conn
            .query_row(
                "SELECT seq FROM mail_messages WHERE raw_sha256 = ?1",
                params![raw_sha256],
                |row| row.get(0),
            )
            .optional()?;

        let (seq, created) = match existing_seq {
            Some(seq) => (seq, false),
            None => {
                conn.execute(
                    "INSERT INTO mail_messages (
                        raw_sha256, body_sha256, message_id, subject,
                        normalized_subject, from_addr, to_addrs, cc_addrs, date_utc,
                        references_json, in_reply_to, parse_status, size_bytes, ingested_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        raw_sha256,
                        body_sha256,
                        message_id,
                        subject,
                        normalized_subject,
                        from_addr,
                        to_addrs,
                        cc_addrs,
                        date_utc,
                        references_json,
                        in_reply_to,
                        parse_status,
                        size_bytes,
                        ingested_at,
                    ],
                )?;
                let seq = conn.last_insert_rowid();
                for tag in &tags {
                    let ordinal =
                        i64::try_from(tag.ordinal).map_err(|_| MailStoreError::Validation {
                            field: "tags.ordinal",
                            reason: "out of range",
                        })?;
                    conn.execute(
                        "INSERT INTO mail_message_tags
                            (raw_sha256, tag_raw, tag_norm, ordinal, is_first)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            raw_sha256,
                            tag.raw,
                            tag.norm,
                            ordinal,
                            if tag.is_first { 1i64 } else { 0i64 }
                        ],
                    )?;
                }
                (seq, true)
            }
        };

        let existing_occurrence: Option<i64> = conn
            .query_row(
                "SELECT seq FROM mail_occurrences
                 WHERE source_name = ?1
                   AND file_key = ?2
                   AND COALESCE(message_key, '') = COALESCE(?3, '')
                   AND raw_sha256 = ?4
                 ORDER BY seq ASC
                 LIMIT 1",
                params![source_name, file_key, message_key, raw_sha256],
                |row| row.get(0),
            )
            .optional()?;
        let (occurrence_seq, occurrence_created) = match existing_occurrence {
            Some(seq) => (seq, false),
            None => {
                conn.execute(
                    "INSERT INTO mail_occurrences
                        (raw_sha256, source_name, file_key, message_key, discovered_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        raw_sha256,
                        source_name,
                        file_key,
                        message_key,
                        discovered_at
                    ],
                )?;
                (conn.last_insert_rowid(), true)
            }
        };

        let tags_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM mail_message_tags WHERE raw_sha256 = ?1",
            params![raw_sha256],
            |row| row.get(0),
        )?;
        let tags_count = usize::try_from(tags_count).map_err(|_| MailStoreError::Validation {
            field: "tags_count",
            reason: "out of range",
        })?;

        Ok(StoredMessageTx {
            seq,
            raw_sha256,
            created,
            occurrence_seq,
            occurrence_created,
            tags_count,
        })
    }

    /// Gets a message by central sequence number.
    pub fn get_message_by_seq(&self, seq: i64) -> Result<Option<CentralMessage>, MailStoreError> {
        let conn = self.connect_read_only()?;
        let raw = conn
            .query_row(
                &format!("SELECT {MESSAGE_COLUMNS} FROM mail_messages WHERE seq = ?1"),
                params![seq],
                RawMessageRow::from_row,
            )
            .optional()?;
        raw.map(RawMessageRow::into_message).transpose()
    }

    /// Gets a message by raw MIME SHA-256.
    pub fn get_message_by_raw_sha256(
        &self,
        raw_sha256: &str,
    ) -> Result<Option<CentralMessage>, MailStoreError> {
        let conn = self.connect_read_only()?;
        let raw = conn
            .query_row(
                &format!("SELECT {MESSAGE_COLUMNS} FROM mail_messages WHERE raw_sha256 = ?1"),
                params![raw_sha256],
                RawMessageRow::from_row,
            )
            .optional()?;
        raw.map(RawMessageRow::into_message).transpose()
    }

    /// Gets the earliest message (lowest `seq`) with `message_id`, if any.
    pub fn get_message_by_message_id(
        &self,
        message_id: &str,
    ) -> Result<Option<CentralMessage>, MailStoreError> {
        let conn = self.connect_read_only()?;
        let raw = conn
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLUMNS} FROM mail_messages
                     WHERE message_id = ?1 ORDER BY seq ASC LIMIT 1"
                ),
                params![message_id],
                RawMessageRow::from_row,
            )
            .optional()?;
        raw.map(RawMessageRow::into_message).transpose()
    }

    /// Lists messages matching bounded filters in ascending `seq` order.
    pub fn list_messages(
        &self,
        query: &MessageQuery,
    ) -> Result<Vec<CentralMessage>, MailStoreError> {
        let limit = validate_limit(query.limit)?;
        let conn = self.connect_read_only()?;
        let mut sql = format!("SELECT {MESSAGE_COLUMNS} FROM mail_messages m WHERE 1 = 1");
        let mut args: Vec<Value> = Vec::new();
        if let Some(after_seq) = query.after_seq {
            args.push(Value::Integer(after_seq));
            sql.push_str(&format!(" AND m.seq > ?{}", args.len()));
        }
        if let Some(source_name) = &query.source_name {
            args.push(Value::Text(source_name.clone()));
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM mail_occurrences o
                   WHERE o.raw_sha256 = m.raw_sha256 AND o.source_name = ?{})",
                args.len()
            ));
        }
        if let Some(tag_norm) = &query.tag_norm {
            args.push(Value::Text(tag_norm.clone()));
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM mail_message_tags t
                   WHERE t.raw_sha256 = m.raw_sha256 AND t.tag_norm = ?{})",
                args.len()
            ));
        }
        if let Some(parse_status) = &query.parse_status {
            args.push(Value::Text(parse_status.clone()));
            sql.push_str(&format!(" AND m.parse_status = ?{}", args.len()));
        }
        if let Some(message_id) = &query.message_id {
            args.push(Value::Text(message_id.clone()));
            sql.push_str(&format!(" AND m.message_id = ?{}", args.len()));
        }
        args.push(Value::Integer(limit));
        sql.push_str(&format!(" ORDER BY m.seq ASC LIMIT ?{}", args.len()));

        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(args.iter()), RawMessageRow::from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?.into_message()?);
        }
        Ok(out)
    }

    /// Convenience wrapper listing messages with a given `message_id`.
    pub fn list_messages_by_message_id(
        &self,
        message_id: &str,
        limit: usize,
    ) -> Result<Vec<CentralMessage>, MailStoreError> {
        self.list_messages(&MessageQuery::new().message_id(message_id).limit(limit))
    }

    /// Lists all tags for `raw_sha256` in ascending ordinal order.
    pub fn list_tags(&self, raw_sha256: &str) -> Result<Vec<MailMessageTag>, MailStoreError> {
        let conn = self.connect_read_only()?;
        list_tags_on(&conn, raw_sha256)
    }

    /// Lists tags for the message with `seq`, or `None` if the message does not
    /// exist.
    pub fn list_tags_for_seq(
        &self,
        seq: i64,
    ) -> Result<Option<Vec<MailMessageTag>>, MailStoreError> {
        let conn = self.connect_read_only()?;
        let raw_sha256: Option<String> = conn
            .query_row(
                "SELECT raw_sha256 FROM mail_messages WHERE seq = ?1",
                params![seq],
                |row| row.get(0),
            )
            .optional()?;
        match raw_sha256 {
            None => Ok(None),
            Some(raw_sha256) => Ok(Some(list_tags_on(&conn, &raw_sha256)?)),
        }
    }

    /// Lists occurrences with `seq > after_seq`, optionally filtered by source.
    pub fn list_occurrences_after(
        &self,
        source_name: Option<&str>,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<MailOccurrence>, MailStoreError> {
        let limit = validate_limit(limit)?;
        let conn = self.connect_read_only()?;
        let mut sql = format!("SELECT {OCCURRENCE_COLUMNS} FROM mail_occurrences WHERE seq > ?1");
        let mut args = vec![Value::Integer(after_seq)];
        if let Some(source_name) = source_name {
            args.push(Value::Text(source_name.to_owned()));
            sql.push_str(&format!(" AND source_name = ?{}", args.len()));
        }
        args.push(Value::Integer(limit));
        sql.push_str(&format!(" ORDER BY seq ASC LIMIT ?{}", args.len()));
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(args.iter()), occurrence_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lists occurrences for one message, ascending by occurrence seq (capped
    /// at [`MAX_QUERY_LIMIT`]).
    pub fn list_occurrences_for_message(
        &self,
        raw_sha256: &str,
    ) -> Result<Vec<MailOccurrence>, MailStoreError> {
        let conn = self.connect_read_only()?;
        let mut statement = conn.prepare(&format!(
            "SELECT {OCCURRENCE_COLUMNS} FROM mail_occurrences
             WHERE raw_sha256 = ?1 ORDER BY seq ASC LIMIT ?2"
        ))?;
        let limit = i64::try_from(MAX_QUERY_LIMIT).unwrap_or(i64::MAX);
        let rows = statement.query_map(params![raw_sha256, limit], occurrence_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lists message occurrences matching any normalized tag after an
    /// occurrence cursor, ordered by occurrence seq.
    pub fn list_messages_by_tag_after_occurrence(
        &self,
        tag_norm: &str,
        after_occurrence_seq: i64,
        limit: usize,
    ) -> Result<Vec<TaggedOccurrence>, MailStoreError> {
        self.query_tagged_occurrences(tag_norm, after_occurrence_seq, limit, false)
    }

    /// Like [`Self::list_messages_by_tag_after_occurrence`], but matches only
    /// `is_first = 1` (legacy first-detected-tag compatibility).
    pub fn list_messages_by_first_tag_after_occurrence(
        &self,
        tag_norm: &str,
        after_occurrence_seq: i64,
        limit: usize,
    ) -> Result<Vec<TaggedOccurrence>, MailStoreError> {
        self.query_tagged_occurrences(tag_norm, after_occurrence_seq, limit, true)
    }

    fn query_tagged_occurrences(
        &self,
        tag_norm: &str,
        after_occurrence_seq: i64,
        limit: usize,
        first_only: bool,
    ) -> Result<Vec<TaggedOccurrence>, MailStoreError> {
        let limit = validate_limit(limit)?;
        let conn = self.connect_read_only()?;
        let first_filter = if first_only {
            " AND t.is_first = 1"
        } else {
            ""
        };
        let sql = format!(
            "SELECT o.seq, o.raw_sha256, o.source_name, o.file_key, o.message_key, \
                    o.discovered_at, {MESSAGE_COLUMNS_PREFIXED}
             FROM mail_occurrences o
             JOIN mail_messages m ON m.raw_sha256 = o.raw_sha256
             WHERE o.seq > ?1
               AND EXISTS (
                   SELECT 1 FROM mail_message_tags t
                   WHERE t.raw_sha256 = o.raw_sha256
                     AND t.tag_norm = ?2{first_filter}
               )
             ORDER BY o.seq ASC
             LIMIT ?3"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(params![after_occurrence_seq, tag_norm, limit], |row| {
            let occurrence = occurrence_from_row(row)?;
            let message = RawMessageRow::from_row_at(row, 6)?;
            Ok((occurrence, message))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (occurrence, message) = row?;
            out.push(TaggedOccurrence {
                occurrence,
                message: message.into_message()?,
            });
        }
        Ok(out)
    }

    /// Gets the durable cursor/status row for a source file.
    pub fn get_source_file(
        &self,
        source_name: &str,
        file_key: &str,
    ) -> Result<Option<SourceFileState>, MailStoreError> {
        let conn = self.connect_read_only()?;
        let state = conn
            .query_row(
                &format!(
                    "SELECT {SOURCE_FILE_COLUMNS} FROM mail_source_files
                     WHERE source_name = ?1 AND file_key = ?2"
                ),
                params![source_name, file_key],
                source_file_from_row,
            )
            .optional()?;
        Ok(state)
    }

    /// Lists cursor/status rows for a source in ascending `file_key` order.
    pub fn list_source_files(
        &self,
        source_name: &str,
    ) -> Result<Vec<SourceFileState>, MailStoreError> {
        let conn = self.connect_read_only()?;
        let mut statement = conn.prepare(&format!(
            "SELECT {SOURCE_FILE_COLUMNS} FROM mail_source_files
             WHERE source_name = ?1 ORDER BY file_key ASC"
        ))?;
        let rows = statement.query_map(params![source_name], source_file_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Inserts or updates the cursor/status row for a source file.
    pub fn upsert_source_file(&self, state: &SourceFileState) -> Result<(), MailStoreError> {
        require_text("source_name", &state.source_name, MAX_SOURCE_NAME_BYTES)?;
        require_text("file_key", &state.file_key, MAX_FILE_KEY_BYTES)?;
        require_text("status", &state.status, MAX_PARSE_STATUS_BYTES)?;
        validate_timestamp("updated_at", &state.updated_at)?;
        check_optional_text("prefix_sha256", &state.prefix_sha256, 128)?;
        let size_bytes = match state.size_bytes {
            Some(size) => Some(i64::try_from(size).map_err(|_| MailStoreError::Validation {
                field: "size_bytes",
                reason: "out of range",
            })?),
            None => None,
        };
        let last_complete_offset =
            i64::try_from(state.last_complete_offset).map_err(|_| MailStoreError::Validation {
                field: "last_complete_offset",
                reason: "out of range",
            })?;
        let conn = self.connect_writable()?;
        conn.execute(
            "INSERT INTO mail_source_files (
                source_name, file_key, inode, size_bytes, mtime_ns, prefix_sha256,
                last_complete_offset, status, error, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(source_name, file_key) DO UPDATE SET
                inode = excluded.inode,
                size_bytes = excluded.size_bytes,
                mtime_ns = excluded.mtime_ns,
                prefix_sha256 = excluded.prefix_sha256,
                last_complete_offset = excluded.last_complete_offset,
                status = excluded.status,
                error = excluded.error,
                updated_at = excluded.updated_at",
            params![
                state.source_name,
                state.file_key,
                state.inode,
                size_bytes,
                state.mtime_ns,
                state.prefix_sha256,
                last_complete_offset,
                state.status,
                state.error,
                state.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Computes row counts and blob storage accounting.
    pub fn storage_report(&self) -> Result<StorageReport, MailStoreError> {
        let conn = self.connect_read_only()?;
        let messages = count_query(&conn, "SELECT COUNT(*) FROM mail_messages")?;
        let tags = count_query(&conn, "SELECT COUNT(*) FROM mail_message_tags")?;
        let occurrences = count_query(&conn, "SELECT COUNT(*) FROM mail_occurrences")?;
        let sources = count_query(&conn, "SELECT COUNT(*) FROM mail_sources")?;
        let source_files = count_query(&conn, "SELECT COUNT(*) FROM mail_source_files")?;

        let raw_hashes = distinct_hashes(&conn, "SELECT DISTINCT raw_sha256 FROM mail_messages")?;
        let body_hashes = distinct_hashes(
            &conn,
            "SELECT DISTINCT body_sha256 FROM mail_messages WHERE body_sha256 IS NOT NULL",
        )?;

        let mut raw_bytes = 0u64;
        for hash in &raw_hashes {
            if let Some(size) = self.blobs.size(hash)? {
                raw_bytes = raw_bytes
                    .checked_add(size)
                    .ok_or(MailStoreError::Validation {
                        field: "raw_bytes",
                        reason: "size overflow",
                    })?;
            }
        }
        let mut body_bytes = 0u64;
        for hash in &body_hashes {
            if let Some(size) = self.blobs.size(hash)? {
                body_bytes = body_bytes
                    .checked_add(size)
                    .ok_or(MailStoreError::Validation {
                        field: "body_bytes",
                        reason: "size overflow",
                    })?;
            }
        }
        let disk = self.blobs.disk_usage()?;

        Ok(StorageReport {
            messages,
            tags,
            occurrences,
            raw_blobs: len_u64(raw_hashes.len()),
            body_blobs: len_u64(body_hashes.len()),
            raw_bytes,
            body_bytes,
            total_blob_bytes: disk.bytes,
            sources,
            source_files,
        })
    }

    /// Audits every referenced raw/body blob against the blob directory.
    ///
    /// Streams and hashes each distinct referenced blob, reporting missing and
    /// corrupt digests sorted ascending plus unreferenced stored blobs.
    pub fn verify_blobs(&self) -> Result<BlobVerification, MailStoreError> {
        let conn = self.connect_read_only()?;
        let raw_hashes = distinct_hashes(&conn, "SELECT DISTINCT raw_sha256 FROM mail_messages")?;
        let body_hashes = distinct_hashes(
            &conn,
            "SELECT DISTINCT body_sha256 FROM mail_messages WHERE body_sha256 IS NOT NULL",
        )?;
        let mut referenced = BTreeSet::new();
        referenced.extend(raw_hashes.iter().cloned());
        referenced.extend(body_hashes.iter().cloned());

        let mut missing = Vec::new();
        let mut corrupt = Vec::new();
        for hash in &referenced {
            match self.blobs.check(hash)? {
                BlobStatus::Present { .. } => {}
                BlobStatus::Missing => missing.push(hash.clone()),
                BlobStatus::Corrupt { .. } => corrupt.push(hash.clone()),
            }
        }

        let stored_hashes = self.blobs.list_hashes()?;
        let mut stored_files = 0u64;
        let mut stored_bytes = 0u64;
        let mut unreferenced = Vec::new();
        for hash in stored_hashes {
            if !referenced.contains(&hash) {
                unreferenced.push(hash.clone());
            }
            if let Some(size) = self.blobs.size(&hash)? {
                stored_files += 1;
                stored_bytes =
                    stored_bytes
                        .checked_add(size)
                        .ok_or(MailStoreError::Validation {
                            field: "stored_bytes",
                            reason: "size overflow",
                        })?;
            }
        }

        Ok(BlobVerification {
            referenced_raw: len_u64(raw_hashes.len()),
            referenced_body: len_u64(body_hashes.len()),
            missing,
            corrupt,
            unreferenced,
            stored_files,
            stored_bytes,
        })
    }
}

struct RawMessageRow {
    seq: i64,
    raw_sha256: String,
    body_sha256: Option<String>,
    message_id: Option<String>,
    subject: Option<String>,
    normalized_subject: Option<String>,
    from_addr: Option<String>,
    to_addrs: Option<String>,
    cc_addrs: Option<String>,
    date_utc: Option<String>,
    references_json: Option<String>,
    in_reply_to: Option<String>,
    parse_status: String,
    size_bytes: i64,
    ingested_at: String,
}

impl RawMessageRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Self::from_row_at(row, 0)
    }

    fn from_row_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get(offset)?,
            raw_sha256: row.get(offset + 1)?,
            body_sha256: row.get(offset + 2)?,
            message_id: row.get(offset + 3)?,
            subject: row.get(offset + 4)?,
            normalized_subject: row.get(offset + 5)?,
            from_addr: row.get(offset + 6)?,
            to_addrs: row.get(offset + 7)?,
            cc_addrs: row.get(offset + 8)?,
            date_utc: row.get(offset + 9)?,
            references_json: row.get(offset + 10)?,
            in_reply_to: row.get(offset + 11)?,
            parse_status: row.get(offset + 12)?,
            size_bytes: row.get(offset + 13)?,
            ingested_at: row.get(offset + 14)?,
        })
    }

    fn into_message(self) -> Result<CentralMessage, MailStoreError> {
        let references = match self.references_json {
            Some(json) => serde_json::from_str::<Vec<String>>(&json)?,
            None => Vec::new(),
        };
        let size_bytes =
            u64::try_from(self.size_bytes).map_err(|_| MailStoreError::Validation {
                field: "size_bytes",
                reason: "stored size is negative",
            })?;
        Ok(CentralMessage {
            seq: self.seq,
            raw_sha256: self.raw_sha256,
            body_sha256: self.body_sha256,
            message_id: self.message_id,
            subject: self.subject,
            normalized_subject: self.normalized_subject,
            from_addr: self.from_addr,
            to_addrs: self.to_addrs,
            cc_addrs: self.cc_addrs,
            date_utc: self.date_utc,
            references,
            in_reply_to: self.in_reply_to,
            parse_status: self.parse_status,
            size_bytes,
            ingested_at: self.ingested_at,
        })
    }
}

fn occurrence_from_row(row: &Row<'_>) -> rusqlite::Result<MailOccurrence> {
    Ok(MailOccurrence {
        seq: row.get(0)?,
        raw_sha256: row.get(1)?,
        source_name: row.get(2)?,
        file_key: row.get(3)?,
        message_key: row.get(4)?,
        discovered_at: row.get(5)?,
    })
}

fn source_file_from_row(row: &Row<'_>) -> rusqlite::Result<SourceFileState> {
    let size_bytes: Option<i64> = row.get(3)?;
    let last_complete_offset: i64 = row.get(6)?;
    Ok(SourceFileState {
        source_name: row.get(0)?,
        file_key: row.get(1)?,
        inode: row.get(2)?,
        size_bytes: size_bytes.and_then(|value| u64::try_from(value).ok()),
        mtime_ns: row.get(4)?,
        prefix_sha256: row.get(5)?,
        last_complete_offset: u64::try_from(last_complete_offset).unwrap_or(0),
        status: row.get(7)?,
        error: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn list_tags_on(
    conn: &Connection,
    raw_sha256: &str,
) -> Result<Vec<MailMessageTag>, MailStoreError> {
    let mut statement = conn.prepare(
        "SELECT raw_sha256, tag_raw, tag_norm, ordinal, is_first
         FROM mail_message_tags
         WHERE raw_sha256 = ?1
         ORDER BY ordinal ASC",
    )?;
    let rows = statement.query_map(params![raw_sha256], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (raw_sha256, tag_raw, tag_norm, ordinal, is_first) = row?;
        let ordinal = usize::try_from(ordinal).map_err(|_| MailStoreError::Validation {
            field: "tags.ordinal",
            reason: "stored ordinal is out of range",
        })?;
        let is_first = match is_first {
            0 => false,
            1 => true,
            _ => {
                return Err(MailStoreError::Validation {
                    field: "tags.is_first",
                    reason: "stored flag is not 0 or 1",
                });
            }
        };
        out.push(MailMessageTag {
            raw_sha256,
            tag_raw,
            tag_norm,
            ordinal,
            is_first,
        });
    }
    Ok(out)
}

struct ValidatedMessage {
    references_json: String,
    size_bytes: i64,
}

fn validate_new_message(message: &NewCentralMessage) -> Result<ValidatedMessage, MailStoreError> {
    if message.raw_bytes.is_empty() {
        return Err(MailStoreError::Validation {
            field: "raw_bytes",
            reason: "must not be empty",
        });
    }
    let size_bytes =
        i64::try_from(message.raw_bytes.len()).map_err(|_| MailStoreError::Validation {
            field: "raw_bytes",
            reason: "exceeds maximum size",
        })?;
    if !is_valid_digest(&message.raw_sha256) {
        return Err(MailStoreError::Validation {
            field: "raw_sha256",
            reason: "must be 64 lowercase hex characters",
        });
    }
    let computed_raw = sha256_hex(&message.raw_bytes);
    if computed_raw != message.raw_sha256 {
        return Err(MailStoreError::RawHashMismatch {
            expected: message.raw_sha256.clone(),
            actual: computed_raw,
        });
    }

    match (&message.body_text, &message.body_sha256) {
        (Some(text), expected) => {
            let computed = sha256_hex(text.as_bytes());
            if let Some(expected) = expected {
                if !is_valid_digest(expected) {
                    return Err(MailStoreError::Validation {
                        field: "body_sha256",
                        reason: "must be 64 lowercase hex characters",
                    });
                }
                if expected.as_str() != computed.as_str() {
                    return Err(MailStoreError::BodyHashMismatch {
                        expected: expected.clone(),
                        actual: computed,
                    });
                }
            }
        }
        (None, Some(_)) => {
            return Err(MailStoreError::Validation {
                field: "body_sha256",
                reason: "requires body_text",
            });
        }
        (None, None) => {}
    }

    require_text("source_name", &message.source_name, MAX_SOURCE_NAME_BYTES)?;
    require_text("file_key", &message.file_key, MAX_FILE_KEY_BYTES)?;
    check_required_optional("message_key", &message.message_key, MAX_MESSAGE_KEY_BYTES)?;
    validate_timestamp("discovered_at", &message.discovered_at)?;
    validate_timestamp("ingested_at", &message.ingested_at)?;
    if let Some(date_utc) = &message.date_utc {
        validate_timestamp("date_utc", date_utc)?;
    }
    require_text(
        "parse_status",
        &message.parse_status,
        MAX_PARSE_STATUS_BYTES,
    )?;

    check_optional_text("message_id", &message.message_id, MAX_METADATA_BYTES)?;
    check_optional_text("subject", &message.subject, MAX_METADATA_BYTES)?;
    check_optional_text(
        "normalized_subject",
        &message.normalized_subject,
        MAX_METADATA_BYTES,
    )?;
    check_optional_text("from_addr", &message.from_addr, MAX_METADATA_BYTES)?;
    check_optional_text("to_addrs", &message.to_addrs, MAX_METADATA_BYTES)?;
    check_optional_text("cc_addrs", &message.cc_addrs, MAX_METADATA_BYTES)?;
    check_optional_text("in_reply_to", &message.in_reply_to, MAX_METADATA_BYTES)?;
    if message.references.len() > MAX_REFERENCES {
        return Err(MailStoreError::Validation {
            field: "references",
            reason: "too many references",
        });
    }
    for reference in &message.references {
        if reference.len() > MAX_METADATA_BYTES || reference.contains('\0') {
            return Err(MailStoreError::Validation {
                field: "references",
                reason: "invalid reference id",
            });
        }
    }

    for (index, tag) in message.tags.iter().enumerate() {
        if tag.ordinal != index {
            return Err(MailStoreError::TagOrdinalMismatch {
                expected: index,
                actual: tag.ordinal,
            });
        }
        if tag.is_first != (index == 0) {
            return Err(MailStoreError::TagFirstFlag { ordinal: index });
        }
        require_text("tag_raw", &tag.raw, MAX_TAG_RAW_BYTES)?;
        require_text("tag_norm", &tag.norm, MAX_TAG_NORM_BYTES)?;
    }

    let references_json = serde_json::to_string(&message.references)?;
    Ok(ValidatedMessage {
        references_json,
        size_bytes,
    })
}

fn require_text(field: &'static str, value: &str, max_bytes: usize) -> Result<(), MailStoreError> {
    if value.trim().is_empty() {
        return Err(MailStoreError::Validation {
            field,
            reason: "must not be empty",
        });
    }
    if value.len() > max_bytes {
        return Err(MailStoreError::Validation {
            field,
            reason: "exceeds maximum length",
        });
    }
    if value.contains('\0') {
        return Err(MailStoreError::Validation {
            field,
            reason: "must not contain NUL",
        });
    }
    Ok(())
}

fn check_optional_text(
    field: &'static str,
    value: &Option<String>,
    max_bytes: usize,
) -> Result<(), MailStoreError> {
    if let Some(value) = value {
        if value.len() > max_bytes {
            return Err(MailStoreError::Validation {
                field,
                reason: "exceeds maximum length",
            });
        }
        if value.contains('\0') {
            return Err(MailStoreError::Validation {
                field,
                reason: "must not contain NUL",
            });
        }
    }
    Ok(())
}

fn check_required_optional(
    field: &'static str,
    value: &Option<String>,
    max_bytes: usize,
) -> Result<(), MailStoreError> {
    if let Some(value) = value {
        require_text(field, value, max_bytes)?;
    }
    Ok(())
}

fn validate_timestamp(field: &'static str, value: &str) -> Result<(), MailStoreError> {
    if value.is_empty()
        || value.len() > 64
        || value.contains('\0')
        || DateTime::parse_from_rfc3339(value).is_err()
    {
        return Err(MailStoreError::Validation {
            field,
            reason: "must be a non-empty RFC 3339 timestamp",
        });
    }
    Ok(())
}

fn validate_limit(limit: usize) -> Result<i64, MailStoreError> {
    if limit == 0 || limit > MAX_QUERY_LIMIT {
        return Err(MailStoreError::InvalidLimit {
            limit,
            max: MAX_QUERY_LIMIT,
        });
    }
    i64::try_from(limit).map_err(|_| MailStoreError::InvalidLimit {
        limit,
        max: MAX_QUERY_LIMIT,
    })
}

fn count_query(conn: &Connection, sql: &str) -> Result<u64, MailStoreError> {
    let count: i64 = conn.query_row(sql, [], |row| row.get(0))?;
    u64::try_from(count).map_err(|_| MailStoreError::Validation {
        field: "count",
        reason: "stored count is negative",
    })
}

fn distinct_hashes(conn: &Connection, sql: &str) -> Result<Vec<String>, MailStoreError> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn len_u64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

fn ensure_directory(path: &Path) -> Result<(), MailStoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(MailStoreError::SymlinkPath {
                    path: path.to_path_buf(),
                });
            }
            if !metadata.is_dir() {
                return Err(MailStoreError::NotDirectory {
                    path: path.to_path_buf(),
                });
            }
            Ok(())
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path).map_err(|source| MailStoreError::CreateDir {
                path: path.to_path_buf(),
                source,
            })?;
            let metadata =
                fs::symlink_metadata(path).map_err(|source| MailStoreError::Inspect {
                    path: path.to_path_buf(),
                    source,
                })?;
            if metadata.file_type().is_symlink() {
                return Err(MailStoreError::SymlinkPath {
                    path: path.to_path_buf(),
                });
            }
            if !metadata.is_dir() {
                return Err(MailStoreError::NotDirectory {
                    path: path.to_path_buf(),
                });
            }
            Ok(())
        }
        Err(source) => Err(MailStoreError::Inspect {
            path: path.to_path_buf(),
            source,
        }),
    }
}
