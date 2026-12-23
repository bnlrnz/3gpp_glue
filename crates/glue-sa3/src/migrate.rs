//! Migration of legacy SA3 Document Manager working-directory state into the
//! SA3 role's configured state directories.
//!
//! Legacy cached index workbooks (`meeting_index_<meeting>.xlsx`) are copied
//! into `workbooks_dir` and accompanied by deterministic cache manifests
//! (`source = fallback`, legacy mtime recorded as the cache/remote time).
//! Downloaded documents under `<legacy>/downloads` are copied into
//! `downloads_dir`. Legacy files are only read.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::config::{Config, Role};
use glue_core::fs::atomic_write_create_parents;
use glue_core::migrate::{
    copy_file, modified_utc, require_source_dir, sha256_file, CopyOutcome, CopyStatus, CopyTotals,
    MigrateError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{normalize_meeting_identifier, INDEX_FILE_PREFIX, INDEX_FILE_SUFFIX};
use crate::index_cache::{
    manifest_bytes, IndexCacheError, IndexManifest, IndexSource, MANIFEST_SCHEMA_VERSION,
};
use crate::model::Sa3Error;
use crate::paths::Sa3Paths;
use crate::workbook::{Sa3IndexWorkbook, WorkbookIndexError};

/// Options for [`migrate_sa3`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sa3MigrationOptions {
    /// Legacy SA3 working directory containing `meeting_index_*.xlsx` and an
    /// optional `downloads/` directory.
    pub source_dir: PathBuf,
    pub dry_run: bool,
    pub overwrite: bool,
}

