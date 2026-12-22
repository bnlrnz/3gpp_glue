//! Shared SA3 models and error types.
//!
//! These types are the stable boundary between the SA3 role modules (archive
//! listing, workbook caching, filtering, tables and downloads) and the HTTP/MCP
//! adapters added in later tasks. They contain no I/O or filtering logic.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors produced by SA3 role operations.
#[derive(Debug, Error)]
pub enum Sa3Error {
    /// Invalid configuration or resolved settings.
    #[error("invalid SA3 configuration: {0}")]
    Config(String),

    /// A meeting identifier is empty or not a safe single path segment.
    #[error("invalid meeting identifier {0:?}")]
    InvalidMeeting(String),

    /// Filesystem operation failed.
    #[error("SA3 I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Workbook, JSON or other SA3 data could not be parsed.
    #[error("failed to parse SA3 data: {0}")]
    Parse(String),

    /// Status collection or status-manifest construction failed.
    #[error("SA3 status error: {0}")]
    Status(String),
}

impl Sa3Error {
    /// Builds an [`Sa3Error::Io`] with the path that failed.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// One SA3 meeting discovered in the remote archive.
///
/// `name` is the remote meeting folder (for example `TSGS3_125_Dallas`).
/// `number` is parsed from the `TSGS3_<number>` prefix when available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3Meeting {
    pub name: String,
    pub number: Option<u32>,
    /// Remote FTP path to the meeting's `Docs` directory.
    pub docs_ftp_path: String,
    /// Public HTTPS URL for the meeting's `Docs` directory.
    pub docs_https_url: String,
}

/// One TDoc row from an SA3 meeting-index workbook.
///
/// Field names are canonical Rust identifiers; serialization uses the legacy
/// workbook/table column names (`TDoc`, `Agenda item`, `Agenda item
/// description`, `Current Version`, `Related WIs`, `TDoc Status`, ...) so
/// JSON consumers and markdown tables keep the old column vocabulary.
///
/// Missing or blank workbook cells deserialize to empty strings (`#[serde(default)]`).
/// Callers should treat an empty string as "no value" and preserve the string
/// verbatim when rendering tables. `comment` and `status` are presentation
/// columns added by contribution tables and default to empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3Tdoc {
    /// Canonical TDoc identifier, for example `S3-250001`.
    #[serde(default, rename = "TDoc")]
    pub tdoc: String,
    #[serde(default, rename = "Agenda item")]
    pub agenda_item: String,
    #[serde(default, rename = "Spec")]
    pub spec: String,
    #[serde(default, rename = "Title")]
    pub title: String,
    #[serde(default, rename = "Source")]
    pub source: String,
    #[serde(default, rename = "Type")]
    pub doc_type: String,
    #[serde(default, rename = "Agenda item description")]
    pub agenda_description: String,
    #[serde(default, rename = "Release")]
    pub release: String,
    #[serde(default, rename = "Current Version")]
    pub current_version: String,
    #[serde(default, rename = "Related WIs")]
    pub related_wis: String,
    #[serde(default, rename = "TDoc Status")]
    pub tdoc_status: String,
    /// Table-only comment column; empty in workbook rows.
    #[serde(default, rename = "Comment")]
    pub comment: String,
    /// Table-only status column; empty in workbook rows.
    #[serde(default, rename = "Status")]
    pub status: String,
}

/// Alternate name matching the shared `TdocRow` vocabulary.
pub type TdocRow = Sa3Tdoc;

/// Metadata for one locally cached meeting-index workbook.
///
/// `modified_at` is the local file modification time in UTC. `sha256` is
/// optional and is populated only by callers that compute content hashes;
/// status scans leave it `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedIndex {
    /// Meeting folder identifier extracted from the filename
    /// (`meeting_index_<meeting>.xlsx`).
    pub meeting: String,
    /// Cached workbook filename (without directory).
    pub filename: String,
    /// Full local path of the cached workbook.
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified_at: DateTime<Utc>,
    #[serde(default)]
    pub sha256: Option<String>,
}
