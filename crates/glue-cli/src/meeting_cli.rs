//! `glue meeting <command> ...` supervisor admin CLI (S7-23).
//!
//! Admin commands talk to the meetings-supervisor's internal Unix socket over
//! the supervisor session-admin HTTP API (`/internal/v1/meetings/...`). They
//! never open a registry database, write session state directly or print
//! secrets other than the one-time password returned once by create/reset.
//!
//! The legacy session process entry (`glue meeting --session <id> --config
//! <session-config>`) is preserved in `main.rs` and is detected before this
//! module is entered.
//!
//! # Connection selection
//!
//! `-c/--config <path>` must load a `meetings-supervisor` config; the
//! supervisor's `internal_listener` is used as the admin API socket.
//! `--socket <path>` overrides that socket and is required when no config is
//! supplied. Socket paths must be absolute, clean paths. `--json` selects
//! machine-readable output on stdout; errors go to stderr with exit codes 2
//! (usage) and 1 (runtime/supervisor errors).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use glue_core::config::{Config, Role};
use glue_meetings::supervisor::models::MAX_LOG_TAIL_BYTES;
use glue_web::internal_http;
use serde_json::{Map, Value};

use crate::CliError;

/// Internal supervisor API prefix.
const API_BASE: &str = "/internal/v1/meetings";
/// Maximum JSON request body sent to the supervisor API (matches the server).
const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
/// Maximum supervisor response body accepted by the CLI (4 MiB).
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Default timeout for one supervisor API call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum target id/slug length accepted from the command line.
const MAX_TARGET_LEN: usize = 256;

/// Admin subcommands recognized after `glue meeting`.
pub(crate) const ADMIN_COMMANDS: &[&str] = &[
    "create",
    "list",
    "show",
    "status",
    "logs",
    "edit",
    "reset-credential",
    "start",
    "stop",
    "restart",
    "retry",
    "delete",
    "purge",
    "sync",
    "finalize",
    "fetch",
    "export",
    "share",
    "mail",
    "help",
];

// ---------------------------------------------------------------------------
// Invocation detection and argument parsing
// ---------------------------------------------------------------------------

