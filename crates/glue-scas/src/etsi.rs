//! ETSI NFV-SEC 028-031 deliver listing, download/cache and PDF ingestion (S3-06).
//!
//! Ports the legacy `scas_doc_processor/etsi_ingest.py` pipeline onto the
//! structured document IR and the S3-01/S3-02 parser/ingestion layers:
//!
//! - ETSI deliver index parsing and numeric version ordering;
//! - bounded HTTP fetching with injectable transport/sleep and the legacy
//!   exponential backoff retry policy;
//! - PDF -> IR -> legacy-compatible SCAS tree without a Markdown/Python
//!   intermediate (headings, wrapped heading merge, start at clause 4, Annex
//!   stop, label flattening and preamble dropping);
//! - ETSI NFV-SEC metadata and append-only SQLite ingestion;
//! - batch/spec ingestion with atomic PDF caching, latest-only selection and
//!   per-edition failure collection.
//!
//! Library functions never print to stdout/stderr and never spawn processes.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ingest::{ingest_document, DocMetadataInput, IngestError, IngestOutcome, IngestWarning};
use crate::ir::{
    collapse_ws, extract_heading_number, finalize_ir, plain_runs, DocumentIr, IrBlock, IrError,
    IrRange,
};
use crate::parser::{parse_ir_with_doc_file, ScasParseResult, ScasParseWarning};

/// ETSI deliver URL template for NFV-SEC documents.
pub const DELIVER_BASE: &str = "https://www.etsi.org/deliver/etsi_gs/NFV-SEC/{rng}/{number}/";
/// Default ETSI deliver version range directory.
pub const DEFAULT_RANGE: &str = "001_099";

/// NFV-SEC document number -> network product class (`nf_name`).
pub const NFV_SEC_SPECS: [(&str, &str); 4] = [
    ("028", "Generic NFV-MANO"),
    ("029", "VIM"),
    ("030", "VNFM"),
    ("031", "NFVO"),
];

/// Default HTTP timeout in seconds (legacy `FETCH_TIMEOUT`).
pub const FETCH_TIMEOUT: u64 = 60;
/// Default number of retries after the initial attempt (legacy `FETCH_RETRIES`).
pub const FETCH_RETRIES: u32 = 3;
/// Default retry backoff in seconds (legacy `FETCH_BACKOFF`).
pub const FETCH_BACKOFF: f64 = 1.0;
/// HTTP status codes treated as transient (legacy `RETRYABLE_HTTP_CODES`).
pub const RETRYABLE_HTTP_CODES: &[u16] = &[408, 425, 429, 500, 502, 503, 504];
/// User-Agent sent to the ETSI deliver server.
pub const USER_AGENT: &str = "Mozilla/5.0 (scas-doc-processor/etsi_ingest)";
/// Default upper bound for a single fetched response body.
pub const DEFAULT_MAX_FETCH_BYTES: u64 = 64 * 1024 * 1024;

/// SCAS field labels (lowercase; matched case-insensitively).
pub const FIELD_LABELS: &[&str] = &[
    "requirement name",
    "requirement reference",
    "requirement references",
    "requirement description",
    "threat reference",
    "threat references",
    "test name",
    "purpose",
    "pre-condition",
    "pre-conditions",
    "execution step",
    "execution steps",
    "expected results",
    "expected format of evidence",
];

/// Preamble/wrapper labels dropped during field flattening.
pub const PREAMBLE_LABELS: &[&str] = &["test case", "procedure and execution steps"];

/// Look up the NFV-SEC network product class name.
pub fn nfv_sec_name(spec: &str) -> Option<&'static str> {
    NFV_SEC_SPECS
        .iter()
        .find_map(|(number, name)| (*number == spec).then_some(*name))
}

/// Typed errors from ETSI delivery, parsing, caching and ingestion.
#[derive(Debug, Error)]
pub enum EtsiError {
    #[error(transparent)]
    Ir(#[from] IrError),

    #[error(transparent)]
    Ingest(#[from] IngestError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Database(#[from] glue_core::db::DbError),

    /// A fetch failed immediately for a non-retryable reason.
    #[error("failed to fetch {url}: {reason}")]
    Fetch { url: String, reason: String },

    /// All fetch attempts were exhausted.
    #[error("failed to fetch {url} after {attempts} attempts: {last_error}")]
    FetchExhausted {
        url: String,
        attempts: u32,
        last_error: String,
    },

    /// A cache/listing file could not be read or written.
    #[error("failed to access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// An NFV-SEC document number outside 028-031 was supplied.
    #[error("unknown NFV-SEC document number: {0}")]
    UnknownSpec(String),

    /// A version is not a dotted `major.minor.patch` triple.
    #[error("invalid NFV-SEC version: {0}")]
    InvalidVersion(String),

    /// A PDF name from a listing cannot be used as a cache filename.
    #[error("unsafe cache filename: {0}")]
    UnsafeFileName(String),

    /// An internal invariant or document shape check failed.
    #[error("invalid ETSI document: {0}")]
    InvalidDocument(String),
}

/// Failure of one HTTP attempt, classified for the retry policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchAttemptError {
    /// HTTP status when the attempt received a status response.
    pub status: Option<u16>,
    /// Whether the retry loop may retry this failure.
    pub retryable: bool,
    /// Human-readable error description.
    pub message: String,
}

impl FetchAttemptError {
    /// Classify an HTTP status response using [`RETRYABLE_HTTP_CODES`].
    pub fn http_status(code: u16, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let message = if reason.trim().is_empty() {
            format!("HTTP Error {code}")
        } else {
            format!("HTTP Error {code}: {reason}")
        };
        Self {
            status: Some(code),
            retryable: RETRYABLE_HTTP_CODES.contains(&code),
            message,
        }
    }

