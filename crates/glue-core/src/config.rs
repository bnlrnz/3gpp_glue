//! Configuration schema and validation for all Glue roles.
//!
//! One schema is shared by every role; each process loads one generated or
//! hand-written TOML file. Fields that belong to a different role's section are
//! rejected during validation, and unknown TOML fields are rejected at parse
//! time so typos cannot silently fall back to defaults.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer};
use thiserror::Error;

/// The process role a configuration file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Hub,
    Specs,
    Scas,
    Stats,
    Sa3,
    MeetingsSupervisor,
    Session,
}

impl Role {
    /// All roles in display/CLI order.
    pub const ALL: [Role; 7] = [
        Role::Hub,
        Role::Specs,
        Role::Scas,
        Role::Stats,
        Role::Sa3,
        Role::MeetingsSupervisor,
        Role::Session,
    ];

    /// Stable kebab-case identifier used in configs, CLI flags and health JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::Hub => "hub",
            Role::Specs => "specs",
            Role::Scas => "scas",
            Role::Stats => "stats",
            Role::Sa3 => "sa3",
            Role::MeetingsSupervisor => "meetings-supervisor",
            Role::Session => "session",
        }
    }

    /// Roles with a public HTTP surface that needs the operator credential.
    pub const fn requires_operator_auth(self) -> bool {
        matches!(self, Role::Hub | Role::Specs | Role::Scas | Role::Sa3)
    }

    /// Roles that must configure a public listener.
    pub const fn requires_public_listener(self) -> bool {
        matches!(self, Role::Hub | Role::Specs | Role::Scas | Role::Sa3)
    }

    /// Roles for which a public listener is permitted at all. Stats is internal
    /// only; Mirko sessions sit behind the supervisor gateway.
    pub const fn allows_public_listener(self) -> bool {
        !matches!(self, Role::Stats | Role::Session)
    }

    /// Name of the role-specific section allowed in this role's config file.
    pub const fn section_name(self) -> &'static str {
        match self {
            Role::Hub => "hub",
            Role::Specs => "specs",
            Role::Scas => "scas",
            Role::Stats => "stats",
            Role::Sa3 => "sa3",
            Role::MeetingsSupervisor | Role::Session => "meetings",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = ConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "hub" => Ok(Role::Hub),
            "specs" => Ok(Role::Specs),
            "scas" => Ok(Role::Scas),
            "stats" => Ok(Role::Stats),
            "sa3" => Ok(Role::Sa3),
            "meetings-supervisor" => Ok(Role::MeetingsSupervisor),
            "session" => Ok(Role::Session),
            other => Err(ConfigError::UnknownRole(other.to_owned())),
        }
    }
}

/// A single field validation problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldIssue {
    pub field: String,
    pub message: String,
}

impl FieldIssue {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for FieldIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// A collection of field issues produced by config validation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationErrors {
    issues: Vec<FieldIssue>,
}

impl ValidationErrors {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, field: impl Into<String>, message: impl Into<String>) {
        self.issues.push(FieldIssue::new(field, message));
    }

    pub fn is_empty(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn issues(&self) -> &[FieldIssue] {
        &self.issues
    }

    pub fn into_issues(self) -> Vec<FieldIssue> {
        self.issues
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, issue) in self.issues.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{issue}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

/// Configuration loading, parsing and validation errors.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read configuration file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse configuration TOML: {source}")]
    Parse {
        #[from]
        source: toml::de::Error,
    },

    #[error("configuration validation failed: {0}")]
    Validation(#[from] ValidationErrors),

    #[error(
        "unknown role {0:?}; expected one of: hub, specs, scas, stats, sa3, meetings-supervisor, session"
    )]
    UnknownRole(String),

    #[error("invalid secret reference: {0}")]
    InvalidSecretRef(String),

    #[error("failed to resolve secret {reference}: {message}")]
    Secret { reference: String, message: String },
}

impl ConfigError {
    /// Returns the individual field issues when this is a validation error.
    pub fn issues(&self) -> Option<&[FieldIssue]> {
        match self {
            ConfigError::Validation(errors) => Some(errors.issues()),
            _ => None,
        }
    }
}

/// A reference to a secret stored in an environment variable or a file.
///
/// TOML form (inline or table):
///
/// ```toml
/// operator_credential = { env = "GLUE_OPERATOR_TOKEN" }
/// # or
/// operator_credential = { file = "/run/secrets/glue-operator-token" }
/// ```
///
/// Inline plaintext credentials are not accepted. `Debug`/`Display` only show
/// the reference, never the resolved value.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretRef {
    Env { env: String },
    File { file: PathBuf },
}

impl SecretRef {
    /// Redacted reference description safe for logs and error messages.
    pub fn reference(&self) -> String {
        match self {
            SecretRef::Env { env } => format!("env:{env}"),
            SecretRef::File { file } => format!("file:{}", file.display()),
        }
    }

    /// Validates the reference itself (not the secret contents).
    pub fn validate(&self) -> Result<(), String> {
        match self {
            SecretRef::Env { env } => {
                if env.trim().is_empty() {
                    return Err("environment variable name must not be empty".to_owned());
                }
                if env
                    .chars()
                    .any(|ch| ch == '=' || ch == '\0' || ch.is_whitespace())
                {
                    return Err(format!(
                        "invalid environment variable name {env:?}: must not contain whitespace, `=` or NUL"
                    ));
                }
                Ok(())
            }
            SecretRef::File { file } => absolute_path_problem(file)
                .map(|problem| format!("secret file path {problem}"))
                .map_or(Ok(()), Err),
        }
    }

