//! Migration of legacy SCAS state into the SCAS role's configured paths.
//!
//! The source canonical database is snapshotted read-only with SQLite's online
//! backup API and validated through the SCAS read-only database layer. The
//! legacy update log, AIS/Verzeichnisse input PDFs, generated reports and
//! downloaded ZIP archive are copied into the configured canonical locations;
//! legacy files are never modified or moved.

use std::fs;
use std::path::{Path, PathBuf};

use glue_core::config::{Config, Role};
use glue_core::migrate::{
    copy_file, require_source_dir, require_source_file, snapshot_sqlite, CopyOutcome, CopyStatus,
    CopyTotals, MigrateError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::db::{Capabilities, ScasDb, ScasError};
use crate::status::ScasPaths;

/// Options for [`migrate_scas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScasMigrationOptions {
    /// Canonical legacy `scas.db` (typically `<hub-state>/scas/scas.db`).
    pub source_database: PathBuf,
    /// Legacy `update.log` (typically `<hub-state>/scas/update.log`).
    pub source_update_log: Option<PathBuf>,
    /// Directory containing downloaded legacy SCAS ZIP archives.
    pub source_archive_dir: Option<PathBuf>,
    /// Legacy AIS/Verzeichnisse input directory (`AIS_N2.pdf`,
    /// `Verzeichnisse.pdf`).
    pub source_ais_dir: Option<PathBuf>,
    /// Legacy generated reports directory (`latest.md`, `latest.json`, ...).
    pub source_reports_dir: Option<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
}

/// Typed errors from SCAS state migration.
#[derive(Debug, Error)]
pub enum ScasMigrateError {
    #[error(transparent)]
    Migrate(#[from] MigrateError),

    #[error(transparent)]
    Db(#[from] ScasError),

    #[error("SCAS migration validation failed: {0}")]
    Validation(String),

    #[error("cannot read directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Database snapshot summary in a SCAS migration report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasDatabaseMigration {
    pub source: PathBuf,
    pub target: PathBuf,
    pub status: CopyStatus,
    pub bytes: u64,
    pub documents: u64,
    pub tests: u64,
    pub links: u64,
    pub ais_refinements: u64,
    pub has_ais_tables: bool,
}

/// Single-file migration summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasFileMigration {
    pub source: PathBuf,
    pub target: PathBuf,
    pub outcome: CopyOutcome,
}

/// Serializable result of a SCAS state migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasMigrationReport {
    pub role: String,
    pub dry_run: bool,
    pub database: ScasDatabaseMigration,
    pub update_log: Option<ScasFileMigration>,
    pub archive: CopyTotals,
    pub archive_target: PathBuf,
    pub ais: CopyTotals,
    pub ais_target: PathBuf,
    pub reports: CopyTotals,
    pub reports_target: PathBuf,
    pub warnings: Vec<String>,
}

fn list_sorted_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, ScasMigrateError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| ScasMigrateError::ReadDir {
        path: dir.to_path_buf(),
        source,
    })? {
        entries.push(entry.map_err(|source| ScasMigrateError::ReadDir {
            path: dir.to_path_buf(),
            source,
        })?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn validate_db(path: &Path) -> Result<(Capabilities, ScasCountsReport), ScasMigrateError> {
    let db = ScasDb::open(path)?;
    let capabilities = db.capabilities()?;
    if !capabilities.has_core_tables() {
        return Err(ScasMigrateError::Validation(format!(
            "database {} is missing core SCAS tables (doc/test/test_to_doc)",
            path.display()
        )));
    }
    let counts = ScasCountsReport {
        documents: db.document_count()?,
        tests: db.test_count()?,
        links: db.link_count()?,
        ais_refinements: db.ais_refinement_count()?,
    };
    Ok((capabilities, counts))
}

struct ScasCountsReport {
    documents: u64,
    tests: u64,
    links: u64,
    ais_refinements: u64,
}

#[allow(clippy::too_many_arguments)]
fn copy_regular_files(
    source_dir: &Path,
    target_dir: &Path,
    include: impl Fn(&str) -> bool,
    overwrite: bool,
    dry_run: bool,
    totals: &mut CopyTotals,
    warnings: &mut Vec<String>,
    label: &str,
) -> Result<(), ScasMigrateError> {
    require_source_dir(source_dir, label)?;
    if !dry_run {
        fs::create_dir_all(target_dir).map_err(|source| {
            ScasMigrateError::Validation(format!(
                "cannot create target directory {}: {source}",
                target_dir.display()
            ))
        })?;
    }
    for entry in list_sorted_entries(source_dir)? {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            warnings.push(format!("{label}: skipped non-UTF-8 entry"));
            continue;
        };
        if name_text.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|source| ScasMigrateError::ReadDir {
            path: path.clone(),
            source,
        })?;
        if metadata.file_type().is_dir() {
            if name_text == "etsi" && label == "SCAS archive" {
                warnings.push(
                    "SCAS archive: legacy etsi/ cache directory is not migrated; the new pipeline refreshes cached PDFs"
                        .to_owned(),
                );
            } else {
                warnings.push(format!("{label}: skipped directory `{name_text}`"));
            }
            continue;
        }
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            warnings.push(format!("{label}: skipped non-regular entry `{name_text}`"));
            continue;
        }
        if !include(name_text) {
            continue;
        }
        let target = target_dir.join(name_text);
        let outcome = copy_file(&path, &target, overwrite, dry_run)?;
        totals.record(outcome);
    }
    Ok(())
}

