//! `glue meeting mail ...` supervisor shared-mail admin CLI (S7-24).
//!
//! Every command calls the meetings-supervisor internal shared-mail HTTP API
//! under `/internal/v1/meetings/mail` over the supervisor's internal Unix
//! socket. The CLI never opens the central mail database, writes state
//! directly or prints raw MIME/body bytes.
//!
//! Output is concise labelled text by default or pretty-printed response JSON
//! with `--json`. Usage errors exit 2; supervisor, config and connection
//! errors exit 1.

use std::path::Path;

use chrono::DateTime;
use serde_json::{json, Map, Value};

use crate::meeting_cli::{
    apply_global, bool_field, bounded_single_line, encode_path_segment, match_option, option_value,
    print_json, require_object, required_text, scalar_field, set_once, text_field, AdminCommon,
    ArgCursor, SupervisorClient,
};
use crate::CliError;

/// Internal supervisor shared-mail API prefix.
const MAIL_API_BASE: &str = "/internal/v1/meetings/mail";
/// Maximum accepted source name length (matches the domain/API limit).
const MAX_SOURCE_NAME_LEN: usize = 64;
/// Maximum accepted source path length (matches the domain/API limit).
const MAX_SOURCE_PATH_LEN: usize = 4096;
/// Maximum accepted list page size (matches the API).
const MAX_LIST_LIMIT: usize = 500;
/// Maximum accepted meeting tag length (matches the API).
const MAX_TAG_LEN: usize = 256;
/// Maximum accepted parse-status filter length.
const MAX_PARSE_STATUS_LEN: usize = 64;
/// Maximum accepted message-id filter length.
const MAX_MESSAGE_ID_LEN: usize = 512;
/// Maximum digest entries printed per human verification list.
const MAX_PRINTED_DIGESTS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerAction {
    Start,
    Stop,
}

impl WorkerAction {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MailCommand {
    Health,
    SourcesList,
    SourcesShow {
        name: String,
    },
    SourcesAdd {
        name: String,
        kind: String,
        path: String,
        enabled: bool,
    },
    SourcesEdit {
        name: String,
        kind: Option<String>,
        path: Option<String>,
        enabled: Option<bool>,
    },
    SourcesDelete {
        name: String,
    },
    Reload,
    Scan {
        source: Option<String>,
    },
    Files {
        source: String,
        limit: Option<usize>,
    },
    Messages {
        after_seq: Option<i64>,
        limit: Option<usize>,
        source: Option<String>,
        tag: Option<String>,
        parse_status: Option<String>,
        message_id: Option<String>,
    },
    Show {
        seq: i64,
    },
    Occurrences {
        tag: String,
        after: Option<i64>,
        limit: Option<usize>,
        first_only: bool,
        source: Option<String>,
    },
    Verify,
    Prune {
        cutoff: String,
        dry_run: bool,
    },
    PruneOrphans {
        dry_run: bool,
    },
    Worker {
        action: WorkerAction,
    },
}

// ---------------------------------------------------------------------------
// Local validation
// ---------------------------------------------------------------------------

fn usage_text(raw: &str, max_bytes: usize) -> String {
    bounded_single_line(raw, max_bytes)
}

fn validate_source_name(raw: &str) -> Result<String, CliError> {
    if raw.is_empty() {
        return Err(CliError::Usage(
            "mail source name must not be empty".to_owned(),
        ));
    }
    if raw.len() > MAX_SOURCE_NAME_LEN {
        return Err(CliError::Usage(format!(
            "mail source name must be at most {MAX_SOURCE_NAME_LEN} bytes"
        )));
    }
    if raw.eq_ignore_ascii_case("all") || raw == "." || raw == ".." {
        return Err(CliError::Usage(format!(
            "mail source name `{}` is reserved",
            usage_text(raw, 64)
        )));
    }
    if !raw
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Err(CliError::Usage(format!(
            "mail source name `{}` must match [A-Za-z0-9_.-]",
            usage_text(raw, 64)
        )));
    }
    Ok(raw.to_owned())
}

fn parse_source_kind(raw: &str) -> Result<String, CliError> {
    let kind = raw.trim().to_ascii_lowercase();
    match kind.as_str() {
        "mbox" | "eml" | "thunderbird" => Ok(kind),
        _ => Err(CliError::Usage(format!(
            "`--kind` must be one of: mbox, eml, thunderbird (got `{}`)",
            usage_text(raw, 64)
        ))),
    }
}