    /// Resolves the secret value, stripping trailing CR/LF line endings.
    pub fn resolve(&self) -> Result<String, ConfigError> {
        self.validate()
            .map_err(|message| ConfigError::InvalidSecretRef(format!("{self}: {message}")))?;

        let raw = match self {
            SecretRef::Env { env } => std::env::var(env).map_err(|source| ConfigError::Secret {
                reference: self.reference(),
                message: format!("environment variable {env:?}: {source}"),
            })?,
            SecretRef::File { file } => {
                std::fs::read_to_string(file).map_err(|source| ConfigError::Secret {
                    reference: self.reference(),
                    message: format!("failed to read {}: {source}", file.display()),
                })?
            }
        };

        let value = raw.trim_end_matches(['\r', '\n']).to_owned();
        if value.is_empty() {
            return Err(ConfigError::Secret {
                reference: self.reference(),
                message: "resolved secret is empty".to_owned(),
            });
        }
        Ok(value)
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reference())
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretRef({self})")
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Repr {
            #[serde(default)]
            env: Option<String>,
            #[serde(default)]
            file: Option<PathBuf>,
        }

        let repr = Repr::deserialize(deserializer)?;
        match (repr.env, repr.file) {
            (Some(env), None) => Ok(SecretRef::Env { env }),
            (None, Some(file)) => Ok(SecretRef::File { file }),
            (Some(_), Some(_)) => Err(D::Error::custom(
                "secret reference must set exactly one of `env` or `file`",
            )),
            (None, None) => Err(D::Error::custom(
                "secret reference must set one of `env` or `file`",
            )),
        }
    }
}

/// A public listener address: a Unix socket path or a loopback TCP address.
///
/// TOML strings accept `unix:/abs/path.sock`, a bare absolute path, a
/// `host:port` pair, or a bracketed IPv6 `[::1]:port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerSpec {
    Unix(PathBuf),
    Tcp { host: String, port: u16 },
}

impl ListenerSpec {
    /// Parses a listener spec string. Semantic checks such as loopback
    /// restriction and absolute Unix paths are reported by config validation.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let value = raw.trim();
        if value.is_empty() {
            return Err("listener address must not be empty".to_owned());
        }
        if let Some(path) = value.strip_prefix("unix:") {
            if path.is_empty() {
                return Err("unix listener path must not be empty".to_owned());
            }
            return Ok(ListenerSpec::Unix(PathBuf::from(path)));
        }
        if value.starts_with('/') {
            return Ok(ListenerSpec::Unix(PathBuf::from(value)));
        }

        if let Some(rest) = value.strip_prefix('[') {
            let Some((host, after)) = rest.split_once(']') else {
                return Err(format!(
                    "invalid IPv6 listener address {raw:?}: missing closing `]`"
                ));
            };
            let Some(port_text) = after.strip_prefix(':') else {
                return Err(format!(
                    "invalid IPv6 listener address {raw:?}: expected `[addr]:port`"
                ));
            };
            host.parse::<Ipv6Addr>().map_err(|_| {
                format!("invalid IPv6 listener address {raw:?}: {host:?} is not an IPv6 address")
            })?;
            let port = parse_port(port_text)?;
            return Ok(ListenerSpec::Tcp {
                host: host.to_owned(),
                port,
            });
        }

        let Some((host, port_text)) = value.rsplit_once(':') else {
            return Err(format!(
                "invalid listener address {raw:?}: expected `unix:/path`, an absolute Unix path, or `host:port`"
            ));
        };
        if host.is_empty() {
            return Err(format!(
                "invalid listener address {raw:?}: host must not be empty"
            ));
        }
        if host.contains(':') {
            return Err(format!(
                "invalid listener address {raw:?}: IPv6 hosts must be bracketed as `[addr]:port`"
            ));
        }
        let port = parse_port(port_text)?;
        Ok(ListenerSpec::Tcp {
            host: host.to_owned(),
            port,
        })
    }

    /// Returns the Unix socket path when this is a Unix listener.
    pub fn unix_path(&self) -> Option<&Path> {
        match self {
            ListenerSpec::Unix(path) => Some(path),
            ListenerSpec::Tcp { .. } => None,
        }
    }

    fn validate(&self, field: &str, issues: &mut ValidationErrors) {
        match self {
            ListenerSpec::Unix(path) => validate_absolute_path(field, path, issues),
            ListenerSpec::Tcp { host, port } => {
                if *port == 0 {
                    issues.push(field, "TCP listener port must not be zero");
                }
                if !is_loopback_host(host) {
                    issues.push(
                        field,
                        format!(
                            "TCP listener host {host:?} must be a loopback address or `localhost`"
                        ),
                    );
                }
            }
        }
    }
}

impl fmt::Display for ListenerSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListenerSpec::Unix(path) => write!(f, "unix:{}", path.display()),
            ListenerSpec::Tcp { host, port } if host.contains(':') => {
                write!(f, "[{host}]:{port}")
            }
            ListenerSpec::Tcp { host, port } => write!(f, "{host}:{port}"),
        }
    }
}

impl<'de> Deserialize<'de> for ListenerSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        ListenerSpec::parse(&raw).map_err(D::Error::custom)
    }
}

