//! Local mailbox reader for mbox, EML trees and Thunderbird folders (S6-18).
//!
//! This module is the read-only transport boundary between local mail-client
//! storage and Mirko's mail ingestion layers (session ingest in S6-19 and the
//! central parse-once store in S7-14/S7-16/S7-17). It never writes to a
//! mailbox, never touches the network and never runs a subprocess.
//!
//! # Sources
//!
//! * [`scan_mbox`] / [`scan_thunderbird`] read an mbox file, an mbox directory
//!   tree, or a Thunderbird folder file together with its sibling `.sbd`
//!   directory tree. Hidden files, `.msf` index files and files that do not
//!   start with an mbox `From ` line are ignored during discovery. A directory
//!   root is scanned recursively.
//! * [`scan_eml_tree`] reads one `.eml` file or a recursive directory tree of
//!   `.eml` files. Non-`.eml` files (including `.msf`) are ignored.
//! * [`scan_source`] dispatches by [`MailSourceKind`] and returns a
//!   serializable [`MailSourceState`] wrapper.
//!
//! # Normalized message boundary
//!
//! [`RawMailMessage`] is the location plus the exact MIME bytes and SHA-256.
//! For mbox input the bytes exclude the mbox `From ` envelope line and the
//! blank separator line before the next message (matching Python
//! `mailbox.mbox` message bytes, so legacy raw blob hashes stay stable). For
//! EML input the file bytes are used verbatim. [`ParsedMailMessage`] keeps the
//! same raw bytes/hash alongside decoded metadata and text so callers can
//! content-address and parse-once without re-reading the source. Malformed
//! messages are still emitted with best-effort headers/body and their
//! `parse_errors`/`status = recovered` set; they never abort a scan.
//!
//! # MIME/decoder subset
//!
//! Pure-Rust bounded decoders implement:
//!
//! * RFC 2047 encoded words (`B`/`Q`, UTF-8/Latin-1/Windows-1252, folded
//!   header unfolding, whitespace collapse).
//! * Header/address/date parsing. Dates are converted to UTC using the
//!   legacy timestamp shape `YYYY-MM-DDTHH:MM:SS.ffffffZ`; common named zones
//!   and numeric offsets are accepted.
//! * MIME multipart recursion (bounded depth/parts), `quoted-printable` and
//!   `base64` transfer decoding, and UTF-8/Latin-1/Windows-1252 charsets.
//! * Plain-text preference across `text/plain` parts, with HTML fallback
//!   that strips tags, decodes common/numeric entities and collapses
//!   whitespace. Attachment metadata (filename, content type, disposition,
//!   decoded byte size) is collected without writing attachments anywhere.
//! * Message-ID cleaning, References/In-Reply-To extraction and the legacy
//!   combined `thread_references` order.
//!
//! # Incremental cursors
//!
//! [`MailboxState`] stores one [`MboxCursor`] per discovered mbox file. A
//! cursor records file identity (`dev:inode` on Unix, a path fingerprint
//! elsewhere), size/mtime, the SHA-256 of the first 4 KiB prefix and
//! `last_complete_offset`, the byte offset of the next unprocessed message
//! (which is also the boundary after the last complete message). A trailing
//! mbox message is emitted only when its bytes end with a newline and the
//! header/body separator has been seen; an incomplete trailing write is
//! deferred and left at `last_complete_offset`. Appends read only from the
//! stored offset. Truncation (`size < offset`), inode rotation, a changed
//! prefix, or an in-place same-size rewrite resets the file to offset 0 and
//! reprocesses it; content/Message-ID dedup stays with the caller. The state
//! is advanced only to complete boundaries, so saving an old state after a
//! crash safely reprocesses messages (at-least-once delivery).
//!
//! [`EmlTreeState`] stores per-relative-path size, mtime and content SHA-256.
//! Unchanged files are skipped without reading; changed files are re-read and
//! compared by hash; deleted files are pruned from the next state; files over
//! the message byte limit are recorded as skipped and remembered by
//! size/mtime so they do not wedge the scan.
//!
//! # Durable central-store cursors (S7-16)
//!
//! [`load_source_state`] rebuilds [`MailSourceState`] from the central
//! `mail_source_files` rows via [`CentralMailStore::list_source_files`],
//! [`cursor_updates_from_outcome`] converts a scan into per-file upserts and
//! deletes, and [`apply_cursor_updates_tx`] persists that batch inside a
//! caller-owned transaction together with stored messages/blobs/occurrences.
//! [`scan_durable_source`] (and the kind-specific wrappers) loads, scans and
//! returns the pending batch without writing cursors; callers apply it only
//! after the scan's messages are stored, so a crash before commit replays
//! safely (at-least-once). A scan/read error never advances a cursor: the
//! previous cursor fields are preserved with status `error` (or `deferred` if
//! the cursor had not reached EOF) and a bounded error message.
//!
//! Row mapping without schema changes:
//!
//! * `inode` stores the Unix inode (no `dev` column; loaded cursors compare
//!   inode plus prefix/size checks, while in-memory cursors with both `dev`
//!   and `inode` keep the exact S6 `dev:inode` check);
//! * `size_bytes`, `mtime_ns`, `prefix_sha256` (mbox first-4-KiB prefix hash
//!   or EML content SHA-256), and `last_complete_offset` store the cursor
//!   fields (EML offset is always 0 and its hash is absent when oversize);
//! * `status` is `ok` (EOF/normal), `deferred` (mbox stopped before EOF, so
//!   `reached_eof = false`), `oversize` (EML file over the byte limit), or
//!   `error` (file-level scan error, previous cursor preserved; `reached_eof`
//!   is true unless status is `deferred`); and `error` holds a UTF-8
//!   truncation of the per-file error(s) bounded by [`MAX_CURSOR_ERROR_BYTES`].
//!
//! Stale rows for files no longer present in a completed scan are deleted from
//! `mail_source_files` only; central messages, tags, occurrences and blobs are
//! never touched. Deletion is suppressed when traversal/candidate/message
//! limits may have hidden files from the scan.
//!
//! # Bounds
//!
//! [`MailScanOptions`] bounds files visited/candidates, messages emitted per
//! scan and all parser limits in [`MailParseOptions`] (message bytes, header
//! bytes/count, decoded body bytes, MIME depth/parts, attachments). Messages
//! are accumulated one at a time while scanning mbox files; `scan_*` collects
//! the emitted messages (each bounded by `max_message_bytes`) and callers that
//! need to stream can consume the returned messages incrementally or read
//! files one at a time with the same options. Oversize messages are skipped
//! with an error recorded and the cursor still advances past them.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::mail::sources::MailSource;
use crate::mail::store::{CentralMailStore, MailStoreError, SourceFileState};

/// Default maximum raw message size in bytes (25 MiB).
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 25 * 1024 * 1024;
/// Default maximum header-section bytes per MIME part (64 KiB).
pub const DEFAULT_MAX_HEADER_BYTES: usize = 64 * 1024;
/// Default maximum header count per MIME part.
pub const DEFAULT_MAX_HEADER_COUNT: usize = 512;
/// Default maximum decoded body text bytes.
pub const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Default maximum MIME nesting depth.
pub const DEFAULT_MAX_MIME_DEPTH: usize = 16;
/// Default maximum MIME leaf parts per message.
pub const DEFAULT_MAX_MIME_PARTS: usize = 128;
/// Default maximum attachment metadata entries per message.
pub const DEFAULT_MAX_ATTACHMENTS: usize = 64;
/// Default maximum attachment filename bytes kept in metadata.
pub const DEFAULT_MAX_ATTACHMENT_FILENAME_BYTES: usize = 255;
/// Default maximum files visited/candidates per scan.
pub const DEFAULT_MAX_FILES: usize = 10_000;
/// Default maximum messages emitted per scan.
pub const DEFAULT_MAX_MESSAGES: usize = 100_000;
/// Number of leading bytes hashed for mbox prefix validation.
pub const MBOX_PREFIX_BYTES: u64 = 4096;
/// Current state schema version for serialized cursor structs.
pub const MAIL_STATE_SCHEMA_VERSION: u32 = 1;

/// Kind of local mailbox source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailSourceKind {
    Mbox,
    Eml,
    Thunderbird,
}

impl MailSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mbox => "mbox",
            Self::Eml => "eml",
            Self::Thunderbird => "thunderbird",
        }
    }
}

/// Parse status for a single message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParseStatus {
    /// No parser recovery issues were recorded.
    Ok,
    /// Best-effort parse with at least one issue in `parse_errors`.
    Recovered,
}

/// Bounded MIME/message parsing limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MailParseOptions {
    pub max_message_bytes: usize,
    pub max_header_bytes: usize,
    pub max_header_count: usize,
    pub max_body_bytes: usize,
    pub max_mime_depth: usize,
    pub max_mime_parts: usize,
    pub max_attachments: usize,
    pub max_attachment_filename_bytes: usize,
}

impl Default for MailParseOptions {
    fn default() -> Self {
        Self {
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            max_header_count: DEFAULT_MAX_HEADER_COUNT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_mime_depth: DEFAULT_MAX_MIME_DEPTH,
            max_mime_parts: DEFAULT_MAX_MIME_PARTS,
            max_attachments: DEFAULT_MAX_ATTACHMENTS,
            max_attachment_filename_bytes: DEFAULT_MAX_ATTACHMENT_FILENAME_BYTES,
        }
    }
}

/// Scan-wide bounds plus parser limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MailScanOptions {
    pub max_files: usize,
    pub max_messages: usize,
    pub parse: MailParseOptions,
}

impl Default for MailScanOptions {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_FILES,
            max_messages: DEFAULT_MAX_MESSAGES,
            parse: MailParseOptions::default(),
        }
    }
}

/// Attachment metadata extracted from a MIME leaf part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAttachment {
    pub filename: Option<String>,
    pub content_type: String,
    pub disposition: Option<String>,
    /// Decoded payload byte length (after transfer decoding).
    pub size: u64,
}

/// Raw message bytes plus stable source location and content hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMailMessage {
    pub source_kind: MailSourceKind,
    /// Configured source path as supplied by the caller.
    pub source_path: String,
    /// File path relative to the source root (mbox folder key or EML path).
    pub source_file: String,
    /// Byte offset of the message envelope in an mbox file (`None` for EML).
    pub offset: Option<u64>,
    /// Stable key within the source: `source_file` for EML,
    /// `source_file@offset` for mbox messages.
    pub source_key: String,
    pub raw: Vec<u8>,
    pub raw_sha256: String,
    pub raw_size: u64,
}

impl RawMailMessage {
    /// Build a raw message and compute its SHA-256.
    pub fn new(
        source_kind: MailSourceKind,
        source_path: impl Into<String>,
        source_file: impl Into<String>,
        offset: Option<u64>,
        raw: Vec<u8>,
    ) -> Self {
        let source_file = source_file.into();
        let source_key = match offset {
            Some(offset) => format!("{source_file}@{offset}"),
            None => source_file.clone(),
        };
        let raw_size = raw.len() as u64;
        let raw_sha256 = sha256_hex(&raw);
        Self {
            source_kind,
            source_path: source_path.into(),
            source_file,
            offset,
            source_key,
            raw,
            raw_sha256,
            raw_size,
        }
    }

    /// Parse into decoded metadata/body while retaining raw bytes.
    pub fn parse(&self, options: &MailParseOptions) -> ParsedMailMessage {
        parse_raw_message(self, options)
    }

    /// Consuming variant that avoids cloning raw bytes.
    pub fn into_parsed(self, options: &MailParseOptions) -> ParsedMailMessage {
        parse_raw_message_owned(self, options)
    }
}

/// Normalized parsed message boundary shared by session ingest and central
/// mail ingestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMailMessage {
    pub source_kind: MailSourceKind,
    pub source_path: String,
    pub source_file: String,
    pub offset: Option<u64>,
    pub source_key: String,
    pub raw: Vec<u8>,
    pub raw_sha256: String,
    pub raw_size: u64,

    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date_raw: String,
    /// UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SS.ffffffZ`.
    pub date_utc: Option<String>,
    /// Cleaned Message-ID without angle brackets.
    pub message_id: Option<String>,
    /// IDs from `References` headers in order, deduplicated.
    pub references: Vec<String>,
    /// First cleaned ID from `In-Reply-To`, if any.
    pub in_reply_to: Option<String>,
    /// Legacy `reference_ids` union: `References` then `In-Reply-To`, dedup.
    pub thread_references: Vec<String>,
    /// Normalized lowercase root `type/subtype`.
    pub content_type: String,
    /// Preferred plain text, or stripped HTML fallback.
    pub body: String,
    pub attachments: Vec<MailAttachment>,
    pub parse_errors: Vec<String>,
    pub status: ParseStatus,
    /// True if any message/header/body/part limit truncated parsing.
    pub truncated: bool,
}

impl ParsedMailMessage {
    /// Cleaned Message-ID or the legacy `mirko-{sha256}@local` fallback.
    pub fn effective_message_id(&self) -> String {
        self.message_id
            .clone()
            .unwrap_or_else(|| format!("mirko-{}@local", self.raw_sha256))
    }

    pub fn is_recovered(&self) -> bool {
        self.status == ParseStatus::Recovered
    }
}

/// Durable cursor for one mbox file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MboxCursor {
    /// File identity: `dev:inode` on Unix, canonical/path fingerprint else.
    pub file_id: String,
    pub dev: Option<u64>,
    pub inode: Option<u64>,
    /// File size observed at the last scan.
    pub size: u64,
    /// Modification time in nanoseconds since Unix epoch, if available.
    pub mtime_unix_nanos: Option<i64>,
    /// SHA-256 hex of the first [`MBOX_PREFIX_BYTES`] bytes.
    pub prefix_hash: String,
    pub prefix_len: u64,
    /// Byte offset of the next unprocessed message (start of a `From ` line
    /// or the end of the file).
    pub last_complete_offset: u64,
    /// False when the scan stopped before EOF (for example the message limit
    /// was reached); the next scan continues at `last_complete_offset` even
    /// when size/mtime are unchanged.
    #[serde(default = "default_true")]
    pub reached_eof: bool,
}

