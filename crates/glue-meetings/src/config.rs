//! Portable meeting folder `meeting.json` parsing and validation (S6-02).
//!
//! This module is the Rust counterpart of legacy Mirko `mirko/config.py`. It
//! keeps legacy v1 `meeting.json` files readable, synthesizes the generic
//! four-part session policy (S6-01), validates every legacy field with legacy
//! defaults and warning behavior, and preserves unknown keys verbatim through
//! load/serialize/update cycles.
//!
//! # New optional fields
//!
//! Two optional root fields extend the legacy schema without breaking v1
//! files:
//!
//! * `meeting_tags` — accepted meeting tags for the session identity policy.
//!   Missing or empty `meeting_tags` is synthesized as `[meeting.id]` (visible
//!   in [`MeetingConfig::meeting_tags`] and in the synthesized policy).
//! * `policy` — an explicit [`PolicyOverride`] (`template`, `tdoc`, `agenda`,
//!   `remote`). A shorthand root `policy_template` (`"sa3"`/`"sa2"`/`"sa1"`)
//!   selects a template and is normalized into `policy.template` on
//!   serialization.
//!
//! # Timezone validation
//!
//! The workspace intentionally has no `chrono-tz`/tzdb dependency. Legacy
//! Python validated `meeting.timezone` with `zoneinfo.ZoneInfo`. Here the
//! timezone is validated as a non-empty, safe IANA-style name: slash-separated
//! segments using only `[A-Za-z0-9_+.-]` (and the single segment `UTC`),
//! rejecting empty/`.`/`..` segments and control characters. Existence in a
//! real tz database is deferred to the scheduler (S6-10) or a later explicit
//! dependency.
//!
//! # Unknown keys and serialization
//!
//! Unknown keys at the root and at every legacy nested object produce
//! deterministic warnings (`"<path>: unknown key ignored"`), never errors, and
//! are preserved in [`LoadedConfig::raw_value`] and when merging typed updates
//! into existing raw JSON. Serialization is deterministic pretty JSON with a
//! trailing newline (the serde_json map ordering is sorted).
//!
//! [`LoadedConfig::persisted_json`] / [`LoadedConfig::to_json_value`] keep the
//! literal `source.password` for writing `meeting.json`.
//! [`LoadedConfig::public_json`] / [`LoadedConfig::redacted_json`] remove both
//! `source.password` and `source.password_env` for API/display use. Secrets are
//! never included in `Debug` output.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::Path;

use chrono::NaiveDate;
use serde_json::{Map, Value};

use crate::policy::{PolicyError, PolicyOverride, PolicyTemplate, SessionPolicy};

/// Supported `meeting.json` schema version.
pub const SCHEMA_VERSION: i64 = 1;

/// Legacy default relative drafts path.
pub const DEFAULT_DRAFTS_PATH: &str = "Inbox/Drafts";
/// Legacy default relative inbox path.
pub const DEFAULT_INBOX_PATH: &str = "Inbox";
/// Legacy default agenda glob.
pub const DEFAULT_AGENDA_GLOB: &str = "AgendaWithTdocAllocation_*.htm";
/// Legacy default Excel allocation workbook path.
pub const DEFAULT_EXCEL_PATH: &str = "S3-26_meeting_allocation.xlsx";

const ROOT_KEYS: &[&str] = &[
    "schema_version",
    "meeting",
    "source",
    "mail",
    "mail_sources",
    "paths",
    "poll",
    "sync",
    "tracked_seed",
    "ui",
    "meeting_tags",
    "policy",
    "policy_template",
];
const MEETING_KEYS: &[&str] = &[
    "id",
    "title",
    "timezone",
    "days",
    "hours",
    "tdoc_series_prefix",
];
const HOURS_KEYS: &[&str] = &["start", "end"];
const SOURCE_KEYS: &[&str] = &[
    "kind",
    "protocol",
    "host",
    "port",
    "base_path",
    "username",
    "password",
    "password_env",
    "tls",
];
const MAIL_KEYS: &[&str] = &["kind", "path", "eml_dir"];
const PATHS_KEYS: &[&str] = &["drafts", "inbox", "agenda_glob", "excel"];
const POLL_KEYS: &[&str] = &[
    "auto_sync",
    "meeting_interval_s",
    "idle_interval_s",
    "mail_interval_s",
    "backoff_max_s",
    "jitter",
];
const SYNC_KEYS: &[&str] = &["lazy_drafts"];
const UI_KEYS: &[&str] = &[
    "default_mode",
    "bar_color",
    "lineage_views",
    "active_lineage_view",
];
const LINEAGE_VIEW_KEYS: &[&str] = &["id", "label", "filters"];
const LINEAGE_FILTER_KEYS: &[&str] = &[
    "agenda",
    "type",
    "state",
    "source",
    "tracked",
    "include_ephemeral",
    "hide_withdrawn",
    "hide_not_treated",
    "hide_unknown",
    "show_hidden",
];

const POLICY_KEYS: &[&str] = &["template", "tdoc", "agenda", "remote"];
const TDOC_KEYS: &[&str] = &[
    "family",
    "series_prefix",
    "year_digits",
    "serial_digits",
    "case_insensitive",
    "separators",
];
const SEPARATOR_CONTEXT_KEYS: &[&str] =
    &["agenda", "workbook", "mail", "filename_hint", "manual_link"];
const SEPARATOR_SET_KEYS: &[&str] = &["dash", "underscore", "space", "none"];
const REMOTE_KEYS: &[&str] = &["base_path", "drafts", "inbox", "agenda_glob", "excel"];
const AGENDA_KEYS: &[&str] = &[
    "fixed_columns",
    "column_aliases",
    "decisions",
    "types",
    "for_actions",
    "lineage",
    "ls_similarity_threshold",
    "ls_similarity_margin",
    "excel",
    "certified",
];
const VOCABULARY_KEYS: &[&str] = &["canonical", "aliases"];
const LINEAGE_COLUMN_KEYS: &[&str] = &["replaced_by", "replaces", "withdrawn", "decision"];
const EXCEL_DIALECT_KEYS: &[&str] = &[
    "sheet_title_marker",
    "header_search_rows",
    "consecutive_blank_rows",
    "max_rows",
];

const MAX_LINEAGE_LABEL: usize = 80;

/// A single validation issue with its field path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    pub path: String,
    pub message: String,
}

impl ConfigIssue {
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            formatter.write_str(&self.message)
        } else {
            write!(formatter, "{}: {}", self.path, self.message)
        }
    }
}

/// Typed meeting configuration error.
///
/// `issues` are kept in deterministic validation traversal order (field paths
/// and messages). `Display` mirrors legacy `ConfigError` formatting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub issues: Vec<ConfigIssue>,
}

impl ConfigError {
    pub fn new(issues: Vec<ConfigIssue>) -> Self {
        Self { issues }
    }

    pub fn single(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            issues: vec![ConfigIssue::new(path, message)],
        }
    }

    /// Formatted `"path: message"` strings, like legacy `ConfigError.errors`.
    pub fn messages(&self) -> Vec<String> {
        self.issues.iter().map(ToString::to_string).collect()
    }

    /// Alias for [`Self::messages`].
    pub fn errors(&self) -> Vec<String> {
        self.messages()
    }

    /// Field paths in issue order.
    pub fn paths(&self) -> Vec<&str> {
        self.issues
            .iter()
            .map(|issue| issue.path.as_str())
            .collect()
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid meeting configuration:")?;
        for issue in &self.issues {
            write!(formatter, "\n  - {issue}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

/// Meeting hours in local `HH:MM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hours {
    pub start: String,
    pub end: String,
}

impl Default for Hours {
    fn default() -> Self {
        Self {
            start: "09:00".to_owned(),
            end: "18:00".to_owned(),
        }
    }
}

/// Meeting identity and schedule settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingSettings {
    pub id: String,
    pub title: String,
    pub timezone: String,
    pub days: Vec<String>,
    pub hours: Hours,
    pub tdoc_series_prefix: String,
}

/// Remote/local archive source settings.
///
/// `Debug` redacts a literal password.
#[derive(Clone, PartialEq, Eq)]
pub struct SourceSettings {
    pub kind: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    pub base_path: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub password_env: Option<String>,
    pub tls: String,
}

impl fmt::Debug for SourceSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SourceSettings")
            .field("kind", &self.kind)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("base_path", &self.base_path)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field(
                "password_env",
                &self.password_env.as_ref().map(|_| "<redacted>"),
            )
            .field("tls", &self.tls)
            .finish()
    }
}