fn validate_source_path(raw: &str, flag: &str) -> Result<String, CliError> {
    if raw.trim().is_empty() {
        return Err(CliError::Usage(format!("`{flag}` must not be empty")));
    }
    if raw.len() > MAX_SOURCE_PATH_LEN {
        return Err(CliError::Usage(format!(
            "`{flag}` must be at most {MAX_SOURCE_PATH_LEN} bytes"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(CliError::Usage(format!(
            "`{flag}` must not contain control characters"
        )));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(CliError::Usage(format!(
            "`{flag}` must be an absolute path"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(CliError::Usage(format!(
            "`{flag}` must not contain `..` traversal components"
        )));
    }
    Ok(raw.to_owned())
}

fn validate_filter_text(raw: &str, flag: &str, max_bytes: usize) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::Usage(format!("`{flag}` must not be empty")));
    }
    if trimmed.len() > max_bytes {
        return Err(CliError::Usage(format!(
            "`{flag}` must be at most {max_bytes} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CliError::Usage(format!(
            "`{flag}` must not contain control characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn parse_limit(raw: &str) -> Result<usize, CliError> {
    let value = raw.trim().parse::<usize>().map_err(|_| {
        CliError::Usage(format!(
            "`--limit` must be an integer between 1 and {MAX_LIST_LIMIT}"
        ))
    })?;
    if value == 0 || value > MAX_LIST_LIMIT {
        return Err(CliError::Usage(format!(
            "`--limit` must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    Ok(value)
}

fn parse_seq(raw: &str, flag: &str, allow_zero: bool) -> Result<i64, CliError> {
    let value = raw.trim().parse::<i64>().map_err(|_| {
        CliError::Usage(format!(
            "`{flag}` must be a {}integer",
            if allow_zero {
                "non-negative "
            } else {
                "positive "
            }
        ))
    })?;
    if allow_zero {
        if value < 0 {
            return Err(CliError::Usage(format!(
                "`{flag}` must be a non-negative integer"
            )));
        }
    } else if value <= 0 {
        return Err(CliError::Usage(format!(
            "`{flag}` must be a positive integer"
        )));
    }
    Ok(value)
}

fn parse_cutoff(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.chars().any(char::is_control) {
        return Err(CliError::Usage(
            "`--cutoff` must be an RFC 3339 timestamp".to_owned(),
        ));
    }
    if DateTime::parse_from_rfc3339(trimmed).is_err() {
        return Err(CliError::Usage(
            "`--cutoff` must be an RFC 3339 timestamp".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

/// Parses arguments after `glue meeting mail` (the outer cursor still holds
/// the remaining command-line tokens).
pub(crate) fn parse_mail_args(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    loop {
        let raw = cursor
            .next()
            .ok_or_else(|| CliError::Usage("missing `glue meeting mail` command".to_owned()))?;
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        return match raw.as_str() {
            "health" => parse_no_args(cursor, common, MailCommand::Health),
            "reload" => parse_no_args(cursor, common, MailCommand::Reload),
            "verify" => parse_no_args(cursor, common, MailCommand::Verify),
            "sources" => parse_sources(cursor, common),
            "scan" => parse_scan(cursor, common),
            "files" => parse_files(cursor, common),
            "messages" => parse_messages(cursor, common),
            "show" => parse_show(cursor, common),
            "occurrences" => parse_occurrences(cursor, common),
            "prune" => parse_prune(cursor, common),
            "prune-orphans" => parse_prune_orphans(cursor, common),
            "worker" => parse_worker(cursor, common),
            other => Err(CliError::Usage(format!(
                "unknown meeting mail command `{}`",
                usage_text(other, 64)
            ))),
        };
    }
}

fn parse_no_args(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
    command: MailCommand,
) -> Result<(AdminCommon, MailCommand), CliError> {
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
        return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
    }
    Ok((common, command))
}

fn parse_sources(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    loop {
        let raw = cursor
            .next()
            .ok_or_else(|| CliError::Usage("missing `sources` subcommand".to_owned()))?;
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        }
        return match raw.as_str() {
            "list" => parse_no_args(cursor, common, MailCommand::SourcesList),
            "show" => parse_source_target(cursor, common, "sources show", |name| {
                MailCommand::SourcesShow { name }
            }),
            "delete" => parse_source_target(cursor, common, "sources delete", |name| {
                MailCommand::SourcesDelete { name }
            }),
            "add" => parse_sources_add(cursor, common),
            "edit" => parse_sources_edit(cursor, common),
            other => Err(CliError::Usage(format!(
                "unknown meeting mail sources command `{}`",
                usage_text(other, 64)
            ))),
        };
    }
}

fn parse_source_target(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
    command: &str,
    build: impl FnOnce(String) -> MailCommand,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut name: Option<String> = None;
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
        if name.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
        name = Some(validate_source_name(&raw)?);
    }
    let name = name.ok_or_else(|| {
        CliError::Usage(format!(
            "missing `<name>` for `glue meeting mail {command}`"
        ))
    })?;
    Ok((common, build(name)))
}

fn parse_sources_add(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut name: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut path: Option<String> = None;
    let mut enabled = true;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--kind"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut kind, parse_source_kind(&value)?, "--kind")?;
        } else if let Some(inline) = match_option(&raw, &["--path"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut path, validate_source_path(&value, "--path")?, "--path")?;
        } else if raw == "--disabled" {
            enabled = false;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else if name.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        } else {
            name = Some(validate_source_name(&raw)?);
        }
    }
    let name = name.ok_or_else(|| {
        CliError::Usage("missing `<name>` for `glue meeting mail sources add`".to_owned())
    })?;
    let kind = kind.ok_or_else(|| {
        CliError::Usage(
            "missing `--kind <mbox|eml|thunderbird>` for `glue meeting mail sources add`"
                .to_owned(),
        )
    })?;
    let path = path.ok_or_else(|| {
        CliError::Usage("missing `--path <path>` for `glue meeting mail sources add`".to_owned())
    })?;
    Ok((
        common,
        MailCommand::SourcesAdd {
            name,
            kind,
            path,
            enabled,
        },
    ))
}

fn parse_sources_edit(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut name: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut path: Option<String> = None;
    let mut enable = false;
    let mut disable = false;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--kind"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut kind, parse_source_kind(&value)?, "--kind")?;
        } else if let Some(inline) = match_option(&raw, &["--path"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut path, validate_source_path(&value, "--path")?, "--path")?;
        } else if raw == "--enable" {
            enable = true;
        } else if raw == "--disable" {
            disable = true;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else if name.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        } else {
            name = Some(validate_source_name(&raw)?);
        }
    }
    let name = name.ok_or_else(|| {
        CliError::Usage("missing `<name>` for `glue meeting mail sources edit`".to_owned())
    })?;
    if enable && disable {
        return Err(CliError::Usage(
            "`--enable` and `--disable` conflict".to_owned(),
        ));
    }
    let enabled = if enable {
        Some(true)
    } else if disable {
        Some(false)
    } else {
        None
    };
    if kind.is_none() && path.is_none() && enabled.is_none() {
        return Err(CliError::Usage(
            "edit requires `--kind`, `--path`, `--enable` or `--disable`".to_owned(),
        ));
    }
    Ok((
        common,
        MailCommand::SourcesEdit {
            name,
            kind,
            path,
            enabled,
        },
    ))
}

fn parse_scan(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut source: Option<String> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--source"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut source, validate_source_name(&value)?, "--source")?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    Ok((common, MailCommand::Scan { source }))
}

fn parse_files(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut source: Option<String> = None;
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
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else if source.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        } else {
            source = Some(validate_source_name(&raw)?);
        }
    }
    let source = source.ok_or_else(|| {
        CliError::Usage("missing `<source>` for `glue meeting mail files`".to_owned())
    })?;
    Ok((common, MailCommand::Files { source, limit }))
}

fn parse_messages(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut after_seq: Option<i64> = None;
    let mut limit: Option<usize> = None;
    let mut source: Option<String> = None;
    let mut tag: Option<String> = None;
    let mut parse_status: Option<String> = None;
    let mut message_id: Option<String> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--after-seq"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(
                &mut after_seq,
                parse_seq(&value, "--after-seq", true)?,
                "--after-seq",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--limit"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut limit, parse_limit(&value)?, "--limit")?;
        } else if let Some(inline) = match_option(&raw, &["--source"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut source, validate_source_name(&value)?, "--source")?;
        } else if let Some(inline) = match_option(&raw, &["--tag"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(
                &mut tag,
                validate_filter_text(&value, "--tag", MAX_TAG_LEN)?,
                "--tag",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--parse-status"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(
                &mut parse_status,
                validate_filter_text(&value, "--parse-status", MAX_PARSE_STATUS_LEN)?,
                "--parse-status",
            )?;
        } else if let Some(inline) = match_option(&raw, &["--message-id"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(
                &mut message_id,
                validate_filter_text(&value, "--message-id", MAX_MESSAGE_ID_LEN)?,
                "--message-id",
            )?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    Ok((
        common,
        MailCommand::Messages {
            after_seq,
            limit,
            source,
            tag,
            parse_status,
            message_id,
        },
    ))
}

fn parse_show(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut seq: Option<i64> = None;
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
        if seq.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
        seq = Some(parse_seq(&raw, "<seq>", false)?);
    }
    let seq = seq.ok_or_else(|| {
        CliError::Usage("missing `<seq>` for `glue meeting mail show`".to_owned())
    })?;
    Ok((common, MailCommand::Show { seq }))
}

fn parse_occurrences(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut tag: Option<String> = None;
    let mut after: Option<i64> = None;
    let mut limit: Option<usize> = None;
    let mut first_only = false;
    let mut source: Option<String> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--after"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut after, parse_seq(&value, "--after", true)?, "--after")?;
        } else if let Some(inline) = match_option(&raw, &["--limit"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut limit, parse_limit(&value)?, "--limit")?;
        } else if raw == "--first-only" {
            first_only = true;
        } else if let Some(inline) = match_option(&raw, &["--source"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut source, validate_source_name(&value)?, "--source")?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else if tag.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        } else {
            tag = Some(validate_filter_text(&raw, "<tag>", MAX_TAG_LEN)?);
        }
    }
    let tag = tag.ok_or_else(|| {
        CliError::Usage("missing `<tag>` for `glue meeting mail occurrences`".to_owned())
    })?;
    Ok((
        common,
        MailCommand::Occurrences {
            tag,
            after,
            limit,
            first_only,
            source,
        },
    ))
}

fn parse_prune(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut cutoff: Option<String> = None;
    let mut dry_run = false;
    let mut confirm = false;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if let Some(inline) = match_option(&raw, &["--cutoff"]) {
            let value = option_value(cursor, inline, &raw)?;
            set_once(&mut cutoff, parse_cutoff(&value)?, "--cutoff")?;
        } else if raw == "--dry-run" {
            dry_run = true;
        } else if raw == "--confirm" {
            confirm = true;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let cutoff = cutoff.ok_or_else(|| {
        CliError::Usage("missing `--cutoff <RFC3339>` for `glue meeting mail prune`".to_owned())
    })?;
    if !confirm {
        return Err(CliError::Usage(
            "missing `--confirm` for `glue meeting mail prune` (explicit confirmation is required, even with `--dry-run`)"
                .to_owned(),
        ));
    }
    Ok((common, MailCommand::Prune { cutoff, dry_run }))
}

fn parse_prune_orphans(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut dry_run = false;
    let mut confirm = false;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if apply_global(cursor, &raw, &mut common)? {
            continue;
        }
        if raw == "--dry-run" {
            dry_run = true;
        } else if raw == "--confirm" {
            confirm = true;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    if !confirm {
        return Err(CliError::Usage(
            "missing `--confirm` for `glue meeting mail prune-orphans` (explicit confirmation is required, even with `--dry-run`)"
                .to_owned(),
        ));
    }
    Ok((common, MailCommand::PruneOrphans { dry_run }))
}

fn parse_worker(
    cursor: &mut ArgCursor,
    mut common: AdminCommon,
) -> Result<(AdminCommon, MailCommand), CliError> {
    let mut action: Option<WorkerAction> = None;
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
        if action.is_some() {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
        action = Some(match raw.as_str() {
            "start" => WorkerAction::Start,
            "stop" => WorkerAction::Stop,
            other => {
                return Err(CliError::Usage(format!(
                    "unknown meeting mail worker action `{}` (expected start or stop)",
                    usage_text(other, 64)
                )))
            }
        });
    }
    let action = action.ok_or_else(|| {
        CliError::Usage("missing `start` or `stop` for `glue meeting mail worker`".to_owned())
    })?;
    Ok((common, MailCommand::Worker { action }))
}

// ---------------------------------------------------------------------------
// Request construction and execution
// ---------------------------------------------------------------------------

fn source_path(name: &str) -> String {
    format!("{MAIL_API_BASE}/sources/{}", encode_path_segment(name))
}

fn append_query(path: &mut String, key: &str, value: &str) {
    let separator = if path.contains('?') { '&' } else { '?' };
    path.push(separator);
    path.push_str(key);
    path.push('=');
    path.push_str(&encode_path_segment(value));
}

fn source_edit_body(kind: &Option<String>, path: &Option<String>, enabled: Option<bool>) -> Value {
    let mut map = Map::new();
    if let Some(kind) = kind {
        map.insert("kind".to_owned(), Value::String(kind.clone()));
    }
    if let Some(path) = path {
        map.insert("path".to_owned(), Value::String(path.clone()));
    }
    if let Some(enabled) = enabled {
        map.insert("enabled".to_owned(), Value::Bool(enabled));
    }
    Value::Object(map)
}

pub(crate) fn execute_mail(
    client: &SupervisorClient,
    json_output: bool,
    command: MailCommand,
) -> Result<(), CliError> {
    match command {
        MailCommand::Health => {
            let response = client.get(&format!("{MAIL_API_BASE}/health"))?;
            emit(json_output, &response, print_health)
        }
        MailCommand::SourcesList => {
            let response = client.get(&format!("{MAIL_API_BASE}/sources"))?;
            emit(json_output, &response, print_sources_list)
        }
        MailCommand::SourcesShow { name } => {
            let response = client.get(&source_path(&name))?;
            emit(json_output, &response, |value| {
                print_source_one(value, "source")
            })
        }
        MailCommand::SourcesAdd {
            name,
            kind,
            path,
            enabled,
        } => {
            let body = json!({
                "name": name,
                "kind": kind,
                "path": path,
                "enabled": enabled,
            });
            let response = client.post(&format!("{MAIL_API_BASE}/sources"), Some(&body))?;
            emit(json_output, &response, |value| {
                print_source_one(value, "added source")
            })
        }
        MailCommand::SourcesEdit {
            name,
            kind,
            path,
            enabled,
        } => {
            let body = source_edit_body(&kind, &path, enabled);
            let response = client.patch(&source_path(&name), &body)?;
            emit(json_output, &response, |value| {
                print_source_one(value, "edited source")
            })
        }
        MailCommand::SourcesDelete { name } => {
            let response = client.delete(&source_path(&name))?;
            emit(json_output, &response, print_source_delete)
        }
        MailCommand::Reload => {
            let response = client.post(&format!("{MAIL_API_BASE}/reload"), None)?;
            emit(json_output, &response, print_reload)
        }
        MailCommand::Scan { source } => {
            let mut path = format!("{MAIL_API_BASE}/scan");
            if let Some(source) = &source {
                append_query(&mut path, "source", source);
            }
            let response = client.post(&path, None)?;
            emit(json_output, &response, print_scan)
        }
        MailCommand::Files { source, limit } => {
            let mut path = format!("{}/files", source_path(&source));
            if let Some(limit) = limit {
                append_query(&mut path, "limit", &limit.to_string());
            }
            let response = client.get(&path)?;
            emit(json_output, &response, print_files)
        }
        MailCommand::Messages {
            after_seq,
            limit,
            source,
            tag,
            parse_status,
            message_id,
        } => {
            let mut path = format!("{MAIL_API_BASE}/messages");
            if let Some(after_seq) = after_seq {
                append_query(&mut path, "after_seq", &after_seq.to_string());
            }
            if let Some(limit) = limit {
                append_query(&mut path, "limit", &limit.to_string());
            }
            if let Some(source) = &source {
                append_query(&mut path, "source", source);
            }
            if let Some(tag) = &tag {
                append_query(&mut path, "tag", tag);
            }
            if let Some(parse_status) = &parse_status {
                append_query(&mut path, "parse_status", parse_status);
            }
            if let Some(message_id) = &message_id {
                append_query(&mut path, "message_id", message_id);
            }
            let response = client.get(&path)?;
            emit(json_output, &response, print_messages)
        }
        MailCommand::Show { seq } => {
            let response = client.get(&format!("{MAIL_API_BASE}/messages/{seq}"))?;
            emit(json_output, &response, print_message_detail)
        }
        MailCommand::Occurrences {
            tag,
            after,
            limit,
            first_only,
            source,
        } => {
            let mut path = format!("{MAIL_API_BASE}/occurrences");
            append_query(&mut path, "tag", &tag);
            if let Some(after) = after {
                append_query(&mut path, "after", &after.to_string());
            }
            if let Some(limit) = limit {
                append_query(&mut path, "limit", &limit.to_string());
            }
            if first_only {
                append_query(&mut path, "first_only", "true");
            }
            if let Some(source) = &source {
                append_query(&mut path, "source", source);
            }
            let response = client.get(&path)?;
            emit(json_output, &response, print_occurrences)
        }
        MailCommand::Verify => {
            let response = client.post(&format!("{MAIL_API_BASE}/verify-storage"), None)?;
            emit(json_output, &response, print_verify)
        }
        MailCommand::Prune { cutoff, dry_run } => {
            let body = json!({
                "cutoff": cutoff,
                "dry_run": dry_run,
                "confirm": true,
            });
            let response = client.post(&format!("{MAIL_API_BASE}/prune"), Some(&body))?;
            emit(json_output, &response, print_prune)
        }
        MailCommand::PruneOrphans { dry_run } => {
            let body = json!({
                "dry_run": dry_run,
                "confirm": true,
            });
            let response = client.post(&format!("{MAIL_API_BASE}/prune/orphans"), Some(&body))?;
            emit(json_output, &response, print_prune_orphans)
        }
        MailCommand::Worker { action } => {
            let response = client.post(
                &format!("{MAIL_API_BASE}/worker/{}", action.endpoint()),
                None,
            )?;
            emit(json_output, &response, |value| print_worker(value, action))
        }
    }
}

fn emit(
    json_output: bool,
    response: &Value,
    human: impl FnOnce(&Value) -> Result<(), CliError>,
) -> Result<(), CliError> {
    if json_output {
        print_json(response)
    } else {
        human(response)
    }
}

// ---------------------------------------------------------------------------
// Human-readable output
// ---------------------------------------------------------------------------

fn array_strings<'a>(value: &'a Value, key: &str) -> Vec<&'a str> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn print_array_lines(label: &str, value: &Value, key: &str) {
    for item in array_strings(value, key) {
        println!("{label}: {}", bounded_single_line(item, 512));
    }
}

fn print_storage(label: &str, storage: &Value) {
    println!(
        "{label}: messages={} tags={} occurrences={} raw_blobs={} body_blobs={} raw_bytes={} body_bytes={} total_blob_bytes={} sources={} source_files={}",
        scalar_field(storage, "messages"),
        scalar_field(storage, "tags"),
        scalar_field(storage, "occurrences"),
        scalar_field(storage, "raw_blobs"),
        scalar_field(storage, "body_blobs"),
        scalar_field(storage, "raw_bytes"),
        scalar_field(storage, "body_bytes"),
        scalar_field(storage, "total_blob_bytes"),
        scalar_field(storage, "sources"),
        scalar_field(storage, "source_files"),
    );
}

fn print_health(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail health")?;
    let status = text_field(record, "status").unwrap_or("-");
    let healthy = bool_field(record, "healthy").unwrap_or(false);
    println!(
        "mail health: status={} healthy={healthy}",
        bounded_single_line(status, 32)
    );
    println!(
        "store_dir={} scan_interval_secs={} checked_at={}",
        scalar_field(record, "store_dir"),
        scalar_field(record, "scan_interval_secs"),
        scalar_field(record, "checked_at")
    );
    let reasons = array_strings(record, "degraded_reasons");
    if reasons.is_empty() {
        println!("degraded_reasons: none");
    } else {
        for reason in reasons {
            println!("degraded: {}", bounded_single_line(reason, 256));
        }
    }
    print_array_lines("warning", record, "warnings");
    print_array_lines("health_error", record, "health_errors");

    if let Some(storage) = record.get("storage").filter(|value| value.is_object()) {
        print_storage("storage", storage);
    } else {
        println!("storage: -");
    }
    if let Some(blob_health) = record.get("blob_health").filter(|value| value.is_object()) {
        println!(
            "blob_health: contents_verified={} referenced_raw={} referenced_body={} missing={} corrupt={} unreferenced={} unreferenced_bytes={} stored_files={} stored_bytes={}",
            bool_field(blob_health, "contents_verified").unwrap_or(false),
            scalar_field(blob_health, "referenced_raw"),
            scalar_field(blob_health, "referenced_body"),
            scalar_field(blob_health, "missing"),
            scalar_field(blob_health, "corrupt"),
            scalar_field(blob_health, "unreferenced"),
            scalar_field(blob_health, "unreferenced_bytes"),
            scalar_field(blob_health, "stored_files"),
            scalar_field(blob_health, "stored_bytes"),
        );
    }
    let failing = array_strings(record, "failing_sources");
    let failing_text = if failing.is_empty() {
        "none".to_owned()
    } else {
        failing
            .iter()
            .map(|name| bounded_single_line(name, 64))
            .collect::<Vec<_>>()
            .join(",")
    };
    println!(
        "sources: total={} enabled={} failing={failing_text} config_revision={}",
        scalar_field(record, "sources_total"),
        scalar_field(record, "sources_enabled"),
        scalar_field(record, "config_revision"),
    );
    println!(
        "worker_running={}",
        bool_field(record, "worker_running").unwrap_or(false)
    );
    println!(
        "last_cycle: at={} finished={} success={} error={}",
        scalar_field(record, "last_cycle_at"),
        scalar_field(record, "last_cycle_finished_at"),
        scalar_field(record, "last_cycle_success"),
        scalar_field(record, "last_cycle_error"),
    );
    println!(
        "last_reload: at={} changed={} error={}",
        scalar_field(record, "last_reload_at"),
        scalar_field(record, "last_reload_changed"),
        scalar_field(record, "last_reload_error"),
    );
    if let Some(verification) = record
        .get("last_verification")
        .filter(|value| value.is_object())
    {
        println!(
            "verification: healthy={} verified_at={} missing={} corrupt={} unreferenced={} stored_files={} stored_bytes={}",
            bool_field(verification, "healthy").unwrap_or(false),
            scalar_field(verification, "verified_at"),
            scalar_field(verification, "missing"),
            scalar_field(verification, "corrupt"),
            scalar_field(verification, "unreferenced"),
            scalar_field(verification, "stored_files"),
            scalar_field(verification, "stored_bytes"),
        );
    } else {
        println!("verification: none");
    }
    if let Some(error) =
        text_field(record, "last_verification_error").filter(|text| !text.is_empty())
    {
        println!(
            "last_verification_error: {}",
            bounded_single_line(error, 512)
        );
    }
    Ok(())
}

fn source_line(source: &Value) -> String {
    let healthy = text_field(source, "last_error")
        .filter(|error| !error.is_empty())
        .is_none();
    let error = text_field(source, "last_error")
        .filter(|error| !error.is_empty())
        .map(|error| bounded_single_line(error, 256))
        .unwrap_or_else(|| "-".to_owned());
    format!(
        "name={} kind={} path={} enabled={} health={} last_scan={} last_success={} error={} revision={}",
        scalar_field(source, "name"),
        scalar_field(source, "kind"),
        scalar_field(source, "path"),
        bool_field(source, "enabled").unwrap_or(false),
        if healthy { "healthy" } else { "failing" },
        scalar_field(source, "last_scan_at"),
        scalar_field(source, "last_success_at"),
        error,
        scalar_field(source, "config_revision"),
    )
}

fn print_sources_list(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail sources list")?;
    let sources = record
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CliError::Runtime("supervisor mail sources response missing `sources` array".to_owned())
        })?;
    println!(
        "{} source(s) config_revision={} reloaded_at={}",
        sources.len(),
        scalar_field(record, "config_revision"),
        scalar_field(record, "reloaded_at"),
    );
    for source in sources {
        println!("{}", source_line(source));
    }
    Ok(())
}

fn print_source_one(response: &Value, label: &str) -> Result<(), CliError> {
    let source = require_object(response, label)?;
    println!("{label}: {}", source_line(source));
    Ok(())
}

fn print_source_delete(response: &Value) -> Result<(), CliError> {
    let source = require_object(response, "mail source delete")?;
    println!("deleted source: {}", source_line(source));
    println!(
        "retained: central messages, tags, occurrences, blobs and per-file cursors are retained"
    );
    Ok(())
}

fn print_reload(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail reload")?;
    println!(
        "reload: changed={} previous_revision={} current_revision={} sources={} enabled={} at={}",
        bool_field(record, "changed").unwrap_or(false),
        scalar_field(record, "previous_revision"),
        scalar_field(record, "current_revision"),
        scalar_field(record, "source_count"),
        scalar_field(record, "enabled_count"),
        scalar_field(record, "reloaded_at"),
    );
    Ok(())
}

fn print_scan(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail scan")?;
    let mode = required_text(record, "mode", "mail scan")?;
    let mode = bounded_single_line(mode, 32);
    println!("scan: mode={mode}");
    match mode.as_str() {
        "all" => {
            let cycle = record
                .get("cycle")
                .filter(|value| value.is_object())
                .ok_or_else(|| {
                    CliError::Runtime(
                        "supervisor mail scan response missing `cycle` object".to_owned(),
                    )
                })?;
            println!(
                "cycle: success={} started_at={} finished_at={} error={}",
                bool_field(cycle, "success").unwrap_or(false),
                scalar_field(cycle, "started_at"),
                scalar_field(cycle, "finished_at"),
                scalar_field(cycle, "error"),
            );
            if let Some(reload) = cycle.get("reload").filter(|value| value.is_object()) {
                println!(
                    "reload: changed={} current_revision={} sources={} enabled={}",
                    bool_field(reload, "changed").unwrap_or(false),
                    scalar_field(reload, "current_revision"),
                    scalar_field(reload, "source_count"),
                    scalar_field(reload, "enabled_count"),
                );
            }
            if let Some(ingest) = cycle.get("ingest").filter(|value| value.is_object()) {
                println!(
                    "ingest: sources_processed={} succeeded={} failed={} examined={} new_messages={} deduplicated={} occurrences_added={} tags_indexed={} recovered={} skipped={} warnings={} errors={}",
                    scalar_field(ingest, "sources_processed"),
                    scalar_field(ingest, "sources_succeeded"),
                    scalar_field(ingest, "sources_failed"),
                    scalar_field(ingest, "examined"),
                    scalar_field(ingest, "new_messages"),
                    scalar_field(ingest, "deduplicated_messages"),
                    scalar_field(ingest, "occurrences_added"),
                    scalar_field(ingest, "tags_indexed"),
                    scalar_field(ingest, "recovered_messages"),
                    scalar_field(ingest, "skipped_messages"),
                    scalar_field(ingest, "warning_count"),
                    scalar_field(ingest, "error_count"),
                );
                print_array_lines("warning", ingest, "warnings");
                print_array_lines("error", ingest, "errors");
            }
            if let Some(error) = text_field(cycle, "error").filter(|text| !text.is_empty()) {
                println!("cycle_error: {}", bounded_single_line(error, 512));
            }
        }
        "source" => {
            let source = record
                .get("source")
                .filter(|value| value.is_object())
                .ok_or_else(|| {
                    CliError::Runtime(
                        "supervisor mail scan response missing `source` object".to_owned(),
                    )
                })?;
            println!(
                "source: name={} kind={} path={} success={} examined={} messages_seen={} new_messages={} deduplicated={} occurrences_added={} tags_indexed={} recovered={} skipped={} warnings={} errors={}",
                scalar_field(source, "source_name"),
                scalar_field(source, "kind"),
                scalar_field(source, "path"),
                bool_field(source, "success").unwrap_or(false),
                scalar_field(source, "examined"),
                scalar_field(source, "messages_seen"),
                scalar_field(source, "new_messages"),
                scalar_field(source, "deduplicated_messages"),
                scalar_field(source, "occurrences_added"),
                scalar_field(source, "tags_indexed"),
                scalar_field(source, "recovered_messages"),
                scalar_field(source, "skipped_messages"),
                scalar_field(source, "warning_count"),
                scalar_field(source, "error_count"),
            );
            print_array_lines("warning", source, "warnings");
            print_array_lines("error", source, "errors");
        }
        _ => {}
    }
    Ok(())
}

fn print_files(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail files")?;
    let files = record
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CliError::Runtime("supervisor mail files response missing `files` array".to_owned())
        })?;
    println!(
        "source={} count={} total={} limit={} truncated={}",
        scalar_field(record, "source"),
        scalar_field(record, "count"),
        scalar_field(record, "total"),
        scalar_field(record, "limit"),
        bool_field(record, "truncated").unwrap_or(false),
    );
    for file in files {
        let error = text_field(file, "error")
            .filter(|text| !text.is_empty())
            .map(|text| bounded_single_line(text, 256))
            .unwrap_or_else(|| "-".to_owned());
        println!(
            "file_key={} status={} offset={} size={} inode={} updated_at={} error={}",
            scalar_field(file, "file_key"),
            scalar_field(file, "status"),
            scalar_field(file, "last_complete_offset"),
            scalar_field(file, "size_bytes"),
            scalar_field(file, "inode"),
            scalar_field(file, "updated_at"),
            error,
        );
    }
    Ok(())
}

fn quoted_text(value: &Value, key: &str, max_bytes: usize) -> String {
    match text_field(value, key) {
        Some(text) => format!("{:?}", bounded_single_line(text, max_bytes)),
        None => "-".to_owned(),
    }
}

fn tags_summary(tags: &Value) -> String {
    let Some(tags) = tags.as_array() else {
        return "-".to_owned();
    };
    if tags.is_empty() {
        return "-".to_owned();
    }
    tags.iter()
        .filter_map(|tag| text_field(tag, "tag_norm"))
        .map(|tag| bounded_single_line(tag, 64))
        .collect::<Vec<_>>()
        .join(",")
}

fn message_summary(message: &Value) -> String {
    format!(
        "seq={} status={} size_bytes={} date={} subject={} message_id={} from={}",
        scalar_field(message, "seq"),
        scalar_field(message, "parse_status"),
        scalar_field(message, "size_bytes"),
        scalar_field(message, "date_utc"),
        quoted_text(message, "subject", 160),
        quoted_text(message, "message_id", 160),
        quoted_text(message, "from_addr", 120),
    )
}

fn print_messages(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail messages")?;
    let messages = record
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CliError::Runtime(
                "supervisor mail messages response missing `messages` array".to_owned(),
            )
        })?;
    println!(
        "messages: count={} limit={} after_seq={} next_after_seq={} has_more={}",
        scalar_field(record, "count"),
        scalar_field(record, "limit"),
        scalar_field(record, "after_seq"),
        scalar_field(record, "next_after_seq"),
        bool_field(record, "has_more").unwrap_or(false),
    );
    for item in messages {
        let Some(message) = item.get("message").filter(|value| value.is_object()) else {
            continue;
        };
        let tags = item.get("tags").unwrap_or(&Value::Null);
        println!("{} tags={}", message_summary(message), tags_summary(tags));
    }
    Ok(())
}

