//! Migration of legacy 3GPP Stats state into the configured Stats role state.
//!
//! The legacy data directory (default `GPPSTATS_DATA_DIR`, usually the
//! `3gpp_stats` checkout on production hosts) contains immutable portal
//! snapshots (`raw/` or `cache/`), the canonical SQLite database
//! (`db/3gpp.sqlite`), meeting workbooks plus `meetings.toml`, optional
//! resolution review/override CSVs and generated chart/GIF outputs. Every
//! legacy path is read-only; target writes are atomic and validated.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::config::{Config, Role};
use glue_core::migrate::{
    copy_file, require_source_dir, require_source_file, snapshot_sqlite, CopyOutcome, CopyStatus,
    CopyTotals, MigrateError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::artifacts::validate_relative_path;
use crate::db::{validate_stats_database, StatsDatabaseValidation, StatsDbError};
use crate::operations::StatsOpsError;
use crate::resolve::{ResolveError, Resolver};
use crate::runs::{RunError, SkippedLegacyFile, MAX_LEGACY_DEPTH};
use crate::runtime::StatsRuntime;
use crate::sa3::{read_registry, MeetingEntry, Sa3Error, TdocWorkbook};
use crate::settings::{EnvMap, StatsSettings};

/// Maximum bytes read for one legacy artifact import (same as run artifacts).
const SUPPORTED_ARTIFACT_EXTENSIONS: [&str; 7] =
    ["png", "gif", "txt", "csv", "json", "md", "markdown"];

/// Options for [`migrate_stats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsMigrationOptions {
    /// Legacy Stats data directory.
    pub source_root: PathBuf,
    /// Explicit snapshot directory; defaults to `<root>/raw` when present,
    /// otherwise `<root>/cache`.
    pub source_snapshots_dir: Option<PathBuf>,
    /// Explicit legacy SQLite database; defaults to `<root>/db/3gpp.sqlite`.
    pub source_database: Option<PathBuf>,
    /// Directory containing workbooks/registry; defaults to `<root>`.
    pub source_workbooks_dir: Option<PathBuf>,
    /// Explicit legacy `meetings.toml`; defaults to
    /// `<source_workbooks_dir>/meetings.toml` when present.
    pub source_registry: Option<PathBuf>,
    /// Explicit resolution review/overrides directory; defaults to the first
    /// existing candidate of `<root>/resolution`, `<root>/resolve` or
    /// `<root>/gpp_stats/resolve`.
    pub source_resolution_dir: Option<PathBuf>,
    /// Explicit legacy output directory to import; when omitted, chart/GIF
    /// outputs are curated from `<root>` top-level images plus matching
    /// `.txt` sidecars and from `<root>/out`.
    pub source_artifacts_dir: Option<PathBuf>,
    /// Import legacy outputs as an immutable imported run (default from CLI).
    pub import_artifacts: bool,
    pub dry_run: bool,
    pub overwrite: bool,
    /// Timestamp recorded for the imported run (tests inject a fixed value).
    pub created_at: Option<DateTime<Utc>>,
}

impl StatsMigrationOptions {
    /// Default options for `source_root`, importing artifacts when found.
    pub fn with_source_root(source_root: impl Into<PathBuf>) -> Self {
        Self {
            source_root: source_root.into(),
            source_snapshots_dir: None,
            source_database: None,
            source_workbooks_dir: None,
            source_registry: None,
            source_resolution_dir: None,
            source_artifacts_dir: None,
            import_artifacts: true,
            dry_run: false,
            overwrite: false,
            created_at: None,
        }
    }
}