impl SourceSettings {
    /// Effective port: explicit `port`, else 443 for `https` and 21 otherwise.
    pub fn effective_port(&self) -> u16 {
        self.port
            .unwrap_or(if self.protocol == "https" { 443 } else { 21 })
    }

    /// Stable endpoint identifier (`protocol://host:port/base_path`).
    pub fn endpoint_id(&self) -> String {
        format!(
            "{}://{}:{}{}",
            self.protocol,
            self.host,
            self.effective_port(),
            self.base_path
        )
    }

    /// Resolve the source password using the supplied environment lookup.
    ///
    /// A literal `password` wins (validation makes it mutually exclusive with
    /// `password_env`). A configured `password_env` missing from the lookup
    /// returns a typed [`ConfigError`]. Never logs the secret.
    pub fn resolve_password<F>(&self, env: F) -> Result<Option<String>, ConfigError>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        if let Some(password) = &self.password {
            return Ok(Some(password.clone()));
        }
        let Some(name) = &self.password_env else {
            return Ok(None);
        };
        match env(name) {
            Some(value) => Ok(Some(value)),
            None => Err(ConfigError::single(
                "source.password_env",
                format!("environment variable '{name}' is not set"),
            )),
        }
    }

    /// Resolve the source password against the process environment.
    pub fn resolve_password_from_env(&self) -> Result<Option<String>, ConfigError> {
        self.resolve_password(|name| std::env::var(name).ok())
    }
}

/// Optional legacy local mail source settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailSettings {
    pub kind: String,
    pub path: Option<String>,
    pub eml_dir: Option<String>,
}

/// Relative paths inside the portable meeting folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSettings {
    pub drafts: String,
    pub inbox: String,
    pub agenda_glob: String,
    pub excel: String,
}

impl Default for PathSettings {
    fn default() -> Self {
        Self {
            drafts: DEFAULT_DRAFTS_PATH.to_owned(),
            inbox: DEFAULT_INBOX_PATH.to_owned(),
            agenda_glob: DEFAULT_AGENDA_GLOB.to_owned(),
            excel: DEFAULT_EXCEL_PATH.to_owned(),
        }
    }
}

/// Adaptive polling settings.
#[derive(Debug, Clone, PartialEq)]
pub struct PollSettings {
    pub auto_sync: bool,
    pub meeting_interval_s: i64,
    pub idle_interval_s: i64,
    pub mail_interval_s: i64,
    pub backoff_max_s: i64,
    pub jitter: f64,
}

impl Default for PollSettings {
    fn default() -> Self {
        Self {
            auto_sync: true,
            meeting_interval_s: 45,
            idle_interval_s: 600,
            mail_interval_s: 120,
            backoff_max_s: 900,
            jitter: 0.2,
        }
    }
}

/// Sync settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSettings {
    pub lazy_drafts: bool,
}

impl Default for SyncSettings {
    fn default() -> Self {
        Self { lazy_drafts: true }
    }
}

/// Legacy lineage view filter values. Single legacy strings are normalized to
/// one-element arrays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageFilters {
    pub agenda: Vec<String>,
    pub r#type: Vec<String>,
    pub state: Vec<String>,
    pub source: Vec<String>,
    pub tracked: bool,
    pub include_ephemeral: bool,
    pub hide_withdrawn: bool,
    pub hide_not_treated: bool,
    pub hide_unknown: bool,
    pub show_hidden: bool,
}

impl Default for LineageFilters {
    fn default() -> Self {
        Self {
            agenda: Vec::new(),
            r#type: Vec::new(),
            state: Vec::new(),
            source: Vec::new(),
            tracked: false,
            include_ephemeral: true,
            hide_withdrawn: false,
            hide_not_treated: false,
            hide_unknown: false,
            show_hidden: false,
        }
    }
}

/// One named lineage view tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageView {
    pub id: String,
    pub label: String,
    pub filters: LineageFilters,
}

/// UI settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSettings {
    pub default_mode: String,
    pub bar_color: String,
    pub lineage_views: Vec<LineageView>,
    pub active_lineage_view: Option<String>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            default_mode: "auto".to_owned(),
            bar_color: "#ffffff".to_owned(),
            lineage_views: Vec::new(),
            active_lineage_view: None,
        }
    }
}

/// Typed legacy v1 `meeting.json` configuration.
///
/// `Debug` redacts the literal source password through [`SourceSettings`].
#[derive(Clone, PartialEq)]
pub struct MeetingConfig {
    pub schema_version: i64,
    pub meeting: MeetingSettings,
    pub source: SourceSettings,
    pub mail: Option<MailSettings>,
    /// Optional session selection of shared central mail source names.
    ///
    /// Empty means "all enabled central sources", including sources added
    /// later. Names are validated lexically against the central source name
    /// grammar; existence/enabled checks happen when the session resolves the
    /// selection against the central mail store (S7-15/S7-21).
    pub mail_sources: Vec<String>,
    pub paths: PathSettings,
    pub poll: PollSettings,
    pub sync: SyncSettings,
    pub tracked_seed: Vec<String>,
    pub ui: UiSettings,
    /// Effective accepted meeting tags (`[meeting.id]` when legacy files omit
    /// `meeting_tags`).
    pub meeting_tags: Vec<String>,
    /// Explicit policy/template override, if present in the file.
    pub policy: Option<PolicyOverride>,
}

impl fmt::Debug for MeetingConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MeetingConfig")
            .field("schema_version", &self.schema_version)
            .field("meeting", &self.meeting)
            .field("source", &self.source)
            .field("mail", &self.mail)
            .field("mail_sources", &self.mail_sources)
            .field("paths", &self.paths)
            .field("poll", &self.poll)
            .field("sync", &self.sync)
            .field("tracked_seed", &self.tracked_seed)
            .field("ui", &self.ui)
            .field("meeting_tags", &self.meeting_tags)
            .field("policy", &self.policy)
            .finish()
    }
}

/// A loaded configuration plus its exact parsed raw JSON and warnings.
///
/// `Debug` redacts secrets from both the typed config and the raw JSON.
#[derive(Clone, PartialEq)]
pub struct LoadedConfig {
    pub config: MeetingConfig,
    pub raw_value: Value,
    pub warnings: Vec<String>,
}

impl fmt::Debug for LoadedConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoadedConfig")
            .field("config", &self.config)
            .field("raw_value", &redact_json(&self.raw_value))
            .field("warnings", &self.warnings)
            .finish()
    }
}

impl LoadedConfig {
    /// Effective four-part session policy, applying an explicit policy
    /// override and synthesizing missing tags as `[meeting.id]`.
    pub fn policy(&self) -> Result<SessionPolicy, ConfigError> {
        self.config.policy()
    }

    /// Merged document: typed known fields updated into the raw document,
    /// preserving unknown keys and unrelated fields. Keeps literal passwords.
    pub fn to_json_value(&self) -> Value {
        merge_config_into_raw(&self.raw_value, &self.config)
    }

    /// Deterministic pretty JSON with trailing newline.
    pub fn to_json_string(&self) -> Result<String, ConfigError> {
        pretty_json(&self.to_json_value())
    }

    /// Document to persist as `meeting.json` (keeps password/password_env).
    pub fn persisted_json(&self) -> Value {
        self.to_json_value()
    }

    /// Deterministic persisted JSON string (keeps password/password_env).
    pub fn persisted_json_string(&self) -> Result<String, ConfigError> {
        self.to_json_string()
    }

    /// API/display view: secrets (`source.password`, `source.password_env`)
    /// removed.
    pub fn public_json(&self) -> Value {
        redact_json(&self.to_json_value())
    }

    /// Deterministic public JSON string without secrets.
    pub fn public_json_string(&self) -> Result<String, ConfigError> {
        pretty_json(&self.public_json())
    }

    /// Alias for [`Self::public_json`].
    pub fn redacted_json(&self) -> Value {
        self.public_json()
    }

    /// Alias for [`Self::public_json_string`].
    pub fn redacted_json_string(&self) -> Result<String, ConfigError> {
        self.public_json_string()
    }
}