fn default_true() -> bool {
    true
}

/// Durable state for an mbox / Thunderbird source (one cursor per file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxState {
    pub schema_version: u32,
    /// Canonicalized source root fingerprint the cursors belong to.
    pub root: String,
    pub files: BTreeMap<String, MboxCursor>,
}

impl Default for MailboxState {
    fn default() -> Self {
        Self {
            schema_version: MAIL_STATE_SCHEMA_VERSION,
            root: String::new(),
            files: BTreeMap::new(),
        }
    }
}

/// Per-file incremental cursor for EML trees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmlFileCursor {
    pub size: u64,
    pub mtime_unix_nanos: Option<i64>,
    /// SHA-256 hex of the file bytes (empty when `oversize` skipped it).
    pub sha256: String,
    /// True when the file exceeded `max_message_bytes` and was skipped.
    #[serde(default)]
    pub oversize: bool,
}

/// Durable state for an EML file/tree source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmlTreeState {
    pub schema_version: u32,
    /// Canonicalized source root fingerprint the cursors belong to.
    pub root: String,
    pub files: BTreeMap<String, EmlFileCursor>,
}

impl Default for EmlTreeState {
    fn default() -> Self {
        Self {
            schema_version: MAIL_STATE_SCHEMA_VERSION,
            root: String::new(),
            files: BTreeMap::new(),
        }
    }
}

/// Serialized source state tagged by source kind for generic callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "state", rename_all = "snake_case")]
pub enum MailSourceState {
    Mbox(MailboxState),
    Eml(EmlTreeState),
    Thunderbird(MailboxState),
}

impl Default for MailSourceState {
    fn default() -> Self {
        Self::Mbox(MailboxState::default())
    }
}

/// Outcome of a mailbox scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanOutcome<S = MailSourceState> {
    pub source_kind: MailSourceKind,
    pub source_path: String,
    pub messages: Vec<ParsedMailMessage>,
    pub new_state: S,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    /// Files whose cursors were reset to offset 0 (truncation/rotation/prefix).
    pub reset_files: Vec<String>,
    /// Files skipped because size/mtime (and cursor) were unchanged.
    pub unchanged_files: usize,
    /// Trailing incomplete mbox messages deferred until completed.
    pub deferred_partial_messages: usize,
    /// Complete messages skipped because they exceeded `max_message_bytes`.
    pub skipped_oversize_messages: usize,
}

/// Errors that prevent reading a source root at all.
#[derive(Debug, Error)]
pub enum MailSourceError {
    #[error("mail source path not found: {path}")]
    NotFound { path: PathBuf },

    #[error("not an .eml file: {path}")]
    NotEml { path: PathBuf },

    #[error("no mbox files found under: {path}")]
    NoMboxFiles { path: PathBuf },

    #[error("mail source path is not a file or directory: {path}")]
    UnsupportedPath { path: PathBuf },

    #[error("failed to read mail source {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

// ---------------------------------------------------------------------------
// Hashing / charset / decoding helpers
// ---------------------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn decode_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| byte as char).collect()
}

fn decode_windows_1252(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        let ch = match byte {
            0x80 => '\u{20ac}',
            0x81 => '\u{fffd}',
            0x82 => '\u{201a}',
            0x83 => '\u{0192}',
            0x84 => '\u{201e}',
            0x85 => '\u{2026}',
            0x86 => '\u{2020}',
            0x87 => '\u{2021}',
            0x88 => '\u{02c6}',
            0x89 => '\u{2030}',
            0x8a => '\u{0160}',
            0x8b => '\u{2039}',
            0x8c => '\u{0152}',
            0x8d => '\u{fffd}',
            0x8e => '\u{017d}',
            0x8f => '\u{fffd}',
            0x90 => '\u{fffd}',
            0x91 => '\u{2018}',
            0x92 => '\u{2019}',
            0x93 => '\u{201c}',
            0x94 => '\u{201d}',
            0x95 => '\u{2022}',
            0x96 => '\u{2013}',
            0x97 => '\u{2014}',
            0x98 => '\u{02dc}',
            0x99 => '\u{2122}',
            0x9a => '\u{0161}',
            0x9b => '\u{203a}',
            0x9c => '\u{0153}',
            0x9d => '\u{fffd}',
            0x9e => '\u{017e}',
            0x9f => '\u{0178}',
            other => other as char,
        };
        out.push(ch);
    }
    out
}

fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    let normalized = charset
        .unwrap_or("utf-8")
        .trim()
        .trim_matches('"')
        .trim()
        .to_ascii_lowercase();
    let name = normalized.split('*').next().unwrap_or("");
    match name {
        "" | "utf-8" | "utf8" | "us-ascii" | "ascii" | "ansi_x3.4-1968" => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        "iso-8859-1" | "iso8859-1" | "iso_8859-1" | "latin1" | "latin-1" | "l1" => {
            decode_latin1(bytes)
        }
        "windows-1252" | "cp1252" | "win-1252" | "windows1252" => decode_windows_1252(bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn decode_header_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => decode_latin1(bytes),
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Bounded tolerant base64 decoder. Ignores whitespace/invalid bytes, stops at
/// `=`, and returns `(bytes, truncated)`.
fn decode_base64(input: &[u8], limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(input.len().min(limit).saturating_mul(3) / 4);
    let mut group = [0u8; 4];
    let mut group_len = 0usize;
    let mut truncated = false;

    let push = |byte: u8, out: &mut Vec<u8>, truncated: &mut bool| -> bool {
        if out.len() >= limit {
            *truncated = true;
            return false;
        }
        out.push(byte);
        true
    };

    for &byte in input {
        if byte == b'=' {
            break;
        }
        let Some(value) = base64_value(byte) else {
            continue;
        };
        group[group_len] = value;
        group_len += 1;
        if group_len == 4 {
            let b0 = (group[0] << 2) | (group[1] >> 4);
            let b1 = (group[1] << 4) | (group[2] >> 2);
            let b2 = (group[2] << 6) | group[3];
            if !push(b0, &mut out, &mut truncated) {
                return (out, truncated);
            }
            if !push(b1, &mut out, &mut truncated) {
                return (out, truncated);
            }
            if !push(b2, &mut out, &mut truncated) {
                return (out, truncated);
            }
            group_len = 0;
        }
    }
    if group_len == 2 {
        let b0 = (group[0] << 2) | (group[1] >> 4);
        let _ = push(b0, &mut out, &mut truncated);
    } else if group_len == 3 {
        let b0 = (group[0] << 2) | (group[1] >> 4);
        let b1 = (group[1] << 4) | (group[2] >> 2);
        if push(b0, &mut out, &mut truncated) {
            let _ = push(b1, &mut out, &mut truncated);
        }
    }
    (out, truncated)
}

/// Bounded tolerant quoted-printable decoder.
fn decode_quoted_printable(input: &[u8], limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(input.len().min(limit));
    let mut truncated = false;
    let mut i = 0usize;
    let push = |byte: u8, out: &mut Vec<u8>, truncated: &mut bool| -> bool {
        if out.len() >= limit {
            *truncated = true;
            return false;
        }
        out.push(byte);
        true
    };
    while i < input.len() {
        let byte = input[i];
        if byte == b'=' {
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 2 < input.len() {
                if let (Some(hi), Some(lo)) = (hex_value(input[i + 1]), hex_value(input[i + 2])) {
                    if !push((hi << 4) | lo, &mut out, &mut truncated) {
                        return (out, truncated);
                    }
                    i += 3;
                    continue;
                }
            }
            if !push(b'=', &mut out, &mut truncated) {
                return (out, truncated);
            }
            i += 1;
        } else {
            if !push(byte, &mut out, &mut truncated) {
                return (out, truncated);
            }
            i += 1;
        }
    }
    (out, truncated)
}

fn decode_transfer(input: &[u8], encoding: &str, limit: usize) -> (Vec<u8>, bool, Option<String>) {
    match encoding {
        "" | "7bit" | "8bit" | "binary" => {
            if input.len() > limit {
                (input[..limit].to_vec(), true, None)
            } else {
                (input.to_vec(), false, None)
            }
        }
        "quoted-printable" => {
            let (bytes, truncated) = decode_quoted_printable(input, limit);
            (bytes, truncated, None)
        }
        "base64" => {
            let (bytes, truncated) = decode_base64(input, limit);
            (bytes, truncated, None)
        }
        other => {
            let error = Some(format!("unknown content-transfer-encoding: {other}"));
            if input.len() > limit {
                (input[..limit].to_vec(), true, error)
            } else {
                (input.to_vec(), false, error)
            }
        }
    }
}

fn decoded_payload_size(input: &[u8], encoding: &str) -> u64 {
    match encoding {
        "base64" => {
            let mut symbols = 0u64;
            for &byte in input {
                if byte == b'=' {
                    break;
                }
                if base64_value(byte).is_some() {
                    symbols += 1;
                }
            }
            (symbols / 4) * 3
                + match symbols % 4 {
                    2 => 1,
                    3 => 2,
                    _ => 0,
                }
        }
        "quoted-printable" => {
            let mut size = 0u64;
            let mut i = 0usize;
            while i < input.len() {
                if input[i] == b'=' {
                    if i + 1 < input.len() && input[i + 1] == b'\n' {
                        i += 2;
                        continue;
                    }
                    if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                        i += 3;
                        continue;
                    }
                    if i + 2 < input.len()
                        && hex_value(input[i + 1]).is_some()
                        && hex_value(input[i + 2]).is_some()
                    {
                        size += 1;
                        i += 3;
                        continue;
                    }
                    size += 1;
                    i += 1;
                } else {
                    size += 1;
                    i += 1;
                }
            }
            size
        }
        _ => input.len() as u64,
    }
}

fn decode_q_word(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    out
}

fn decode_encoded_word(input: &str, start: usize) -> Option<(String, usize)> {
    let rest = input.get(start..)?;
    if !rest.starts_with("=?") {
        return None;
    }
    let inner_start = start + 2;
    let close_rel = input.get(inner_start..)?.find("?=")?;
    let inner = &input[inner_start..inner_start + close_rel];
    let mut parts = inner.splitn(3, '?');
    let charset = parts.next()?;
    let encoding = parts.next()?;
    let text = parts.next()?;
    if charset.is_empty() || encoding.len() != 1 || text.contains('?') {
        return None;
    }
    let decoded_bytes = match encoding.as_bytes()[0].to_ascii_uppercase() {
        b'B' => {
            let (bytes, _) = decode_base64(text.as_bytes(), text.len().saturating_add(4));
            bytes
        }
        b'Q' => decode_q_word(text.as_bytes()),
        _ => return None,
    };
    let decoded = decode_charset(&decoded_bytes, Some(charset));
    Some((decoded, inner_start + close_rel + 2))
}

fn collapse_horizontal_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.trim().chars() {
        if ch == ' ' || ch == '\t' || ch == '\r' || ch == '\n' {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Decode RFC 2047 encoded words and normalize header whitespace.
pub fn decode_header_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut i = 0usize;
    let mut previous_was_encoded = false;
    while i < value.len() {
        let Some(rel) = value[i..].find("=?") else {
            out.push_str(&value[i..]);
            break;
        };
        let start = i + rel;
        let literal = &value[i..start];
        if !literal.is_empty() {
            if previous_was_encoded
                && literal
                    .chars()
                    .all(|ch| ch == ' ' || ch == '\t' || ch == '\r' || ch == '\n')
                && value[start..].starts_with("=?")
            {
                // RFC 2047: whitespace between adjacent encoded words is ignored.
            } else {
                out.push_str(literal);
            }
        }
        if let Some((decoded, end)) = decode_encoded_word(value, start) {
            out.push_str(&decoded);
            i = end;
            previous_was_encoded = true;
        } else {
            out.push_str("=?");
            i = start + 2;
            previous_was_encoded = false;
        }
    }
    collapse_horizontal_whitespace(&out)
}

/// Clean a Message-ID header value (legacy `clean_message_id`).
pub fn clean_message_id(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let cleaned = match find_first_angle_content(value) {
        Some(inner) => inner,
        None => value.trim_matches('<').trim_matches('>').trim(),
    };
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_owned())
    }
}

fn find_first_angle_content(value: &str) -> Option<&str> {
    let start = value.find('<')?;
    let rest = &value[start + 1..];
    let end = rest.find('>')?;
    Some(&rest[..end])
}

