//! SCAS status/health snapshot.
//!
//! Status collection never errors: missing, unreadable or incomplete
//! databases produce a degraded snapshot with zero counts so the HTTP layer
//! can keep returning 200 with diagnostic detail.

use std::fs;
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::db::{count_table, Capabilities, ScasDb};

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
