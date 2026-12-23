//! Specs migration from a legacy Spec Butler state directory.
//!
//! Source state is read-only: top-level archive PDF/DOC/DOCX files and the
//! legacy `data/spec_titles.json` title catalog are copied into the Specs
//! role's configured archive/catalog targets. Legacy static assets
//! (`app.js`, `style.css`, favicons) are not migrated because the Glue web
//! shell serves embedded assets. The Specs control database is intentionally
//! not imported: legacy job JSON files are retired, not resumed.

use std::fs;
use std::path::{Path, PathBuf};

use glue_3gpp::Catalog;
use glue_core::config::{Config, Role};
use glue_core::migrate::{
    copy_file, require_source_dir, require_source_file, CopyOutcome, CopyTotals, MigrateError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{EnvMap, SpecsSettings, SpecsSettingsError};
use crate::index::scan_archive_dir;

/// Options for [`migrate_specs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecsMigrationOptions {
    /// Legacy archive directory (typically `<spec-butler>/static`).
    pub source_archive: PathBuf,
    /// Legacy title catalog (typically `<spec-butler>/data/spec_titles.json`).
    /// When absent the runtime seeds its packaged catalog on first start.
    pub source_catalog: Option<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
}

/// Typed errors from Specs state migration.
#[derive(Debug, Error)]
pub enum SpecsMigrateError {
    #[error(transparent)]
    Migrate(#[from] MigrateError),

    #[error(transparent)]
    Settings(#[from] SpecsSettingsError),

    #[error("specs migration validation failed: {0}")]
    Validation(String),

    #[error("cannot read archive directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(transparent)]
    Archive(#[from] crate::index::ArchiveError),
}

/// Serializable result of a Specs state migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecsMigrationReport {
    pub role: String,
    pub dry_run: bool,
    pub source_archive: PathBuf,
    pub target_archive: PathBuf,
    pub source_catalog: Option<PathBuf>,
    pub target_catalog: PathBuf,
    pub archive: CopyTotals,
    pub catalog_copied: Option<CopyOutcome>,
    pub archive_entries: u64,
    pub catalog_entries: u64,
    pub warnings: Vec<String>,
}

fn has_archive_extension(filename: &str) -> bool {
    let Some(extension) = Path::new(filename).extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "pdf" | "doc" | "docx"
    )
}

fn load_catalog_entries(path: &Path) -> Result<u64, SpecsMigrateError> {
    require_source_file(path)?;
    let text = fs::read_to_string(path).map_err(|source| {
        SpecsMigrateError::Validation(format!("cannot read catalog {}: {source}", path.display()))
    })?;
    let catalog = Catalog::from_json_str(&text).map_err(|error| {
        SpecsMigrateError::Validation(format!("invalid catalog {}: {error}", path.display()))
    })?;
    Ok(catalog.count() as u64)
}

/// Migrates a legacy Spec Butler archive/catalog into the configured Specs
/// role state. The source directory is never modified.
pub fn migrate_specs(
    config: &Config,
    options: &SpecsMigrationOptions,
) -> Result<SpecsMigrationReport, SpecsMigrateError> {
    if config.role != Role::Specs {
        return Err(SpecsMigrateError::Validation(format!(
            "Specs migration requires a role `specs` configuration, got `{}`",
            config.role
        )));
    }
    // Use an empty environment map: target paths come from the Glue role
    // configuration, never from legacy `SPEC_BUTLER_*` environment overrides.
    let settings = SpecsSettings::from_config_and_env(config, &EnvMap::new())?;

    require_source_dir(&options.source_archive, "Specs archive")?;
    let mut warnings = Vec::new();
    let source_archive = options.source_archive.as_path();

    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry in fs::read_dir(source_archive).map_err(|source| SpecsMigrateError::ReadDir {
        path: source_archive.to_path_buf(),
        source,
    })? {
        entries.push(entry.map_err(|source| SpecsMigrateError::ReadDir {
            path: source_archive.to_path_buf(),
            source,
        })?);
    }
    entries.sort_by_key(|entry| entry.file_name());

    let source_catalog_catalog = options.source_catalog.clone();
    let source_catalog_count = match &source_catalog_catalog {
        Some(path) => load_catalog_entries(path)?,
        None => 0,
    };
    let catalog_for_scan = match &source_catalog_catalog {
        Some(path) => Catalog::load_tolerant(path).catalog,
        None => Catalog::empty(),
    };
    let source_archive_entries = scan_archive_dir(source_archive, &catalog_for_scan)?;

    let mut archive_totals = CopyTotals::default();
    if !options.dry_run {
        fs::create_dir_all(&settings.archive_dir).map_err(|source| {
            SpecsMigrateError::Validation(format!(
                "cannot create target archive directory {}: {source}",
                settings.archive_dir.display()
            ))
        })?;
    }

    for entry in entries {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            warnings.push("skipped non-UTF-8 archive entry".to_owned());
            continue;
        };
        if name_text.starts_with('.') || !has_archive_extension(name_text) {
            continue;
        }
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| SpecsMigrateError::ReadDir {
                path: path.clone(),
                source,
            })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            warnings.push(format!("skipped non-regular archive entry `{name_text}`"));
            continue;
        }
        let target = settings.archive_dir.join(name_text);
        let outcome = copy_file(&path, &target, options.overwrite, options.dry_run)?;
        archive_totals.record(outcome);
    }

    let catalog_copied = match &source_catalog_catalog {
        Some(path) => {
            let outcome = copy_file(
                path,
                &settings.catalog_path,
                options.overwrite,
                options.dry_run,
            )?;
            Some(outcome)
        }
        None => {
            warnings.push(
                "no legacy title catalog supplied; the packaged seed catalog is used if absent"
                    .to_owned(),
            );
            None
        }
    };

    let archive_entries = if options.dry_run {
        source_archive_entries.len() as u64
    } else {
        let target_scan = scan_archive_dir(&settings.archive_dir, &catalog_for_scan)?;
        if target_scan.len() != source_archive_entries.len() {
            return Err(SpecsMigrateError::Validation(format!(
                "migrated archive has {} entries but legacy archive indexed {}",
                target_scan.len(),
                source_archive_entries.len()
            )));
        }
        target_scan.len() as u64
    };

    let catalog_entries = match &source_catalog_catalog {
        Some(_path) => {
            if options.dry_run {
                source_catalog_count
            } else {
                let loaded = Catalog::load_tolerant(&settings.catalog_path);
                if loaded.error.is_some() {
                    return Err(SpecsMigrateError::Validation(format!(
                        "migrated catalog {} is invalid: {}",
                        settings.catalog_path.display(),
                        loaded.error.unwrap_or_default()
                    )));
                }
                if loaded.count as u64 != source_catalog_count {
                    return Err(SpecsMigrateError::Validation(format!(
                        "migrated catalog has {} entries but legacy catalog had {}",
                        loaded.count, source_catalog_count
                    )));
                }
                loaded.count as u64
            }
        }
        None => 0,
    };

    Ok(SpecsMigrationReport {
        role: "specs".to_owned(),
        dry_run: options.dry_run,
        source_archive: options.source_archive.clone(),
        target_archive: settings.archive_dir,
        source_catalog: source_catalog_catalog,
        target_catalog: settings.catalog_path,
        archive: archive_totals,
        catalog_copied,
        archive_entries,
        catalog_entries,
        warnings,
    })
}