fn extract_reference_ids(value: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut has_angle = false;
    let bytes = value.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            has_angle = true;
            if let Some(rel_end) = value[i + 1..].find('>') {
                let inner = value[i + 1..i + 1 + rel_end].trim();
                if !inner.is_empty() && !inner.contains('<') {
                    found.push(inner.to_owned());
                }
                i = i + 1 + rel_end + 1;
                continue;
            }
        }
        i += 1;
    }
    if !has_angle {
        for token in value.split_whitespace() {
            let identifier = token.trim().trim_matches('<').trim_matches('>');
            if identifier.contains('@') && !identifier.is_empty() {
                found.push(identifier.to_owned());
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------
// Header parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct HeaderSection {
    headers: Vec<(String, String)>,
    body_start: usize,
    errors: Vec<String>,
    truncated: bool,
}

impl HeaderSection {
    fn first(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

fn parse_header_section(raw: &[u8], options: &MailParseOptions) -> HeaderSection {
    let mut section = HeaderSection::default();
    let mut pos = 0usize;
    let mut header_bytes = 0usize;
    let mut header_bytes_reported = false;
    let mut header_count_reported = false;
    let mut current_name: Option<String> = None;
    let mut current_value = String::new();
    let mut current_stored = false;

    let flush_current = |section: &mut HeaderSection,
                         current_name: &mut Option<String>,
                         current_value: &mut String,
                         current_stored: &mut bool| {
        if let Some(name) = current_name.take() {
            if *current_stored {
                section.headers.push((name, std::mem::take(current_value)));
            }
            current_value.clear();
            *current_stored = false;
        }
    };

    while pos < raw.len() {
        let line_start = pos;
        let Some(rel_end) = raw[pos..].iter().position(|&b| b == b'\n') else {
            pos = raw.len();
            let line = &raw[line_start..];
            let content = strip_cr(line);
            if content.is_empty() {
                flush_current(
                    &mut section,
                    &mut current_name,
                    &mut current_value,
                    &mut current_stored,
                );
                section.body_start = pos;
                return section;
            }
            // Header-only message without a blank line: record and stop.
            process_header_line(
                &mut section,
                &mut current_name,
                &mut current_value,
                &mut current_stored,
                &mut header_bytes,
                &mut header_bytes_reported,
                &mut header_count_reported,
                content,
                options,
            );
            flush_current(
                &mut section,
                &mut current_name,
                &mut current_value,
                &mut current_stored,
            );
            section.body_start = pos;
            if !section.headers.is_empty() {
                section
                    .errors
                    .push("missing header/body separator".to_owned());
                section.truncated = true;
            }
            return section;
        };
        let line_end = pos + rel_end + 1;
        let line = &raw[pos..line_end];
        let content = strip_cr(&line[..line.len() - 1]);
        if content.is_empty() {
            flush_current(
                &mut section,
                &mut current_name,
                &mut current_value,
                &mut current_stored,
            );
            section.body_start = line_end;
            return section;
        }
        // A body-only malformed message with no headers at all: recover by
        // treating the first non-header line as body.
        if section.headers.is_empty()
            && current_name.is_none()
            && !content.starts_with(b" ")
            && !content.starts_with(b"\t")
            && !content.contains(&b':')
        {
            section.body_start = line_start;
            section
                .errors
                .push("missing headers; treating message as body".to_owned());
            return section;
        }
        process_header_line(
            &mut section,
            &mut current_name,
            &mut current_value,
            &mut current_stored,
            &mut header_bytes,
            &mut header_bytes_reported,
            &mut header_count_reported,
            content,
            options,
        );
        pos = line_end;
    }
    flush_current(
        &mut section,
        &mut current_name,
        &mut current_value,
        &mut current_stored,
    );
    section.body_start = raw.len();
    if !section.headers.is_empty() {
        section
            .errors
            .push("missing header/body separator".to_owned());
        section.truncated = true;
    }
    section
}

fn strip_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

#[allow(clippy::too_many_arguments)]
fn process_header_line(
    section: &mut HeaderSection,
    current_name: &mut Option<String>,
    current_value: &mut String,
    current_stored: &mut bool,
    header_bytes: &mut usize,
    header_bytes_reported: &mut bool,
    header_count_reported: &mut bool,
    content: &[u8],
    options: &MailParseOptions,
) {
    *header_bytes = header_bytes.saturating_add(content.len() + 1);
    let within_budget = *header_bytes <= options.max_header_bytes;
    if !within_budget && !*header_bytes_reported {
        *header_bytes_reported = true;
        section.truncated = true;
        section.errors.push(format!(
            "header section exceeds {} bytes",
            options.max_header_bytes
        ));
    }

    if content.starts_with(b" ") || content.starts_with(b"\t") {
        if let Some(name) = current_name.as_ref() {
            if *current_stored && within_budget {
                let continuation = decode_header_bytes(trim_ascii(content));
                if !continuation.is_empty() {
                    current_value.push(' ');
                    current_value.push_str(&continuation);
                }
            }
            let _ = name;
        } else {
            section
                .errors
                .push("continuation line without a header".to_owned());
        }
        return;
    }

    // A new header terminates the previous one.
    if let Some(name) = current_name.take() {
        if *current_stored {
            section.headers.push((name, std::mem::take(current_value)));
        }
        current_value.clear();
        *current_stored = false;
    }

    let Some(colon) = content.iter().position(|&b| b == b':') else {
        section.errors.push(format!(
            "malformed header line: {}",
            decode_header_bytes(trim_ascii(content))
        ));
        return;
    };
    let name = decode_header_bytes(trim_ascii(&content[..colon])).to_ascii_lowercase();
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        section.errors.push(format!(
            "malformed header name: {}",
            decode_header_bytes(trim_ascii(&content[..colon]))
        ));
        return;
    }
    if section.headers.len() >= options.max_header_count {
        if !*header_count_reported {
            *header_count_reported = true;
            section.truncated = true;
            section
                .errors
                .push(format!("header count exceeds {}", options.max_header_count));
        }
        return;
    }
    let value = decode_header_bytes(trim_ascii(&content[colon + 1..]));
    if within_budget {
        *current_name = Some(name);
        *current_value = value;
        *current_stored = true;
    }
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && (bytes[start] == b' ' || bytes[start] == b'\t') {
        start += 1;
    }
    while end > start && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
        end -= 1;
    }
    &bytes[start..end]
}

// ---------------------------------------------------------------------------
// Address/date/HTML helpers
// ---------------------------------------------------------------------------

fn split_address_segments(value: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut escaped = false;
    let mut angle_depth = 0usize;
    let mut paren_depth = 0usize;
    for ch in value.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quote => {
                current.push(ch);
                escaped = true;
            }
            '"' => {
                in_quote = !in_quote;
                current.push(ch);
            }
            '<' if !in_quote => {
                angle_depth += 1;
                current.push(ch);
            }
            '>' if !in_quote && angle_depth > 0 => {
                angle_depth -= 1;
                current.push(ch);
            }
            '(' if !in_quote => {
                paren_depth += 1;
                current.push(ch);
            }
            ')' if !in_quote && paren_depth > 0 => {
                paren_depth -= 1;
                current.push(ch);
            }
            ',' | ';' if !in_quote && angle_depth == 0 && paren_depth == 0 => {
                segments.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

fn strip_comments(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut depth = 0usize;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            if depth == 0 {
                out.push(ch);
            }
            escaped = false;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                if depth == 0 {
                    out.push(ch);
                }
            }
            '(' => depth += 1,
            ')' => {
                if depth > 0 {
                    depth -= 1;
                } else {
                    out.push(ch);
                }
            }
            other => {
                if depth == 0 {
                    out.push(other);
                }
            }
        }
    }
    out
}

fn strip_group_prefix(segment: &str) -> &str {
    let mut in_quote = false;
    let mut angle = 0usize;
    for (index, ch) in segment.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            '<' if !in_quote => angle += 1,
            '>' if !in_quote && angle > 0 => angle -= 1,
            ':' if !in_quote && angle == 0 => {
                let prefix = &segment[..index];
                if !prefix.contains('@') {
                    return segment[index + 1..].trim();
                }
            }
            _ => {}
        }
    }
    segment.trim()
}

fn format_mailbox(segment: &str) -> Option<String> {
    let segment = strip_group_prefix(segment);
    if segment.is_empty() {
        return None;
    }
    let (mut display, mut address) = if let Some(open) = segment.rfind('<') {
        if let Some(close_rel) = segment[open + 1..].find('>') {
            let close = open + 1 + close_rel;
            let display = segment[..open].trim().trim_matches('"').trim().to_owned();
            let address = segment[open + 1..close].trim().to_owned();
            (display, address)
        } else {
            (String::new(), segment.trim().to_owned())
        }
    } else {
        (String::new(), segment.trim().to_owned())
    };
    if address.contains(':') {
        if let Some((_, rest)) = address.rsplit_once(':') {
            let rest = rest.trim();
            if rest.contains('@') {
                address = rest.to_owned();
            }
        }
    }
    if display.is_empty() && address.contains(char::is_whitespace) {
        let mut tokens = address.split_whitespace().collect::<Vec<_>>();
        if tokens.len() >= 2 {
            if let Some(last) = tokens.pop() {
                if last.contains('@') {
                    display = tokens.join(" ");
                    address = last.to_owned();
                }
            }
        }
    }
    let address = address.trim().trim_matches('"').trim();
    if address.is_empty() || !address.contains('@') || address.chars().any(char::is_whitespace) {
        return None;
    }
    let address = address.to_owned();
    display = collapse_horizontal_whitespace(&display);
    if display.is_empty() {
        return Some(address);
    }
    let needs_quotes = display
        .chars()
        .any(|ch| "()<>@,;:\\.[]".contains(ch) || ch.is_control());
    if needs_quotes {
        let escaped = display.replace('\\', "\\\\").replace('"', "\\\"");
        Some(format!("\"{escaped}\" <{address}>"))
    } else {
        Some(format!("{display} <{address}>"))
    }
}

fn format_address_headers(section: &HeaderSection, header: &str) -> String {
    let mut formatted = Vec::new();
    for value in section.all(header) {
        let decoded = decode_header_value(value);
        for segment in split_address_segments(&decoded) {
            if let Some(mailbox) = format_mailbox(&segment) {
                formatted.push(mailbox);
            }
        }
    }
    formatted.join(", ")
}

fn month_number(token: &str) -> Option<u32> {
    let lower = token.trim_matches(|ch: char| !ch.is_ascii_alphabetic());
    match lower.get(..3).unwrap_or("").to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn zone_offset_seconds(token: &str) -> Option<i64> {
    let token = token
        .trim()
        .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '+' && ch != '-');
    if token.is_empty() {
        return Some(0);
    }
    if let Some(sign) = token.chars().next().filter(|ch| *ch == '+' || *ch == '-') {
        let digits = &token[1..];
        if digits.len() == 4 && digits.chars().all(|ch| ch.is_ascii_digit()) {
            let hours: i64 = digits[..2].parse().ok()?;
            let minutes: i64 = digits[2..].parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let seconds = hours * 3600 + minutes * 60;
            return Some(if sign == '-' { -seconds } else { seconds });
        }
        return None;
    }
    let upper = token.to_ascii_uppercase();
    let hours = match upper.as_str() {
        "UT" | "GMT" | "UTC" | "Z" => 0,
        "EST" => -5,
        "EDT" => -4,
        "CST" => -6,
        "CDT" => -5,
        "MST" => -7,
        "MDT" => -6,
        "PST" => -8,
        "PDT" => -7,
        _ => return None,
    };
    Some(hours * 3600)
}

/// Parse an RFC 2822-style Date header into the legacy UTC timestamp string.
pub fn parse_mail_date(value: &str) -> Option<String> {
    let stripped = strip_comments(value);
    let tokens: Vec<&str> = stripped.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let mut index = 0usize;
    let first = tokens[0];
    if first.ends_with(',')
        || (first.chars().all(|ch| ch.is_ascii_alphabetic()) && tokens.len() > 1)
    {
        index = 1;
    }
    let day: u32 = tokens.get(index)?.trim().parse().ok()?;
    index += 1;
    let month = month_number(tokens.get(index)?)?;
    index += 1;
    let year_token = tokens.get(index)?.trim();
    let year_raw: i32 = year_token.parse().ok()?;
    index += 1;
    let year = if year_token.len() <= 2 {
        if year_raw < 50 {
            2000 + year_raw
        } else {
            1900 + year_raw
        }
    } else {
        year_raw
    };
    let time_token = tokens.get(index)?;
    index += 1;
    let mut time_parts = time_token.split(':');
    let hour: u32 = time_parts.next()?.parse().ok()?;
    let minute: u32 = time_parts.next()?.parse().ok()?;
    let second: u32 = match time_parts.next() {
        Some(part) => part
            .trim_end_matches(|ch: char| !ch.is_ascii_digit())
            .parse()
            .ok()?,
        None => 0,
    };
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let second = second.min(59);
    let offset = if let Some(zone) = tokens.get(index) {
        zone_offset_seconds(zone)?
    } else {
        0
    };
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = NaiveTime::from_hms_opt(hour, minute, second)?;
    let naive = NaiveDateTime::new(date, time);
    let fixed = FixedOffset::east_opt(offset as i32)?;
    let aware = fixed.from_local_datetime(&naive).single()?;
    let utc: DateTime<Utc> = aware.with_timezone(&Utc);
    Some(utc.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string())
}

fn unescape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_end) = input[i + 1..].find(';') {
                let entity = &input[i + 1..i + 1 + rel_end];
                if !entity.is_empty() && entity.len() <= 32 && !entity.contains('&') {
                    if let Some(replacement) = decode_html_entity(entity) {
                        out.push_str(&replacement);
                        i = i + 1 + rel_end + 1;
                        continue;
                    }
                }
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_html_entity(entity: &str) -> Option<String> {
    if let Some(numeric) = entity.strip_prefix('#') {
        let value = if let Some(hex) = numeric.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            numeric.parse::<u32>().ok()?
        };
        let ch = char::from_u32(value)
            .filter(|ch| *ch != '\0')
            .unwrap_or('\u{fffd}');
        return Some(ch.to_string());
    }
    let replacement = match entity {
        "amp" | "AMP" => "&",
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "copy" | "COPY" => "\u{a9}",
        "reg" | "REG" => "\u{ae}",
        "trade" => "\u{2122}",
        "hellip" => "\u{2026}",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201c}",
        "rdquo" => "\u{201d}",
        "bull" => "\u{2022}",
        "middot" => "\u{b7}",
        "euro" => "\u{20ac}",
        "pound" => "\u{a3}",
        "yen" => "\u{a5}",
        "sect" => "\u{a7}",
        "deg" => "\u{b0}",
        "plusmn" => "\u{b1}",
        "times" => "\u{d7}",
        "divide" => "\u{f7}",
        "laquo" => "\u{ab}",
        "raquo" => "\u{bb}",
        "shy" => "\u{ad}",
        "zwj" => "\u{200d}",
        "zwnj" => "\u{200c}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "Auml" => "\u{c4}",
        "auml" => "\u{e4}",
        "Ouml" => "\u{d6}",
        "ouml" => "\u{f6}",
        "Uuml" => "\u{dc}",
        "uuml" => "\u{fc}",
        "szlig" => "\u{df}",
        "Eacute" => "\u{c9}",
        "eacute" => "\u{e9}",
        "Ccedil" => "\u{c7}",
        "ccedil" => "\u{e7}",
        _ => return None,
    };
    Some(replacement.to_owned())
}