/// True when `args` (the arguments after `meeting`) select an admin command
/// rather than the legacy `--session` process entry.
///
/// The first non-global argument decides: a known admin subcommand selects
/// the admin CLI, `--session` always keeps the session runner, and anything
/// else falls through to the legacy parser (which reports usage errors).
pub(crate) fn is_admin_invocation(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let raw = args[index].as_str();
        match raw {
            "-h" | "--help" => {
                index += 1;
            }
            "-c" | "--config" | "--socket" => {
                index += 2;
            }
            "--session" => return false,
            "--json" => {
                index += 1;
            }
            _ => {
                if raw.starts_with("--session=") {
                    return false;
                }
                if raw.starts_with('-') {
                    index += 1;
                } else {
                    return ADMIN_COMMANDS.contains(&raw);
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AdminCommon {
    pub(crate) config: Option<PathBuf>,
    pub(crate) socket: Option<PathBuf>,
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleAction {
    Start,
    Stop,
    Restart,
    Retry,
}

impl LifecycleAction {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Retry => "retry",
        }
    }

    fn past_tense(self) -> &'static str {
        match self {
            Self::Start => "started",
            Self::Stop => "stopped",
            Self::Restart => "restarted",
            Self::Retry => "retried",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerAction {
    Sync,
    Finalize,
    Fetch,
    Export,
}

impl TriggerAction {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Finalize => "finalize",
            Self::Fetch => "fetch",
            Self::Export => "export",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CreateArgs {
    pub(crate) id: String,
    pub(crate) slug: Option<String>,
    pub(crate) display_name: Option<String>,
    pub(crate) meeting_tags: Option<Vec<String>>,
    pub(crate) config: Option<Value>,
    pub(crate) auto_start: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EditArgs {
    pub(crate) target: String,
    /// `Some(Some(name))` sets, `Some(None)` clears, `None` leaves unchanged.
    pub(crate) display_name: Option<Option<String>>,
    pub(crate) settings: Option<Value>,
    pub(crate) lineage_views: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AdminCommand {
    List {
        include_trashed: bool,
    },
    Show {
        target: String,
    },
    Status {
        target: String,
    },
    Logs {
        target: String,
        limit: Option<usize>,
    },
    Create(CreateArgs),
    Edit(EditArgs),
    ResetCredential {
        target: String,
    },
    Lifecycle {
        action: LifecycleAction,
        target: String,
    },
    Delete {
        target: String,
    },
    Purge {
        target: String,
        confirmation: String,
    },
    Trigger {
        action: TriggerAction,
        target: String,
    },
    Share {
        target: String,
    },
    Mail(crate::mail_cli::MailCommand),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AdminInvocation {
    pub(crate) common: AdminCommon,
    pub(crate) command: AdminCommand,
}

pub(crate) struct ArgCursor {
    items: Vec<String>,
    index: usize,
}

impl ArgCursor {
    pub(crate) fn new(items: Vec<String>) -> Self {
        Self { items, index: 0 }
    }

    pub(crate) fn next(&mut self) -> Option<String> {
        if self.index < self.items.len() {
            let value = self.items[self.index].clone();
            self.index += 1;
            Some(value)
        } else {
            None
        }
    }
}

pub(crate) fn match_option<'a>(raw: &'a str, names: &[&str]) -> Option<Option<&'a str>> {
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

pub(crate) fn option_value(
    cursor: &mut ArgCursor,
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

pub(crate) fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), CliError> {
    if slot.replace(value).is_some() {
        Err(CliError::Usage(format!(
            "`{flag}` specified more than once"
        )))
    } else {
        Ok(())
    }
}

pub(crate) fn apply_global(
    cursor: &mut ArgCursor,
    raw: &str,
    common: &mut AdminCommon,
) -> Result<bool, CliError> {
    if let Some(inline) = match_option(raw, &["-c", "--config"]) {
        let value = option_value(cursor, inline, raw)?;
        set_once(&mut common.config, PathBuf::from(value), "config")?;
        return Ok(true);
    }
    if let Some(inline) = match_option(raw, &["--socket"]) {
        let value = option_value(cursor, inline, raw)?;
        set_once(&mut common.socket, PathBuf::from(value), "--socket")?;
        return Ok(true);
    }
    if raw == "--json" {
        common.json = true;
        return Ok(true);
    }
    Ok(false)
}

fn validate_target(value: &str) -> Result<String, CliError> {
    if value.is_empty() {
        return Err(CliError::Usage(
            "session id or slug must not be empty".to_owned(),
        ));
    }
    if value.len() > MAX_TARGET_LEN {
        return Err(CliError::Usage(format!(
            "session id or slug must be at most {MAX_TARGET_LEN} bytes"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(CliError::Usage(
            "session id or slug must not contain control characters".to_owned(),
        ));
    }
    if value.contains('/') || value.contains('\\') {
        return Err(CliError::Usage(
            "session id or slug must not contain path separators".to_owned(),
        ));
    }
    if value == "." || value.contains("..") {
        return Err(CliError::Usage(
            "session id or slug must not be or contain `..`".to_owned(),
        ));
    }
    Ok(value.to_owned())
}

pub(crate) fn encode_path_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(HEX[usize::from(byte >> 4)]));
            output.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    output
}

fn parse_limit(raw: &str) -> Result<usize, CliError> {
    let value = raw.trim().parse::<usize>().map_err(|_| {
        CliError::Usage(format!(
            "`--limit` must be an integer between 1 and {MAX_LOG_TAIL_BYTES}"
        ))
    })?;
    if value == 0 || value > MAX_LOG_TAIL_BYTES {
        return Err(CliError::Usage(format!(
            "`--limit` must be between 1 and {MAX_LOG_TAIL_BYTES}"
        )));
    }
    Ok(value)
}

fn parse_json_arg(raw: &str, flag: &str) -> Result<Value, CliError> {
    let text = if let Some(path) = raw.strip_prefix('@') {
        if path.is_empty() {
            return Err(CliError::Usage(format!(
                "missing file path after `@` for `{flag}`"
            )));
        }
        let mut file = File::open(path).map_err(|error| {
            CliError::Usage(format!(
                "failed to read `{flag}` file `{}`: {}",
                bounded_single_line(path, 256),
                bounded_single_line(&error.to_string(), 256)
            ))
        })?;
        let mut bytes = Vec::new();
        file.by_ref()
            .take((MAX_JSON_BODY_BYTES as u64) + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                CliError::Usage(format!(
                    "failed to read `{flag}` file `{}`: {}",
                    bounded_single_line(path, 256),
                    bounded_single_line(&error.to_string(), 256)
                ))
            })?;
        if bytes.len() > MAX_JSON_BODY_BYTES {
            return Err(CliError::Usage(format!(
                "`{flag}` JSON exceeds {MAX_JSON_BODY_BYTES} bytes"
            )));
        }
        String::from_utf8(bytes).map_err(|_| {
            CliError::Usage(format!(
                "`{flag}` file `{}` is not valid UTF-8",
                bounded_single_line(path, 256)
            ))
        })?
    } else {
        if raw.len() > MAX_JSON_BODY_BYTES {
            return Err(CliError::Usage(format!(
                "`{flag}` JSON exceeds {MAX_JSON_BODY_BYTES} bytes"
            )));
        }
        raw.to_owned()
    };
    serde_json::from_str(&text).map_err(|error| {
        CliError::Usage(format!(
            "invalid `{flag}` JSON: {}",
            bounded_single_line(&error.to_string(), 256)
        ))
    })
}

fn parse_json_object_arg(raw: &str, flag: &str) -> Result<Value, CliError> {
    let value = parse_json_arg(raw, flag)?;
    if !value.is_object() {
        return Err(CliError::Usage(format!("`{flag}` must be a JSON object")));
    }
    Ok(value)
}

fn parse_tags(raw: &str) -> Result<Vec<String>, CliError> {
    let mut tags = Vec::new();
    for part in raw.split(|ch: char| ch == ',' || ch.is_whitespace()) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().any(char::is_control) {
            return Err(CliError::Usage(
                "meeting tags must not contain control characters".to_owned(),
            ));
        }
        let tag = trimmed.to_owned();
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    if tags.is_empty() {
        return Err(CliError::Usage(
            "`--tags` must include at least one meeting tag".to_owned(),
        ));
    }
    Ok(tags)
}

fn parse_target_only_command(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
    command: &str,
) -> Result<(AdminCommon, String), CliError> {
    let mut target: Option<String> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        if target.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
        target = Some(validate_target(&raw)?);
    }
    let target = target.ok_or_else(|| {
        CliError::Usage(format!(
            "missing `<id_or_slug>` for `glue meeting {command}`"
        ))
    })?;
    Ok((common, target))
}

fn parse_list(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, AdminCommand), CliError> {
    let mut include_trashed = false;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if raw == "--include-trashed" {
            include_trashed = true;
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
    }
    Ok((common, AdminCommand::List { include_trashed }))
}

fn parse_logs(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, AdminCommand), CliError> {
    let mut target: Option<String> = None;
    let mut limit: Option<usize> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--limit"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut limit, parse_limit(&value)?, "--limit")?;
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        if target.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
        target = Some(validate_target(&raw)?);
    }
    let target = target.ok_or_else(|| {
        CliError::Usage("missing `<id_or_slug>` for `glue meeting logs`".to_owned())
    })?;
    Ok((common, AdminCommand::Logs { target, limit }))
}

fn parse_create(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, AdminCommand), CliError> {
    let mut id: Option<String> = None;
    let mut slug: Option<String> = None;
    let mut display_name: Option<String> = None;
    let mut meeting_tags: Option<Vec<String>> = None;
    let mut config: Option<Value> = None;
    let mut auto_start = false;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--slug"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut slug, value, "--slug")?;
        } else if let Some(inline) = match_option(&raw, &["--display-name"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut display_name, value, "--display-name")?;
        } else if let Some(inline) = match_option(&raw, &["--tags"]) {
            let value = option_value(cursor, inline, &raw)?;
            let parsed = parse_tags(&value)?;
            set_once(&mut meeting_tags, parsed, "--tags")?;
        } else if let Some(inline) = match_option(&raw, &["--config-json"]) {
            let value = option_value(cursor, inline, &raw)?;
            let parsed = parse_json_object_arg(&value, "--config-json")?;
            set_once(&mut config, parsed, "--config-json")?;
        } else if raw == "--auto-start" {
            auto_start = true;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else if id.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        } else {
            id = Some(validate_target(&raw)?);
        }
    }
    let id =
        id.ok_or_else(|| CliError::Usage("missing `<id>` for `glue meeting create`".to_owned()))?;
    Ok((
        common,
        AdminCommand::Create(CreateArgs {
            id,
            slug,
            display_name,
            meeting_tags,
            config,
            auto_start,
        }),
    ))
}

fn parse_edit(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, AdminCommand), CliError> {
    let mut target: Option<String> = None;
    let mut display_name: Option<String> = None;
    let mut clear_display_name = false;
    let mut settings: Option<Value> = None;
    let mut lineage_views: Option<Value> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--display-name"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut display_name, value, "--display-name")?;
        } else if raw == "--clear-display-name" {
            clear_display_name = true;
        } else if let Some(inline) = match_option(&raw, &["--settings-json"]) {
            let value = option_value(cursor, inline, &raw)?;
            let parsed = parse_json_object_arg(&value, "--settings-json")?;
            set_once(&mut settings, parsed, "--settings-json")?;
        } else if let Some(inline) = match_option(&raw, &["--lineage-views-json"]) {
            let value = option_value(cursor, inline, &raw)?;
            let parsed = parse_json_object_arg(&value, "--lineage-views-json")?;
            set_once(&mut lineage_views, parsed, "--lineage-views-json")?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else if target.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        } else {
            target = Some(validate_target(&raw)?);
        }
    }
    let target = target.ok_or_else(|| {
        CliError::Usage("missing `<id_or_slug>` for `glue meeting edit`".to_owned())
    })?;
    if display_name.is_some() && clear_display_name {
        return Err(CliError::Usage(
            "`--display-name` and `--clear-display-name` conflict".to_owned(),
        ));
    }
    if settings.is_some() && lineage_views.is_some() {
        return Err(CliError::Usage(
            "provide either `--settings-json` or `--lineage-views-json`, not both".to_owned(),
        ));
    }
    let display = match (display_name, clear_display_name) {
        (Some(name), false) => Some(Some(name)),
        (None, true) => Some(None),
        _ => None,
    };
    if display.is_none() && settings.is_none() && lineage_views.is_none() {
        return Err(CliError::Usage(
            "edit requires `--display-name <name>`, `--clear-display-name`, `--settings-json <JSON|@file>` or `--lineage-views-json <JSON|@file>`".to_owned(),
        ));
    }
    Ok((
        common,
        AdminCommand::Edit(EditArgs {
            target,
            display_name: display,
            settings,
            lineage_views,
        }),
    ))
}

fn parse_purge(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, AdminCommand), CliError> {
    let mut target: Option<String> = None;
    let mut confirmation: Option<String> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--confirm"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut confirmation, value, "--confirm")?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else if target.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        } else {
            target = Some(validate_target(&raw)?);
        }
    }
    let target = target.ok_or_else(|| {
        CliError::Usage("missing `<id_or_slug>` for `glue meeting purge`".to_owned())
    })?;
    let confirmation = confirmation.ok_or_else(|| {
        CliError::Usage("missing `--confirm <exact-slug>` for `glue meeting purge`".to_owned())
    })?;
    if confirmation.is_empty() {
        return Err(CliError::Usage("`--confirm` must not be empty".to_owned()));
    }
    Ok((
        common,
        AdminCommand::Purge {
            target,
            confirmation,
        },
    ))
}

