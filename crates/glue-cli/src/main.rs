#![forbid(unsafe_code)]
//! `glue` multi-role executable.
//!
//! Serves each role's HTTP app (`glue serve --role ...`) and runs SCAS/Stats
//! typed operations (`glue scas ...`, `glue stats ...`) through the role
//! runtimes so CLI mutations persist the same operations, events and state as
//! the role process.

mod mail_cli;
mod mcp;
mod meeting_cli;
mod migrate;
mod session_entry;
mod specs;
mod stats;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_3gpp::downloader::archive::{extract_spec, ArchiveError, ZipLimits};
use glue_core::config::{Config, Role, MAX_SESSION_ID_BYTES};
use glue_core::task::SubmitOutcome;
use glue_core::{GlueError, Operation, OperationStatus};
use glue_meetings::supervisor::lifecycle::{LifecycleOutcome, LifecycleReport};
use glue_meetings::supervisor::runtime::SupervisorRuntime;
use glue_scas::doc_convert::{convert_doc_to_docx, DocConvertError, SofficeDocxConverter};
use glue_scas::nesas::{NewSource, ReportOptions};
use glue_scas::operations::{
    AisReportUpdateOptions, AisReportUpdateOutcome, EtsiRunOptions, EtsiRunOutcome,
    ReportRunOptions, ReportRunOutcome, ScasOpsError, ScasRuntime, ScasUpdateOptions,
    ScasUpdateOutcome, ZipIngestTarget, ZipRunOptions, ZipRunOutcome, AIS_URL, VERZ_URL,
};
use glue_scas::parser::{parse_ir_with_doc_file, parse_text, ScasDocument};
use glue_scas::status::ScasPaths;
use glue_scas::tables::{
    render_export, table_export_file_name, write_pytest_stubs, write_table_exports, ExportKind,
    GeneratedTableExport, TableError,
};
use glue_scas::zip_ingest::{
    archive_stem, is_macos_junk, select_document, DEFAULT_CONVERSION_TIMEOUT,
};
use glue_scas::{parse_docx_file, parse_pdf_file, DocumentIr, IrError};
use glue_web::listener::{bind_config_listeners, serve_bound_listeners};
use glue_web::WebError;

const USAGE: &str = "usage: glue -c <config> serve --role <role>
       glue serve --role <role> -c <config>
       glue daily [-c <config>] [--json]
       glue meeting --session <id> --config <session-config>
       glue meeting <command> [args] [-c <supervisor-config> | --socket <path>] [--json]
         commands: list [--include-trashed] | show|status|logs|edit|reset-credential|start|stop|restart|retry|delete|sync|finalize|fetch|export|share <id_or_slug> | create <id> ... | purge <id_or_slug> --confirm <slug> | help
       glue meeting mail health|reload|verify|scan [--source <name>]|files <source> [--limit <n>]|messages [filters]|show <seq>|occurrences <tag> [filters]|prune --cutoff <RFC3339> [--dry-run] --confirm|prune-orphans [--dry-run] --confirm|worker start|stop|sources list|show|add|edit|delete [args] [--json]
       glue scas ingest (-d <zip> | -f <dir>) [--db <db>] [--update-log <path>] [-c <config>]
       glue scas etsi [--db <db>] [--specs 028,029,...] [--latest-only] [--cache-dir <dir>] [--update-log <path>] [-c <config>]
       glue scas report [--db <db>] --verz-old <path> [--verz-new <path>] [--new-source latest|verzeichnisse] [--ais-pdf <path>] [--ais-version <v>] [--extra-old-dir <dir>] [--extra-new-dir <dir>] [--check-latest|--no-check-latest] --out <path> [--json <path>] [--update-log <path>] [-c <config>]
       glue scas ais-report-update [--db <db>] [--ais-dir <dir>] [--out-dir <dir>] [--ais-url <url>] [--verz-url <url>] [--refresh-verzeichnisse] [--download|--no-download] [--check-latest|--no-check-latest] [--extra-old-dir <dir>] [--extra-new-dir <dir>] [--update-log <path>] [-c <config>]
       glue scas update (--config <path> | --db <db> --archive-dir <dir>) [--list <path>] [--etsi] [--specs ...] [--etsi-latest-only] [--etsi-cache-dir <dir>] [--update-log <path>]
       glue scas tables [--out-dir <dir>] (-ot|--overview-table | -dt|--detailed-table | -aist|--ais-table) (-d <zip> | -f <dir> | <document>)
       glue scas pytest-stub [--out-dir <dir>] [-p] (-d <zip> | -f <dir> | <document>)
         debug exports (aliases: `zip2tables`, `zip2pyteststub`); inputs: ZIP archive or dir of ZIPs with .doc/.docx, or document (.md/.docx/.pdf/.doc/.json IR)
       glue specs catalog [--series CSV | --all-series | --documents CSV | --check] [--static <dir>] [--output <path>] [--timeout <secs>] [--user-agent <ua>] [--json] [-c <specs-config>]
       glue specs fetch --documents CSV [--releases CSV] [--purge|--no-purge] [--prefer-pdf|--no-prefer-pdf] [--force] [--dry-run] [--json] [-c <specs-config>]
       glue specs sync [--documents CSV] [--releases CSV] [--purge|--no-purge] [--prefer-pdf|--no-prefer-pdf] [--force] [--dry-run] [--json] [-c <specs-config>]
       glue stats status [--json] [-c <config>]
       glue stats ingest [--raw <dir>] [--db <path>] [--json] [-c <config>]
       glue stats resolve export [--out <path>] [--version <N>] [--min-attendance <N>] [--json] [-c <config>]
       glue stats resolve apply [--decisions <path>] [--version <N>] [--json] [-c <config>]
       glue stats fetch meetings [--start <S>] [--end <E>] [--refresh] [--user <name>] [--json] [-c <config>]
       glue stats fetch participants [--all] [--refresh] [--user <name>] [--json] [-c <config>]
       glue stats recipe <recipe-name> --params <JSON|@file> [--created-at <RFC3339>] [--json] [-c <config>]
       glue stats plot [--variant clean|unclean|both] [--only <keys>] [--skip <keys>] [--dpi <N>] [--figsize WxH] [--source <preset|regex>] [--no-data] [--json] [-c <config>]
       glue stats animate (--graph <chart> | <chart>) [--variant clean|unclean] [--source <preset|regex>] [--from <token>] [--to <token>] [--last <N>] [--step <N>] [--mode cumulative|single|auto] [--top <N>] [--min-value <N>] [--sort final|frame|name] [--scale fixed|frame] [--frame-duration <s>] [--fps <N>] [--hold-last <s>] [--hold-first <s>] [--dpi <N>] [--figsize WxH] [--no-loop] [--no-labels] [--title <text>] [--save-data] [--no-data] [--dry-run] [--json] [-c <config>]
       glue stats single (--meeting <name> | <name>) [--source <preset|regex>] [--dpi <N>] [--json] [-c <config>]
       glue stats all [--skip-countries] [--version <N>] [--basis owner|registration] [--presence registered|online|confirmed|confirmed_f2f] [--weighted] [--start <YYYY-MM-DD> --end <YYYY-MM-DD>] [--grain month|quarter|year] [--json] [-c <config>]
       glue stats countries [--version <N>] [--basis owner|registration] [--presence registered|online|confirmed|confirmed_f2f] [--weighted] [--start <YYYY-MM-DD> --end <YYYY-MM-DD>] [--grain month|quarter|year] [--json] [-c <config>]
       glue stats run [--no-fetch] [--raw <dir>] [--db <path>] [--user <name>] [--version <N>] [--basis owner|registration] [--presence registered|online|confirmed|confirmed_f2f] [--weighted] [--start <YYYY-MM-DD> --end <YYYY-MM-DD>] [--json] [-c <config>]
       glue stats import <dir> [--label <label>] [--created-at <RFC3339>] [--json] [-c <config>]
       glue stats prune --keep <N> [--json] [-c <config>]
       glue migrate specs -c <specs-config> (--source <spec-butler dir> | --archive-dir <dir>) [--catalog <file>] [--dry-run] [--overwrite] [--json]
       glue migrate scas -c <scas-config> [--source <hub-state|doc-processor dir>] [--database <db>] [--update-log <file>] [--archive-dir <dir>] [--ais-dir <dir>] [--reports-dir <dir>] [--dry-run] [--overwrite] [--json]
       glue migrate stats -c <stats-config> --source <stats-data-dir> [--snapshots-dir <dir>] [--database <file>] [--workbooks-dir <dir>] [--registry <file>] [--resolution-dir <dir>] [--artifacts-dir <dir>] [--no-artifacts] [--dry-run] [--overwrite] [--json]
       glue migrate sa3 -c <sa3-config> --source <sa3-workdir> [--dry-run] [--overwrite] [--json]
       glue migrate meetings -c <supervisor-config> --source <mirko-meetings-dir|folder> [--id <id>] [--slug <slug>] [--display-name <name>] [--tag <tag>]... [--dry-run] [--overwrite] [--json]
       glue migrate hub -c <hub-config> --source <hub-state-dir> [--feed <feed.sqlite>] [--daily <daily.json>] [--dry-run] [--overwrite] [--json]
       glue mcp [-c <config>] [--http 127.0.0.1:5555|--http [::1]:<port>]";

const CLI_OPERATION_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, PartialEq, Eq)]
struct ServeArgs {
    config: PathBuf,
    role: Role,
}

#[derive(Debug, PartialEq, Eq)]
struct MeetingArgs {
    config: PathBuf,
    session: String,
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Err(CliError::Usage(message)) => {
            eprintln!("error: {message}\n{USAGE}");
            ExitCode::from(2)
        }
        Err(CliError::Runtime(message)) => {
            eprintln!("error: {message}");
            ExitCode::from(1)
        }
        Err(CliError::Exit(code)) => ExitCode::from(code),
    }
}

#[derive(Debug)]
enum CliError {
    Help,
    Usage(String),
    Runtime(String),
    Exit(u8),
}

impl From<GlueError> for CliError {
    fn from(error: GlueError) -> Self {
        CliError::Runtime(error.to_string())
    }
}

impl From<WebError> for CliError {
    fn from(error: WebError) -> Self {
        CliError::Runtime(error.to_string())
    }
}

impl From<ScasOpsError> for CliError {
    fn from(error: ScasOpsError) -> Self {
        CliError::Runtime(error.to_string())
    }
}

fn run(args: impl IntoIterator<Item = String>) -> Result<(), CliError> {
    let args: Vec<String> = args.into_iter().collect();
    if let Some(mcp_args) = split_mcp_args(&args) {
        return mcp::run_mcp(&mcp_args);
    }
    if let Some(migrate_args) = split_migrate_args(&args) {
        return migrate::run_migrate(&migrate_args);
    }
    if let Some(stats_args) = split_stats_args(&args) {
        return stats::run_stats(&stats_args);
    }
    if let Some(scas_args) = split_scas_args(&args) {
        return run_scas(&scas_args);
    }
    if let Some(specs_args) = split_specs_args(&args) {
        return specs::run_specs(&specs_args);
    }
    if let Some(meeting_args) = split_meeting_args(&args) {
        return run_meeting(&meeting_args);
    }
    if let Some(daily_args) = split_daily_args(&args) {
        return run_daily_command(&daily_args);
    }
    let parsed = parse_serve_args(args)?;
    let config = Config::load(&parsed.config).map_err(GlueError::from)?;
    if config.role != parsed.role {
        return Err(CliError::Runtime(format!(
            "requested role `{}` does not match config role `{}`",
            parsed.role, config.role
        )));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Runtime(format!("failed to start async runtime: {error}")))?;
    runtime.block_on(serve(config))
}

/// Extracts MCP command arguments, also accepting a leading global config flag
/// before `mcp` (`glue -c <config> mcp ...`).
fn split_mcp_args(args: &[String]) -> Option<Vec<String>> {
    if args.first().map(String::as_str) == Some("mcp") {
        return Some(args[1..].to_vec());
    }
    if args.len() >= 3 && matches!(args[0].as_str(), "-c" | "--config") && args[2] == "mcp" {
        let mut out = vec![args[0].clone(), args[1].clone()];
        out.extend_from_slice(&args[3..]);
        return Some(out);
    }
    if args.len() >= 2 {
        let first = &args[0];
        if (first.starts_with("-c=") || first.starts_with("--config=")) && args[1] == "mcp" {
            let mut out = vec![args[0].clone()];
            out.extend_from_slice(&args[2..]);
            return Some(out);
        }
    }
    None
}

/// Extracts `migrate` command arguments, also accepting a leading global
/// config flag before `migrate` (`glue -c <config> migrate ...`).
fn split_migrate_args(args: &[String]) -> Option<Vec<String>> {
    if args.first().map(String::as_str) == Some("migrate") {
        return Some(args[1..].to_vec());
    }
    if args.len() >= 3 && matches!(args[0].as_str(), "-c" | "--config") && args[2] == "migrate" {
        let mut out = vec![args[0].clone(), args[1].clone()];
        out.extend_from_slice(&args[3..]);
        return Some(out);
    }
    if args.len() >= 2 {
        let first = &args[0];
        if (first.starts_with("-c=") || first.starts_with("--config=")) && args[1] == "migrate" {
            let mut out = vec![args[0].clone()];
            out.extend_from_slice(&args[2..]);
            return Some(out);
        }
    }
    None
}

/// Extracts Stats command arguments, also accepting a leading global config
/// flag before `stats` (`glue -c <config> stats ...`).
fn split_stats_args(args: &[String]) -> Option<Vec<String>> {
    if args.first().map(String::as_str) == Some("stats") {
        return Some(args[1..].to_vec());
    }
    if args.len() >= 3 && matches!(args[0].as_str(), "-c" | "--config") && args[2] == "stats" {
        let mut out = vec![args[0].clone(), args[1].clone()];
        out.extend_from_slice(&args[3..]);
        return Some(out);
    }
    if args.len() >= 2 {
        let first = &args[0];
        if (first.starts_with("-c=") || first.starts_with("--config=")) && args[1] == "stats" {
            let mut out = vec![args[0].clone()];
            out.extend_from_slice(&args[2..]);
            return Some(out);
        }
    }
    None
}

/// Extracts SCAS command arguments, also accepting a leading global config
/// flag before `scas` (`glue -c <config> scas ...`).
fn split_scas_args(args: &[String]) -> Option<Vec<String>> {
    if args.first().map(String::as_str) == Some("scas") {
        return Some(args[1..].to_vec());
    }
    if args.len() >= 3 && matches!(args[0].as_str(), "-c" | "--config") && args[2] == "scas" {
        let mut out = vec![args[0].clone(), args[1].clone()];
        out.extend_from_slice(&args[3..]);
        return Some(out);
    }
    if args.len() >= 2 {
        let first = &args[0];
        if (first.starts_with("-c=") || first.starts_with("--config=")) && args[1] == "scas" {
            let mut out = vec![args[0].clone()];
            out.extend_from_slice(&args[2..]);
            return Some(out);
        }
    }
    None
}