/// Typed errors from Stats state migration.
#[derive(Debug, Error)]
pub enum StatsMigrateError {
    #[error(transparent)]
    Migrate(#[from] MigrateError),

    #[error(transparent)]
    Db(#[from] StatsDbError),

    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    #[error(transparent)]
    Run(#[from] RunError),

    #[error(transparent)]
    Resolve(#[from] ResolveError),

    #[error(transparent)]
    Ops(Box<StatsOpsError>),

    #[error("Stats migration validation failed: {0}")]
    Validation(String),

    #[error("cannot read directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl From<StatsOpsError> for StatsMigrateError {
    fn from(error: StatsOpsError) -> Self {
        Self::Ops(Box::new(error))
    }
}

/// Database snapshot summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsDatabaseMigration {
    pub source: PathBuf,
    pub target: PathBuf,
    pub status: CopyStatus,
    pub bytes: u64,
    pub meetings: u64,
    pub persons: u64,
    pub orgs: u64,
    pub org_aliases: u64,
    pub org_ownership: u64,
    pub attendance: u64,
    pub snapshots: u64,
    pub fetch_log: u64,
}

/// Single copied file (registry or generated manifest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsFileMigration {
    pub source: PathBuf,
    pub target: PathBuf,
    pub outcome: CopyOutcome,
}

/// Imported legacy artifacts run summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsArtifactsMigration {
    pub source: PathBuf,
    pub run_id: Option<String>,
    pub created: bool,
    pub planned_files: u64,
    pub artifact_count: u64,
    pub artifact_bytes: u64,
    pub skipped_count: u64,
    pub digest: Option<String>,
}

/// Serializable result of a Stats state migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsMigrationReport {
    pub role: String,
    pub dry_run: bool,
    pub source_root: PathBuf,
    pub database: StatsDatabaseMigration,
    pub snapshots: CopyTotals,
    pub snapshots_target: PathBuf,
    pub registry: Option<StatsFileMigration>,
    pub workbooks: CopyTotals,
    pub workbooks_target: PathBuf,
    pub resolution: CopyTotals,
    pub resolution_target: PathBuf,
    pub artifacts: Option<StatsArtifactsMigration>,
    pub warnings: Vec<String>,
}

fn list_sorted_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, StatsMigrateError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| StatsMigrateError::ReadDir {
        path: dir.to_path_buf(),
        source,
    })? {
        entries.push(entry.map_err(|source| StatsMigrateError::ReadDir {
            path: dir.to_path_buf(),
            source,
        })?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn is_supported_artifact_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .map(|ext| SUPPORTED_ARTIFACT_EXTENSIONS.contains(&ext.as_str()))
        .unwrap_or(false)
}

fn db_summary(validation: &StatsDatabaseValidation) -> (u64, u64, u64, u64, u64, u64, u64, u64) {
    (
        validation.meeting_count,
        validation.person_count,
        validation.org_count,
        validation.org_alias_count,
        validation.org_ownership_count,
        validation.attendance_count,
        validation.snapshot_count,
        validation.fetch_log_count,
    )
}

fn resolve_optional_dir(candidate: PathBuf) -> Option<PathBuf> {
    candidate.is_dir().then_some(candidate)
}

fn scan_snapshot_files(
    source_dir: &Path,
    target_dir: &Path,
    overwrite: bool,
    dry_run: bool,
    totals: &mut CopyTotals,
    warnings: &mut Vec<String>,
) -> Result<(), StatsMigrateError> {
    require_source_dir(source_dir, "Stats snapshots")?;
    if !dry_run {
        fs::create_dir_all(target_dir).map_err(|source| StatsMigrateError::ReadDir {
            path: target_dir.to_path_buf(),
            source,
        })?;
    }
    for entry in list_sorted_entries(source_dir)? {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            warnings.push("Stats snapshots: skipped non-UTF-8 entry".to_owned());
            continue;
        };
        if name_text.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| StatsMigrateError::ReadDir {
                path: path.clone(),
                source,
            })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            warnings.push(format!(
                "Stats snapshots: skipped non-regular entry `{name_text}`"
            ));
            continue;
        }
        let outcome = copy_file(&path, &target_dir.join(name_text), overwrite, dry_run)?;
        totals.record(outcome);
    }
    Ok(())
}