    /// A retryable transport failure (connection, TLS, timeout, I/O).
    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            status: None,
            retryable: true,
            message: message.into(),
        }
    }

    /// A retryable timeout failure.
    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            status: None,
            retryable: true,
            message: message.into(),
        }
    }

    /// A non-retryable protocol/size/validation failure.
    pub fn non_retryable(message: impl Into<String>) -> Self {
        Self {
            status: None,
            retryable: false,
            message: message.into(),
        }
    }
}

/// Injectable blocking HTTP transport used by the retry layer.
pub trait HttpFetch {
    /// Fetch `url`, respecting `timeout`, or return a classified failure.
    fn fetch(&self, url: &str, timeout: Duration) -> Result<Vec<u8>, FetchAttemptError>;
}

/// Concrete `ureq` transport with the legacy User-Agent, timeouts and a body
/// size limit.
#[derive(Debug, Clone)]
pub struct UreqHttpFetch {
    timeout: Duration,
    max_bytes: u64,
}

impl UreqHttpFetch {
    /// Build a client with the given per-request timeout and the default body
    /// size limit.
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            max_bytes: DEFAULT_MAX_FETCH_BYTES,
        }
    }

    /// Override the maximum accepted response body size.
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

impl Default for UreqHttpFetch {
    fn default() -> Self {
        Self::new(Duration::from_secs(FETCH_TIMEOUT))
    }
}

impl HttpFetch for UreqHttpFetch {
    fn fetch(&self, url: &str, timeout: Duration) -> Result<Vec<u8>, FetchAttemptError> {
        let agent = ureq::AgentBuilder::new()
            .timeout(self.timeout)
            .timeout_connect(self.timeout)
            .timeout_read(self.timeout)
            .timeout_write(self.timeout)
            .redirects(5)
            .user_agent(USER_AGENT)
            .build();
        let request_timeout = if timeout.is_zero() {
            self.timeout
        } else {
            timeout
        };
        let response = agent
            .get(url)
            .timeout(request_timeout)
            .set("Accept-Encoding", "identity")
            .call()
            .map_err(|error| match error {
                ureq::Error::Status(code, response) => {
                    FetchAttemptError::http_status(code, response.status_text().to_string())
                }
                ureq::Error::Transport(transport) => {
                    FetchAttemptError::transport(transport.to_string())
                }
            })?;
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(FetchAttemptError::http_status(
                status,
                response.status_text().to_string(),
            ));
        }
        if let Some(length) = response
            .header("Content-Length")
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            if length > self.max_bytes {
                return Err(FetchAttemptError::non_retryable(format!(
                    "response body of {length} bytes exceeds limit {}",
                    self.max_bytes
                )));
            }
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .take(self.max_bytes.saturating_add(1))
            .read_to_end(&mut body)
            .map_err(|source| FetchAttemptError::transport(source.to_string()))?;
        if u64::try_from(body.len()).unwrap_or(u64::MAX) > self.max_bytes {
            return Err(FetchAttemptError::non_retryable(format!(
                "response body exceeds limit {} bytes",
                self.max_bytes
            )));
        }
        Ok(body)
    }
}

/// Fetch `url` with the legacy exponential backoff retry policy.
///
/// `retries` is the number of retries after the initial attempt, so a value of
/// 3 performs up to 4 attempts. Retryable failures sleep
/// `backoff * 2^(attempt - 1)` seconds before the next attempt; non-retryable
/// failures return [`EtsiError::Fetch`] immediately. Exhausted retries return
/// [`EtsiError::FetchExhausted`].
pub fn retry_fetch<F, S>(
    url: &str,
    mut fetch: F,
    retries: u32,
    backoff: f64,
    mut sleep: S,
) -> Result<Vec<u8>, EtsiError>
where
    F: FnMut(&str) -> Result<Vec<u8>, FetchAttemptError>,
    S: FnMut(f64),
{
    let attempts = retries.saturating_add(1);
    let mut last_error: Option<FetchAttemptError> = None;
    for attempt in 1..=attempts {
        match fetch(url) {
            Ok(bytes) => return Ok(bytes),
            Err(error) => {
                if !error.retryable {
                    return Err(EtsiError::Fetch {
                        url: url.to_string(),
                        reason: error.message,
                    });
                }
                if attempt < attempts {
                    let delay = backoff * 2f64.powi(i32::try_from(attempt - 1).unwrap_or(i32::MAX));
                    sleep(delay);
                }
                last_error = Some(error);
            }
        }
    }
    let last_error = last_error
        .map(|error| error.message)
        .unwrap_or_else(|| "unknown error".to_string());
    Err(EtsiError::FetchExhausted {
        url: url.to_string(),
        attempts,
        last_error,
    })
}

/// Fetch using an injected [`HttpFetch`] and sleep callback.
pub fn fetch_bytes_with<H, S>(
    client: &H,
    url: &str,
    timeout: Duration,
    retries: u32,
    backoff: f64,
    sleep: S,
) -> Result<Vec<u8>, EtsiError>
where
    H: HttpFetch + ?Sized,
    S: FnMut(f64),
{
    retry_fetch(
        url,
        |url| client.fetch(url, timeout),
        retries,
        backoff,
        sleep,
    )
}

