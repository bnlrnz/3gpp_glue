//! Latest published version lookup and one-shot non-DB diff helpers (S3-09).
//!
//! Ports the lookup and extraction/diff side of legacy `nesas_report.py`:
//!
//! - [`parse_archive_version`] / [`latest_version_from_filenames`] for 3GPP
//!   archive `.zip` names (release letter `a`-`z`, then two version digits);
//! - [`parse_etsi_version_dir`] / [`latest_etsi_version_from_listing`] for
//!   ETSI NFV-SEC deliver directory listings;
//! - [`lookup_latest_published_version_with`] with injectable
//!   [`LookupSource`] and sleep seams, dispatching NFV-SEC specs to ETSI
//!   deliver and other 3GPP document numbers to the archive FTP layout;
//! - production defaults through `glue_3gpp::transport::NativeTransport`
//!   (anonymous FTP `ftp.3gpp.org:21`) and bounded `ureq` HTTPS fetches;
//! - one-shot DOCX/PDF/ZIP/text extraction, change-history table detection
//!   and version filtering, and Python `difflib.unified_diff`-compatible
//!   line diffs with legacy hunk/character truncation.
//!
//! No function in this module performs network I/O unless the production
//! default source is used. Tests use fake [`LookupSource`] values and never
//! touch the network, LibreOffice or external programs.

use std::fmt;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use glue_3gpp::transport::{
    NativeTransport, RemoteTransport, RetryPolicy, TransportConfig, TransportEndpoint,
    TransportError,
};
use regex::Regex;
use thiserror::Error;
use zip::read::ZipArchive;

use crate::compare::{sequence_opcodes, DiffOpcode, DiffTag};
use crate::docx::parse_docx;
use crate::ir::IrBlock;
use crate::pdf::parse_pdf;

pub use crate::nesas::{
    find_spec_file, nfv_sec_number, LatestVersionLookup, OneShotDiff, OneShotDiffFn,
};

/// Default 3GPP archive FTP host.
pub const ARCHIVE_HOST: &str = "ftp.3gpp.org";
/// Default 3GPP archive FTP port.
pub const ARCHIVE_PORT: u16 = 21;
/// 3GPP archive base path.
pub const ARCHIVE_BASE_PATH: &str = "/Specs/archive";
/// Default connect/read timeout in seconds (legacy `ARCHIVE_TIMEOUT`).
pub const ARCHIVE_TIMEOUT: u64 = 30;
/// Default total attempts including the first one (legacy `ARCHIVE_RETRIES`).
pub const ARCHIVE_RETRIES: u32 = 3;
/// Default delay after a failed attempt in seconds (legacy `ARCHIVE_RETRY_DELAY`).
pub const ARCHIVE_RETRY_DELAY: f64 = 1.0;
/// ETSI NFV-SEC deliver URL template.
pub const ETSI_DELIVER_BASE: &str =
    "https://www.etsi.org/deliver/etsi_gs/NFV-SEC/{range}/{number}/";
/// Default one-shot diff hunk limit.
pub const DEFAULT_MAX_HUNKS: usize = 8;
/// Default one-shot diff character limit.
pub const DEFAULT_MAX_CHARS: usize = 6000;
/// Maximum ETSI deliver HTML listing bytes accepted by the production source.
pub const MAX_ETSI_LISTING_BYTES: usize = 4 * 1024 * 1024;
/// Maximum entries accepted from a ZIP container by one-shot extraction.
pub const MAX_ZIP_ARCHIVE_ENTRIES: usize = 10_000;
/// Maximum uncompressed bytes read from one ZIP member by one-shot extraction.
pub const MAX_ZIP_MEMBER_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum compression ratio accepted for one ZIP member.
const MAX_ZIP_COMPRESSION_RATIO: f64 = 200.0;

static ETSI_VERSION_DIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{2})\.(\d{2})\.(\d{2})(?:_\d+)?$")
        .expect("static ETSI version directory regex must compile")
});
static ETSI_HREF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)href="([^"]+)""#).expect("static ETSI href regex must compile")
});
static CR_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bcr").expect("static change-history CR regex must compile"));
static DOTTED_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\d+(?:\.\d+)*").expect("static dotted version regex must compile")
});

// --------------------------------------------------------------------------
// Version parsing helpers
// --------------------------------------------------------------------------

fn posix_basename(value: &str) -> &str {
    let trimmed = value.trim_end_matches('/');
    if trimmed.is_empty() {
        return "";
    }
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if name == "." {
        ""
    } else {
        name
    }
}