fn collapse_all_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn html_to_text(html: &str) -> String {
    let mut stripped = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(rel_end) = html[i + 1..].find('>') {
                stripped.push(' ');
                i = i + 1 + rel_end + 1;
                continue;
            }
        }
        let Some(ch) = html[i..].chars().next() else {
            break;
        };
        stripped.push(ch);
        i += ch.len_utf8();
    }
    collapse_all_whitespace(&unescape_html(&stripped))
}

// ---------------------------------------------------------------------------
// MIME parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct PartMeta {
    content_type: String,
    main_type: String,
    sub_type: String,
    charset: Option<String>,
    boundary: Option<String>,
    transfer_encoding: String,
    disposition: Option<String>,
    filename: Option<String>,
}

fn parse_parameters(value: &str) -> (String, Vec<(String, String)>) {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quote => {
                current.push(ch);
                escaped = true;
            }
            '"' => {
                in_quote = !in_quote;
                current.push(ch);
            }
            ';' if !in_quote => parts.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    parts.push(current);
    let token = parts
        .first()
        .map(|part| part.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut params = Vec::new();
    for part in parts.iter().skip(1) {
        let Some((key, raw_value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let raw_value = raw_value.trim();
        let value = if let Some(stripped) = raw_value.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = stripped.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                } else if ch == '"' {
                    break;
                } else {
                    out.push(ch);
                }
            }
            out
        } else {
            raw_value.to_owned()
        };
        if !key.is_empty() {
            params.push((key, value));
        }
    }
    (token, params)
}

fn param_value<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn decode_rfc2231(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    let encoded = parts.next()?;
    let mut bytes = Vec::with_capacity(encoded.len());
    let raw = encoded.as_bytes();
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let (Some(hi), Some(lo)) = (hex_value(raw[i + 1]), hex_value(raw[i + 2])) {
                bytes.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    Some(decode_charset(&bytes, Some(charset)))
}

fn parse_content_type(
    header: Option<&str>,
    disposition_header: Option<&str>,
    errors: &mut Vec<String>,
) -> PartMeta {
    let mut meta = PartMeta {
        content_type: "text/plain".to_owned(),
        main_type: "text".to_owned(),
        sub_type: "plain".to_owned(),
        ..PartMeta::default()
    };
    if let Some(value) = header {
        let (token, params) = parse_parameters(value);
        if let Some((main, sub)) = token.split_once('/') {
            let main = main.trim();
            let sub = sub.trim();
            if !main.is_empty() && !sub.is_empty() {
                meta.main_type = main.to_ascii_lowercase();
                meta.sub_type = sub.to_ascii_lowercase();
                meta.content_type = format!("{}/{}", meta.main_type, meta.sub_type);
            } else {
                errors.push(format!("invalid Content-Type: {}", value.trim()));
            }
        } else if !token.is_empty() {
            errors.push(format!("invalid Content-Type: {}", value.trim()));
        }
        meta.charset = param_value(&params, "charset").map(str::to_owned);
        meta.boundary = param_value(&params, "boundary").map(str::to_owned);
        if let Some(name) = param_value(&params, "name") {
            meta.filename = Some(decode_header_value(name));
        }
        if let Some(name) = param_value(&params, "name*") {
            if let Some(decoded) = decode_rfc2231(name) {
                meta.filename = Some(decoded);
            }
        }
    }
    if let Some(value) = disposition_header {
        let (token, params) = parse_parameters(value);
        if !token.is_empty() {
            meta.disposition = Some(token);
        }
        if let Some(filename) = param_value(&params, "filename") {
            meta.filename = Some(decode_header_value(filename));
        }
        if let Some(filename) = param_value(&params, "filename*") {
            if let Some(decoded) = decode_rfc2231(filename) {
                meta.filename = Some(decoded);
            }
        }
    }
    meta
}

fn trim_attachment_filename(
    filename: Option<String>,
    max_bytes: usize,
    errors: &mut Vec<String>,
    truncated: &mut bool,
) -> Option<String> {
    let filename = filename?;
    if filename.len() <= max_bytes {
        return Some(filename);
    }
    *truncated = true;
    errors.push(format!(
        "attachment filename exceeds {max_bytes} bytes; truncated"
    ));
    let mut end = max_bytes;
    while end > 0 && !filename.is_char_boundary(end) {
        end -= 1;
    }
    Some(filename[..end].to_owned())
}

fn split_multipart_parts<'a>(
    body: &'a [u8],
    boundary: &str,
    errors: &mut Vec<String>,
) -> Vec<&'a [u8]> {
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();
    let closing = format!("--{boundary}--");
    let closing_bytes = closing.as_bytes();
    let mut parts = Vec::new();
    let mut current_start: Option<usize> = None;
    let mut pos = 0usize;
    let mut saw_boundary = false;
    let mut closed = false;

    while pos <= body.len() {
        let line_start = pos;
        let line_end = match body[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => pos + rel + 1,
            None => body.len(),
        };
        if pos == body.len() && body.is_empty() {
            break;
        }
        let line = &body[line_start..line_end];
        let content = strip_cr(line.strip_suffix(b"\n").unwrap_or(line));
        let trimmed = {
            let mut end = content.len();
            while end > 0 && (content[end - 1] == b' ' || content[end - 1] == b'\t') {
                end -= 1;
            }
            &content[..end]
        };
        let is_closing = trimmed == closing_bytes;
        let is_delimiter = is_closing
            || (trimmed.starts_with(marker_bytes) && trimmed.len() == marker_bytes.len());
        if is_delimiter {
            saw_boundary = true;
            if let Some(start) = current_start.take() {
                let mut end = line_start;
                if end > start && body[end - 1] == b'\n' {
                    end -= 1;
                    if end > start && body[end - 1] == b'\r' {
                        end -= 1;
                    }
                }
                parts.push(&body[start..end]);
            }
            if is_closing {
                closed = true;
                break;
            }
            current_start = Some(line_end);
            pos = line_end;
            if line_end == line_start && pos >= body.len() {
                break;
            }
            continue;
        }
        if line_end == body.len() {
            break;
        }
        pos = line_end;
    }

    if let Some(start) = current_start {
        if !closed {
            errors.push(format!("multipart missing closing boundary --{boundary}--"));
            let mut end = body.len();
            if end > start && body[end - 1] == b'\n' {
                end -= 1;
                if end > start && body[end - 1] == b'\r' {
                    end -= 1;
                }
            }
            if end >= start {
                parts.push(&body[start..end]);
            }
        }
    } else if !saw_boundary {
        errors.push(format!("multipart boundary not found: --{boundary}"));
    }
    parts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextTarget {
    Plain,
    Html,
}

struct MimeCollector<'a> {
    options: &'a MailParseOptions,
    errors: Vec<String>,
    truncated: bool,
    plain_parts: Vec<String>,
    html_parts: Vec<String>,
    attachments: Vec<MailAttachment>,
    part_count: usize,
    attachment_limit_reported: bool,
    part_limit_reported: bool,
    body_limit_reported: bool,
    remaining_body_bytes: usize,
}

impl<'a> MimeCollector<'a> {
    fn new(options: &'a MailParseOptions) -> Self {
        Self {
            options,
            errors: Vec::new(),
            truncated: false,
            plain_parts: Vec::new(),
            html_parts: Vec::new(),
            attachments: Vec::new(),
            part_count: 0,
            attachment_limit_reported: false,
            part_limit_reported: false,
            body_limit_reported: false,
            remaining_body_bytes: options.max_body_bytes,
        }
    }

    fn append_text(&mut self, target: TextTarget, text: String) {
        if text.is_empty() {
            return;
        }
        let mut text = text;
        if text.len() > self.remaining_body_bytes {
            self.truncated = true;
            if !self.body_limit_reported {
                self.body_limit_reported = true;
                self.errors.push(format!(
                    "decoded body exceeds {} bytes; truncated",
                    self.options.max_body_bytes
                ));
            }
            let mut end = self.remaining_body_bytes;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            self.remaining_body_bytes = 0;
        } else {
            self.remaining_body_bytes -= text.len();
        }
        match target {
            TextTarget::Plain => self.plain_parts.push(text),
            TextTarget::Html => self.html_parts.push(text),
        }
    }