fn is_safe_relative_file(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn current_utc() -> DateTime<Utc> {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"))
}

fn registry_entries(
    workbooks_dir: &Path,
    registry: Option<&Path>,
) -> Result<Vec<MeetingEntry>, StatsMigrateError> {
    match read_registry(workbooks_dir, registry) {
        Ok(entries) => Ok(entries),
        Err(Sa3Error::NoMeetings { .. }) => Ok(Vec::new()),
        Err(error) => Err(StatsMigrateError::Sa3(error)),
    }
}

fn collect_artifact_tree(
    directory: &Path,
    prefix: &str,
    depth: usize,
    files: &mut BTreeMap<String, Vec<u8>>,
    skipped: &mut Vec<SkippedLegacyFile>,
) -> Result<(), StatsMigrateError> {
    if depth > MAX_LEGACY_DEPTH {
        skipped.push(SkippedLegacyFile {
            path: prefix.to_owned(),
            reason: "too_deep".to_owned(),
        });
        return Ok(());
    }
    for entry in list_sorted_entries(directory)? {
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            skipped.push(SkippedLegacyFile {
                path: os_name.to_string_lossy().into_owned(),
                reason: "non_utf8_path".to_owned(),
            });
            continue;
        };
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if name.starts_with('.') {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "hidden".to_owned(),
            });
            continue;
        }
        if validate_relative_path(&relative).is_err() {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "invalid_path".to_owned(),
            });
            continue;
        }
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| StatsMigrateError::ReadDir {
                path: path.clone(),
                source,
            })?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "symlink".to_owned(),
            });
            continue;
        }
        if file_type.is_dir() {
            collect_artifact_tree(&path, &relative, depth + 1, files, skipped)?;
            continue;
        }
        if !file_type.is_file() {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "not_regular_file".to_owned(),
            });
            continue;
        }
        if !is_supported_artifact_extension(&relative) {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "unsupported_extension".to_owned(),
            });
            continue;
        }
        let bytes = fs::read(&path).map_err(|source| StatsMigrateError::ReadDir {
            path: path.clone(),
            source,
        })?;
        files.insert(relative, bytes);
    }
    Ok(())
}

fn collect_curated_artifacts(
    root: &Path,
    explicit_dir: Option<&Path>,
    files: &mut BTreeMap<String, Vec<u8>>,
    skipped: &mut Vec<SkippedLegacyFile>,
) -> Result<(), StatsMigrateError> {
    if let Some(dir) = explicit_dir {
        require_source_dir(dir, "Stats artifacts")?;
        return collect_artifact_tree(dir, "", 0, files, skipped);
    }
    let mut image_names = BTreeSet::new();
    let mut root_files = Vec::new();
    for entry in list_sorted_entries(root)? {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            continue;
        };
        if name_text.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| StatsMigrateError::ReadDir {
                path: path.clone(),
                source,
            })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        root_files.push((name_text.to_owned(), path));
        let extension = Path::new(name_text)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(extension.as_deref(), Some("png" | "gif")) {
            image_names.insert(name_text.to_owned());
        }
    }
    let mut sidecar_names = BTreeSet::new();
    for image in &image_names {
        if let Some(stem) = Path::new(image).file_stem().and_then(|stem| stem.to_str()) {
            sidecar_names.insert(format!("{stem}.txt"));
        }
        sidecar_names.insert(format!("{image}.txt"));
    }
    for (name, path) in root_files {
        let is_image = image_names.contains(&name);
        let is_sidecar = name.ends_with(".txt") && sidecar_names.contains(&name);
        if !is_image && !is_sidecar {
            continue;
        }
        if validate_relative_path(&name).is_err() {
            continue;
        }
        let bytes = fs::read(&path).map_err(|source| StatsMigrateError::ReadDir {
            path: path.clone(),
            source,
        })?;
        files.insert(name, bytes);
    }
    let out_dir = root.join("out");
    if out_dir.is_dir() {
        collect_artifact_tree(&out_dir, "out", 0, files, skipped)?;
    }
    Ok(())
}

fn validate_meeting_workbook(path: &Path) -> Result<(), StatsMigrateError> {
    TdocWorkbook::load(path).map(|_| ()).map_err(|error| {
        StatsMigrateError::Validation(format!(
            "legacy Stats workbook {} is not a valid meeting workbook: {error}",
            path.display()
        ))
    })
}