/// Parse a 3GPP archive filename into `(release, major, minor)`.
///
/// Mirrors legacy `parse_archive_version`: use the basename, strip `.zip`
/// case-insensitively, split at the final `-`, and accept either `[a-z]\d{2}`
/// (release letter `a` = 10, then two version digits) or a three-digit legacy
/// numeric token read digit-wise. Anything else returns `None`.
pub fn parse_archive_version(filename: &str) -> Option<(i64, i64, i64)> {
    let name = posix_basename(filename);
    let stem = if name
        .get(name.len().saturating_sub(4)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".zip"))
    {
        &name[..name.len() - 4]
    } else {
        name
    };
    let (_, sep, token) = match stem.rfind('-') {
        Some(index) => (&stem[..index], true, &stem[index + 1..]),
        None => (stem, false, ""),
    };
    if !sep || token.is_empty() {
        return None;
    }
    let token = token.to_ascii_lowercase();
    let chars: Vec<char> = token.chars().collect();
    if chars.len() != 3 {
        return None;
    }
    if chars[0].is_ascii_lowercase() && chars[1].is_ascii_digit() && chars[2].is_ascii_digit() {
        let release = i64::from(chars[0] as u32) - 87;
        if release < 0 {
            return None;
        }
        let major = i64::from(chars[1] as u32 - u32::from(b'0'));
        let minor = i64::from(chars[2] as u32 - u32::from(b'0'));
        return Some((release, major, minor));
    }
    if chars.iter().all(char::is_ascii_digit) {
        let first = i64::from(chars[0] as u32 - u32::from(b'0'));
        let second = i64::from(chars[1] as u32 - u32::from(b'0'));
        let third = i64::from(chars[2] as u32 - u32::from(b'0'));
        return Some((first, second, third));
    }
    None
}

/// Highest release/major/minor tuple among archive `.zip` filenames.
pub fn latest_version_tuple_from_filenames<I, S>(filenames: I) -> Option<(i64, i64, i64)>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut best: Option<(i64, i64, i64)> = None;
    for filename in filenames {
        let name = posix_basename(filename.as_ref());
        if !name
            .get(name.len().saturating_sub(4)..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".zip"))
        {
            continue;
        }
        let Some(version) = parse_archive_version(name) else {
            continue;
        };
        if best.is_none_or(|current| version > current) {
            best = Some(version);
        }
    }
    best
}

/// Highest release.major.minor among archive `.zip` names, or `None`.
///
/// Mirrors legacy `latest_version_from_filenames` (dotted string result).
pub fn latest_version_from_filenames<I, S>(filenames: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    latest_version_tuple_from_filenames(filenames)
        .map(|(release, major, minor)| format!("{release}.{major}.{minor}"))
}

/// Parse an ETSI deliver directory name (`05.01.01_60`), including paths.
pub fn parse_etsi_version_dir(name: &str) -> Option<(i64, i64, i64)> {
    let basename = posix_basename(name.trim_end_matches('/'));
    let captures = ETSI_VERSION_DIR_RE.captures(basename)?;
    let first = captures.get(1)?.as_str().parse::<i64>().ok()?;
    let second = captures.get(2)?.as_str().parse::<i64>().ok()?;
    let third = captures.get(3)?.as_str().parse::<i64>().ok()?;
    Some((first, second, third))
}

/// Highest version among ETSI deliver directory links in an HTML listing.
pub fn latest_etsi_version_from_listing(html_text: &str) -> Option<String> {
    let mut best: Option<(i64, i64, i64)> = None;
    for captures in ETSI_HREF_RE.captures_iter(html_text) {
        let Some(href) = captures.get(1).map(|matched| matched.as_str()) else {
            continue;
        };
        let basename = posix_basename(href.trim_end_matches('/'));
        let Some(version) = parse_etsi_version_dir(basename) else {
            continue;
        };
        if best.is_none_or(|current| version > current) {
            best = Some(version);
        }
    }
    best.map(|(major, minor, patch)| format!("{major}.{minor}.{patch}"))
}

/// Build the ETSI NFV-SEC deliver directory URL for `spec`, if it is one.
pub fn etsi_deliver_url(spec: &str) -> Option<String> {
    let number = nfv_sec_number(spec)?;
    let value = number.parse::<u32>().ok()?;
    let (low, high) = if value < 100 {
        (1u32, 99u32)
    } else {
        let low = (value / 100) * 100;
        (low, low + 99)
    };
    let range = format!("{low:03}_{high:03}");
    Some(
        ETSI_DELIVER_BASE
            .replace("{range}", &range)
            .replace("{number}", &number),
    )
}

// --------------------------------------------------------------------------
// Injectable lookup seams
// --------------------------------------------------------------------------

/// Error classification from an injected remote lookup source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeErrorKind {
    /// Permanent error (do not retry; missing-directory/permanent-status rules
    /// are applied by the lookup driver).
    Permanent,
    /// Transient network/protocol failure worth retrying.
    Transient,
}

/// Classified error returned by an injected [`LookupSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeError {
    pub kind: ProbeErrorKind,
    pub message: String,
}

impl ProbeError {
    /// Build a permanent probe error.
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            kind: ProbeErrorKind::Permanent,
            message: message.into(),
        }
    }

    /// Build a transient probe error.
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            kind: ProbeErrorKind::Transient,
            message: message.into(),
        }
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProbeError {}