/// Fetch bytes using the concrete `ureq` client and default legacy settings.
pub fn fetch_bytes(
    url: &str,
    timeout: Duration,
    retries: u32,
    backoff: f64,
) -> Result<Vec<u8>, EtsiError> {
    let client = UreqHttpFetch::new(timeout);
    fetch_bytes_with(&client, url, timeout, retries, backoff, |delay| {
        if delay > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(delay));
        }
    })
}

/// Fetch bytes with the default timeout/retries/backoff.
pub fn fetch_bytes_default(url: &str) -> Result<Vec<u8>, EtsiError> {
    fetch_bytes(
        url,
        Duration::from_secs(FETCH_TIMEOUT),
        FETCH_RETRIES,
        FETCH_BACKOFF,
    )
}

/// Fetch text (UTF-8 with replacement) using the concrete `ureq` client.
pub fn fetch_text(
    url: &str,
    timeout: Duration,
    retries: u32,
    backoff: f64,
) -> Result<String, EtsiError> {
    let bytes = fetch_bytes(url, timeout, retries, backoff)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Fetch text with the default timeout/retries/backoff.
pub fn fetch_text_default(url: &str) -> Result<String, EtsiError> {
    fetch_text(
        url,
        Duration::from_secs(FETCH_TIMEOUT),
        FETCH_RETRIES,
        FETCH_BACKOFF,
    )
}

fn version_dir_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\d{2})\.(\d{2})\.(\d{2})(?:_\d+)?$")
            .expect("static ETSI version directory regex is valid")
    })
}

/// Parse an ETSI deliver version directory name (`'05.01.01_60' -> '5.1.1'`).
///
/// Paths are reduced to their final POSIX basename first, matching the legacy
/// `pathlib.PurePosixPath(...).name.rstrip("/")` behavior.
pub fn parse_version_dir(name: &str) -> Option<String> {
    let trimmed = name.trim_end_matches('/');
    let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let captures = version_dir_re().captures(basename)?;
    let major: u32 = captures.get(1)?.as_str().parse().ok()?;
    let minor: u32 = captures.get(2)?.as_str().parse().ok()?;
    let patch: u32 = captures.get(3)?.as_str().parse().ok()?;
    Some(format!("{major}.{minor}.{patch}"))
}

fn href_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)href="([^"]+)""#).expect("static ETSI href regex is valid"))
}

fn deliver_url(url_base: &str, spec: &str, rng: &str) -> String {
    url_base.replace("{rng}", rng).replace("{number}", spec)
}

fn version_tuple(version: &str) -> (u32, u32, u32) {
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// List ``(version_dir, version)`` pairs for one NFV-SEC document number.
///
/// Hrefs are matched case-insensitively, reduced to their basename, filtered
/// by [`parse_version_dir`], deduplicated and sorted numerically by version
/// tuple.
pub fn list_versions<F>(
    spec: &str,
    mut fetch_text: F,
    url_base: &str,
    rng: &str,
) -> Result<Vec<(String, String)>, EtsiError>
where
    F: FnMut(&str) -> Result<String, EtsiError>,
{
    let url = deliver_url(url_base, spec, rng);
    let html = fetch_text(&url)?;
    let mut pairs: Vec<(String, String)> = Vec::new();
    for captures in href_re().captures_iter(&html) {
        let Some(href) = captures.get(1).map(|capture| capture.as_str()) else {
            continue;
        };
        let trimmed = href.trim_end_matches('/');
        let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
        if let Some(version) = parse_version_dir(name) {
            pairs.push((name.to_string(), version));
        }
    }
    pairs.sort_by(|left, right| {
        version_tuple(&left.1)
            .cmp(&version_tuple(&right.1))
            .then_with(|| left.0.cmp(&right.0))
    });
    pairs.dedup();
    Ok(pairs)
}

/// List PDF basenames inside one version directory.
pub fn list_pdf_files<F>(
    spec: &str,
    version_dir: &str,
    mut fetch_text: F,
    url_base: &str,
    rng: &str,
) -> Result<Vec<String>, EtsiError>
where
    F: FnMut(&str) -> Result<String, EtsiError>,
{
    let url = format!("{}{version_dir}/", deliver_url(url_base, spec, rng));
    let html = fetch_text(&url)?;
    let mut files = Vec::new();
    for captures in href_re().captures_iter(&html) {
        let Some(href) = captures.get(1).map(|capture| capture.as_str()) else {
            continue;
        };
        if href.to_ascii_lowercase().ends_with(".pdf") {
            let basename = href.rsplit('/').next().unwrap_or(href);
            files.push(basename.to_string());
        }
    }
    Ok(files)
}

fn is_preferred_pdf(spec: &str, file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.starts_with(&format!("gs_nfv-sec{spec}v"))
        || lower.starts_with(&format!("gs nfv-sec{spec}v"))
}

// --------------------------------------------------------------------------
// PDF / IR -> parser IR
// --------------------------------------------------------------------------

/// Metadata for one NFV-SEC edition, matching legacy `doc_metadata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtsiDocMetadata {
    pub doc_number: String,
    pub doc_id: String,
    pub nf_name: String,
    pub version: String,
}

impl EtsiDocMetadata {
    /// Convert to the S3-02 explicit metadata override shape.
    pub fn to_doc_metadata_input(&self) -> DocMetadataInput {
        DocMetadataInput {
            doc_number: Some(self.doc_number.clone()),
            nf_name: Some(self.nf_name.clone()),
            doc_id: Some(self.doc_id.clone()),
            version: Some(self.version.clone()),
        }
    }
}