fn print_message_detail(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail message")?;
    let message = record
        .get("message")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            CliError::Runtime(
                "supervisor mail message response missing `message` object".to_owned(),
            )
        })?;
    println!("message: {}", message_summary(message));
    println!(
        "message_meta: raw_sha256={} body_sha256={} normalized_subject={} to={} cc={} in_reply_to={} references={} ingested_at={}",
        scalar_field(message, "raw_sha256"),
        scalar_field(message, "body_sha256"),
        quoted_text(message, "normalized_subject", 160),
        quoted_text(message, "to_addrs", 160),
        quoted_text(message, "cc_addrs", 160),
        quoted_text(message, "in_reply_to", 160),
        scalar_field(message, "references"),
        scalar_field(message, "ingested_at"),
    );
    let tags = record
        .get("tags")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if tags.is_empty() {
        println!("tags: none");
    } else {
        for tag in tags {
            println!(
                "tag: tag_norm={} tag_raw={} ordinal={} first={}",
                scalar_field(tag, "tag_norm"),
                quoted_text(tag, "tag_raw", 128),
                scalar_field(tag, "ordinal"),
                bool_field(tag, "is_first").unwrap_or(false),
            );
        }
    }
    let occurrences = record
        .get("occurrences")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if occurrences.is_empty() {
        println!("occurrences: none");
    } else {
        for occurrence in occurrences {
            println!(
                "occurrence: seq={} source={} file_key={} message_key={} discovered_at={}",
                scalar_field(occurrence, "seq"),
                scalar_field(occurrence, "source_name"),
                scalar_field(occurrence, "file_key"),
                scalar_field(occurrence, "message_key"),
                scalar_field(occurrence, "discovered_at"),
            );
        }
    }
    Ok(())
}