fn parse_port(text: &str) -> Result<u16, String> {
    let port: u16 = text
        .parse()
        .map_err(|_| format!("invalid listener port {text:?}"))?;
    if port == 0 {
        return Err("listener port must not be zero".to_owned());
    }
    Ok(port)
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Operator authentication configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// Secret reference for the single operator credential. Inline plaintext
    /// secrets are not accepted.
    pub operator_credential: SecretRef,
    /// Marks the session cookie `Secure`. Defaults to `true`.
    #[serde(default = "default_true")]
    pub secure_cookie: bool,
    /// Session cookie name. Defaults to `glue_session`.
    #[serde(default = "default_cookie_name")]
    pub cookie_name: String,
}

impl AuthConfig {
    fn validate(&self, issues: &mut ValidationErrors) {
        if let Err(message) = self.operator_credential.validate() {
            issues.push("auth.operator_credential", message);
        }
        if !is_valid_cookie_name(&self.cookie_name) {
            issues.push(
                "auth.cookie_name",
                "cookie name must be non-empty and contain only RFC 6265 token characters",
            );
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_cookie_name() -> String {
    "glue_session".to_owned()
}

fn is_valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// ISO date/datetime bound for a Hub meeting window.
///
/// Supported forms:
/// - `YYYY-MM-DD` — local calendar date (an end date covers the whole day when
///   `end_day_inclusive` is true)
/// - `YYYY-MM-DDTHH:MM[:SS[.sss]]` — local datetime without offset
/// - RFC 3339 datetime with `Z` or a numeric offset
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowTime {
    Date(NaiveDate),
    LocalDateTime(NaiveDateTime),
    OffsetDateTime(DateTime<FixedOffset>),
}

impl WindowTime {
    /// Parses an ISO date, local datetime or offset datetime.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let value = raw.trim();
        if value.is_empty() {
            return Err("meeting window time must not be empty".to_owned());
        }
        if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
            return Ok(WindowTime::Date(date));
        }
        if let Ok(datetime) = DateTime::parse_from_rfc3339(value) {
            return Ok(WindowTime::OffsetDateTime(datetime));
        }
        if let Ok(datetime) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M"))
        {
            return Ok(WindowTime::LocalDateTime(datetime));
        }
        Err(format!(
            "invalid meeting window time {raw:?}: expected ISO-8601 date, local datetime, or RFC 3339 datetime with offset"
        ))
    }
}

impl fmt::Display for WindowTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WindowTime::Date(date) => write!(f, "{}", date.format("%Y-%m-%d")),
            WindowTime::LocalDateTime(datetime) => {
                write!(f, "{}", datetime.format("%Y-%m-%dT%H:%M:%S%.f"))
            }
            WindowTime::OffsetDateTime(datetime) => write!(f, "{}", datetime.to_rfc3339()),
        }
    }
}

impl<'de> Deserialize<'de> for WindowTime {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        WindowTime::parse(&raw).map_err(D::Error::custom)
    }
}

/// An inclusive display window for the Hub overview banner.
///
/// When `end_day_inclusive` is true (the default) an end bound given as a date
/// covers that entire calendar day, so a one-day window has equal `start` and
/// `end` dates. Datetime bounds are compared as local wall time unless both
/// carry offsets, in which case they are compared as instants. Mixing an
/// offset-aware bound with a local/date bound in one window is rejected as
/// ambiguous.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingWindow {
    /// Non-empty label shown in the Hub overview.
    pub label: String,
    /// Inclusive start date or datetime.
    pub start: WindowTime,
    /// End date or datetime.
    pub end: WindowTime,
    /// Whether an end date covers the whole end calendar day. Defaults to true.
    #[serde(default = "default_true")]
    pub end_day_inclusive: bool,
}

impl MeetingWindow {
    /// Validates this window and returns a message when it is invalid.
    pub fn validate(&self) -> Result<(), String> {
        if self.label.trim().is_empty() {
            return Err("meeting window label must not be empty".to_owned());
        }
        validate_window_range(&self.start, &self.end, self.end_day_inclusive)
    }
}