pub(crate) fn parse_admin_args(args: &[String]) -> Result<AdminInvocation, CliError> {
    let mut cursor = ArgCursor::new(args.to_vec());
    let mut common = AdminCommon::default();
    loop {
        let raw = cursor
            .next()
            .ok_or_else(|| CliError::Usage("missing `glue meeting` command".to_owned()))?;
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(&mut cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        let (common, command) = match raw.as_str() {
            "list" => parse_list(&mut cursor, common)?,
            "show" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "show")?;
                (common, AdminCommand::Show { target })
            }
            "status" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "status")?;
                (common, AdminCommand::Status { target })
            }
            "logs" => parse_logs(&mut cursor, common)?,
            "create" => parse_create(&mut cursor, common)?,
            "edit" => parse_edit(&mut cursor, common)?,
            "reset-credential" => {
                let (common, target) =
                    parse_target_only_command(&mut cursor, common, "reset-credential")?;
                (common, AdminCommand::ResetCredential { target })
            }
            "start" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "start")?;
                (
                    common,
                    AdminCommand::Lifecycle {
                        action: LifecycleAction::Start,
                        target,
                    },
                )
            }
            "stop" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "stop")?;
                (
                    common,
                    AdminCommand::Lifecycle {
                        action: LifecycleAction::Stop,
                        target,
                    },
                )
            }
            "restart" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "restart")?;
                (
                    common,
                    AdminCommand::Lifecycle {
                        action: LifecycleAction::Restart,
                        target,
                    },
                )
            }
            "retry" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "retry")?;
                (
                    common,
                    AdminCommand::Lifecycle {
                        action: LifecycleAction::Retry,
                        target,
                    },
                )
            }
            "delete" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "delete")?;
                (common, AdminCommand::Delete { target })
            }
            "purge" => parse_purge(&mut cursor, common)?,
            "sync" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "sync")?;
                (
                    common,
                    AdminCommand::Trigger {
                        action: TriggerAction::Sync,
                        target,
                    },
                )
            }
            "finalize" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "finalize")?;
                (
                    common,
                    AdminCommand::Trigger {
                        action: TriggerAction::Finalize,
                        target,
                    },
                )
            }
            "fetch" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "fetch")?;
                (
                    common,
                    AdminCommand::Trigger {
                        action: TriggerAction::Fetch,
                        target,
                    },
                )
            }
            "export" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "export")?;
                (
                    common,
                    AdminCommand::Trigger {
                        action: TriggerAction::Export,
                        target,
                    },
                )
            }
            "share" => {
                let (common, target) = parse_target_only_command(&mut cursor, common, "share")?;
                (common, AdminCommand::Share { target })
            }
            "mail" => {
                let (common, command) = crate::mail_cli::parse_mail_args(&mut cursor, common)?;
                (common, AdminCommand::Mail(command))
            }
            "help" => return Err(CliError::Help),
            other => {
                return Err(CliError::Usage(format!(
                    "unknown meeting command `{other}`"
                )));
            }
        };
        return Ok(AdminInvocation { common, command });
    }
}

// ---------------------------------------------------------------------------
// Socket/config resolution and supervisor HTTP client
// ---------------------------------------------------------------------------

pub(crate) fn bounded_single_line(raw: &str, max_bytes: usize) -> String {
    let mut output = String::new();
    for ch in raw.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if output.len() + ch.len_utf8() > max_bytes {
            break;
        }
        output.push(ch);
    }
    output
}

fn bounded_path(path: &Path) -> String {
    bounded_single_line(&path.to_string_lossy(), 256)
}