fn print_occurrences(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail occurrences")?;
    let occurrences = record
        .get("occurrences")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CliError::Runtime(
                "supervisor mail occurrences response missing `occurrences` array".to_owned(),
            )
        })?;
    println!(
        "occurrences: count={} limit={} after={} next_after={} has_more={}",
        scalar_field(record, "count"),
        scalar_field(record, "limit"),
        scalar_field(record, "after"),
        scalar_field(record, "next_after"),
        bool_field(record, "has_more").unwrap_or(false),
    );
    for item in occurrences {
        let occurrence = item.get("occurrence").unwrap_or(&Value::Null);
        let message = item.get("message").unwrap_or(&Value::Null);
        println!(
            "occurrence seq={} source={} file_key={} discovered_at={} message_seq={} status={} subject={}",
            scalar_field(occurrence, "seq"),
            scalar_field(occurrence, "source_name"),
            scalar_field(occurrence, "file_key"),
            scalar_field(occurrence, "discovered_at"),
            scalar_field(message, "seq"),
            scalar_field(message, "parse_status"),
            quoted_text(message, "subject", 160),
        );
    }
    Ok(())
}

fn print_digest_list(label: &str, verification: &Value, key: &str) {
    let digests = array_strings(verification, key);
    for digest in digests.iter().take(MAX_PRINTED_DIGESTS) {
        println!("{label}: {}", bounded_single_line(digest, 128));
    }
    if digests.len() > MAX_PRINTED_DIGESTS {
        println!(
            "{label}: ... {} more not shown",
            digests.len() - MAX_PRINTED_DIGESTS
        );
    }
}