fn validate_window_range(
    start: &WindowTime,
    end: &WindowTime,
    end_day_inclusive: bool,
) -> Result<(), String> {
    let end_of_day = || {
        NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999)
            .expect("23:59:59.999999999 is a valid time")
    };
    let start_of_day = || NaiveTime::from_hms_opt(0, 0, 0).expect("00:00:00 is a valid time");

    match (start, end) {
        (WindowTime::Date(start_date), WindowTime::Date(end_date)) => {
            let start_dt = start_date.and_time(start_of_day());
            let end_dt = end_date.and_time(if end_day_inclusive {
                end_of_day()
            } else {
                start_of_day()
            });
            if start_dt > end_dt {
                return Err(
                    "meeting window start must not be after its inclusive end date".to_owned(),
                );
            }
        }
        (WindowTime::LocalDateTime(start_dt), WindowTime::LocalDateTime(end_dt)) => {
            if start_dt > end_dt {
                return Err("meeting window start must not be after its end".to_owned());
            }
        }
        (WindowTime::OffsetDateTime(start_dt), WindowTime::OffsetDateTime(end_dt)) => {
            if start_dt > end_dt {
                return Err("meeting window start must not be after its end".to_owned());
            }
        }
        (WindowTime::Date(start_date), WindowTime::LocalDateTime(end_dt)) => {
            let start_dt = start_date.and_time(start_of_day());
            if start_dt > *end_dt {
                return Err("meeting window start must not be after its end".to_owned());
            }
        }
        (WindowTime::LocalDateTime(start_dt), WindowTime::Date(end_date)) => {
            let end_dt = end_date.and_time(if end_day_inclusive {
                end_of_day()
            } else {
                start_of_day()
            });
            if *start_dt > end_dt {
                return Err(
                    "meeting window start must not be after its inclusive end date".to_owned(),
                );
            }
        }
        (WindowTime::OffsetDateTime(_), _) | (_, WindowTime::OffsetDateTime(_)) => {
            return Err(
                "meeting window cannot mix an offset-aware datetime with a local/date bound"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// Hub-specific configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubConfig {
    /// Optional meeting windows shown on the Hub overview. Empty by default.
    #[serde(default)]
    pub meeting_windows: Vec<MeetingWindow>,
    /// Internal peer sockets to aggregate events from, keyed by source name.
    ///
    /// Peer names are role/source identifiers (ASCII letters, digits, `-` or
    /// `_`; `hub` is reserved for the local Hub log). Values are absolute Unix
    /// socket paths for each peer's internal listener.
    #[serde(default)]
    pub peers: BTreeMap<String, PathBuf>,
    /// Optional public base URL (or local path prefix) of the SCAS Browser.
    ///
    /// When set, the Hub AIS report page links refinement rows and chapter-2
    /// report entries to SCAS compare/test pages under this base. Accepted
    /// forms are absolute `http://`/`https://` URLs or an absolute path prefix
    /// starting with a single `/`. Omitted by default, in which case the page
    /// shows plain document ids and no SCAS links.
    #[serde(default)]
    pub scas_public_url: Option<String>,
    /// Optional public base URL (or local path prefix) of the Mirko meetings
    /// gateway, used to build Hub share links.
    ///
    /// Accepted forms are absolute `http://`/`https://` URLs or an absolute
    /// path prefix starting with a single `/`, with the same rules as
    /// `scas_public_url`. Omitted by default, in which case the Hub only shows
    /// session-local links or paths.
    #[serde(default)]
    pub mirko_public_url: Option<String>,
}

impl HubConfig {
    /// Configured internal Unix socket path of the Mirko supervisor peer, if
    /// `[hub] peers.supervisor` is set.
    pub fn supervisor_socket(&self) -> Option<&PathBuf> {
        self.peers.get("supervisor")
    }
}

/// Specs role paths. Omitted fields use the role's canonical `state_dir`
/// layout; paths here are optional overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecsConfig {
    #[serde(default)]
    pub archive_dir: Option<PathBuf>,
    #[serde(default)]
    pub catalog_path: Option<PathBuf>,
}

/// SCAS role paths. Omitted fields use the role's canonical `state_dir` layout;
/// paths here are optional overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScasConfig {
    #[serde(default)]
    pub archive_dir: Option<PathBuf>,
    #[serde(default)]
    pub database_path: Option<PathBuf>,
    #[serde(default)]
    pub reports_dir: Option<PathBuf>,
}

/// Stats role paths. Omitted fields use the role's canonical `state_dir`
/// layout; paths here are optional overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatsConfig {
    #[serde(default)]
    pub snapshots_dir: Option<PathBuf>,
    #[serde(default)]
    pub database_path: Option<PathBuf>,
    #[serde(default)]
    pub artifacts_dir: Option<PathBuf>,
}

/// SA3 role paths and archive/client settings. Omitted fields use the role's
/// canonical `state_dir` layout and the legacy SA3 defaults; paths and client
/// values here are optional overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sa3Config {
    #[serde(default)]
    pub workbooks_dir: Option<PathBuf>,
    #[serde(default)]
    pub downloads_dir: Option<PathBuf>,
    /// Remote FTP host (defaults to `ftp.3gpp.org`).
    #[serde(default)]
    pub ftp_server: Option<String>,
    /// Remote FTP port (defaults to 21).
    #[serde(default)]
    pub ftp_port: Option<u16>,
    /// Remote meeting base path (defaults to `/tsg_sa/WG3_Security`).
    #[serde(default)]
    pub base_path: Option<String>,
    /// Remote sync base path (defaults to `/Meetings_3GPP_SYNC/SA3`).
    #[serde(default)]
    pub sync_path: Option<String>,
    /// Company used for own/other contribution tables (defaults to `BSI`).
    #[serde(default)]
    pub my_company: Option<String>,
    /// Network timeout in seconds (defaults to 30; must be greater than zero).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Maximum session id length in bytes.
pub const MAX_SESSION_ID_BYTES: usize = 256;
/// Maximum public session slug length in bytes.
pub const MAX_SESSION_SLUG_BYTES: usize = 128;
/// Maximum stored credential hash length in bytes.
pub const MAX_CREDENTIAL_HASH_BYTES: usize = 512;

/// Default supervisor session limit when `meetings.max_sessions` is omitted.
pub const DEFAULT_MAX_SESSIONS: usize = 32;
/// Default restart backoff base in seconds.
pub const DEFAULT_RESTART_BACKOFF_BASE_SECS: u64 = 2;
/// Default restart backoff ceiling in seconds.
pub const DEFAULT_RESTART_BACKOFF_MAX_SECS: u64 = 300;
/// Default restart attempt limit per session before failing visibly.
pub const DEFAULT_MAX_RESTART_ATTEMPTS: u32 = 8;
/// Default supervisor health check interval in seconds.
pub const DEFAULT_HEALTH_CHECK_INTERVAL_SECS: u64 = 10;
/// Default central mail source scan interval in seconds.
pub const DEFAULT_MAIL_SCAN_INTERVAL_SECS: u64 = 300;
/// Default public gateway request body limit in bytes (1 MiB).
pub const DEFAULT_GATEWAY_MAX_REQUEST_BYTES: u64 = 1024 * 1024;