/// Compute ETSI NFV-SEC metadata for one edition (exact legacy mapping).
pub fn doc_metadata(spec: &str, version: &str) -> EtsiDocMetadata {
    let doc_number = format!("NFV-SEC-{spec}");
    EtsiDocMetadata {
        doc_id: format!("{doc_number}-{version}"),
        doc_number,
        nf_name: nfv_sec_name(spec).unwrap_or("").to_string(),
        version: version.to_string(),
    }
}

fn label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let mut labels: Vec<&str> = FIELD_LABELS.to_vec();
        let mut preamble: Vec<&str> = PREAMBLE_LABELS.to_vec();
        preamble.sort_unstable();
        labels.extend(preamble);
        let alternation = labels
            .iter()
            .map(|label| format!(r"{}\b", regex::escape(label)))
            .collect::<Vec<_>>()
            .join("|");
        Regex::new(&format!(
            r"(?i)^(?P<label>{alternation})(?P<colon>:)?(?P<rest>\s*(?P<inline>.*))$"
        ))
        .expect("static ETSI label regex is valid")
    })
}

fn clause4_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^4(?:\s|\.)").expect("static clause 4 regex is valid"))
}

fn numbered_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d+(?:\.\d+)*\s").expect("static numbered heading regex is valid")
    })
}

#[derive(Debug, Clone)]
enum EntryKind {
    Heading { level: u8, text: String },
    Body { text: String },
}

#[derive(Debug, Clone)]
struct Entry {
    page: u32,
    kind: EntryKind,
}

fn running_header_texts(ir: &DocumentIr) -> BTreeSet<String> {
    let mut texts = BTreeSet::new();
    for line in ir.lines() {
        let tokens: Vec<_> = line
            .tokens
            .iter()
            .filter(|token| !token.text.trim().is_empty())
            .collect();
        if tokens.is_empty() {
            continue;
        }
        let all_bold = tokens.iter().all(|token| {
            token
                .font
                .as_deref()
                .is_some_and(|font| font.to_ascii_lowercase().contains("bold"))
        });
        let max_size = tokens
            .iter()
            .map(|token| token.font_size.unwrap_or(token.height))
            .fold(0.0_f64, f64::max);
        if all_bold && max_size <= 9.5 {
            let text = collapse_ws(&line.text);
            if !text.is_empty() {
                texts.insert(text);
            }
        }
    }
    texts
}

fn entries_from_ir(ir: &DocumentIr) -> Vec<Entry> {
    let running_headers = running_header_texts(ir);
    let mut entries = Vec::new();
    for block in &ir.blocks {
        match block {
            IrBlock::Heading {
                level, text, range, ..
            } => {
                let text = collapse_ws(text);
                if text.is_empty() || running_headers.contains(&text) {
                    continue;
                }
                entries.push(Entry {
                    page: range.page,
                    kind: EntryKind::Heading {
                        level: (*level).clamp(1, 6),
                        text,
                    },
                });
            }
            IrBlock::Paragraph { text, range, .. } => {
                for raw in text.lines() {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let collapsed = collapse_ws(trimmed);
                    if running_headers.contains(&collapsed) {
                        continue;
                    }
                    entries.push(Entry {
                        page: range.page,
                        kind: EntryKind::Body {
                            text: trimmed.to_string(),
                        },
                    });
                }
            }
            IrBlock::Table { rows, range } => {
                for row in rows {
                    for cell in &row.cells {
                        for raw in cell.text.lines() {
                            let trimmed = raw.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let collapsed = collapse_ws(trimmed);
                            if running_headers.contains(&collapsed) {
                                continue;
                            }
                            entries.push(Entry {
                                page: range.page,
                                kind: EntryKind::Body {
                                    text: trimmed.to_string(),
                                },
                            });
                        }
                    }
                }
            }
            IrBlock::PageBreak { .. } => {}
        }
    }
    entries
}

fn merge_heading_entries(entries: Vec<Entry>) -> Vec<Entry> {
    let mut merged: Vec<Entry> = Vec::new();
    for entry in entries {
        let combined = match (&mut merged.last_mut(), &entry) {
            (
                Some(Entry {
                    kind:
                        EntryKind::Heading {
                            level: last_level,
                            text: last_text,
                        },
                    ..
                }),
                Entry {
                    kind:
                        EntryKind::Heading {
                            level: next_level,
                            text: next_text,
                        },
                    ..
                },
            ) if *last_level == *next_level => {
                last_text.push(' ');
                last_text.push_str(next_text);
                *last_text = collapse_ws(last_text);
                true
            }
            _ => false,
        };
        if !combined {
            merged.push(entry);
        }
    }
    merged
}

fn heading_block(level: u8, text: &str, page: u32) -> IrBlock {
    IrBlock::Heading {
        level: level.clamp(1, 6),
        number: extract_heading_number(text),
        text: text.to_string(),
        range: IrRange {
            start: 0,
            end: 0,
            page,
        },
    }
}

fn paragraph_block(
    text: String,
    label: Option<String>,
    value: Option<String>,
    page: u32,
) -> IrBlock {
    let runs = plain_runs(&text);
    IrBlock::Paragraph {
        text,
        style: None,
        label,
        value,
        runs,
        range: IrRange {
            start: 0,
            end: 0,
            page,
        },
    }
}