fn print_verify(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail verify")?;
    let verification = record
        .get("verification")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            CliError::Runtime(
                "supervisor mail verify response missing `verification` object".to_owned(),
            )
        })?;
    let missing = array_strings(verification, "missing").len();
    let corrupt = array_strings(verification, "corrupt").len();
    let unreferenced = array_strings(verification, "unreferenced").len();
    println!(
        "verify: healthy={} verified_at={} missing={missing} corrupt={corrupt} unreferenced={unreferenced} referenced_raw={} referenced_body={} stored_files={} stored_bytes={}",
        bool_field(record, "healthy").unwrap_or(false),
        scalar_field(record, "verified_at"),
        scalar_field(verification, "referenced_raw"),
        scalar_field(verification, "referenced_body"),
        scalar_field(verification, "stored_files"),
        scalar_field(verification, "stored_bytes"),
    );
    if let Some(storage) = record.get("storage").filter(|value| value.is_object()) {
        print_storage("storage", storage);
    }
    print_digest_list("missing", verification, "missing");
    print_digest_list("corrupt", verification, "corrupt");
    print_digest_list("unreferenced", verification, "unreferenced");
    Ok(())
}

fn print_remaining_storage(record: &Value) {
    if let Some(storage) = record
        .get("remaining_storage")
        .filter(|value| value.is_object())
    {
        print_storage("remaining_storage", storage);
    } else {
        println!("remaining_storage: -");
    }
    if let Some(error) = text_field(record, "storage_error").filter(|text| !text.is_empty()) {
        println!("storage_error: {}", bounded_single_line(error, 512));
    }
}