/// Extracts Specs command arguments, also accepting a leading global config
/// flag before `specs` (`glue -c <config> specs ...`).
fn split_specs_args(args: &[String]) -> Option<Vec<String>> {
    if args.first().map(String::as_str) == Some("specs") {
        return Some(args[1..].to_vec());
    }
    if args.len() >= 3 && matches!(args[0].as_str(), "-c" | "--config") && args[2] == "specs" {
        let mut out = vec![args[0].clone(), args[1].clone()];
        out.extend_from_slice(&args[3..]);
        return Some(out);
    }
    if args.len() >= 2 {
        let first = &args[0];
        if (first.starts_with("-c=") || first.starts_with("--config=")) && args[1] == "specs" {
            let mut out = vec![args[0].clone()];
            out.extend_from_slice(&args[2..]);
            return Some(out);
        }
    }
    None
}

/// Extracts `meeting` command arguments, also accepting a leading global
/// config flag (`glue -c <session-config> meeting --session <id>`).
fn split_meeting_args(args: &[String]) -> Option<Vec<String>> {
    if args.first().map(String::as_str) == Some("meeting") {
        return Some(args[1..].to_vec());
    }
    if args.len() >= 3 && matches!(args[0].as_str(), "-c" | "--config") && args[2] == "meeting" {
        let mut out = vec![args[0].clone(), args[1].clone()];
        out.extend_from_slice(&args[3..]);
        return Some(out);
    }
    if args.len() >= 2 {
        let first = &args[0];
        if (first.starts_with("-c=") || first.starts_with("--config=")) && args[1] == "meeting" {
            let mut out = vec![args[0].clone()];
            out.extend_from_slice(&args[2..]);
            return Some(out);
        }
    }
    None
}

/// Extracts `daily` command arguments, also accepting a leading global config
/// flag before `daily` (`glue -c <config> daily ...`).
fn split_daily_args(args: &[String]) -> Option<Vec<String>> {
    if args.first().map(String::as_str) == Some("daily") {
        return Some(args[1..].to_vec());
    }
    if args.len() >= 3 && matches!(args[0].as_str(), "-c" | "--config") && args[2] == "daily" {
        let mut out = vec![args[0].clone(), args[1].clone()];
        out.extend_from_slice(&args[3..]);
        return Some(out);
    }
    if args.len() >= 2 {
        let first = &args[0];
        if (first.starts_with("-c=") || first.starts_with("--config=")) && args[1] == "daily" {
            let mut out = vec![args[0].clone()];
            out.extend_from_slice(&args[2..]);
            return Some(out);
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
struct DailyArgs {
    config: Option<PathBuf>,
    json: bool,
}

fn parse_daily_args(args: impl IntoIterator<Item = String>) -> Result<DailyArgs, CliError> {
    let mut args = args.into_iter();
    let mut config: Option<PathBuf> = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Err(CliError::Help),
            "-c" | "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| CliError::Usage(format!("missing value for `{arg}`")))?;
                if value.is_empty() || value.starts_with('-') {
                    return Err(CliError::Usage(format!("missing value for `{arg}`")));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            "--json" => json = true,
            other if other.starts_with("-c=") => {
                let value = &other[3..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `-c`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with("--config=") => {
                let value = &other[9..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `--config`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("unknown option `{other}`")));
            }
            other => {
                return Err(CliError::Usage(format!("unexpected argument `{other}`")));
            }
        }
    }
    Ok(DailyArgs { config, json })
}

fn run_daily_command(args: &[String]) -> Result<(), CliError> {
    let parsed = parse_daily_args(args.iter().cloned())?;
    let config_path = parsed
        .config
        .as_deref()
        .ok_or_else(|| CliError::Usage("missing `-c <config>` for `glue daily`".to_owned()))?;
    let config = Config::load(config_path).map_err(GlueError::from)?;
    if config.role != Role::Hub {
        return Err(CliError::Runtime(format!(
            "config `{}` is for role `{}`, expected `hub`",
            config_path.display(),
            config.role
        )));
    }
    let runtime = Arc::new(glue_web::HubRuntime::from_config(&config).map_err(|error| {
        CliError::Runtime(format!(
            "failed to open Hub runtime: {}",
            bounded_error_text(&error.to_string())
        ))
    })?);
    let report = glue_web::hub_daily::run_daily(&config, runtime)
        .map_err(|error| CliError::Runtime(bounded_error_text(&error.to_string())))?;

    if parsed.json {
        let text = serde_json::to_string_pretty(&report).map_err(|error| {
            CliError::Runtime(format!("failed to serialize daily report: {error}"))
        })?;
        println!("{text}");
    } else {
        println!("ran_at: {}", report.ran_at);
        for result in &report.results {
            println!("{}: {}", result.name, result.status);
        }
        println!("notified: {}", if report.notified { "yes" } else { "no" });
        if let Some(subject) = &report.subject {
            println!("subject: {subject}");
        }
        if let Some(error) = &report.mail_error {
            println!("mail_error: {error}");
        }
        for error in &report.pull_errors {
            eprintln!("warning: pull error: {error}");
        }
    }

    if !report.report_ok() {
        let failed_jobs: Vec<&str> = report
            .results
            .iter()
            .filter(|result| result.status == "failed")
            .map(|result| result.name.as_str())
            .collect();
        let mut reason = String::from("daily run failed");
        if !failed_jobs.is_empty() {
            reason.push_str(": jobs ");
            reason.push_str(&failed_jobs.join(", "));
        }
        if let Some(error) = &report.mail_error {
            reason.push_str(": digest mail error: ");
            reason.push_str(error);
        }
        return Err(CliError::Runtime(bounded_error_text(&reason)));
    }
    Ok(())
}

fn run_meeting(args: &[String]) -> Result<(), CliError> {
    if meeting_cli::is_admin_invocation(args) {
        return meeting_cli::run_admin(args);
    }
    let parsed = parse_meeting_args(args.iter().cloned())?;
    let config = session_entry::load_session_config(&parsed.config)?;
    if config.role != Role::Session {
        return Err(CliError::Runtime(format!(
            "config `{}` is for role `{}`, expected `session`",
            parsed.config.display(),
            config.role
        )));
    }
    session_entry::preflight_session_config(&config, &parsed.session)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Runtime(format!("failed to start async runtime: {error}")))?;
    runtime.block_on(serve_config(config, Some(&parsed.session)))
}

fn parse_meeting_args(args: impl IntoIterator<Item = String>) -> Result<MeetingArgs, CliError> {
    let mut args = args.into_iter();
    let mut session: Option<String> = None;
    let mut config: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Err(CliError::Help),
            "-c" | "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| CliError::Usage(format!("missing value for `{arg}`")))?;
                set_config(&mut config, PathBuf::from(value))?;
            }
            "--session" => {
                let value = args
                    .next()
                    .ok_or_else(|| CliError::Usage("missing value for `--session`".to_owned()))?;
                set_session(&mut session, &value)?;
            }
            other if other.starts_with("--session=") => {
                let value = &other[10..];
                set_session(&mut session, value)?;
            }
            other if other.starts_with("-c=") => {
                let value = &other[3..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `-c`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with("--config=") => {
                let value = &other[9..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `--config`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("unknown option `{other}`")));
            }
            other => {
                return Err(CliError::Usage(format!("unexpected argument `{other}`")));
            }
        }
    }

    let session = session.ok_or_else(|| CliError::Usage("missing `--session <id>`".to_owned()))?;
    let config = config.ok_or_else(|| CliError::Usage("missing `--config <path>`".to_owned()))?;
    Ok(MeetingArgs { config, session })
}

fn validate_session_id(value: &str) -> Result<String, CliError> {
    if value.is_empty() {
        return Err(CliError::Usage(
            "`--session` id must not be empty".to_owned(),
        ));
    }
    if value.len() > MAX_SESSION_ID_BYTES {
        return Err(CliError::Usage(format!(
            "`--session` id must be at most {MAX_SESSION_ID_BYTES} bytes"
        )));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'#'))
    {
        return Err(CliError::Usage(
            "`--session` id must contain only ASCII letters, digits, `-`, `_` or `#`".to_owned(),
        ));
    }
    Ok(value.to_owned())
}

fn set_session(slot: &mut Option<String>, value: &str) -> Result<(), CliError> {
    let value = validate_session_id(value)?;
    if slot.replace(value).is_some() {
        return Err(CliError::Usage(
            "session flag specified more than once".to_owned(),
        ));
    }
    Ok(())
}

async fn serve(config: Config) -> Result<(), CliError> {
    serve_config(config, None).await
}

async fn serve_config(config: Config, session_id: Option<&str>) -> Result<(), CliError> {
    let role = config.role;
    let app = glue_web::build_role_app(config)?;
    let specs_runtime = app.state.specs_runtime().cloned();
    let scas_runtime = app.state.scas_runtime().cloned();
    let session_runtime = app.state.session_runtime().cloned();
    let supervisor_runtime = app.state.supervisor_runtime().cloned();
    let listeners = match bind_config_listeners(app.state.config()).await {
        Ok(listeners) => listeners,
        Err(error) => {
            if let Some(runtime) = &specs_runtime {
                runtime.shutdown();
            }
            if let Some(runtime) = &scas_runtime {
                runtime.shutdown();
            }
            if let Some(runtime) = &session_runtime {
                runtime.shutdown();
            }
            if let Some(runtime) = &supervisor_runtime {
                runtime.shutdown();
            }
            return Err(error.into());
        }
    };
    if let Some(runtime) = &supervisor_runtime {
        let startup_runtime = Arc::clone(runtime);
        match tokio::task::spawn_blocking(move || {
            startup_runtime.reconcile_startup(supervisor_now())
        })
        .await
        {
            Ok(Ok(report)) => log_supervisor_report("startup reconciliation", &report),
            Ok(Err(error)) => {
                if let Some(runtime) = &specs_runtime {
                    runtime.shutdown();
                }
                if let Some(runtime) = &scas_runtime {
                    runtime.shutdown();
                }
                if let Some(runtime) = &session_runtime {
                    runtime.shutdown();
                }
                runtime.shutdown();
                return Err(CliError::Runtime(format!(
                    "supervisor startup reconciliation failed: {}",
                    bounded_error_text(&error.to_string())
                )));
            }
            Err(error) => {
                if let Some(runtime) = &specs_runtime {
                    runtime.shutdown();
                }
                if let Some(runtime) = &scas_runtime {
                    runtime.shutdown();
                }
                if let Some(runtime) = &session_runtime {
                    runtime.shutdown();
                }
                runtime.shutdown();
                return Err(CliError::Runtime(format!(
                    "supervisor startup reconciliation task failed: {error}"
                )));
            }
        }
    }
    let public = listeners
        .public_addr()
        .map(|address| address.to_string())
        .unwrap_or_else(|| "none".to_owned());
    let internal = listeners.internal_addr().to_string();
    if let Some(session_id) = session_id {
        eprintln!(
            "glue meeting session={session_id} role={role} listening public={public} internal={internal}"
        );
    } else {
        eprintln!("glue role={role} listening public={public} internal={internal}");
    }
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let session_sync_task = session_runtime.as_ref().map(|runtime| {
        let runtime = Arc::clone(runtime);
        tokio::spawn(session_sync_loop(runtime, shutdown_rx.clone()))
    });
    let session_mail_task = session_runtime.as_ref().and_then(|runtime| {
        if runtime.central_mail_client().is_none() {
            return None;
        }
        let runtime = Arc::clone(runtime);
        Some(tokio::spawn(session_mail_poll_loop(
            runtime,
            shutdown_rx.clone(),
        )))
    });
    let supervision_task = supervisor_runtime.as_ref().map(|runtime| {
        let runtime = Arc::clone(runtime);
        tokio::spawn(supervisor_supervision_loop(runtime, shutdown_rx))
    });
    let signal = shutdown_signal();
    let shutdown_sender = shutdown_tx.clone();
    let served = serve_bound_listeners(listeners, app, async move {
        signal.await;
        let _ = shutdown_sender.send(true);
    })
    .await;
    let _ = shutdown_tx.send(true);
    if let Some(task) = session_sync_task {
        let _ = task.await;
    }
    if let Some(task) = session_mail_task {
        let _ = task.await;
    }
    if let Some(task) = supervision_task {
        let _ = task.await;
    }
    if let Some(runtime) = &specs_runtime {
        runtime.shutdown();
    }
    if let Some(runtime) = &scas_runtime {
        runtime.shutdown();
    }
    if let Some(runtime) = &session_runtime {
        runtime.shutdown();
    }
    if let Some(runtime) = &supervisor_runtime {
        runtime.shutdown();
    }
    served?;
    Ok(())
}

/// Runs the supervisor's periodic health/restart cycle until shutdown is
/// signalled or the listener loop ends. Errors are logged bounded and never
/// include session credentials.
async fn supervisor_supervision_loop(
    runtime: Arc<SupervisorRuntime>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let interval = Duration::from_secs(runtime.health_check_interval_secs().max(1));
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = ticker.tick() => {
                if *shutdown.borrow() {
                    break;
                }
                let cycle_runtime = Arc::clone(&runtime);
                let result = tokio::task::spawn_blocking(move || {
                    cycle_runtime.supervise_once(supervisor_now())
                })
                .await;
                match result {
                    Ok(Ok(report)) => log_supervisor_report("supervision", &report),
                    Ok(Err(error)) => eprintln!(
                        "glue supervisor supervision error: {}",
                        bounded_error_text(&error.to_string())
                    ),
                    Err(error) => eprintln!("glue supervisor supervision task failed: {error}"),
                }
            }
        }
    }
}

fn session_sync_interval_s(runtime: &glue_meetings::runtime::SessionRuntime) -> u64 {
    match runtime.folder().load_config() {
        Ok(loaded) if loaded.config.poll.auto_sync => {
            let active = glue_meetings::scheduler::meeting_is_active(
                &loaded.config.meeting,
                supervisor_now(),
            )
            .unwrap_or(false);
            let interval = if active {
                loaded.config.poll.meeting_interval_s
            } else {
                loaded.config.poll.idle_interval_s
            };
            interval.max(1) as u64
        }
        _ => 5,
    }
}

/// Periodically runs the configured FTP/sync cycle for a running session when
/// `poll.auto_sync` is enabled and a sync is due.
async fn session_sync_loop(
    runtime: Arc<glue_meetings::runtime::SessionRuntime>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut interval_s = session_sync_interval_s(&runtime);
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(interval_s)) => {}
        }
        if *shutdown.borrow() {
            break;
        }
        let loaded = match runtime.folder().load_config() {
            Ok(loaded) => loaded,
            Err(_) => {
                interval_s = 5;
                continue;
            }
        };
        if loaded.config.poll.auto_sync {
            let now = supervisor_now();
            if runtime.due(now).unwrap_or(false) {
                let sync_runtime = Arc::clone(&runtime);
                let result =
                    tokio::task::spawn_blocking(move || sync_runtime.tick(now)).await;
                match result {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => eprintln!(
                        "glue session sync error: {}",
                        bounded_error_text(&error.to_string())
                    ),
                    Err(error) => eprintln!("glue session sync task failed: {error}"),
                }
            }
        }
        interval_s = session_sync_interval_s(&runtime);
    }
}

