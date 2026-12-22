#![forbid(unsafe_code)]
//! `glue` multi-role executable.
//!
//! Serves each role's HTTP app (`glue serve --role ...`) and runs SCAS typed
//! operations (`glue scas ...`) through the SCAS role runtime so CLI mutations
//! persist the same operations, events and update-log entries as the role
//! process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use glue_core::config::{Config, Role};
use glue_core::task::SubmitOutcome;
use glue_core::{GlueError, Operation, OperationStatus};
use glue_scas::nesas::{NewSource, ReportOptions};
use glue_scas::operations::{
    AisReportUpdateOptions, AisReportUpdateOutcome, EtsiRunOptions, EtsiRunOutcome,
    ReportRunOptions, ReportRunOutcome, ScasOpsError, ScasRuntime, ScasUpdateOptions,
    ScasUpdateOutcome, ZipIngestTarget, ZipRunOptions, ZipRunOutcome, AIS_URL, VERZ_URL,
};
use glue_scas::status::ScasPaths;
use glue_web::listener::{bind_config_listeners, serve_bound_listeners};
use glue_web::WebError;

const USAGE: &str = "usage: glue -c <config> serve --role <role>
       glue serve --role <role> -c <config>
       glue scas ingest (-d <zip> | -f <dir>) [--db <db>] [--update-log <path>] [-c <config>]
       glue scas etsi [--db <db>] [--specs 028,029,...] [--latest-only] [--cache-dir <dir>] [--update-log <path>] [-c <config>]
       glue scas report [--db <db>] --verz-old <path> [--verz-new <path>] [--new-source latest|verzeichnisse] [--ais-pdf <path>] [--ais-version <v>] [--extra-old-dir <dir>] [--extra-new-dir <dir>] [--check-latest|--no-check-latest] --out <path> [--json <path>] [--update-log <path>] [-c <config>]
       glue scas ais-report-update [--db <db>] [--ais-dir <dir>] [--out-dir <dir>] [--ais-url <url>] [--verz-url <url>] [--refresh-verzeichnisse] [--download|--no-download] [--check-latest|--no-check-latest] [--extra-old-dir <dir>] [--extra-new-dir <dir>] [--update-log <path>] [-c <config>]
       glue scas update (--config <path> | --db <db> --archive-dir <dir>) [--list <path>] [--etsi] [--specs ...] [--etsi-latest-only] [--etsi-cache-dir <dir>] [--update-log <path>]";

const CLI_OPERATION_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, PartialEq, Eq)]
struct ServeArgs {
    config: PathBuf,
    role: Role,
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
    }
}

#[derive(Debug)]
enum CliError {
    Help,
    Usage(String),
    Runtime(String),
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
    if let Some(scas_args) = split_scas_args(&args) {
        return run_scas(&scas_args);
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

async fn serve(config: Config) -> Result<(), CliError> {
    let role = config.role;
    let app = glue_web::build_role_app(config)?;
    let specs_runtime = app.state.specs_runtime().cloned();
    let scas_runtime = app.state.scas_runtime().cloned();
    let listeners = match bind_config_listeners(app.state.config()).await {
        Ok(listeners) => listeners,
        Err(error) => {
            if let Some(runtime) = specs_runtime {
                runtime.shutdown();
            }
            if let Some(runtime) = scas_runtime {
                runtime.shutdown();
            }
            return Err(error.into());
        }
    };
    let public = listeners
        .public_addr()
        .map(|address| address.to_string())
        .unwrap_or_else(|| "none".to_owned());
    let internal = listeners.internal_addr().to_string();
    eprintln!("glue role={role} listening public={public} internal={internal}");
    let served = serve_bound_listeners(listeners, app, shutdown_signal()).await;
    if let Some(runtime) = specs_runtime {
        runtime.shutdown();
    }
    if let Some(runtime) = scas_runtime {
        runtime.shutdown();
    }
    served?;
    Ok(())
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

#[derive(Debug, PartialEq, Eq)]
enum ScasCommand {
    Ingest(ScasIngestArgs),
    Etsi(ScasEtsiArgs),
    Report(ScasReportArgs),
    AisReportUpdate(ScasAisUpdateArgs),
    Update(ScasUpdateArgs),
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
                "missing SCAS command (expected ingest, etsi, report, ais-report-update or update)"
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

// --------------------------------------------------------------------------
// `glue scas ...` execution
// --------------------------------------------------------------------------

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
}