    fn collect_part(
        &mut self,
        raw: &[u8],
        depth: usize,
        is_root: bool,
        root_headers: Option<(&HeaderSection, usize)>,
        force_plain_fallback: bool,
    ) {
        let headers_owned;
        let headers: &HeaderSection = if let Some((headers, _)) = root_headers {
            headers
        } else {
            headers_owned = parse_header_section(raw, self.options);
            for error in &headers_owned.errors {
                self.errors.push(format!("part header: {error}"));
            }
            if headers_owned.truncated {
                self.truncated = true;
            }
            &headers_owned
        };
        let body_start = root_headers
            .map(|(_, body_start)| body_start)
            .unwrap_or(headers.body_start)
            .min(raw.len());
        let body = &raw[body_start..];

        let mut meta_errors = Vec::new();
        let mut meta = parse_content_type(
            headers.first("content-type"),
            headers.first("content-disposition"),
            &mut meta_errors,
        );
        self.errors.extend(meta_errors);

        let transfer_encoding = headers
            .first("content-transfer-encoding")
            .map(|value| {
                value
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        meta.transfer_encoding = transfer_encoding;

        if meta.main_type == "multipart" && !meta.sub_type.is_empty() {
            if depth >= self.options.max_mime_depth {
                self.truncated = true;
                self.errors.push(format!(
                    "MIME depth exceeds {}; part ignored",
                    self.options.max_mime_depth
                ));
                return;
            }
            let Some(boundary) = meta.boundary.clone().filter(|value| !value.is_empty()) else {
                self.truncated = true;
                self.errors
                    .push("multipart part missing boundary; treating body as text".to_owned());
                let (decoded, cte_truncated, cte_error) =
                    decode_transfer(body, &meta.transfer_encoding, self.options.max_body_bytes);
                if let Some(error) = cte_error {
                    self.errors.push(error);
                }
                if cte_truncated {
                    self.truncated = true;
                }
                let text = decode_charset(&decoded, meta.charset.as_deref());
                self.append_text(TextTarget::Plain, text);
                return;
            };
            let parts = split_multipart_parts(body, &boundary, &mut self.errors);
            if parts.is_empty() {
                // Malformed multipart with no usable parts: recover the body
                // as plain text if it has content.
                if !body.is_empty() {
                    self.truncated = true;
                    let (decoded, cte_truncated, cte_error) =
                        decode_transfer(body, &meta.transfer_encoding, self.options.max_body_bytes);
                    if let Some(error) = cte_error {
                        self.errors.push(error);
                    }
                    if cte_truncated {
                        self.truncated = true;
                    }
                    let text = decode_charset(&decoded, meta.charset.as_deref());
                    self.append_text(TextTarget::Plain, text);
                }
                return;
            }
            for part in parts {
                if self.part_count >= self.options.max_mime_parts {
                    self.truncated = true;
                    if !self.part_limit_reported {
                        self.part_limit_reported = true;
                        self.errors.push(format!(
                            "MIME part count exceeds {}; extra parts ignored",
                            self.options.max_mime_parts
                        ));
                    }
                    break;
                }
                self.part_count += 1;
                self.collect_part(part, depth + 1, false, None, false);
            }
            return;
        }

        let target = if force_plain_fallback || meta.content_type == "text/plain" {
            Some(TextTarget::Plain)
        } else if meta.content_type == "text/html" {
            Some(TextTarget::Html)
        } else if is_root {
            // Legacy behavior for a non-multipart root: anything that is not
            // text/html is decoded as plain text.
            Some(TextTarget::Plain)
        } else {
            None
        };

        let is_attachment = meta.disposition.as_deref() == Some("attachment")
            || meta.filename.is_some()
            || (meta.main_type != "text" && meta.main_type != "multipart");
        if is_attachment {
            if self.attachments.len() >= self.options.max_attachments {
                if !self.attachment_limit_reported {
                    self.attachment_limit_reported = true;
                    self.truncated = true;
                    self.errors.push(format!(
                        "attachment count exceeds {}; extra metadata ignored",
                        self.options.max_attachments
                    ));
                }
            } else {
                let filename = trim_attachment_filename(
                    meta.filename.clone(),
                    self.options.max_attachment_filename_bytes,
                    &mut self.errors,
                    &mut self.truncated,
                );
                let size = decoded_payload_size(body, &meta.transfer_encoding);
                self.attachments.push(MailAttachment {
                    filename,
                    content_type: meta.content_type.clone(),
                    disposition: meta.disposition.clone(),
                    size,
                });
            }
        }

        if let Some(target) = target {
            if self.remaining_body_bytes == 0 {
                if !body.is_empty() {
                    self.truncated = true;
                    if !self.body_limit_reported {
                        self.body_limit_reported = true;
                        self.errors.push(format!(
                            "decoded body exceeds {} bytes; truncated",
                            self.options.max_body_bytes
                        ));
                    }
                }
                return;
            }
            let (decoded, cte_truncated, cte_error) =
                decode_transfer(body, &meta.transfer_encoding, self.options.max_body_bytes);
            if let Some(error) = cte_error {
                self.errors.push(error);
            }
            if cte_truncated {
                self.truncated = true;
                if !self.body_limit_reported {
                    self.body_limit_reported = true;
                    self.errors.push(format!(
                        "decoded body exceeds {} bytes; truncated",
                        self.options.max_body_bytes
                    ));
                }
            }
            let text = decode_charset(&decoded, meta.charset.as_deref());
            self.append_text(target, text);
        }
    }

    fn finish(self) -> (String, Vec<MailAttachment>, Vec<String>, bool) {
        let mut plain = Vec::new();
        for part in &self.plain_parts {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                plain.push(trimmed);
            }
        }
        let body = if !plain.is_empty() {
            plain.join("\n")
        } else {
            let raw_html = self.html_parts.join("\n");
            if raw_html.is_empty() {
                String::new()
            } else {
                html_to_text(&raw_html)
            }
        };
        (body, self.attachments, self.errors, self.truncated)
    }
}

fn parse_raw_message(
    raw_message: &RawMailMessage,
    options: &MailParseOptions,
) -> ParsedMailMessage {
    parse_raw_message_owned(raw_message.clone(), options)
}

fn parse_raw_message_owned(
    raw_message: RawMailMessage,
    options: &MailParseOptions,
) -> ParsedMailMessage {
    let raw_sha256 = if raw_message.raw_sha256.is_empty() {
        sha256_hex(&raw_message.raw)
    } else {
        raw_message.raw_sha256.clone()
    };
    let raw_size = raw_message.raw.len() as u64;
    let mut errors = Vec::new();
    let mut truncated = false;
    let parse_slice: &[u8] = if raw_message.raw.len() > options.max_message_bytes {
        truncated = true;
        errors.push(format!(
            "message exceeds {} bytes; truncated for parsing",
            options.max_message_bytes
        ));
        &raw_message.raw[..options.max_message_bytes]
    } else {
        &raw_message.raw
    };

    let root_headers = parse_header_section(parse_slice, options);
    if root_headers.truncated {
        truncated = true;
    }
    errors.extend(root_headers.errors.iter().cloned());

    let subject = root_headers
        .first("subject")
        .map(decode_header_value)
        .unwrap_or_default();
    let from = format_address_headers(&root_headers, "from");
    let to = format_address_headers(&root_headers, "to");
    let cc = format_address_headers(&root_headers, "cc");
    let date_raw = root_headers.first("date").unwrap_or("").trim().to_owned();
    let date_utc = if date_raw.is_empty() {
        None
    } else {
        let parsed = parse_mail_date(&date_raw);
        if parsed.is_none() {
            errors.push(format!("invalid Date header: {date_raw}"));
        }
        parsed
    };
    let message_id = root_headers.first("message-id").and_then(clean_message_id);

    let mut references = Vec::new();
    for value in root_headers.all("references") {
        for id in extract_reference_ids(value) {
            if !references.contains(&id) {
                references.push(id);
            }
        }
    }
    let mut in_reply_to_ids = Vec::new();
    for value in root_headers.all("in-reply-to") {
        for id in extract_reference_ids(value) {
            if !in_reply_to_ids.contains(&id) {
                in_reply_to_ids.push(id);
            }
        }
    }
    let in_reply_to = in_reply_to_ids.first().cloned();
    let mut thread_references = references.clone();
    for id in in_reply_to_ids {
        if !thread_references.contains(&id) {
            thread_references.push(id);
        }
    }

    let mut meta_errors = Vec::new();
    let root_meta = parse_content_type(
        root_headers.first("content-type"),
        root_headers.first("content-disposition"),
        &mut meta_errors,
    );
    errors.extend(meta_errors);

    let mut collector = MimeCollector::new(options);
    collector.collect_part(
        parse_slice,
        0,
        true,
        Some((&root_headers, root_headers.body_start)),
        false,
    );
    let (body, attachments, collector_errors, collector_truncated) = collector.finish();
    errors.extend(collector_errors);
    if collector_truncated {
        truncated = true;
    }
    // Root Content-Type is authoritative for metadata; collector reparsed it
    // for the same headers, so use the parsed root meta.
    let content_type = root_meta.content_type;
    let status = if errors.is_empty() {
        ParseStatus::Ok
    } else {
        ParseStatus::Recovered
    };
    let mut parse_errors = Vec::new();
    for error in errors {
        if !parse_errors.contains(&error) {
            parse_errors.push(error);
        }
    }
    ParsedMailMessage {
        source_kind: raw_message.source_kind,
        source_path: raw_message.source_path,
        source_file: raw_message.source_file,
        offset: raw_message.offset,
        source_key: raw_message.source_key,
        raw: raw_message.raw,
        raw_sha256,
        raw_size,
        subject,
        from,
        to,
        cc,
        date_raw,
        date_utc,
        message_id,
        references,
        in_reply_to,
        thread_references,
        content_type,
        body,
        attachments,
        parse_errors,
        status,
        truncated,
    }
}

// ---------------------------------------------------------------------------
// File identity / traversal helpers
// ---------------------------------------------------------------------------

fn mtime_unix_nanos(metadata: &fs::Metadata) -> Option<i64> {
    let modified = metadata.modified().ok()?;
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => {
            let nanos = i128::from(duration.as_secs()) * 1_000_000_000
                + i128::from(duration.subsec_nanos());
            i64::try_from(nanos).ok()
        }
        Err(error) => {
            let duration = error.duration();
            let nanos = -(i128::from(duration.as_secs()) * 1_000_000_000
                + i128::from(duration.subsec_nanos()));
            i64::try_from(nanos).ok()
        }
    }
}

fn file_identity(_path: &Path, metadata: &fs::Metadata) -> (String, Option<u64>, Option<u64>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dev = metadata.dev();
        let inode = metadata.ino();
        (format!("{dev}:{inode}"), Some(dev), Some(inode))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        let fingerprint = fs::canonicalize(_path)
            .unwrap_or_else(|_| _path.to_path_buf())
            .to_string_lossy()
            .into_owned();
        (fingerprint, None, None)
    }
}

fn source_root_fingerprint(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn relative_key(base: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(base).unwrap_or(path);
    let mut parts = Vec::new();
    for component in relative.components() {
        parts.push(component.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    } else {
        parts.join("/")
    }
}

fn is_hidden_name(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy().starts_with('.'))
        .unwrap_or(false)
}

fn has_msf_suffix(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("msf"))
        .unwrap_or(false)
}

fn has_eml_suffix(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("eml"))
        .unwrap_or(false)
}

fn looks_like_mbox(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut prefix = [0u8; 5];
    let mut filled = 0usize;
    while filled < prefix.len() {
        match file.read(&mut prefix[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(_) => return false,
        }
    }
    filled == 5 && &prefix == b"From "
}

struct WalkResult {
    files: Vec<PathBuf>,
    truncated: bool,
    errors: Vec<String>,
}

fn walk_files(
    root: &Path,
    max_files: usize,
    depth: usize,
    visited: &mut usize,
    max_visited: usize,
    result: &mut WalkResult,
) {
    if depth > 64 || *visited >= max_visited {
        result.truncated = true;
        return;
    }
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            result
                .errors
                .push(format!("cannot read directory {}: {error}", root.display()));
            return;
        }
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        paths.push(entry.path());
    }
    paths.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    for path in paths {
        if *visited >= max_visited {
            result.truncated = true;
            return;
        }
        if is_hidden_name(&path) {
            continue;
        }
        let Ok(file_type) = fs::symlink_metadata(&path).map(|meta| meta.file_type()) else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            walk_files(&path, max_files, depth + 1, visited, max_visited, result);
            if result.truncated {
                return;
            }
        } else if file_type.is_file() {
            *visited += 1;
            if result.files.len() < max_files {
                result.files.push(path);
            } else {
                result.truncated = true;
                return;
            }
        }
    }
}

fn discover_files(
    root: &Path,
    options: &MailScanOptions,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> Result<Vec<PathBuf>, MailSourceError> {
    let metadata = fs::metadata(root).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            MailSourceError::NotFound {
                path: root.to_path_buf(),
            }
        } else {
            MailSourceError::Io {
                path: root.to_path_buf(),
                source: error,
            }
        }
    })?;
    if metadata.is_file() {
        return Ok(vec![root.to_path_buf()]);
    }
    if !metadata.is_dir() {
        return Err(MailSourceError::UnsupportedPath {
            path: root.to_path_buf(),
        });
    }
    let max_visited = options.max_files.saturating_mul(8).clamp(256, 1_000_000);
    let mut result = WalkResult {
        files: Vec::new(),
        truncated: false,
        errors: Vec::new(),
    };
    let mut visited = 0usize;
    walk_files(
        root,
        options.max_files.saturating_add(1),
        0,
        &mut visited,
        max_visited,
        &mut result,
    );
    errors.extend(result.errors);
    if result.truncated || result.files.len() > options.max_files {
        warnings.push(format!(
            "file traversal limit reached (max_files = {})",
            options.max_files
        ));
        result.files.truncate(options.max_files);
    }
    Ok(result.files)
}

fn mbox_candidates(
    root: &Path,
    options: &MailScanOptions,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> Result<Vec<(String, PathBuf)>, MailSourceError> {
    let metadata = fs::metadata(root).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            MailSourceError::NotFound {
                path: root.to_path_buf(),
            }
        } else {
            MailSourceError::Io {
                path: root.to_path_buf(),
                source: error,
            }
        }
    })?;
    let mut discovered: Vec<PathBuf> = Vec::new();
    if metadata.is_file() {
        let base = root.parent().unwrap_or_else(|| Path::new(""));
        let mut files = vec![root.to_path_buf()];
        let companion = root.with_file_name(format!(
            "{}.sbd",
            root.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        if companion.is_dir() {
            let mut companion_files = discover_files(&companion, options, warnings, errors)?;
            companion_files.sort();
            files.extend(companion_files);
        }
        for path in files {
            if has_msf_suffix(&path) || is_hidden_name(&path) {
                continue;
            }
            if path == root || looks_like_mbox(&path) {
                discovered.push(path);
            }
        }
        let mut keyed: Vec<(String, PathBuf)> = discovered
            .into_iter()
            .map(|path| {
                let key = relative_key(base, &path);
                (key, path)
            })
            .collect();
        keyed.sort_by(|left, right| left.0.cmp(&right.0));
        keyed.dedup_by(|left, right| left.0 == right.0);
        if keyed.is_empty() {
            return Err(MailSourceError::NoMboxFiles {
                path: root.to_path_buf(),
            });
        }
        return Ok(keyed);
    }
    if !metadata.is_dir() {
        return Err(MailSourceError::UnsupportedPath {
            path: root.to_path_buf(),
        });
    }
    let files = discover_files(root, options, warnings, errors)?;
    let mut keyed: Vec<(String, PathBuf)> = files
        .into_iter()
        .filter(|path| !has_msf_suffix(path) && !is_hidden_name(path) && looks_like_mbox(path))
        .map(|path| {
            let key = relative_key(root, &path);
            (key, path)
        })
        .collect();
    keyed.sort_by(|left, right| left.0.cmp(&right.0));
    if keyed.is_empty() {
        return Err(MailSourceError::NoMboxFiles {
            path: root.to_path_buf(),
        });
    }
    if keyed.len() > options.max_files {
        warnings.push(format!(
            "mbox candidate limit reached (max_files = {})",
            options.max_files
        ));
        keyed.truncate(options.max_files);
    }
    Ok(keyed)
}

// ---------------------------------------------------------------------------
// mbox scanning
// ---------------------------------------------------------------------------

fn read_prefix(file: &mut File, max_bytes: u64) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut prefix = Vec::new();
    let mut chunk = [0u8; 1024];
    let target = max_bytes as usize;
    while prefix.len() < target {
        let remaining = target - prefix.len();
        let read_len = remaining.min(chunk.len());
        let count = file.read(&mut chunk[..read_len])?;
        if count == 0 {
            break;
        }
        prefix.extend_from_slice(&chunk[..count]);
    }
    Ok(prefix)
}

fn trim_mbox_separator(buf: &[u8]) -> &[u8] {
    let line_ending_len = if buf.ends_with(b"\r\n") {
        2
    } else if buf.ends_with(b"\n") {
        1
    } else {
        0
    };
    if line_ending_len == 0 || buf.len() <= line_ending_len {
        return buf;
    }
    let before = &buf[..buf.len() - line_ending_len];
    let previous_ends_line = before.ends_with(b"\n");
    if previous_ends_line {
        before
    } else {
        buf
    }
}

struct MboxEmitState<'a> {
    source_kind: MailSourceKind,
    source_path: &'a str,
    source_file: &'a str,
    key: &'a str,
    options: &'a MailScanOptions,
    messages: &'a mut Vec<ParsedMailMessage>,
    warnings: &'a mut Vec<String>,
    errors: &'a mut Vec<String>,
    skipped_oversize: &'a mut usize,
    max_messages_reported: &'a mut bool,
    limit_reached: &'a mut bool,
}

impl MboxEmitState<'_> {
    fn limit_blocked(&mut self) -> bool {
        if self.messages.len() >= self.options.max_messages {
            if !*self.max_messages_reported {
                *self.max_messages_reported = true;
                self.warnings.push(format!(
                    "message limit reached (max_messages = {}); remaining messages deferred",
                    self.options.max_messages
                ));
            }
            *self.limit_reached = true;
            true
        } else {
            false
        }
    }

    fn emit(&mut self, offset: u64, raw: &[u8], oversize: bool) -> bool {
        if self.limit_blocked() {
            return false;
        }
        if oversize {
            *self.skipped_oversize += 1;
            self.errors.push(format!(
                "{}@{offset}: message exceeds max_message_bytes ({} bytes)",
                self.key, self.options.parse.max_message_bytes
            ));
            return true;
        }
        let raw_message = RawMailMessage::new(
            self.source_kind,
            self.source_path,
            self.source_file,
            Some(offset),
            raw.to_vec(),
        );
        let parsed = raw_message.into_parsed(&self.options.parse);
        self.messages.push(parsed);
        true
    }
}