/// Convert a raw ETSI NFV-SEC document IR into the filtered, parser-compatible
/// IR.
///
/// The transform mirrors legacy `pdf_to_markdown` semantics over IR entries:
///
/// - running Helvetica-Bold <=9.5 pt headers/footers and blank lines are
///   dropped (IR tokens are used to identify them when present);
/// - consecutive same-level heading entries merge, including across page
///   breaks, so number/wrapped-title lines become one heading;
/// - parsing starts at the first heading matching `^4(?:\s|\.)`, then the
///   first numbered heading (`^\d+(?:\.\d+)*\s`), else at the start;
/// - the first heading starting with `Annex` is emitted as level 5 and stops
///   the document;
/// - known SCAS field labels (case-insensitive, optional colon) flatten their
///   inline value and following body lines into `Label: value`; preamble labels
///   (`Test case`, `Procedure and execution steps`) are dropped; free body
///   lines are emitted verbatim.
pub fn etsi_ir_to_parser_ir(ir: &DocumentIr) -> DocumentIr {
    let merged = merge_heading_entries(entries_from_ir(ir));
    let start = merged
        .iter()
        .position(|entry| match &entry.kind {
            EntryKind::Heading { text, .. } => clause4_re().is_match(text),
            EntryKind::Body { .. } => false,
        })
        .or_else(|| {
            merged.iter().position(|entry| match &entry.kind {
                EntryKind::Heading { text, .. } => numbered_heading_re().is_match(text),
                EntryKind::Body { .. } => false,
            })
        })
        .unwrap_or(0);

    let mut blocks = Vec::new();
    let mut index = start;
    while index < merged.len() {
        let entry = &merged[index];
        match &entry.kind {
            EntryKind::Heading { level, text } => {
                if text.starts_with("Annex") {
                    blocks.push(heading_block(5, text, entry.page));
                    break;
                }
                blocks.push(heading_block(*level, text, entry.page));
                index += 1;
            }
            EntryKind::Body { text } => {
                if let Some(captures) = label_re().captures(text) {
                    let label = captures
                        .name("label")
                        .map(|capture| capture.as_str().to_string())
                        .unwrap_or_default();
                    if PREAMBLE_LABELS
                        .iter()
                        .any(|preamble| preamble.eq_ignore_ascii_case(&label))
                    {
                        index += 1;
                        continue;
                    }
                    let inline = captures
                        .name("inline")
                        .map(|capture| capture.as_str())
                        .unwrap_or("");
                    let mut parts = Vec::new();
                    if !inline.is_empty() {
                        parts.push(inline.to_string());
                    }
                    let page = entry.page;
                    index += 1;
                    while index < merged.len() {
                        let next = &merged[index];
                        match &next.kind {
                            EntryKind::Heading { .. } => break,
                            EntryKind::Body { text: next_text } => {
                                if label_re().captures(next_text).is_some() {
                                    break;
                                }
                                parts.push(next_text.clone());
                                index += 1;
                            }
                        }
                    }
                    let value = collapse_ws(&parts.join(" "));
                    let text = if value.is_empty() {
                        format!("{label}:")
                    } else {
                        format!("{label}: {value}")
                    };
                    blocks.push(paragraph_block(text, Some(label), Some(value), page));
                } else {
                    blocks.push(paragraph_block(text.clone(), None, None, entry.page));
                    index += 1;
                }
            }
        }
    }

    let mut filtered = DocumentIr::new();
    filtered.metadata = ir.metadata.clone();
    filtered.blocks = blocks;
    finalize_ir(&mut filtered);
    filtered
}

/// Parse PDF bytes with the pure-Rust adapter and convert them to the
/// filtered parser-compatible IR.
pub fn etsi_pdf_to_parser_ir(pdf_bytes: &[u8]) -> Result<DocumentIr, EtsiError> {
    let ir = crate::pdf::parse_pdf(pdf_bytes)?;
    Ok(etsi_ir_to_parser_ir(&ir))
}

/// Convert an IR to filtered parser IR and parse it with the S3-01 parser.
pub fn parse_etsi_ir(ir: &DocumentIr, doc_file: impl Into<String>) -> ScasParseResult {
    let filtered = etsi_ir_to_parser_ir(ir);
    parse_ir_with_doc_file(&filtered, doc_file)
}

/// Parse PDF bytes into the legacy-compatible SCAS document tree.
pub fn parse_etsi_pdf(
    pdf_bytes: &[u8],
    doc_file: impl Into<String>,
) -> Result<ScasParseResult, EtsiError> {
    let filtered = etsi_pdf_to_parser_ir(pdf_bytes)?;
    Ok(parse_ir_with_doc_file(&filtered, doc_file))
}

// --------------------------------------------------------------------------
// Ingestion
// --------------------------------------------------------------------------

/// Result of ingesting one ETSI edition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtsiIngestOutcome {
    pub metadata: EtsiDocMetadata,
    /// Number of newly inserted tests (0 for an existing document).
    pub new_tests: usize,
    /// Number of test cases parsed from this edition, including skipped ones.
    pub parsed_tests: usize,
    /// True when the `doc_id` already existed and was skipped.
    pub existing_doc: bool,
    /// Info log lines returned by the ingestion writer.
    pub logs: Vec<String>,
    /// Structured ingestion warnings.
    pub warnings: Vec<IngestWarning>,
    /// Recoverable parser warnings.
    pub parse_warnings: Vec<ScasParseWarning>,
    /// Full S3-02 ingestion outcome.
    pub outcome: IngestOutcome,
}

/// A target connection or database path for ETSI ingestion.
pub trait EtsiDbTarget {
    /// Run `f` with a writable connection. File paths open via
    /// [`glue_core::db::open`] inside a transaction.
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
    ) -> Result<T, EtsiError>;
}