/// Remote lookup seam used by the public lookup driver.
///
/// Missing directories/404s are represented by `Ok(None)`; transient failures
/// are retried by the driver and permanent failures are surfaced immediately.
pub trait LookupSource {
    /// List basenames (or paths) in a 3GPP archive directory. `Ok(None)` means
    /// the directory does not exist (legacy FTP 550/not-found).
    fn list_archive_dir(
        &self,
        host: &str,
        timeout: Duration,
        directory: &str,
    ) -> Result<Option<Vec<String>>, ProbeError>;

    /// Fetch an ETSI deliver HTML directory listing. `Ok(None)` means HTTP 404
    /// or an otherwise missing listing.
    fn fetch_etsi_listing(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<Option<String>, ProbeError>;
}

/// Retry/timeout configuration matching the legacy lookup defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupConfig {
    /// Archive FTP host passed to the lookup source.
    pub host: String,
    /// Per-attempt timeout for listing/fetch requests.
    pub timeout: Duration,
    /// Total attempts including the first one (minimum 1 at runtime).
    pub retries: u32,
    /// Base delay between attempts (`delay * attempt` seconds, legacy).
    pub delay: Duration,
}

impl Default for LookupConfig {
    fn default() -> Self {
        Self {
            host: ARCHIVE_HOST.to_owned(),
            timeout: Duration::from_secs(ARCHIVE_TIMEOUT),
            retries: ARCHIVE_RETRIES,
            delay: Duration::from_secs_f64(ARCHIVE_RETRY_DELAY),
        }
    }
}

impl LookupConfig {
    /// Default configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the archive host.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// Override the per-attempt timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the attempt count.
    pub fn with_retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// Override the base retry delay.
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

/// Typed errors from latest published version lookups.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LookupError {
    /// 3GPP archive lookup failed permanently or exhausted retries.
    #[error("3GPP archive lookup failed for {doc_number}: {message}")]
    Archive { doc_number: String, message: String },

    /// ETSI deliver lookup failed permanently or exhausted retries.
    #[error("ETSI deliver lookup failed for {spec}: {message}")]
    Etsi { spec: String, message: String },

    /// Local lookup configuration/construction failure.
    #[error("latest-version lookup configuration error: {0}")]
    Config(String),
}

/// Alternate error name used in some task descriptions.
pub type NesasLookupError = LookupError;

fn is_missing_archive_message(message: &str) -> bool {
    let trimmed = message.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    trimmed.starts_with("550") || lower.contains("not find") || lower.contains("no such")
}

fn map_archive_transport_error(error: TransportError) -> Result<Option<Vec<String>>, ProbeError> {
    if let TransportError::PermanentStatus {
        status, message, ..
    } = &error
    {
        if *status == Some(550) || is_missing_archive_message(message) {
            return Ok(None);
        }
    }
    if error.is_retryable() {
        Err(ProbeError::transient(error.to_string()))
    } else {
        Err(ProbeError::permanent(error.to_string()))
    }
}

fn fetch_etsi_http(url: &str, timeout: Duration) -> Result<Option<String>, ProbeError> {
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .redirects(10)
        .user_agent("Mozilla/5.0 (ais_report_update)")
        .build();
    let response = match agent
        .get(url)
        .timeout(timeout)
        .set("Accept-Encoding", "identity")
        .call()
    {
        Ok(response) => response,
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(ureq::Error::Status(code, _)) if is_transient_http_status(code) => {
            return Err(ProbeError::transient(format!("HTTP {code} for {url}")));
        }
        Err(ureq::Error::Status(code, _)) => {
            return Err(ProbeError::permanent(format!("HTTP {code} for {url}")));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(ProbeError::transient(format!(
                "request to {url} failed: {error}"
            )));
        }
    };
    let status = response.status();
    if status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        let message = format!("HTTP {status} for {url}");
        return if is_transient_http_status(status) {
            Err(ProbeError::transient(message))
        } else {
            Err(ProbeError::permanent(message))
        };
    }
    if let Some(length) = response
        .header("Content-Length")
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        if length > MAX_ETSI_LISTING_BYTES as u64 {
            return Err(ProbeError::permanent(format!(
                "ETSI deliver listing for {url} exceeds the limit of {MAX_ETSI_LISTING_BYTES} bytes"
            )));
        }
    }
    let mut reader = response
        .into_reader()
        .take((MAX_ETSI_LISTING_BYTES as u64).saturating_add(1));
    let mut body = Vec::new();
    reader.read_to_end(&mut body).map_err(|error| {
        ProbeError::transient(format!("reading ETSI deliver listing {url}: {error}"))
    })?;
    if body.len() > MAX_ETSI_LISTING_BYTES {
        return Err(ProbeError::permanent(format!(
            "ETSI deliver listing for {url} exceeds the limit of {MAX_ETSI_LISTING_BYTES} bytes"
        )));
    }
    Ok(Some(String::from_utf8_lossy(&body).into_owned()))
}

fn is_transient_http_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..600).contains(&status)
}

/// Production lookup source: native FTP archive transport plus bounded HTTPS.
#[derive(Debug, Clone, Copy, Default)]
pub struct NativeLookupSource;