struct MboxFileScanResult {
    cursor: MboxCursor,
}

#[allow(clippy::too_many_arguments)]
fn scan_mbox_file(
    path: &Path,
    key: &str,
    source_path: &str,
    kind: MailSourceKind,
    previous: Option<&MboxCursor>,
    options: &MailScanOptions,
    messages: &mut Vec<ParsedMailMessage>,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
    reset_files: &mut Vec<String>,
    unchanged_files: &mut usize,
    deferred_partial: &mut usize,
    skipped_oversize: &mut usize,
    max_messages_reported: &mut bool,
    limit_reached: &mut bool,
) -> Result<MboxFileScanResult, String> {
    let metadata = fs::metadata(path).map_err(|error| format!("{key}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("{key}: not a regular file"));
    }
    let file_len = metadata.len();
    let mtime = mtime_unix_nanos(&metadata);
    let (file_id, dev, inode) = file_identity(path, &metadata);
    let mut file = File::open(path).map_err(|error| format!("{key}: {error}"))?;
    let prefix =
        read_prefix(&mut file, MBOX_PREFIX_BYTES).map_err(|error| format!("{key}: {error}"))?;
    let prefix_hash = sha256_hex(&prefix);
    let prefix_len = prefix.len() as u64;

    let mut start_offset = 0u64;
    if let Some(cursor) = previous {
        // The stored prefix is the first min(4 KiB, size-at-cursor) bytes.
        // For small mailboxes that grow by appending, the current 4 KiB
        // prefix grows too; compare only the bytes covered by the cursor.
        let stored_prefix_matches = cursor.prefix_len <= prefix_len
            && cursor.prefix_len <= MBOX_PREFIX_BYTES
            && sha256_hex(&prefix[..cursor.prefix_len as usize]) == cursor.prefix_hash;
        // In-memory cursors carry the full dev:inode identity. Durable cursors
        // loaded from `mail_source_files` have no `dev` column, so compare the
        // stored inode (and dev when present) plus the prefix/size checks
        // instead of requiring a reconstructed `file_id`. Cursors without a
        // numeric identity (non-Unix in-memory fingerprints) still match by
        // `file_id`; a loaded cursor with an empty `file_id` falls back to the
        // prefix/offset checks.
        let stored_identity_matches = match (cursor.dev, cursor.inode) {
            (Some(stored_dev), Some(stored_inode)) => {
                Some(stored_dev) == dev && Some(stored_inode) == inode
            }
            (None, Some(stored_inode)) => Some(stored_inode) == inode,
            (Some(stored_dev), None) => Some(stored_dev) == dev && cursor.file_id == file_id,
            (None, None) => cursor.file_id == file_id || cursor.file_id.is_empty(),
        };
        let identity_matches = stored_identity_matches
            && stored_prefix_matches
            && file_len >= cursor.last_complete_offset;
        if !identity_matches {
            reset_files.push(key.to_owned());
        } else {
            let metadata_same = cursor.size == file_len && cursor.mtime_unix_nanos == mtime;
            if metadata_same && cursor.reached_eof {
                *unchanged_files += 1;
                return Ok(MboxFileScanResult {
                    cursor: MboxCursor {
                        file_id,
                        dev,
                        inode,
                        ..cursor.clone()
                    },
                });
            }
            if file_len == cursor.last_complete_offset
                && cursor.mtime_unix_nanos != mtime
                && cursor.reached_eof
            {
                // Same size but a new mtime: reprocess to catch in-place rewrites.
                start_offset = 0;
                reset_files.push(key.to_owned());
            } else {
                start_offset = cursor.last_complete_offset;
            }
        }
    }

    let mut committed_offset = start_offset;
    let mut in_message = false;
    let mut msg_start = start_offset;
    let mut msg_buf: Vec<u8> = Vec::new();
    let mut msg_oversize = false;
    let mut msg_has_separator = false;
    let mut last_line_terminated = true;
    let mut stopped = false;
    let mut non_mbox_reported = false;

    file.seek(SeekFrom::Start(start_offset))
        .map_err(|error| format!("{key}: {error}"))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut pos = start_offset;

    loop {
        line.clear();
        let count = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| format!("{key}: {error}"))?;
        if count == 0 {
            break;
        }
        let line_start = pos;
        let line_end = pos + count as u64;
        pos = line_end;
        last_line_terminated = line.ends_with(b"\n");
        let is_from_line = line.starts_with(b"From ");
        if is_from_line {
            if in_message {
                let trimmed = trim_mbox_separator(&msg_buf);
                let mut emit_state = MboxEmitState {
                    source_kind: kind,
                    source_path,
                    source_file: key,
                    key,
                    options,
                    messages,
                    warnings,
                    errors,
                    skipped_oversize,
                    max_messages_reported,
                    limit_reached,
                };
                if !emit_state.emit(msg_start, trimmed, msg_oversize) {
                    committed_offset = msg_start;
                    stopped = true;
                    break;
                }
            }
            // Check the message limit before starting another message.
            {
                let mut emit_state = MboxEmitState {
                    source_kind: kind,
                    source_path,
                    source_file: key,
                    key,
                    options,
                    messages,
                    warnings,
                    errors,
                    skipped_oversize,
                    max_messages_reported,
                    limit_reached,
                };
                if emit_state.limit_blocked() {
                    committed_offset = line_start;
                    stopped = true;
                    break;
                }
            }
            in_message = true;
            msg_start = line_start;
            committed_offset = line_start;
            msg_buf.clear();
            msg_oversize = false;
            msg_has_separator = false;
            // Consume the mbox envelope line, not part of raw MIME.
            continue;
        }
        if in_message {
            let content = strip_cr(line.strip_suffix(b"\n").unwrap_or(&line));
            if content.is_empty() {
                msg_has_separator = true;
            }
            if !msg_oversize {
                if msg_buf.len().saturating_add(line.len()) > options.parse.max_message_bytes {
                    msg_oversize = true;
                    msg_buf.clear();
                } else {
                    msg_buf.extend_from_slice(&line);
                }
            }
        } else {
            let content = strip_cr(line.strip_suffix(b"\n").unwrap_or(&line));
            if !content.is_empty() && !non_mbox_reported {
                non_mbox_reported = true;
                warnings.push(format!(
                    "{key}@{line_start}: ignoring non-mbox text outside a message"
                ));
            }
            committed_offset = line_end;
        }
    }

    if !stopped && in_message {
        let complete = last_line_terminated && msg_has_separator;
        if complete {
            let trimmed = trim_mbox_separator(&msg_buf);
            let mut emit_state = MboxEmitState {
                source_kind: kind,
                source_path,
                source_file: key,
                key,
                options,
                messages,
                warnings,
                errors,
                skipped_oversize,
                max_messages_reported,
                limit_reached,
            };
            if emit_state.emit(msg_start, trimmed, msg_oversize) {
                committed_offset = file_len;
            } else {
                committed_offset = msg_start;
                stopped = true;
            }
        } else {
            *deferred_partial += 1;
            committed_offset = msg_start;
        }
    } else if !stopped && !in_message && committed_offset < file_len {
        committed_offset = file_len;
    }
    let cursor = MboxCursor {
        file_id,
        dev,
        inode,
        size: file_len,
        mtime_unix_nanos: mtime,
        prefix_hash,
        prefix_len,
        last_complete_offset: committed_offset,
        reached_eof: !stopped,
    };
    Ok(MboxFileScanResult { cursor })
}

fn scan_mbox_common(
    kind: MailSourceKind,
    path: &Path,
    state: &MailboxState,
    options: &MailScanOptions,
) -> Result<ScanOutcome<MailboxState>, MailSourceError> {
    let source_path = path.to_string_lossy().into_owned();
    let root = source_root_fingerprint(path);
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let mut reset_files = Vec::new();
    let mut unchanged_files = 0usize;
    let mut deferred_partial_messages = 0usize;
    let mut skipped_oversize_messages = 0usize;
    let mut messages = Vec::new();
    let mut max_messages_reported = false;
    let mut limit_reached = false;

    let candidates = mbox_candidates(path, options, &mut warnings, &mut errors)?;
    let previous_files: &BTreeMap<String, MboxCursor> = if state.root == root {
        &state.files
    } else {
        if !state.files.is_empty() {
            warnings.push("mailbox root changed; resetting stored cursors".to_owned());
        }
        &EMPTY_MBOX_FILES
    };
    let mut next_files = BTreeMap::new();
    for (key, candidate) in candidates {
        if limit_reached || messages.len() >= options.max_messages {
            if !max_messages_reported {
                max_messages_reported = true;
                warnings.push(format!(
                    "message limit reached (max_messages = {}); remaining messages deferred",
                    options.max_messages
                ));
            }
            limit_reached = true;
            if let Some(previous) = previous_files.get(&key) {
                next_files.insert(key, previous.clone());
            }
            continue;
        }
        let previous = previous_files.get(&key);
        match scan_mbox_file(
            &candidate,
            &key,
            &source_path,
            kind,
            previous,
            options,
            &mut messages,
            &mut warnings,
            &mut errors,
            &mut reset_files,
            &mut unchanged_files,
            &mut deferred_partial_messages,
            &mut skipped_oversize_messages,
            &mut max_messages_reported,
            &mut limit_reached,
        ) {
            Ok(result) => {
                next_files.insert(key, result.cursor);
            }
            Err(error) => {
                errors.push(error);
            }
        }
    }
    let new_state = MailboxState {
        schema_version: MAIL_STATE_SCHEMA_VERSION,
        root,
        files: next_files,
    };
    Ok(ScanOutcome {
        source_kind: kind,
        source_path,
        messages,
        new_state,
        warnings,
        errors,
        reset_files,
        unchanged_files,
        deferred_partial_messages,
        skipped_oversize_messages,
    })
}

static EMPTY_MBOX_FILES: BTreeMap<String, MboxCursor> = BTreeMap::new();

/// Scan an mbox file or directory (recursively, including Thunderbird `.sbd`
/// sibling folders) incrementally.
pub fn scan_mbox(
    path: &Path,
    state: &MailboxState,
    options: &MailScanOptions,
) -> Result<ScanOutcome<MailboxState>, MailSourceError> {
    scan_mbox_common(MailSourceKind::Mbox, path, state, options)
}

/// Scan a Thunderbird folder file/directory tree incrementally. Discovery is
/// identical to mbox discovery: the root folder plus sibling `.sbd` trees.
pub fn scan_thunderbird(
    path: &Path,
    state: &MailboxState,
    options: &MailScanOptions,
) -> Result<ScanOutcome<MailboxState>, MailSourceError> {
    scan_mbox_common(MailSourceKind::Thunderbird, path, state, options)
}

// ---------------------------------------------------------------------------
// EML tree scanning
// ---------------------------------------------------------------------------