impl MeetingConfig {
    /// Parse and validate `meeting.json` text.
    pub fn from_json_str(input: &str) -> Result<LoadedConfig, ConfigError> {
        let input = input.strip_prefix('\u{feff}').unwrap_or(input);
        let value: Value = serde_json::from_str(input)
            .map_err(|error| ConfigError::single("", format_json_error(&error)))?;
        Self::from_json_value(&value)
    }

    /// Parse and validate `meeting.json` bytes (UTF-8, optional BOM).
    pub fn from_json_bytes(bytes: &[u8]) -> Result<LoadedConfig, ConfigError> {
        let text =
            decode_utf8(bytes).map_err(|_| ConfigError::single("", "file is not valid UTF-8"))?;
        Self::from_json_str(&text)
    }

    /// Validate an already-parsed JSON value.
    pub fn from_json_value(value: &Value) -> Result<LoadedConfig, ConfigError> {
        let Some(root) = value.as_object() else {
            return Err(ConfigError::single(
                "",
                "configuration root must be an object",
            ));
        };
        let (config, warnings) = validate_object(root)?;
        Ok(LoadedConfig {
            config,
            raw_value: value.clone(),
            warnings,
        })
    }

    /// Read and validate `meeting.json` from `path`.
    pub fn load_path(path: impl AsRef<Path>) -> Result<LoadedConfig, ConfigError> {
        let path = path.as_ref();
        let display_path = path.display().to_string();
        let bytes = fs::read(path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                ConfigError::single(display_path.clone(), "file not found")
            } else {
                ConfigError::single(display_path.clone(), format!("cannot read file: {source}"))
            }
        })?;
        let text = decode_utf8(&bytes)
            .map_err(|_| ConfigError::single(display_path.clone(), "file is not valid UTF-8"))?;
        let value: Value = serde_json::from_str(&text).map_err(|error| {
            ConfigError::single(display_path.clone(), format_json_error(&error))
        })?;
        let Some(_) = value.as_object() else {
            return Err(ConfigError::single(
                display_path,
                "configuration root must be an object",
            ));
        };
        let mut loaded = Self::from_json_value(&value)?;
        if has_literal_password(&value) {
            add_mode_warning(path, &mut loaded.warnings);
        }
        Ok(loaded)
    }

    /// Validate the typed configuration by round-tripping through its
    /// canonical JSON document.
    pub fn validate(&self) -> Result<MeetingConfig, ConfigError> {
        let value = self.to_json_value();
        Self::from_json_value(&value).map(|loaded| loaded.config)
    }

    /// Effective four-part session policy.
    pub fn policy(&self) -> Result<SessionPolicy, ConfigError> {
        let tags = if self.meeting_tags.is_empty() {
            None
        } else {
            Some(self.meeting_tags.as_slice())
        };
        SessionPolicy::from_legacy_config(
            &self.meeting.id,
            &self.meeting.title,
            tags,
            &self.meeting.tdoc_series_prefix,
            self.policy.as_ref(),
        )
        .map_err(|error| {
            ConfigError::single(
                policy_error_path(&error, self.policy.as_ref()),
                error.to_string(),
            )
        })
    }

    /// Canonical typed JSON document (all known fields, defaults included,
    /// `None` optional fields omitted). Keeps literal passwords.
    pub fn to_json_value(&self) -> Value {
        merge_config_into_raw(&Value::Object(Map::new()), self)
    }

    /// Deterministic pretty JSON with trailing newline.
    pub fn to_json_string(&self) -> Result<String, ConfigError> {
        pretty_json(&self.to_json_value())
    }

    /// Persisted document (keeps password/password_env).
    pub fn persisted_json(&self) -> Value {
        self.to_json_value()
    }

    /// Deterministic persisted JSON string (keeps password/password_env).
    pub fn persisted_json_string(&self) -> Result<String, ConfigError> {
        self.to_json_string()
    }

    /// API/display view with `source.password` and `source.password_env`
    /// removed.
    pub fn public_json(&self) -> Value {
        redact_json(&self.to_json_value())
    }

    /// Deterministic public JSON string without secrets.
    pub fn public_json_string(&self) -> Result<String, ConfigError> {
        pretty_json(&self.public_json())
    }

    /// Alias for [`Self::public_json`].
    pub fn redacted_json(&self) -> Value {
        self.public_json()
    }

    /// Alias for [`Self::public_json_string`].
    pub fn redacted_json_string(&self) -> Result<String, ConfigError> {
        self.public_json_string()
    }
}

/// Validate a parsed JSON document and return the typed config.
pub fn validate_config(value: &Value) -> Result<MeetingConfig, ConfigError> {
    MeetingConfig::from_json_value(value).map(|loaded| loaded.config)
}

/// Load and validate a `meeting.json` file.
pub fn load_config(path: impl AsRef<Path>) -> Result<LoadedConfig, ConfigError> {
    MeetingConfig::load_path(path)
}

/// Input accepted by portable-folder create/update operations.
///
/// Implemented for [`Value`], [`MeetingConfig`] and [`LoadedConfig`] (and
/// references to them).
pub trait ConfigInput {
    /// Validate the input and return the normalized typed configuration.
    fn to_meeting_config(&self) -> Result<MeetingConfig, ConfigError>;

    /// Build the JSON document to persist for this input.
    fn to_persisted_json(&self, config: &MeetingConfig) -> Value;
}

impl ConfigInput for Value {
    fn to_meeting_config(&self) -> Result<MeetingConfig, ConfigError> {
        MeetingConfig::from_json_value(self).map(|loaded| loaded.config)
    }

    fn to_persisted_json(&self, _config: &MeetingConfig) -> Value {
        self.clone()
    }
}

impl ConfigInput for MeetingConfig {
    fn to_meeting_config(&self) -> Result<MeetingConfig, ConfigError> {
        self.validate()
    }

    fn to_persisted_json(&self, config: &MeetingConfig) -> Value {
        config.to_json_value()
    }
}

impl ConfigInput for LoadedConfig {
    fn to_meeting_config(&self) -> Result<MeetingConfig, ConfigError> {
        self.config.validate()
    }

    fn to_persisted_json(&self, config: &MeetingConfig) -> Value {
        merge_config_into_raw(&self.raw_value, config)
    }
}

impl<T: ConfigInput + ?Sized> ConfigInput for &T {
    fn to_meeting_config(&self) -> Result<MeetingConfig, ConfigError> {
        (*self).to_meeting_config()
    }

    fn to_persisted_json(&self, config: &MeetingConfig) -> Value {
        (*self).to_persisted_json(config)
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

struct Issues {
    errors: Vec<ConfigIssue>,
    warnings: Vec<String>,
}

impl Issues {
    fn new() -> Self {
        Self {
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn error(&mut self, path: &str, message: impl Into<String>) {
        self.errors.push(ConfigIssue::new(path, message));
    }

    fn warning(&mut self, path: &str, message: impl Into<String>) {
        let message = message.into();
        if path.is_empty() {
            self.warnings.push(message);
        } else {
            self.warnings.push(format!("{path}: {message}"));
        }
    }
}

fn join_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

fn has_control(value: &str) -> bool {
    value.chars().any(|ch| ch <= '\u{1f}' || ch == '\u{7f}')
}

fn check_unknown_keys(map: &Map<String, Value>, path: &str, allowed: &[&str], issues: &mut Issues) {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            issues.warning(&join_path(path, key), "unknown key ignored");
        }
    }
}

fn object_field<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    required: bool,
    allowed: Option<&[&str]>,
) -> Option<&'a Map<String, Value>> {
    let full = join_path(path, key);
    match map.get(key) {
        None | Some(Value::Null) => {
            if required {
                issues.error(&full, "is required");
            }
            None
        }
        Some(Value::Object(object)) => {
            if let Some(allowed) = allowed {
                check_unknown_keys(object, &full, allowed, issues);
            }
            Some(object)
        }
        Some(_) => {
            issues.error(&full, "must be an object");
            None
        }
    }
}

#[derive(Clone, Copy, Default)]
struct StringOpts {
    required: bool,
    allow_empty: bool,
    control_safe: bool,
}

