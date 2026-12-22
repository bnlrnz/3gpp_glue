//! SCAS paths, status/health snapshot and public manifest helpers.
//!
//! Status collection never errors: missing, unreadable or incomplete
//! databases produce a degraded snapshot with zero counts so the HTTP layer
//! can keep returning 200 with diagnostic detail.
//!
//! Path resolution keeps canonical defaults under `config.state_dir` and adds
//! the legacy `SCAS_DB` and `SCAS_UPDATE_LOG` environment fallbacks. Precedence
//! is explicit TOML option (where one exists), then non-empty environment
//! value, then canonical default. The helper tolerates any config role and
//! accepts relative environment paths verbatim.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::Config;
use serde::{Deserialize, Serialize};

use crate::db::{count_table, Capabilities, ScasDb};

/// SCAS role paths resolved from configuration and environment.
///
/// Canonical layout under [`Config::state_dir`]:
/// - database: `<state_dir>/scas.db`
/// - update log: `<state_dir>/update.log`
/// - archive: `<state_dir>/archive`
/// - reports: `<state_dir>/reports`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScasPaths {
    pub state_dir: PathBuf,
    pub archive_dir: PathBuf,
    pub database_path: PathBuf,
    pub update_log_path: PathBuf,
    pub reports_dir: PathBuf,
}

impl ScasPaths {
    /// Resolve the canonical layout plus explicit `[scas]` TOML overrides.
    pub fn from_config(config: &Config) -> Self {
        Self::from_config_and_env(config, &BTreeMap::new())
    }

    /// Resolve paths with legacy environment fallbacks.
    ///
    /// - `SCAS_DB` overrides the database default when `scas.database_path` is
    ///   absent from TOML.
    /// - `SCAS_UPDATE_LOG` overrides the update-log default; there is no TOML
    ///   field for it.
    /// - Empty or whitespace-only environment values are ignored.
    ///
    /// Relative environment values are accepted and kept verbatim for the
    /// caller to resolve. The config role is not re-validated here.
    pub fn from_config_and_env(config: &Config, env: &BTreeMap<String, String>) -> Self {
        let state_dir = config.state_dir.clone();
        let scas = config.scas.as_ref();

        let database_path = scas
            .and_then(|scas| scas.database_path.clone())
            .or_else(|| non_empty_env(env, "SCAS_DB").map(PathBuf::from))
            .unwrap_or_else(|| state_dir.join("scas.db"));
        let update_log_path = non_empty_env(env, "SCAS_UPDATE_LOG")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("update.log"));
        let archive_dir = scas
            .and_then(|scas| scas.archive_dir.clone())
            .unwrap_or_else(|| state_dir.join("archive"));
        let reports_dir = scas
            .and_then(|scas| scas.reports_dir.clone())
            .unwrap_or_else(|| state_dir.join("reports"));

        Self {
            state_dir,
            archive_dir,
            database_path,
            update_log_path,
            reports_dir,
        }
    }
}

fn non_empty_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
}

/// Row counts reported by the SCAS status endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasCounts {
    pub documents: u64,
    pub tests: u64,
    pub links: u64,
    pub ais_refinements: u64,
}

/// Data-focused SCAS health/status snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub health_ok: bool,
    pub health_detail: String,
    pub counts: ScasCounts,
    /// RFC 3339 UTC timestamp (`Z` suffix) from `update.log` mtime when it
    /// exists, otherwise from the database mtime; `None` when neither exists.
    pub updated_at: Option<String>,
    pub database_exists: bool,
}

/// Health summary embedded in the SCAS status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasManifestHealth {
    pub ok: bool,
    pub detail: String,
}

/// Data summary embedded in the SCAS status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasManifestData {
    pub updated_at: Option<String>,
    pub counts: ScasCounts,
}

/// Public route links reported by the SCAS status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasManifestLinks {
    pub home: String,
    pub health: String,
    pub status: String,
    pub updates: String,
    pub search: String,
}

/// SCAS `/api/status` manifest.
///
/// Shape matches the legacy SCAS manifest (`name`, `version`, `health`,
/// `data`, `capabilities`, `links`) and adds the Glue `role` and
/// `health`/`status` links required by the shared role manifest contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasManifest {
    pub name: String,
    pub role: String,
    pub version: String,
    pub health: ScasManifestHealth,
    pub data: ScasManifestData,
    pub capabilities: Vec<String>,
    pub links: ScasManifestLinks,
}

/// SCAS `/healthz` response.
///
/// Legacy `/healthz` returned only `{"status": "ok"}`. Glue adds `role` and
/// `version`, and normalizes database problems into HTTP 200 with
/// `status = "degraded"` instead of failing the health check, matching the
/// status manifest degradation contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasHealth {
    pub status: String,
    pub role: String,
    pub version: String,
    pub detail: String,
    pub counts: ScasCounts,
}