/// Migrates legacy SCAS state into the configured SCAS role state.
pub fn migrate_scas(
    config: &Config,
    options: &ScasMigrationOptions,
) -> Result<ScasMigrationReport, ScasMigrateError> {
    if config.role != Role::Scas {
        return Err(ScasMigrateError::Validation(format!(
            "SCAS migration requires a role `scas` configuration, got `{}`",
            config.role
        )));
    }
    // Target paths come from the Glue role configuration; legacy
    // `SCAS_DB`/`SCAS_UPDATE_LOG` process environment overrides are ignored.
    let paths: ScasPaths = ScasPaths::from_config(config);

    require_source_file(&options.source_database)?;
    let (source_caps, source_counts) = validate_db(&options.source_database)?;
    let snapshot = snapshot_sqlite(
        &options.source_database,
        &paths.database_path,
        options.overwrite,
        options.dry_run,
    )?;
    let (database_target, counts) = if options.dry_run {
        (source_caps, source_counts)
    } else {
        let (caps, counts) = validate_db(&paths.database_path)?;
        (caps, counts)
    };

    let update_log = match &options.source_update_log {
        Some(source) => {
            let outcome = copy_file(
                source,
                &paths.update_log_path,
                options.overwrite,
                options.dry_run,
            )?;
            Some(ScasFileMigration {
                source: source.clone(),
                target: paths.update_log_path.clone(),
                outcome,
            })
        }
        None => None,
    };

    let mut warnings = Vec::new();
    let mut archive = CopyTotals::default();
    if let Some(source_archive) = &options.source_archive_dir {
        copy_regular_files(
            source_archive,
            &paths.archive_dir,
            |name| name.to_ascii_lowercase().ends_with(".zip"),
            options.overwrite,
            options.dry_run,
            &mut archive,
            &mut warnings,
            "SCAS archive",
        )?;
    }

    let ais_target = paths.state_dir.join("ais");
    let mut ais = CopyTotals::default();
    if let Some(source_ais) = &options.source_ais_dir {
        copy_regular_files(
            source_ais,
            &ais_target,
            |_| true,
            options.overwrite,
            options.dry_run,
            &mut ais,
            &mut warnings,
            "SCAS AIS inputs",
        )?;
    }

    let mut reports = CopyTotals::default();
    if let Some(source_reports) = &options.source_reports_dir {
        copy_regular_files(
            source_reports,
            &paths.reports_dir,
            |_| true,
            options.overwrite,
            options.dry_run,
            &mut reports,
            &mut warnings,
            "SCAS reports",
        )?;
    }

    Ok(ScasMigrationReport {
        role: "scas".to_owned(),
        dry_run: options.dry_run,
        database: ScasDatabaseMigration {
            source: options.source_database.clone(),
            target: paths.database_path.clone(),
            status: snapshot.status,
            bytes: snapshot.bytes,
            documents: counts.documents,
            tests: counts.tests,
            links: counts.links,
            ais_refinements: counts.ais_refinements,
            has_ais_tables: database_target.has_any_ais_tables(),
        },
        update_log,
        archive,
        archive_target: paths.archive_dir,
        ais,
        ais_target,
        reports,
        reports_target: paths.reports_dir,
        warnings,
    })
}