/// Scan a single `.eml` file or a recursive `.eml` tree incrementally.
pub fn scan_eml_tree(
    path: &Path,
    state: &EmlTreeState,
    options: &MailScanOptions,
) -> Result<ScanOutcome<EmlTreeState>, MailSourceError> {
    let source_path = path.to_string_lossy().into_owned();
    let root = source_root_fingerprint(path);
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let reset_files = Vec::new();
    let mut unchanged_files = 0usize;
    let mut messages = Vec::new();
    let mut next_files = BTreeMap::new();

    let metadata = fs::metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            MailSourceError::NotFound {
                path: path.to_path_buf(),
            }
        } else {
            MailSourceError::Io {
                path: path.to_path_buf(),
                source: error,
            }
        }
    })?;
    let candidates: Vec<(String, PathBuf)> = if metadata.is_file() {
        if !has_eml_suffix(path) {
            return Err(MailSourceError::NotEml {
                path: path.to_path_buf(),
            });
        }
        let base = path.parent().unwrap_or_else(|| Path::new(""));
        vec![(relative_key(base, path), path.to_path_buf())]
    } else if metadata.is_dir() {
        let files = discover_files(path, options, &mut warnings, &mut errors)?;
        let mut keyed: Vec<(String, PathBuf)> = files
            .into_iter()
            .filter(|file| has_eml_suffix(file) && !has_msf_suffix(file))
            .map(|file| (relative_key(path, &file), file))
            .collect();
        keyed.sort_by(|left, right| left.0.cmp(&right.0));
        if keyed.len() > options.max_files {
            warnings.push(format!(
                "EML candidate limit reached (max_files = {})",
                options.max_files
            ));
            keyed.truncate(options.max_files);
        }
        keyed
    } else {
        return Err(MailSourceError::UnsupportedPath {
            path: path.to_path_buf(),
        });
    };

    let previous_files: &BTreeMap<String, EmlFileCursor> = if state.root == root {
        &state.files
    } else {
        if !state.files.is_empty() {
            warnings.push("EML root changed; resetting stored cursors".to_owned());
        }
        &EMPTY_EML_FILES
    };

    for (key, candidate) in candidates {
        if messages.len() >= options.max_messages {
            if !warnings
                .iter()
                .any(|warning| warning.contains("max_messages"))
            {
                warnings.push(format!(
                    "message limit reached (max_messages = {}); remaining messages deferred",
                    options.max_messages
                ));
            }
            if let Some(previous) = previous_files.get(&key) {
                next_files.insert(key, previous.clone());
            }
            continue;
        }
        let metadata = match fs::metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) => {
                errors.push(format!("{key}: {error}"));
                continue;
            }
        };
        let size = metadata.len();
        let mtime = mtime_unix_nanos(&metadata);
        let previous = previous_files.get(&key);
        if let Some(previous) = previous {
            let still_oversize = previous.oversize && size > options.parse.max_message_bytes as u64;
            if previous.size == size
                && previous.mtime_unix_nanos == mtime
                && (still_oversize || !previous.oversize)
            {
                unchanged_files += 1;
                next_files.insert(key, previous.clone());
                continue;
            }
        }
        if size > options.parse.max_message_bytes as u64 {
            errors.push(format!(
                "{key}: file exceeds max_message_bytes ({} bytes)",
                options.parse.max_message_bytes
            ));
            next_files.insert(
                key,
                EmlFileCursor {
                    size,
                    mtime_unix_nanos: mtime,
                    sha256: String::new(),
                    oversize: true,
                },
            );
            continue;
        }
        let mut file = match File::open(&candidate) {
            Ok(file) => file,
            Err(error) => {
                errors.push(format!("{key}: {error}"));
                continue;
            }
        };
        let mut raw = Vec::with_capacity(size as usize);
        let limit = options.parse.max_message_bytes.saturating_add(1);
        if let Err(error) = file.by_ref().take(limit as u64).read_to_end(&mut raw) {
            errors.push(format!("{key}: {error}"));
            continue;
        }
        if raw.len() > options.parse.max_message_bytes {
            errors.push(format!(
                "{key}: file exceeds max_message_bytes ({} bytes)",
                options.parse.max_message_bytes
            ));
            next_files.insert(
                key,
                EmlFileCursor {
                    size: raw.len() as u64,
                    mtime_unix_nanos: mtime,
                    sha256: String::new(),
                    oversize: true,
                },
            );
            continue;
        }
        let sha256 = sha256_hex(&raw);
        if let Some(previous) = previous {
            if !previous.oversize && previous.sha256 == sha256 {
                // Only metadata changed; content is unchanged.
                unchanged_files += 1;
                next_files.insert(
                    key,
                    EmlFileCursor {
                        size: raw.len() as u64,
                        mtime_unix_nanos: mtime,
                        sha256,
                        oversize: false,
                    },
                );
                continue;
            }
            if previous.oversize && previous.size == size {
                // Still the same oversize file.
                next_files.insert(
                    key,
                    EmlFileCursor {
                        size,
                        mtime_unix_nanos: mtime,
                        sha256: String::new(),
                        oversize: true,
                    },
                );
                continue;
            }
        }
        let raw_message = RawMailMessage::new(MailSourceKind::Eml, &source_path, &key, None, raw);
        let parsed = raw_message.into_parsed(&options.parse);
        let actual_size = parsed.raw_size;
        messages.push(parsed);
        next_files.insert(
            key,
            EmlFileCursor {
                size: actual_size,
                mtime_unix_nanos: mtime,
                sha256,
                oversize: false,
            },
        );
    }

    let new_state = EmlTreeState {
        schema_version: MAIL_STATE_SCHEMA_VERSION,
        root,
        files: next_files,
    };
    Ok(ScanOutcome {
        source_kind: MailSourceKind::Eml,
        source_path,
        messages,
        new_state,
        warnings,
        errors,
        reset_files,
        unchanged_files,
        deferred_partial_messages: 0,
        skipped_oversize_messages: 0,
    })
}

static EMPTY_EML_FILES: BTreeMap<String, EmlFileCursor> = BTreeMap::new();

// ---------------------------------------------------------------------------
// Generic dispatch
// ---------------------------------------------------------------------------

/// Scan any local source kind using the tagged state wrapper.
pub fn scan_source(
    kind: MailSourceKind,
    path: &Path,
    state: &MailSourceState,
    options: &MailScanOptions,
) -> Result<ScanOutcome<MailSourceState>, MailSourceError> {
    match kind {
        MailSourceKind::Mbox => {
            let (state, mismatch) = match state {
                MailSourceState::Mbox(state) => (state.clone(), false),
                _ => (MailboxState::default(), true),
            };
            let mut outcome = scan_mbox(path, &state, options)?;
            if mismatch {
                outcome.warnings.insert(
                    0,
                    "source state kind mismatch; resetting cursors".to_owned(),
                );
            }
            Ok(map_outcome_state(outcome, MailSourceState::Mbox))
        }
        MailSourceKind::Thunderbird => {
            let (state, mismatch) = match state {
                MailSourceState::Thunderbird(state) => (state.clone(), false),
                _ => (MailboxState::default(), true),
            };
            let mut outcome = scan_thunderbird(path, &state, options)?;
            if mismatch {
                outcome.warnings.insert(
                    0,
                    "source state kind mismatch; resetting cursors".to_owned(),
                );
            }
            Ok(map_outcome_state(outcome, MailSourceState::Thunderbird))
        }
        MailSourceKind::Eml => {
            let (state, mismatch) = match state {
                MailSourceState::Eml(state) => (state.clone(), false),
                _ => (EmlTreeState::default(), true),
            };
            let mut outcome = scan_eml_tree(path, &state, options)?;
            if mismatch {
                outcome.warnings.insert(
                    0,
                    "source state kind mismatch; resetting cursors".to_owned(),
                );
            }
            Ok(map_outcome_state(outcome, MailSourceState::Eml))
        }
    }
}

fn map_outcome_state<S, T>(outcome: ScanOutcome<S>, wrap: impl FnOnce(S) -> T) -> ScanOutcome<T> {
    ScanOutcome {
        source_kind: outcome.source_kind,
        source_path: outcome.source_path,
        messages: outcome.messages,
        new_state: wrap(outcome.new_state),
        warnings: outcome.warnings,
        errors: outcome.errors,
        reset_files: outcome.reset_files,
        unchanged_files: outcome.unchanged_files,
        deferred_partial_messages: outcome.deferred_partial_messages,
        skipped_oversize_messages: outcome.skipped_oversize_messages,
    }
}

// ---------------------------------------------------------------------------
// Durable central-store cursors (S7-16)
// ---------------------------------------------------------------------------

/// Stored status for a source file whose scan reached EOF/normal completion.
pub const CURSOR_STATUS_OK: &str = "ok";
/// Stored status for an mbox/Thunderbird file that stopped before EOF
/// (message limit); loaded back as `reached_eof = false`.
pub const CURSOR_STATUS_DEFERRED: &str = "deferred";
/// Stored status for an EML file skipped because it exceeds the byte limit.
pub const CURSOR_STATUS_OVERSIZE: &str = "oversize";
/// Stored status for a file whose previous cursor was preserved after a
/// file-level scan/read error.
pub const CURSOR_STATUS_ERROR: &str = "error";

/// Maximum UTF-8 bytes persisted in `mail_source_files.error`.
pub const MAX_CURSOR_ERROR_BYTES: usize = 1024;

const MAX_CURSOR_STATUS_BYTES: usize = 64;
const MAX_CURSOR_SOURCE_NAME_BYTES: usize = 256;
const MAX_CURSOR_FILE_KEY_BYTES: usize = 4096;
const MAX_CURSOR_DIGEST_BYTES: usize = 128;

/// Errors from loading or applying durable mail cursor state.
#[derive(Debug, Error)]
pub enum DurableCursorError {
    #[error(transparent)]
    Source(#[from] MailSourceError),

    #[error(transparent)]
    Store(#[from] MailStoreError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("invalid cursor field {field}: {reason}")]
    Validation {
        field: &'static str,
        reason: &'static str,
    },

    #[error("cursor update source mismatch: expected {expected:?}, got {actual:?}")]
    SourceMismatch { expected: String, actual: String },

    #[error("invalid timestamp {field}: must be a non-empty RFC 3339 timestamp")]
    InvalidTimestamp { field: &'static str },
}

/// Result of loading persisted per-file cursors for one source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedSourceState {
    /// Rebuilt S6-18 cursor state with `root` set from the current path.
    pub state: MailSourceState,
    /// Raw stored rows (including incompatible rows) used to compute updates.
    pub rows: Vec<SourceFileState>,
    /// Warnings for skipped incompatible rows; empty when no rows exist.
    pub warnings: Vec<String>,
}

/// Pending per-file cursor mutations for one source.
///
/// `upserts` and `deletes` are deterministic (sorted by `file_key`). Apply the
/// batch in the same transaction that stores the scan's messages/occurrences/
/// blobs so cursors never advance ahead of stored mail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorUpdateBatch {
    pub upserts: Vec<SourceFileState>,
    /// Stale `file_key`s to delete for the owning source only.
    pub deletes: Vec<String>,
}

/// Alias for [`CursorUpdateBatch`].
pub type CursorUpdates = CursorUpdateBatch;

impl CursorUpdateBatch {
    pub fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.deletes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.upserts.len() + self.deletes.len()
    }
}

/// Outcome of a durable scan: scan results plus the pending cursor batch.
/// Persisted cursors are unchanged until the caller applies [`Self::updates`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableScanOutcome {
    pub outcome: ScanOutcome<MailSourceState>,
    pub updates: CursorUpdateBatch,
}

/// Rebuilds cursor state for `source_name` from `mail_source_files` rows.
///
/// `root` is always set from the current `path` fingerprint so stored per-file
/// cursors apply on the next scan. Absent rows yield an empty state without
/// warnings. Incompatible rows (unknown status, missing required fields,
/// kind mismatch, negative inode) are skipped with a warning.
pub fn load_source_state(
    store: &CentralMailStore,
    source_name: &str,
    kind: MailSourceKind,
    path: &Path,
) -> Result<LoadedSourceState, DurableCursorError> {
    validate_cursor_text("source_name", source_name, MAX_CURSOR_SOURCE_NAME_BYTES)?;
    let rows = store.list_source_files(source_name)?;
    let root = source_root_fingerprint(path);
    let mut warnings = Vec::new();
    let state = match kind {
        MailSourceKind::Eml => {
            let mut files = BTreeMap::new();
            for row in &rows {
                match eml_cursor_from_row(row) {
                    Ok((key, cursor)) => {
                        files.insert(key, cursor);
                    }
                    Err(reason) => warnings.push(format!(
                        "ignoring incompatible EML cursor row {:?}: {reason}",
                        row.file_key
                    )),
                }
            }
            MailSourceState::Eml(EmlTreeState {
                schema_version: MAIL_STATE_SCHEMA_VERSION,
                root,
                files,
            })
        }
        MailSourceKind::Mbox | MailSourceKind::Thunderbird => {
            let mut files = BTreeMap::new();
            for row in &rows {
                match mailbox_cursor_from_row(row) {
                    Ok((key, cursor)) => {
                        files.insert(key, cursor);
                    }
                    Err(reason) => warnings.push(format!(
                        "ignoring incompatible mailbox cursor row {:?}: {reason}",
                        row.file_key
                    )),
                }
            }
            let mailbox = MailboxState {
                schema_version: MAIL_STATE_SCHEMA_VERSION,
                root,
                files,
            };
            if kind == MailSourceKind::Mbox {
                MailSourceState::Mbox(mailbox)
            } else {
                MailSourceState::Thunderbird(mailbox)
            }
        }
    };
    Ok(LoadedSourceState {
        state,
        rows,
        warnings,
    })
}

fn mailbox_cursor_from_row(row: &SourceFileState) -> Result<(String, MboxCursor), &'static str> {
    if row.file_key.trim().is_empty() {
        return Err("empty file_key");
    }
    let reached_eof = match row.status.as_str() {
        CURSOR_STATUS_OK => true,
        CURSOR_STATUS_DEFERRED => false,
        CURSOR_STATUS_ERROR => true,
        CURSOR_STATUS_OVERSIZE => return Err("EML oversize status on mailbox cursor"),
        _ => return Err("unsupported mailbox cursor status"),
    };
    let size = row.size_bytes.ok_or("missing size_bytes")?;
    let prefix_hash = row
        .prefix_sha256
        .as_deref()
        .filter(|hash| !hash.is_empty())
        .ok_or("missing prefix SHA-256")?;
    if prefix_hash.len() > MAX_CURSOR_DIGEST_BYTES {
        return Err("prefix SHA-256 too long");
    }
    let inode = match row.inode {
        Some(value) => Some(u64::try_from(value).map_err(|_| "negative inode")?),
        None => None,
    };
    let prefix_len = size.min(MBOX_PREFIX_BYTES);
    Ok((
        row.file_key.clone(),
        MboxCursor {
            file_id: String::new(),
            dev: None,
            inode,
            size,
            mtime_unix_nanos: row.mtime_ns,
            prefix_hash: prefix_hash.to_owned(),
            prefix_len,
            last_complete_offset: row.last_complete_offset,
            reached_eof,
        },
    ))
}

fn eml_cursor_from_row(row: &SourceFileState) -> Result<(String, EmlFileCursor), &'static str> {
    if row.file_key.trim().is_empty() {
        return Err("empty file_key");
    }
    let oversize = match row.status.as_str() {
        CURSOR_STATUS_OK | CURSOR_STATUS_ERROR => false,
        CURSOR_STATUS_OVERSIZE => true,
        _ => return Err("unsupported EML cursor status"),
    };
    if row.last_complete_offset != 0 {
        return Err("EML cursor has non-zero last_complete_offset");
    }
    if row.inode.is_some() {
        return Err("EML cursor carries a mailbox inode");
    }
    let size = row.size_bytes.ok_or("missing size_bytes")?;
    let sha256 = match (&row.prefix_sha256, oversize) {
        (Some(hash), _) => hash.clone(),
        (None, true) => String::new(),
        (None, false) => return Err("missing content SHA-256"),
    };
    if !oversize && sha256.is_empty() {
        return Err("empty content SHA-256");
    }
    if sha256.len() > MAX_CURSOR_DIGEST_BYTES {
        return Err("content SHA-256 too long");
    }
    Ok((
        row.file_key.clone(),
        EmlFileCursor {
            size,
            mtime_unix_nanos: row.mtime_ns,
            sha256,
            oversize,
        },
    ))
}

