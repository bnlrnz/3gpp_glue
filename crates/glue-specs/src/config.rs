//! Specs role settings resolved from the shared TOML config and the legacy
//! Spec Butler environment variables.
//!
//! Resolution precedence is **explicit TOML > environment > canonical default**:
//!
//! - `specs.archive_dir` in TOML, else `SPEC_BUTLER_STATIC` when non-empty,
//!   else `<state_dir>/archive`;
//! - `specs.catalog_path` in TOML, else `SPEC_BUTLER_CATALOG` when non-empty,
//!   else `<state_dir>/catalog.json`;
//! - scan interval from `SPEC_BUTLER_SCAN_INTERVAL` (default `60` seconds);
//! - watcher enabled unless `SPEC_BUTLER_NO_WATCHER` is exactly `"1"`;
//! - fetch/downloader enabled when `SPEC_DOWNLOADER` is present and non-empty.
//!
//! Empty environment paths are treated as unset, matching the legacy
//! `os.environ.get(...) or default` behavior. Invalid numeric/release values
//! fail startup with a typed error instead of silently falling back.
//!
//! Assumption replacing the legacy Python downloader path: `SPEC_DOWNLOADER`
//! only enables the native transport. The native target is the public 3GPP
//! HTTPS endpoint `https://www.3gpp.org` with remote roots
//! `/ftp/Specs/archive` and `/ftp/Specs/PDF`; no Python script is spawned and
//! the variable's value is not interpreted as a path.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use glue_core::config::{Config, Role};
use thiserror::Error;

use crate::settings::SpecsFetchSettings;
use crate::store::{DEFAULT_SCAN_INTERVAL, MIN_SCAN_INTERVAL};

/// Environment variable with the archive directory override.
pub const ENV_STATIC: &str = "SPEC_BUTLER_STATIC";
/// Environment variable with the title catalog path override.
pub const ENV_CATALOG: &str = "SPEC_BUTLER_CATALOG";
/// Environment variable with the watch scan interval in seconds.
pub const ENV_SCAN_INTERVAL: &str = "SPEC_BUTLER_SCAN_INTERVAL";
/// Environment variable that disables the watcher when set to exactly `"1"`.
pub const ENV_NO_WATCHER: &str = "SPEC_BUTLER_NO_WATCHER";
/// Environment variable that enables the native downloader/transport.
pub const ENV_DOWNLOADER: &str = "SPEC_DOWNLOADER";
/// Environment variable with the comma-separated release filter.
pub const ENV_RELEASES: &str = "SPEC_BUTLER_RELEASES";
/// Environment variable with the overall fetch timeout in seconds.
pub const ENV_FETCH_TIMEOUT: &str = "SPEC_BUTLER_FETCH_TIMEOUT";

/// Default scan interval in seconds (legacy `SPEC_BUTLER_SCAN_INTERVAL`).
pub const DEFAULT_SCAN_INTERVAL_SECS: f64 = DEFAULT_SCAN_INTERVAL;

/// Legacy Spec Butler default overall fetch timeout (one hour).
pub const DEFAULT_FETCH_TIMEOUT_SECS: f64 = 3600.0;
/// Legacy Spec Butler default overall fetch timeout as a duration.
pub const DEFAULT_ROLE_FETCH_TIMEOUT: Duration = Duration::from_secs(3600);

/// Public 3GPP HTTPS endpoint used by the native transport.
pub const DEFAULT_TRANSPORT_BASE_URL: &str = "https://www.3gpp.org";
/// Remote archive root exposed by the 3GPP HTTPS endpoint.
pub const DEFAULT_REMOTE_ARCHIVE_ROOT: &str = "/ftp/Specs/archive";
/// Remote direct-PDF root exposed by the 3GPP HTTPS endpoint.
pub const DEFAULT_REMOTE_PDF_ROOT: &str = "/ftp/Specs/PDF";

/// Ordered environment snapshot used for deterministic settings resolution.
///
/// Production code calls [`EnvMap::from_process_env`]; tests build small
/// explicit maps with [`EnvMap::new`] / [`EnvMap::with`] so they never depend
/// on the host environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvMap {
    values: BTreeMap<String, String>,
}

impl EnvMap {
    /// Empty environment map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot the current process environment (non-Unicode entries skipped).
    pub fn from_process_env() -> Self {
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect()
    }