impl EtsiDbTarget for Connection {
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
    ) -> Result<T, EtsiError> {
        f(self)
    }
}

impl EtsiDbTarget for &Connection {
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
    ) -> Result<T, EtsiError> {
        f(self)
    }
}

impl EtsiDbTarget for &mut Connection {
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
    ) -> Result<T, EtsiError> {
        let conn: &Connection = self;
        f(conn)
    }
}

fn with_path_connection<T>(
    path: &Path,
    f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
) -> Result<T, EtsiError> {
    let mut conn = glue_core::db::open(path).map_err(EtsiError::Database)?;
    let tx = conn.transaction().map_err(EtsiError::Sqlite)?;
    let result = f(&tx)?;
    tx.commit().map_err(EtsiError::Sqlite)?;
    Ok(result)
}

impl EtsiDbTarget for &Path {
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
    ) -> Result<T, EtsiError> {
        with_path_connection(self, f)
    }
}

impl EtsiDbTarget for PathBuf {
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
    ) -> Result<T, EtsiError> {
        with_path_connection(self, f)
    }
}

impl EtsiDbTarget for &PathBuf {
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, EtsiError>,
    ) -> Result<T, EtsiError> {
        with_path_connection(self, f)
    }
}

fn validate_spec(spec: &str) -> Result<(), EtsiError> {
    if nfv_sec_name(spec).is_some() {
        Ok(())
    } else {
        Err(EtsiError::UnknownSpec(spec.to_string()))
    }
}

fn validate_version(version: &str) -> Result<(), EtsiError> {
    let parts: Vec<&str> = version.split('.').collect();
    let valid = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
        && parts.iter().all(|part| part.parse::<u32>().is_ok());
    if valid {
        Ok(())
    } else {
        Err(EtsiError::InvalidVersion(version.to_string()))
    }
}

fn ingest_filtered_ir<T: EtsiDbTarget + ?Sized>(
    target: &T,
    filtered: &DocumentIr,
    spec: &str,
    version: &str,
) -> Result<EtsiIngestOutcome, EtsiError> {
    validate_spec(spec)?;
    validate_version(version)?;
    let metadata = doc_metadata(spec, version);
    let doc_file = format!("{}.md", metadata.doc_id);
    let parsed = parse_ir_with_doc_file(filtered, doc_file);
    let parsed_tests = parsed
        .document
        .sections
        .iter()
        .map(|section| section.testcases.len())
        .sum::<usize>();
    let input = metadata.to_doc_metadata_input();
    let outcome = target.with_connection(|conn| {
        ingest_document(conn, &parsed.document, &input).map_err(EtsiError::from)
    })?;
    let new_tests = outcome.new_tests;
    let existing_doc = outcome.existing_doc;
    let logs = outcome.info_logs.clone();
    let warnings = outcome.warnings.clone();
    Ok(EtsiIngestOutcome {
        metadata,
        new_tests,
        parsed_tests,
        existing_doc,
        logs,
        warnings,
        parse_warnings: parsed.warnings,
        outcome,
    })
}

/// Convert a raw ETSI IR and append its document/tests to the SCAS database.
pub fn ingest_etsi_ir<T: EtsiDbTarget>(
    target: T,
    ir: &DocumentIr,
    spec: &str,
    version: &str,
) -> Result<EtsiIngestOutcome, EtsiError> {
    validate_spec(spec)?;
    validate_version(version)?;
    let filtered = etsi_ir_to_parser_ir(ir);
    ingest_filtered_ir(&target, &filtered, spec, version)
}

fn ingest_pdf_with<T: EtsiDbTarget + ?Sized>(
    target: &T,
    pdf_bytes: &[u8],
    spec: &str,
    version: &str,
) -> Result<EtsiIngestOutcome, EtsiError> {
    validate_spec(spec)?;
    validate_version(version)?;
    let filtered = etsi_pdf_to_parser_ir(pdf_bytes)?;
    ingest_filtered_ir(target, &filtered, spec, version)
}

/// Parse an ETSI NFV-SEC PDF and append its document/tests to the SCAS
/// database.
///
/// `target` may be a `&Connection`, `&mut Connection`, a database `Path` or
/// `PathBuf`. File paths are opened with [`glue_core::db::open`] in a
/// transaction; the schema is ensured by [`ingest_document`].
pub fn ingest_etsi_pdf<T: EtsiDbTarget>(
    target: T,
    pdf_bytes: &[u8],
    spec: &str,
    version: &str,
) -> Result<EtsiIngestOutcome, EtsiError> {
    ingest_pdf_with(&target, pdf_bytes, spec, version)
}

// --------------------------------------------------------------------------
// Batch/spec download + cache + ingestion
// --------------------------------------------------------------------------

/// Outcome status of one edition in a batch/spec run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EtsiEditionStatus {
    Ingested,
    MissingPdf,
    Failed,
}

/// Per-edition batch result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtsiEditionResult {
    pub spec: String,
    pub version_dir: String,
    pub version: String,
    pub pdf_name: Option<String>,
    pub status: EtsiEditionStatus,
    pub cached: bool,
    pub downloaded: bool,
    pub new_tests: usize,
    pub existing_doc: bool,
    /// Info progress and error lines for this edition.
    pub logs: Vec<String>,
    /// Warning lines for this edition.
    pub warnings: Vec<String>,
    /// Failure description when `status == Failed`.
    pub error: Option<String>,
    /// Structured ingestion result when ingestion ran successfully.
    pub outcome: Option<EtsiIngestOutcome>,
}