fn print_prune(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail prune")?;
    println!(
        "prune: dry_run={} cutoff={} messages_deleted={} tags_deleted={} occurrences_deleted={} blobs_deleted={} bytes_freed={} invalid_timestamps_retained={} completed_at={}",
        bool_field(record, "dry_run").unwrap_or(false),
        scalar_field(record, "cutoff"),
        scalar_field(record, "messages_deleted"),
        scalar_field(record, "tags_deleted"),
        scalar_field(record, "occurrences_deleted"),
        scalar_field(record, "blobs_deleted"),
        scalar_field(record, "bytes_freed"),
        scalar_field(record, "invalid_timestamps_retained"),
        scalar_field(record, "completed_at"),
    );
    print_remaining_storage(record);
    print_array_lines("warning", record, "blob_errors");
    Ok(())
}

fn print_prune_orphans(response: &Value) -> Result<(), CliError> {
    let record = require_object(response, "mail prune-orphans")?;
    println!(
        "prune_orphans: dry_run={} blobs_deleted={} bytes_freed={} completed_at={}",
        bool_field(record, "dry_run").unwrap_or(false),
        scalar_field(record, "blobs_deleted"),
        scalar_field(record, "bytes_freed"),
        scalar_field(record, "completed_at"),
    );
    print_remaining_storage(record);
    print_array_lines("warning", record, "blob_errors");
    Ok(())
}

fn print_worker(response: &Value, action: WorkerAction) -> Result<(), CliError> {
    let record = require_object(response, "mail worker")?;
    let running = bool_field(record, "worker_running").ok_or_else(|| {
        CliError::Runtime(format!(
            "supervisor mail worker {} response missing `worker_running`",
            action.label()
        ))
    })?;
    println!("worker {}: worker_running={running}", action.label());
    Ok(())
}