fn string_field(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    opts: StringOpts,
    default: Option<&str>,
) -> Option<String> {
    let full = join_path(path, key);
    match map.get(key) {
        None | Some(Value::Null) => {
            if opts.required {
                issues.error(&full, "is required");
            }
            default.map(str::to_owned)
        }
        Some(Value::String(value)) => {
            if !opts.allow_empty && value.trim().is_empty() {
                if opts.required {
                    issues.error(&full, "must not be empty");
                }
                return default.map(str::to_owned);
            }
            if opts.control_safe && has_control(value) {
                issues.error(&full, "must not contain control characters");
                return default.map(str::to_owned);
            }
            Some(value.clone())
        }
        Some(_) => {
            issues.error(&full, "must be a string");
            default.map(str::to_owned)
        }
    }
}

fn json_integer(value: &Value) -> Option<i64> {
    let Value::Number(number) = value else {
        return None;
    };
    if let Some(value) = number.as_i64() {
        Some(value)
    } else {
        number.as_u64().and_then(|value| i64::try_from(value).ok())
    }
}

fn integer_field(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    default: i64,
    minimum: Option<i64>,
    maximum: Option<i64>,
) -> i64 {
    let full = join_path(path, key);
    let Some(value) = map.get(key) else {
        return default;
    };
    if matches!(value, Value::Null) {
        return default;
    }
    let Some(parsed) = json_integer(value) else {
        issues.error(&full, "must be an integer");
        return default;
    };
    if let Some(minimum) = minimum {
        if parsed < minimum {
            issues.error(&full, format!("must be >= {minimum}"));
            return default;
        }
    }
    if let Some(maximum) = maximum {
        if parsed > maximum {
            issues.error(&full, format!("must be <= {maximum}"));
            return default;
        }
    }
    parsed
}

fn boolean_field(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    default: bool,
) -> bool {
    let full = join_path(path, key);
    match map.get(key) {
        None | Some(Value::Null) => default,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            issues.error(&full, "must be true or false");
            default
        }
    }
}

fn number_field(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    default: f64,
    minimum: Option<f64>,
    maximum: Option<f64>,
) -> f64 {
    let full = join_path(path, key);
    let Some(value) = map.get(key) else {
        return default;
    };
    if matches!(value, Value::Null) {
        return default;
    }
    let Value::Number(number) = value else {
        issues.error(&full, "must be a number");
        return default;
    };
    let Some(parsed) = number.as_f64().filter(|value| value.is_finite()) else {
        issues.error(&full, "must be a number");
        return default;
    };
    if let Some(minimum) = minimum {
        if parsed < minimum {
            issues.error(&full, format!("must be >= {minimum}"));
            return default;
        }
    }
    if let Some(maximum) = maximum {
        if parsed > maximum {
            issues.error(&full, format!("must be <= {maximum}"));
            return default;
        }
    }
    parsed
}

fn string_list_field(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    required: bool,
) -> Vec<String> {
    let full = join_path(path, key);
    let value = match map.get(key) {
        None => {
            if required {
                issues.error(&full, "is required");
            }
            return Vec::new();
        }
        Some(Value::Null) => {
            if required {
                issues.error(&full, "is required");
            }
            return Vec::new();
        }
        Some(Value::Array(items)) => items,
        Some(_) => {
            issues.error(&full, "must be an array of strings");
            return Vec::new();
        }
    };
    if required && value.is_empty() {
        issues.error(&full, "must not be empty");
        return Vec::new();
    }
    let mut result = Vec::new();
    for (index, item) in value.iter().enumerate() {
        match item {
            Value::String(text) if !text.trim().is_empty() => result.push(text.trim().to_owned()),
            _ => issues.error(&format!("{full}[{index}]"), "must be a non-empty string"),
        }
    }
    result
}

fn relative_path_field(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    default: &str,
) -> String {
    let full = join_path(path, key);
    let value = string_field(
        map,
        key,
        path,
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        Some(default),
    )
    .unwrap_or_else(|| default.to_owned());
    let normalized = value.replace('\\', "/");
    if normalized.starts_with('/') || value.starts_with('~') {
        issues.error(&full, "must be relative to the meeting folder");
        return default.to_owned();
    }
    if normalized.split('/').any(|part| part == "..") {
        issues.error(&full, "must not contain '..'");
        return default.to_owned();
    }
    value
}

fn is_valid_timezone(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 {
        return false;
    }
    for segment in value.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'.' | b'-'))
        {
            return false;
        }
    }
    true
}

fn is_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return false;
    }
    let Ok(year) = value[0..4].parse::<i32>() else {
        return false;
    };
    let Ok(month) = value[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = value[8..10].parse::<u32>() else {
        return false;
    };
    year >= 1 && NaiveDate::from_ymd_opt(year, month, day).is_some()
}

fn is_hhmm(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return false;
    }
    let hours = (bytes[0] - b'0') * 10 + (bytes[1] - b'0');
    let minutes = (bytes[3] - b'0') * 10 + (bytes[4] - b'0');
    hours <= 23 && minutes <= 59
}

