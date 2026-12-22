//! Resolved SA3 role settings and remote path derivation.
//!
//! Defaults mirror the legacy SA3 Document Manager:
//! `ftp.3gpp.org`, port 21, `/tsg_sa/WG3_Security`,
//! `/Meetings_3GPP_SYNC/SA3`, company `BSI` and a 30 second timeout. Explicit
//! `[sa3]` config values override those defaults. Legacy SA3 had no required
//! environment variables, so resolution reads only the shared config.

use std::time::Duration;

use glue_core::config::Config;

use crate::model::Sa3Error;
use crate::paths::Sa3Paths;

/// Default remote FTP host.
pub const DEFAULT_FTP_SERVER: &str = "ftp.3gpp.org";
/// Default remote FTP port.
pub const DEFAULT_FTP_PORT: u16 = 21;
/// Default remote meeting base path.
pub const DEFAULT_BASE_PATH: &str = "/tsg_sa/WG3_Security";
/// Default remote sync base path.
pub const DEFAULT_SYNC_PATH: &str = "/Meetings_3GPP_SYNC/SA3";
/// Default company used for own/other contribution tables.
pub const DEFAULT_MY_COMPANY: &str = "BSI";
/// Default network timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Prefix of cached meeting-index workbook filenames.
pub const INDEX_FILE_PREFIX: &str = "meeting_index_";
/// Suffix of cached meeting-index workbook filenames.
pub const INDEX_FILE_SUFFIX: &str = ".xlsx";

/// Resolved SA3 role settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sa3Settings {
    pub paths: Sa3Paths,
    pub ftp_server: String,
    pub ftp_port: u16,
    pub base_path: String,
    pub sync_path: String,
    pub my_company: String,
    pub timeout_secs: u64,
}

impl Sa3Settings {
    /// Resolve canonical paths and legacy defaults plus explicit `[sa3]`
    /// overrides. Remote base paths are normalized without trailing slashes.
    pub fn from_config(config: &Config) -> Self {
        let sa3 = config.sa3.as_ref();
        let ftp_server = sa3
            .and_then(|sa3| sa3.ftp_server.clone())
            .unwrap_or_else(|| DEFAULT_FTP_SERVER.to_owned());
        let ftp_port = sa3.and_then(|sa3| sa3.ftp_port).unwrap_or(DEFAULT_FTP_PORT);
        let base_path = sa3
            .and_then(|sa3| sa3.base_path.as_deref())
            .map(normalize_remote_base)
            .unwrap_or_else(|| DEFAULT_BASE_PATH.to_owned());
        let sync_path = sa3
            .and_then(|sa3| sa3.sync_path.as_deref())
            .map(normalize_remote_base)
            .unwrap_or_else(|| DEFAULT_SYNC_PATH.to_owned());
        let my_company = sa3
            .and_then(|sa3| sa3.my_company.clone())
            .unwrap_or_else(|| DEFAULT_MY_COMPANY.to_owned());
        let timeout_secs = sa3
            .and_then(|sa3| sa3.timeout_secs)
            .unwrap_or(DEFAULT_TIMEOUT_SECS);

        Self {
            paths: Sa3Paths::from_config(config),
            ftp_server,
            ftp_port,
            base_path,
            sync_path,
            my_company,
            timeout_secs,
        }
    }

    /// Resolved role paths.
    pub fn paths(&self) -> &Sa3Paths {
        &self.paths
    }

    /// Network timeout as a [`Duration`].
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }

    /// Remote FTP path to a meeting's `Docs` directory:
    /// `<base_path>/<meeting>/Docs` with normalized slashes.
    pub fn meeting_docs_path(&self, meeting: &str) -> Result<String, Sa3Error> {
        let meeting = normalize_meeting_identifier(meeting)?;
        Ok(remote_join(&self.base_path, &format!("{meeting}/Docs")))
    }

    /// Public HTTPS URL for a meeting's `Docs` directory:
    /// `https://<ftp_server><base_path>/<meeting>/Docs`.
    pub fn meeting_docs_https_url(&self, meeting: &str) -> Result<String, Sa3Error> {
        let docs_path = self.meeting_docs_path(meeting)?;
        Ok(format!("https://{}{docs_path}", self.ftp_server))
    }

    /// Cached workbook filename for a meeting: `meeting_index_<meeting>.xlsx`.
    pub fn meeting_index_filename(&self, meeting: &str) -> Result<String, Sa3Error> {
        let meeting = normalize_meeting_identifier(meeting)?;
        Ok(format!("{INDEX_FILE_PREFIX}{meeting}{INDEX_FILE_SUFFIX}"))
    }
}

/// Trims and validates a meeting folder identifier as one safe remote path
/// segment. Accepts ASCII letters, digits, `_`, `-` and `.`; rejects empty
/// identifiers, whitespace, path separators and `.`/`..` traversal.
pub fn normalize_meeting_identifier(meeting: &str) -> Result<String, Sa3Error> {
    let trimmed = meeting.trim();
    let valid_chars = !trimmed.is_empty()
        && !meeting.chars().any(char::is_control)
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if !valid_chars || trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err(Sa3Error::InvalidMeeting(meeting.to_owned()));
    }
    Ok(trimmed.to_owned())
}

fn normalize_remote_base(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn remote_join(base: &str, relative: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        format!("/{relative}")
    } else {
        format!("{base}/{relative}")
    }
}