/// Meetings supervisor and session settings. Omitted fields use the role's
/// canonical `state_dir` layout, the documented supervisor defaults above, or
/// no optional session runtime values. Paths here are role state paths (not
/// portable `meeting.json` fields); portable meeting folders never store
/// absolute host paths. Use [`MeetingsPaths::from_config`] to resolve paths.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingsConfig {
    #[serde(default)]
    pub sessions_dir: Option<PathBuf>,
    #[serde(default)]
    pub mail_store_dir: Option<PathBuf>,
    #[serde(default)]
    pub registry_path: Option<PathBuf>,
    /// Session trash/archive directory (defaults to `<state_dir>/trash`).
    #[serde(default)]
    pub trash_dir: Option<PathBuf>,
    /// Supervisor and session logs directory (defaults to `<state_dir>/logs`).
    #[serde(default)]
    pub logs_dir: Option<PathBuf>,
    /// Supervisor cross-process locks directory (defaults to `<state_dir>/locks`).
    #[serde(default)]
    pub locks_dir: Option<PathBuf>,
    /// Maximum registered sessions (defaults to 32; must be greater than 0).
    #[serde(default)]
    pub max_sessions: Option<usize>,
    /// Initial restart backoff delay in seconds (defaults to 2; > 0).
    #[serde(default)]
    pub restart_backoff_base_secs: Option<u64>,
    /// Restart backoff ceiling in seconds (defaults to 300; >= effective base).
    #[serde(default)]
    pub restart_backoff_max_secs: Option<u64>,
    /// Restart attempts per session before reporting a failed state (defaults to 8; > 0).
    #[serde(default)]
    pub max_restart_attempts: Option<u32>,
    /// Supervisor health check interval in seconds (defaults to 10; > 0).
    #[serde(default)]
    pub health_check_interval_secs: Option<u64>,
    /// Central mail scan interval in seconds (defaults to 300; > 0).
    #[serde(default)]
    pub mail_scan_interval_secs: Option<u64>,
    /// Public gateway request body limit in bytes (defaults to 1 MiB; > 0).
    #[serde(default)]
    pub gateway_max_request_bytes: Option<u64>,
    /// Session identity passed to a spawned Mirko session (`[A-Za-z0-9_#-]`,
    /// 1..=256 bytes).
    #[serde(default)]
    pub session_id: Option<String>,
    /// Public session slug (`[A-Za-z0-9_-]`, 1..=128 bytes).
    #[serde(default)]
    pub session_slug: Option<String>,
    /// Public gateway path prefix for the session (`/<slug>`, one safe segment).
    #[serde(default)]
    pub session_prefix: Option<String>,
    /// Stored credential hash for a session (non-empty, at most 512 bytes, no
    /// whitespace/control). The hash format is validated by the session auth
    /// layer; this value is never logged or exposed in `Debug` output.
    #[serde(default)]
    pub credential_hash: Option<String>,
    /// Absolute internal Unix socket path of the supervisor.
    #[serde(default)]
    pub supervisor_socket: Option<PathBuf>,
    /// Optional absolute Unix socket path for supervisor-mediated central mail.
    #[serde(default)]
    pub supervisor_mail_socket: Option<PathBuf>,
}

impl fmt::Debug for MeetingsConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MeetingsConfig")
            .field("sessions_dir", &self.sessions_dir)
            .field("mail_store_dir", &self.mail_store_dir)
            .field("registry_path", &self.registry_path)
            .field("trash_dir", &self.trash_dir)
            .field("logs_dir", &self.logs_dir)
            .field("locks_dir", &self.locks_dir)
            .field("max_sessions", &self.max_sessions)
            .field("restart_backoff_base_secs", &self.restart_backoff_base_secs)
            .field("restart_backoff_max_secs", &self.restart_backoff_max_secs)
            .field("max_restart_attempts", &self.max_restart_attempts)
            .field(
                "health_check_interval_secs",
                &self.health_check_interval_secs,
            )
            .field("mail_scan_interval_secs", &self.mail_scan_interval_secs)
            .field("gateway_max_request_bytes", &self.gateway_max_request_bytes)
            .field("session_id", &self.session_id)
            .field("session_slug", &self.session_slug)
            .field("session_prefix", &self.session_prefix)
            .field(
                "credential_hash",
                &self.credential_hash.as_ref().map(|_| "<redacted>"),
            )
            .field("supervisor_socket", &self.supervisor_socket)
            .field("supervisor_mail_socket", &self.supervisor_mail_socket)
            .finish()
    }
}

impl MeetingsConfig {
    /// Resolves canonical paths for these overrides under `state_dir`.
    pub fn resolve_paths(&self, state_dir: &Path) -> MeetingsPaths {
        MeetingsPaths {
            state_dir: state_dir.to_path_buf(),
            sessions_dir: self
                .sessions_dir
                .clone()
                .unwrap_or_else(|| state_dir.join("sessions")),
            mail_store_dir: self
                .mail_store_dir
                .clone()
                .unwrap_or_else(|| state_dir.join("mail")),
            registry_path: self
                .registry_path
                .clone()
                .unwrap_or_else(|| state_dir.join("registry.sqlite")),
            trash_dir: self
                .trash_dir
                .clone()
                .unwrap_or_else(|| state_dir.join("trash")),
            logs_dir: self
                .logs_dir
                .clone()
                .unwrap_or_else(|| state_dir.join("logs")),
            locks_dir: self
                .locks_dir
                .clone()
                .unwrap_or_else(|| state_dir.join("locks")),
        }
    }
}