/// Per-spec batch result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtsiSpecOutcome {
    pub spec: String,
    pub versions_found: usize,
    pub editions: Vec<EtsiEditionResult>,
    pub logs: Vec<String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub new_tests: usize,
}

/// Multi-spec batch result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EtsiBatchOutcome {
    pub results: Vec<EtsiSpecOutcome>,
    pub logs: Vec<String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub new_tests: usize,
}

fn io_error(path: impl AsRef<Path>, source: std::io::Error) -> EtsiError {
    EtsiError::Io {
        path: path.as_ref().to_path_buf(),
        source,
    }
}

fn safe_cache_path(cache_dir: &Path, pdf_name: &str) -> Result<PathBuf, EtsiError> {
    let valid = !pdf_name.is_empty()
        && pdf_name != "."
        && pdf_name != ".."
        && !pdf_name.contains('/')
        && !pdf_name.contains('\\')
        && !pdf_name.contains('\0')
        && Path::new(pdf_name)
            .file_name()
            .is_some_and(|file_name| file_name == OsStr::new(pdf_name));
    if !valid {
        return Err(EtsiError::UnsafeFileName(pdf_name.to_string()));
    }
    Ok(cache_dir.join(pdf_name))
}

fn write_cache(path: &Path, data: &[u8]) -> Result<(), EtsiError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
        }
    }
    let file_name = path.file_name().ok_or_else(|| {
        EtsiError::InvalidDocument(format!("invalid cache path {}", path.display()))
    })?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(io_error(&tmp_path, source));
    }
    fs::rename(&tmp_path, path).map_err(|source| io_error(path, source))?;
    Ok(())
}

fn record_edition_failure(edition: &mut EtsiEditionResult, message: String) {
    edition.status = EtsiEditionStatus::Failed;
    edition.logs.push(message.clone());
    edition.error = Some(message);
}

fn process_edition<T, FT, FB>(
    target: &T,
    spec: &str,
    version_dir: &str,
    version: &str,
    fetch_text: &mut FT,
    fetch_bytes: &mut FB,
    cache_dir: Option<&Path>,
) -> EtsiEditionResult
where
    T: EtsiDbTarget + ?Sized,
    FT: FnMut(&str) -> Result<String, EtsiError> + ?Sized,
    FB: FnMut(&str) -> Result<Vec<u8>, EtsiError> + ?Sized,
{
    let mut edition = EtsiEditionResult {
        spec: spec.to_string(),
        version_dir: version_dir.to_string(),
        version: version.to_string(),
        pdf_name: None,
        status: EtsiEditionStatus::Failed,
        cached: false,
        downloaded: false,
        new_tests: 0,
        existing_doc: false,
        logs: Vec::new(),
        warnings: Vec::new(),
        error: None,
        outcome: None,
    };

    let files = match list_pdf_files(
        spec,
        version_dir,
        &mut *fetch_text,
        DELIVER_BASE,
        DEFAULT_RANGE,
    ) {
        Ok(files) => files,
        Err(error) => {
            record_edition_failure(
                &mut edition,
                format!("NFV-SEC {spec} {version}: failed to list PDFs: {error}"),
            );
            return edition;
        }
    };
    let Some(pdf_name) = files
        .iter()
        .find(|file| is_preferred_pdf(spec, file))
        .cloned()
        .or_else(|| files.first().cloned())
    else {
        edition.status = EtsiEditionStatus::MissingPdf;
        edition
            .warnings
            .push(format!("NFV-SEC {spec} {version}: no PDF found"));
        return edition;
    };
    edition.pdf_name = Some(pdf_name.clone());

    let cache_path = match cache_dir {
        Some(dir) => match safe_cache_path(dir, &pdf_name) {
            Ok(path) => Some(path),
            Err(error) => {
                record_edition_failure(
                    &mut edition,
                    format!("NFV-SEC {spec} {version}: unsafe cache filename: {error}"),
                );
                return edition;
            }
        },
        None => None,
    };

    let data = match &cache_path {
        Some(path) if path.metadata().is_ok_and(|metadata| metadata.len() > 0) => {
            match fs::read(path) {
                Ok(bytes) => {
                    edition.cached = true;
                    bytes
                }
                Err(source) => {
                    record_edition_failure(
                        &mut edition,
                        format!(
                            "NFV-SEC {spec} {version}: failed to read cache {}: {source}",
                            path.display()
                        ),
                    );
                    return edition;
                }
            }
        }
        _ => {
            let url = format!(
                "{}{version_dir}/{pdf_name}",
                deliver_url(DELIVER_BASE, spec, DEFAULT_RANGE)
            );
            edition
                .logs
                .push(format!("NFV-SEC {spec} {version}: downloading {pdf_name}"));
            let bytes = match fetch_bytes(&url) {
                Ok(bytes) => bytes,
                Err(error) => {
                    record_edition_failure(
                        &mut edition,
                        format!("NFV-SEC {spec} {version}: download failed: {error}"),
                    );
                    return edition;
                }
            };
            edition.downloaded = true;
            if let Some(path) = &cache_path {
                if let Err(error) = write_cache(path, &bytes) {
                    record_edition_failure(
                        &mut edition,
                        format!("NFV-SEC {spec} {version}: failed to write cache: {error}"),
                    );
                    return edition;
                }
            }
            bytes
        }
    };

    match ingest_pdf_with(target, &data, spec, version) {
        Ok(outcome) => {
            edition.status = EtsiEditionStatus::Ingested;
            edition.new_tests = outcome.new_tests;
            edition.existing_doc = outcome.existing_doc;
            edition.logs.extend(outcome.logs.iter().cloned());
            edition
                .warnings
                .extend(outcome.parse_warnings.iter().map(ToString::to_string));
            edition
                .warnings
                .extend(outcome.warnings.iter().map(ToString::to_string));
            edition.logs.push(format!(
                "NFV-SEC {spec} {version} -> {} ({} tests)",
                outcome.metadata.doc_id, outcome.parsed_tests
            ));
            edition.outcome = Some(outcome);
        }
        Err(error) => {
            record_edition_failure(
                &mut edition,
                format!("NFV-SEC {spec} {version}: ingestion failed: {error}"),
            );
        }
    }
    edition
}

