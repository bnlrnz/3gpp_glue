//! `glue migrate` legacy state migration commands.
//!
//! Migration copies legacy role state into the configured Glue role state
//! directories. Legacy directories and live legacy services are never modified
//! or stopped, so old and new variants can run in parallel for defect checks.
//! Each role migration is idempotent for files (identical targets are skipped)
//! and refuses conflicting targets unless `--overwrite` is passed.

use std::fs;
use std::path::PathBuf;

use glue_core::config::Config;
use glue_core::migrate::CopyTotals;
use glue_core::GlueError;
use glue_meetings::migrate::{migrate_meetings, MeetingsMigrationOptions};
use glue_sa3::migrate::{migrate_sa3, Sa3MigrationOptions};
use glue_scas::migrate::{migrate_scas, ScasMigrationOptions};
use glue_specs::migrate::{migrate_specs, SpecsMigrationOptions};
use glue_stats::migrate::{migrate_stats, StatsMigrationOptions};
use glue_web::hub_migrate::{migrate_hub, HubMigrationOptions};
use serde::Serialize;

use crate::CliError;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CommonArgs {
    config: Option<PathBuf>,
    dry_run: bool,
    overwrite: bool,
    json: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct SpecsArgs {
    common: CommonArgs,
    source: Option<PathBuf>,
    archive_dir: Option<PathBuf>,
    catalog: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct ScasArgs {
    common: CommonArgs,
    source: Option<PathBuf>,
    database: Option<PathBuf>,
    update_log: Option<PathBuf>,
    archive_dir: Option<PathBuf>,
    ais_dir: Option<PathBuf>,
    reports_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct StatsArgs {
    common: CommonArgs,
    source: Option<PathBuf>,
    snapshots_dir: Option<PathBuf>,
    database: Option<PathBuf>,
    workbooks_dir: Option<PathBuf>,
    registry: Option<PathBuf>,
    resolution_dir: Option<PathBuf>,
    artifacts_dir: Option<PathBuf>,
    import_artifacts: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Sa3Args {
    common: CommonArgs,
    source: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct MeetingsArgs {
    common: CommonArgs,
    source: Option<PathBuf>,
    id: Option<String>,
    slug: Option<String>,
    display_name: Option<String>,
    tags: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct HubArgs {
    common: CommonArgs,
    source: Option<PathBuf>,
    feed: Option<PathBuf>,
    daily: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum MigrateCommand {
    Specs(SpecsArgs),
    Scas(ScasArgs),
    Stats(StatsArgs),
    Sa3(Sa3Args),
    Meetings(MeetingsArgs),
    Hub(HubArgs),
}

struct ArgCursor {
    items: Vec<String>,
    index: usize,
}

impl ArgCursor {
    fn new(items: Vec<String>) -> Self {
        Self { items, index: 0 }
    }

    fn next(&mut self) -> Option<String> {
        if self.index < self.items.len() {
            let value = self.items[self.index].clone();
            self.index += 1;
            Some(value)
        } else {
            None
        }
    }
}

fn match_option<'a>(raw: &'a str, names: &[&str]) -> Option<Option<&'a str>> {
    for name in names {
        if raw == *name {
            return Some(None);
        }
        if let Some(rest) = raw.strip_prefix(name) {
            if let Some(value) = rest.strip_prefix('=') {
                return Some(Some(value));
            }
        }
    }
    None
}

fn required_value(
    cursor: &mut ArgCursor,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, CliError> {
    let value = match inline {
        Some("") => return Err(CliError::Usage(format!("missing value for `{flag}`"))),
        Some(value) => value.to_owned(),
        None => cursor
            .next()
            .ok_or_else(|| CliError::Usage(format!("missing value for `{flag}`")))?,
    };
    if value.trim().is_empty() {
        return Err(CliError::Usage(format!("missing value for `{flag}`")));
    }
    Ok(value)
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), CliError> {
    if slot.replace(value).is_some() {
        Err(CliError::Usage(format!(
            "`{flag}` specified more than once"
        )))
    } else {
        Ok(())
    }
}

fn apply_common_option(
    cursor: &mut ArgCursor,
    raw: &str,
    common: &mut CommonArgs,
) -> Result<bool, CliError> {
    if raw == "-h" || raw == "--help" {
        return Err(CliError::Help);
    }
    if let Some(inline) = match_option(raw, &["-c", "--config"]) {
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut common.config, PathBuf::from(value), raw)?;
        return Ok(true);
    }
    match raw {
        "--dry-run" => {
            common.dry_run = true;
            Ok(true)
        }
        "--overwrite" => {
            common.overwrite = true;
            Ok(true)
        }
        "--json" => {
            common.json = true;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn require_config(common: &CommonArgs) -> Result<PathBuf, CliError> {
    common
        .config
        .clone()
        .ok_or_else(|| CliError::Usage("missing `-c <config>` for `glue migrate`".to_owned()))
}

fn parse_migrate_args(args: impl IntoIterator<Item = String>) -> Result<MigrateCommand, CliError> {
    let mut cursor = ArgCursor::new(args.into_iter().collect());
    let mut common = CommonArgs::default();
    let role = loop {
        let Some(raw) = cursor.next() else {
            return Err(CliError::Usage(
                "missing migration role (expected specs, scas, stats, sa3, meetings or hub)"
                    .to_owned(),
            ));
        };
        if apply_common_option(&mut cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!(
                "unknown option `{raw}` before migration role"
            )));
        }
        break raw;
    };
    match role.as_str() {
        "specs" => parse_specs(&mut cursor, common),
        "scas" => parse_scas(&mut cursor, common),
        "stats" => parse_stats(&mut cursor, common),
        "sa3" => parse_sa3(&mut cursor, common),
        "meetings" | "mirko" => parse_meetings(&mut cursor, common),
        "hub" => parse_hub(&mut cursor, common),
        other => Err(CliError::Usage(format!(
            "unknown migration role `{other}` (expected specs, scas, stats, sa3, meetings or hub)"
        ))),
    }
}

fn parse_specs(cursor: &mut ArgCursor, mut common: CommonArgs) -> Result<MigrateCommand, CliError> {
    let mut source = None;
    let mut archive_dir = None;
    let mut catalog = None;
    while let Some(raw) = cursor.next() {
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--source", "--legacy-dir"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut source, PathBuf::from(value), "--source")?;
        } else if let Some(inline) = match_option(&raw, &["--archive-dir"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut archive_dir, PathBuf::from(value), "--archive-dir")?;
        } else if let Some(inline) = match_option(&raw, &["--catalog"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut catalog, PathBuf::from(value), "--catalog")?;
        } else {
            return Err(CliError::Usage(format!(
                "unknown option `{raw}` for `glue migrate specs`"
            )));
        }
    }
    require_config(&common)?;
    Ok(MigrateCommand::Specs(SpecsArgs {
        common,
        source,
        archive_dir,
        catalog,
    }))
}

fn parse_scas(cursor: &mut ArgCursor, mut common: CommonArgs) -> Result<MigrateCommand, CliError> {
    let mut source = None;
    let mut database = None;
    let mut update_log = None;
    let mut archive_dir = None;
    let mut ais_dir = None;
    let mut reports_dir = None;
    while let Some(raw) = cursor.next() {
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--source", "--legacy-dir"]) {
            set_once(
                &mut source,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--source",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--database"]) {
            set_once(
                &mut database,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--database",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--update-log"]) {
            set_once(
                &mut update_log,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--update-log",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--archive-dir"]) {
            set_once(
                &mut archive_dir,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--archive-dir",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--ais-dir"]) {
            set_once(
                &mut ais_dir,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--ais-dir",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--reports-dir"]) {
            set_once(
                &mut reports_dir,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--reports-dir",
            )?;
        } else {
            return Err(CliError::Usage(format!(
                "unknown option `{raw}` for `glue migrate scas`"
            )));
        }
    }
    require_config(&common)?;
    Ok(MigrateCommand::Scas(ScasArgs {
        common,
        source,
        database,
        update_log,
        archive_dir,
        ais_dir,
        reports_dir,
    }))
}

fn parse_stats(cursor: &mut ArgCursor, mut common: CommonArgs) -> Result<MigrateCommand, CliError> {
    let mut source = None;
    let mut snapshots_dir = None;
    let mut database = None;
    let mut workbooks_dir = None;
    let mut registry = None;
    let mut resolution_dir = None;
    let mut artifacts_dir = None;
    let mut import_artifacts = true;
    while let Some(raw) = cursor.next() {
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--source", "--legacy-dir"]) {
            set_once(
                &mut source,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--source",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--snapshots-dir"]) {
            set_once(
                &mut snapshots_dir,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--snapshots-dir",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--database"]) {
            set_once(
                &mut database,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--database",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--workbooks-dir"]) {
            set_once(
                &mut workbooks_dir,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--workbooks-dir",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--registry"]) {
            set_once(
                &mut registry,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--registry",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--resolution-dir"]) {
            set_once(
                &mut resolution_dir,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--resolution-dir",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--artifacts-dir"]) {
            set_once(
                &mut artifacts_dir,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--artifacts-dir",
            )?;
        } else if raw == "--no-artifacts" {
            import_artifacts = false;
        } else {
            return Err(CliError::Usage(format!(
                "unknown option `{raw}` for `glue migrate stats`"
            )));
        }
    }
    require_config(&common)?;
    Ok(MigrateCommand::Stats(StatsArgs {
        common,
        source,
        snapshots_dir,
        database,
        workbooks_dir,
        registry,
        resolution_dir,
        artifacts_dir,
        import_artifacts,
    }))
}

fn parse_sa3(cursor: &mut ArgCursor, mut common: CommonArgs) -> Result<MigrateCommand, CliError> {
    let mut source = None;
    while let Some(raw) = cursor.next() {
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--source", "--legacy-dir"]) {
            set_once(
                &mut source,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--source",
            )?;
        } else {
            return Err(CliError::Usage(format!(
                "unknown option `{raw}` for `glue migrate sa3`"
            )));
        }
    }
    require_config(&common)?;
    Ok(MigrateCommand::Sa3(Sa3Args { common, source }))
}

fn parse_meetings(
    cursor: &mut ArgCursor,
    mut common: CommonArgs,
) -> Result<MigrateCommand, CliError> {
    let mut source = None;
    let mut id = None;
    let mut slug = None;
    let mut display_name = None;
    let mut tags = Vec::new();
    while let Some(raw) = cursor.next() {
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--source", "--legacy-dir"]) {
            set_once(
                &mut source,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--source",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--id"]) {
            set_once(&mut id, required_value(cursor, inline, &raw)?, "--id")?;
        } else if let Some(inline) = match_option(&raw, &["--slug"]) {
            set_once(&mut slug, required_value(cursor, inline, &raw)?, "--slug")?;
        } else if let Some(inline) = match_option(&raw, &["--display-name"]) {
            set_once(
                &mut display_name,
                required_value(cursor, inline, &raw)?,
                "--display-name",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--tag"]) {
            let value = required_value(cursor, inline, &raw)?;
            tags.push(value);
        } else {
            return Err(CliError::Usage(format!(
                "unknown option `{raw}` for `glue migrate meetings`"
            )));
        }
    }
    require_config(&common)?;
    Ok(MigrateCommand::Meetings(MeetingsArgs {
        common,
        source,
        id,
        slug,
        display_name,
        tags,
    }))
}

fn parse_hub(cursor: &mut ArgCursor, mut common: CommonArgs) -> Result<MigrateCommand, CliError> {
    let mut source = None;
    let mut feed = None;
    let mut daily = None;
    while let Some(raw) = cursor.next() {
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--source", "--legacy-dir"]) {
            set_once(
                &mut source,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--source",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--feed"]) {
            set_once(
                &mut feed,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--feed",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--daily"]) {
            set_once(
                &mut daily,
                PathBuf::from(required_value(cursor, inline, &raw)?),
                "--daily",
            )?;
        } else {
            return Err(CliError::Usage(format!(
                "unknown option `{raw}` for `glue migrate hub`"
            )));
        }
    }
    require_config(&common)?;
    Ok(MigrateCommand::Hub(HubArgs {
        common,
        source,
        feed,
        daily,
    }))
}

fn load_config(common: &CommonArgs) -> Result<Config, CliError> {
    let path = require_config(common)?;
    Config::load(&path)
        .map_err(GlueError::from)
        .map_err(Into::into)
}

fn report_json<T: Serialize>(report: &T) -> Result<(), CliError> {
    let text = serde_json::to_string_pretty(report).map_err(|error| {
        CliError::Runtime(format!("failed to serialize migration report: {error}"))
    })?;
    println!("{text}");
    Ok(())
}

fn totals_line(totals: &CopyTotals) -> String {
    format!(
        "planned={} copied={} skipped_identical={} bytes={} copied_bytes={}",
        totals.planned, totals.copied, totals.skipped, totals.planned_bytes, totals.copied_bytes
    )
}

fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

fn resolve_specs_sources(args: &SpecsArgs) -> Result<SpecsMigrationOptions, CliError> {
    let archive = if let Some(archive) = &args.archive_dir {
        archive.clone()
    } else if let Some(root) = &args.source {
        root.join("static")
    } else {
        return Err(CliError::Usage(
            "`glue migrate specs` needs `--source <spec-butler dir>` or `--archive-dir <dir>`"
                .to_owned(),
        ));
    };
    let catalog = match &args.catalog {
        Some(path) => Some(path.clone()),
        None => args
            .source
            .as_ref()
            .map(|root| root.join("data").join("spec_titles.json"))
            .filter(|path| path.is_file()),
    };
    Ok(SpecsMigrationOptions {
        source_archive: archive,
        source_catalog: catalog,
        dry_run: args.common.dry_run,
        overwrite: args.common.overwrite,
    })
}

struct ScasSources {
    database: PathBuf,
    update_log: Option<PathBuf>,
    archive_dir: Option<PathBuf>,
    ais_dir: Option<PathBuf>,
    reports_dir: Option<PathBuf>,
}

fn resolve_scas_sources(args: &ScasArgs) -> Result<ScasSources, CliError> {
    let mut hub_state: Option<PathBuf> = None;
    let mut doc_processor: Option<PathBuf> = None;
    if let Some(source) = &args.source {
        let direct_scas = source.join("scas");
        let nested_state = source.join("state");
        let nested_scas = nested_state.join("scas");
        // Prefer the layout that actually contains the canonical database.
        // A stray/empty `state/scas/` directory must not shadow a direct
        // `scas/scas.db` (seen on a real deployment).
        let candidate_state = if direct_scas.join("scas.db").is_file() {
            source.clone()
        } else if nested_scas.join("scas.db").is_file() {
            nested_state
        } else if direct_scas.is_dir() {
            source.clone()
        } else if nested_scas.is_dir() {
            nested_state
        } else {
            source.clone()
        };
        if candidate_state.join("scas").is_dir() {
            hub_state = Some(candidate_state);
        } else {
            doc_processor = Some(source.clone());
        }
    }
    let database = match &args.database {
        Some(path) => path.clone(),
        None => match (&hub_state, &doc_processor) {
            (Some(state), _) => state.join("scas").join("scas.db"),
            (None, Some(doc)) => doc.join("scas.db"),
            _ => {
                return Err(CliError::Usage(
                    "`glue migrate scas` needs `--source <hub state dir | scas doc processor dir>` or `--database <scas.db>`"
                        .to_owned(),
                ))
            }
        },
    };
    let update_log = args.update_log.clone().or_else(|| {
        let candidates = [
            hub_state
                .as_ref()
                .map(|state| state.join("scas").join("update.log")),
            doc_processor.as_ref().map(|doc| doc.join("update.log")),
        ];
        candidates.into_iter().flatten().find(|path| path.is_file())
    });
    let archive_dir = args.archive_dir.clone().or_else(|| {
        hub_state
            .as_ref()
            .map(|state| state.join("scas"))
            .filter(|path| path.is_dir())
            .or_else(|| {
                args.source
                    .as_ref()
                    .filter(|source| {
                        fs::read_dir(source)
                            .map(|entries| {
                                entries.flatten().any(|entry| {
                                    entry
                                        .file_type()
                                        .map(|kind| kind.is_file())
                                        .unwrap_or(false)
                                        && entry
                                            .file_name()
                                            .to_string_lossy()
                                            .to_ascii_lowercase()
                                            .ends_with(".zip")
                                })
                            })
                            .unwrap_or(false)
                    })
                    .cloned()
            })
    });
    let ais_dir = args.ais_dir.clone().or_else(|| {
        hub_state
            .as_ref()
            .map(|state| state.join("ais"))
            .filter(|path| path.is_dir())
    });
    let reports_dir = args.reports_dir.clone().or_else(|| {
        hub_state
            .as_ref()
            .map(|state| state.join("reports"))
            .filter(|path| path.is_dir())
    });
    Ok(ScasSources {
        database,
        update_log,
        archive_dir,
        ais_dir,
        reports_dir,
    })
}

pub(crate) fn run_migrate(args: &[String]) -> Result<(), CliError> {
    let command = parse_migrate_args(args.iter().cloned())?;
    match &command {
        MigrateCommand::Specs(args) => {
            let config = load_config(&args.common)?;
            let options = resolve_specs_sources(args)?;
            let report = migrate_specs(&config, &options)
                .map_err(|error| CliError::Runtime(format!("specs migration failed: {error}")))?;
            if args.common.json {
                report_json(&report)?;
            } else {
                println!(
                    "specs migration ({})",
                    if report.dry_run { "dry-run" } else { "applied" }
                );
                println!(
                    "  archive: {} -> {}",
                    report.source_archive.display(),
                    report.target_archive.display()
                );
                println!("  archive files: {}", totals_line(&report.archive));
                println!("  archive entries: {}", report.archive_entries);
                if let Some(catalog) = &report.source_catalog {
                    println!(
                        "  catalog: {} -> {}",
                        catalog.display(),
                        report.target_catalog.display()
                    );
                    println!("  catalog entries: {}", report.catalog_entries);
                } else {
                    println!(
                        "  catalog: not supplied (packaged seed remains if target is missing)"
                    );
                }
                print_warnings(&report.warnings);
            }
            Ok(())
        }
        MigrateCommand::Scas(args) => {
            let config = load_config(&args.common)?;
            let sources = resolve_scas_sources(args)?;
            let options = ScasMigrationOptions {
                source_database: sources.database,
                source_update_log: sources.update_log,
                source_archive_dir: sources.archive_dir,
                source_ais_dir: sources.ais_dir,
                source_reports_dir: sources.reports_dir,
                dry_run: args.common.dry_run,
                overwrite: args.common.overwrite,
            };
            let report = migrate_scas(&config, &options)
                .map_err(|error| CliError::Runtime(format!("scas migration failed: {error}")))?;
            if args.common.json {
                report_json(&report)?;
            } else {
                println!(
                    "scas migration ({})",
                    if report.dry_run { "dry-run" } else { "applied" }
                );
                println!(
                    "  database: {} -> {} ({}, integrity+coredb validated)",
                    report.database.source.display(),
                    report.database.target.display(),
                    format_status(report.database.status)
                );
                println!(
                    "  counts: documents={} tests={} links={} ais_refinements={} ais_tables={}",
                    report.database.documents,
                    report.database.tests,
                    report.database.links,
                    report.database.ais_refinements,
                    report.database.has_ais_tables
                );
                match &report.update_log {
                    Some(log) => println!(
                        "  update.log: {} -> {} ({})",
                        log.source.display(),
                        log.target.display(),
                        format_status(log.outcome.status)
                    ),
                    None => println!("  update.log: none supplied"),
                }
                println!("  archive zips: {}", totals_line(&report.archive));
                println!("  ais inputs: {}", totals_line(&report.ais));
                println!("  reports: {}", totals_line(&report.reports));
                print_warnings(&report.warnings);
            }
            Ok(())
        }
        MigrateCommand::Stats(args) => {
            let config = load_config(&args.common)?;
            let root = args.source.clone().ok_or_else(|| {
                CliError::Usage(
                    "`glue migrate stats` needs `--source <3gpp-stats data dir>`".to_owned(),
                )
            })?;
            let mut options = StatsMigrationOptions::with_source_root(root);
            options.source_snapshots_dir = args.snapshots_dir.clone();
            options.source_database = args.database.clone();
            options.source_workbooks_dir = args.workbooks_dir.clone();
            options.source_registry = args.registry.clone();
            options.source_resolution_dir = args.resolution_dir.clone();
            options.source_artifacts_dir = args.artifacts_dir.clone();
            options.import_artifacts = args.import_artifacts;
            options.dry_run = args.common.dry_run;
            options.overwrite = args.common.overwrite;
            let report = migrate_stats(&config, &options)
                .map_err(|error| CliError::Runtime(format!("stats migration failed: {error}")))?;
            if args.common.json {
                report_json(&report)?;
            } else {
                println!(
                    "stats migration ({})",
                    if report.dry_run { "dry-run" } else { "applied" }
                );
                println!(
                    "  database: {} -> {} ({})",
                    report.database.source.display(),
                    report.database.target.display(),
                    format_status(report.database.status)
                );
                println!(
                    "  counts: meetings={} persons={} orgs={} aliases={} ownership={} attendance={} snapshots={} fetch_log={}",
                    report.database.meetings,
                    report.database.persons,
                    report.database.orgs,
                    report.database.org_aliases,
                    report.database.org_ownership,
                    report.database.attendance,
                    report.database.snapshots,
                    report.database.fetch_log
                );
                println!("  snapshots: {}", totals_line(&report.snapshots));
                match &report.registry {
                    Some(registry) => println!(
                        "  registry: {} -> {} ({})",
                        registry.source.display(),
                        registry.target.display(),
                        format_status(registry.outcome.status)
                    ),
                    None => println!("  registry: none (fallback workbook discovery)"),
                }
                println!("  workbooks: {}", totals_line(&report.workbooks));
                println!("  resolution: {}", totals_line(&report.resolution));
                match &report.artifacts {
                    Some(artifacts) => println!(
                        "  artifacts: source={} files={} artifacts={} bytes={} skipped={} run={} created={}",
                        artifacts.source.display(),
                        artifacts.planned_files,
                        artifacts.artifact_count,
                        artifacts.artifact_bytes,
                        artifacts.skipped_count,
                        artifacts.run_id.as_deref().unwrap_or("<dry-run>"),
                        artifacts.created
                    ),
                    None => println!("  artifacts: skipped"),
                }
                print_warnings(&report.warnings);
            }
            Ok(())
        }
        MigrateCommand::Sa3(args) => {
            let config = load_config(&args.common)?;
            let source = args.source.clone().ok_or_else(|| {
                CliError::Usage("`glue migrate sa3` needs `--source <sa3 working dir>`".to_owned())
            })?;
            let options = Sa3MigrationOptions {
                source_dir: source,
                dry_run: args.common.dry_run,
                overwrite: args.common.overwrite,
            };
            let report = migrate_sa3(&config, &options)
                .map_err(|error| CliError::Runtime(format!("sa3 migration failed: {error}")))?;
            if args.common.json {
                report_json(&report)?;
            } else {
                println!(
                    "sa3 migration ({})",
                    if report.dry_run { "dry-run" } else { "applied" }
                );
                println!(
                    "  workbooks: {} -> {}",
                    report.source_dir.display(),
                    report.target_workbooks_dir.display()
                );
                println!("  workbook files: {}", totals_line(&report.workbooks));
                println!("  manifests: {}", totals_line(&report.manifests));
                println!("  validated workbooks: {}", report.workbooks_validated);
                println!(
                    "  downloads -> {}: {}",
                    report.target_downloads_dir.display(),
                    totals_line(&report.downloads)
                );
                print_warnings(&report.warnings);
            }
            Ok(())
        }
        MigrateCommand::Meetings(args) => {
            let config = load_config(&args.common)?;
            let source = args.source.clone().ok_or_else(|| {
                CliError::Usage(
                    "`glue migrate meetings` needs `--source <mirko meetings dir | portable folder>`"
                        .to_owned(),
                )
            })?;
            let options = MeetingsMigrationOptions {
                source_root: source,
                id_override: args.id.clone(),
                slug_override: args.slug.clone(),
                display_name_override: args.display_name.clone(),
                tags_override: args.tags.clone(),
                dry_run: args.common.dry_run,
                overwrite: args.common.overwrite,
                now: None,
            };
            let report = migrate_meetings(&config, &options).map_err(|error| {
                CliError::Runtime(format!("meetings migration failed: {error}"))
            })?;
            if args.common.json {
                report_json(&report)?;
            } else {
                println!(
                    "meetings migration ({})",
                    if report.dry_run { "dry-run" } else { "applied" }
                );
                for session in &report.sessions {
                    println!(
                        "  session {} (slug {}, share {})",
                        session.id, session.slug, session.share_path
                    );
                    println!(
                        "    folder: {} -> {}",
                        session.source_folder.display(),
                        session.folder_path.display()
                    );
                    println!(
                        "    files: {}; database: {} ({} bytes)",
                        totals_line(&session.files),
                        format_status(session.database.status),
                        session.database.bytes
                    );
                    println!(
                        "    tags: {}; mail sources: {}",
                        session.meeting_tags.join(", "),
                        if session.mail_sources.is_empty() {
                            "<none>".to_owned()
                        } else {
                            session.mail_sources.join(", ")
                        }
                    );
                    if let Some(password) = &session.one_time_password {
                        println!("    one-time password (shown once): {password}");
                    }
                    print_warnings(&session.warnings);
                }
                print_warnings(&report.warnings);
            }
            Ok(())
        }
        MigrateCommand::Hub(args) => {
            let config = load_config(&args.common)?;
            let source = args.source.clone().ok_or_else(|| {
                CliError::Usage("`glue migrate hub` needs `--source <hub state dir>`".to_owned())
            })?;
            let options = HubMigrationOptions {
                source_root: source,
                source_feed: args.feed.clone(),
                source_daily: args.daily.clone(),
                dry_run: args.common.dry_run,
                overwrite: args.common.overwrite,
                now: None,
            };
            let report = migrate_hub(&config, &options)
                .map_err(|error| CliError::Runtime(format!("hub migration failed: {error}")))?;
            if args.common.json {
                report_json(&report)?;
            } else {
                println!(
                    "hub migration ({})",
                    if report.dry_run { "dry-run" } else { "applied" }
                );
                match &report.feed {
                    Some(feed) => println!(
                        "  feed: {} legacy_events={} imported={} already_present={} invalid={}",
                        feed.source.display(),
                        feed.legacy_events,
                        feed.imported_events,
                        feed.already_present,
                        feed.invalid_events
                    ),
                    None => println!("  feed: none"),
                }
                match &report.daily {
                    Some(daily) => println!(
                        "  daily: {} ran_at={} results={} applied={} skipped_existing={}",
                        daily.source.display(),
                        daily.ran_at,
                        daily.results,
                        daily.applied,
                        daily.skipped_existing
                    ),
                    None => println!("  daily: none"),
                }
                if let Some(cursor) = report.daily_event_cursor {
                    println!("  daily_event_cursor: {cursor}");
                }
                print_warnings(&report.warnings);
            }
            Ok(())
        }
    }
}

fn format_status(status: glue_core::migrate::CopyStatus) -> &'static str {
    match status {
        glue_core::migrate::CopyStatus::Copied => "copied",
        glue_core::migrate::CopyStatus::WouldCopy => "would-copy",
        glue_core::migrate::CopyStatus::SkippedIdentical => "skipped-identical",
    }
}