/// Canonical resolved paths for the Meetings supervisor and session roles.
///
/// Defaults under [`Config::state_dir`]:
/// - `sessions_dir`: `<state_dir>/sessions`
/// - `mail_store_dir`: `<state_dir>/mail`
/// - `registry_path`: `<state_dir>/registry.sqlite`
/// - `trash_dir`: `<state_dir>/trash`
/// - `logs_dir`: `<state_dir>/logs`
/// - `locks_dir`: `<state_dir>/locks`
///
/// Explicit `[meetings]` path fields override individual defaults. These are
/// role state paths; portable meeting folders never store absolute host paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingsPaths {
    pub state_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub mail_store_dir: PathBuf,
    pub registry_path: PathBuf,
    pub trash_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub locks_dir: PathBuf,
}

impl MeetingsPaths {
    /// Resolves canonical defaults plus explicit `[meetings]` TOML overrides.
    pub fn from_config(config: &Config) -> Self {
        match config.meetings.as_ref() {
            Some(meetings) => meetings.resolve_paths(&config.state_dir),
            None => Self::from_state_dir(&config.state_dir),
        }
    }

    /// Resolves canonical defaults without any `[meetings]` overrides.
    pub fn from_state_dir(state_dir: &Path) -> Self {
        MeetingsConfig::default().resolve_paths(state_dir)
    }
}

/// The single configuration schema loaded by every Glue role process.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Role this configuration file is for.
    pub role: Role,
    /// Role-owned state directory (absolute).
    pub state_dir: PathBuf,
    /// Optional public listener. Required for public roles and disallowed for
    /// internal-only roles (Stats and Mirko sessions).
    #[serde(default)]
    pub public_listener: Option<ListenerSpec>,
    /// Internal Unix socket listener (absolute path, required).
    pub internal_listener: PathBuf,
    /// Operator credential and cookie settings. Required for public operator
    /// roles (Hub, Specs, SCAS, SA3).
    #[serde(default)]
    pub auth: Option<AuthConfig>,
    #[serde(default)]
    pub hub: Option<HubConfig>,
    #[serde(default)]
    pub specs: Option<SpecsConfig>,
    #[serde(default)]
    pub scas: Option<ScasConfig>,
    #[serde(default)]
    pub stats: Option<StatsConfig>,
    #[serde(default)]
    pub sa3: Option<Sa3Config>,
    #[serde(default)]
    pub meetings: Option<MeetingsConfig>,
}

/// Alternate name for [`Config`].
pub type AppConfig = Config;

