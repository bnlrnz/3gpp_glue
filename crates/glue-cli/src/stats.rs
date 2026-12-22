//! `glue stats ...` argument parsing and execution over the Stats runtime.
//!
//! Commands mutate the same Stats control database, operations/events and
//! immutable run store as the Stats role service. `stats status` is read-only
//! and uses the status manifest collector directly so it never creates state.
//!
//! Exit-code policy: malformed arguments and invalid recipe/parameter input
//! are usage errors (exit 2); runtime/open failures are runtime errors (exit
//! 1). `stats status` exits 0 for a degraded manifest because the manifest is
//! successfully read; nonzero is reserved for config/runtime open failures.

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use glue_core::config::{Config, Role, SecretRef};
use glue_core::GlueError;
use glue_stats::fetch::{
    MeetingsFetchOptions, ParticipantsFetchOptions, PortalClient, PortalCredentials, ENV_PASSWORD,
};
use glue_stats::ingest::IngestOptions;
use glue_stats::recipes::{
    Recipe, RecipeExecutionContext, ATTENDANCE_COUNTRIES_RECIPE, ATTENDANCE_RUN_RECIPE,
    SA3_ALL_RECIPE, SA3_ANIMATE_RECIPE, SA3_PLOT_RECIPE, SA3_SINGLE_RECIPE,
};
use glue_stats::settings::{EnvMap, StatsSettings};
use glue_stats::{
    collect_status, ResolveApplyOptions, ResolveExportOptions, StatsRuntime, StatsStatus,
    DEFAULT_RESOLVE_VERSION, DEFAULT_REVIEW_MIN_ATTENDANCE,
};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::CliError;