/// Periodically consumes matching central mail for a running session at the
/// configured `poll.mail_interval_s` while `poll.auto_sync` is enabled.
async fn session_mail_poll_loop(
    runtime: Arc<glue_meetings::runtime::SessionRuntime>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let interval_s = match runtime.folder().load_config() {
            Ok(loaded) if loaded.config.poll.auto_sync => {
                loaded.config.poll.mail_interval_s.max(1) as u64
            }
            _ => 5,
        };
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(interval_s)) => {}
        }
        if *shutdown.borrow() {
            break;
        }
        let loaded = match runtime.folder().load_config() {
            Ok(loaded) => loaded,
            Err(_) => continue,
        };
        if !loaded.config.poll.auto_sync || runtime.central_mail_client().is_none() {
            continue;
        }
        let poll_runtime = Arc::clone(&runtime);
        let result = tokio::task::spawn_blocking(move || poll_runtime.ingest_central_mail()).await;
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => eprintln!(
                "glue session mail poll error: {}",
                bounded_error_text(&error.to_string())
            ),
            Err(error) => eprintln!("glue session mail poll task failed: {error}"),
        }
    }
}

fn supervisor_now() -> DateTime<Utc> {
    DateTime::<Utc>::from(std::time::SystemTime::now())
}

fn log_supervisor_report(context: &str, report: &LifecycleReport) {
    for entry in &report.outcomes {
        if let LifecycleOutcome::Failed { error } = &entry.outcome {
            let detail = bounded_error_text(error.as_deref().unwrap_or("unknown error"));
            eprintln!(
                "glue supervisor {context}: session {} failed: {detail}",
                bounded_error_text(&entry.session_id)
            );
        }
    }
}

fn bounded_error_text(raw: &str) -> String {
    const MAX_SUPERVISOR_ERROR_BYTES: usize = 512;
    let mut output = String::new();
    for ch in raw.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if output.len() + ch.len_utf8() > MAX_SUPERVISOR_ERROR_BYTES {
            break;
        }
        output.push(ch);
    }
    output
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let mut terminate = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match terminate.as_mut() {
                    Some(signal) => {
                        signal.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn parse_serve_args(args: impl IntoIterator<Item = String>) -> Result<ServeArgs, CliError> {
    let mut args = args.into_iter();
    let mut command: Option<String> = None;
    let mut config: Option<PathBuf> = None;
    let mut role: Option<Role> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Err(CliError::Help),
            "-c" | "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| CliError::Usage(format!("missing value for `{arg}`")))?;
                set_config(&mut config, PathBuf::from(value))?;
            }
            "--role" => {
                let value = args
                    .next()
                    .ok_or_else(|| CliError::Usage("missing value for `--role`".to_owned()))?;
                set_role(&mut role, &value)?;
            }
            other if other.starts_with("-c=") => {
                let value = &other[3..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `-c`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with("--config=") => {
                let value = &other[9..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `--config`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with("--role=") => {
                set_role(&mut role, &other[7..])?;
            }
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("unknown option `{other}`")));
            }
            other => {
                if command.is_some() {
                    return Err(CliError::Usage(format!("unexpected argument `{other}`")));
                }
                if other != "serve" {
                    return Err(CliError::Usage(format!("unknown command `{other}`")));
                }
                command = Some(other.to_owned());
            }
        }
    }

    if command.is_none() {
        return Err(CliError::Usage(
            "missing command (expected `serve`)".to_owned(),
        ));
    }
    let config = config.ok_or_else(|| CliError::Usage("missing `-c <config>`".to_owned()))?;
    let role = role.ok_or_else(|| CliError::Usage("missing `--role <role>`".to_owned()))?;
    Ok(ServeArgs { config, role })
}

fn set_config(slot: &mut Option<PathBuf>, value: PathBuf) -> Result<(), CliError> {
    if slot.replace(value).is_some() {
        return Err(CliError::Usage(
            "config flag specified more than once".to_owned(),
        ));
    }
    Ok(())
}

fn set_role(slot: &mut Option<Role>, value: &str) -> Result<(), CliError> {
    let parsed = Role::from_str(value).map_err(|error| CliError::Usage(error.to_string()))?;
    if slot.replace(parsed).is_some() {
        return Err(CliError::Usage(
            "role flag specified more than once".to_owned(),
        ));
    }
    Ok(())
}