impl Config {
    /// Loads, parses and validates a TOML configuration file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&contents)
    }

    /// Parses and validates a TOML configuration string.
    pub fn from_toml_str(contents: &str) -> Result<Self, ConfigError> {
        let config: Config = toml::from_str(contents)?;
        config.validate()?;
        Ok(config)
    }

    /// Validates semantic constraints, reporting all field issues at once.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut issues = ValidationErrors::new();
        self.collect_issues(&mut issues);
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Validation(issues))
        }
    }

    fn collect_issues(&self, issues: &mut ValidationErrors) {
        validate_absolute_path("state_dir", &self.state_dir, issues);
        validate_absolute_path("internal_listener", &self.internal_listener, issues);

        match (&self.public_listener, self.role) {
            (Some(listener), role) => {
                if !role.allows_public_listener() {
                    issues.push(
                        "public_listener",
                        format!("role `{role}` must not configure a public listener"),
                    );
                }
                listener.validate("public_listener", issues);
            }
            (None, role) if role.requires_public_listener() => {
                issues.push(
                    "public_listener",
                    format!("role `{role}` requires a public listener"),
                );
            }
            (None, _) => {}
        }

        if let Some(ListenerSpec::Unix(public_path)) = &self.public_listener {
            if public_path == &self.internal_listener {
                issues.push(
                    "public_listener",
                    "must not use the same Unix socket as internal_listener",
                );
            }
        }

        match &self.auth {
            Some(auth) => auth.validate(issues),
            None if self.role.requires_operator_auth() => issues.push(
                "auth",
                format!("operator auth is required for role `{}`", self.role),
            ),
            None => {}
        }

        self.validate_sections(issues);
    }

    fn validate_sections(&self, issues: &mut ValidationErrors) {
        let expected = self.role.section_name();
        let sections = [
            ("hub", self.hub.is_some()),
            ("specs", self.specs.is_some()),
            ("scas", self.scas.is_some()),
            ("stats", self.stats.is_some()),
            ("sa3", self.sa3.is_some()),
            ("meetings", self.meetings.is_some()),
        ];
        for (name, present) in sections {
            if present && name != expected {
                issues.push(
                    name,
                    format!(
                        "section [{name}] is not valid for role `{}` (expected [{expected}])",
                        self.role
                    ),
                );
            }
        }

        if let Some(hub) = &self.hub {
            for (index, window) in hub.meeting_windows.iter().enumerate() {
                if let Err(message) = window.validate() {
                    issues.push(format!("hub.meeting_windows[{index}]"), message);
                }
            }
            for (name, path) in &hub.peers {
                let field = format!("hub.peers.{name}");
                if let Err(message) = validate_peer_name(name) {
                    issues.push(field.clone(), message);
                }
                validate_absolute_path(&field, path, issues);
            }
            if let Some(url) = &hub.scas_public_url {
                if let Err(message) = validate_public_url(url) {
                    issues.push("hub.scas_public_url", message);
                }
            }
            if let Some(url) = &hub.mirko_public_url {
                if let Err(message) = validate_public_url(url) {
                    issues.push("hub.mirko_public_url", message);
                }
            }
        }
        if let Some(specs) = &self.specs {
            validate_optional_path("specs.archive_dir", &specs.archive_dir, issues);
            validate_optional_path("specs.catalog_path", &specs.catalog_path, issues);
        }
        if let Some(scas) = &self.scas {
            validate_optional_path("scas.archive_dir", &scas.archive_dir, issues);
            validate_optional_path("scas.database_path", &scas.database_path, issues);
            validate_optional_path("scas.reports_dir", &scas.reports_dir, issues);
        }
        if let Some(stats) = &self.stats {
            validate_optional_path("stats.snapshots_dir", &stats.snapshots_dir, issues);
            validate_optional_path("stats.database_path", &stats.database_path, issues);
            validate_optional_path("stats.artifacts_dir", &stats.artifacts_dir, issues);
        }
        if let Some(sa3) = &self.sa3 {
            validate_optional_path("sa3.workbooks_dir", &sa3.workbooks_dir, issues);
            validate_optional_path("sa3.downloads_dir", &sa3.downloads_dir, issues);
            if let Some(ftp_server) = &sa3.ftp_server {
                validate_sa3_host("sa3.ftp_server", ftp_server, issues);
            }
            if let Some(ftp_port) = sa3.ftp_port {
                if ftp_port == 0 {
                    issues.push("sa3.ftp_port", "must not be zero");
                }
            }
            if let Some(base_path) = &sa3.base_path {
                validate_sa3_remote_path("sa3.base_path", base_path, issues);
            }
            if let Some(sync_path) = &sa3.sync_path {
                validate_sa3_remote_path("sa3.sync_path", sync_path, issues);
            }
            if let Some(my_company) = &sa3.my_company {
                if my_company.trim().is_empty() {
                    issues.push("sa3.my_company", "must not be empty");
                }
            }
            if let Some(timeout_secs) = sa3.timeout_secs {
                if timeout_secs == 0 {
                    issues.push("sa3.timeout_secs", "must be greater than zero");
                }
            }
        }
        if let Some(meetings) = &self.meetings {
            validate_meetings(meetings, issues);
        }
    }
}

fn validate_meetings(meetings: &MeetingsConfig, issues: &mut ValidationErrors) {
    validate_optional_path("meetings.sessions_dir", &meetings.sessions_dir, issues);
    validate_optional_path("meetings.mail_store_dir", &meetings.mail_store_dir, issues);
    validate_optional_path("meetings.registry_path", &meetings.registry_path, issues);
    validate_optional_path("meetings.trash_dir", &meetings.trash_dir, issues);
    validate_optional_path("meetings.logs_dir", &meetings.logs_dir, issues);
    validate_optional_path("meetings.locks_dir", &meetings.locks_dir, issues);

    if meetings.max_sessions == Some(0) {
        issues.push("meetings.max_sessions", "must be greater than zero");
    }
    if meetings.restart_backoff_base_secs == Some(0) {
        issues.push(
            "meetings.restart_backoff_base_secs",
            "must be greater than zero",
        );
    }
    let effective_base = meetings
        .restart_backoff_base_secs
        .unwrap_or(DEFAULT_RESTART_BACKOFF_BASE_SECS);
    let effective_max = meetings
        .restart_backoff_max_secs
        .unwrap_or(DEFAULT_RESTART_BACKOFF_MAX_SECS);
    if effective_max == 0 {
        issues.push(
            "meetings.restart_backoff_max_secs",
            "must be greater than zero",
        );
    } else if effective_max < effective_base {
        issues.push(
            "meetings.restart_backoff_max_secs",
            "must be greater than or equal to meetings.restart_backoff_base_secs",
        );
    }
    if meetings.max_restart_attempts == Some(0) {
        issues.push("meetings.max_restart_attempts", "must be greater than zero");
    }
    if meetings.health_check_interval_secs == Some(0) {
        issues.push(
            "meetings.health_check_interval_secs",
            "must be greater than zero",
        );
    }
    if meetings.mail_scan_interval_secs == Some(0) {
        issues.push(
            "meetings.mail_scan_interval_secs",
            "must be greater than zero",
        );
    }
    if meetings.gateway_max_request_bytes == Some(0) {
        issues.push(
            "meetings.gateway_max_request_bytes",
            "must be greater than zero",
        );
    }

    if let Some(session_id) = &meetings.session_id {
        validate_session_id("meetings.session_id", session_id, issues);
    }
    if let Some(session_slug) = &meetings.session_slug {
        validate_session_slug("meetings.session_slug", session_slug, issues);
    }
    if let Some(session_prefix) = &meetings.session_prefix {
        validate_session_prefix("meetings.session_prefix", session_prefix, issues);
    }
    if let Some(credential_hash) = &meetings.credential_hash {
        validate_credential_hash("meetings.credential_hash", credential_hash, issues);
    }
    validate_optional_path(
        "meetings.supervisor_socket",
        &meetings.supervisor_socket,
        issues,
    );
    validate_optional_path(
        "meetings.supervisor_mail_socket",
        &meetings.supervisor_mail_socket,
        issues,
    );
}