// --------------------------------------------------------------------------
// argument parsing
// --------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StatsCommon {
    pub(crate) config: Option<PathBuf>,
    pub(crate) json: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsStatusArgs {
    pub(crate) common: StatsCommon,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsIngestArgs {
    pub(crate) common: StatsCommon,
    pub(crate) raw: Option<PathBuf>,
    pub(crate) db: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsResolveExportArgs {
    pub(crate) common: StatsCommon,
    pub(crate) out: Option<PathBuf>,
    pub(crate) version: i64,
    pub(crate) min_attendance: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsResolveApplyArgs {
    pub(crate) common: StatsCommon,
    pub(crate) decisions: Option<PathBuf>,
    pub(crate) version: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsFetchMeetingsArgs {
    pub(crate) common: StatsCommon,
    pub(crate) start: String,
    pub(crate) end: String,
    pub(crate) refresh: bool,
    pub(crate) user: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsFetchParticipantsArgs {
    pub(crate) common: StatsCommon,
    pub(crate) all: bool,
    pub(crate) refresh: bool,
    pub(crate) user: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct StatsRecipeArgs {
    pub(crate) common: StatsCommon,
    pub(crate) recipe: Recipe,
    pub(crate) created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsImportArgs {
    pub(crate) common: StatsCommon,
    pub(crate) source: PathBuf,
    pub(crate) label: Option<String>,
    pub(crate) created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StatsPruneArgs {
    pub(crate) common: StatsCommon,
    pub(crate) keep: usize,
}

#[derive(Debug, PartialEq)]
pub(crate) struct StatsRunArgs {
    pub(crate) common: StatsCommon,
    pub(crate) no_fetch: bool,
    pub(crate) raw: Option<PathBuf>,
    pub(crate) db: Option<PathBuf>,
    pub(crate) user: Option<String>,
    pub(crate) recipe: Recipe,
    pub(crate) created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum StatsCommand {
    Status(StatsStatusArgs),
    Ingest(StatsIngestArgs),
    ResolveExport(StatsResolveExportArgs),
    ResolveApply(StatsResolveApplyArgs),
    FetchMeetings(StatsFetchMeetingsArgs),
    FetchParticipants(StatsFetchParticipantsArgs),
    Recipe(StatsRecipeArgs),
    Import(StatsImportArgs),
    Prune(StatsPruneArgs),
    Run(StatsRunArgs),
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

fn parse_number<T: FromStr>(value: &str, flag: &str) -> Result<T, CliError> {
    value
        .parse::<T>()
        .map_err(|_| CliError::Usage(format!("invalid value `{value}` for `{flag}`")))
}

fn parse_non_negative_i64(value: &str, flag: &str) -> Result<i64, CliError> {
    let parsed = parse_number::<i64>(value, flag)?;
    if parsed < 0 {
        return Err(CliError::Usage(format!(
            "invalid value `{value}` for `{flag}`: must not be negative"
        )));
    }
    Ok(parsed)
}

fn parse_created_at(value: &str) -> Result<DateTime<Utc>, CliError> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|error| {
            CliError::Usage(format!(
                "invalid `--created-at` timestamp `{value}`: {error}"
            ))
        })
}

fn parse_json_number<T: FromStr + Serialize>(value: &str, flag: &str) -> Result<Value, CliError> {
    let parsed = value
        .parse::<T>()
        .map_err(|_| CliError::Usage(format!("invalid value `{value}` for `{flag}`")))?;
    serde_json::to_value(parsed)
        .map_err(|error| CliError::Usage(format!("invalid value `{value}` for `{flag}`: {error}")))
}

fn parse_json_f64(value: &str, flag: &str) -> Result<Value, CliError> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| CliError::Usage(format!("invalid value `{value}` for `{flag}`")))?;
    let number = serde_json::Number::from_f64(parsed)
        .ok_or_else(|| CliError::Usage(format!("invalid value `{value}` for `{flag}`")))?;
    Ok(Value::Number(number))
}

fn insert_string(map: &mut Map<String, Value>, key: &str, value: String) {
    map.insert(key.to_owned(), Value::String(value));
}

fn apply_common_option(
    cursor: &mut ArgCursor,
    raw: &str,
    common: &mut StatsCommon,
) -> Result<bool, CliError> {
    if let Some(inline) = match_option(raw, &["-c", "--config"]) {
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut common.config, PathBuf::from(value), raw)?;
        return Ok(true);
    }
    if raw == "--json" {
        common.json = true;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn parse_stats_args(
    args: impl IntoIterator<Item = String>,
) -> Result<StatsCommand, CliError> {
    let mut cursor = ArgCursor::new(args.into_iter().collect());
    let mut common = StatsCommon::default();
    loop {
        let Some(raw) = cursor.next() else {
            return Err(CliError::Usage(
                "missing stats command (expected status, ingest, resolve, fetch, recipe, plot, \
                 animate, single, all, countries, run, import or prune)"
                    .to_owned(),
            ));
        };
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(&mut cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        }
        return match raw.as_str() {
            "status" => parse_status(&mut cursor, common),
            "ingest" => parse_ingest(&mut cursor, common),
            "resolve" => parse_resolve(&mut cursor, common),
            "fetch" => parse_fetch(&mut cursor, common),
            "recipe" => parse_recipe(&mut cursor, common),
            "plot" => parse_plot(&mut cursor, common),
            "animate" => parse_animate(&mut cursor, common),
            "single" => parse_single(&mut cursor, common),
            "all" => parse_all(&mut cursor, common),
            "countries" => parse_countries(&mut cursor, common),
            "run" => parse_run(&mut cursor, common),
            "import" => parse_import(&mut cursor, common),
            "prune" => parse_prune(&mut cursor, common),
            other => Err(CliError::Usage(format!("unknown stats command `{other}`"))),
        };
    }
}

fn parse_status(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        }
        return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
    }
    Ok(StatsCommand::Status(StatsStatusArgs { common }))
}

fn parse_ingest(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut raw_dir: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--raw"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut raw_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--db"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut db, PathBuf::from(value), &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    Ok(StatsCommand::Ingest(StatsIngestArgs {
        common,
        raw: raw_dir,
        db,
    }))
}

fn parse_subcommand(
    cursor: &mut ArgCursor,
    common: &mut StatsCommon,
    name: &str,
    expected: &str,
) -> Result<String, CliError> {
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        }
        return Ok(raw);
    }
    Err(CliError::Usage(format!(
        "missing {name} subcommand (expected {expected})"
    )))
}

fn parse_resolve(
    cursor: &mut ArgCursor,
    mut common: StatsCommon,
) -> Result<StatsCommand, CliError> {
    let sub = parse_subcommand(cursor, &mut common, "resolve", "export or apply")?;
    match sub.as_str() {
        "export" => parse_resolve_export(cursor, common),
        "apply" => parse_resolve_apply(cursor, common),
        other => Err(CliError::Usage(format!(
            "unknown resolve subcommand `{other}` (expected export or apply)"
        ))),
    }
}

fn parse_resolve_export(
    cursor: &mut ArgCursor,
    mut common: StatsCommon,
) -> Result<StatsCommand, CliError> {
    let mut out: Option<PathBuf> = None;
    let mut version = DEFAULT_RESOLVE_VERSION;
    let mut min_attendance = DEFAULT_REVIEW_MIN_ATTENDANCE;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--out"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut out, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--version"]) {
            let value = required_value(cursor, inline, &raw)?;
            version = parse_non_negative_i64(&value, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--min-attendance"]) {
            let value = required_value(cursor, inline, &raw)?;
            min_attendance = parse_non_negative_i64(&value, &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    Ok(StatsCommand::ResolveExport(StatsResolveExportArgs {
        common,
        out,
        version,
        min_attendance,
    }))
}

fn parse_resolve_apply(
    cursor: &mut ArgCursor,
    mut common: StatsCommon,
) -> Result<StatsCommand, CliError> {
    let mut decisions: Option<PathBuf> = None;
    let mut version = DEFAULT_RESOLVE_VERSION;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--decisions"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut decisions, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--version"]) {
            let value = required_value(cursor, inline, &raw)?;
            version = parse_non_negative_i64(&value, &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    Ok(StatsCommand::ResolveApply(StatsResolveApplyArgs {
        common,
        decisions,
        version,
    }))
}

fn parse_fetch(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let sub = parse_subcommand(cursor, &mut common, "fetch", "meetings or participants")?;
    match sub.as_str() {
        "meetings" => parse_fetch_meetings(cursor, common),
        "participants" => parse_fetch_participants(cursor, common),
        other => Err(CliError::Usage(format!(
            "unknown fetch subcommand `{other}` (expected meetings or participants)"
        ))),
    }
}

fn parse_fetch_meetings(
    cursor: &mut ArgCursor,
    mut common: StatsCommon,
) -> Result<StatsCommand, CliError> {
    let defaults = MeetingsFetchOptions::default();
    let mut start = defaults.start;
    let mut end = defaults.end;
    let mut refresh = false;
    let mut user: Option<String> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--start"]) {
            start = required_value(cursor, inline, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--end"]) {
            end = required_value(cursor, inline, &raw)?;
        } else if raw == "--refresh" {
            refresh = true;
        } else if let Some(inline) = match_option(&raw, &["--user"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut user, value, &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    Ok(StatsCommand::FetchMeetings(StatsFetchMeetingsArgs {
        common,
        start,
        end,
        refresh,
        user,
    }))
}

fn parse_fetch_participants(
    cursor: &mut ArgCursor,
    mut common: StatsCommon,
) -> Result<StatsCommand, CliError> {
    let mut all = false;
    let mut refresh = false;
    let mut user: Option<String> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if raw == "--all" {
            all = true;
        } else if raw == "--refresh" {
            refresh = true;
        } else if let Some(inline) = match_option(&raw, &["--user"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut user, value, &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    Ok(StatsCommand::FetchParticipants(
        StatsFetchParticipantsArgs {
            common,
            all,
            refresh,
            user,
        },
    ))
}

fn parse_recipe_text(name: &str, raw: &str) -> Result<Recipe, CliError> {
    let text = if let Some(path) = raw.strip_prefix('@') {
        if path.is_empty() {
            return Err(CliError::Usage(
                "missing file path after `@` for `--params`".to_owned(),
            ));
        }
        fs::read_to_string(path).map_err(|error| {
            CliError::Usage(format!(
                "failed to read recipe params file `{path}`: {error}"
            ))
        })?
    } else {
        raw.to_owned()
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| CliError::Usage(format!("invalid recipe params JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| CliError::Usage("recipe params must be a JSON object".to_owned()))?;
    if object.contains_key("recipe") {
        let recipe =
            Recipe::from_json(&text).map_err(|error| CliError::Usage(error.to_string()))?;
        if recipe.recipe_name() != name {
            return Err(CliError::Usage(format!(
                "recipe name `{name}` does not match JSON recipe `{}`",
                recipe.recipe_name()
            )));
        }
        Ok(recipe)
    } else {
        recipe_from_params(name, &value)
    }
}

fn recipe_from_params(name: &str, params: &Value) -> Result<Recipe, CliError> {
    Recipe::from_recipe_params(name, params).map_err(|error| CliError::Usage(error.to_string()))
}

fn parse_recipe(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut name: Option<String> = None;
    let mut params: Option<String> = None;
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--params"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut params, value, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else if name.is_none() {
            name = Some(raw);
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let name = name
        .ok_or_else(|| CliError::Usage("missing recipe name for `glue stats recipe`".to_owned()))?;
    let params = params.ok_or_else(|| {
        CliError::Usage("missing `--params <JSON|@file>` for `glue stats recipe`".to_owned())
    })?;
    let recipe = parse_recipe_text(&name, &params)?;
    Ok(StatsCommand::Recipe(StatsRecipeArgs {
        common,
        recipe,
        created_at,
    }))
}

#[derive(Debug, Default)]
struct CountryOptions {
    version: Option<i64>,
    basis: Option<String>,
    presence: Option<String>,
    weighted: bool,
    grain: Option<String>,
    start: Option<String>,
    end: Option<String>,
}

impl CountryOptions {
    fn insert_into(
        &self,
        map: &mut Map<String, Value>,
        include_grain: bool,
    ) -> Result<(), CliError> {
        if let Some(version) = self.version {
            map.insert("version".to_owned(), Value::from(version));
        }
        if let Some(basis) = &self.basis {
            insert_string(map, "basis", basis.clone());
        }
        if let Some(presence) = &self.presence {
            insert_string(map, "presence", presence.clone());
        }
        if self.weighted {
            map.insert("weighted".to_owned(), Value::Bool(true));
        }
        if include_grain {
            if let Some(grain) = &self.grain {
                insert_string(map, "grain", grain.clone());
            }
        }
        match (&self.start, &self.end) {
            (Some(start), Some(end)) => {
                map.insert(
                    "period".to_owned(),
                    Value::Array(vec![
                        Value::String(start.clone()),
                        Value::String(end.clone()),
                    ]),
                );
            }
            (None, None) => {}
            _ => {
                return Err(CliError::Usage(
                    "`--start` and `--end` must be specified together".to_owned(),
                ))
            }
        }
        Ok(())
    }
}

fn apply_country_option(
    cursor: &mut ArgCursor,
    raw: &str,
    options: &mut CountryOptions,
    allow_grain: bool,
) -> Result<bool, CliError> {
    if let Some(inline) = match_option(raw, &["--version"]) {
        let value = required_value(cursor, inline, raw)?;
        options.version = Some(parse_non_negative_i64(&value, raw)?);
    } else if let Some(inline) = match_option(raw, &["--basis"]) {
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut options.basis, value, raw)?;
    } else if let Some(inline) = match_option(raw, &["--presence"]) {
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut options.presence, value, raw)?;
    } else if raw == "--weighted" {
        options.weighted = true;
    } else if let Some(inline) = match_option(raw, &["--start"]) {
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut options.start, value, raw)?;
    } else if let Some(inline) = match_option(raw, &["--end"]) {
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut options.end, value, raw)?;
    } else if let Some(inline) = match_option(raw, &["--grain"]) {
        if !allow_grain {
            return Err(CliError::Usage(format!(
                "unsupported option `{raw}`: this recipe has no `grain` parameter"
            )));
        }
        let value = required_value(cursor, inline, raw)?;
        set_once(&mut options.grain, value, raw)?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn option_label(raw: &str) -> &str {
    raw.split_once('=').map_or(raw, |(name, _)| name)
}

fn unknown_option(raw: &str) -> CliError {
    CliError::Usage(format!("unknown option `{}`", option_label(raw)))
}

fn unsupported_option(command: &str, raw: &str, detail: &str) -> CliError {
    CliError::Usage(format!(
        "unsupported option `{}` for `glue stats {command}`: {detail}",
        option_label(raw)
    ))
}

fn is_output_option(raw: &str) -> bool {
    raw == "--output"
        || raw.starts_with("--output=")
        || raw == "--output-dir"
        || raw.starts_with("--output-dir=")
}

fn parse_plot(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut params = Map::new();
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--variant"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "variant", value);
        } else if let Some(inline) = match_option(&raw, &["--only"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "only", value);
        } else if let Some(inline) = match_option(&raw, &["--skip"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "skip", value);
        } else if let Some(inline) = match_option(&raw, &["--dpi"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("dpi".to_owned(), parse_json_number::<u32>(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--figsize"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "figsize", value);
        } else if let Some(inline) = match_option(&raw, &["--source"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "source", value);
        } else if let Some(inline) = match_option(&raw, &["--top"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("top".to_owned(), parse_json_number::<i64>(&value, &raw)?);
        } else if raw == "--no-data" {
            params.insert("no_data".to_owned(), Value::Bool(true));
        } else if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if is_output_option(&raw) {
            return Err(unsupported_option(
                "plot",
                &raw,
                "recipe artifacts are stored in the Stats run store",
            ));
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let recipe = recipe_from_params(SA3_PLOT_RECIPE, &Value::Object(params))?;
    Ok(StatsCommand::Recipe(StatsRecipeArgs {
        common,
        recipe,
        created_at,
    }))
}

fn parse_animate(
    cursor: &mut ArgCursor,
    mut common: StatsCommon,
) -> Result<StatsCommand, CliError> {
    let mut params = Map::new();
    let mut graph: Option<String> = None;
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--graph"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut graph, value, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--variant"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "variant", value);
        } else if let Some(inline) = match_option(&raw, &["--source"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "source", value);
        } else if let Some(inline) = match_option(&raw, &["--from"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "from", value);
        } else if let Some(inline) = match_option(&raw, &["--to"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "to", value);
        } else if let Some(inline) = match_option(&raw, &["--last"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("last".to_owned(), parse_json_number::<usize>(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--step"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("step".to_owned(), parse_json_number::<usize>(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--mode"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "mode", value);
        } else if let Some(inline) = match_option(&raw, &["--top"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("top".to_owned(), parse_json_number::<i64>(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--min-value"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert(
                "min_value".to_owned(),
                parse_json_number::<i64>(&value, &raw)?,
            );
        } else if let Some(inline) = match_option(&raw, &["--sort"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "sort", value);
        } else if let Some(inline) = match_option(&raw, &["--scale"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "scale", value);
        } else if let Some(inline) = match_option(&raw, &["--frame-duration"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("frame_duration".to_owned(), parse_json_f64(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--fps"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("fps".to_owned(), parse_json_f64(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--hold-last"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("hold_last".to_owned(), parse_json_f64(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--hold-first"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("hold_first".to_owned(), parse_json_f64(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--dpi"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("dpi".to_owned(), parse_json_number::<u32>(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--figsize"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "figsize", value);
        } else if let Some(inline) = match_option(&raw, &["--title"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "title", value);
        } else if raw == "--no-loop" {
            params.insert("no_loop".to_owned(), Value::Bool(true));
        } else if raw == "--no-labels" {
            params.insert("no_labels".to_owned(), Value::Bool(true));
        } else if raw == "--save-data" {
            params.insert("save_data".to_owned(), Value::Bool(true));
        } else if raw == "--no-data" {
            params.insert("no_data".to_owned(), Value::Bool(true));
        } else if raw == "--dry-run" {
            params.insert("dry_run".to_owned(), Value::Bool(true));
        } else if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if is_output_option(&raw) {
            return Err(unsupported_option(
                "animate",
                &raw,
                "recipe artifacts are stored in the Stats run store",
            ));
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else if graph.is_none() {
            graph = Some(raw);
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let graph = graph.ok_or_else(|| {
        CliError::Usage("missing `--graph <chart>` for `glue stats animate`".to_owned())
    })?;
    insert_string(&mut params, "graph", graph);
    let recipe = recipe_from_params(SA3_ANIMATE_RECIPE, &Value::Object(params))?;
    Ok(StatsCommand::Recipe(StatsRecipeArgs {
        common,
        recipe,
        created_at,
    }))
}

fn parse_single(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut params = Map::new();
    let mut meeting: Option<String> = None;
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--meeting"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut meeting, value, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--source"]) {
            let value = required_value(cursor, inline, &raw)?;
            insert_string(&mut params, "source", value);
        } else if let Some(inline) = match_option(&raw, &["--dpi"]) {
            let value = required_value(cursor, inline, &raw)?;
            params.insert("dpi".to_owned(), parse_json_number::<u32>(&value, &raw)?);
        } else if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if is_output_option(&raw) || raw == "--figsize" || raw.starts_with("--figsize=") {
            return Err(unsupported_option(
                "single",
                &raw,
                "recipe artifacts are stored in the Stats run store",
            ));
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else if meeting.is_none() {
            meeting = Some(raw);
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let meeting = meeting.ok_or_else(|| {
        CliError::Usage("missing `--meeting <name>` for `glue stats single`".to_owned())
    })?;
    insert_string(&mut params, "meeting", meeting);
    let recipe = recipe_from_params(SA3_SINGLE_RECIPE, &Value::Object(params))?;
    Ok(StatsCommand::Recipe(StatsRecipeArgs {
        common,
        recipe,
        created_at,
    }))
}

fn parse_all(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut skip_countries = false;
    let mut countries = CountryOptions::default();
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if raw == "--skip-countries" {
            skip_countries = true;
        } else if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if apply_country_option(cursor, &raw, &mut countries, true)? {
        } else if raw == "--top"
            || raw.starts_with("--top=")
            || raw == "--dpi"
            || raw.starts_with("--dpi=")
            || raw == "--figsize"
            || raw.starts_with("--figsize=")
            || is_output_option(&raw)
        {
            return Err(unsupported_option(
                "all",
                &raw,
                "the sa3.all recipe has no such option",
            ));
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let mut countries_map = Map::new();
    countries.insert_into(&mut countries_map, true)?;
    let mut params = Map::new();
    params.insert("skip_countries".to_owned(), Value::Bool(skip_countries));
    params.insert("countries".to_owned(), Value::Object(countries_map));
    let recipe = recipe_from_params(SA3_ALL_RECIPE, &Value::Object(params))?;
    Ok(StatsCommand::Recipe(StatsRecipeArgs {
        common,
        recipe,
        created_at,
    }))
}

fn parse_countries(
    cursor: &mut ArgCursor,
    mut common: StatsCommon,
) -> Result<StatsCommand, CliError> {
    let mut countries = CountryOptions::default();
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if apply_country_option(cursor, &raw, &mut countries, true)? {
        } else if raw == "--top"
            || raw.starts_with("--top=")
            || raw == "--dpi"
            || raw.starts_with("--dpi=")
            || raw == "--figsize"
            || raw.starts_with("--figsize=")
            || is_output_option(&raw)
        {
            return Err(unsupported_option(
                "countries",
                &raw,
                "the attendance.countries recipe has no such option",
            ));
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let mut params = Map::new();
    countries.insert_into(&mut params, true)?;
    let recipe = recipe_from_params(ATTENDANCE_COUNTRIES_RECIPE, &Value::Object(params))?;
    Ok(StatsCommand::Recipe(StatsRecipeArgs {
        common,
        recipe,
        created_at,
    }))
}

fn parse_run(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut no_fetch = false;
    let mut raw_dir: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;
    let mut user: Option<String> = None;
    let mut countries = CountryOptions::default();
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if raw == "--no-fetch" {
            no_fetch = true;
        } else if let Some(inline) = match_option(&raw, &["--raw"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut raw_dir, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--db"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut db, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--user"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut user, value, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if apply_country_option(cursor, &raw, &mut countries, false)? {
        } else if raw == "--top"
            || raw.starts_with("--top=")
            || raw == "--dpi"
            || raw.starts_with("--dpi=")
            || raw == "--figsize"
            || raw.starts_with("--figsize=")
            || is_output_option(&raw)
        {
            return Err(unsupported_option(
                "run",
                &raw,
                "the attendance.run recipe has no such option",
            ));
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let mut params = Map::new();
    countries.insert_into(&mut params, false)?;
    let recipe = recipe_from_params(ATTENDANCE_RUN_RECIPE, &Value::Object(params))?;
    Ok(StatsCommand::Run(StatsRunArgs {
        common,
        no_fetch,
        raw: raw_dir,
        db,
        user,
        recipe,
        created_at,
    }))
}

fn parse_import(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut source: Option<PathBuf> = None;
    let mut label: Option<String> = None;
    let mut created_at: Option<DateTime<Utc>> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--label"]) {
            let value = required_value(cursor, inline, &raw)?;
            set_once(&mut label, value, &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--created-at"]) {
            let value = required_value(cursor, inline, &raw)?;
            let timestamp = parse_created_at(&value)?;
            set_once(&mut created_at, timestamp, &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else if source.is_none() {
            if raw.trim().is_empty() {
                return Err(CliError::Usage(
                    "missing source directory for `glue stats import`".to_owned(),
                ));
            }
            source = Some(PathBuf::from(raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let source = source.ok_or_else(|| {
        CliError::Usage("missing source directory for `glue stats import`".to_owned())
    })?;
    Ok(StatsCommand::Import(StatsImportArgs {
        common,
        source,
        label,
        created_at,
    }))
}

fn parse_prune(cursor: &mut ArgCursor, mut common: StatsCommon) -> Result<StatsCommand, CliError> {
    let mut keep: Option<usize> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_common_option(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--keep"]) {
            let value = required_value(cursor, inline, &raw)?;
            let parsed = parse_number::<usize>(&value, &raw)?;
            set_once(&mut keep, parsed, &raw)?;
        } else if raw.starts_with('-') {
            return Err(unknown_option(&raw));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let keep = keep
        .ok_or_else(|| CliError::Usage("missing `--keep <N>` for `glue stats prune`".to_owned()))?;
    Ok(StatsCommand::Prune(StatsPruneArgs { common, keep }))
}

// --------------------------------------------------------------------------
// execution
// --------------------------------------------------------------------------

fn utc_now() -> DateTime<Utc> {
    DateTime::<Utc>::from(std::time::SystemTime::now())
}

fn load_stats_config(path: Option<&Path>) -> Result<Config, CliError> {
    let path =
        path.ok_or_else(|| CliError::Usage("missing `-c <config>` for `glue stats`".to_owned()))?;
    let config = Config::load(path).map_err(GlueError::from)?;
    if config.role != Role::Stats {
        return Err(CliError::Runtime(format!(
            "config `{}` is for role `{}`, expected `stats`",
            path.display(),
            config.role
        )));
    }
    Ok(config)
}

fn build_runtime(
    common: &StatsCommon,
    raw_override: Option<&Path>,
    db_override: Option<&Path>,
) -> Result<StatsRuntime, CliError> {
    let config = load_stats_config(common.config.as_deref())?;
    let env = EnvMap::from_process_env();
    let mut settings = StatsSettings::from_config_and_env(&config, &env);
    if let Some(raw) = raw_override {
        settings.paths.snapshots_dir = raw.to_path_buf();
    }
    if let Some(db) = db_override {
        settings.paths.database_path = db.to_path_buf();
    }
    StatsRuntime::from_settings(settings).map_err(|error| CliError::Runtime(error.to_string()))
}

fn runtime_error(error: impl std::fmt::Display) -> CliError {
    CliError::Runtime(error.to_string())
}

fn print_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| CliError::Runtime(format!("failed to serialize JSON output: {error}")))?;
    println!("{text}");
    Ok(())
}

fn resolve_portal_credentials(username: Option<&str>) -> Result<PortalCredentials, CliError> {
    let env = EnvMap::from_process_env();
    let password_ref = SecretRef::Env {
        env: ENV_PASSWORD.to_owned(),
    };
    PortalCredentials::from_sources(username, &password_ref, &env).map_err(runtime_error)
}

fn print_status_human(status: &StatsStatus) {
    println!("{} {} (role {})", status.name, status.version, status.role);
    println!(
        "health: {}",
        if status.health.ok { "ok" } else { "degraded" }
    );
    if !status.health.ok {
        for reason in &status.health.degraded_reasons {
            println!("  reason: {reason}");
        }
    }
    if let Some(updated_at) = &status.data.updated_at {
        println!("updated_at: {updated_at}");
    }
    let counts: Vec<String> = status
        .data
        .counts
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    println!("counts: {}", counts.join(" "));
    match &status.latest_run {
        Some(run) => println!(
            "latest_run: {} recipe={} status={} created_at={}",
            run.run_id, run.recipe, run.status, run.created_at
        ),
        None => println!("latest_run: none"),
    }
    match &status.last_fetch {
        Some(fetch) => println!(
            "last_fetch: kind={} key={} status={} fetched_at={}",
            fetch.kind, fetch.key, fetch.status, fetch.fetched_at
        ),
        None => println!("last_fetch: none"),
    }
    println!("links:");
    println!("  internal_api: {}", status.links.internal_api);
    println!("  health: {}", status.links.health);
    println!("  status: {}", status.links.status);
    println!("  operations: {}", status.links.operations);
    println!("  events: {}", status.links.events);
    println!("  recipes: {}", status.links.recipes);
    println!("  runs: {}", status.links.runs);
    println!("  artifacts: {}", status.links.artifacts);
    println!("capabilities: {}", status.capabilities.join(", "));
}

fn print_ingest_human(outcome: &glue_stats::ingest::IngestOutcome, database: &Path) {
    println!(
        "ingested raw snapshots into {}: meetings={} persons={} orgs={} aliases={} \
         ownership_rows={} attendance={} cancelled={} truncated={} skipped_parts={} \
         skipped_meetings={} resolved={} unresolved={} warnings={}",
        database.display(),
        outcome.meetings,
        outcome.persons,
        outcome.orgs,
        outcome.aliases,
        outcome.ownership_rows,
        outcome.attendance,
        outcome.cancelled,
        outcome.truncated,
        outcome.skipped_parts,
        outcome.skipped_meetings,
        outcome.resolved,
        outcome.unresolved,
        outcome.warnings.len()
    );
}

fn print_recipe_human(outcome: &glue_stats::RecipeOutcome, operation_id: i64) {
    println!(
        "run {} recipe={} status={} reused={} artifacts={} operation={}",
        outcome.run.run_id,
        outcome.run.recipe,
        outcome.run.status.as_str(),
        outcome.reused,
        outcome.artifacts.len(),
        operation_id
    );
}

fn print_meetings_fetch_human(outcome: &glue_stats::fetch::MeetingsFetchReport) {
    println!(
        "fetched meetings: pages={} fetched={} existing={} entries={} merged={} skipped={} \
         truncated={} path={}",
        outcome.pages,
        outcome.fetched,
        outcome.existing,
        outcome.entries,
        outcome.merged,
        outcome.skipped,
        outcome.truncated,
        outcome.path.display()
    );
}

fn print_participants_fetch_human(outcome: &glue_stats::fetch::ParticipantsFetchReport) {
    println!(
        "fetched participants: written={} skipped={} truncated={} pages={} \
         snapshots_written={} snapshots_deduplicated={} fetch_log_entries={}",
        outcome.written,
        outcome.skipped,
        outcome.truncated,
        outcome.pages,
        outcome.snapshots_written,
        outcome.snapshots_deduplicated,
        outcome.fetch_log_entries
    );
}

fn execute_status(args: &StatsStatusArgs) -> Result<(), CliError> {
    let config = load_stats_config(args.common.config.as_deref())?;
    let settings = StatsSettings::from_config_and_env(&config, &EnvMap::from_process_env());
    let status = collect_status(&settings, Some(utc_now()));
    if args.common.json {
        print_json(&status)
    } else {
        print_status_human(&status);
        Ok(())
    }
}

fn execute_ingest(args: &StatsIngestArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, args.raw.as_deref(), args.db.as_deref())?;
    let result = runtime
        .ingest(&IngestOptions::default(), Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        print_ingest_human(&result.outcome, &runtime.paths().database_path);
    }
    runtime.shutdown();
    Ok(())
}

fn execute_resolve_export(args: &StatsResolveExportArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None, None)?;
    let options = ResolveExportOptions {
        version: args.version,
        min_attendance: args.min_attendance,
        out_path: args.out.clone(),
    };
    let result = runtime
        .export_review(&options, Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        println!(
            "exported {} unresolved organisation(s) to {} (version={}, min_attendance={}, operation={})",
            result.outcome.rows,
            result.outcome.path.display(),
            result.outcome.version,
            result.outcome.min_attendance,
            result.operation_id
        );
    }
    runtime.shutdown();
    Ok(())
}

fn execute_resolve_apply(args: &StatsResolveApplyArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None, None)?;
    let options = ResolveApplyOptions {
        version: args.version,
        input_path: args.decisions.clone(),
        ..ResolveApplyOptions::default()
    };
    let result = runtime
        .apply_review(&options, Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        println!(
            "applied {} decision(s) to {} (version={}, operation={})",
            result.outcome.decisions,
            result.outcome.overrides_path.display(),
            result.outcome.version,
            result.operation_id
        );
    }
    runtime.shutdown();
    Ok(())
}

fn execute_fetch_meetings(args: &StatsFetchMeetingsArgs) -> Result<(), CliError> {
    let credentials = resolve_portal_credentials(args.user.as_deref())?;
    let runtime = build_runtime(&args.common, None, None)?;
    let mut client = PortalClient::new(credentials);
    let options = MeetingsFetchOptions {
        start: args.start.clone(),
        end: args.end.clone(),
        refresh: args.refresh,
    };
    let result = runtime
        .fetch_meetings(&mut client, &options, Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        print_meetings_fetch_human(&result.outcome);
    }
    runtime.shutdown();
    Ok(())
}

fn execute_fetch_participants(args: &StatsFetchParticipantsArgs) -> Result<(), CliError> {
    let credentials = resolve_portal_credentials(args.user.as_deref())?;
    let runtime = build_runtime(&args.common, None, None)?;
    let mut client = PortalClient::new(credentials);
    let options = ParticipantsFetchOptions {
        include_all: args.all,
        refresh: args.refresh,
    };
    let result = runtime
        .fetch_participants(&mut client, &options, Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        print_participants_fetch_human(&result.outcome);
    }
    runtime.shutdown();
    Ok(())
}

fn execute_recipe(args: &StatsRecipeArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None, None)?;
    let created_at = args.created_at.unwrap_or_else(utc_now);
    let context = RecipeExecutionContext::new(created_at);
    let result = runtime
        .run_recipe(&args.recipe, &context, Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        print_recipe_human(&result.outcome, result.operation_id);
    }
    runtime.shutdown();
    Ok(())
}

fn execute_import(args: &StatsImportArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None, None)?;
    let created_at = args.created_at.unwrap_or_else(utc_now);
    let result = runtime
        .import_legacy(&args.source, args.label.as_deref(), created_at, Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        println!(
            "imported run {} status={} created={} artifacts={} skipped={} operation={}",
            result.outcome.run.run_id,
            result.outcome.run.status.as_str(),
            result.outcome.created,
            result.outcome.artifacts.len(),
            result.outcome.skipped.len(),
            result.operation_id
        );
    }
    runtime.shutdown();
    Ok(())
}

fn execute_prune(args: &StatsPruneArgs) -> Result<(), CliError> {
    let runtime = build_runtime(&args.common, None, None)?;
    let result = runtime
        .prune_runs(args.keep, Some("cli"))
        .map_err(runtime_error)?;
    if args.common.json {
        print_json(&result)?;
    } else {
        println!(
            "pruned runs: removed={} kept={} skipped_running={} operation={}",
            result.outcome.removed.len(),
            result.outcome.kept.len(),
            result.outcome.skipped_running.len(),
            result.operation_id
        );
        for removed in &result.outcome.removed {
            println!("  removed: {}", removed.run_id);
        }
    }
    runtime.shutdown();
    Ok(())
}

fn execute_run(args: &StatsRunArgs) -> Result<(), CliError> {
    let credentials = if args.no_fetch {
        None
    } else {
        Some(resolve_portal_credentials(args.user.as_deref())?)
    };
    let runtime = build_runtime(&args.common, args.raw.as_deref(), args.db.as_deref())?;

    let (meetings_result, participants_result) = match credentials {
        Some(credentials) => {
            let mut client = PortalClient::new(credentials);
            let meetings = runtime
                .fetch_meetings(&mut client, &MeetingsFetchOptions::default(), Some("cli"))
                .map_err(runtime_error)?;
            let participants = runtime
                .fetch_participants(
                    &mut client,
                    &ParticipantsFetchOptions::default(),
                    Some("cli"),
                )
                .map_err(runtime_error)?;
            (Some(meetings), Some(participants))
        }
        None => (None, None),
    };

    let ingest_options = IngestOptions {
        decided_at: args.created_at,
        ..IngestOptions::default()
    };
    let ingest = runtime
        .ingest(&ingest_options, Some("cli"))
        .map_err(runtime_error)?;

    let created_at = args.created_at.unwrap_or_else(utc_now);
    let context = RecipeExecutionContext::new(created_at);
    let recipe_result = runtime
        .run_recipe(&args.recipe, &context, Some("cli"))
        .map_err(runtime_error)?;

    if args.common.json {
        let mut value = serde_json::to_value(&recipe_result).map_err(|error| {
            CliError::Runtime(format!("failed to serialize JSON output: {error}"))
        })?;
        if let Some(map) = value.as_object_mut() {
            if let Some(meetings) = &meetings_result {
                let serialized = serde_json::to_value(meetings).map_err(|error| {
                    CliError::Runtime(format!("failed to serialize JSON output: {error}"))
                })?;
                map.insert("fetch_meetings".to_owned(), serialized);
            }
            if let Some(participants) = &participants_result {
                let serialized = serde_json::to_value(participants).map_err(|error| {
                    CliError::Runtime(format!("failed to serialize JSON output: {error}"))
                })?;
                map.insert("fetch_participants".to_owned(), serialized);
            }
            let serialized = serde_json::to_value(&ingest).map_err(|error| {
                CliError::Runtime(format!("failed to serialize JSON output: {error}"))
            })?;
            map.insert("ingest".to_owned(), serialized);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(|error| CliError::Runtime(format!(
                "failed to serialize JSON output: {error}"
            )))?
        );
    } else {
        if let Some(meetings) = &meetings_result {
            print_meetings_fetch_human(&meetings.outcome);
        }
        if let Some(participants) = &participants_result {
            print_participants_fetch_human(&participants.outcome);
        }
        print_ingest_human(&ingest.outcome, &runtime.paths().database_path);
        print_recipe_human(&recipe_result.outcome, recipe_result.operation_id);
    }
    runtime.shutdown();
    Ok(())
}

pub(crate) fn run_stats(args: &[String]) -> Result<(), CliError> {
    let command = parse_stats_args(args.iter().cloned())?;
    match command {
        StatsCommand::Status(args) => execute_status(&args),
        StatsCommand::Ingest(args) => execute_ingest(&args),
        StatsCommand::ResolveExport(args) => execute_resolve_export(&args),
        StatsCommand::ResolveApply(args) => execute_resolve_apply(&args),
        StatsCommand::FetchMeetings(args) => execute_fetch_meetings(&args),
        StatsCommand::FetchParticipants(args) => execute_fetch_participants(&args),
        StatsCommand::Recipe(args) => execute_recipe(&args),
        StatsCommand::Import(args) => execute_import(&args),
        StatsCommand::Prune(args) => execute_prune(&args),
        StatsCommand::Run(args) => execute_run(&args),
    }
}