// --------------------------------------------------------------------------
// `glue scas ...` argument parsing
// --------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ScasCommon {
    config: Option<PathBuf>,
    db: Option<PathBuf>,
    update_log: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScasIngestTarget {
    Archive(PathBuf),
    Directory(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
struct ScasIngestArgs {
    common: ScasCommon,
    target: ScasIngestTarget,
}

#[derive(Debug, PartialEq, Eq)]
struct ScasEtsiArgs {
    common: ScasCommon,
    specs: Vec<String>,
    latest_only: bool,
    cache_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct ScasReportArgs {
    common: ScasCommon,
    verz_old: PathBuf,
    verz_new: Option<PathBuf>,
    new_source: NewSource,
    check_latest: bool,
    ais_pdf: Option<PathBuf>,
    ais_version: Option<String>,
    extra_old_dir: Option<PathBuf>,
    extra_new_dir: Option<PathBuf>,
    out_path: PathBuf,
    json_path: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct ScasAisUpdateArgs {
    common: ScasCommon,
    ais_dir: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    ais_url: String,
    verz_url: String,
    refresh_verzeichnisse: bool,
    download: bool,
    check_latest: bool,
    extra_old_dir: Option<PathBuf>,
    extra_new_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct ScasUpdateArgs {
    common: ScasCommon,
    archive_dir: Option<PathBuf>,
    list_path: Option<PathBuf>,
    run_etsi: bool,
    etsi_specs: Vec<String>,
    etsi_latest_only: bool,
    etsi_cache_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScasDebugInput {
    Archive(PathBuf),
    Directory(PathBuf),
    Document(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
struct ScasTablesArgs {
    input: ScasDebugInput,
    kinds: Vec<ExportKind>,
    out_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct ScasPytestStubArgs {
    input: ScasDebugInput,
    out_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum ScasCommand {
    Ingest(ScasIngestArgs),
    Etsi(ScasEtsiArgs),
    Report(ScasReportArgs),
    AisReportUpdate(ScasAisUpdateArgs),
    Update(ScasUpdateArgs),
    Tables(ScasTablesArgs),
    PytestStub(ScasPytestStubArgs),
}

struct ScasArgCursor {
    items: Vec<String>,
    index: usize,
}

impl ScasArgCursor {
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

fn option_value(
    cursor: &mut ScasArgCursor,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, CliError> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(CliError::Usage(format!("missing value for `{flag}`")));
        }
        return Ok(value.to_owned());
    }
    cursor
        .next()
        .ok_or_else(|| CliError::Usage(format!("missing value for `{flag}`")))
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
    cursor: &mut ScasArgCursor,
    raw: &str,
    common: &mut ScasCommon,
) -> Result<bool, CliError> {
    if let Some(inline) = match_option(raw, &["-c", "--config"]) {
        let value = option_value(cursor, inline, raw)?;
        set_once(&mut common.config, PathBuf::from(value), raw)?;
        return Ok(true);
    }
    if let Some(inline) = match_option(raw, &["--db"]) {
        let value = option_value(cursor, inline, raw)?;
        set_once(&mut common.db, PathBuf::from(value), raw)?;
        return Ok(true);
    }
    if let Some(inline) = match_option(raw, &["--update-log"]) {
        let value = option_value(cursor, inline, raw)?;
        set_once(&mut common.update_log, PathBuf::from(value), raw)?;
        return Ok(true);
    }
    Ok(false)
}

fn parse_scas_args(args: impl IntoIterator<Item = String>) -> Result<ScasCommand, CliError> {
    let mut cursor = ScasArgCursor::new(args.into_iter().collect());
    let mut prefix = ScasCommon::default();
    loop {
        let Some(raw) = cursor.next() else {
            return Err(CliError::Usage(
                "missing SCAS command (expected ingest, etsi, report, ais-report-update, update, tables or pytest-stub)"
                    .to_owned(),
            ));
        };
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(&mut cursor, &raw, &mut prefix)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        return match raw.as_str() {
            "ingest" => parse_scas_ingest(&mut cursor, prefix),
            "etsi" => parse_scas_etsi(&mut cursor, prefix),
            "report" => parse_scas_report(&mut cursor, prefix),
            "ais-report-update" => parse_scas_ais_update(&mut cursor, prefix),
            "update" => parse_scas_update(&mut cursor, prefix),
            "tables" => parse_scas_tables(&mut cursor, prefix, false),
            "zip2tables" => parse_scas_tables(&mut cursor, prefix, true),
            "pytest-stub" | "pytest-stubs" | "zip2pyteststub" => {
                parse_scas_pytest_stub(&mut cursor, prefix)
            }
            other => Err(CliError::Usage(format!("unknown SCAS command `{other}`"))),
        };
    }
}

fn parse_specs_option(value: &str) -> Result<Vec<String>, CliError> {
    let mut specs = Vec::new();
    for raw in value.split(',') {
        let spec = raw.trim();
        if spec.is_empty() {
            return Err(CliError::Usage(
                "empty spec in `--specs` (expected comma-separated NFV-SEC numbers)".to_owned(),
            ));
        }
        if !specs.iter().any(|existing| existing == spec) {
            specs.push(spec.to_owned());
        }
    }
    Ok(specs)
}

fn require_db_or_config(common: &ScasCommon) -> Result<(), CliError> {
    if common.db.is_none() && common.config.is_none() {
        return Err(CliError::Usage(
            "missing `--db <db>` or `-c <config>`".to_owned(),
        ));
    }
    Ok(())
}

fn parse_scas_ingest(
    cursor: &mut ScasArgCursor,
    mut common: ScasCommon,
) -> Result<ScasCommand, CliError> {
    let mut target: Option<ScasIngestTarget> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["-d"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(
                &mut target,
                ScasIngestTarget::Archive(PathBuf::from(value)),
                &raw,
            )?;
        } else if let Some(inline) = match_option(&raw, &["-f"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(
                &mut target,
                ScasIngestTarget::Directory(PathBuf::from(value)),
                &raw,
            )?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let target = target.ok_or_else(|| {
        CliError::Usage("missing `-d <zip>` or `-f <dir>` for `glue scas ingest`".to_owned())
    })?;
    require_db_or_config(&common)?;
    Ok(ScasCommand::Ingest(ScasIngestArgs { common, target }))
}

fn parse_scas_etsi(
    cursor: &mut ScasArgCursor,
    mut common: ScasCommon,
) -> Result<ScasCommand, CliError> {
    let mut specs: Option<Vec<String>> = None;
    let mut latest_only = false;
    let mut cache_dir: Option<PathBuf> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--specs"]) {
            let value = option_value(cursor, inline, &raw)?;
            let parsed = parse_specs_option(&value)?;
            if specs.replace(parsed).is_some() {
                return Err(CliError::Usage(
                    "`--specs` specified more than once".to_owned(),
                ));
            }
        } else if let Some(inline) = match_option(&raw, &["--cache-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut cache_dir, PathBuf::from(value), &raw)?;
        } else if raw == "--latest-only" {
            latest_only = true;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    require_db_or_config(&common)?;
    Ok(ScasCommand::Etsi(ScasEtsiArgs {
        common,
        specs: specs.unwrap_or_default(),
        latest_only,
        cache_dir,
    }))
}

fn parse_scas_report(
    cursor: &mut ScasArgCursor,
    mut common: ScasCommon,
) -> Result<ScasCommand, CliError> {
    let mut verz_old: Option<PathBuf> = None;
    let mut verz_new: Option<PathBuf> = None;
    let mut new_source = NewSource::Latest;
    let mut check_latest = true;
    let mut ais_pdf: Option<PathBuf> = None;
    let mut ais_version: Option<String> = None;
    let mut extra_old_dir: Option<PathBuf> = None;
    let mut extra_new_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut json_path: Option<PathBuf> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--verz-old"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut verz_old, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--verz-new"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut verz_new, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--new-source"]) {
            let value = option_value(cursor, inline, &raw)?;
            new_source =
                NewSource::from_str(&value).map_err(|error| CliError::Usage(error.to_string()))?;
        } else if raw == "--check-latest" {
            check_latest = true;
        } else if raw == "--no-check-latest" {
            check_latest = false;
        } else if let Some(inline) = match_option(&raw, &["--ais-pdf"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut ais_pdf, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--ais-version"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut ais_version, value, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--extra-old-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut extra_old_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--extra-new-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut extra_new_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--out"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut out_path, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--json"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut json_path, PathBuf::from(value), &raw)?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let verz_old =
        verz_old.ok_or_else(|| CliError::Usage("missing `--verz-old <path>`".to_owned()))?;
    let out_path = out_path.ok_or_else(|| CliError::Usage("missing `--out <path>`".to_owned()))?;
    require_db_or_config(&common)?;
    Ok(ScasCommand::Report(ScasReportArgs {
        common,
        verz_old,
        verz_new,
        new_source,
        check_latest,
        ais_pdf,
        ais_version,
        extra_old_dir,
        extra_new_dir,
        out_path,
        json_path,
    }))
}

fn parse_scas_ais_update(
    cursor: &mut ScasArgCursor,
    mut common: ScasCommon,
) -> Result<ScasCommand, CliError> {
    let mut ais_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut ais_url = AIS_URL.to_owned();
    let mut verz_url = VERZ_URL.to_owned();
    let mut refresh_verzeichnisse = false;
    let mut download = true;
    let mut check_latest = true;
    let mut extra_old_dir: Option<PathBuf> = None;
    let mut extra_new_dir: Option<PathBuf> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--ais-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut ais_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--out-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut out_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--ais-url"]) {
            let value = option_value(cursor, inline, &raw)?;
            ais_url = value;
        } else if let Some(inline) = match_option(&raw, &["--verz-url"]) {
            let value = option_value(cursor, inline, &raw)?;
            verz_url = value;
        } else if raw == "--refresh-verzeichnisse" {
            refresh_verzeichnisse = true;
        } else if raw == "--download" {
            download = true;
        } else if raw == "--no-download" {
            download = false;
        } else if raw == "--check-latest" {
            check_latest = true;
        } else if raw == "--no-check-latest" {
            check_latest = false;
        } else if let Some(inline) = match_option(&raw, &["--extra-old-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut extra_old_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--extra-new-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut extra_new_dir, PathBuf::from(value), &raw)?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    require_db_or_config(&common)?;
    Ok(ScasCommand::AisReportUpdate(ScasAisUpdateArgs {
        common,
        ais_dir,
        out_dir,
        ais_url,
        verz_url,
        refresh_verzeichnisse,
        download,
        check_latest,
        extra_old_dir,
        extra_new_dir,
    }))
}

fn parse_scas_update(
    cursor: &mut ScasArgCursor,
    mut common: ScasCommon,
) -> Result<ScasCommand, CliError> {
    let mut archive_dir: Option<PathBuf> = None;
    let mut list_path: Option<PathBuf> = None;
    let mut run_etsi = false;
    let mut etsi_specs: Option<Vec<String>> = None;
    let mut etsi_latest_only = false;
    let mut etsi_cache_dir: Option<PathBuf> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--archive-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut archive_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--list"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut list_path, PathBuf::from(value), &raw)?;
        } else if raw == "--etsi" {
            run_etsi = true;
        } else if let Some(inline) = match_option(&raw, &["--specs"]) {
            let value = option_value(cursor, inline, &raw)?;
            let parsed = parse_specs_option(&value)?;
            if etsi_specs.replace(parsed).is_some() {
                return Err(CliError::Usage(
                    "`--specs` specified more than once".to_owned(),
                ));
            }
        } else if raw == "--etsi-latest-only" || raw == "--latest-only" {
            etsi_latest_only = true;
        } else if let Some(inline) = match_option(&raw, &["--etsi-cache-dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut etsi_cache_dir, PathBuf::from(value), &raw)?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    if common.config.is_none() {
        if common.db.is_none() {
            return Err(CliError::Usage(
                "missing `--db <db>` or `--config <path>`".to_owned(),
            ));
        }
        if archive_dir.is_none() {
            return Err(CliError::Usage(
                "missing `--archive-dir <dir>` or `--config <path>`".to_owned(),
            ));
        }
    }
    Ok(ScasCommand::Update(ScasUpdateArgs {
        common,
        archive_dir,
        list_path,
        run_etsi,
        etsi_specs: etsi_specs.unwrap_or_default(),
        etsi_latest_only,
        etsi_cache_dir,
    }))
}

fn reject_scas_debug_common(common: &ScasCommon, command: &str) -> Result<(), CliError> {
    let flag = if common.config.is_some() {
        "-c/--config"
    } else if common.db.is_some() {
        "--db"
    } else if common.update_log.is_some() {
        "--update-log"
    } else {
        return Ok(());
    };
    Err(CliError::Usage(format!(
        "`glue scas {command}` is a debug export and does not use {flag}"
    )))
}

fn reject_scas_debug_common_flag(raw: &str, command: &str) -> Result<(), CliError> {
    for flag in ["-c", "--config", "--db", "--update-log"] {
        if raw == flag || raw.starts_with(&format!("{flag}=")) {
            return Err(CliError::Usage(format!(
                "`glue scas {command}` is a debug export and does not use {flag}"
            )));
        }
    }
    Ok(())
}

fn parse_scas_debug_input_option(
    cursor: &mut ScasArgCursor,
    raw: &str,
    input: &mut Option<ScasDebugInput>,
) -> Result<bool, CliError> {
    if let Some(inline) = match_option(raw, &["-d", "--zip", "--archive"]) {
        let value = option_value(cursor, inline, raw)?;
        set_once(input, ScasDebugInput::Archive(PathBuf::from(value)), raw)?;
        return Ok(true);
    }
    if let Some(inline) = match_option(raw, &["-f", "--dir"]) {
        let value = option_value(cursor, inline, raw)?;
        set_once(input, ScasDebugInput::Directory(PathBuf::from(value)), raw)?;
        return Ok(true);
    }
    Ok(false)
}

fn parse_scas_tables(
    cursor: &mut ScasArgCursor,
    prefix: ScasCommon,
    legacy_zip2tables: bool,
) -> Result<ScasCommand, CliError> {
    reject_scas_debug_common(&prefix, "tables")?;
    let mut overview = false;
    let mut details = false;
    let mut ais = false;
    let mut input: Option<ScasDebugInput> = None;
    let mut out_dir: Option<PathBuf> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        reject_scas_debug_common_flag(&raw, "tables")?;
        match raw.as_str() {
            "-ot" | "--overview-table" | "--overview_table" | "--overview" => {
                overview = true;
                continue;
            }
            "-dt" | "--detailed-table" | "--detailed_table" | "--details" => {
                details = true;
                continue;
            }
            "-aist" | "--ais-table" | "--ais_table" | "--ais" => {
                ais = true;
                continue;
            }
            "-p" | "--python" | "--pytest-stub" | "--pytest-stubs" => {
                return Err(CliError::Usage(
                    "python test stubs are exported by `glue scas pytest-stub`, not `glue scas tables`"
                        .to_owned(),
                ));
            }
            "-sql" | "--sql" => {
                return Err(CliError::Usage(
                    "legacy `-sql` database ingestion is not a debug export; use `glue scas ingest`"
                        .to_owned(),
                ));
            }
            _ => {}
        }
        if parse_scas_debug_input_option(cursor, &raw, &mut input)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--out-dir", "--out_dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut out_dir, PathBuf::from(value), &raw)?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            set_once(
                &mut input,
                ScasDebugInput::Document(PathBuf::from(raw)),
                "input",
            )?;
        }
    }
    let mut kinds = Vec::new();
    if overview {
        kinds.push(ExportKind::OverviewTable);
    }
    if details {
        kinds.push(ExportKind::DetailsTable);
    }
    if ais {
        kinds.push(ExportKind::AisTable);
    }
    let defaulted_kinds = kinds.is_empty();
    if defaulted_kinds {
        if legacy_zip2tables {
            // Legacy `zip2tables.py` always wrote overview + detail tables.
            kinds.push(ExportKind::OverviewTable);
            kinds.push(ExportKind::DetailsTable);
        } else {
            return Err(CliError::Usage(
                "missing table selection (`-ot`, `-dt` or `-aist`) for `glue scas tables`"
                    .to_owned(),
            ));
        }
    }
    let input = input.ok_or_else(|| {
        CliError::Usage(
            "missing input: pass `-d <zip>`, `-f <dir>` or a document path for `glue scas tables`"
                .to_owned(),
        )
    })?;
    let out_dir = if legacy_zip2tables && defaulted_kinds && out_dir.is_none() {
        // Legacy `zip2tables.py` wrote `<stem>_overview.md` / `_detail.md` in
        // the current directory.
        Some(PathBuf::from("."))
    } else {
        out_dir
    };
    Ok(ScasCommand::Tables(ScasTablesArgs {
        input,
        kinds,
        out_dir,
    }))
}

fn parse_scas_pytest_stub(
    cursor: &mut ScasArgCursor,
    prefix: ScasCommon,
) -> Result<ScasCommand, CliError> {
    reject_scas_debug_common(&prefix, "pytest-stub")?;
    let mut input: Option<ScasDebugInput> = None;
    let mut out_dir: Option<PathBuf> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        reject_scas_debug_common_flag(&raw, "pytest-stub")?;
        match raw.as_str() {
            "-p" | "--python" | "--pytest-stub" | "--pytest-stubs" => continue,
            "-ot" | "--overview-table" | "--overview_table" | "-dt" | "--detailed-table"
            | "--detailed_table" | "-aist" | "--ais-table" | "--ais_table" => {
                return Err(CliError::Usage(
                    "table exports are written by `glue scas tables`, not `glue scas pytest-stub`"
                        .to_owned(),
                ));
            }
            "-sql" | "--sql" => {
                return Err(CliError::Usage(
                    "legacy `-sql` database ingestion is not a debug export; use `glue scas ingest`"
                        .to_owned(),
                ));
            }
            _ => {}
        }
        if parse_scas_debug_input_option(cursor, &raw, &mut input)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--out-dir", "--out_dir"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut out_dir, PathBuf::from(value), &raw)?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            set_once(
                &mut input,
                ScasDebugInput::Document(PathBuf::from(raw)),
                "input",
            )?;
        }
    }
    let input = input.ok_or_else(|| {
        CliError::Usage(
            "missing input: pass `-d <zip>`, `-f <dir>` or a document path for `glue scas pytest-stub`"
                .to_owned(),
        )
    })?;
    Ok(ScasCommand::PytestStub(ScasPytestStubArgs {
        input,
        out_dir,
    }))
}

// --------------------------------------------------------------------------
// `glue scas ...` execution
// --------------------------------------------------------------------------

struct LoadedScasDebugDocument {
    document: ScasDocument,
    warnings: Vec<String>,
    source_stem: String,
}

#[derive(Debug)]
enum ScasDebugError {
    InputNotFound {
        path: PathBuf,
    },
    UnsupportedInput {
        path: PathBuf,
        reason: String,
    },
    UnsupportedDocument {
        path: PathBuf,
        extension: Option<String>,
    },
    InvalidSourceName {
        path: PathBuf,
    },
    NoArchives {
        path: PathBuf,
    },
    Archive {
        path: PathBuf,
        source: ArchiveError,
    },
    ArchiveNoDocument {
        path: PathBuf,
    },
    ArchiveStem {
        path: PathBuf,
    },
    LegacyDocRequiresSoffice {
        path: PathBuf,
    },
    DocConvert {
        path: PathBuf,
        source: DocConvertError,
    },
    Ir {
        path: PathBuf,
        source: IrError,
    },
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Table {
        source: TableError,
    },
}

impl std::fmt::Display for ScasDebugError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InputNotFound { path } => write!(f, "input path does not exist: {}", path.display()),
            Self::UnsupportedInput { path, reason } => {
                write!(f, "unsupported debug export input {}: {reason}", path.display())
            }
            Self::UnsupportedDocument { path, extension } => {
                let found = extension
                    .as_deref()
                    .map(|ext| format!(".{ext}"))
                    .unwrap_or_else(|| "no extension".to_owned());
                write!(
                    f,
                    "unsupported SCAS debug document {} ({found}): expected .zip, a directory of .zip archives, or a .md/.docx/.pdf/.doc/.json IR document",
                    path.display()
                )
            }
            Self::InvalidSourceName { path } => {
                write!(f, "cannot derive a safe output name from input path {}", path.display())
            }
            Self::NoArchives { path } => {
                write!(f, "no .zip archives found in directory {}", path.display())
            }
            Self::Archive { path, source } => {
                write!(f, "SCAS ZIP archive error for {}: {source}", path.display())
            }
            Self::ArchiveNoDocument { path } => {
                write!(f, "no .doc/.docx document selected in {}", path.display())
            }
            Self::ArchiveStem { path } => {
                write!(f, "archive path has no usable archive stem: {}", path.display())
            }
            Self::LegacyDocRequiresSoffice { path } => write!(
                f,
                "legacy .doc conversion requires LibreOffice (`soffice`) in PATH for {}; provide an already-converted .docx/.md document or install LibreOffice",
                path.display()
            ),
            Self::DocConvert { path, source } => {
                write!(f, "failed to convert legacy .doc {}: {source}", path.display())
            }
            Self::Ir { path, source } => write!(f, "failed to parse document {}: {source}", path.display()),
            Self::Json { path, source } => {
                write!(f, "failed to parse document IR JSON {}: {source}", path.display())
            }
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
            Self::Table { source } => write!(f, "{source}"),
        }
    }
}

impl std::error::Error for ScasDebugError {}

impl From<ScasDebugError> for CliError {
    fn from(error: ScasDebugError) -> Self {
        CliError::Runtime(error.to_string())
    }
}

impl From<TableError> for ScasDebugError {
    fn from(source: TableError) -> Self {
        Self::Table { source }
    }
}

static NEXT_DEBUG_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct DebugTempDir {
    path: PathBuf,
}

impl DebugTempDir {
    fn new() -> io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = NEXT_DEBUG_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = base.join(format!("glue-scas-debug-{pid}-{id}-{nanos}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate a private temporary directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DebugTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn io_error(path: &Path, source: io::Error) -> ScasDebugError {
    if source.kind() == io::ErrorKind::NotFound {
        ScasDebugError::InputNotFound {
            path: path.to_path_buf(),
        }
    } else {
        ScasDebugError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

fn source_stem(path: &Path) -> Result<String, ScasDebugError> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ScasDebugError::InvalidSourceName {
            path: path.to_path_buf(),
        })
}

fn json_ir_source_stem(path: &Path) -> Result<String, ScasDebugError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| ScasDebugError::InvalidSourceName {
            path: path.to_path_buf(),
        })?;
    let stem = name
        .strip_suffix(".json")
        .map(|without_json| without_json.strip_suffix(".ir").unwrap_or(without_json))
        .unwrap_or(name);
    if stem.is_empty() {
        return Err(ScasDebugError::InvalidSourceName {
            path: path.to_path_buf(),
        });
    }
    Ok(stem.to_owned())
}

fn loaded_from_parse(
    parsed: glue_scas::parser::ScasParseResult,
    source_stem: String,
) -> LoadedScasDebugDocument {
    let warnings = parsed.warnings.iter().map(ToString::to_string).collect();
    LoadedScasDebugDocument {
        document: parsed.document,
        warnings,
        source_stem,
    }
}

fn load_scas_debug_document(path: &Path) -> Result<LoadedScasDebugDocument, ScasDebugError> {
    let metadata = fs::metadata(path).map_err(|source| io_error(path, source))?;
    if !metadata.is_file() {
        return Err(ScasDebugError::UnsupportedInput {
            path: path.to_path_buf(),
            reason: "expected a regular document file".to_owned(),
        });
    }
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("md" | "markdown" | "txt") => {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| ScasDebugError::InvalidSourceName {
                    path: path.to_path_buf(),
                })?;
            let text = fs::read_to_string(path).map_err(|source| io_error(path, source))?;
            let parsed = parse_text(&text, file_name);
            let stem = source_stem(path)?;
            Ok(loaded_from_parse(parsed, stem))
        }
        Some("docx") => {
            let stem = source_stem(path)?;
            let ir = parse_docx_file(path).map_err(|source| ScasDebugError::Ir {
                path: path.to_path_buf(),
                source,
            })?;
            let parsed = parse_ir_with_doc_file(&ir, format!("{stem}.md"));
            Ok(loaded_from_parse(parsed, stem))
        }
        Some("pdf") => {
            let stem = source_stem(path)?;
            let ir = parse_pdf_file(path).map_err(|source| ScasDebugError::Ir {
                path: path.to_path_buf(),
                source,
            })?;
            let parsed = parse_ir_with_doc_file(&ir, format!("{stem}.md"));
            Ok(loaded_from_parse(parsed, stem))
        }
        Some("json") => {
            let bytes = fs::read(path).map_err(|source| io_error(path, source))?;
            let ir: DocumentIr =
                serde_json::from_slice(&bytes).map_err(|source| ScasDebugError::Json {
                    path: path.to_path_buf(),
                    source,
                })?;
            let stem = json_ir_source_stem(path)?;
            let parsed = parse_ir_with_doc_file(&ir, format!("{stem}.md"));
            Ok(loaded_from_parse(parsed, stem))
        }
        Some("doc") => {
            let stem = source_stem(path)?;
            let work =
                DebugTempDir::new().map_err(|source| io_error(&std::env::temp_dir(), source))?;
            let copied = work.path().join("input.doc");
            fs::copy(path, &copied).map_err(|source| io_error(path, source))?;
            let converter = SofficeDocxConverter::discover().ok_or_else(|| {
                ScasDebugError::LegacyDocRequiresSoffice {
                    path: path.to_path_buf(),
                }
            })?;
            let produced = convert_doc_to_docx(&converter, &copied, DEFAULT_CONVERSION_TIMEOUT)
                .map_err(|source| ScasDebugError::DocConvert {
                    path: path.to_path_buf(),
                    source,
                })?;
            let ir = parse_docx_file(&produced).map_err(|source| ScasDebugError::Ir {
                path: path.to_path_buf(),
                source,
            })?;
            let parsed = parse_ir_with_doc_file(&ir, format!("{stem}.md"));
            Ok(loaded_from_parse(parsed, stem))
        }
        _ => Err(ScasDebugError::UnsupportedDocument {
            path: path.to_path_buf(),
            extension,
        }),
    }
}

fn load_scas_debug_archive(path: &Path) -> Result<LoadedScasDebugDocument, ScasDebugError> {
    let metadata = fs::metadata(path).map_err(|source| io_error(path, source))?;
    if !metadata.is_file() {
        return Err(ScasDebugError::UnsupportedInput {
            path: path.to_path_buf(),
            reason: "expected a ZIP archive file".to_owned(),
        });
    }
    let stem = archive_stem(path);
    if stem.is_empty() || stem == "." || stem == ".." {
        return Err(ScasDebugError::ArchiveStem {
            path: path.to_path_buf(),
        });
    }
    let work = DebugTempDir::new().map_err(|source| io_error(&std::env::temp_dir(), source))?;
    let extracted = extract_spec(path, work.path(), &ZipLimits::default()).map_err(|source| {
        ScasDebugError::Archive {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let names: Vec<String> = extracted
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && !is_macos_junk(&entry.name))
        .map(|entry| entry.name.clone())
        .collect();
    let chosen =
        select_document(&names, &stem).ok_or_else(|| ScasDebugError::ArchiveNoDocument {
            path: path.to_path_buf(),
        })?;
    let mut warnings = Vec::new();
    for name in &names {
        if name != &chosen {
            warnings.push(format!(
                "{}: Invalid file [{name}] found unzipping {}.",
                path.display(),
                path.display()
            ));
        }
    }
    let chosen_index = extracted
        .members
        .iter()
        .position(|member| member == &chosen)
        .ok_or_else(|| ScasDebugError::ArchiveNoDocument {
            path: path.to_path_buf(),
        })?;
    let chosen_path = &extracted.paths[chosen_index];
    let suffix = Path::new(&chosen)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    let doc_file = format!("{stem}.md");
    let parsed = match suffix.as_deref() {
        Some("docx") => {
            let ir = parse_docx_file(chosen_path).map_err(|source| ScasDebugError::Ir {
                path: path.to_path_buf(),
                source,
            })?;
            parse_ir_with_doc_file(&ir, &doc_file)
        }
        Some("doc") => {
            let converter = SofficeDocxConverter::discover().ok_or_else(|| {
                ScasDebugError::LegacyDocRequiresSoffice {
                    path: path.to_path_buf(),
                }
            })?;
            let produced = convert_doc_to_docx(&converter, chosen_path, DEFAULT_CONVERSION_TIMEOUT)
                .map_err(|source| ScasDebugError::DocConvert {
                    path: path.to_path_buf(),
                    source,
                })?;
            let ir = parse_docx_file(&produced).map_err(|source| ScasDebugError::Ir {
                path: path.to_path_buf(),
                source,
            })?;
            parse_ir_with_doc_file(&ir, &doc_file)
        }
        _ => {
            return Err(ScasDebugError::UnsupportedInput {
                path: path.to_path_buf(),
                reason: format!("selected document {chosen:?} is not a .doc/.docx file"),
            });
        }
    };
    warnings.extend(parsed.warnings.iter().map(ToString::to_string));
    Ok(LoadedScasDebugDocument {
        document: parsed.document,
        warnings,
        source_stem: stem,
    })
}

fn load_scas_debug_directory(dir: &Path) -> Result<Vec<LoadedScasDebugDocument>, ScasDebugError> {
    let read_dir = fs::read_dir(dir).map_err(|source| io_error(dir, source))?;
    let mut archives = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|source| io_error(dir, source))?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.ends_with(".zip") {
            continue;
        }
        let path = entry.path();
        if path.is_file() {
            archives.push((name.to_owned(), path));
        }
    }
    archives.sort_by(|left, right| left.0.cmp(&right.0));
    if archives.is_empty() {
        return Err(ScasDebugError::NoArchives {
            path: dir.to_path_buf(),
        });
    }
    archives
        .into_iter()
        .map(|(_, path)| load_scas_debug_archive(&path))
        .collect()
}

fn load_scas_debug_input(
    input: &ScasDebugInput,
) -> Result<Vec<LoadedScasDebugDocument>, ScasDebugError> {
    match input {
        ScasDebugInput::Archive(path) => Ok(vec![load_scas_debug_archive(path)?]),
        ScasDebugInput::Directory(dir) => load_scas_debug_directory(dir),
        ScasDebugInput::Document(path) => {
            let metadata = fs::metadata(path).map_err(|source| io_error(path, source))?;
            if metadata.is_dir() {
                load_scas_debug_directory(path)
            } else if path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            {
                Ok(vec![load_scas_debug_archive(path)?])
            } else {
                Ok(vec![load_scas_debug_document(path)?])
            }
        }
    }
}

fn write_debug_stdout(text: &str) -> Result<(), ScasDebugError> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|source| ScasDebugError::Io {
            path: PathBuf::from("<stdout>"),
            source,
        })
}

fn execute_scas_tables(args: &ScasTablesArgs) -> Result<(), ScasDebugError> {
    let documents = load_scas_debug_input(&args.input)?;
    if let Some(out_dir) = &args.out_dir {
        let mut exports = Vec::new();
        for loaded in &documents {
            for kind in &args.kinds {
                let relative = table_export_file_name(&loaded.source_stem, *kind)?;
                exports.push(GeneratedTableExport {
                    relative_path: PathBuf::from(relative),
                    contents: render_export(&loaded.document, *kind),
                });
            }
        }
        let written = write_table_exports(out_dir, &exports)?;
        for path in &written {
            println!("wrote {}", path.display());
        }
    } else {
        for loaded in &documents {
            for kind in &args.kinds {
                write_debug_stdout(&render_export(&loaded.document, *kind))?;
            }
        }
    }
    for loaded in &documents {
        for warning in &loaded.warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(())
}

fn execute_scas_pytest_stub(args: &ScasPytestStubArgs) -> Result<(), ScasDebugError> {
    let documents = load_scas_debug_input(&args.input)?;
    let mut stubs = Vec::new();
    for loaded in &documents {
        stubs.extend(glue_scas::tables::pytest_stubs(&loaded.document)?);
    }
    let out_dir = args.out_dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let written = write_pytest_stubs(&out_dir, &stubs)?;
    println!(
        "wrote {} test stub(s) under {}",
        written.len(),
        out_dir.display()
    );
    for loaded in &documents {
        for warning in &loaded.warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(())
}

fn build_runtime(
    common: &ScasCommon,
    archive_dir_override: Option<&Path>,
) -> Result<ScasRuntime, CliError> {
    let config = match &common.config {
        Some(path) => {
            let config = Config::load(path).map_err(GlueError::from)?;
            if config.role != Role::Scas {
                return Err(CliError::Runtime(format!(
                    "config `{}` is for role `{}`, expected `scas`",
                    path.display(),
                    config.role
                )));
            }
            Some(config)
        }
        None => None,
    };
    let mut paths = match &config {
        Some(config) => {
            let env: BTreeMap<String, String> = std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect();
            ScasPaths::from_config_and_env(config, &env)
        }
        None => {
            let db = common.db.clone().ok_or_else(|| {
                CliError::Usage("missing `--db <db>` or `-c <config>`".to_owned())
            })?;
            let parent = db
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            ScasPaths {
                archive_dir: parent.join("archive"),
                database_path: db,
                update_log_path: common
                    .update_log
                    .clone()
                    .unwrap_or_else(|| parent.join("update.log")),
                reports_dir: parent.join("reports"),
                state_dir: parent,
            }
        }
    };
    if let Some(db) = &common.db {
        paths.database_path = db.clone();
    }
    if let Some(log) = &common.update_log {
        paths.update_log_path = log.clone();
    }
    if let Some(archive_dir) = archive_dir_override {
        paths.archive_dir = archive_dir.to_path_buf();
    }
    let ais_dir = paths.state_dir.join("ais");
    Ok(ScasRuntime::new(paths, ais_dir, 2)?)
}

fn wait_for_operation(
    runtime: &ScasRuntime,
    submitted: SubmitOutcome,
) -> Result<Operation, CliError> {
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, existing } => {
            let detail = existing
                .map(|operation| format!(" (operation {} is {})", operation.id, operation.status))
                .unwrap_or_default();
            return Err(CliError::Runtime(format!(
                "SCAS resource `{resource}` is busy{detail}"
            )));
        }
    };
    let finished = runtime
        .wait(operation.id, CLI_OPERATION_TIMEOUT)?
        .ok_or_else(|| CliError::Runtime(format!("operation {} did not complete", operation.id)))?;
    if finished.status == OperationStatus::Succeeded {
        Ok(finished)
    } else {
        Err(CliError::Runtime(finished.error.unwrap_or_else(|| {
            format!(
                "operation {} ended with status {}",
                finished.id, finished.status
            )
        })))
    }
}

fn operation_result_str(operation: &Operation) -> Result<&str, CliError> {
    operation
        .result
        .as_deref()
        .ok_or_else(|| CliError::Runtime("operation succeeded without a result".to_owned()))
}

fn run_scas(args: &[String]) -> Result<(), CliError> {
    let command = parse_scas_args(args.iter().cloned())?;
    match command {
        ScasCommand::Ingest(args) => execute_scas_ingest(&args),
        ScasCommand::Etsi(args) => execute_scas_etsi(&args),
        ScasCommand::Report(args) => execute_scas_report(&args),
        ScasCommand::AisReportUpdate(args) => execute_scas_ais_update(&args),
        ScasCommand::Update(args) => execute_scas_update(&args),
        ScasCommand::Tables(args) => Ok(execute_scas_tables(&args)?),
        ScasCommand::PytestStub(args) => Ok(execute_scas_pytest_stub(&args)?),
    }
}

fn execute_scas_ingest(args: &ScasIngestArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None)?;
    let target = match &args.target {
        ScasIngestTarget::Archive(path) => ZipIngestTarget::Archive(path.clone()),
        ScasIngestTarget::Directory(path) => ZipIngestTarget::Directory(path.clone()),
    };
    let submitted = runtime.submit_zip_ingest(target, ZipRunOptions::default(), Some("cli"))?;
    let operation = wait_for_operation(&runtime, submitted)?;
    let outcome: ZipRunOutcome = serde_json::from_str(operation_result_str(&operation)?)
        .map_err(|error| CliError::Runtime(format!("invalid operation result JSON: {error}")))?;
    if outcome.processed == 1 {
        if let Some(first) = outcome.results.first() {
            if let Some(doc_id) = &first.doc_id {
                println!("ingested {} -> {doc_id}", first.archive.display());
            }
        }
    }
    println!(
        "{} archive(s): {} succeeded, {} failed",
        outcome.processed, outcome.succeeded, outcome.failed
    );
    for error in &outcome.errors {
        eprintln!("warning: {error}");
    }
    runtime.shutdown();
    Ok(())
}