fn validate_socket_path(path: &Path) -> Result<(), CliError> {
    let text = path
        .to_str()
        .ok_or_else(|| CliError::Usage("socket path must be valid UTF-8".to_owned()))?;
    if text.is_empty() {
        return Err(CliError::Usage("socket path must not be empty".to_owned()));
    }
    if !path.is_absolute() {
        return Err(CliError::Usage(format!(
            "socket path `{}` must be absolute",
            bounded_path(path)
        )));
    }
    if text.chars().any(char::is_control) {
        return Err(CliError::Usage(
            "socket path must not contain control characters".to_owned(),
        ));
    }
    if text
        .split(std::path::MAIN_SEPARATOR)
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(CliError::Usage(
            "socket path must not contain `.` or `..` components".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_socket(common: &AdminCommon) -> Result<PathBuf, CliError> {
    let config_socket = match &common.config {
        Some(path) => {
            let config = Config::load(path).map_err(|error| {
                CliError::Runtime(format!(
                    "failed to load supervisor config `{}`: {}",
                    bounded_path(path),
                    bounded_single_line(&error.to_string(), 512)
                ))
            })?;
            if config.role != Role::MeetingsSupervisor {
                return Err(CliError::Runtime(format!(
                    "config `{}` is for role `{}`, expected `meetings-supervisor`",
                    bounded_path(path),
                    config.role
                )));
            }
            Some(config.internal_listener)
        }
        None => None,
    };
    let socket = match (&common.socket, config_socket) {
        (Some(socket), _) => socket.clone(),
        (None, Some(socket)) => socket,
        (None, None) => {
            return Err(CliError::Usage(
                "missing `-c <supervisor-config>` or `--socket <path>`".to_owned(),
            ));
        }
    };
    validate_socket_path(&socket)?;
    Ok(socket)
}

fn api_error(status: u16, body: &[u8]) -> CliError {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_str);
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str);
    let mut text = format!("supervisor API error (HTTP {status}");
    if let Some(code) = code {
        let code = bounded_single_line(code, 64);
        if !code.is_empty() {
            text.push_str(", ");
            text.push_str(&code);
        }
    }
    text.push(')');
    if let Some(message) = message {
        let message = bounded_single_line(message, 512);
        if !message.is_empty() {
            text.push_str(": ");
            text.push_str(&message);
        }
    }
    CliError::Runtime(text)
}

pub(crate) struct SupervisorClient {
    socket: PathBuf,
    timeout: Duration,
    max_response_bytes: usize,
}

impl SupervisorClient {
    fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            timeout: REQUEST_TIMEOUT,
            max_response_bytes: MAX_RESPONSE_BYTES,
        }
    }

    fn transport_error(&self, error: String) -> CliError {
        CliError::Runtime(format!(
            "supervisor request to {} failed: {}",
            bounded_path(&self.socket),
            bounded_single_line(&error, 512)
        ))
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, CliError> {
        let body_bytes = match body {
            Some(value) => {
                let bytes = serde_json::to_vec(value).map_err(|error| {
                    CliError::Runtime(format!(
                        "failed to encode request JSON: {}",
                        bounded_single_line(&error.to_string(), 128)
                    ))
                })?;
                if bytes.len() > MAX_JSON_BODY_BYTES {
                    return Err(CliError::Usage(format!(
                        "request JSON body exceeds {MAX_JSON_BODY_BYTES} bytes"
                    )));
                }
                Some(bytes)
            }
            None => None,
        };
        let content_type = if body_bytes.is_some() {
            Some("application/json")
        } else {
            None
        };
        let response = internal_http::request_unix(
            &self.socket,
            method,
            path,
            body_bytes.as_deref(),
            content_type,
            self.timeout,
            self.max_response_bytes,
        )
        .map_err(|error| self.transport_error(error))?;
        if !(200..=299).contains(&response.status) {
            return Err(api_error(response.status, &response.body));
        }
        serde_json::from_slice(&response.body).map_err(|_| {
            CliError::Runtime(format!(
                "supervisor returned an invalid JSON response (HTTP {})",
                response.status
            ))
        })
    }

    pub(crate) fn get(&self, path: &str) -> Result<Value, CliError> {
        self.request("GET", path, None)
    }

    pub(crate) fn post(&self, path: &str, body: Option<&Value>) -> Result<Value, CliError> {
        self.request("POST", path, body)
    }

    pub(crate) fn patch(&self, path: &str, body: &Value) -> Result<Value, CliError> {
        self.request("PATCH", path, Some(body))
    }

    pub(crate) fn delete(&self, path: &str) -> Result<Value, CliError> {
        self.request("DELETE", path, None)
    }
}

// ---------------------------------------------------------------------------
// Command execution and output
// ---------------------------------------------------------------------------

pub(crate) fn run_admin(args: &[String]) -> Result<(), CliError> {
    let invocation = parse_admin_args(args)?;
    let socket = resolve_socket(&invocation.common)?;
    let client = SupervisorClient::new(socket);
    execute(&client, invocation)
}

fn session_path(target: &str) -> String {
    format!("{API_BASE}/sessions/{}", encode_path_segment(target))
}