fn is_series_prefix(value: &str) -> bool {
    let Some((family, digits)) = value.split_once('-') else {
        return false;
    };
    !family.is_empty()
        && family.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && (2..=4).contains(&digits.len())
        && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_env_name(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn is_hex_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(|byte| byte.is_ascii_hexdigit())
}

fn is_lineage_view_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn validate_meeting(data: &Map<String, Value>, issues: &mut Issues) -> MeetingSettings {
    let id = string_field(
        data,
        "id",
        "meeting",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    let title = string_field(
        data,
        "title",
        "meeting",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    let timezone = string_field(
        data,
        "timezone",
        "meeting",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    if !timezone.is_empty() && !is_valid_timezone(&timezone) {
        issues.error(
            "meeting.timezone",
            format!(
                "unknown timezone {timezone:?}: expected an IANA-style name such as 'Europe/Prague'"
            ),
        );
    }

    let days = string_list_field(data, "days", "meeting", issues, true);
    let mut seen_days = HashSet::new();
    for (index, value) in days.iter().enumerate() {
        if !is_iso_date(value) {
            issues.error(
                &format!("meeting.days[{index}]"),
                format!("not an ISO date: {value:?}"),
            );
        }
        if !seen_days.insert(value.clone()) {
            issues.warning(&format!("meeting.days[{index}]"), "duplicate date");
        }
    }

    let empty = Map::new();
    let hours_data =
        object_field(data, "hours", "meeting", issues, false, Some(HOURS_KEYS)).unwrap_or(&empty);
    let start = string_field(
        hours_data,
        "start",
        "meeting.hours",
        issues,
        StringOpts::default(),
        Some("09:00"),
    )
    .unwrap_or_else(|| "09:00".to_owned());
    let end = string_field(
        hours_data,
        "end",
        "meeting.hours",
        issues,
        StringOpts::default(),
        Some("18:00"),
    )
    .unwrap_or_else(|| "18:00".to_owned());
    let start_ok = is_hhmm(&start);
    let end_ok = is_hhmm(&end);
    if !start_ok {
        issues.error(
            "meeting.hours.start",
            format!("must be HH:MM, got {start:?}"),
        );
    }
    if !end_ok {
        issues.error("meeting.hours.end", format!("must be HH:MM, got {end:?}"));
    }
    if start_ok && end_ok && start >= end {
        issues.error("meeting.hours", "start must be before end");
    }

    let prefix = string_field(
        data,
        "tdoc_series_prefix",
        "meeting",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    if !prefix.is_empty() && !is_series_prefix(&prefix) {
        issues.error(
            "meeting.tdoc_series_prefix",
            format!("must look like 'S3-26', got {prefix:?}"),
        );
    }

    MeetingSettings {
        id,
        title,
        timezone,
        days,
        hours: Hours { start, end },
        tdoc_series_prefix: prefix,
    }
}

fn validate_source(data: &Map<String, Value>, issues: &mut Issues) -> SourceSettings {
    let kind = string_field(
        data,
        "kind",
        "source",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    if !kind.is_empty() && !matches!(kind.as_str(), "local" | "remote" | "public") {
        issues.error("source.kind", "must be one of local, public, remote");
    }

    let protocol = string_field(
        data,
        "protocol",
        "source",
        issues,
        StringOpts::default(),
        Some("ftp"),
    )
    .unwrap_or_else(|| "ftp".to_owned())
    .to_ascii_lowercase();
    if !matches!(protocol.as_str(), "ftp" | "ftps" | "https") {
        issues.error("source.protocol", "must be one of ftp, ftps, https");
    }

    let host = string_field(
        data,
        "host",
        "source",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    if !host.is_empty() && host.chars().any(char::is_whitespace) {
        issues.error("source.host", "must not contain whitespace");
    }

    let base_path = string_field(
        data,
        "base_path",
        "source",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    if !base_path.is_empty() {
        if !base_path.starts_with('/') {
            issues.error("source.base_path", "must start with '/'");
        }
        if base_path
            .replace('\\', "/")
            .split('/')
            .any(|part| part == "..")
        {
            issues.error("source.base_path", "must not contain '..'");
        }
    }

    let port = match data.get("port") {
        None | Some(Value::Null) => None,
        Some(value) => match json_integer(value) {
            None => {
                issues.error("source.port", "must be an integer");
                None
            }
            Some(value) if !(1..=65535).contains(&value) => {
                issues.error("source.port", "must be between 1 and 65535");
                None
            }
            Some(value) => Some(value as u16),
        },
    };

    let username = string_field(
        data,
        "username",
        "source",
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    );
    let password = string_field(
        data,
        "password",
        "source",
        issues,
        StringOpts {
            allow_empty: true,
            ..StringOpts::default()
        },
        None,
    );
    let password_env = string_field(
        data,
        "password_env",
        "source",
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    );
    if password.is_some() && password_env.is_some() {
        issues.error(
            "source.password_env",
            "use either 'password' or 'password_env', not both",
        );
    }
    if let Some(env_name) = &password_env {
        if !is_env_name(env_name) {
            issues.error(
                "source.password_env",
                "must be a valid environment variable name",
            );
        }
    }

    let tls = string_field(
        data,
        "tls",
        "source",
        issues,
        StringOpts::default(),
        Some("none"),
    )
    .unwrap_or_else(|| "none".to_owned())
    .to_ascii_lowercase();
    if !matches!(tls.as_str(), "none" | "explicit" | "implicit") {
        issues.error("source.tls", "must be one of explicit, implicit, none");
    }

    SourceSettings {
        kind,
        protocol,
        host,
        port,
        base_path,
        username,
        password,
        password_env,
        tls,
    }
}

fn validate_mail(root: &Map<String, Value>, issues: &mut Issues) -> Option<MailSettings> {
    let data = match root.get("mail") {
        None | Some(Value::Null) => return None,
        Some(Value::Object(object)) => object,
        Some(_) => {
            issues.error("mail", "must be an object");
            return None;
        }
    };
    check_unknown_keys(data, "mail", MAIL_KEYS, issues);
    let kind = string_field(
        data,
        "kind",
        "mail",
        issues,
        StringOpts {
            required: true,
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    )
    .unwrap_or_default();
    if !kind.is_empty() && !matches!(kind.as_str(), "mbox" | "eml") {
        issues.error("mail.kind", "must be one of eml, mbox");
    }
    let path = string_field(
        data,
        "path",
        "mail",
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    );
    let eml_dir = string_field(
        data,
        "eml_dir",
        "mail",
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    );
    if kind == "mbox" {
        if path.is_none() {
            issues.error("mail.path", "is required when kind is 'mbox'");
        }
        if eml_dir.is_some() {
            issues.warning("mail.eml_dir", "ignored when kind is 'mbox'");
        }
    } else if kind == "eml" {
        if eml_dir.is_none() {
            issues.error("mail.eml_dir", "is required when kind is 'eml'");
        }
        if path.is_some() {
            issues.warning("mail.path", "ignored when kind is 'eml'");
        }
    }
    Some(MailSettings {
        kind,
        path,
        eml_dir,
    })
}

fn validate_paths(root: &Map<String, Value>, issues: &mut Issues) -> PathSettings {
    let empty = Map::new();
    let data = object_field(root, "paths", "", issues, false, Some(PATHS_KEYS)).unwrap_or(&empty);
    PathSettings {
        drafts: relative_path_field(data, "drafts", "paths", issues, DEFAULT_DRAFTS_PATH),
        inbox: relative_path_field(data, "inbox", "paths", issues, DEFAULT_INBOX_PATH),
        agenda_glob: relative_path_field(data, "agenda_glob", "paths", issues, DEFAULT_AGENDA_GLOB),
        excel: relative_path_field(data, "excel", "paths", issues, DEFAULT_EXCEL_PATH),
    }
}

fn validate_poll(root: &Map<String, Value>, issues: &mut Issues) -> PollSettings {
    let empty = Map::new();
    let data = object_field(root, "poll", "", issues, false, Some(POLL_KEYS)).unwrap_or(&empty);
    PollSettings {
        auto_sync: boolean_field(data, "auto_sync", "poll", issues, true),
        meeting_interval_s: integer_field(
            data,
            "meeting_interval_s",
            "poll",
            issues,
            45,
            Some(1),
            None,
        ),
        idle_interval_s: integer_field(data, "idle_interval_s", "poll", issues, 600, Some(1), None),
        mail_interval_s: integer_field(data, "mail_interval_s", "poll", issues, 120, Some(1), None),
        backoff_max_s: integer_field(data, "backoff_max_s", "poll", issues, 900, Some(1), None),
        jitter: number_field(data, "jitter", "poll", issues, 0.2, Some(0.0), Some(1.0)),
    }
}

fn validate_sync(root: &Map<String, Value>, issues: &mut Issues) -> SyncSettings {
    let empty = Map::new();
    let data = object_field(root, "sync", "", issues, false, Some(SYNC_KEYS)).unwrap_or(&empty);
    SyncSettings {
        lazy_drafts: boolean_field(data, "lazy_drafts", "sync", issues, true),
    }
}

fn validate_policy(root: &Map<String, Value>, issues: &mut Issues) -> Option<PolicyOverride> {
    let mut parsed_policy = None;
    match root.get("policy") {
        None | Some(Value::Null) => {}
        Some(Value::Object(object)) => {
            let value = Value::Object(object.clone());
            check_policy_unknown_keys(&value, "policy", issues);
            match serde_json::from_value::<PolicyOverride>(value) {
                Ok(policy) => parsed_policy = Some(policy),
                Err(error) => issues.error("policy", error.to_string()),
            }
        }
        Some(_) => issues.error("policy", "must be an object"),
    }

    let template_value = string_field(
        root,
        "policy_template",
        "",
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    );
    let mut selected_template = None;
    if let Some(template) = template_value {
        match serde_json::from_value::<PolicyTemplate>(Value::String(template)) {
            Ok(parsed) => selected_template = Some(parsed),
            Err(_) => issues.error("policy_template", "must be one of 'sa1', 'sa2', 'sa3'"),
        }
    }

    if let Some(template) = selected_template {
        match parsed_policy.as_mut() {
            Some(policy) => match policy.template {
                Some(existing) if existing != template => {
                    issues.error("policy.template", "conflicts with policy_template");
                }
                Some(_) => {}
                None => policy.template = Some(template),
            },
            None => {
                parsed_policy = Some(PolicyOverride {
                    template: Some(template),
                    ..PolicyOverride::default()
                });
            }
        }
    }
    parsed_policy
}

fn check_policy_unknown_keys(value: &Value, path: &str, issues: &mut Issues) {
    let Some(object) = value.as_object() else {
        return;
    };
    match path {
        "policy" => {
            check_unknown_keys(object, path, POLICY_KEYS, issues);
            for key in ["tdoc", "agenda", "remote"] {
                if let Some(child) = object.get(key) {
                    check_policy_unknown_keys(child, &join_path(path, key), issues);
                }
            }
        }
        "policy.tdoc" => {
            check_unknown_keys(object, path, TDOC_KEYS, issues);
            if let Some(child) = object.get("separators") {
                check_policy_unknown_keys(child, &join_path(path, "separators"), issues);
            }
        }
        "policy.tdoc.separators" => {
            check_unknown_keys(object, path, SEPARATOR_CONTEXT_KEYS, issues);
            for key in SEPARATOR_CONTEXT_KEYS {
                if let Some(child) = object.get(*key) {
                    check_policy_unknown_keys(child, &join_path(path, key), issues);
                }
            }
        }
        "policy.remote" => check_unknown_keys(object, path, REMOTE_KEYS, issues),
        "policy.agenda" => {
            check_unknown_keys(object, path, AGENDA_KEYS, issues);
            for key in ["decisions", "types", "for_actions"] {
                if let Some(child) = object.get(key) {
                    check_policy_unknown_keys(child, &join_path(path, key), issues);
                }
            }
            for key in ["lineage", "excel"] {
                if let Some(child) = object.get(key) {
                    check_policy_unknown_keys(child, &join_path(path, key), issues);
                }
            }
        }
        "policy.agenda.decisions" | "policy.agenda.types" | "policy.agenda.for_actions" => {
            check_unknown_keys(object, path, VOCABULARY_KEYS, issues);
        }
        "policy.agenda.lineage" => check_unknown_keys(object, path, LINEAGE_COLUMN_KEYS, issues),
        "policy.agenda.excel" => check_unknown_keys(object, path, EXCEL_DIALECT_KEYS, issues),
        _ => {
            if path.starts_with("policy.tdoc.separators.") {
                check_unknown_keys(object, path, SEPARATOR_SET_KEYS, issues);
            }
        }
    }
}

fn validate_lineage_filters(
    data: &Map<String, Value>,
    view_path: &str,
    issues: &mut Issues,
) -> LineageFilters {
    let empty = Map::new();
    let filters = object_field(
        data,
        "filters",
        view_path,
        issues,
        false,
        Some(LINEAGE_FILTER_KEYS),
    )
    .unwrap_or(&empty);
    let path = format!("{view_path}.filters");
    LineageFilters {
        agenda: filter_values(filters, "agenda", &path, issues),
        r#type: filter_values(filters, "type", &path, issues),
        state: filter_values(filters, "state", &path, issues),
        source: filter_values(filters, "source", &path, issues),
        tracked: boolean_field(filters, "tracked", &path, issues, false),
        include_ephemeral: boolean_field(filters, "include_ephemeral", &path, issues, true),
        hide_withdrawn: boolean_field(filters, "hide_withdrawn", &path, issues, false),
        hide_not_treated: boolean_field(filters, "hide_not_treated", &path, issues, false),
        hide_unknown: boolean_field(filters, "hide_unknown", &path, issues, false),
        show_hidden: boolean_field(filters, "show_hidden", &path, issues, false),
    }
}

fn filter_values(
    data: &Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
) -> Vec<String> {
    let full = join_path(path, key);
    match data.get(key) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(value)) => {
            if value.trim().is_empty() {
                return Vec::new();
            }
            if has_control(value) {
                issues.error(&full, "must not contain control characters");
                return Vec::new();
            }
            vec![value.clone()]
        }
        Some(Value::Array(items)) => {
            let mut result = Vec::new();
            let mut seen = HashSet::new();
            for (index, item) in items.iter().enumerate() {
                let item_path = format!("{full}[{index}]");
                let Value::String(value) = item else {
                    issues.error(&item_path, "must be a string");
                    continue;
                };
                if has_control(value) {
                    issues.error(&item_path, "must not contain control characters");
                    continue;
                }
                if value.trim().is_empty() {
                    continue;
                }
                if !seen.insert(value.clone()) {
                    issues.warning(&item_path, "duplicate filter value ignored");
                    continue;
                }
                result.push(value.clone());
            }
            result
        }
        Some(_) => {
            issues.error(&full, "must be a string or an array of strings");
            Vec::new()
        }
    }
}

fn validate_lineage_views(ui: &Map<String, Value>, issues: &mut Issues) -> Vec<LineageView> {
    let raw = match ui.get("lineage_views") {
        None | Some(Value::Null) => return Vec::new(),
        Some(Value::Array(items)) => items,
        Some(_) => {
            issues.error("ui.lineage_views", "must be an array");
            return Vec::new();
        }
    };
    let mut views = Vec::new();
    let mut seen = HashSet::new();
    for (index, item) in raw.iter().enumerate() {
        let path = format!("ui.lineage_views[{index}]");
        let Value::Object(object) = item else {
            issues.error(&path, "must be an object");
            continue;
        };
        check_unknown_keys(object, &path, LINEAGE_VIEW_KEYS, issues);
        let view_id = string_field(
            object,
            "id",
            &path,
            issues,
            StringOpts {
                required: true,
                control_safe: true,
                ..StringOpts::default()
            },
            None,
        );
        let label = string_field(
            object,
            "label",
            &path,
            issues,
            StringOpts {
                required: true,
                control_safe: true,
                ..StringOpts::default()
            },
            None,
        );
        if let Some(view_id) = &view_id {
            if !is_lineage_view_id(view_id) {
                issues.error(
                    &format!("{path}.id"),
                    "must contain only letters, digits, '_' or '-', and be at most 64 characters",
                );
            }
        }
        if let Some(label) = &label {
            if label.chars().count() > MAX_LINEAGE_LABEL {
                issues.error(
                    &format!("{path}.label"),
                    format!("must be at most {MAX_LINEAGE_LABEL} characters"),
                );
            }
        }
        let (Some(view_id), Some(label)) = (view_id, label) else {
            continue;
        };
        if !seen.insert(view_id.clone()) {
            issues.error(&format!("{path}.id"), "duplicate lineage view id");
            continue;
        }
        let filters = validate_lineage_filters(object, &path, issues);
        views.push(LineageView {
            id: view_id,
            label,
            filters,
        });
    }
    views
}

fn validate_ui(root: &Map<String, Value>, issues: &mut Issues) -> UiSettings {
    let empty = Map::new();
    let data = object_field(root, "ui", "", issues, false, Some(UI_KEYS)).unwrap_or(&empty);
    let default_mode = string_field(
        data,
        "default_mode",
        "ui",
        issues,
        StringOpts::default(),
        Some("auto"),
    )
    .unwrap_or_else(|| "auto".to_owned());
    if !matches!(default_mode.as_str(), "auto" | "lineage" | "table") {
        issues.error("ui.default_mode", "must be one of auto, lineage, table");
    }
    let bar_color = string_field(
        data,
        "bar_color",
        "ui",
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        Some("#ffffff"),
    )
    .unwrap_or_else(|| "#ffffff".to_owned());
    if !is_hex_color(&bar_color) {
        issues.error("ui.bar_color", "must be a hex color like '#2457c5'");
    }
    let lineage_views = validate_lineage_views(data, issues);
    let active_lineage_view = string_field(
        data,
        "active_lineage_view",
        "ui",
        issues,
        StringOpts {
            control_safe: true,
            ..StringOpts::default()
        },
        None,
    );
    if let Some(active) = &active_lineage_view {
        if !lineage_views.iter().any(|view| &view.id == active) {
            issues.error(
                "ui.active_lineage_view",
                "must reference an entry in ui.lineage_views",
            );
        }
    }
    UiSettings {
        default_mode,
        bar_color,
        lineage_views,
        active_lineage_view,
    }
}

fn validate_tracked_seed(
    raw: &[String],
    policy: Option<&SessionPolicy>,
    issues: &mut Issues,
) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let example = match policy {
        Some(policy) => format!(
            "{}-26{:0width$}",
            policy.tdoc.family,
            4481,
            width = usize::from(policy.tdoc.serial_digits)
        ),
        None => "S3-264481".to_owned(),
    };
    for (index, value) in raw.iter().enumerate() {
        let canonical = match policy {
            Some(policy) => policy.tdoc.canonicalize(value),
            None => legacy_tdoc_seed(value),
        };
        let Some(canonical) = canonical else {
            issues.error(
                &format!("tracked_seed[{index}]"),
                format!("must be a canonical TDoc like '{example}', got {value:?}"),
            );
            continue;
        };
        if !seen.insert(canonical.clone()) {
            issues.warning(&format!("tracked_seed[{index}]"), "duplicate TDoc ignored");
            continue;
        }
        result.push(canonical);
    }
    result
}

fn legacy_tdoc_seed(value: &str) -> Option<String> {
    let (family, digits) = value.split_once('-')?;
    if !family.eq_ignore_ascii_case("S3")
        || digits.len() != 6
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(format!("S3-{digits}"))
}

fn policy_error_path(error: &PolicyError, policy: Option<&PolicyOverride>) -> &'static str {
    match error {
        PolicyError::InvalidMeetingId(_) => "meeting.id",
        PolicyError::InvalidDisplayTitle(_) => "meeting.title",
        PolicyError::InvalidTag { .. } | PolicyError::NoAcceptedTags => "meeting_tags",
        PolicyError::InvalidSeriesPrefix(_) => "meeting.tdoc_series_prefix",
        PolicyError::InvalidFamily(_)
        | PolicyError::InvalidYearDigits(_)
        | PolicyError::InvalidSerialDigits(_)
        | PolicyError::InvalidSeparators { .. }
        | PolicyError::PrefixFamilyMismatch { .. } => {
            if policy.and_then(|value| value.tdoc.as_ref()).is_some() {
                "policy"
            } else {
                "meeting.tdoc_series_prefix"
            }
        }
        PolicyError::TemplateFamilyMismatch { .. }
        | PolicyError::InvalidAgendaDialect(_)
        | PolicyError::InvalidRemoteBasePath(_)
        | PolicyError::InvalidRemotePath { .. }
        | PolicyError::InvalidOverride(_)
        | PolicyError::InvalidTdocFormat { .. }
        | PolicyError::CrossGroupTdoc { .. }
        | PolicyError::WrongTdocWidth { .. } => "policy",
    }
}

fn validate_object(root: &Map<String, Value>) -> Result<(MeetingConfig, Vec<String>), ConfigError> {
    let mut issues = Issues::new();

    let mut schema_version = 0;
    match root.get("schema_version") {
        None => issues.error("schema_version", "is required"),
        Some(Value::Null) => issues.error("schema_version", "must be an integer"),
        Some(value) => match json_integer(value) {
            None => issues.error("schema_version", "must be an integer"),
            Some(version) => {
                schema_version = version;
                if version != SCHEMA_VERSION {
                    issues.error(
                        "schema_version",
                        format!("unsupported version {version}; expected {SCHEMA_VERSION}"),
                    );
                }
            }
        },
    }

    check_unknown_keys(root, "", ROOT_KEYS, &mut issues);

    let empty = Map::new();
    let meeting_errors_start = issues.errors.len();
    let meeting_data =
        object_field(root, "meeting", "", &mut issues, true, Some(MEETING_KEYS)).unwrap_or(&empty);
    let meeting = validate_meeting(meeting_data, &mut issues);
    let meeting_ok = issues.errors.len() == meeting_errors_start;

    let tags_errors_start = issues.errors.len();
    let tags_present = matches!(root.get("meeting_tags"), Some(value) if !value.is_null());
    let raw_tags = string_list_field(root, "meeting_tags", "", &mut issues, false);
    let tags_ok = issues.errors.len() == tags_errors_start;

    let policy_errors_start = issues.errors.len();
    let policy = validate_policy(root, &mut issues);
    let policy_ok = issues.errors.len() == policy_errors_start;

    let source_errors_start = issues.errors.len();
    let source_data =
        object_field(root, "source", "", &mut issues, true, Some(SOURCE_KEYS)).unwrap_or(&empty);
    let source = validate_source(source_data, &mut issues);
    let _ = source_errors_start;

    let mail = validate_mail(root, &mut issues);
    let raw_mail_sources = string_list_field(root, "mail_sources", "", &mut issues, false);
    let mut mail_sources = Vec::with_capacity(raw_mail_sources.len());
    let mut seen_mail_sources = HashSet::new();
    for (index, name) in raw_mail_sources.into_iter().enumerate() {
        if !crate::mail::sources::is_valid_source_name(&name) {
            issues.error(
                &format!("mail_sources[{index}]"),
                "must be a valid mail source name ([A-Za-z0-9_.-]{1,64}, not reserved)",
            );
        }
        if !seen_mail_sources.insert(name.clone()) {
            issues.error(
                &format!("mail_sources[{index}]"),
                format!("duplicate mail source name {name:?}"),
            );
        }
        mail_sources.push(name);
    }
    let paths = validate_paths(root, &mut issues);
    let poll = validate_poll(root, &mut issues);

    let synthesized = if meeting_ok && tags_ok && policy_ok {
        let tags_arg = if tags_present {
            Some(raw_tags.as_slice())
        } else {
            None
        };
        match SessionPolicy::from_legacy_config(
            &meeting.id,
            &meeting.title,
            tags_arg,
            &meeting.tdoc_series_prefix,
            policy.as_ref(),
        ) {
            Ok(synthesized) => Some(synthesized),
            Err(error) => {
                issues.error(
                    policy_error_path(&error, policy.as_ref()),
                    error.to_string(),
                );
                None
            }
        }
    } else {
        None
    };

    let effective_tags = match &synthesized {
        Some(policy) => policy.identity.accepted_tags.clone(),
        None => {
            if raw_tags.is_empty() {
                if meeting.id.is_empty() {
                    Vec::new()
                } else {
                    vec![meeting.id.clone()]
                }
            } else {
                raw_tags
            }
        }
    };

    let raw_seed = string_list_field(root, "tracked_seed", "", &mut issues, false);
    let tracked_seed = validate_tracked_seed(&raw_seed, synthesized.as_ref(), &mut issues);
    let sync = validate_sync(root, &mut issues);
    let ui = validate_ui(root, &mut issues);

    let config = MeetingConfig {
        schema_version,
        meeting,
        source,
        mail,
        mail_sources,
        paths,
        poll,
        sync,
        tracked_seed,
        ui,
        meeting_tags: effective_tags,
        policy,
    };

    if issues.errors.is_empty() {
        Ok((config, issues.warnings))
    } else {
        Err(ConfigError::new(issues.errors))
    }
}

// ---------------------------------------------------------------------------
// Serialization and redaction
// ---------------------------------------------------------------------------

fn decode_utf8(bytes: &[u8]) -> Result<String, std::string::FromUtf8Error> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8(bytes.to_vec())
}

fn format_json_error(error: &serde_json::Error) -> String {
    let line = error.line();
    let column = error.column();
    let text = error.to_string();
    let message = text
        .split_once(" at line ")
        .map(|(message, _)| message)
        .unwrap_or(text.as_str());
    format!("invalid JSON at line {line}, column {column}: {message}")
}

fn has_literal_password(value: &Value) -> bool {
    value
        .get("source")
        .and_then(Value::as_object)
        .and_then(|source| source.get("password"))
        .is_some_and(|password| !password.is_null())
}

#[cfg(unix)]
fn add_mode_warning(path: &Path, warnings: &mut Vec<String>) {
    use std::os::unix::fs::PermissionsExt;

    if let Ok(metadata) = fs::metadata(path) {
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            warnings.push(format!(
                "{}: contains a literal password but mode is {mode:04o}; restrict it with 'chmod 600'",
                path.display()
            ));
        }
    }
}

#[cfg(not(unix))]
fn add_mode_warning(_path: &Path, _warnings: &mut Vec<String>) {}

fn pretty_json(value: &Value) -> Result<String, ConfigError> {
    let mut text = serde_json::to_string_pretty(value).map_err(|error| {
        ConfigError::single("", format!("cannot serialize configuration: {error}"))
    })?;
    text.push('\n');
    Ok(text)
}

fn redact_json(value: &Value) -> Value {
    let mut redacted = value.clone();
    if let Some(root) = redacted.as_object_mut() {
        if let Some(Value::Object(source)) = root.get_mut("source") {
            source.remove("password");
            source.remove("password_env");
        }
    }
    redacted
}

fn string_array(values: &[String]) -> Value {
    Value::Array(values.iter().cloned().map(Value::String).collect())
}

fn set_optional_string(map: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    match value {
        Some(value) => {
            map.insert(key.to_owned(), Value::String(value.to_owned()));
        }
        None => {
            map.remove(key);
        }
    }
}

fn merge_value_preserving_unknown(existing: Option<&Value>, typed: Value) -> Value {
    match (existing, typed) {
        (Some(Value::Object(old)), Value::Object(new)) => {
            let mut map = old.clone();
            for (key, value) in new {
                let merged = merge_value_preserving_unknown(map.get(&key), value);
                map.insert(key, merged);
            }
            Value::Object(map)
        }
        (_, typed) => typed,
    }
}

fn merge_policy_into_raw(existing: Option<&Value>, policy: &PolicyOverride) -> Value {
    let mut map = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match policy.template {
        Some(template) => {
            map.insert(
                "template".to_owned(),
                Value::String(template.id().to_owned()),
            );
        }
        None => {
            map.remove("template");
        }
    }
    if let Ok(typed) = serde_json::to_value(&policy.tdoc) {
        if policy.tdoc.is_some() {
            let merged = merge_value_preserving_unknown(map.get("tdoc"), typed);
            map.insert("tdoc".to_owned(), merged);
        } else {
            map.remove("tdoc");
        }
    } else {
        map.remove("tdoc");
    }
    if let Ok(typed) = serde_json::to_value(&policy.agenda) {
        if policy.agenda.is_some() {
            let merged = merge_value_preserving_unknown(map.get("agenda"), typed);
            map.insert("agenda".to_owned(), merged);
        } else {
            map.remove("agenda");
        }
    } else {
        map.remove("agenda");
    }
    if let Ok(typed) = serde_json::to_value(&policy.remote) {
        if policy.remote.is_some() {
            let merged = merge_value_preserving_unknown(map.get("remote"), typed);
            map.insert("remote".to_owned(), merged);
        } else {
            map.remove("remote");
        }
    } else {
        map.remove("remote");
    }
    Value::Object(map)
}

fn merge_lineage_views(existing: Option<&Value>, views: &[LineageView]) -> Value {
    let existing_items: &[Value] = existing
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut merged_views = Vec::with_capacity(views.len());
    for view in views {
        let old_view = existing_items
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(view.id.as_str()));
        let mut object = old_view
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        object.insert("id".to_owned(), Value::String(view.id.clone()));
        object.insert("label".to_owned(), Value::String(view.label.clone()));
        let mut filters = object
            .get("filters")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        filters.insert("agenda".to_owned(), string_array(&view.filters.agenda));
        filters.insert("type".to_owned(), string_array(&view.filters.r#type));
        filters.insert("state".to_owned(), string_array(&view.filters.state));
        filters.insert("source".to_owned(), string_array(&view.filters.source));
        filters.insert("tracked".to_owned(), Value::Bool(view.filters.tracked));
        filters.insert(
            "include_ephemeral".to_owned(),
            Value::Bool(view.filters.include_ephemeral),
        );
        filters.insert(
            "hide_withdrawn".to_owned(),
            Value::Bool(view.filters.hide_withdrawn),
        );
        filters.insert(
            "hide_not_treated".to_owned(),
            Value::Bool(view.filters.hide_not_treated),
        );
        filters.insert(
            "hide_unknown".to_owned(),
            Value::Bool(view.filters.hide_unknown),
        );
        filters.insert(
            "show_hidden".to_owned(),
            Value::Bool(view.filters.show_hidden),
        );
        object.insert("filters".to_owned(), Value::Object(filters));
        merged_views.push(Value::Object(object));
    }
    Value::Array(merged_views)
}

fn merge_config_into_raw(raw: &Value, config: &MeetingConfig) -> Value {
    let mut root = raw.as_object().cloned().unwrap_or_default();
    root.insert(
        "schema_version".to_owned(),
        Value::Number(config.schema_version.into()),
    );

    let mut meeting = root
        .get("meeting")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    meeting.insert("id".to_owned(), Value::String(config.meeting.id.clone()));
    meeting.insert(
        "title".to_owned(),
        Value::String(config.meeting.title.clone()),
    );
    meeting.insert(
        "timezone".to_owned(),
        Value::String(config.meeting.timezone.clone()),
    );
    meeting.insert("days".to_owned(), string_array(&config.meeting.days));
    let mut hours = meeting
        .get("hours")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    hours.insert(
        "start".to_owned(),
        Value::String(config.meeting.hours.start.clone()),
    );
    hours.insert(
        "end".to_owned(),
        Value::String(config.meeting.hours.end.clone()),
    );
    meeting.insert("hours".to_owned(), Value::Object(hours));
    meeting.insert(
        "tdoc_series_prefix".to_owned(),
        Value::String(config.meeting.tdoc_series_prefix.clone()),
    );
    root.insert("meeting".to_owned(), Value::Object(meeting));

    root.insert(
        "meeting_tags".to_owned(),
        string_array(&config.meeting_tags),
    );

    let mut source = root
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    source.insert("kind".to_owned(), Value::String(config.source.kind.clone()));
    source.insert(
        "protocol".to_owned(),
        Value::String(config.source.protocol.clone()),
    );
    source.insert("host".to_owned(), Value::String(config.source.host.clone()));
    match config.source.port {
        Some(port) => {
            source.insert("port".to_owned(), Value::Number(i64::from(port).into()));
        }
        None => {
            source.remove("port");
        }
    }
    source.insert(
        "base_path".to_owned(),
        Value::String(config.source.base_path.clone()),
    );
    set_optional_string(&mut source, "username", config.source.username.as_deref());
    set_optional_string(&mut source, "password", config.source.password.as_deref());
    set_optional_string(
        &mut source,
        "password_env",
        config.source.password_env.as_deref(),
    );
    source.insert("tls".to_owned(), Value::String(config.source.tls.clone()));
    root.insert("source".to_owned(), Value::Object(source));

    match &config.mail {
        Some(mail) => {
            let mut object = root
                .get("mail")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            object.insert("kind".to_owned(), Value::String(mail.kind.clone()));
            set_optional_string(&mut object, "path", mail.path.as_deref());
            set_optional_string(&mut object, "eml_dir", mail.eml_dir.as_deref());
            root.insert("mail".to_owned(), Value::Object(object));
        }
        None => {
            root.remove("mail");
        }
    }

    if config.mail_sources.is_empty() {
        // Preserve legacy files that omit `mail_sources`, but normalize an
        // explicitly present (possibly malformed) value to an empty array.
        if root.contains_key("mail_sources") {
            root.insert("mail_sources".to_owned(), Value::Array(Vec::new()));
        }
    } else {
        root.insert(
            "mail_sources".to_owned(),
            string_array(&config.mail_sources),
        );
    }

    let mut paths = root
        .get("paths")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    paths.insert(
        "drafts".to_owned(),
        Value::String(config.paths.drafts.clone()),
    );
    paths.insert(
        "inbox".to_owned(),
        Value::String(config.paths.inbox.clone()),
    );
    paths.insert(
        "agenda_glob".to_owned(),
        Value::String(config.paths.agenda_glob.clone()),
    );
    paths.insert(
        "excel".to_owned(),
        Value::String(config.paths.excel.clone()),
    );
    root.insert("paths".to_owned(), Value::Object(paths));

    let mut poll = root
        .get("poll")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    poll.insert("auto_sync".to_owned(), Value::Bool(config.poll.auto_sync));
    poll.insert(
        "meeting_interval_s".to_owned(),
        Value::Number(config.poll.meeting_interval_s.into()),
    );
    poll.insert(
        "idle_interval_s".to_owned(),
        Value::Number(config.poll.idle_interval_s.into()),
    );
    poll.insert(
        "mail_interval_s".to_owned(),
        Value::Number(config.poll.mail_interval_s.into()),
    );
    poll.insert(
        "backoff_max_s".to_owned(),
        Value::Number(config.poll.backoff_max_s.into()),
    );
    poll.insert("jitter".to_owned(), Value::from(config.poll.jitter));
    root.insert("poll".to_owned(), Value::Object(poll));

    let mut sync = root
        .get("sync")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    sync.insert(
        "lazy_drafts".to_owned(),
        Value::Bool(config.sync.lazy_drafts),
    );
    root.insert("sync".to_owned(), Value::Object(sync));

    root.insert(
        "tracked_seed".to_owned(),
        string_array(&config.tracked_seed),
    );

    let mut ui = root
        .get("ui")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    ui.insert(
        "default_mode".to_owned(),
        Value::String(config.ui.default_mode.clone()),
    );
    ui.insert(
        "bar_color".to_owned(),
        Value::String(config.ui.bar_color.clone()),
    );
    let existing_views = ui.get("lineage_views").cloned();
    ui.insert(
        "lineage_views".to_owned(),
        merge_lineage_views(existing_views.as_ref(), &config.ui.lineage_views),
    );
    set_optional_string(
        &mut ui,
        "active_lineage_view",
        config.ui.active_lineage_view.as_deref(),
    );
    root.insert("ui".to_owned(), Value::Object(ui));

    root.remove("policy_template");
    match &config.policy {
        Some(policy) => {
            let existing = root.get("policy").cloned();
            root.insert(
                "policy".to_owned(),
                merge_policy_into_raw(existing.as_ref(), policy),
            );
        }
        None => {
            root.remove("policy");
        }
    }

    Value::Object(root)
}

/// Merge a validated typed configuration into an existing raw document,
/// preserving unknown keys and unrelated fields.
pub fn merge_config_json(raw: &Value, config: &MeetingConfig) -> Value {
    merge_config_into_raw(raw, config)
}
