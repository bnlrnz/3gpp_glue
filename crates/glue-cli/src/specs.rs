//! `glue specs ...` argument parsing and execution over the Specs runtime.
//!
//! The catalog command exposes the locked title-catalog update/check operation
//! with legacy-compatible flags and exit codes, and `fetch`/`sync` expose the
//! shared downloader pipeline with per-run flag/release overrides: 0 success,
//! 1 operation/runtime failure, 2 usage or input validation error. Commands
//! reuse the role runtime/settings resolution so configured catalog/archive
//! paths and environment overrides match the Specs service.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use glue_3gpp::downloader::{DocConverter, SofficeConverter};
use glue_3gpp::{
    CatalogUpdateSelection, NativeTitleSource, NativeTransport, RemoteTransport, TitlePageSource,
    TransportConfig, TransportEndpoint, UpdateOutcome,
};
use glue_core::config::{Config, Role};
use glue_core::Operation;
use glue_specs::{
    normalize_document_numbers, parse_release_filter, DocumentsInput, EnvMap, FetchFlagOverrides,
    FetchStatus, SpecsCatalogError, SpecsOpsError, SpecsRuntime, SpecsSettings,
};
use serde::Serialize;

use crate::CliError;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SpecsCommon {
    pub(crate) config: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SpecsCatalogArgs {
    pub(crate) common: SpecsCommon,
    pub(crate) series: Option<String>,
    pub(crate) documents: Option<String>,
    pub(crate) all_series: bool,
    pub(crate) check: bool,
    pub(crate) static_dir: Option<PathBuf>,
    pub(crate) output: Option<PathBuf>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) user_agent: Option<String>,
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SpecsDownloadArgs {
    pub(crate) common: SpecsCommon,
    pub(crate) documents: Option<String>,
    pub(crate) releases: Option<Vec<String>>,
    pub(crate) purge: Option<bool>,
    pub(crate) prefer_pdf: Option<bool>,
    pub(crate) force: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SpecsCommand {
    Catalog(SpecsCatalogArgs),
    Fetch(SpecsDownloadArgs),
    Sync(SpecsDownloadArgs),
}

struct SpecsArgCursor {
    items: Vec<String>,
    index: usize,
}

impl SpecsArgCursor {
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
    cursor: &mut SpecsArgCursor,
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

fn set_flag(slot: &mut Option<()>, flag: &str) -> Result<(), CliError> {
    set_once(slot, (), flag)
}

fn parse_timeout(value: &str, flag: &str) -> Result<Duration, CliError> {
    let parsed: f64 = value.parse().map_err(|_| {
        CliError::Usage(format!(
            "invalid value `{value}` for `{flag}`: expected seconds as a number"
        ))
    })?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return Err(CliError::Usage(format!(
            "invalid value `{value}` for `{flag}`: must be a positive finite number of seconds"
        )));
    }
    Duration::try_from_secs_f64(parsed).map_err(|_| {
        CliError::Usage(format!(
            "invalid value `{value}` for `{flag}`: out of range"
        ))
    })
}

fn apply_common_option(
    cursor: &mut SpecsArgCursor,
    raw: &str,
    common: &mut SpecsCommon,
) -> Result<bool, CliError> {
    if let Some(inline) = match_option(raw, &["-c", "--config"]) {
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut common.config, PathBuf::from(value), raw)?;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn parse_specs_args(
    args: impl IntoIterator<Item = String>,
) -> Result<SpecsCommand, CliError> {
    let mut cursor = SpecsArgCursor::new(args.into_iter().collect());
    let mut common = SpecsCommon::default();
    loop {
        let Some(raw) = cursor.next() else {
            return Err(CliError::Usage(
                "missing Specs command (expected catalog, fetch or sync)".to_owned(),
            ));
        };
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(&mut cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        return match raw.as_str() {
            "catalog" => parse_catalog(&mut cursor, common),
            "fetch" => parse_download(&mut cursor, common, false),
            "sync" => parse_download(&mut cursor, common, true),
            other => Err(CliError::Usage(format!("unknown Specs command `{other}`"))),
        };
    }
}

fn parse_catalog(
    cursor: &mut SpecsArgCursor,
    mut common: SpecsCommon,
) -> Result<SpecsCommand, CliError> {
    let mut series: Option<String> = None;
    let mut documents: Option<String> = None;
    let mut all_series: Option<()> = None;
    let mut check: Option<()> = None;
    let mut static_dir: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut timeout: Option<Duration> = None;
    let mut user_agent: Option<String> = None;
    let mut json: Option<()> = None;

    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--series"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut series, value, "--series")?;
        } else if let Some(inline) = match_option(&raw, &["--documents"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut documents, value, "--documents")?;
        } else if raw == "--all-series" {
            set_flag(&mut all_series, "--all-series")?;
        } else if raw == "--check" {
            set_flag(&mut check, "--check")?;
        } else if let Some(inline) = match_option(&raw, &["--static"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut static_dir, PathBuf::from(value), "--static")?;
        } else if let Some(inline) = match_option(&raw, &["--output"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut output, PathBuf::from(value), "--output")?;
        } else if let Some(inline) = match_option(&raw, &["--timeout"]) {
            let value = required_value(cursor, inline, &raw)?;
            let parsed = parse_timeout(&value, "--timeout")?;
            set_once(&mut timeout, parsed, "--timeout")?;
        } else if let Some(inline) = match_option(&raw, &["--user-agent"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut user_agent, value, "--user-agent")?;
        } else if raw == "--json" {
            set_flag(&mut json, "--json")?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }

    if all_series.is_some() && (series.is_some() || documents.is_some()) {
        return Err(CliError::Usage(
            "`--all-series` cannot be combined with `--series` or `--documents`".to_owned(),
        ));
    }

    Ok(SpecsCommand::Catalog(SpecsCatalogArgs {
        common,
        series,
        documents,
        all_series: all_series.is_some(),
        check: check.is_some(),
        static_dir,
        output,
        timeout,
        user_agent,
        json: json.is_some(),
    }))
}

fn parse_releases_arg(value: &str) -> Result<Vec<String>, CliError> {
    let parsed = parse_release_filter(value).map_err(|reason| {
        CliError::Usage(format!(
            "invalid value `{value}` for `--releases`: {reason}"
        ))
    })?;
    if parsed.is_empty() {
        return Err(CliError::Usage(format!(
            "invalid value `{value}` for `--releases`: no releases given"
        )));
    }
    Ok(parsed)
}

fn set_flag_bool(
    slot: &mut Option<bool>,
    value: bool,
    positive: &str,
    negative: &str,
) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(CliError::Usage(format!(
            "`{positive}`/`{negative}` specified more than once or conflicting"
        )));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_download(
    cursor: &mut SpecsArgCursor,
    mut common: SpecsCommon,
    sync: bool,
) -> Result<SpecsCommand, CliError> {
    let mut documents: Option<String> = None;
    let mut releases: Option<Vec<String>> = None;
    let mut purge: Option<bool> = None;
    let mut prefer_pdf: Option<bool> = None;
    let mut force: Option<()> = None;
    let mut dry_run: Option<()> = None;
    let mut json: Option<()> = None;

    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--documents"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut documents, value, "--documents")?;
        } else if let Some(inline) = match_option(&raw, &["--releases"]) {
            let value = required_value(cursor, inline, &raw)?;
            let parsed = parse_releases_arg(&value)?;
            set_once(&mut releases, parsed, "--releases")?;
        } else if raw == "--purge" {
            set_flag_bool(&mut purge, true, "--purge", "--no-purge")?;
        } else if raw == "--no-purge" {
            set_flag_bool(&mut purge, false, "--purge", "--no-purge")?;
        } else if raw == "--prefer-pdf" {
            set_flag_bool(&mut prefer_pdf, true, "--prefer-pdf", "--no-prefer-pdf")?;
        } else if raw == "--no-prefer-pdf" {
            set_flag_bool(&mut prefer_pdf, false, "--prefer-pdf", "--no-prefer-pdf")?;
        } else if raw == "--force" {
            set_flag(&mut force, "--force")?;
        } else if raw == "--dry-run" {
            set_flag(&mut dry_run, "--dry-run")?;
        } else if raw == "--json" {
            set_flag(&mut json, "--json")?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }

    if !sync {
        match documents.as_deref() {
            None => {
                return Err(CliError::Usage(
                    "missing `--documents <csv>` for `glue specs fetch`".to_owned(),
                ))
            }
            Some(raw) if !raw.split(',').any(|token| !token.trim().is_empty()) => {
                return Err(CliError::Usage(
                    "`--documents` for `glue specs fetch` must not be empty".to_owned(),
                ))
            }
            _ => {}
        }
    }

    let args = SpecsDownloadArgs {
        common,
        documents,
        releases,
        purge,
        prefer_pdf,
        force: force.is_some(),
        dry_run: dry_run.is_some(),
        json: json.is_some(),
    };
    Ok(if sync {
        SpecsCommand::Sync(args)
    } else {
        SpecsCommand::Fetch(args)
    })
}

#[derive(Debug, Serialize)]
struct CatalogSummary {
    fetched_series: Vec<String>,
    failed_series: Vec<String>,
    warnings: Vec<String>,
    missing_requested: Vec<String>,
    check_missing: Vec<String>,
    wrote_catalog: bool,
    exit_code: i32,
    error: Option<String>,
    catalog_count: usize,
    catalog_generated_at: Option<String>,
}

impl CatalogSummary {
    fn from_outcome(outcome: &UpdateOutcome) -> Self {
        Self {
            fetched_series: outcome.fetched_series.clone(),
            failed_series: outcome.failed_series.clone(),
            warnings: outcome.warnings.clone(),
            missing_requested: outcome.missing_requested.clone(),
            check_missing: outcome.check_missing.clone(),
            wrote_catalog: outcome.wrote_catalog,
            exit_code: outcome.exit_code,
            error: outcome.error.clone(),
            catalog_count: outcome.catalog.count(),
            catalog_generated_at: outcome.catalog.generated_at.clone(),
        }
    }

    fn selection_error(message: String) -> Self {
        Self {
            fetched_series: Vec::new(),
            failed_series: Vec::new(),
            warnings: Vec::new(),
            missing_requested: Vec::new(),
            check_missing: Vec::new(),
            wrote_catalog: false,
            exit_code: 2,
            error: Some(message),
            catalog_count: 0,
            catalog_generated_at: None,
        }
    }
}

fn print_json(summary: &CatalogSummary) -> Result<(), CliError> {
    let text = serde_json::to_string(summary)
        .map_err(|error| CliError::Runtime(format!("failed to serialize JSON output: {error}")))?;
    println!("{text}");
    Ok(())
}

fn catalog_error(error: SpecsCatalogError) -> CliError {
    match error {
        SpecsCatalogError::Busy => CliError::Runtime(format!("catalog update busy: {error}")),
        other => CliError::Runtime(other.to_string()),
    }
}

pub(crate) fn run_specs(args: &[String]) -> Result<(), CliError> {
    let command = parse_specs_args(args.iter().cloned())?;
    match command {
        SpecsCommand::Catalog(args) => execute_catalog(&args),
        SpecsCommand::Fetch(args) => execute_download(&args, false),
        SpecsCommand::Sync(args) => execute_download(&args, true),
    }
}

fn execute_catalog(args: &SpecsCatalogArgs) -> Result<(), CliError> {
    let config_path = args.common.config.as_ref().ok_or_else(|| {
        CliError::Usage("missing `-c <config>` for `glue specs catalog`".to_owned())
    })?;
    let config = Config::load(config_path).map_err(|error| CliError::Runtime(error.to_string()))?;
    if config.role != Role::Specs {
        return Err(CliError::Runtime(format!(
            "config `{}` is for role `{}`, expected `specs`",
            config_path.display(),
            config.role
        )));
    }
    let env = EnvMap::from_process_env();
    let mut settings = SpecsSettings::from_config_and_env(&config, &env)
        .map_err(|error| CliError::Runtime(error.to_string()))?;
    if let Some(static_dir) = &args.static_dir {
        settings.archive_dir = static_dir.clone();
    }
    if let Some(output) = &args.output {
        settings.catalog_path = output.clone();
    }
    // The catalog command is one-shot; never leave a watcher thread running.
    settings.watcher_enabled = false;
    let static_dir = settings.archive_dir.clone();

    let selection = match CatalogUpdateSelection::from_cli(
        args.series.as_deref(),
        args.documents.as_deref(),
        args.all_series,
        args.check,
        Some(static_dir.clone()),
    ) {
        Ok(selection) => selection,
        Err(error) => {
            let message = error.to_string();
            if args.json {
                let summary = CatalogSummary::selection_error(message.clone());
                print_json(&summary)?;
            }
            eprintln!("error: {message}");
            return Err(CliError::Exit(2));
        }
    };

    let runtime = SpecsRuntime::from_settings(settings, None, None)
        .map_err(|error| CliError::Runtime(error.to_string()))?;
    let catalog_path = runtime.settings().catalog_path.clone();
    let mut source = NativeTitleSource::new();
    if let Some(timeout) = args.timeout {
        source = source.with_timeout(timeout);
    }
    if let Some(user_agent) = &args.user_agent {
        source = source.with_user_agent(user_agent);
    }
    let result = runtime.update_catalog_with_source(&selection, &source);
    runtime.shutdown();
    let outcome = result.map_err(catalog_error)?;

    if args.json {
        let summary = CatalogSummary::from_outcome(&outcome);
        print_json(&summary)?;
    } else {
        for warning in &outcome.warnings {
            eprintln!("{warning}");
        }
        if !outcome.fetched_series.is_empty() {
            println!("fetched series: {}", outcome.fetched_series.join(", "));
        }
        if !outcome.failed_series.is_empty() {
            eprintln!("failed series: {}", outcome.failed_series.join(", "));
        }
        if !outcome.missing_requested.is_empty() {
            eprintln!(
                "requested documents missing: {}",
                outcome.missing_requested.join(", ")
            );
        }
        if !outcome.check_missing.is_empty() {
            eprintln!(
                "missing catalog titles: {}",
                outcome.check_missing.join(", ")
            );
        }
        if selection.check && outcome.check_missing.is_empty() && outcome.exit_code == 0 {
            println!(
                "all documents in {} have a catalog title",
                static_dir.display()
            );
        }
        if outcome.wrote_catalog {
            println!(
                "updated catalog: {} ({} specs)",
                catalog_path.display(),
                outcome.catalog.count()
            );
        }
        if let Some(error) = &outcome.error {
            eprintln!("error: {error}");
        }
    }

    if outcome.exit_code == 0 {
        Ok(())
    } else {
        let code = u8::try_from(outcome.exit_code).unwrap_or(1);
        Err(CliError::Exit(code))
    }
}

#[derive(Debug, Serialize)]
struct DownloadSummary {
    operation: Operation,
    status: FetchStatus,
}

fn validate_download_documents(
    args: &SpecsDownloadArgs,
    sync: bool,
) -> Result<Option<Vec<String>>, CliError> {
    let raw = match args.documents.as_deref() {
        Some(raw) => raw,
        None if !sync => {
            return Err(CliError::Usage(
                "missing `--documents <csv>` for `glue specs fetch`".to_owned(),
            ))
        }
        None => return Ok(None),
    };
    match normalize_document_numbers(raw.split(',').map(str::to_owned)) {
        Ok(documents) => Ok(Some(documents)),
        Err(message) => {
            eprintln!("error: {message}");
            Err(CliError::Exit(2))
        }
    }
}

fn execute_download(args: &SpecsDownloadArgs, sync: bool) -> Result<(), CliError> {
    let label = if sync { "sync" } else { "fetch" };
    let config_path = args.common.config.as_ref().ok_or_else(|| {
        CliError::Usage(format!("missing `-c <config>` for `glue specs {label}`"))
    })?;
    let config = Config::load(config_path).map_err(|error| CliError::Runtime(error.to_string()))?;
    if config.role != Role::Specs {
        return Err(CliError::Runtime(format!(
            "config `{}` is for role `{}`, expected `specs`",
            config_path.display(),
            config.role
        )));
    }
    let documents = validate_download_documents(args, sync)?;
    let env = EnvMap::from_process_env();
    let mut settings = SpecsSettings::from_config_and_env(&config, &env)
        .map_err(|error| CliError::Runtime(error.to_string()))?;
    if let Some(releases) = &args.releases {
        settings.major_versions = releases.clone();
    }
    // One-shot CLI runs never leave a watcher thread behind.
    settings.watcher_enabled = false;
    if !settings.fetch_enabled {
        return Err(CliError::Runtime(
            "no downloader configured (set SPEC_DOWNLOADER)".to_owned(),
        ));
    }
    let wait_timeout = settings
        .fetch_timeout
        .saturating_mul(4)
        .max(Duration::from_secs(60));
    let transport_config = TransportConfig::new(TransportEndpoint::Http {
        base_url: settings.transport_base_url.clone(),
    });
    let transport = NativeTransport::new(transport_config)
        .map_err(|error| CliError::Runtime(format!("failed to build remote transport: {error}")))?;
    let transport: Option<Arc<dyn RemoteTransport>> = Some(Arc::new(transport));
    let converter: Option<Arc<dyn DocConverter>> =
        SofficeConverter::discover().map(|converter| Arc::new(converter) as _);
    let title_source: Arc<dyn TitlePageSource> = Arc::new(NativeTitleSource::new());
    let runtime = SpecsRuntime::from_settings_with_title_source(
        settings,
        transport,
        converter,
        Some(title_source),
    )
    .map_err(|error| CliError::Runtime(error.to_string()))?;
    let operations = runtime.operations();
    let overrides = FetchFlagOverrides {
        purge: args.purge,
        prefer_pdf: args.prefer_pdf,
        force: args.force.then_some(true),
        dry_run: args.dry_run.then_some(true),
    };
    let started = if sync {
        operations.start_sync_with_flags(documents, overrides)
    } else {
        operations.start_fetch_with_flags(
            DocumentsInput::List(documents.unwrap_or_default()),
            overrides,
        )
    };
    let operation = match started {
        Ok(operation) => operation,
        Err(SpecsOpsError::InvalidInput(message)) => {
            runtime.shutdown();
            eprintln!("error: {message}");
            return Err(CliError::Exit(2));
        }
        Err(error) => {
            runtime.shutdown();
            return Err(CliError::Runtime(error.to_string()));
        }
    };
    let waited = match operations.wait(operation.id, wait_timeout) {
        Ok(Some(waited)) => waited,
        Ok(None) => {
            runtime.shutdown();
            return Err(CliError::Runtime(format!(
                "{label} operation {} timed out after {}s",
                operation.id,
                wait_timeout.as_secs()
            )));
        }
        Err(error) => {
            runtime.shutdown();
            return Err(CliError::Runtime(error.to_string()));
        }
    };
    let operation = match operations.operation(operation.id) {
        Ok(Some(operation)) => operation,
        Ok(None) => waited,
        Err(error) => {
            runtime.shutdown();
            return Err(CliError::Runtime(error.to_string()));
        }
    };
    let status = operations.fetch_status();
    let history = operations.history(50).unwrap_or_default();
    let output = history
        .iter()
        .find(|entry| entry.operation_id() == Some(operation.id))
        .map(|entry| entry.output().to_owned())
        .unwrap_or_else(|| status.output.clone());
    let failure = history
        .iter()
        .find(|entry| entry.operation_id() == Some(operation.id))
        .and_then(|entry| entry.error().map(str::to_owned))
        .or_else(|| operation.error.clone());
    let succeeded = operation.status == glue_core::OperationStatus::Succeeded;
    runtime.shutdown();

    if args.json {
        let summary = DownloadSummary { operation, status };
        let text = serde_json::to_string(&summary).map_err(|error| {
            CliError::Runtime(format!("failed to serialize JSON output: {error}"))
        })?;
        println!("{text}");
    } else if !output.trim().is_empty() {
        print!("{output}");
        if !output.ends_with('\n') {
            println!();
        }
    }

    if succeeded {
        Ok(())
    } else {
        let message = failure.unwrap_or_else(|| format!("{label} operation failed"));
        eprintln!("error: {message}");
        Err(CliError::Exit(1))
    }
}