fn create_body(args: &CreateArgs) -> Value {
    let mut map = Map::new();
    map.insert("id".to_owned(), Value::String(args.id.clone()));
    map.insert("auto_start".to_owned(), Value::Bool(args.auto_start));
    if let Some(slug) = &args.slug {
        map.insert("slug".to_owned(), Value::String(slug.clone()));
    }
    if let Some(display_name) = &args.display_name {
        map.insert(
            "display_name".to_owned(),
            Value::String(display_name.clone()),
        );
    }
    if let Some(tags) = &args.meeting_tags {
        map.insert(
            "meeting_tags".to_owned(),
            Value::Array(tags.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(config) = &args.config {
        map.insert("config".to_owned(), config.clone());
    }
    Value::Object(map)
}

fn edit_body(args: &EditArgs) -> Value {
    let mut map = Map::new();
    if let Some(display) = &args.display_name {
        map.insert(
            "display_name".to_owned(),
            match display {
                Some(name) => Value::String(name.clone()),
                None => Value::Null,
            },
        );
    }
    if let Some(settings) = &args.settings {
        map.insert("settings".to_owned(), settings.clone());
    }
    if let Some(lineage_views) = &args.lineage_views {
        map.insert("lineage_views".to_owned(), lineage_views.clone());
    }
    Value::Object(map)
}

fn execute(client: &SupervisorClient, invocation: AdminInvocation) -> Result<(), CliError> {
    let AdminInvocation { common, command } = invocation;
    let json = common.json;
    match command {
        AdminCommand::List { include_trashed } => {
            let flag = if include_trashed { "true" } else { "false" };
            let response = client.get(&format!("{API_BASE}/sessions?include_trashed={flag}"))?;
            if json {
                print_json(&response)?;
            } else {
                print_session_list(&response)?;
            }
        }
        AdminCommand::Show { target } => {
            let response = client.get(&session_path(&target))?;
            if json {
                print_json(&response)?;
            } else {
                let record = require_object(&response, "show")?;
                print_record_details(record);
            }
        }
        AdminCommand::Status { target } => {
            let response = client.get(&format!("{}/status", session_path(&target)))?;
            if json {
                print_json(&response)?;
            } else {
                print_status(&response)?;
            }
        }
        AdminCommand::Logs { target, limit } => {
            let mut path = format!("{}/logs", session_path(&target));
            if let Some(limit) = limit {
                path.push_str(&format!("?limit={limit}"));
            }
            let response = client.get(&path)?;
            if json {
                print_json(&response)?;
            } else {
                print_logs(&response)?;
            }
        }
        AdminCommand::Create(args) => {
            let body = create_body(&args);
            let response = client.post(&format!("{API_BASE}/sessions"), Some(&body))?;
            if json {
                print_json(&response)?;
            } else {
                print_create(&response)?;
            }
        }
        AdminCommand::Edit(args) => {
            let body = edit_body(&args);
            let response = client.patch(&session_path(&args.target), &body)?;
            if json {
                print_json(&response)?;
            } else {
                print_edit(&response)?;
            }
        }
        AdminCommand::ResetCredential { target } => {
            let response =
                client.post(&format!("{}/reset-credential", session_path(&target)), None)?;
            if json {
                print_json(&response)?;
            } else {
                print_reset(&response)?;
            }
        }
        AdminCommand::Lifecycle { action, target } => {
            let response = client.post(
                &format!("{}/{}", session_path(&target), action.endpoint()),
                None,
            )?;
            if json {
                print_json(&response)?;
            } else {
                let record = require_object(&response, action.endpoint())?;
                println!(
                    "{} session: {}",
                    action.past_tense(),
                    session_summary_line(record)
                );
                print_last_error(record);
            }
        }
        AdminCommand::Delete { target } => {
            let response = client.delete(&session_path(&target))?;
            if json {
                print_json(&response)?;
            } else {
                print_delete(&response)?;
            }
        }
        AdminCommand::Purge {
            target,
            confirmation,
        } => {
            let body = serde_json::json!({ "confirmation": confirmation });
            let response = client.post(&format!("{}/purge", session_path(&target)), Some(&body))?;
            if json {
                print_json(&response)?;
            } else {
                print_purge(&response)?;
            }
        }
        AdminCommand::Trigger { action, target } => {
            let response = client.post(
                &format!("{}/{}", session_path(&target), action.endpoint()),
                None,
            )?;
            if json {
                print_json(&response)?;
            } else {
                print_trigger(&response, action)?;
            }
        }
        AdminCommand::Share { target } => {
            let response = client.get(&session_path(&target))?;
            if json {
                print_json(&response)?;
            } else {
                let slug = required_text(&response, "slug", "share")?;
                println!(
                    "id={} slug={} share=/{}/",
                    scalar_field(&response, "id"),
                    bounded_single_line(slug, 64),
                    bounded_single_line(slug, 64)
                );
            }
        }
        AdminCommand::Mail(command) => crate::mail_cli::execute_mail(client, json, command)?,
    }
    Ok(())
}

pub(crate) fn print_json(value: &Value) -> Result<(), CliError> {
    let text = serde_json::to_string_pretty(value).map_err(|error| {
        CliError::Runtime(format!(
            "failed to format response JSON: {}",
            bounded_single_line(&error.to_string(), 128)
        ))
    })?;
    println!("{text}");
    Ok(())
}

pub(crate) fn require_object<'a>(value: &'a Value, context: &str) -> Result<&'a Value, CliError> {
    if value.is_object() {
        Ok(value)
    } else {
        Err(CliError::Runtime(format!(
            "supervisor response for {context} was not a JSON object"
        )))
    }
}

fn required_session<'a>(response: &'a Value, context: &str) -> Result<&'a Value, CliError> {
    response
        .get("session")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            CliError::Runtime(format!(
                "supervisor response for {context} did not include a session object"
            ))
        })
}

pub(crate) fn required_text<'a>(
    value: &'a Value,
    key: &str,
    context: &str,
) -> Result<&'a str, CliError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            CliError::Runtime(format!("supervisor response for {context} missing `{key}`"))
        })
}

pub(crate) fn text_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub(crate) fn bool_field(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

pub(crate) fn scalar_field(value: &Value, key: &str) -> String {
    match value.get(key) {
        None | Some(Value::Null) => "-".to_owned(),
        Some(Value::String(text)) => bounded_single_line(text, 256),
        Some(other) => bounded_single_line(&other.to_string(), 256),
    }
}

fn display_name_text(session: &Value) -> String {
    match text_field(session, "display_name") {
        Some(name) => format!("{:?}", bounded_single_line(name, 200)),
        None => "-".to_owned(),
    }
}

fn session_summary_line(session: &Value) -> String {
    let id = bounded_single_line(text_field(session, "id").unwrap_or("-"), 64);
    let slug = bounded_single_line(text_field(session, "slug").unwrap_or("-"), 64);
    let state = bounded_single_line(text_field(session, "state").unwrap_or("-"), 32);
    let desired = bounded_single_line(text_field(session, "desired_state").unwrap_or("-"), 32);
    let trashed = bool_field(session, "trashed").unwrap_or(state == "trashed");
    let share = if slug == "-" {
        "-".to_owned()
    } else {
        format!("/{slug}/")
    };
    format!(
        "id={id} slug={slug} display={} state={state} desired={desired} trashed={trashed} share={share}",
        display_name_text(session)
    )
}

fn print_last_error(record: &Value) {
    if let Some(error) = text_field(record, "last_error").filter(|text| !text.is_empty()) {
        println!("last_error: {}", bounded_single_line(error, 512));
    }
}

fn print_record_details(record: &Value) {
    println!("{}", session_summary_line(record));
    println!(
        "folder={} socket={} pid={} restart_count={} created_at={} updated_at={}",
        scalar_field(record, "folder_path"),
        scalar_field(record, "socket_path"),
        scalar_field(record, "pid"),
        scalar_field(record, "restart_count"),
        scalar_field(record, "created_at"),
        scalar_field(record, "updated_at")
    );
    print_last_error(record);
}

fn print_session_list(response: &Value) -> Result<(), CliError> {
    let sessions = response
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CliError::Runtime("supervisor list response missing `sessions` array".to_owned())
        })?;
    println!("{} session(s)", sessions.len());
    for session in sessions {
        println!("{}", session_summary_line(session));
    }
    Ok(())
}