fn is_session_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'#')
}

fn is_session_slug_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn validate_session_id(field: &str, value: &str, issues: &mut ValidationErrors) {
    if value.is_empty() {
        issues.push(field, "must not be empty");
        return;
    }
    if value.len() > MAX_SESSION_ID_BYTES {
        issues.push(
            field,
            format!("must be at most {MAX_SESSION_ID_BYTES} bytes"),
        );
        return;
    }
    if !value.bytes().all(is_session_id_byte) {
        issues.push(
            field,
            "must contain only ASCII letters, digits, `-`, `_` or `#`",
        );
    }
}

fn validate_session_slug(field: &str, value: &str, issues: &mut ValidationErrors) {
    if value.is_empty() {
        issues.push(field, "must not be empty");
        return;
    }
    if value.len() > MAX_SESSION_SLUG_BYTES {
        issues.push(
            field,
            format!("must be at most {MAX_SESSION_SLUG_BYTES} bytes"),
        );
        return;
    }
    if !value.bytes().all(is_session_slug_byte) {
        issues.push(field, "must contain only ASCII letters, digits, `-` or `_`");
    }
}

fn validate_session_prefix(field: &str, value: &str, issues: &mut ValidationErrors) {
    if value.is_empty() {
        issues.push(field, "must not be empty");
        return;
    }
    let Some(segment) = value.strip_prefix('/') else {
        issues.push(field, "must start with `/`");
        return;
    };
    if segment.is_empty() {
        issues.push(field, "must include a single path segment after `/`");
        return;
    }
    if segment.contains('/') {
        issues.push(
            field,
            "must be a single path segment with no additional `/`",
        );
        return;
    }
    if segment.len() > MAX_SESSION_SLUG_BYTES {
        issues.push(
            field,
            format!("path segment must be at most {MAX_SESSION_SLUG_BYTES} bytes"),
        );
        return;
    }
    if !segment.bytes().all(is_session_slug_byte) {
        issues.push(
            field,
            "path segment must contain only ASCII letters, digits, `-` or `_`",
        );
    }
}

fn validate_credential_hash(field: &str, value: &str, issues: &mut ValidationErrors) {
    if value.is_empty() {
        issues.push(field, "must not be empty");
        return;
    }
    if value.len() > MAX_CREDENTIAL_HASH_BYTES {
        issues.push(
            field,
            format!("must be at most {MAX_CREDENTIAL_HASH_BYTES} bytes"),
        );
        return;
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        issues.push(field, "must not contain whitespace or control characters");
    }
}

fn validate_sa3_host(field: &str, value: &str, issues: &mut ValidationErrors) {
    if value.is_empty() {
        issues.push(field, "must not be empty");
        return;
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        issues.push(field, "must not contain whitespace or control characters");
        return;
    }
    if value.contains('/') || value.contains('\\') {
        issues.push(field, "must be a host name without path separators");
    }
}

fn validate_sa3_remote_path(field: &str, value: &str, issues: &mut ValidationErrors) {
    if value.is_empty() {
        issues.push(field, "must not be empty");
        return;
    }
    if !value.starts_with('/') {
        issues.push(field, "must start with `/`");
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        issues.push(field, "must not contain whitespace or control characters");
    }
    if value.split('/').any(|segment| segment == "..") {
        issues.push(field, "must not contain `..` segments");
    }
}

fn validate_public_url(value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("must not be empty".to_owned());
    }
    if trimmed
        .chars()
        .any(|character| character.is_control() || character.is_whitespace() || character == '\\')
    {
        return Err("must not contain whitespace, control characters or backslashes".to_owned());
    }
    if trimmed.starts_with('/') {
        if trimmed.starts_with("//") {
            return Err("path prefix must not start with `//`".to_owned());
        }
        if trimmed.split('/').any(|segment| segment == "..") {
            return Err("path prefix must not contain `..` segments".to_owned());
        }
        return Ok(());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(
            "must be an absolute http(s) URL or an absolute path prefix starting with `/`"
                .to_owned(),
        );
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(format!(
            "unsupported URL scheme {scheme:?}; expected http or https"
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err("absolute URL must include a host".to_owned());
    }
    Ok(())
}

fn validate_peer_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("peer name must not be empty".to_owned());
    }
    if name.eq_ignore_ascii_case("hub") {
        return Err("peer name `hub` is reserved for the local Hub event log".to_owned());
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err("peer name must contain only ASCII letters, digits, `-` or `_`".to_owned());
    }
    Ok(())
}

fn absolute_path_problem(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return Some("must not be empty".to_owned());
    }
    if !path.is_absolute() {
        return Some(format!("must be an absolute path (got {path:?})"));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Some("must not contain `..` components".to_owned());
    }
    if path.to_string_lossy().contains('\0') {
        return Some("must not contain NUL bytes".to_owned());
    }
    None
}

fn validate_absolute_path(field: &str, path: &Path, issues: &mut ValidationErrors) {
    if let Some(problem) = absolute_path_problem(path) {
        issues.push(field, problem);
    }
}

fn validate_optional_path(field: &str, path: &Option<PathBuf>, issues: &mut ValidationErrors) {
    if let Some(path) = path {
        validate_absolute_path(field, path, issues);
    }
}