fn ingest_spec_with<T, FT, FB>(
    target: &T,
    spec: &str,
    fetch_text: &mut FT,
    fetch_bytes: &mut FB,
    cache_dir: Option<&Path>,
    latest_only: bool,
) -> Result<EtsiSpecOutcome, EtsiError>
where
    T: EtsiDbTarget + ?Sized,
    FT: FnMut(&str) -> Result<String, EtsiError> + ?Sized,
    FB: FnMut(&str) -> Result<Vec<u8>, EtsiError> + ?Sized,
{
    validate_spec(spec)?;
    let mut outcome = EtsiSpecOutcome {
        spec: spec.to_string(),
        versions_found: 0,
        editions: Vec::new(),
        logs: Vec::new(),
        warnings: Vec::new(),
        errors: Vec::new(),
        new_tests: 0,
    };
    let mut versions = list_versions(spec, &mut *fetch_text, DELIVER_BASE, DEFAULT_RANGE)?;
    outcome.versions_found = versions.len();
    if versions.is_empty() {
        outcome.warnings.push(format!(
            "NFV-SEC {spec}: no versions found on the deliver server"
        ));
        return Ok(outcome);
    }
    if latest_only {
        if let Some(last) = versions.pop() {
            versions = vec![last];
        }
    }
    for (version_dir, version) in versions {
        let edition = process_edition(
            target,
            spec,
            &version_dir,
            &version,
            fetch_text,
            fetch_bytes,
            cache_dir,
        );
        outcome.new_tests += edition.new_tests;
        outcome.logs.extend(edition.logs.iter().cloned());
        outcome.warnings.extend(edition.warnings.iter().cloned());
        if let Some(error) = &edition.error {
            outcome.errors.push(error.clone());
        }
        outcome.editions.push(edition);
    }
    Ok(outcome)
}

/// Ingest one NFV-SEC document number from ETSI deliver with injected fetch
/// callables.
///
/// `fetch_text` serves directory listings and `fetch_bytes` serves PDFs. A
/// non-empty cached PDF under `cache_dir` is reused without calling
/// `fetch_bytes`; downloaded PDFs are written atomically via
/// `<name>.tmp` + rename. Per-edition failures are logged and collected while
/// later editions continue.
pub fn ingest_spec<T, FT, FB>(
    target: T,
    spec: &str,
    mut fetch_text: FT,
    mut fetch_bytes: FB,
    cache_dir: Option<&Path>,
    latest_only: bool,
) -> Result<EtsiSpecOutcome, EtsiError>
where
    T: EtsiDbTarget,
    FT: FnMut(&str) -> Result<String, EtsiError>,
    FB: FnMut(&str) -> Result<Vec<u8>, EtsiError>,
{
    validate_spec(spec)?;
    if let Some(dir) = cache_dir {
        fs::create_dir_all(dir).map_err(|source| io_error(dir, source))?;
    }
    ingest_spec_with(
        &target,
        spec,
        &mut fetch_text,
        &mut fetch_bytes,
        cache_dir,
        latest_only,
    )
}

/// Ingest selected NFV-SEC document numbers (default: all of 028-031) with
/// injected fetch callables.
///
/// Unknown spec numbers fail before any fetch with [`EtsiError::UnknownSpec`].
pub fn ingest_etsi<T, FT, FB>(
    target: T,
    specs: &[&str],
    mut fetch_text: FT,
    mut fetch_bytes: FB,
    cache_dir: Option<&Path>,
    latest_only: bool,
) -> Result<EtsiBatchOutcome, EtsiError>
where
    T: EtsiDbTarget,
    FT: FnMut(&str) -> Result<String, EtsiError>,
    FB: FnMut(&str) -> Result<Vec<u8>, EtsiError>,
{
    let selected: Vec<String> = if specs.is_empty() {
        NFV_SEC_SPECS
            .iter()
            .map(|(number, _)| (*number).to_string())
            .collect()
    } else {
        specs.iter().map(|spec| (*spec).to_string()).collect()
    };
    for spec in &selected {
        validate_spec(spec)?;
    }
    if let Some(dir) = cache_dir {
        fs::create_dir_all(dir).map_err(|source| io_error(dir, source))?;
    }
    let mut batch = EtsiBatchOutcome::default();
    for spec in &selected {
        let spec_outcome = ingest_spec_with(
            &target,
            spec,
            &mut fetch_text,
            &mut fetch_bytes,
            cache_dir,
            latest_only,
        )?;
        batch.new_tests += spec_outcome.new_tests;
        batch.logs.extend(spec_outcome.logs.iter().cloned());
        batch.warnings.extend(spec_outcome.warnings.iter().cloned());
        batch.errors.extend(spec_outcome.errors.iter().cloned());
        batch.results.push(spec_outcome);
    }
    Ok(batch)
}