fn print_status(response: &Value) -> Result<(), CliError> {
    let session = required_session(response, "status")?;
    println!("{}", session_summary_line(session));
    println!(
        "routable={} credential_configured={} finalized={}",
        bool_field(response, "routable").unwrap_or(false),
        bool_field(response, "credential_configured").unwrap_or(false),
        bool_field(response, "finalized").unwrap_or(false)
    );
    let health = response.get("health");
    let health_ok = health
        .and_then(|value| bool_field(value, "ok"))
        .unwrap_or(false);
    let detail = health
        .and_then(|value| text_field(value, "detail"))
        .map(|text| bounded_single_line(text, 256))
        .unwrap_or_else(|| "-".to_owned());
    println!("health: ok={health_ok} detail={detail}");
    if let Some(reasons) = health
        .and_then(|value| value.get("degraded_reasons"))
        .and_then(Value::as_array)
    {
        for reason in reasons {
            if let Some(reason) = reason.as_str() {
                println!("degraded: {}", bounded_single_line(reason, 256));
            }
        }
    }
    println!(
        "counts: {}",
        response
            .get("counts")
            .map(|counts| bounded_single_line(&counts.to_string(), 512))
            .unwrap_or_else(|| "-".to_owned())
    );
    println!("export_path: {}", scalar_field(response, "export_path"));
    println!("finalized_at: {}", scalar_field(response, "finalized_at"));
    Ok(())
}