/// Typed errors from SA3 state migration.
#[derive(Debug, Error)]
pub enum Sa3MigrateError {
    #[error(transparent)]
    Migrate(#[from] MigrateError),

    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    #[error(transparent)]
    Manifest(#[from] IndexCacheError),

    #[error(transparent)]
    Workbook(#[from] WorkbookIndexError),

    #[error("SA3 migration validation failed: {0}")]
    Validation(String),

    #[error("cannot read directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Serializable result of a SA3 state migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3MigrationReport {
    pub role: String,
    pub dry_run: bool,
    pub source_dir: PathBuf,
    pub target_workbooks_dir: PathBuf,
    pub target_downloads_dir: PathBuf,
    pub workbooks: CopyTotals,
    pub manifests: CopyTotals,
    pub downloads: CopyTotals,
    pub workbooks_validated: u64,
    pub warnings: Vec<String>,
}

fn list_sorted_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, Sa3MigrateError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| Sa3MigrateError::ReadDir {
        path: dir.to_path_buf(),
        source,
    })? {
        entries.push(entry.map_err(|source| Sa3MigrateError::ReadDir {
            path: dir.to_path_buf(),
            source,
        })?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn write_derived_file(
    target: &Path,
    bytes: &[u8],
    overwrite: bool,
    dry_run: bool,
) -> Result<CopyOutcome, Sa3MigrateError> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(MigrateError::UnsafeTarget {
                    path: target.to_path_buf(),
                }
                .into());
            }
            if let Ok(existing) = fs::read(target) {
                if existing == bytes {
                    return Ok(CopyOutcome {
                        status: CopyStatus::SkippedIdentical,
                        bytes: bytes.len() as u64,
                    });
                }
                if !overwrite {
                    return Err(MigrateError::TargetConflict {
                        path: target.to_path_buf(),
                    }
                    .into());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(Sa3MigrateError::Validation(format!(
                "cannot inspect manifest target {}: {source}",
                target.display()
            )))
        }
    }
    if dry_run {
        return Ok(CopyOutcome {
            status: CopyStatus::WouldCopy,
            bytes: bytes.len() as u64,
        });
    }
    atomic_write_create_parents(target, bytes).map_err(|error| {
        Sa3MigrateError::Validation(format!(
            "cannot write manifest {}: {error}",
            target.display()
        ))
    })?;
    Ok(CopyOutcome {
        status: CopyStatus::Copied,
        bytes: bytes.len() as u64,
    })
}

fn validate_workbook(path: &Path) -> Result<(), Sa3MigrateError> {
    Sa3IndexWorkbook::load_path(path)?;
    Ok(())
}

/// Migrates legacy SA3 cached meeting indexes and downloads into the configured
/// SA3 role state.
pub fn migrate_sa3(
    config: &Config,
    options: &Sa3MigrationOptions,
) -> Result<Sa3MigrationReport, Sa3MigrateError> {
    if config.role != Role::Sa3 {
        return Err(Sa3MigrateError::Validation(format!(
            "SA3 migration requires a role `sa3` configuration, got `{}`",
            config.role
        )));
    }
    let paths = Sa3Paths::from_config(config);
    require_source_dir(&options.source_dir, "SA3 legacy directory")?;

    let mut warnings = Vec::new();
    let mut workbooks = CopyTotals::default();
    let mut manifests = CopyTotals::default();
    let mut workbooks_validated = 0_u64;

    if !options.dry_run {
        fs::create_dir_all(&paths.workbooks_dir).map_err(|source| {
            Sa3MigrateError::Validation(format!(
                "cannot create target workbooks directory {}: {source}",
                paths.workbooks_dir.display()
            ))
        })?;
    }

    for entry in list_sorted_entries(&options.source_dir)? {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            warnings.push("skipped non-UTF-8 entry in legacy SA3 directory".to_owned());
            continue;
        };
        let Some(raw_meeting) = name_text
            .strip_prefix(INDEX_FILE_PREFIX)
            .and_then(|rest| rest.strip_suffix(INDEX_FILE_SUFFIX))
        else {
            continue;
        };
        let meeting = normalize_meeting_identifier(raw_meeting).map_err(|_| {
            Sa3MigrateError::Validation(format!(
                "invalid meeting identifier in legacy workbook filename `{name_text}`"
            ))
        })?;
        if meeting != raw_meeting {
            return Err(Sa3MigrateError::Validation(format!(
                "legacy workbook filename `{name_text}` is not a canonical meeting cache name"
            )));
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|source| Sa3MigrateError::ReadDir {
            path: path.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            warnings.push(format!(
                "skipped non-regular legacy index entry `{name_text}`"
            ));
            continue;
        }

        let normalized = normalize_meeting_identifier(&meeting)?;
        validate_workbook(&path)?;
        let local_filename = format!("{INDEX_FILE_PREFIX}{normalized}{INDEX_FILE_SUFFIX}");
        let target_workbook = paths.workbooks_dir.join(&local_filename);
        let outcome = copy_file(&path, &target_workbook, options.overwrite, options.dry_run)?;
        workbooks.record(outcome);

        let source_mtime = modified_utc(&path)
            .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"));
        let sha256 = sha256_file(&path)?;
        let size_bytes = metadata.len();
        let manifest = IndexManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            meeting: normalized.clone(),
            local_filename: local_filename.clone(),
            remote_filename: None,
            remote_mtime: Some(source_mtime),
            size_bytes,
            sha256,
            updated_at: source_mtime,
            source: IndexSource::Fallback,
            original_filename: None,
        };
        manifest
            .validate(&normalized, &local_filename)
            .map_err(Sa3MigrateError::Validation)?;
        let bytes = manifest_bytes(&manifest)?;
        let manifest_target = paths
            .workbooks_dir
            .join(format!("{INDEX_FILE_PREFIX}{normalized}.manifest.json"));
        let manifest_outcome =
            write_derived_file(&manifest_target, &bytes, options.overwrite, options.dry_run)?;
        manifests.record(manifest_outcome);

        if options.dry_run {
            workbooks_validated += 1;
        } else {
            validate_workbook(&target_workbook)?;
            let manifest_path = paths
                .workbooks_dir
                .join(format!("{INDEX_FILE_PREFIX}{normalized}.manifest.json"));
            let loaded = crate::index_cache::load_manifest(&paths, &normalized)?;
            if loaded.sha256 != manifest.sha256 || loaded.size_bytes != manifest.size_bytes {
                return Err(Sa3MigrateError::Validation(format!(
                    "manifest validation mismatch for {}",
                    manifest_path.display()
                )));
            }
            workbooks_validated += 1;
        }
    }

    let mut downloads = CopyTotals::default();
    let source_downloads = options.source_dir.join("downloads");
    if source_downloads.is_dir() {
        if !options.dry_run {
            fs::create_dir_all(&paths.downloads_dir).map_err(|source| {
                Sa3MigrateError::Validation(format!(
                    "cannot create target downloads directory {}: {source}",
                    paths.downloads_dir.display()
                ))
            })?;
        }
        for entry in list_sorted_entries(&source_downloads)? {
            let name = entry.file_name();
            let Some(name_text) = name.to_str() else {
                warnings.push("skipped non-UTF-8 entry in legacy SA3 downloads".to_owned());
                continue;
            };
            if name_text.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let metadata =
                fs::symlink_metadata(&path).map_err(|source| Sa3MigrateError::ReadDir {
                    path: path.clone(),
                    source,
                })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                warnings.push(format!(
                    "skipped non-regular legacy download entry `{name_text}`"
                ));
                continue;
            }
            let target = paths.downloads_dir.join(name_text);
            let outcome = copy_file(&path, &target, options.overwrite, options.dry_run)?;
            downloads.record(outcome);
        }
    } else if source_downloads.exists() {
        warnings.push("legacy SA3 downloads path is not a directory; skipped".to_owned());
    }

    Ok(Sa3MigrationReport {
        role: "sa3".to_owned(),
        dry_run: options.dry_run,
        source_dir: options.source_dir.clone(),
        target_workbooks_dir: paths.workbooks_dir,
        target_downloads_dir: paths.downloads_dir,
        workbooks,
        manifests,
        downloads,
        workbooks_validated,
        warnings,
    })
}