/// Converts a scan outcome into per-file cursor upserts/deletes for
/// `source_name`, stamped with `now` as `updated_at`.
///
/// Files in `outcome.new_state` become upserts (including unchanged and reset
/// files). Files whose scan failed keep their previous cursor fields with
/// status `error` (or `deferred`/`oversize` when that was their prior state)
/// and a bounded error string, so a read error never advances a cursor.
/// Previous rows missing from the new state with no file error are treated as
/// deleted/pruned and returned in `deletes`; deletion is suppressed when the
/// scan reported a limit warning that may have hidden files.
pub fn cursor_updates_from_outcome(
    source_name: &str,
    previous_rows: &[SourceFileState],
    outcome: &ScanOutcome<MailSourceState>,
    now: &str,
) -> CursorUpdateBatch {
    let previous_by_key: BTreeMap<&str, &SourceFileState> = previous_rows
        .iter()
        .map(|row| (row.file_key.as_str(), row))
        .collect();
    let skip_deletes = outcome
        .warnings
        .iter()
        .any(|warning| warning.contains("limit reached"));
    let mut upserts = Vec::new();
    let mut deletes = Vec::new();
    let mut seen = BTreeSet::new();

    match &outcome.new_state {
        MailSourceState::Mbox(state) | MailSourceState::Thunderbird(state) => {
            for (key, cursor) in &state.files {
                let file_error = collect_file_error(&outcome.errors, key);
                // Incomplete trailing mbox bytes leave `last_complete_offset`
                // before `size` even though `reached_eof` stays true in the
                // in-memory cursor; persist both cases as `deferred` so the
                // next durable scan resumes from the last complete boundary.
                let at_eof = cursor.reached_eof && cursor.last_complete_offset >= cursor.size;
                let status = if !at_eof {
                    CURSOR_STATUS_DEFERRED
                } else if file_error.is_some() {
                    CURSOR_STATUS_ERROR
                } else {
                    CURSOR_STATUS_OK
                };
                seen.insert(key.as_str());
                upserts.push(SourceFileState {
                    source_name: source_name.to_owned(),
                    file_key: key.clone(),
                    inode: cursor.inode.and_then(|value| i64::try_from(value).ok()),
                    size_bytes: Some(cursor.size),
                    mtime_ns: cursor.mtime_unix_nanos,
                    prefix_sha256: Some(cursor.prefix_hash.clone()),
                    last_complete_offset: cursor.last_complete_offset,
                    status: status.to_owned(),
                    error: file_error.map(|error| truncate_cursor_error(&error)),
                    updated_at: now.to_owned(),
                });
            }
        }
        MailSourceState::Eml(state) => {
            for (key, cursor) in &state.files {
                let mut file_error = collect_file_error(&outcome.errors, key);
                if cursor.oversize && file_error.is_none() {
                    if let Some(previous) = previous_by_key.get(key.as_str()) {
                        if previous.status == CURSOR_STATUS_OVERSIZE
                            && previous.size_bytes == Some(cursor.size)
                            && previous.mtime_ns == cursor.mtime_unix_nanos
                        {
                            file_error = previous.error.clone();
                        }
                    }
                }
                let status = if cursor.oversize {
                    CURSOR_STATUS_OVERSIZE
                } else if file_error.is_some() {
                    CURSOR_STATUS_ERROR
                } else {
                    CURSOR_STATUS_OK
                };
                let prefix_sha256 = if cursor.oversize && cursor.sha256.is_empty() {
                    None
                } else {
                    Some(cursor.sha256.clone())
                };
                seen.insert(key.as_str());
                upserts.push(SourceFileState {
                    source_name: source_name.to_owned(),
                    file_key: key.clone(),
                    inode: None,
                    size_bytes: Some(cursor.size),
                    mtime_ns: cursor.mtime_unix_nanos,
                    prefix_sha256,
                    last_complete_offset: 0,
                    status: status.to_owned(),
                    error: file_error.map(|error| truncate_cursor_error(&error)),
                    updated_at: now.to_owned(),
                });
            }
        }
    }

    for row in previous_rows {
        if seen.contains(row.file_key.as_str()) {
            continue;
        }
        if let Some(file_error) = collect_file_error(&outcome.errors, &row.file_key) {
            let status = match row.status.as_str() {
                CURSOR_STATUS_DEFERRED => CURSOR_STATUS_DEFERRED,
                CURSOR_STATUS_OVERSIZE if outcome.source_kind == MailSourceKind::Eml => {
                    CURSOR_STATUS_OVERSIZE
                }
                _ => CURSOR_STATUS_ERROR,
            };
            let mut preserved = row.clone();
            preserved.source_name = source_name.to_owned();
            preserved.status = status.to_owned();
            preserved.error = Some(truncate_cursor_error(&file_error));
            preserved.updated_at = now.to_owned();
            upserts.push(preserved);
        } else if !skip_deletes {
            deletes.push(row.file_key.clone());
        }
    }

    upserts.sort_by(|left, right| left.file_key.cmp(&right.file_key));
    deletes.sort();
    deletes.dedup();
    CursorUpdateBatch { upserts, deletes }
}

fn collect_file_error(errors: &[String], key: &str) -> Option<String> {
    let file_prefix = format!("{key}: ");
    let message_prefix = format!("{key}@");
    let mut matched = Vec::new();
    for error in errors {
        if error.starts_with(&file_prefix) || error.starts_with(&message_prefix) {
            matched.push(error.as_str());
        }
    }
    if matched.is_empty() {
        None
    } else {
        Some(matched.join("; "))
    }
}

fn truncate_cursor_error(message: &str) -> String {
    let sanitized: String = message
        .chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect();
    if sanitized.len() <= MAX_CURSOR_ERROR_BYTES {
        return sanitized;
    }
    let mut end = MAX_CURSOR_ERROR_BYTES;
    while end > 0 && !sanitized.is_char_boundary(end) {
        end -= 1;
    }
    sanitized[..end].to_owned()
}

/// Loads persisted cursors for `source`, scans once, and returns the scan
/// outcome plus the pending cursor updates. Nothing is written to the store;
/// call [`apply_cursor_updates_tx`] (in the transaction that stores messages/
/// occurrences) or [`apply_cursor_updates`] afterwards.
pub fn scan_durable_source(
    store: &CentralMailStore,
    source: &MailSource,
    options: &MailScanOptions,
    now: &str,
) -> Result<DurableScanOutcome, DurableCursorError> {
    scan_durable_source_parts(
        store,
        &source.name,
        source.kind,
        &source.path_buf(),
        options,
        now,
    )
}

/// Like [`scan_durable_source`], using the explicit source name/kind/path.
pub fn scan_durable_source_parts(
    store: &CentralMailStore,
    source_name: &str,
    kind: MailSourceKind,
    path: &Path,
    options: &MailScanOptions,
    now: &str,
) -> Result<DurableScanOutcome, DurableCursorError> {
    validate_cursor_text("source_name", source_name, MAX_CURSOR_SOURCE_NAME_BYTES)?;
    validate_cursor_timestamp("updated_at", now)?;
    let loaded = load_source_state(store, source_name, kind, path)?;
    let mut outcome = scan_source(kind, path, &loaded.state, options)?;
    if !loaded.warnings.is_empty() {
        let mut warnings = loaded.warnings;
        warnings.append(&mut outcome.warnings);
        outcome.warnings = warnings;
    }
    let updates = cursor_updates_from_outcome(source_name, &loaded.rows, &outcome, now);
    Ok(DurableScanOutcome { outcome, updates })
}

/// Durable scan wrapper using the source's name/path as an mbox source.
pub fn scan_durable_mbox(
    store: &CentralMailStore,
    source: &MailSource,
    options: &MailScanOptions,
    now: &str,
) -> Result<DurableScanOutcome, DurableCursorError> {
    scan_durable_source_parts(
        store,
        &source.name,
        MailSourceKind::Mbox,
        &source.path_buf(),
        options,
        now,
    )
}

/// Durable scan wrapper using the source's name/path as an EML source.
pub fn scan_durable_eml(
    store: &CentralMailStore,
    source: &MailSource,
    options: &MailScanOptions,
    now: &str,
) -> Result<DurableScanOutcome, DurableCursorError> {
    scan_durable_source_parts(
        store,
        &source.name,
        MailSourceKind::Eml,
        &source.path_buf(),
        options,
        now,
    )
}

/// Durable scan wrapper using the source's name/path as a Thunderbird source.
pub fn scan_durable_thunderbird(
    store: &CentralMailStore,
    source: &MailSource,
    options: &MailScanOptions,
    now: &str,
) -> Result<DurableScanOutcome, DurableCursorError> {
    scan_durable_source_parts(
        store,
        &source.name,
        MailSourceKind::Thunderbird,
        &source.path_buf(),
        options,
        now,
    )
}

/// Applies `updates` for `source_name` on `conn` without opening a transaction.
///
/// Intended for S7-17 to call inside its message/blob/occurrence transaction.
/// Upserts/deletes touch only `mail_source_files` rows for `source_name` and
/// stamp every upsert with `now` as `updated_at`. Validates field bounds,
/// status/source consistency and the RFC 3339 timestamp.
pub fn apply_cursor_updates_tx(
    conn: &Connection,
    source_name: &str,
    updates: &CursorUpdateBatch,
    now: &str,
) -> Result<(), DurableCursorError> {
    validate_cursor_text("source_name", source_name, MAX_CURSOR_SOURCE_NAME_BYTES)?;
    validate_cursor_timestamp("updated_at", now)?;

    let mut upsert_keys = BTreeSet::new();
    for state in &updates.upserts {
        if state.source_name != source_name {
            return Err(DurableCursorError::SourceMismatch {
                expected: source_name.to_owned(),
                actual: state.source_name.clone(),
            });
        }
        validate_cursor_text("file_key", &state.file_key, MAX_CURSOR_FILE_KEY_BYTES)?;
        validate_cursor_text("status", &state.status, MAX_CURSOR_STATUS_BYTES)?;
        validate_cursor_optional_text(
            "prefix_sha256",
            &state.prefix_sha256,
            MAX_CURSOR_DIGEST_BYTES,
        )?;
        validate_cursor_optional_text("error", &state.error, MAX_CURSOR_ERROR_BYTES)?;
        if !upsert_keys.insert(state.file_key.as_str()) {
            return Err(DurableCursorError::Validation {
                field: "file_key",
                reason: "duplicate upsert",
            });
        }
    }
    for key in &updates.deletes {
        validate_cursor_text("file_key", key, MAX_CURSOR_FILE_KEY_BYTES)?;
        if upsert_keys.contains(key.as_str()) {
            return Err(DurableCursorError::Validation {
                field: "deletes",
                reason: "deletes a key that is also upserted",
            });
        }
    }

    for state in &updates.upserts {
        let size_bytes = match state.size_bytes {
            Some(size) => {
                Some(
                    i64::try_from(size).map_err(|_| DurableCursorError::Validation {
                        field: "size_bytes",
                        reason: "out of range",
                    })?,
                )
            }
            None => None,
        };
        let last_complete_offset = i64::try_from(state.last_complete_offset).map_err(|_| {
            DurableCursorError::Validation {
                field: "last_complete_offset",
                reason: "out of range",
            }
        })?;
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
                source_name,
                state.file_key,
                state.inode,
                size_bytes,
                state.mtime_ns,
                state.prefix_sha256,
                last_complete_offset,
                state.status,
                state.error,
                now,
            ],
        )?;
    }
    for key in &updates.deletes {
        conn.execute(
            "DELETE FROM mail_source_files WHERE source_name = ?1 AND file_key = ?2",
            params![source_name, key],
        )?;
    }
    Ok(())
}

/// Applies `updates` in its own `BEGIN IMMEDIATE` transaction. Convenience for
/// tests and simple callers; central ingestion should use
/// [`apply_cursor_updates_tx`] inside its message/occurrence transaction.
pub fn apply_cursor_updates(
    store: &CentralMailStore,
    source_name: &str,
    updates: &CursorUpdateBatch,
    now: &str,
) -> Result<(), DurableCursorError> {
    let mut conn = store.connect_writable()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    apply_cursor_updates_tx(&tx, source_name, updates, now)?;
    tx.commit()?;
    Ok(())
}

fn validate_cursor_text(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), DurableCursorError> {
    if value.trim().is_empty() {
        return Err(DurableCursorError::Validation {
            field,
            reason: "must not be empty",
        });
    }
    if value.len() > max_bytes {
        return Err(DurableCursorError::Validation {
            field,
            reason: "exceeds maximum length",
        });
    }
    if value.contains('\0') {
        return Err(DurableCursorError::Validation {
            field,
            reason: "must not contain NUL",
        });
    }
    Ok(())
}

fn validate_cursor_optional_text(
    field: &'static str,
    value: &Option<String>,
    max_bytes: usize,
) -> Result<(), DurableCursorError> {
    if let Some(value) = value {
        if value.len() > max_bytes {
            return Err(DurableCursorError::Validation {
                field,
                reason: "exceeds maximum length",
            });
        }
        if value.contains('\0') {
            return Err(DurableCursorError::Validation {
                field,
                reason: "must not contain NUL",
            });
        }
    }
    Ok(())
}

fn validate_cursor_timestamp(field: &'static str, value: &str) -> Result<(), DurableCursorError> {
    if value.is_empty()
        || value.len() > 64
        || value.contains('\0')
        || DateTime::parse_from_rfc3339(value).is_err()
    {
        return Err(DurableCursorError::InvalidTimestamp { field });
    }
    Ok(())
}