/// Alternate name for [`ScasHealth`] used by the HTTP layer.
pub type ScasHealthResponse = ScasHealth;

/// Build the SCAS status manifest from a status snapshot.
pub fn scas_manifest(snapshot: impl Borrow<StatusSnapshot>) -> ScasManifest {
    let snapshot = snapshot.borrow();
    ScasManifest {
        name: "SCAS Browser".to_owned(),
        role: "scas".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        health: ScasManifestHealth {
            ok: snapshot.health_ok,
            detail: snapshot.health_detail.clone(),
        },
        data: ScasManifestData {
            updated_at: snapshot.updated_at.clone(),
            counts: snapshot.counts,
        },
        capabilities: Vec::new(),
        links: ScasManifestLinks {
            home: "/".to_owned(),
            health: "/healthz".to_owned(),
            status: "/api/status".to_owned(),
            updates: "/updates".to_owned(),
            search: "/search".to_owned(),
        },
    }
}

/// Build the SCAS `/healthz` response from a status snapshot.
pub fn scas_health(snapshot: impl Borrow<StatusSnapshot>) -> ScasHealth {
    let snapshot = snapshot.borrow();
    ScasHealth {
        status: if snapshot.health_ok {
            "ok".to_owned()
        } else {
            "degraded".to_owned()
        },
        role: "scas".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        detail: snapshot.health_detail.clone(),
        counts: snapshot.counts,
    }
}

/// Build a status snapshot for `db_path` and `update_log_path`.
///
/// - Missing, unreadable/garbage or core-table-missing databases return
///   `health_ok = false` with a non-empty `health_detail`, zero counts and a
///   timestamp if either file has an mtime.
/// - Missing AIS tables are valid: `ais_refinements` is reported as `0` and
///   health remains ok when core tables are readable.
/// - `ais_refinements` counts all rows across every AIS version.
pub fn status_snapshot(
    db_path: impl AsRef<Path>,
    update_log_path: impl AsRef<Path>,
) -> StatusSnapshot {
    let db_path = db_path.as_ref();
    let update_log_path = update_log_path.as_ref();
    let updated_at = iso_mtime(update_log_path).or_else(|| iso_mtime(db_path));
    let database_exists = db_path.is_file();

    let db = ScasDb::new(db_path);
    let conn = match db.connect_read_only() {
        Ok(conn) => conn,
        Err(error) => {
            let prefix = if database_exists {
                "database unreadable"
            } else {
                "database unavailable"
            };
            return degraded(format!("{prefix}: {error}"), updated_at, database_exists);
        }
    };

    let capabilities = match Capabilities::detect(&conn) {
        Ok(capabilities) => capabilities,
        Err(error) => {
            return degraded(
                format!("database unreadable: {error}"),
                updated_at,
                database_exists,
            );
        }
    };

    let missing = missing_core_tables(&capabilities);
    if !missing.is_empty() {
        return degraded(
            format!(
                "database unreadable: missing core table(s): {}",
                missing.join(", ")
            ),
            updated_at,
            database_exists,
        );
    }

    let core_counts = || -> rusqlite::Result<(u64, u64, u64)> {
        Ok((
            count_table(&conn, "doc")?,
            count_table(&conn, "test")?,
            count_table(&conn, "test_to_doc")?,
        ))
    };
    let (documents, tests, links) = match core_counts() {
        Ok(counts) => counts,
        Err(error) => {
            return degraded(
                format!("database unreadable: {error}"),
                updated_at,
                database_exists,
            );
        }
    };

    let ais_refinements = if capabilities.has_ais_refinement {
        match count_table(&conn, "ais_refinement") {
            Ok(count) => count,
            Err(error) => {
                return degraded(
                    format!("database unreadable: {error}"),
                    updated_at,
                    database_exists,
                );
            }
        }
    } else {
        0
    };

    StatusSnapshot {
        health_ok: true,
        health_detail: "database readable".to_owned(),
        counts: ScasCounts {
            documents,
            tests,
            links,
            ais_refinements,
        },
        updated_at,
        database_exists,
    }
}

fn missing_core_tables(capabilities: &Capabilities) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !capabilities.has_doc {
        missing.push("doc");
    }
    if !capabilities.has_test {
        missing.push("test");
    }
    if !capabilities.has_test_to_doc {
        missing.push("test_to_doc");
    }
    missing
}

fn degraded(
    health_detail: String,
    updated_at: Option<String>,
    database_exists: bool,
) -> StatusSnapshot {
    StatusSnapshot {
        health_ok: false,
        health_detail,
        counts: ScasCounts::default(),
        updated_at,
        database_exists,
    }
}

fn iso_mtime(path: &Path) -> Option<String> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let timestamp: DateTime<Utc> = modified.into();
    Some(timestamp.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}