    /// Insert or replace a variable, returning the updated map (builder style).
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.values.insert(key.into(), value.into());
        self
    }

    /// Insert or replace a variable.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.values.insert(key.into(), value.into());
    }

    /// Raw value for `key`, if present.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// Trimmed value for `key`, treating an empty/whitespace-only value as
    /// unset (legacy `os.environ.get(...) or default` behavior).
    pub fn non_empty(&self, key: &str) -> Option<&str> {
        self.get(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// True when `key` is present with any value.
    pub fn contains(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    /// Number of captured variables.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// True when no variables are captured.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

impl From<BTreeMap<String, String>> for EnvMap {
    fn from(values: BTreeMap<String, String>) -> Self {
        Self { values }
    }
}

impl FromIterator<(String, String)> for EnvMap {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(iter: T) -> Self {
        Self {
            values: iter.into_iter().collect(),
        }
    }
}

/// Typed errors resolving Specs role settings.
#[derive(Debug, Error)]
pub enum SpecsSettingsError {
    #[error("cannot load Specs settings for role `{actual}` (expected role `specs`)")]
    WrongRole { actual: Role },

    #[error("invalid {ENV_SCAN_INTERVAL} value {value:?}: {reason}")]
    InvalidScanInterval { value: String, reason: String },

    #[error("invalid {ENV_FETCH_TIMEOUT} value {value:?}: {reason}")]
    InvalidFetchTimeout { value: String, reason: String },

    #[error("invalid {ENV_RELEASES} value {value:?}: {reason}")]
    InvalidReleases { value: String, reason: String },
}

/// Resolved Specs role settings (paths, watcher and fetch behavior).
#[derive(Debug, Clone, PartialEq)]
pub struct SpecsSettings {
    /// Role-owned state directory (canonical root for defaults and control DB).
    pub state_dir: PathBuf,
    /// Local archive directory (`specs.archive_dir` > `SPEC_BUTLER_STATIC` >
    /// `<state_dir>/archive`).
    pub archive_dir: PathBuf,
    /// Local title catalog path (`specs.catalog_path` > `SPEC_BUTLER_CATALOG`
    /// > `<state_dir>/catalog.json`).
    pub catalog_path: PathBuf,
    /// Validated (non-negative, finite) configured scan interval in seconds.
    /// Call [`Self::effective_scan_interval`] for the clamped runtime value.
    pub scan_interval: f64,
    /// Whether the background archive watcher runs (false only when
    /// `SPEC_BUTLER_NO_WATCHER` is exactly `"1"`).
    pub watcher_enabled: bool,
    /// Whether the fetch/downloader capability is enabled by `SPEC_DOWNLOADER`.
    pub fetch_enabled: bool,
    /// Parsed release letters from `SPEC_BUTLER_RELEASES` (lowercased, trimmed,
    /// deduplicated, order preserved; empty means latest overall).
    pub major_versions: Vec<String>,
    /// Overall fetch timeout (`SPEC_BUTLER_FETCH_TIMEOUT`, default 3600 s).
    pub fetch_timeout: Duration,
    /// Remote archive root for the native transport.
    pub archive_root: String,
    /// Remote direct-PDF root for the native transport.
    pub pdf_root: String,
    /// Public 3GPP HTTPS base URL for the native transport.
    pub transport_base_url: String,
    /// Create the packaged seed catalog on startup when the file is missing.
    pub seed_catalog_on_startup: bool,
    /// Optional log level from `SPEC_BUTLER_LOG_LEVEL` (carried for callers).
    pub log_level: Option<String>,
}

impl SpecsSettings {
    /// Resolve Specs settings from a shared config and an environment map.
    ///
    /// Rejects configs whose role is not [`Role::Specs`]. Precedence is
    /// explicit TOML > environment > canonical default.
    pub fn from_config_and_env(config: &Config, env: &EnvMap) -> Result<Self, SpecsSettingsError> {
        if config.role != Role::Specs {
            return Err(SpecsSettingsError::WrongRole {
                actual: config.role,
            });
        }

        let state_dir = config.state_dir.clone();
        let specs = config.specs.as_ref();

        let archive_dir = specs
            .and_then(|specs| specs.archive_dir.clone())
            .or_else(|| env.non_empty(ENV_STATIC).map(PathBuf::from))
            .unwrap_or_else(|| state_dir.join("archive"));

        let catalog_path = specs
            .and_then(|specs| specs.catalog_path.clone())
            .or_else(|| env.non_empty(ENV_CATALOG).map(PathBuf::from))
            .unwrap_or_else(|| state_dir.join("catalog.json"));

        let scan_interval = match env.non_empty(ENV_SCAN_INTERVAL) {
            Some(raw) => parse_scan_interval(raw).map_err(|reason| {
                SpecsSettingsError::InvalidScanInterval {
                    value: raw.to_owned(),
                    reason,
                }
            })?,
            None if env.contains(ENV_SCAN_INTERVAL) => {
                return Err(SpecsSettingsError::InvalidScanInterval {
                    value: env.get(ENV_SCAN_INTERVAL).unwrap_or_default().to_owned(),
                    reason: "expected a finite non-negative number of seconds".to_owned(),
                });
            }
            None => DEFAULT_SCAN_INTERVAL_SECS,
        };

        let watcher_enabled = env.get(ENV_NO_WATCHER) != Some("1");

        let fetch_enabled = env.non_empty(ENV_DOWNLOADER).is_some();

        let major_versions = match env.non_empty(ENV_RELEASES) {
            Some(raw) => {
                parse_major_versions(raw).map_err(|reason| SpecsSettingsError::InvalidReleases {
                    value: raw.to_owned(),
                    reason,
                })?
            }
            None if env.contains(ENV_RELEASES) => {
                // Present but empty/whitespace-only: legacy empty releases.
                Vec::new()
            }
            None => Vec::new(),
        };

        let fetch_timeout = match env.non_empty(ENV_FETCH_TIMEOUT) {
            Some(raw) => parse_fetch_timeout(raw).map_err(|reason| {
                SpecsSettingsError::InvalidFetchTimeout {
                    value: raw.to_owned(),
                    reason,
                }
            })?,
            None if env.contains(ENV_FETCH_TIMEOUT) => {
                return Err(SpecsSettingsError::InvalidFetchTimeout {
                    value: env.get(ENV_FETCH_TIMEOUT).unwrap_or_default().to_owned(),
                    reason: "expected a finite positive number of seconds".to_owned(),
                });
            }
            None => DEFAULT_ROLE_FETCH_TIMEOUT,
        };

        let log_level = env.non_empty("SPEC_BUTLER_LOG_LEVEL").map(str::to_owned);

        Ok(Self {
            state_dir,
            archive_dir,
            catalog_path,
            scan_interval,
            watcher_enabled,
            fetch_enabled,
            major_versions,
            fetch_timeout,
            archive_root: DEFAULT_REMOTE_ARCHIVE_ROOT.to_owned(),
            pdf_root: DEFAULT_REMOTE_PDF_ROOT.to_owned(),
            transport_base_url: DEFAULT_TRANSPORT_BASE_URL.to_owned(),
            seed_catalog_on_startup: true,
            log_level,
        })
    }

    /// Effective watcher/index scan interval, clamped like legacy
    /// `max(0.5, value)`.
    pub fn effective_scan_interval(&self) -> f64 {
        if self.scan_interval.is_nan() || self.scan_interval < MIN_SCAN_INTERVAL {
            MIN_SCAN_INTERVAL
        } else if !self.scan_interval.is_finite() {
            DEFAULT_SCAN_INTERVAL
        } else {
            self.scan_interval
        }
    }

    /// Build the fetch settings carrying paths, roots, release filter and
    /// timeout. Transport, converter and index are left for the runtime
    /// builder to fill in.
    pub fn to_fetch_settings(&self) -> SpecsFetchSettings {
        SpecsFetchSettings {
            archive_dir: self.archive_dir.clone(),
            catalog_path: self.catalog_path.clone(),
            archive_root: self.archive_root.clone(),
            pdf_root: self.pdf_root.clone(),
            major_versions: self.major_versions.clone(),
            timeout: self.fetch_timeout,
            transport: None,
            converter: None,
            index: None,
            ..SpecsFetchSettings::default()
        }
    }
}

impl From<&SpecsSettings> for SpecsFetchSettings {
    fn from(settings: &SpecsSettings) -> Self {
        settings.to_fetch_settings()
    }
}

impl From<SpecsSettings> for SpecsFetchSettings {
    fn from(settings: SpecsSettings) -> Self {
        settings.to_fetch_settings()
    }
}

fn parse_scan_interval(raw: &str) -> Result<f64, String> {
    let value: f64 = raw.parse().map_err(|_| "not a number".to_owned())?;
    if !value.is_finite() {
        return Err("must be finite".to_owned());
    }
    if value < 0.0 {
        return Err("must not be negative".to_owned());
    }
    Ok(value)
}

fn parse_fetch_timeout(raw: &str) -> Result<Duration, String> {
    let value: f64 = raw.parse().map_err(|_| "not a number".to_owned())?;
    if !value.is_finite() {
        return Err("must be finite".to_owned());
    }
    if value <= 0.0 {
        return Err("must be greater than zero".to_owned());
    }
    Duration::try_from_secs_f64(value).map_err(|_| "out of range".to_owned())
}

fn parse_major_versions(raw: &str) -> Result<Vec<String>, String> {
    let mut versions = Vec::new();
    for token in raw.split(',') {
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        if token.len() != 1 || !token.as_bytes()[0].is_ascii_alphanumeric() {
            return Err(format!(
                "token {token:?} must be a single ASCII letter or digit"
            ));
        }
        if !versions.iter().any(|existing| existing == &token) {
            versions.push(token);
        }
    }
    Ok(versions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_map_non_empty_treats_blank_as_unset() {
        let env = EnvMap::new()
            .with("A", "")
            .with("B", "  ")
            .with("C", " value ");
        assert_eq!(env.non_empty("A"), None);
        assert_eq!(env.non_empty("B"), None);
        assert_eq!(env.non_empty("C"), Some("value"));
        assert!(env.contains("A"));
        assert_eq!(env.get("A"), Some(""));
        assert_eq!(env.len(), 3);
        assert!(!env.is_empty());
    }
}