/// Migrates legacy Stats state into the configured Stats role state.
pub fn migrate_stats(
    config: &Config,
    options: &StatsMigrationOptions,
) -> Result<StatsMigrationReport, StatsMigrateError> {
    if config.role != Role::Stats {
        return Err(StatsMigrateError::Validation(format!(
            "Stats migration requires a role `stats` configuration, got `{}`",
            config.role
        )));
    }
    let settings = StatsSettings::from_config_and_env(config, &EnvMap::new());
    let paths = &settings.paths;

    require_source_dir(&options.source_root, "Stats data directory")?;
    let root = &options.source_root;
    let mut warnings = Vec::new();

    let database_source = options
        .source_database
        .clone()
        .unwrap_or_else(|| root.join("db").join("3gpp.sqlite"));
    require_source_file(&database_source)?;
    let source_validation = validate_stats_database(&database_source)?;
    let snapshot_outcome = snapshot_sqlite(
        &database_source,
        &paths.database_path,
        options.overwrite,
        options.dry_run,
    )?;
    let validation = if options.dry_run {
        source_validation
    } else {
        validate_stats_database(&paths.database_path)?
    };
    let (
        meetings,
        persons,
        orgs,
        org_aliases,
        org_ownership,
        attendance,
        snap_row_count,
        fetch_log,
    ) = db_summary(&validation);

    let snapshots_source = match &options.source_snapshots_dir {
        Some(path) => Some(path.clone()),
        None => resolve_optional_dir(root.join("raw"))
            .or_else(|| resolve_optional_dir(root.join("cache"))),
    };
    let mut snapshots = CopyTotals::default();
    if let Some(source) = &snapshots_source {
        scan_snapshot_files(
            source,
            &paths.snapshots_dir,
            options.overwrite,
            options.dry_run,
            &mut snapshots,
            &mut warnings,
        )?;
    } else {
        warnings.push("no legacy Stats snapshots directory (raw/ or cache/) was found".to_owned());
    }

    // Workbooks and registry.
    let workbooks_source = options
        .source_workbooks_dir
        .clone()
        .unwrap_or_else(|| root.clone());
    require_source_dir(&workbooks_source, "Stats workbooks directory")?;
    let registry_source = match &options.source_registry {
        Some(path) => {
            require_source_file(path)?;
            Some(path.clone())
        }
        None => {
            let candidate = workbooks_source.join("meetings.toml");
            candidate.is_file().then_some(candidate)
        }
    };
    if registry_source.is_none() {
        warnings.push(
            "no legacy meetings.toml registry found; migrating discovered fallback workbooks"
                .to_owned(),
        );
    }
    let entries = registry_entries(&workbooks_source, registry_source.as_deref())?;
    let workbook_files: BTreeSet<PathBuf> =
        entries.iter().map(|entry| entry.file.clone()).collect();
    let mut workbooks = CopyTotals::default();
    if !options.dry_run {
        fs::create_dir_all(&paths.workbooks_dir).map_err(|source| StatsMigrateError::ReadDir {
            path: paths.workbooks_dir.clone(),
            source,
        })?;
    }
    for relative in &workbook_files {
        if !is_safe_relative_file(relative) {
            return Err(StatsMigrateError::Validation(format!(
                "registry workbook path {} must be a relative path without `.`/`..`",
                relative.display()
            )));
        }
        let source = workbooks_source.join(relative);
        if !source.is_file() {
            warnings.push(format!(
                "registered legacy workbook {} is missing; left missing in migrated registry",
                source.display()
            ));
            continue;
        }
        validate_meeting_workbook(&source)?;
        let target = paths.workbooks_dir.join(relative);
        let outcome = copy_file(&source, &target, options.overwrite, options.dry_run)?;
        workbooks.record(outcome);
    }
    let registry = match &registry_source {
        Some(source) => {
            let outcome = copy_file(
                source,
                &paths.registry_path,
                options.overwrite,
                options.dry_run,
            )?;
            Some(StatsFileMigration {
                source: source.clone(),
                target: paths.registry_path.clone(),
                outcome,
            })
        }
        None => None,
    };
    if !options.dry_run {
        // Validate the migrated registry/workbook layer using the same loader
        // the Stats runtime uses.
        let migrated_entries = registry_entries(&paths.workbooks_dir, Some(&paths.registry_path))?;
        if migrated_entries.len() != entries.len() {
            return Err(StatsMigrateError::Validation(format!(
                "migrated registry has {} entries but legacy registry had {}",
                migrated_entries.len(),
                entries.len()
            )));
        }
        for entry in &migrated_entries {
            let target = entry.resolve_path(&paths.workbooks_dir);
            if target.is_file() {
                validate_meeting_workbook(&target)?;
            }
        }
    }

    // Resolution files.
    let resolution_source = match &options.source_resolution_dir {
        Some(path) => Some(path.clone()),
        None => [
            root.join("resolution"),
            root.join("resolve"),
            root.join("gpp_stats").join("resolve"),
        ]
        .into_iter()
        .find_map(resolve_optional_dir),
    };
    let mut resolution = CopyTotals::default();
    if let Some(source) = &resolution_source {
        require_source_dir(source, "Stats resolution directory")?;
        if !options.dry_run {
            fs::create_dir_all(&paths.resolution_dir).map_err(|source| {
                StatsMigrateError::ReadDir {
                    path: paths.resolution_dir.clone(),
                    source,
                }
            })?;
        }
        for name in ["review.csv", "overrides.csv"] {
            let source_file = source.join(name);
            if !source_file.is_file() {
                continue;
            }
            if name == "overrides.csv" {
                Resolver::new(Some(&source_file))?;
            }
            let target = paths.resolution_dir.join(name);
            let outcome = copy_file(&source_file, &target, options.overwrite, options.dry_run)?;
            resolution.record(outcome);
        }
        if resolution.planned == 0 && resolution.skipped == 0 && !options.dry_run {
            warnings.push(
                "legacy resolution directory contained neither review.csv nor overrides.csv"
                    .to_owned(),
            );
        }
    }

    // Artifacts / legacy output import.
    let mut artifacts_report = None;
    if options.import_artifacts {
        let mut files = BTreeMap::new();
        let mut skipped = Vec::new();
        collect_curated_artifacts(
            root,
            options.source_artifacts_dir.as_deref(),
            &mut files,
            &mut skipped,
        )?;
        skipped.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.reason.cmp(&right.reason))
        });
        if files.is_empty() {
            warnings.push("no legacy Stats artifacts were found to import".to_owned());
        } else {
            let planned_files = files.len() as u64;
            let planned_bytes: u64 = files.values().fold(0_u64, |total, bytes| {
                total.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
            });
            let artifact_source = options
                .source_artifacts_dir
                .clone()
                .unwrap_or_else(|| root.clone());
            if options.dry_run {
                artifacts_report = Some(StatsArtifactsMigration {
                    source: artifact_source,
                    run_id: None,
                    created: false,
                    planned_files,
                    artifact_count: 0,
                    artifact_bytes: planned_bytes,
                    skipped_count: skipped.len() as u64,
                    digest: None,
                });
            } else {
                let runtime = StatsRuntime::from_settings(settings.clone())?;
                let report = runtime.run_store().import_legacy_file_map(
                    &artifact_source,
                    files,
                    skipped,
                    Some("legacy-stats"),
                    options.created_at.unwrap_or_else(current_utc),
                )?;
                artifacts_report = Some(StatsArtifactsMigration {
                    source: report.source_dir,
                    run_id: Some(report.run.run_id),
                    created: report.created,
                    planned_files,
                    artifact_count: report.artifacts.len() as u64,
                    artifact_bytes: report.artifact_bytes,
                    skipped_count: report.skipped.len() as u64,
                    digest: Some(report.content_sha256),
                });
                runtime.shutdown();
            }
        }
    }

    Ok(StatsMigrationReport {
        role: "stats".to_owned(),
        dry_run: options.dry_run,
        source_root: root.clone(),
        database: StatsDatabaseMigration {
            source: database_source,
            target: paths.database_path.clone(),
            status: snapshot_outcome.status,
            bytes: snapshot_outcome.bytes,
            meetings,
            persons,
            orgs,
            org_aliases,
            org_ownership,
            attendance,
            snapshots: snap_row_count,
            fetch_log,
        },
        snapshots,
        snapshots_target: paths.snapshots_dir.clone(),
        registry,
        workbooks,
        workbooks_target: paths.workbooks_dir.clone(),
        resolution,
        resolution_target: paths.resolution_dir.clone(),
        artifacts: artifacts_report,
        warnings,
    })
}
