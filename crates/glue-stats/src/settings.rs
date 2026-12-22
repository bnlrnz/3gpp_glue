//! Stats role paths/settings resolution from the shared TOML config and the
//! legacy `gpp_stats` environment variables (P4-02).
//!
//! Resolution precedence is **explicit TOML `[stats]` > non-empty environment
//! > canonical default**:
//!
//! | Field | TOML | Environment | Canonical default |
//! | --- | --- | --- | --- |
//! | `snapshots_dir` | `stats.snapshots_dir` | `GPPSTATS_RAW_DIR` | `<state_dir>/snapshots` |
//! | `database_path` | `stats.database_path` | `GPPSTATS_DB` | `<state_dir>/3gpp.sqlite` |
//! | `artifacts_dir` | `stats.artifacts_dir` | — | `<state_dir>/artifacts` |
//! | `workbooks_dir` | — | — | `<state_dir>/workbooks` |
//! | `registry_path` | — | — | `<state_dir>/meetings.toml` |
//! | `resolution_dir` | — | — | `<state_dir>/resolution` |
//! | `control_db_path` | — | — | `<state_dir>/operations.db` |
//! | `lock_dir` | — | — | `<state_dir>/locks` |
//!
//! Legacy `GPPSTATS_DATA_DIR` is the base directory for the two legacy data
//! defaults when the corresponding TOML/env override is absent, matching
//! `gpp_stats/config.py`:
//!
//! - snapshots default to `<data_dir>/raw` when that directory exists,
//!   otherwise `<data_dir>/cache` (the historical immutable raw snapshot
//!   directory);
//! - database defaults to `<data_dir>/db/3gpp.sqlite`.
//!
//! The newer role-owned directories (`artifacts`, `workbooks`,
//! `meetings.toml`, `resolution`, `operations.db`, `locks`) always stay under
//! `config.state_dir`; `GPPSTATS_DATA_DIR` only replaces the legacy
//! raw/database base. Empty or whitespace-only environment values are ignored,
//! preserving the legacy `os.environ.get(...) or default` behavior. The helper
//! tolerates any config role and does not reject configs for other roles.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use glue_core::config::Config;

/// Environment variable overriding the legacy data base directory.
pub const ENV_DATA_DIR: &str = "GPPSTATS_DATA_DIR";
/// Environment variable overriding the immutable raw snapshot directory.
pub const ENV_RAW_DIR: &str = "GPPSTATS_RAW_DIR";
/// Environment variable overriding the legacy Stats database path.
pub const ENV_DB: &str = "GPPSTATS_DB";

/// Legacy default analytics period start (pre-filled in report CLIs).
pub const DEFAULT_PERIOD_START: &str = "2016-01-01";

/// Deterministic environment snapshot used for settings resolution.
///
/// Production callers can use [`EnvMap::from_process_env`]; tests build small
/// explicit maps so they never depend on the host environment.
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
    /// unset.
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

/// Resolved Stats role paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsPaths {
    pub state_dir: PathBuf,
    pub snapshots_dir: PathBuf,
    pub database_path: PathBuf,
    pub artifacts_dir: PathBuf,
    pub workbooks_dir: PathBuf,
    pub registry_path: PathBuf,
    pub resolution_dir: PathBuf,
    pub control_db_path: PathBuf,
    pub lock_dir: PathBuf,
}

impl StatsPaths {
    /// Resolve canonical defaults plus explicit `[stats]` TOML overrides.
    pub fn from_config(config: &Config) -> Self {
        Self::from_config_and_env(config, &EnvMap::new())
    }

    /// Resolve paths with legacy `GPPSTATS_*` environment fallbacks.
    ///
    /// Precedence is explicit TOML `[stats]` > non-empty environment > canonical
    /// default under `config.state_dir` (with `GPPSTATS_DATA_DIR` replacing the
    /// base for the legacy snapshot/database defaults). Relative environment
    /// values are kept verbatim for the caller to resolve. The config role is
    /// not re-validated here.
    pub fn from_config_and_env(config: &Config, env: &EnvMap) -> Self {
        let state_dir = config.state_dir.clone();
        let stats = config.stats.as_ref();
        let data_base = env.non_empty(ENV_DATA_DIR).map(PathBuf::from);

        let snapshots_dir = stats
            .and_then(|stats| stats.snapshots_dir.clone())
            .or_else(|| env.non_empty(ENV_RAW_DIR).map(PathBuf::from))
            .or_else(|| data_base.as_ref().map(|base| legacy_snapshots_dir(base)))
            .unwrap_or_else(|| state_dir.join("snapshots"));

        let database_path = stats
            .and_then(|stats| stats.database_path.clone())
            .or_else(|| env.non_empty(ENV_DB).map(PathBuf::from))
            .or_else(|| {
                data_base
                    .as_ref()
                    .map(|base| base.join("db").join("3gpp.sqlite"))
            })
            .unwrap_or_else(|| state_dir.join("3gpp.sqlite"));

        let artifacts_dir = stats
            .and_then(|stats| stats.artifacts_dir.clone())
            .unwrap_or_else(|| state_dir.join("artifacts"));

        let workbooks_dir = state_dir.join("workbooks");
        let registry_path = state_dir.join("meetings.toml");
        let resolution_dir = state_dir.join("resolution");
        let control_db_path = state_dir.join("operations.db");
        let lock_dir = state_dir.join("locks");

        Self {
            state_dir,
            snapshots_dir,
            database_path,
            artifacts_dir,
            workbooks_dir,
            registry_path,
            resolution_dir,
            control_db_path,
            lock_dir,
        }
    }
}

fn legacy_snapshots_dir(data_base: &Path) -> PathBuf {
    let raw = data_base.join("raw");
    if raw.exists() {
        raw
    } else {
        data_base.join("cache")
    }
}

/// Resolved Stats role settings.
///
/// Currently carries the canonical paths; later Stats features can add
/// analytic defaults (for example the legacy `DEFAULT_PERIOD_START`) without
/// changing path resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsSettings {
    pub paths: StatsPaths,
}

impl StatsSettings {
    /// Resolve settings with no environment overrides.
    pub fn from_config(config: &Config) -> Self {
        Self::from_config_and_env(config, &EnvMap::new())
    }

    /// Resolve settings from config and an environment map. Tolerates any
    /// config role.
    pub fn from_config_and_env(config: &Config, env: &EnvMap) -> Self {
        Self {
            paths: StatsPaths::from_config_and_env(config, env),
        }
    }

    /// Resolved role paths.
    pub fn paths(&self) -> &StatsPaths {
        &self.paths
    }

    /// Canonical Stats database path.
    pub fn database_path(&self) -> &Path {
        &self.paths.database_path
    }

    /// Immutable raw snapshot directory.
    pub fn snapshots_dir(&self) -> &Path {
        &self.paths.snapshots_dir
    }

    /// Generated artifacts directory.
    pub fn artifacts_dir(&self) -> &Path {
        &self.paths.artifacts_dir
    }
}

impl From<StatsSettings> for StatsPaths {
    fn from(settings: StatsSettings) -> Self {
        settings.paths
    }
}

impl From<&StatsSettings> for StatsPaths {
    fn from(settings: &StatsSettings) -> Self {
        settings.paths.clone()
    }
}