fn execute_scas_etsi(args: &ScasEtsiArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None)?;
    let submitted = runtime.submit_etsi_ingest(
        EtsiRunOptions {
            specs: args.specs.clone(),
            latest_only: args.latest_only,
            cache_dir: args.cache_dir.clone(),
            update_log_path: None,
            fetcher: None,
        },
        Some("cli"),
    )?;
    let operation = wait_for_operation(&runtime, submitted)?;
    let outcome: EtsiRunOutcome = serde_json::from_str(operation_result_str(&operation)?)
        .map_err(|error| CliError::Runtime(format!("invalid operation result JSON: {error}")))?;
    println!(
        "ETSI ingest [{}]: {} edition(s) ingested, {} new tests, {} failed, {} missing PDF",
        outcome.specs.join(","),
        outcome.editions_ingested,
        outcome.new_tests,
        outcome.editions_failed,
        outcome.editions_missing_pdf
    );
    println!(
        "warnings={} errors={}",
        outcome.warnings.len(),
        outcome.errors.len()
    );
    runtime.shutdown();
    Ok(())
}

fn execute_scas_report(args: &ScasReportArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None)?;
    let submitted = runtime.submit_report(
        ReportRunOptions {
            report: ReportOptions {
                verz_old_path: args.verz_old.clone(),
                verz_new_path: args.verz_new.clone(),
                ais_version: args.ais_version.clone(),
                ais_pdf: args.ais_pdf.clone(),
                new_source: args.new_source,
                extra_old_dir: args.extra_old_dir.clone(),
                extra_new_dir: args.extra_new_dir.clone(),
                generated_at: None,
            },
            out_path: args.out_path.clone(),
            json_path: args.json_path.clone(),
            check_latest: args.check_latest,
            latest_lookup: None,
            oneshot: None,
        },
        Some("cli"),
    )?;
    let operation = wait_for_operation(&runtime, submitted)?;
    let outcome: ReportRunOutcome = serde_json::from_str(operation_result_str(&operation)?)
        .map_err(|error| CliError::Runtime(format!("invalid operation result JSON: {error}")))?;
    println!(
        "wrote {} ({} chars)",
        outcome.markdown_path.display(),
        outcome.markdown_chars
    );
    if let Some(json_path) = &outcome.json_path {
        println!(
            "wrote {} ({} refinements)",
            json_path.display(),
            outcome.refinement_count
        );
    }
    println!("warnings={}", outcome.warning_count);
    runtime.shutdown();
    Ok(())
}

fn execute_scas_ais_update(args: &ScasAisUpdateArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None)?;
    let ais_dir = args
        .ais_dir
        .clone()
        .unwrap_or_else(|| runtime.ais_dir().to_path_buf());
    let out_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| runtime.reports_dir().to_path_buf());
    let submitted = runtime.submit_ais_report_update(
        AisReportUpdateOptions {
            ais_dir,
            out_dir,
            ais_url: args.ais_url.clone(),
            verz_url: args.verz_url.clone(),
            refresh_verzeichnisse: args.refresh_verzeichnisse,
            download: args.download,
            check_latest: args.check_latest,
            extra_old_dir: args.extra_old_dir.clone(),
            extra_new_dir: args.extra_new_dir.clone(),
            generated_at: None,
            fetcher: None,
            latest_lookup: None,
            oneshot: None,
        },
        Some("cli"),
    )?;
    let operation = wait_for_operation(&runtime, submitted)?;
    let outcome: AisReportUpdateOutcome = serde_json::from_str(operation_result_str(&operation)?)
        .map_err(|error| {
        CliError::Runtime(format!("invalid operation result JSON: {error}"))
    })?;
    println!(
        "report: {} + {}",
        outcome.markdown_path.display(),
        outcome.json_path.display()
    );
    let verdicts = serde_json::to_string(&outcome.verdict_counts).unwrap_or_default();
    println!(
        "AIS {} refinements={} verdicts={verdicts}",
        outcome.ais_version.as_deref().unwrap_or("None"),
        outcome.refinement_count
    );
    println!("warnings={}", outcome.warning_count);
    runtime.shutdown();
    Ok(())
}