impl LookupSource for NativeLookupSource {
    fn list_archive_dir(
        &self,
        host: &str,
        timeout: Duration,
        directory: &str,
    ) -> Result<Option<Vec<String>>, ProbeError> {
        let endpoint = TransportEndpoint::Ftp {
            host: host.to_owned(),
            port: ARCHIVE_PORT,
            tls: false,
        };
        let mut config = TransportConfig::new(endpoint);
        config.timeout = timeout;
        // The lookup driver owns the legacy linear `delay * attempt` retry
        // loop (fresh connection per attempt), so transport-internal retries
        // are disabled to avoid double sleeps/counts.
        config.retry = RetryPolicy {
            max_attempts: 1,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            multiplier: 1.0,
        };
        let transport = NativeTransport::new(config)
            .map_err(|error| ProbeError::permanent(error.to_string()))?;
        match transport.list_dir(directory) {
            Ok(entries) => Ok(Some(entries.into_iter().map(|entry| entry.name).collect())),
            Err(error) => map_archive_transport_error(error),
        }
    }

    fn fetch_etsi_listing(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<Option<String>, ProbeError> {
        fetch_etsi_http(url, timeout)
    }
}

/// Lookup latest ETSI deliver version for an NFV-SEC spec using injected seams.
pub fn fetch_latest_etsi_version_with(
    spec: &str,
    source: &dyn LookupSource,
    config: &LookupConfig,
    sleeper: &mut dyn FnMut(Duration),
) -> Result<Option<String>, LookupError> {
    if nfv_sec_number(spec).is_none() {
        return Ok(None);
    }
    let Some(url) = etsi_deliver_url(spec) else {
        return Ok(None);
    };
    let attempts = config.retries.max(1);
    let mut last_error: Option<String> = None;
    for attempt in 1..=attempts {
        match source.fetch_etsi_listing(&url, config.timeout) {
            Ok(None) => return Ok(None),
            Ok(Some(html)) => return Ok(latest_etsi_version_from_listing(&html)),
            Err(ProbeError {
                kind: ProbeErrorKind::Permanent,
                message,
            }) => {
                return Err(LookupError::Etsi {
                    spec: spec.to_owned(),
                    message,
                });
            }
            Err(ProbeError {
                kind: ProbeErrorKind::Transient,
                message,
            }) => {
                last_error = Some(message);
            }
        }
        if attempt >= attempts {
            break;
        }
        if !config.delay.is_zero() {
            sleeper(config.delay.saturating_mul(attempt));
        }
    }
    Err(LookupError::Etsi {
        spec: spec.to_owned(),
        message: last_error.unwrap_or_else(|| "unknown error".to_owned()),
    })
}

/// Lookup latest published version using injected seams and configuration.
///
/// NFV-SEC document numbers/spec keys dispatch to ETSI deliver; other 3GPP
/// document numbers (`series.rest`, e.g. `33.501`) list
/// `/Specs/archive/{series}_series/{series}.{rest}` on the archive FTP host.
/// Missing directories/404s return `Ok(None)`; transient failures retry with
/// legacy delays; permanent errors and exhausted retries return
/// [`LookupError`].
pub fn lookup_latest_published_version_with(
    doc_number: &str,
    source: &dyn LookupSource,
    config: &LookupConfig,
    sleeper: &mut dyn FnMut(Duration),
) -> Result<Option<String>, LookupError> {
    if doc_number.is_empty() {
        return Ok(None);
    }
    if nfv_sec_number(doc_number).is_some() {
        return fetch_latest_etsi_version_with(doc_number, source, config, sleeper);
    }
    let Some((series, rest)) = doc_number.split_once('.') else {
        return Ok(None);
    };
    if series.is_empty() || rest.is_empty() || !series.chars().all(|ch| ch.is_ascii_digit()) {
        return Ok(None);
    }
    let directory = format!("{ARCHIVE_BASE_PATH}/{series}_series/{series}.{rest}");
    let attempts = config.retries.max(1);
    let mut last_error: Option<String> = None;
    for attempt in 1..=attempts {
        match source.list_archive_dir(&config.host, config.timeout, &directory) {
            Ok(None) => return Ok(None),
            Ok(Some(names)) => return Ok(latest_version_from_filenames(names)),
            Err(ProbeError {
                kind: ProbeErrorKind::Permanent,
                message,
            }) => {
                if is_missing_archive_message(&message) {
                    return Ok(None);
                }
                return Err(LookupError::Archive {
                    doc_number: doc_number.to_owned(),
                    message,
                });
            }
            Err(ProbeError {
                kind: ProbeErrorKind::Transient,
                message,
            }) => {
                last_error = Some(message);
            }
        }
        if attempt >= attempts {
            break;
        }
        if !config.delay.is_zero() {
            sleeper(config.delay.saturating_mul(attempt));
        }
    }
    Err(LookupError::Archive {
        doc_number: doc_number.to_owned(),
        message: last_error.unwrap_or_else(|| "unknown error".to_owned()),
    })
}

/// Lookup latest published version with the default configuration/sleep and
/// an injected source.
pub fn lookup_latest_published_version(
    doc_number: &str,
    source: &dyn LookupSource,
) -> Result<Option<String>, LookupError> {
    let config = LookupConfig::default();
    let mut sleeper = |delay: Duration| std::thread::sleep(delay);
    lookup_latest_published_version_with(doc_number, source, &config, &mut sleeper)
}

/// Production ETSI latest-version lookup (live network; not for unit tests).
pub fn fetch_latest_etsi_version(spec: &str) -> Result<Option<String>, LookupError> {
    let config = LookupConfig::default();
    let mut sleeper = |delay: Duration| std::thread::sleep(delay);
    fetch_latest_etsi_version_with(spec, &NativeLookupSource, &config, &mut sleeper)
}

/// Production 3GPP archive/ETSI latest-version lookup (live network; not for
/// unit tests).
pub fn fetch_latest_published_version(doc_number: &str) -> Result<Option<String>, LookupError> {
    let config = LookupConfig::default();
    let mut sleeper = |delay: Duration| std::thread::sleep(delay);
    lookup_latest_published_version_with(doc_number, &NativeLookupSource, &config, &mut sleeper)
}

/// Convenience adapter matching `nesas::LatestVersionLookup`.
///
/// S3-10 wiring:
///
/// ```ignore
/// let lookup = |key: &str| glue_scas::nesas_lookup::lookup_with_default_source(key);
/// let oneshot: &glue_scas::nesas::OneShotDiffFn<'_> =
///     &glue_scas::nesas_lookup::oneshot_diff_files;
/// let output = glue_scas::nesas::build_report_full(db, &options, Some(&lookup), Some(oneshot))?;
/// ```
pub fn lookup_with_default_source(spec: &str) -> Result<Option<String>, String> {
    fetch_latest_published_version(spec).map_err(|error| error.to_string())
}

/// Alias for [`lookup_with_default_source`] with an explicit lookup name.
pub fn latest_version_lookup(spec: &str) -> Result<Option<String>, String> {
    lookup_with_default_source(spec)
}

// --------------------------------------------------------------------------
// One-shot DOCX/PDF/ZIP/text extraction and change history
// --------------------------------------------------------------------------

/// Extract text from a DOCX byte buffer.
///
/// Paragraphs, headings and table-cell paragraphs are emitted in document
/// order joined by newlines, matching the legacy paragraph walk over
/// `word/document.xml` on well-formed WordprocessingML documents.
pub fn extract_docx_text(data: &[u8]) -> Result<String, String> {
    let ir = parse_docx(data).map_err(|error| error.to_string())?;
    let mut lines: Vec<String> = Vec::new();
    for block in &ir.blocks {
        match block {
            IrBlock::Heading { text, .. } | IrBlock::Paragraph { text, .. } => {
                lines.push(text.clone());
            }
            IrBlock::PageBreak { .. } => lines.push(String::new()),
            IrBlock::Table { rows, .. } => {
                for row in rows {
                    for cell in &row.cells {
                        for line in cell.text.split('\n') {
                            lines.push(line.to_owned());
                        }
                    }
                }
            }
        }
    }
    Ok(lines.join("\n"))
}

/// Extract all DOCX tables as collapsed cell strings.
///
/// Mirrors legacy `extract_docx_tables`: whitespace in every cell is collapsed
/// to single spaces; unavailable table data yields an empty list.
pub fn extract_docx_tables(data: &[u8]) -> Vec<Vec<Vec<String>>> {
    let Ok(ir) = parse_docx(data) else {
        return Vec::new();
    };
    ir.blocks
        .iter()
        .filter_map(|block| match block {
            IrBlock::Table { rows, .. } => Some(
                rows.iter()
                    .map(|row| {
                        row.cells
                            .iter()
                            .map(|cell| cell.text.split_whitespace().collect::<Vec<_>>().join(" "))
                            .collect()
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

fn is_change_history_header(row: &[String]) -> bool {
    let cells: Vec<String> = row.iter().map(|cell| cell.to_lowercase()).collect();
    if !cells.iter().any(|cell| cell.contains("version")) {
        return false;
    }
    cells.iter().any(|cell| {
        cell.contains("subject")
            || cell.contains("change")
            || cell.contains("date")
            || CR_WORD_RE.is_match(cell)
    })
}

/// Extract `[header, *rows]` from the first DOCX change-history table, or `[]`.
///
/// A header row contains a cell with `version` and a cell with
/// `subject`/`change`/`date` or a word-boundary `cr` (case-insensitive); all
/// following non-empty rows are retained.
pub fn extract_docx_change_history(data: &[u8]) -> Vec<Vec<String>> {
    for table in extract_docx_tables(data) {
        for (index, row) in table.iter().enumerate() {
            if is_change_history_header(row) {
                let mut result = vec![row.clone()];
                for next in table.iter().skip(index + 1) {
                    if next.iter().any(|cell| !cell.trim().is_empty()) {
                        result.push(next.clone());
                    }
                }
                return result;
            }
        }
    }
    Vec::new()
}

fn read_bounded_reader(reader: &mut dyn Read, limit: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    let mut limited = reader.take(limit.saturating_add(1));
    limited
        .read_to_end(&mut data)
        .map_err(|error| format!("reading {what}: {error}"))?;
    if data.len() as u64 > limit {
        return Err(format!("{what} exceeds the limit of {limit} bytes"));
    }
    Ok(data)
}

fn docx_bytes_from_bytes(data: &[u8], suffix: &str) -> Option<Vec<u8>> {
    let suffix = suffix.to_ascii_lowercase();
    if suffix == ".docx" {
        return Some(data.to_vec());
    }
    if suffix != ".zip" {
        return None;
    }
    let mut archive = ZipArchive::new(Cursor::new(data)).ok()?;
    if archive.len() > MAX_ZIP_ARCHIVE_ENTRIES {
        return None;
    }
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).ok()?;
        let name = entry.name().ok()?.into_owned();
        if !name.to_ascii_lowercase().ends_with(".docx") {
            continue;
        }
        if entry.encrypted() {
            return None;
        }
        if entry.size() > MAX_ZIP_MEMBER_BYTES {
            return None;
        }
        let compressed = entry.compressed_size();
        if compressed > 0 && (entry.size() as f64 / compressed as f64) > MAX_ZIP_COMPRESSION_RATIO {
            return None;
        }
        return read_bounded_reader(
            &mut entry,
            MAX_ZIP_MEMBER_BYTES,
            &format!("ZIP member {name:?}"),
        )
        .ok();
    }
    None
}

fn zip_document_suffix(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".docx") {
        Some(".docx")
    } else if lower.ends_with(".pdf") {
        Some(".pdf")
    } else if lower.ends_with(".md") {
        Some(".md")
    } else if lower.ends_with(".txt") {
        Some(".txt")
    } else {
        None
    }
}

/// Extract plain text from bytes according to the legacy file suffix.
///
/// `.docx` uses the structured IR, `.pdf` reconstructs reading-order lines
/// from [`crate::pdf::parse_pdf`] (pages joined by newlines), `.zip` picks the
/// first member ending in `.docx`/`.pdf`/`.md`/`.txt` and recurses, and every
/// other suffix decodes as UTF-8 with replacement characters.
pub fn extract_text_from_bytes(data: &[u8], suffix: &str) -> Result<String, String> {
    let suffix = suffix.to_ascii_lowercase();
    if suffix == ".docx" {
        return extract_docx_text(data);
    }
    if suffix == ".pdf" {
        let ir = parse_pdf(data).map_err(|error| error.to_string())?;
        return Ok(ir
            .lines()
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n"));
    }
    if suffix == ".zip" {
        let mut archive = ZipArchive::new(Cursor::new(data))
            .map_err(|error| format!("invalid or corrupt ZIP archive: {error}"))?;
        if archive.len() > MAX_ZIP_ARCHIVE_ENTRIES {
            return Err(format!(
                "ZIP archive has more than {MAX_ZIP_ARCHIVE_ENTRIES} entries"
            ));
        }
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| format!("invalid or corrupt ZIP archive: {error}"))?;
            let name = entry
                .name()
                .map_err(|error| format!("invalid ZIP member name: {error}"))?
                .into_owned();
            let Some(inner_suffix) = zip_document_suffix(&name) else {
                continue;
            };
            if entry.encrypted() {
                return Err(format!("encrypted ZIP member {name:?} is not supported"));
            }
            if entry.size() > MAX_ZIP_MEMBER_BYTES {
                return Err(format!(
                    "ZIP member {name:?} exceeds the limit of {MAX_ZIP_MEMBER_BYTES} bytes"
                ));
            }
            let compressed = entry.compressed_size();
            if compressed > 0
                && (entry.size() as f64 / compressed as f64) > MAX_ZIP_COMPRESSION_RATIO
            {
                return Err(format!(
                    "ZIP member {name:?} compression ratio exceeds the limit"
                ));
            }
            let inner = read_bounded_reader(
                &mut entry,
                MAX_ZIP_MEMBER_BYTES,
                &format!("ZIP member {name:?}"),
            )?;
            return extract_text_from_bytes(&inner, inner_suffix);
        }
        return Err("no document found in zip".to_owned());
    }
    Ok(String::from_utf8_lossy(data).into_owned())
}

/// Parse the first dotted numeric version in `text` (`19.1.0` -> `[19,1,0]`).
pub fn parse_dotted_version(text: &str) -> Option<Vec<i64>> {
    let matched = DOTTED_VERSION_RE.find(text)?;
    matched
        .as_str()
        .split('.')
        .map(|part| part.parse::<i64>().ok())
        .collect()
}

fn pad_version(version: &[i64], length: usize) -> Vec<i64> {
    let mut padded = version.to_vec();
    if padded.len() < length {
        padded.resize(length, 0);
    }
    padded
}

/// Whether a change-history row version lies in `(old_ver, new_ver]`.
///
/// Mirrors legacy `_version_in_range`: unparseable row versions are included;
/// versions are right-padded with zero components to the longest tuple;
/// comparison is lexicographic, old is exclusive and new is inclusive.
pub fn version_in_range(
    row_version_text: &str,
    old_ver: Option<&str>,
    new_ver: Option<&str>,
) -> bool {
    let Some(row_version) = parse_dotted_version(row_version_text) else {
        return true;
    };
    let old = old_ver
        .filter(|value| !value.is_empty())
        .and_then(parse_dotted_version);
    let new = new_ver
        .filter(|value| !value.is_empty())
        .and_then(parse_dotted_version);
    let length = row_version
        .len()
        .max(old.as_ref().map_or(0, Vec::len))
        .max(new.as_ref().map_or(0, Vec::len))
        .max(1);
    let row = pad_version(&row_version, length);
    if let Some(old) = old {
        if row <= pad_version(&old, length) {
            return false;
        }
    }
    if let Some(new) = new {
        if row > pad_version(&new, length) {
            return false;
        }
    }
    true
}

// --------------------------------------------------------------------------
// Python difflib.unified_diff equivalent
// --------------------------------------------------------------------------

fn format_range_unified(start: usize, stop: usize) -> String {
    let beginning = start.saturating_add(1);
    let length = stop.saturating_sub(start);
    if length == 1 {
        return beginning.to_string();
    }
    if length == 0 {
        return format!("{},0", beginning.saturating_sub(1));
    }
    format!("{beginning},{length}")
}

fn grouped_opcodes(opcodes: &[DiffOpcode], context: usize) -> Vec<Vec<DiffOpcode>> {
    let mut codes: Vec<DiffOpcode> = if opcodes.is_empty() {
        vec![DiffOpcode {
            tag: DiffTag::Equal,
            a_start: 0,
            a_end: 1,
            b_start: 0,
            b_end: 1,
        }]
    } else {
        opcodes.to_vec()
    };
    if let Some(first) = codes.first_mut() {
        if first.tag == DiffTag::Equal {
            first.a_start = first.a_start.max(first.a_end.saturating_sub(context));
            first.b_start = first.b_start.max(first.b_end.saturating_sub(context));
        }
    }
    if let Some(last) = codes.last_mut() {
        if last.tag == DiffTag::Equal {
            last.a_end = last.a_end.min(last.a_start.saturating_add(context));
            last.b_end = last.b_end.min(last.b_start.saturating_add(context));
        }
    }
    let double_context = context.saturating_mul(2);
    let mut groups: Vec<Vec<DiffOpcode>> = Vec::new();
    let mut group: Vec<DiffOpcode> = Vec::new();
    for mut code in codes {
        if code.tag == DiffTag::Equal && code.a_end.saturating_sub(code.a_start) > double_context {
            let mut head = code;
            head.a_end = head.a_end.min(head.a_start.saturating_add(context));
            head.b_end = head.b_end.min(head.b_start.saturating_add(context));
            group.push(head);
            groups.push(std::mem::take(&mut group));
            code.a_start = code.a_start.max(code.a_end.saturating_sub(context));
            code.b_start = code.b_start.max(code.b_end.saturating_sub(context));
        }
        group.push(code);
    }
    if !group.is_empty() && !(group.len() == 1 && group[0].tag == DiffTag::Equal) {
        groups.push(group);
    }
    groups
}

fn unified_diff_lines(old: &[String], new: &[String], context: usize) -> Vec<String> {
    let opcodes = sequence_opcodes(old, new);
    let groups = grouped_opcodes(&opcodes, context);
    if groups.is_empty() {
        return Vec::new();
    }
    let mut output = Vec::new();
    output.push("--- ".to_owned());
    output.push("+++ ".to_owned());
    for group in groups {
        if group.is_empty() {
            continue;
        }
        let first = group[0];
        let last = group[group.len() - 1];
        let old_range = format_range_unified(first.a_start, last.a_end);
        let new_range = format_range_unified(first.b_start, last.b_end);
        output.push(format!("@@ -{old_range} +{new_range} @@"));
        for code in group {
            match code.tag {
                DiffTag::Equal => {
                    if let Some(lines) = old.get(code.a_start..code.a_end) {
                        for line in lines {
                            output.push(format!(" {line}"));
                        }
                    }
                }
                DiffTag::Delete => {
                    if let Some(lines) = old.get(code.a_start..code.a_end) {
                        for line in lines {
                            output.push(format!("-{line}"));
                        }
                    }
                }
                DiffTag::Insert => {
                    if let Some(lines) = new.get(code.b_start..code.b_end) {
                        for line in lines {
                            output.push(format!("+{line}"));
                        }
                    }
                }
                DiffTag::Replace => {
                    if let Some(lines) = old.get(code.a_start..code.a_end) {
                        for line in lines {
                            output.push(format!("-{line}"));
                        }
                    }
                    if let Some(lines) = new.get(code.b_start..code.b_end) {
                        for line in lines {
                            output.push(format!("+{line}"));
                        }
                    }
                }
            }
        }
    }
    output
}

fn stripped_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim().to_owned())
        .collect::<Vec<_>>()
}

fn file_suffix(path: &Path) -> String {
    path.extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default()
}

fn best_effort_change_history(
    old_data: &[u8],
    new_data: &[u8],
    old_suffix: &str,
    new_suffix: &str,
    old_ver: Option<&str>,
    new_ver: Option<&str>,
) -> Vec<Vec<String>> {
    // Legacy only merges change history when both files contain a DOCX (or a
    // ZIP with a .docx member); selected rows always come from the NEW file.
    let Some(_old_docx) = docx_bytes_from_bytes(old_data, old_suffix) else {
        return Vec::new();
    };
    let Some(new_docx) = docx_bytes_from_bytes(new_data, new_suffix) else {
        return Vec::new();
    };
    let new_history = extract_docx_change_history(&new_docx);
    if new_history.is_empty() {
        return Vec::new();
    }
    let header = new_history[0].clone();
    let mut filtered = vec![header];
    for row in new_history.iter().skip(1) {
        let first_cell = row.first().map(String::as_str).unwrap_or("");
        if version_in_range(first_cell, old_ver, new_ver) {
            filtered.push(row.clone());
        }
    }
    filtered
}

/// Produce a one-shot full-text diff for two local non-DB specification files.
///
/// Matches legacy `oneshot_text_diff`/Python `difflib.unified_diff(...,
/// lineterm="", n=2)`: stripped lines, `--- `/`+++ ` headers, context 2,
/// added/removed body counts, best-effort change history from the NEW DOCX
/// filtered to `(old_ver, new_ver]`, first `max_hunks` hunks and character
/// truncation with `"\n… (truncated)"`.
pub fn oneshot_text_diff(
    old_file: impl AsRef<Path>,
    new_file: impl AsRef<Path>,
    old_ver: Option<&str>,
    new_ver: Option<&str>,
    max_hunks: usize,
    max_chars: usize,
) -> Result<OneShotDiff, String> {
    let old_path = old_file.as_ref();
    let new_path = new_file.as_ref();
    let old_data = fs::read(old_path)
        .map_err(|error| format!("failed to read {}: {error}", old_path.display()))?;
    let new_data = fs::read(new_path)
        .map_err(|error| format!("failed to read {}: {error}", new_path.display()))?;
    let old_suffix = file_suffix(old_path);
    let new_suffix = file_suffix(new_path);
    let old_text = extract_text_from_bytes(&old_data, &old_suffix)?;
    let new_text = extract_text_from_bytes(&new_data, &new_suffix)?;
    let change_history = best_effort_change_history(
        &old_data,
        &new_data,
        &old_suffix,
        &new_suffix,
        old_ver,
        new_ver,
    );

    let old_lines = stripped_lines(&old_text);
    let new_lines = stripped_lines(&new_text);
    let diff = unified_diff_lines(&old_lines, &new_lines, 2);
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in &diff {
        if !(line.starts_with('+') || line.starts_with('-')) {
            continue;
        }
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }

    let mut hunks: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for line in &diff {
        if line.starts_with("@@") {
            if !current.is_empty() {
                hunks.push(std::mem::take(&mut current));
            }
            current.push(line.clone());
        } else if !current.is_empty() {
            current.push(line.clone());
        }
    }
    if !current.is_empty() {
        hunks.push(current);
    }
    let mut diff_text = hunks
        .iter()
        .take(max_hunks)
        .map(|hunk| hunk.join("\n"))
        .collect::<Vec<_>>()
        .join("\n");
    if diff_text.chars().count() > max_chars {
        let truncated: String = diff_text.chars().take(max_chars).collect();
        diff_text = format!("{truncated}\n… (truncated)");
    }

    Ok(OneShotDiff {
        added_lines: added,
        removed_lines: removed,
        identical: added == 0 && removed == 0,
        diff_text,
        change_history,
    })
}

/// Convenience [`crate::nesas::OneShotDiffFn`] implementation with legacy
/// defaults (`max_hunks = 8`, `max_chars = 6000`).
///
/// Wire into S3-08 with:
///
/// ```ignore
/// let oneshot: &glue_scas::nesas::OneShotDiffFn<'_> =
///     &glue_scas::nesas_lookup::oneshot_diff_files;
/// let output = glue_scas::nesas::build_report_full(db, &opts, None, Some(oneshot))?;
/// ```
pub fn oneshot_diff_files(
    old_file: &Path,
    new_file: &Path,
    old_ver: Option<&str>,
    new_ver: Option<&str>,
) -> Result<OneShotDiff, String> {
    oneshot_text_diff(
        old_file,
        new_file,
        old_ver,
        new_ver,
        DEFAULT_MAX_HUNKS,
        DEFAULT_MAX_CHARS,
    )
}