fn print_logs(response: &Value) -> Result<(), CliError> {
    let tail = text_field(response, "tail")
        .ok_or_else(|| CliError::Runtime("supervisor logs response missing `tail`".to_owned()))?;
    println!(
        "session={} slug={} limit={} truncated={}",
        scalar_field(response, "session_id"),
        scalar_field(response, "slug"),
        scalar_field(response, "limit"),
        bool_field(response, "truncated").unwrap_or(false)
    );
    if !tail.is_empty() {
        print!("{tail}");
        if !tail.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

fn print_create(response: &Value) -> Result<(), CliError> {
    let session = required_session(response, "create")?;
    let password = required_text(response, "password", "create")?;
    let share_path = required_text(response, "share_path", "create")?;
    let share_url = text_field(response, "share_url").filter(|url| !url.is_empty());
    println!("created session: {}", session_summary_line(session));
    println!("share path: {}", bounded_single_line(share_path, 256));
    if let Some(url) = share_url {
        println!("share url: {}", bounded_single_line(url, 512));
    }
    println!(
        "started: {}",
        bool_field(response, "started").unwrap_or(false)
    );
    if let Some(error) = text_field(response, "start_error").filter(|text| !text.is_empty()) {
        println!("warning: start failed: {}", bounded_single_line(error, 512));
    }
    println!("one-time password (shown once, save it now): {password}");
    Ok(())
}

fn print_edit(response: &Value) -> Result<(), CliError> {
    let session = required_session(response, "edit")?;
    println!("edited session: {}", session_summary_line(session));
    println!(
        "restarted: {}",
        bool_field(response, "restarted").unwrap_or(false)
    );
    if let Some(error) = text_field(response, "restart_error").filter(|text| !text.is_empty()) {
        println!(
            "warning: restart failed: {}",
            bounded_single_line(error, 512)
        );
    }
    Ok(())
}

fn print_reset(response: &Value) -> Result<(), CliError> {
    let session = required_session(response, "reset-credential")?;
    let password = required_text(response, "password", "reset-credential")?;
    let share_path = required_text(response, "share_path", "reset-credential")?;
    let share_url = text_field(response, "share_url").filter(|url| !url.is_empty());
    println!("reset credential: {}", session_summary_line(session));
    println!("warning: the old password is now invalid");
    println!("share path: {}", bounded_single_line(share_path, 256));
    if let Some(url) = share_url {
        println!("share url: {}", bounded_single_line(url, 512));
    }
    println!(
        "restarted: {}",
        bool_field(response, "restarted").unwrap_or(false)
    );
    if let Some(error) = text_field(response, "restart_error").filter(|text| !text.is_empty()) {
        println!(
            "warning: restart failed: {}",
            bounded_single_line(error, 512)
        );
    }
    println!("one-time password (shown once, save it now): {password}");
    Ok(())
}

fn print_delete(response: &Value) -> Result<(), CliError> {
    let session = required_session(response, "delete")?;
    println!("trashed session: {}", session_summary_line(session));
    println!("trash path: {}", scalar_field(response, "trash_path"));
    println!("original path: {}", scalar_field(response, "original_path"));
    println!("trashed at: {}", scalar_field(response, "trashed_at"));
    Ok(())
}

fn print_purge(response: &Value) -> Result<(), CliError> {
    println!(
        "purged session {} slug={} at {}",
        scalar_field(response, "session_id"),
        scalar_field(response, "slug"),
        scalar_field(response, "purged_at")
    );
    println!(
        "folder_removed={} trash_path={}",
        bool_field(response, "folder_removed").unwrap_or(false),
        scalar_field(response, "trash_path")
    );
    if let Some(counts) = response.get("counts").filter(|value| value.is_object()) {
        println!(
            "removed: files={} directories={} symlinks={}",
            scalar_field(counts, "files"),
            scalar_field(counts, "directories"),
            scalar_field(counts, "symlinks")
        );
    }
    if let Some(warnings) = response.get("warnings").and_then(Value::as_array) {
        for warning in warnings {
            if let Some(text) = warning.as_str() {
                println!("warning: {}", bounded_single_line(text, 512));
            }
        }
    }
    Ok(())
}

fn print_trigger(response: &Value, action: TriggerAction) -> Result<(), CliError> {
    let operation = text_field(response, "operation").unwrap_or_else(|| action.endpoint());
    println!(
        "triggered {} for session {} slug={}",
        bounded_single_line(operation, 64),
        scalar_field(response, "session_id"),
        scalar_field(response, "slug")
    );
    let result = response.get("result").unwrap_or(&Value::Null);
    let rendered = serde_json::to_string(result).map_err(|error| {
        CliError::Runtime(format!(
            "failed to render operation result: {}",
            bounded_single_line(&error.to_string(), 128)
        ))
    })?;
    println!("result: {rendered}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn admin_invocation_detection_preserves_session_entry() {
        assert!(is_admin_invocation(&args(&["list"])));
        assert!(is_admin_invocation(&args(&["-c", "sup.toml", "list"])));
        assert!(is_admin_invocation(&args(&[
            "--socket=/tmp/sup.sock",
            "create",
            "SA3-130"
        ])));
        assert!(is_admin_invocation(&args(&["--json", "status", "sa3-130"])));
        assert!(is_admin_invocation(&args(&["help"])));

        assert!(!is_admin_invocation(&args(&[
            "--session",
            "SA3#900",
            "--config",
            "session.toml"
        ])));
        assert!(!is_admin_invocation(&args(&[
            "-c",
            "session.toml",
            "--session",
            "SA3#900"
        ])));
        assert!(!is_admin_invocation(&args(&["--session=SA3#900"])));
        assert!(!is_admin_invocation(&args(&[
            "--session",
            "SA3#900",
            "list"
        ])));
        assert!(!is_admin_invocation(&args(&["--help"])));
        assert!(!is_admin_invocation(&args(&["bogus"])));
        assert!(!is_admin_invocation(&args(&[])));
    }

    #[test]
    fn parses_global_flags_before_and_after_commands() {
        let invocation = parse_admin_args(&args(&[
            "-c",
            "sup.toml",
            "list",
            "--include-trashed",
            "--json",
        ]))
        .unwrap();
        assert_eq!(
            invocation,
            AdminInvocation {
                common: AdminCommon {
                    config: Some(PathBuf::from("sup.toml")),
                    socket: None,
                    json: true,
                },
                command: AdminCommand::List {
                    include_trashed: true
                },
            }
        );

        let invocation = parse_admin_args(&args(&[
            "show",
            "SA3#900",
            "--socket=/tmp/sup.sock",
            "--json",
        ]))
        .unwrap();
        assert_eq!(
            invocation.common.socket,
            Some(PathBuf::from("/tmp/sup.sock"))
        );
        assert!(invocation.common.json);
        assert_eq!(
            invocation.command,
            AdminCommand::Show {
                target: "SA3#900".to_owned()
            }
        );
    }

    #[test]
    fn parses_all_admin_commands() {
        assert_eq!(
            parse_admin_args(&args(&["status", "sa3-130"]))
                .unwrap()
                .command,
            AdminCommand::Status {
                target: "sa3-130".to_owned()
            }
        );
        assert_eq!(
            parse_admin_args(&args(&["logs", "sa3-130", "--limit=100"]))
                .unwrap()
                .command,
            AdminCommand::Logs {
                target: "sa3-130".to_owned(),
                limit: Some(100),
            }
        );
        assert_eq!(
            parse_admin_args(&args(&["logs", "sa3-130"]))
                .unwrap()
                .command,
            AdminCommand::Logs {
                target: "sa3-130".to_owned(),
                limit: None,
            }
        );
        assert_eq!(
            parse_admin_args(&args(&[
                "create",
                "SA3-130",
                "--slug",
                "sa3-130",
                "--display-name",
                "SA3 #130",
                "--tags",
                "SA3, SA3#130 SA3",
                "--config-json",
                r#"{"meeting":{"title":"Synthetic"}}"#,
                "--auto-start",
            ]))
            .unwrap()
            .command,
            AdminCommand::Create(CreateArgs {
                id: "SA3-130".to_owned(),
                slug: Some("sa3-130".to_owned()),
                display_name: Some("SA3 #130".to_owned()),
                meeting_tags: Some(vec!["SA3".to_owned(), "SA3#130".to_owned()]),
                config: Some(serde_json::json!({"meeting":{"title":"Synthetic"}})),
                auto_start: true,
            })
        );
        assert_eq!(
            parse_admin_args(&args(&["edit", "sa3-130", "--display-name", "Renamed"]))
                .unwrap()
                .command,
            AdminCommand::Edit(EditArgs {
                target: "sa3-130".to_owned(),
                display_name: Some(Some("Renamed".to_owned())),
                settings: None,
                lineage_views: None,
            })
        );
        assert_eq!(
            parse_admin_args(&args(&[
                "edit",
                "sa3-130",
                "--clear-display-name",
                "--settings-json",
                r#"{"poll_seconds":60}"#,
            ]))
            .unwrap()
            .command,
            AdminCommand::Edit(EditArgs {
                target: "sa3-130".to_owned(),
                display_name: Some(None),
                settings: Some(serde_json::json!({"poll_seconds": 60})),
                lineage_views: None,
            })
        );
        assert_eq!(
            parse_admin_args(&args(&[
                "edit",
                "sa3-130",
                "--lineage-views-json",
                r#"{"views":[]}"#
            ]))
            .unwrap()
            .command,
            AdminCommand::Edit(EditArgs {
                target: "sa3-130".to_owned(),
                display_name: None,
                settings: None,
                lineage_views: Some(serde_json::json!({"views": []})),
            })
        );
        assert_eq!(
            parse_admin_args(&args(&["reset-credential", "sa3-130"]))
                .unwrap()
                .command,
            AdminCommand::ResetCredential {
                target: "sa3-130".to_owned()
            }
        );
        for (name, action) in [
            ("start", LifecycleAction::Start),
            ("stop", LifecycleAction::Stop),
            ("restart", LifecycleAction::Restart),
            ("retry", LifecycleAction::Retry),
        ] {
            assert_eq!(
                parse_admin_args(&args(&[name, "sa3-130"])).unwrap().command,
                AdminCommand::Lifecycle {
                    action,
                    target: "sa3-130".to_owned(),
                }
            );
        }
        assert_eq!(
            parse_admin_args(&args(&["delete", "sa3-130"]))
                .unwrap()
                .command,
            AdminCommand::Delete {
                target: "sa3-130".to_owned()
            }
        );
        assert_eq!(
            parse_admin_args(&args(&["purge", "sa3-130", "--confirm", "sa3-130"]))
                .unwrap()
                .command,
            AdminCommand::Purge {
                target: "sa3-130".to_owned(),
                confirmation: "sa3-130".to_owned(),
            }
        );
        for (name, action) in [
            ("sync", TriggerAction::Sync),
            ("finalize", TriggerAction::Finalize),
            ("fetch", TriggerAction::Fetch),
            ("export", TriggerAction::Export),
        ] {
            assert_eq!(
                parse_admin_args(&args(&[name, "sa3-130"])).unwrap().command,
                AdminCommand::Trigger {
                    action,
                    target: "sa3-130".to_owned(),
                }
            );
        }
        assert_eq!(
            parse_admin_args(&args(&["share", "sa3-130"]))
                .unwrap()
                .command,
            AdminCommand::Share {
                target: "sa3-130".to_owned()
            }
        );
        assert!(matches!(
            parse_admin_args(&args(&["help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_admin_args(&args(&["list", "--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(
            parse_admin_args(&args(&["--help"])),
            Err(CliError::Help)
        ));
    }

    #[test]
    fn parses_json_arguments_from_files() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("meeting.json");
        fs::write(&config_path, r#"{"meeting":{"title":"From file"}}"#).unwrap();
        let invocation = parse_admin_args(&args(&[
            "create",
            "SA3-130",
            "--config-json",
            &format!("@{}", config_path.display()),
        ]))
        .unwrap();
        let AdminCommand::Create(create) = invocation.command else {
            panic!("expected create");
        };
        assert_eq!(
            create.config,
            Some(serde_json::json!({"meeting":{"title":"From file"}}))
        );

        let settings_path = dir.path().join("settings.json");
        fs::write(&settings_path, r#"{"theme":"dark"}"#).unwrap();
        let invocation = parse_admin_args(&args(&[
            "edit",
            "sa3-130",
            "--settings-json",
            &format!("@{}", settings_path.display()),
        ]))
        .unwrap();
        let AdminCommand::Edit(edit) = invocation.command else {
            panic!("expected edit");
        };
        assert_eq!(edit.settings, Some(serde_json::json!({"theme": "dark"})));
    }

    #[test]
    fn rejects_invalid_admin_arguments() {
        for bad in [
            vec![],
            vec!["bogus"],
            vec!["--unknown"],
            vec!["list", "extra"],
            vec!["list", "--bogus"],
            vec!["show"],
            vec!["show", ""],
            vec!["show", "a/b"],
            vec!["show", ".."],
            vec!["show", "../x"],
            vec!["show", "a\\b"],
            vec!["show", "a\nb"],
            vec!["show", "a", "b"],
            vec!["show", &"a".repeat(257)],
            vec!["logs"],
            vec!["logs", "x", "--limit"],
            vec!["logs", "x", "--limit", "0"],
            vec!["logs", "x", "--limit", "8193"],
            vec!["logs", "x", "--limit", "abc"],
            vec!["logs", "x", "--limit", "-1"],
            vec!["create"],
            vec!["create", "SA3-130", "extra"],
            vec!["create", "SA3-130", "--slug", "a", "--slug", "b"],
            vec!["create", "SA3-130", "--tags", " , "],
            vec!["create", "SA3-130", "--config-json", "{bad"],
            vec!["create", "SA3-130", "--config-json", "[]"],
            vec![
                "create",
                "SA3-130",
                "--config-json",
                "@/nonexistent/file.json",
            ],
            vec!["create", "SA3-130", "--config-json", "@"],
            vec!["edit"],
            vec!["edit", "x"],
            vec!["edit", "x", "--display-name", "a", "--clear-display-name"],
            vec![
                "edit",
                "x",
                "--settings-json",
                "{}",
                "--lineage-views-json",
                "{}",
            ],
            vec!["edit", "x", "--settings-json", "[]"],
            vec!["edit", "x", "--lineage-views-json", "{bad"],
            vec!["purge"],
            vec!["purge", "x"],
            vec!["purge", "x", "--confirm", ""],
            vec!["purge", "x", "--confirm"],
            vec!["purge", "x", "--confirm", "x", "--confirm", "y"],
            vec!["-c", "a.toml", "-c", "b.toml", "list"],
            vec![
                "show",
                "x",
                "--socket",
                "/tmp/a.sock",
                "--socket",
                "/tmp/b.sock",
            ],
            vec!["--session", "SA3#900"],
        ] {
            assert!(
                matches!(parse_admin_args(&args(&bad)), Err(CliError::Usage(_))),
                "expected usage error for {bad:?}"
            );
        }
    }

    #[test]
    fn validates_and_encodes_path_segments() {
        assert_eq!(encode_path_segment("SA3#900"), "SA3%23900");
        assert_eq!(encode_path_segment("sa3-130"), "sa3-130");
        assert_eq!(encode_path_segment("a b"), "a%20b");
        assert_eq!(validate_target("SA3#900").unwrap(), "SA3#900");
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "a\nb"] {
            assert!(
                matches!(validate_target(bad), Err(CliError::Usage(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn socket_validation_requires_absolute_clean_paths() {
        assert!(validate_socket_path(Path::new("/tmp/sup.sock")).is_ok());
        for bad in ["", "relative.sock", "/tmp/../sup.sock", "/tmp/./sup.sock"] {
            assert!(
                matches!(
                    validate_socket_path(Path::new(bad)),
                    Err(CliError::Usage(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn api_errors_are_bounded_and_do_not_dump_raw_bodies() {
        let long_message = format!("line one\nline two {}", "x".repeat(900));
        let body = serde_json::to_vec(&serde_json::json!({
            "error": "not_found",
            "message": long_message,
            "password": "leaked-secret",
        }))
        .unwrap();
        let CliError::Runtime(message) = api_error(404, &body) else {
            panic!("expected runtime error");
        };
        assert!(message.contains("HTTP 404"), "{message}");
        assert!(message.contains("not_found"), "{message}");
        assert!(!message.contains('\n'), "{message}");
        assert!(!message.contains("leaked-secret"), "{message}");
        assert!(
            message.len() < 600,
            "unexpectedly long error: {}",
            message.len()
        );

        let CliError::Runtime(message) = api_error(502, b"raw upstream secret body") else {
            panic!("expected runtime error");
        };
        assert!(message.contains("HTTP 502"), "{message}");
        assert!(!message.contains("raw upstream"), "{message}");
    }

    #[test]
    fn client_maps_error_status_and_times_out_without_reading_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("supervisor.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let body = br#"{"error":"conflict","message":"session is already trashed"}"#;
            let response = format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                String::from_utf8_lossy(body)
            );
            use std::io::Write;
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        });
        let client = SupervisorClient::new(socket.clone());
        match client.get("/internal/v1/meetings/status") {
            Err(CliError::Runtime(message)) => {
                assert!(message.contains("HTTP 409"), "{message}");
                assert!(message.contains("conflict"), "{message}");
                assert!(message.contains("already trashed"), "{message}");
            }
            other => panic!("expected runtime error, got {other:?}"),
        }
        server.join().unwrap();

        let timeout_socket = dir.path().join("slow.sock");
        let listener = UnixListener::bind(&timeout_socket).unwrap();
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(250));
        });
        let mut client = SupervisorClient::new(timeout_socket);
        client.timeout = Duration::from_millis(50);
        match client.get("/internal/v1/meetings/status") {
            Err(CliError::Runtime(message)) => {
                assert!(message.contains("timed out"), "{message}");
            }
            other => panic!("expected timeout runtime error, got {other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn create_and_edit_bodies_match_supervisor_request_shapes() {
        let create = CreateArgs {
            id: "SA3-130".to_owned(),
            slug: Some("sa3-130".to_owned()),
            display_name: Some("SA3 #130".to_owned()),
            meeting_tags: Some(vec!["SA3".to_owned()]),
            config: Some(serde_json::json!({"meeting":{"title":"x"}})),
            auto_start: true,
        };
        assert_eq!(
            create_body(&create),
            serde_json::json!({
                "id": "SA3-130",
                "slug": "sa3-130",
                "display_name": "SA3 #130",
                "meeting_tags": ["SA3"],
                "config": {"meeting": {"title": "x"}},
                "auto_start": true,
            })
        );
        assert_eq!(
            edit_body(&EditArgs {
                target: "sa3-130".to_owned(),
                display_name: Some(None),
                settings: Some(serde_json::json!({"theme":"dark"})),
                lineage_views: None,
            }),
            serde_json::json!({"display_name": null, "settings": {"theme": "dark"}})
        );
    }
}