fn execute_scas_update(args: &ScasUpdateArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, args.archive_dir.as_deref())?;
    let archive_dir = runtime.paths().archive_dir.clone();
    let submitted = runtime.submit_update(
        ScasUpdateOptions {
            archive_dir,
            list_path: args.list_path.clone(),
            run_etsi: args.run_etsi,
            etsi_specs: args.etsi_specs.clone(),
            etsi_latest_only: args.etsi_latest_only,
            etsi_cache_dir: args.etsi_cache_dir.clone(),
            ..ScasUpdateOptions::default()
        },
        Some("cli"),
    )?;
    let operation = wait_for_operation(&runtime, submitted)?;
    let outcome: ScasUpdateOutcome = serde_json::from_str(operation_result_str(&operation)?)
        .map_err(|error| CliError::Runtime(format!("invalid operation result JSON: {error}")))?;
    println!("SCAS database rebuilt at {}", outcome.db_path.display());
    if let Some(backup) = &outcome.backup_path {
        println!("backup: {}", backup.display());
    }
    println!(
        "documents={} tests={} links={}",
        outcome.validation.doc_count,
        outcome.validation.test_count,
        outcome.validation.test_to_doc_count
    );
    println!(
        "zips: {} processed, {} succeeded, {} failed",
        outcome.zip_processed, outcome.zip_succeeded, outcome.zip_failed
    );
    if let Some(etsi) = &outcome.etsi {
        println!(
            "ETSI: {} edition(s) ingested, {} new tests",
            etsi.editions_ingested, etsi.new_tests
        );
    }
    println!("warnings={}", outcome.warnings.len());
    runtime.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::specs::{
        parse_specs_args, SpecsCatalogArgs, SpecsCommand, SpecsCommon, SpecsDownloadArgs,
    };

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn accepts_config_before_or_after_serve() {
        let before = parse_serve_args(args(&[
            "-c",
            "/etc/glue/hub.toml",
            "serve",
            "--role",
            "hub",
        ]))
        .unwrap();
        let after = parse_serve_args(args(&[
            "serve",
            "--role=hub",
            "--config=/etc/glue/hub.toml",
        ]))
        .unwrap();
        let expected = ServeArgs {
            config: PathBuf::from("/etc/glue/hub.toml"),
            role: Role::Hub,
        };
        assert_eq!(before, expected);
        assert_eq!(after, expected);
    }

    #[test]
    fn accepts_all_roles() {
        for role in Role::ALL {
            let parsed = parse_serve_args(args(&[
                "serve",
                "--role",
                role.as_str(),
                "-c",
                "/etc/glue/role.toml",
            ]))
            .unwrap();
            assert_eq!(parsed.role, role);
        }
    }

    #[test]
    fn rejects_missing_or_unknown_arguments() {
        assert!(matches!(
            parse_serve_args(args(&["serve", "--role", "hub"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_serve_args(args(&["-c", "x.toml", "serve", "--role", "bogus"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_serve_args(args(&["-c", "x.toml", "run", "--role", "hub"])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn parses_scas_ingest_single_and_directory_modes() {
        let single = parse_scas_args(args(&[
            "ingest",
            "-d",
            "33511-g00.zip",
            "--db",
            "/tmp/scas.db",
        ]))
        .unwrap();
        assert_eq!(
            single,
            ScasCommand::Ingest(ScasIngestArgs {
                common: ScasCommon {
                    config: None,
                    db: Some(PathBuf::from("/tmp/scas.db")),
                    update_log: None,
                },
                target: ScasIngestTarget::Archive(PathBuf::from("33511-g00.zip")),
            })
        );
        let dir = parse_scas_args(args(&[
            "ingest",
            "-f",
            "zips",
            "--db=/tmp/scas.db",
            "--update-log=/tmp/update.log",
        ]))
        .unwrap();
        match dir {
            ScasCommand::Ingest(parsed) => {
                assert_eq!(
                    parsed.target,
                    ScasIngestTarget::Directory(PathBuf::from("zips"))
                );
                assert_eq!(
                    parsed.common.update_log,
                    Some(PathBuf::from("/tmp/update.log"))
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(matches!(
            parse_scas_args(args(&["ingest", "-d", "a.zip", "-f", "zips"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["ingest", "--db", "x.db"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["ingest", "-d", "a.zip"])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn parses_scas_etsi_specs_and_toggles() {
        let parsed = parse_scas_args(args(&[
            "etsi",
            "--db",
            "scas.db",
            "--specs",
            "028, 029,028",
            "--latest-only",
            "--cache-dir",
            "etsi-cache",
        ]))
        .unwrap();
        let ScasCommand::Etsi(etsi) = parsed else {
            panic!("expected etsi command");
        };
        assert_eq!(etsi.specs, vec!["028".to_owned(), "029".to_owned()]);
        assert!(etsi.latest_only);
        assert_eq!(etsi.cache_dir, Some(PathBuf::from("etsi-cache")));
        assert!(matches!(
            parse_scas_args(args(&["etsi", "--db", "scas.db", "--specs", "028,"])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn parses_scas_report_and_config_flags() {
        let parsed = parse_scas_args(args(&[
            "--config",
            "/etc/glue/scas.toml",
            "report",
            "--verz-old",
            "old.csv",
            "--verz-new",
            "new.csv",
            "--new-source=verzeichnisse",
            "--ais-version",
            "9.9",
            "--extra-old-dir",
            "old",
            "--extra-new-dir",
            "new",
            "--no-check-latest",
            "--out",
            "report.md",
            "--json",
            "report.json",
        ]))
        .unwrap();
        let ScasCommand::Report(report) = parsed else {
            panic!("expected report command");
        };
        assert_eq!(
            report.common.config,
            Some(PathBuf::from("/etc/glue/scas.toml"))
        );
        assert_eq!(report.new_source, NewSource::Verzeichnisse);
        assert!(!report.check_latest);
        assert_eq!(report.ais_version.as_deref(), Some("9.9"));
        assert_eq!(report.out_path, PathBuf::from("report.md"));
        assert_eq!(report.json_path, Some(PathBuf::from("report.json")));
        assert!(matches!(
            parse_scas_args(args(&["report", "--db", "x.db", "--out", "r.md"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&[
                "report",
                "--db",
                "x.db",
                "--verz-old",
                "o.csv",
                "--new-source",
                "bogus",
                "--out",
                "r.md"
            ])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn parses_scas_ais_update_and_update_commands() {
        let ais = parse_scas_args(args(&[
            "ais-report-update",
            "--db",
            "scas.db",
            "--ais-dir",
            "ais",
            "--out-dir",
            "out",
            "--refresh-verzeichnisse",
            "--no-download",
            "--no-check-latest",
        ]))
        .unwrap();
        let ScasCommand::AisReportUpdate(ais) = ais else {
            panic!("expected ais-report-update");
        };
        assert!(ais.refresh_verzeichnisse);
        assert!(!ais.download);
        assert!(!ais.check_latest);
        assert_eq!(ais.ais_url, AIS_URL);
        assert_eq!(ais.verz_url, VERZ_URL);

        let update = parse_scas_args(args(&[
            "update",
            "--db",
            "scas.db",
            "--archive-dir",
            "archive",
            "--list",
            "scas_list.txt",
            "--etsi",
            "--specs",
            "029",
            "--etsi-latest-only",
            "--etsi-cache-dir",
            "cache",
        ]))
        .unwrap();
        let ScasCommand::Update(update) = update else {
            panic!("expected update command");
        };
        assert_eq!(update.archive_dir, Some(PathBuf::from("archive")));
        assert_eq!(update.list_path, Some(PathBuf::from("scas_list.txt")));
        assert!(update.run_etsi);
        assert!(update.etsi_latest_only);
        assert_eq!(update.etsi_specs, vec!["029".to_owned()]);

        let config_update =
            parse_scas_args(args(&["update", "--config", "/etc/glue/scas.toml"])).unwrap();
        let ScasCommand::Update(update) = config_update else {
            panic!("expected update command");
        };
        assert_eq!(
            update.common.config,
            Some(PathBuf::from("/etc/glue/scas.toml"))
        );

        assert!(matches!(
            parse_scas_args(args(&["update", "--db", "scas.db"])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn scas_help_and_usage_errors() {
        assert!(matches!(
            parse_scas_args(args(&["--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_scas_args(args(&["ingest", "--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_scas_args(args(&[])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["bogus"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["ingest", "--unknown"])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn split_scas_args_accepts_leading_config() {
        assert_eq!(
            split_scas_args(&args(&["scas", "etsi", "--db", "x.db"])),
            Some(args(&["etsi", "--db", "x.db"]))
        );
        assert_eq!(
            split_scas_args(&args(&["-c", "scas.toml", "scas", "report"])),
            Some(args(&["-c", "scas.toml", "report"]))
        );
        assert_eq!(
            split_scas_args(&args(&["--config=scas.toml", "scas", "update"])),
            Some(args(&["--config=scas.toml", "update"]))
        );
        assert_eq!(
            split_scas_args(&args(&["serve", "--role", "scas", "-c", "x.toml"])),
            None
        );
    }

    #[test]
    fn parses_scas_debug_table_exports_and_aliases() {
        let parsed = parse_scas_args(args(&[
            "tables",
            "-ot",
            "--detailed_table",
            "-aist",
            "-d",
            "33129-1-020.zip",
            "--out-dir",
            "out",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            ScasCommand::Tables(ScasTablesArgs {
                input: ScasDebugInput::Archive(PathBuf::from("33129-1-020.zip")),
                kinds: vec![
                    ExportKind::OverviewTable,
                    ExportKind::DetailsTable,
                    ExportKind::AisTable,
                ],
                out_dir: Some(PathBuf::from("out")),
            })
        );

        let alias =
            parse_scas_args(args(&["zip2tables", "--overview_table", "33511-h00.docx"])).unwrap();
        assert_eq!(
            alias,
            ScasCommand::Tables(ScasTablesArgs {
                input: ScasDebugInput::Document(PathBuf::from("33511-h00.docx")),
                kinds: vec![ExportKind::OverviewTable],
                out_dir: None,
            })
        );

        // The legacy alias defaults to overview + detail files in the cwd.
        let alias_default = parse_scas_args(args(&["zip2tables", "33129-1-020.zip"])).unwrap();
        assert_eq!(
            alias_default,
            ScasCommand::Tables(ScasTablesArgs {
                input: ScasDebugInput::Document(PathBuf::from("33129-1-020.zip")),
                kinds: vec![ExportKind::OverviewTable, ExportKind::DetailsTable,],
                out_dir: Some(PathBuf::from(".")),
            })
        );

        let directory = parse_scas_args(args(&["tables", "-aist", "-f", "zips"])).unwrap();
        assert_eq!(
            directory,
            ScasCommand::Tables(ScasTablesArgs {
                input: ScasDebugInput::Directory(PathBuf::from("zips")),
                kinds: vec![ExportKind::AisTable],
                out_dir: None,
            })
        );

        assert!(matches!(
            parse_scas_args(args(&["tables", "33511-h00.md"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["tables", "-ot"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["tables", "-ot", "-d", "a.zip", "-f", "zips"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["tables", "-ot", "-p", "33511-h00.md"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["tables", "-ot", "-sql", "33511-h00.md"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["tables", "-ot", "--db", "x.db", "a.zip"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["-c", "scas.toml", "tables", "-ot", "a.md"])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn parses_scas_debug_pytest_stub_and_aliases() {
        let default = parse_scas_args(args(&["pytest-stub", "-p", "33511-h00.md"])).unwrap();
        assert_eq!(
            default,
            ScasCommand::PytestStub(ScasPytestStubArgs {
                input: ScasDebugInput::Document(PathBuf::from("33511-h00.md")),
                out_dir: None,
            })
        );

        let alias = parse_scas_args(args(&[
            "zip2pyteststub",
            "-d",
            "33129-1-020.zip",
            "--out-dir=out",
        ]))
        .unwrap();
        assert_eq!(
            alias,
            ScasCommand::PytestStub(ScasPytestStubArgs {
                input: ScasDebugInput::Archive(PathBuf::from("33129-1-020.zip")),
                out_dir: Some(PathBuf::from("out")),
            })
        );

        let directory =
            parse_scas_args(args(&["pytest-stubs", "-f", "zips", "--out-dir", "stubs"])).unwrap();
        assert_eq!(
            directory,
            ScasCommand::PytestStub(ScasPytestStubArgs {
                input: ScasDebugInput::Directory(PathBuf::from("zips")),
                out_dir: Some(PathBuf::from("stubs")),
            })
        );

        assert!(matches!(
            parse_scas_args(args(&["pytest-stub"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["pytest-stub", "-ot", "a.md"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["pytest-stub", "a.md", "b.md"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_scas_args(args(&["pytest-stub", "--update-log", "x.log", "a.md"])),
            Err(CliError::Usage(_))
        ));
    }

    // ----------------------------------------------------------------------
    // `glue stats ...` argument parsing
    // ----------------------------------------------------------------------

    use crate::stats::{
        parse_stats_args, StatsCommand, StatsCommon, StatsFetchMeetingsArgs,
        StatsFetchParticipantsArgs, StatsImportArgs, StatsIngestArgs, StatsPruneArgs,
        StatsRecipeArgs, StatsResolveApplyArgs, StatsResolveExportArgs, StatsRunArgs,
        StatsStatusArgs,
    };
    use chrono::{DateTime, Utc};
    use glue_stats::recipes::{
        AnimationScaleOption, AnimationVariant, AttendanceRunParams, BasisOption, CountriesParams,
        CountryPieParams, GrainOption, PlotVariant, PresenceOption, RolesPieParams, Sa3AllParams,
        Sa3AnimateParams, Sa3PlotParams, Sa3SingleParams,
    };
    use glue_stats::sa3::{AnimationMode, AnimationSort};
    use glue_stats::Recipe;

    fn stats_utc(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    fn common(config: Option<&str>, json: bool) -> StatsCommon {
        StatsCommon {
            config: config.map(PathBuf::from),
            json,
        }
    }

    #[test]
    fn split_mcp_args_accepts_leading_config() {
        assert_eq!(
            split_mcp_args(&args(&["mcp", "-c", "sa3.toml"])),
            Some(args(&["-c", "sa3.toml"]))
        );
        assert_eq!(
            split_mcp_args(&args(&["-c", "sa3.toml", "mcp"])),
            Some(args(&["-c", "sa3.toml"]))
        );
        assert_eq!(
            split_mcp_args(&args(&[
                "--config",
                "sa3.toml",
                "mcp",
                "--http",
                "127.0.0.1:5555"
            ])),
            Some(args(&["--config", "sa3.toml", "--http", "127.0.0.1:5555"]))
        );
        assert_eq!(
            split_mcp_args(&args(&["--config=sa3.toml", "mcp"])),
            Some(args(&["--config=sa3.toml"]))
        );
        assert_eq!(
            split_mcp_args(&args(&["-c=sa3.toml", "mcp"])),
            Some(args(&["-c=sa3.toml"]))
        );
        assert_eq!(
            split_mcp_args(&args(&["serve", "--role", "sa3", "-c", "x.toml"])),
            None
        );
    }

    #[test]
    fn split_stats_args_accepts_leading_config() {
        assert_eq!(
            split_stats_args(&args(&["stats", "status", "--json"])),
            Some(args(&["status", "--json"]))
        );
        assert_eq!(
            split_stats_args(&args(&["-c", "stats.toml", "stats", "status"])),
            Some(args(&["-c", "stats.toml", "status"]))
        );
        assert_eq!(
            split_stats_args(&args(&["--config", "stats.toml", "stats", "prune"])),
            Some(args(&["--config", "stats.toml", "prune"]))
        );
        assert_eq!(
            split_stats_args(&args(&["--config=stats.toml", "stats", "ingest"])),
            Some(args(&["--config=stats.toml", "ingest"]))
        );
        assert_eq!(
            split_stats_args(&args(&["-c=stats.toml", "stats", "ingest"])),
            Some(args(&["-c=stats.toml", "ingest"]))
        );
        assert_eq!(
            split_stats_args(&args(&["serve", "--role", "stats", "-c", "x.toml"])),
            None
        );
    }

    #[test]
    fn split_meeting_args_accepts_leading_config() {
        assert_eq!(
            split_meeting_args(&args(&[
                "meeting",
                "--session",
                "SA3#900",
                "--config",
                "s.toml"
            ])),
            Some(args(&["--session", "SA3#900", "--config", "s.toml"]))
        );
        assert_eq!(
            split_meeting_args(&args(&["-c", "s.toml", "meeting", "--session", "SA3#900"])),
            Some(args(&["-c", "s.toml", "--session", "SA3#900"]))
        );
        assert_eq!(
            split_meeting_args(&args(&[
                "--config",
                "s.toml",
                "meeting",
                "--session=SA3#900"
            ])),
            Some(args(&["--config", "s.toml", "--session=SA3#900"]))
        );
        assert_eq!(
            split_meeting_args(&args(&["-c=s.toml", "meeting", "--session", "SA3#900"])),
            Some(args(&["-c=s.toml", "--session", "SA3#900"]))
        );
        assert_eq!(
            split_meeting_args(&args(&[
                "--config=s.toml",
                "meeting",
                "--session",
                "SA3#900"
            ])),
            Some(args(&["--config=s.toml", "--session", "SA3#900"]))
        );
        for other in [
            vec!["serve", "--role", "session", "-c", "s.toml"],
            vec!["mcp", "-c", "s.toml"],
            vec!["-c", "s.toml", "stats", "status"],
        ] {
            assert_eq!(split_meeting_args(&args(&other)), None, "{other:?}");
        }
    }

    #[test]
    fn split_daily_args_accepts_leading_config() {
        assert_eq!(
            split_daily_args(&args(&["daily", "--json"])),
            Some(args(&["--json"]))
        );
        assert_eq!(
            split_daily_args(&args(&["-c", "hub.toml", "daily", "--json"])),
            Some(args(&["-c", "hub.toml", "--json"]))
        );
        assert_eq!(
            split_daily_args(&args(&["--config", "hub.toml", "daily"])),
            Some(args(&["--config", "hub.toml"]))
        );
        assert_eq!(
            split_daily_args(&args(&["--config=hub.toml", "daily"])),
            Some(args(&["--config=hub.toml"]))
        );
        assert_eq!(
            split_daily_args(&args(&["-c=hub.toml", "daily", "--json"])),
            Some(args(&["-c=hub.toml", "--json"]))
        );
        assert_eq!(
            split_daily_args(&args(&["serve", "--role", "hub", "-c", "x.toml"])),
            None
        );
    }

    #[test]
    fn parses_daily_args_and_rejects_bad_flags() {
        assert_eq!(
            parse_daily_args(args(&["-c", "hub.toml", "--json"])).unwrap(),
            DailyArgs {
                config: Some(PathBuf::from("hub.toml")),
                json: true,
            }
        );
        assert_eq!(
            parse_daily_args(args(&["--config=hub.toml"])).unwrap(),
            DailyArgs {
                config: Some(PathBuf::from("hub.toml")),
                json: false,
            }
        );
        assert_eq!(
            parse_daily_args(args(&["--config", "hub.toml", "--json", "--json"])).unwrap(),
            DailyArgs {
                config: Some(PathBuf::from("hub.toml")),
                json: true,
            }
        );
        assert_eq!(
            parse_daily_args(args(&["-c=hub.toml"])).unwrap(),
            DailyArgs {
                config: Some(PathBuf::from("hub.toml")),
                json: false,
            }
        );
        assert_eq!(
            parse_daily_args(args(&["--json"])).unwrap(),
            DailyArgs {
                config: None,
                json: true,
            }
        );
        assert!(matches!(
            parse_daily_args(args(&["--help"])),
            Err(CliError::Help)
        ));
        for bad in [
            vec!["-c"],
            vec!["--config"],
            vec!["-c", "--json"],
            vec!["--config", "--json"],
            vec!["-c", ""],
            vec!["-c="],
            vec!["--config="],
            vec!["-c", "a.toml", "-c", "b.toml"],
            vec!["--unknown"],
            vec!["extra"],
        ] {
            assert!(
                matches!(parse_daily_args(args(&bad)), Err(CliError::Usage(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn parses_meeting_command_args() {
        for parsed in [
            parse_meeting_args(args(&["--session", "SA3#900", "--config", "s.toml"])).unwrap(),
            parse_meeting_args(args(&["--config", "s.toml", "--session=SA3#900"])).unwrap(),
            parse_meeting_args(args(&["-c", "s.toml", "--session", "SA3#900"])).unwrap(),
            parse_meeting_args(args(&["--session=SA3#900", "--config=s.toml"])).unwrap(),
        ] {
            assert_eq!(
                parsed,
                MeetingArgs {
                    config: PathBuf::from("s.toml"),
                    session: "SA3#900".to_owned(),
                }
            );
        }
        assert!(matches!(
            parse_meeting_args(args(&["--session", "SA3#900"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_meeting_args(args(&["--config", "s.toml"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_meeting_args(args(&["--session", "", "--config", "s.toml"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_meeting_args(args(&[
                "--session",
                "a",
                "--session",
                "b",
                "--config",
                "s.toml"
            ])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_meeting_args(args(&[
                "--session",
                "SA3#900",
                "--config",
                "s.toml",
                "extra"
            ])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_meeting_args(args(&[
                "--session",
                "SA3#900",
                "--config",
                "s.toml",
                "--bogus"
            ])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_meeting_args(args(&["--help"])),
            Err(CliError::Help)
        ));
    }

    #[test]
    fn parses_stats_status_ingest_resolve_import_and_prune() {
        let status = parse_stats_args(args(&["-c", "stats.toml", "status", "--json"])).unwrap();
        assert_eq!(
            status,
            StatsCommand::Status(StatsStatusArgs {
                common: common(Some("stats.toml"), true),
            })
        );
        let status_after =
            parse_stats_args(args(&["status", "--config=stats.toml", "--json"])).unwrap();
        assert_eq!(
            status_after,
            StatsCommand::Status(StatsStatusArgs {
                common: common(Some("stats.toml"), true),
            })
        );

        let ingest = parse_stats_args(args(&[
            "ingest",
            "--raw",
            "raw",
            "--db=/tmp/db.sqlite",
            "--json",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            ingest,
            StatsCommand::Ingest(StatsIngestArgs {
                common: common(Some("stats.toml"), true),
                raw: Some(PathBuf::from("raw")),
                db: Some(PathBuf::from("/tmp/db.sqlite")),
            })
        );

        let export = parse_stats_args(args(&[
            "resolve",
            "export",
            "--out",
            "review.csv",
            "--version",
            "2",
            "--min-attendance",
            "3",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            export,
            StatsCommand::ResolveExport(StatsResolveExportArgs {
                common: common(Some("stats.toml"), false),
                out: Some(PathBuf::from("review.csv")),
                version: 2,
                min_attendance: 3,
            })
        );
        let export_defaults =
            parse_stats_args(args(&["resolve", "export", "-c", "stats.toml"])).unwrap();
        assert_eq!(
            export_defaults,
            StatsCommand::ResolveExport(StatsResolveExportArgs {
                common: common(Some("stats.toml"), false),
                out: None,
                version: 1,
                min_attendance: 1,
            })
        );

        let apply = parse_stats_args(args(&[
            "resolve",
            "--config=stats.toml",
            "apply",
            "--decisions",
            "decisions.csv",
            "--version",
            "1",
            "--json",
        ]))
        .unwrap();
        assert_eq!(
            apply,
            StatsCommand::ResolveApply(StatsResolveApplyArgs {
                common: common(Some("stats.toml"), true),
                decisions: Some(PathBuf::from("decisions.csv")),
                version: 1,
            })
        );

        let import = parse_stats_args(args(&[
            "import",
            "legacy",
            "--label",
            "old",
            "--created-at",
            "2026-01-02T03:04:05Z",
            "--json",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            import,
            StatsCommand::Import(StatsImportArgs {
                common: common(Some("stats.toml"), true),
                source: PathBuf::from("legacy"),
                label: Some("old".to_owned()),
                created_at: Some(stats_utc("2026-01-02T03:04:05Z")),
            })
        );

        let prune = parse_stats_args(args(&["prune", "--keep=5", "-c", "stats.toml"])).unwrap();
        assert_eq!(
            prune,
            StatsCommand::Prune(StatsPruneArgs {
                common: common(Some("stats.toml"), false),
                keep: 5,
            })
        );
    }

    #[test]
    fn parses_stats_fetch_commands_without_password_flags() {
        let meetings = parse_stats_args(args(&[
            "fetch",
            "meetings",
            "--start",
            "2024-01-01",
            "--end=2024-02-01",
            "--refresh",
            "--user",
            "alice",
            "--json",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            meetings,
            StatsCommand::FetchMeetings(StatsFetchMeetingsArgs {
                common: common(Some("stats.toml"), true),
                start: "2024-01-01".to_owned(),
                end: "2024-02-01".to_owned(),
                refresh: true,
                user: Some("alice".to_owned()),
            })
        );
        let defaults = parse_stats_args(args(&["fetch", "meetings", "-c", "stats.toml"])).unwrap();
        let StatsCommand::FetchMeetings(defaults) = defaults else {
            panic!("expected fetch meetings");
        };
        assert_eq!(defaults.start, "2024-01-01 00:00:00");
        assert_eq!(defaults.end, "2026-09-01 00:00:00");
        assert!(!defaults.refresh);
        assert!(defaults.user.is_none());

        let participants = parse_stats_args(args(&[
            "fetch",
            "participants",
            "--all",
            "--refresh",
            "--user=bob",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            participants,
            StatsCommand::FetchParticipants(StatsFetchParticipantsArgs {
                common: common(Some("stats.toml"), false),
                all: true,
                refresh: true,
                user: Some("bob".to_owned()),
            })
        );
        assert!(matches!(
            parse_stats_args(args(&[
                "fetch",
                "meetings",
                "--password",
                "secret",
                "-c",
                "stats.toml"
            ])),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn parses_stats_recipe_and_aliases_into_typed_recipes() {
        let recipe = parse_stats_args(args(&[
            "recipe",
            "attendance.country_pie",
            "--params",
            r#"{"dpi":40,"figsize":"4x3","top":5}"#,
            "--created-at",
            "2026-03-01T00:00:00Z",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            recipe,
            StatsCommand::Recipe(StatsRecipeArgs {
                common: common(Some("stats.toml"), false),
                recipe: Recipe::CountryPie(CountryPieParams {
                    dpi: 40,
                    figsize: (4.0, 3.0),
                    top: 5,
                    ..CountryPieParams::default()
                }),
                created_at: Some(stats_utc("2026-03-01T00:00:00Z")),
            })
        );

        let params_dir = tempfile::tempdir().unwrap();
        let params_file = params_dir.path().join("params.json");
        std::fs::write(
            &params_file,
            r#"{"recipe":"attendance.roles_pie","params":{"dpi":40}}"#,
        )
        .unwrap();
        let from_file = parse_stats_args(args(&[
            "recipe",
            "attendance.roles_pie",
            "--params",
            &format!("@{}", params_file.display()),
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        let StatsCommand::Recipe(from_file) = from_file else {
            panic!("expected recipe");
        };
        assert_eq!(
            from_file.recipe,
            Recipe::RolesPie(RolesPieParams {
                dpi: 40,
                ..RolesPieParams::default()
            })
        );

        let plot = parse_stats_args(args(&[
            "plot",
            "--variant",
            "clean",
            "--only",
            "wi,spec",
            "--skip",
            "spec",
            "--dpi",
            "40",
            "--figsize",
            "5x3",
            "--source",
            "huawei",
            "--no-data",
            "--top",
            "9",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            plot,
            StatsCommand::Recipe(StatsRecipeArgs {
                common: common(Some("stats.toml"), false),
                recipe: Recipe::Sa3Plot(Sa3PlotParams {
                    variant: PlotVariant::Clean,
                    only: Some(vec!["spec".to_owned(), "wi".to_owned()]),
                    skip: Some(vec!["spec".to_owned()]),
                    dpi: 40,
                    figsize: Some((5.0, 3.0)),
                    source: "huawei".to_owned(),
                    no_data: true,
                }),
                created_at: None,
            })
        );

        let animate = parse_stats_args(args(&[
            "animate",
            "--graph",
            "meetings",
            "--variant",
            "unclean",
            "--source",
            "bsi",
            "--from",
            "109",
            "--to",
            "111",
            "--step",
            "2",
            "--mode",
            "auto",
            "--top",
            "2",
            "--min-value",
            "1",
            "--sort",
            "name",
            "--scale",
            "frame",
            "--fps",
            "2",
            "--hold-last",
            "1.5",
            "--hold-first",
            "0.5",
            "--dpi",
            "40",
            "--figsize",
            "5x3.5",
            "--no-loop",
            "--no-labels",
            "--title",
            "Custom",
            "--save-data",
            "--no-data",
            "--dry-run",
            "--created-at",
            "2026-01-01T00:00:00Z",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            animate,
            StatsCommand::Recipe(StatsRecipeArgs {
                common: common(Some("stats.toml"), false),
                recipe: Recipe::Sa3Animate(Sa3AnimateParams {
                    graph: "meetings".to_owned(),
                    variant: AnimationVariant::Unclean,
                    source: "bsi".to_owned(),
                    from: Some("109".to_owned()),
                    to: Some("111".to_owned()),
                    step: 2,
                    mode: AnimationMode::Cumulative,
                    top: 2,
                    min_value: Some(1),
                    sort: AnimationSort::Name,
                    scale: AnimationScaleOption::Frame,
                    fps: Some(2.0),
                    hold_last: 1.5,
                    hold_first: 0.5,
                    dpi: 40,
                    figsize: Some((5.0, 3.5)),
                    no_loop: true,
                    no_labels: true,
                    title: Some("Custom".to_owned()),
                    save_data: true,
                    no_data: true,
                    dry_run: true,
                    ..Sa3AnimateParams::default()
                }),
                created_at: Some(stats_utc("2026-01-01T00:00:00Z")),
            })
        );
        let animate_positional = parse_stats_args(args(&[
            "animate",
            "meetings",
            "--dry-run",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        let StatsCommand::Recipe(animate_positional) = animate_positional else {
            panic!("expected animate recipe");
        };
        assert_eq!(animate_positional.recipe.recipe_name(), "sa3.animate");

        let single = parse_stats_args(args(&[
            "single",
            "--meeting",
            "TDoc_List_Meeting_SA3#109.xlsx",
            "--source",
            "huawei",
            "--dpi",
            "40",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            single,
            StatsCommand::Recipe(StatsRecipeArgs {
                common: common(Some("stats.toml"), false),
                recipe: Recipe::Sa3Single(Sa3SingleParams {
                    meeting: "TDoc_List_Meeting_SA3#109.xlsx".to_owned(),
                    dpi: 40,
                    source: "huawei".to_owned(),
                }),
                created_at: None,
            })
        );
        let single_positional = parse_stats_args(args(&[
            "single",
            "TDoc_List_Meeting_SA3#109.xlsx",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        let StatsCommand::Recipe(single_positional) = single_positional else {
            panic!("expected single recipe");
        };
        assert_eq!(single_positional.recipe.recipe_name(), "sa3.single");

        let countries_params = CountriesParams {
            version: 2,
            basis: BasisOption::Registration,
            presence: PresenceOption::Confirmed,
            weighted: true,
            grain: GrainOption::Year,
            period: Some(("2024-01-01".to_owned(), "2024-12-31".to_owned())),
        };
        let all = parse_stats_args(args(&[
            "all",
            "--skip-countries",
            "--version",
            "2",
            "--basis",
            "registration",
            "--presence",
            "confirmed",
            "--weighted",
            "--start",
            "2024-01-01",
            "--end",
            "2024-12-31",
            "--grain",
            "year",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            all,
            StatsCommand::Recipe(StatsRecipeArgs {
                common: common(Some("stats.toml"), false),
                recipe: Recipe::Sa3All(Sa3AllParams {
                    skip_countries: true,
                    countries: countries_params.clone(),
                }),
                created_at: None,
            })
        );

        let countries = parse_stats_args(args(&[
            "countries",
            "--version",
            "2",
            "--basis",
            "registration",
            "--presence",
            "confirmed",
            "--weighted",
            "--start",
            "2024-01-01",
            "--end",
            "2024-12-31",
            "--grain",
            "year",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            countries,
            StatsCommand::Recipe(StatsRecipeArgs {
                common: common(Some("stats.toml"), false),
                recipe: Recipe::Countries(countries_params.clone()),
                created_at: None,
            })
        );

        let run = parse_stats_args(args(&[
            "run",
            "--no-fetch",
            "--raw",
            "raw",
            "--db",
            "db.sqlite",
            "--user",
            "alice",
            "--version",
            "2",
            "--basis",
            "registration",
            "--presence",
            "confirmed",
            "--weighted",
            "--start",
            "2024-01-01",
            "--end",
            "2024-12-31",
            "--created-at",
            "2026-01-01T00:00:00Z",
            "--json",
            "-c",
            "stats.toml",
        ]))
        .unwrap();
        assert_eq!(
            run,
            StatsCommand::Run(StatsRunArgs {
                common: common(Some("stats.toml"), true),
                no_fetch: true,
                raw: Some(PathBuf::from("raw")),
                db: Some(PathBuf::from("db.sqlite")),
                user: Some("alice".to_owned()),
                recipe: Recipe::AttendanceRun(AttendanceRunParams {
                    version: 2,
                    basis: BasisOption::Registration,
                    presence: PresenceOption::Confirmed,
                    weighted: true,
                    period: Some(("2024-01-01".to_owned(), "2024-12-31".to_owned())),
                }),
                created_at: Some(stats_utc("2026-01-01T00:00:00Z")),
            })
        );
    }

    #[test]
    fn stats_parser_rejects_bad_arguments_and_unsupported_options() {
        assert!(matches!(
            parse_stats_args(args(&[])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_stats_args(args(&["--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_stats_args(args(&["plot", "--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_stats_args(args(&["bogus"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_stats_args(args(&["status", "--unknown"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_stats_args(args(&["status", "-c", "a", "--config", "b"])),
            Err(CliError::Usage(_))
        ));
        for bad in [
            vec!["ingest", "--raw"],
            vec!["ingest", "--raw="],
            vec!["ingest", "--db", ""],
            vec!["resolve", "bogus"],
            vec!["resolve", "export", "--version", "-1"],
            vec!["resolve", "export", "--version", "x"],
            vec!["resolve", "apply", "--min-attendance", "1"],
            vec!["fetch", "bogus"],
            vec!["fetch", "meetings", "--start"],
            vec!["fetch", "participants", "--password", "secret"],
            vec!["recipe"],
            vec!["recipe", "x"],
            vec!["recipe", "x", "--params"],
            vec!["recipe", "x", "--params", "{bad"],
            vec!["recipe", "bogus", "--params", "{}"],
            vec!["recipe", "x", "--params", "[]"],
            vec!["recipe", "x", "--params", "{}", "extra"],
            vec!["plot", "--variant", "bogus"],
            vec!["plot", "--output-dir", "out"],
            vec!["plot", "--only"],
            vec!["animate"],
            vec!["animate", "--graph", "bogus"],
            vec![
                "animate",
                "--graph",
                "meetings",
                "--fps",
                "2",
                "--frame-duration",
                "2",
            ],
            vec!["animate", "--graph", "meetings", "--unknown"],
            vec!["single"],
            vec!["single", "--meeting", "a", "--figsize", "4x3"],
            vec!["countries", "--top", "5"],
            vec!["countries", "--start", "2024-01-01"],
            vec!["countries", "--basis", "bogus"],
            vec!["countries", "--grain", "week"],
            vec!["all", "--top", "5"],
            vec!["run", "--top", "5"],
            vec!["run", "--grain", "year"],
            vec!["run", "--password", "secret"],
            vec!["import"],
            vec!["import", "dir", "--label"],
            vec!["prune"],
            vec!["prune", "--keep"],
            vec!["prune", "--keep", "x"],
            vec!["prune", "--keep", "-1"],
        ] {
            assert!(
                matches!(parse_stats_args(args(&bad)), Err(CliError::Usage(_))),
                "expected usage error for {bad:?}"
            );
        }
        match parse_stats_args(args(&["countries", "--top", "5"])) {
            Err(CliError::Usage(message)) => {
                assert!(message.contains("unsupported option"), "{message}");
                assert!(message.contains("--top"), "{message}");
            }
            other => panic!("expected unsupported option error, got {other:?}"),
        }
    }
    #[test]
    fn split_specs_args_accepts_leading_config() {
        assert_eq!(
            split_specs_args(&args(&["specs", "catalog", "--check"])),
            Some(args(&["catalog", "--check"]))
        );
        assert_eq!(
            split_specs_args(&args(&["-c", "specs.toml", "specs", "catalog", "--check"])),
            Some(args(&["-c", "specs.toml", "catalog", "--check"]))
        );
        assert_eq!(
            split_specs_args(&args(&["--config", "specs.toml", "specs", "catalog"])),
            Some(args(&["--config", "specs.toml", "catalog"]))
        );
        assert_eq!(
            split_specs_args(&args(&["--config=specs.toml", "specs", "catalog"])),
            Some(args(&["--config=specs.toml", "catalog"]))
        );
        assert_eq!(
            split_specs_args(&args(&["-c=specs.toml", "specs", "catalog", "--json"])),
            Some(args(&["-c=specs.toml", "catalog", "--json"]))
        );
        for other in [
            vec!["serve", "--role", "specs", "-c", "specs.toml"],
            vec!["-c", "specs.toml", "scas", "ingest"],
            vec!["catalog"],
        ] {
            assert_eq!(split_specs_args(&args(&other)), None, "{other:?}");
        }
    }

    #[test]
    fn parses_specs_catalog_args_and_config_positions() {
        let expected = SpecsCommand::Catalog(SpecsCatalogArgs {
            common: SpecsCommon {
                config: Some(PathBuf::from("specs.toml")),
            },
            series: Some("24,33".to_owned()),
            documents: Some("33.858".to_owned()),
            all_series: false,
            check: true,
            static_dir: Some(PathBuf::from("/srv/specs/archive")),
            output: Some(PathBuf::from("/srv/specs/catalog.json")),
            timeout: Some(Duration::from_millis(1500)),
            user_agent: Some("GlueTest/1.0".to_owned()),
            json: true,
        });
        for parsed in [
            parse_specs_args(args(&[
                "catalog",
                "--series",
                "24,33",
                "--documents",
                "33.858",
                "--check",
                "--static",
                "/srv/specs/archive",
                "--output",
                "/srv/specs/catalog.json",
                "--timeout",
                "1.5",
                "--user-agent",
                "GlueTest/1.0",
                "--json",
                "-c",
                "specs.toml",
            ])),
            parse_specs_args(args(&[
                "-c",
                "specs.toml",
                "catalog",
                "--series=24,33",
                "--documents=33.858",
                "--check",
                "--static=/srv/specs/archive",
                "--output=/srv/specs/catalog.json",
                "--timeout=1.5",
                "--user-agent=GlueTest/1.0",
                "--json",
            ])),
            parse_specs_args(args(&[
                "catalog",
                "--config=specs.toml",
                "--series=24,33",
                "--documents=33.858",
                "--check",
                "--static=/srv/specs/archive",
                "--output=/srv/specs/catalog.json",
                "--timeout=1.5",
                "--user-agent=GlueTest/1.0",
                "--json",
            ])),
            parse_specs_args(args(&[
                "--config=specs.toml",
                "catalog",
                "--series",
                "24,33",
                "--documents",
                "33.858",
                "--check",
                "--static",
                "/srv/specs/archive",
                "--output",
                "/srv/specs/catalog.json",
                "--timeout",
                "1.5",
                "--user-agent",
                "GlueTest/1.0",
                "--json",
            ])),
        ] {
            assert_eq!(parsed.unwrap(), expected);
        }

        let all = parse_specs_args(args(&[
            "-c=specs.toml",
            "catalog",
            "--all-series",
            "--check",
        ]))
        .unwrap();
        assert_eq!(
            all,
            SpecsCommand::Catalog(SpecsCatalogArgs {
                common: SpecsCommon {
                    config: Some(PathBuf::from("specs.toml")),
                },
                all_series: true,
                check: true,
                ..SpecsCatalogArgs::default()
            })
        );
        assert!(matches!(
            parse_specs_args(args(&["catalog", "--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_specs_args(args(&["--help"])),
            Err(CliError::Help)
        ));
    }

    #[test]
    fn specs_parser_rejects_duplicates_conflicts_unknown_and_bad_timeouts() {
        for bad in [
            vec![],
            vec!["bogus"],
            vec!["catalog", "--unknown"],
            vec!["catalog", "extra"],
            vec!["catalog", "--series"],
            vec!["catalog", "--series="],
            vec!["catalog", "--series", ""],
            vec!["catalog", "--series", "24", "--series", "33"],
            vec!["catalog", "--documents", "33.858", "--documents", "38.133"],
            vec!["catalog", "--static", "/a", "--static", "/b"],
            vec!["catalog", "--output", "/a", "--output", "/b"],
            vec!["catalog", "--user-agent", "a", "--user-agent", "b"],
            vec!["catalog", "--check", "--check"],
            vec!["catalog", "--all-series", "--all-series"],
            vec!["catalog", "--json", "--json"],
            vec!["catalog", "--all-series", "--series", "33"],
            vec!["catalog", "--all-series", "--documents", "33.858"],
            vec!["-c", "a.toml", "catalog", "-c", "b.toml"],
            vec!["catalog", "-c", "a.toml", "--config", "b.toml"],
            vec!["catalog", "--timeout", "0"],
            vec!["catalog", "--timeout", "-1"],
            vec!["catalog", "--timeout", "nan"],
            vec!["catalog", "--timeout", "inf"],
            vec!["catalog", "--timeout", "abc"],
            vec!["catalog", "--user-agent", ""],
            vec!["catalog", "--user-agent", "   "],
            vec!["catalog", "--static", ""],
            vec!["catalog", "--output", ""],
        ] {
            assert!(
                matches!(parse_specs_args(args(&bad)), Err(CliError::Usage(_))),
                "expected usage error for {bad:?}"
            );
        }
    }
    #[test]
    fn parses_specs_fetch_and_sync_args_flags_and_config_positions() {
        let expected_fetch = SpecsCommand::Fetch(SpecsDownloadArgs {
            common: SpecsCommon {
                config: Some(PathBuf::from("specs.toml")),
            },
            documents: Some("33.328,33.116".to_owned()),
            releases: Some(vec!["h".to_owned(), "k".to_owned()]),
            purge: Some(false),
            prefer_pdf: Some(true),
            force: true,
            dry_run: true,
            json: true,
        });
        for parsed in [
            parse_specs_args(args(&[
                "fetch",
                "--documents",
                "33.328,33.116",
                "--releases",
                " H,k,h ",
                "--no-purge",
                "--prefer-pdf",
                "--force",
                "--dry-run",
                "--json",
                "-c",
                "specs.toml",
            ])),
            parse_specs_args(args(&[
                "-c",
                "specs.toml",
                "fetch",
                "--documents=33.328,33.116",
                "--releases=H,k,h",
                "--no-purge",
                "--prefer-pdf",
                "--force",
                "--dry-run",
                "--json",
            ])),
            parse_specs_args(args(&[
                "fetch",
                "--config=specs.toml",
                "--documents",
                "33.328,33.116",
                "--no-purge",
                "--prefer-pdf",
                "--force",
                "--dry-run",
                "--json",
                "--releases",
                "h,k",
            ])),
        ] {
            assert_eq!(parsed.unwrap(), expected_fetch);
        }

        let expected_sync = SpecsCommand::Sync(SpecsDownloadArgs {
            common: SpecsCommon {
                config: Some(PathBuf::from("specs.toml")),
            },
            documents: None,
            releases: Some(vec!["k".to_owned()]),
            purge: Some(true),
            prefer_pdf: Some(false),
            force: false,
            dry_run: true,
            json: false,
        });
        for parsed in [
            parse_specs_args(args(&[
                "sync",
                "--releases=k",
                "--purge",
                "--no-prefer-pdf",
                "--dry-run",
                "-c",
                "specs.toml",
            ])),
            parse_specs_args(args(&[
                "-c",
                "specs.toml",
                "sync",
                "--releases",
                "k",
                "--purge",
                "--no-prefer-pdf",
                "--dry-run",
            ])),
        ] {
            assert_eq!(parsed.unwrap(), expected_sync);
        }

        let default_sync = parse_specs_args(args(&["-c=specs.toml", "sync"])).unwrap();
        assert_eq!(
            default_sync,
            SpecsCommand::Sync(SpecsDownloadArgs {
                common: SpecsCommon {
                    config: Some(PathBuf::from("specs.toml")),
                },
                ..SpecsDownloadArgs::default()
            })
        );
        assert!(matches!(
            parse_specs_args(args(&["fetch", "--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_specs_args(args(&["sync", "--help"])),
            Err(CliError::Help)
        ));
    }

    #[test]
    fn specs_fetch_sync_parser_rejects_missing_duplicates_conflicts_and_bad_releases() {
        for bad in [
            vec!["fetch"],
            vec!["fetch", "--dry-run"],
            vec!["fetch", "--documents", ""],
            vec!["fetch", "--documents", ", ,"],
            vec!["sync", "--unknown"],
            vec!["sync", "extra"],
            vec!["sync", "--documents"],
            vec!["sync", "--documents", "33.117", "--documents", "33.116"],
            vec!["sync", "--releases", "h", "--releases", "k"],
            vec!["sync", "--releases", "rel17"],
            vec!["sync", "--releases", "h,,rel17"],
            vec!["sync", "--releases", ","],
            vec!["sync", "--purge", "--purge"],
            vec!["sync", "--no-purge", "--no-purge"],
            vec!["sync", "--purge", "--no-purge"],
            vec!["sync", "--prefer-pdf", "--prefer-pdf"],
            vec!["sync", "--prefer-pdf", "--no-prefer-pdf"],
            vec!["sync", "--force", "--force"],
            vec!["sync", "--dry-run", "--dry-run"],
            vec!["sync", "--json", "--json"],
            vec!["-c", "a.toml", "sync", "-c", "b.toml"],
        ] {
            let result = parse_specs_args(args(&bad));
            assert!(
                matches!(result, Err(CliError::Usage(_))),
                "expected usage error for {bad:?}, got {result:?}"
            );
        }
        // `--releases h` is accepted when not duplicated (sanity check).
        assert!(parse_specs_args(args(&["sync", "--releases", "h"])).is_ok());
    }
}
