//! Resolved SA3 role paths.
//!
//! Canonical layout under [`Config::state_dir`]:
//! - meeting-index workbooks/cache: `<state_dir>/workbooks`
//! - selected document downloads: `<state_dir>/downloads`
//! - control database: `<state_dir>/operations.db`
//! - cross-process locks: `<state_dir>/locks`
//!
//! Explicit `[sa3] workbooks_dir` and `downloads_dir` values override the
//! canonical directories; every other path stays under `state_dir`.

use std::path::{Path, PathBuf};

use glue_core::config::Config;

use crate::model::Sa3Error;

/// Resolved SA3 role paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sa3Paths {
    pub state_dir: PathBuf,
    pub workbooks_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub control_db_path: PathBuf,
    pub lock_dir: PathBuf,
}

impl Sa3Paths {
    /// Resolve canonical defaults plus explicit `[sa3]` TOML overrides.
    pub fn from_config(config: &Config) -> Self {
        let state_dir = config.state_dir.clone();
        let sa3 = config.sa3.as_ref();

        let workbooks_dir = sa3
            .and_then(|sa3| sa3.workbooks_dir.clone())
            .unwrap_or_else(|| state_dir.join("workbooks"));
        let downloads_dir = sa3
            .and_then(|sa3| sa3.downloads_dir.clone())
            .unwrap_or_else(|| state_dir.join("downloads"));
        let control_db_path = state_dir.join("operations.db");
        let lock_dir = state_dir.join("locks");

        Self {
            state_dir,
            workbooks_dir,
            downloads_dir,
            control_db_path,
            lock_dir,
        }
    }

    /// Alias for the meeting-index workbook cache directory.
    pub fn cache_dir(&self) -> &Path {
        &self.workbooks_dir
    }

    /// Checks that every resolved path is non-empty.
    ///
    /// Full absolute-path and traversal validation happens in
    /// [`glue_core::config::Config::validate`]; this is a defensive check for
    /// callers that construct paths directly.
    pub fn validate(&self) -> Result<(), Sa3Error> {
        for (field, path) in [
            ("state_dir", &self.state_dir),
            ("workbooks_dir", &self.workbooks_dir),
            ("downloads_dir", &self.downloads_dir),
            ("control_db_path", &self.control_db_path),
            ("lock_dir", &self.lock_dir),
        ] {
            if path.as_os_str().is_empty() {
                return Err(Sa3Error::Config(format!("{field} must not be empty")));
            }
        }
        Ok(())
    }
}
