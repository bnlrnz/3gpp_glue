//! Mirko settings and lineage-view mutations (S6-26).
//!
//! This module provides typed, validated mutations over `meeting.json`:
//!
//! * [`SettingsPatch`] is a partial update model for the editable settings
//!   (`meeting.title` / schedule, `meeting_tags`, source, mail, polling, sync
//!   and UI). `meeting_tags` is the session's editable mail-filter tag list;
//!   an empty list falls back to `[meeting.id]`. Unknown fields and immutable
//!   fields (`meeting.id`, `meeting.tdoc_series_prefix`, `policy`,
//!   `policy_template`, `paths`, `tracked_seed`, `schema_version`) are rejected
//!   with typed errors.
//! * [`PasswordUpdate`] makes credentials write-only: [`Keep`](PasswordUpdate::Keep),
//!   [`Set`](PasswordUpdate::Set), [`SetEnv`](PasswordUpdate::SetEnv) and
//!   [`Clear`](PasswordUpdate::Clear). Setting a literal password clears
//!   `password_env`; setting an env name clears the literal password; clearing
//!   removes both.
//! * [`SettingsView`] exposes safe fields plus configured flags
//!   (`credential_configured`, `password_configured`,
//!   `password_env_configured`) and never includes a literal password or
//!   `password_env` name.
//! * Lineage-view operations ([`create_lineage_view`],
//!   [`update_lineage_view`], [`delete_lineage_view`],
//!   [`select_lineage_view`], [`list_lineage_views`] and legacy-shaped
//!   [`replace_lineage_views`]) mutate `ui.lineage_views` /
//!   `ui.active_lineage_view`, normalize legacy single-string filters to
//!   arrays, and persist atomically through [`MeetingFolder::update_config`].
//!
//! All writes validate the merged configuration first and then atomically
//! replace `meeting.json` with mode `0600`. Validation, unknown-field,
//! immutable-field or credential errors leave the existing file untouched.
//! Unknown keys already present in `meeting.json` are preserved by the S6-02
//! merge, including unknown keys on existing lineage views and filter objects
//! (matched by view id). Secrets never appear in `Debug`, public views or
//! mutation errors.

use std::fmt;

use serde::Deserialize;
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::config::{
    merge_config_json, ConfigError, Hours, LineageFilters, LineageView, LoadedConfig, MailSettings,
    MeetingConfig, PathSettings, PollSettings, SourceSettings, SyncSettings, UiSettings,
};
use crate::folder::{MeetingFolder, MeetingFolderError};

const LINEAGE_FILTER_KEYS: &[&str] = &[
    "agenda",
    "type",
    "state",
    "source",
    "tracked",
    "include_ephemeral",
    "hide_withdrawn",
    "hide_not_treated",
    "hide_unknown",
    "show_hidden",
];

/// Errors from settings and lineage-view mutations.
///
/// Error messages never include literal passwords, `password_env` names or
/// supplied secret values. Validation problems use [`ConfigError`] paths.
#[derive(Debug, Error)]
pub enum SettingsError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error("unknown settings field: {field}")]
    UnknownField { field: String },

    #[error("immutable settings field: {field}")]
    ImmutableField { field: String },

    #[error("invalid settings payload: {message}")]
    InvalidPatch { message: String },

    #[error("lineage view not found: {id}")]
    LineageViewNotFound { id: String },

    #[error("duplicate lineage view id: {id}")]
    DuplicateLineageView { id: String },
}

// ---------------------------------------------------------------------------
// Password / credential updates
// ---------------------------------------------------------------------------

/// Write-only credential update applied inside [`SourcePatch`].
///
/// JSON forms: `"keep"`, `"clear"`, `{"set": "secret"}` and
/// `{"set_env": "ENV_NAME"}`.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasswordUpdate {
    /// Leave the existing credential unchanged.
    Keep,
    /// Set a literal password (removes `password_env`).
    Set(String),
    /// Reference an environment variable (removes any literal password).
    SetEnv(String),
    /// Remove both `password` and `password_env`.
    Clear,
}

impl fmt::Debug for PasswordUpdate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keep => formatter.write_str("Keep"),
            Self::Set(_) => formatter.write_str("Set(<redacted>)"),
            Self::SetEnv(_) => formatter.write_str("SetEnv(<redacted>)"),
            Self::Clear => formatter.write_str("Clear"),
        }
    }
}

fn apply_password_update(
    source: &mut SourceSettings,
    update: &PasswordUpdate,
) -> Result<(), SettingsError> {
    match update {
        PasswordUpdate::Keep => {}
        PasswordUpdate::Set(password) => {
            if password.trim().is_empty() {
                return Err(ConfigError::single("source.password", "must not be empty").into());
            }
            source.password = Some(password.clone());
            source.password_env = None;
        }
        PasswordUpdate::SetEnv(name) => {
            if name.trim().is_empty() {
                return Err(ConfigError::single("source.password_env", "must not be empty").into());
            }
            source.password = None;
            source.password_env = Some(name.clone());
        }
        PasswordUpdate::Clear => {
            source.password = None;
            source.password_env = None;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Settings patch model
// ---------------------------------------------------------------------------

/// Partial update for `meeting` display/schedule fields.
///
/// `meeting.id` and `meeting.tdoc_series_prefix` are immutable session policy
/// fields and are rejected before deserialization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MeetingPatch {
    pub title: Option<String>,
    pub timezone: Option<String>,
    pub days: Option<Vec<String>>,
    pub hours: Option<HoursPatch>,
}

/// Partial update for `meeting.hours`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HoursPatch {
    pub start: Option<String>,
    pub end: Option<String>,
}

/// Partial update for `source` settings and credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SourcePatch {
    pub kind: Option<String>,
    pub protocol: Option<String>,
    pub host: Option<String>,
    /// Present `null` clears the explicit port.
    #[serde(default, deserialize_with = "double_option")]
    pub port: Option<Option<u16>>,
    pub base_path: Option<String>,
    /// Present `null` clears the username.
    #[serde(default, deserialize_with = "double_option")]
    pub username: Option<Option<String>>,
    pub tls: Option<String>,
    /// Write-only credential mutation.
    pub password: Option<PasswordUpdate>,
}

/// Full replacement for the optional `mail` source settings.
///
/// Inside [`SettingsPatch`], an absent `mail` field keeps the existing value,
/// `null` clears it, and an object replaces it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailPatch {
    pub kind: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub eml_dir: Option<String>,
}

/// Partial update for `poll`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PollPatch {
    pub auto_sync: Option<bool>,
    pub meeting_interval_s: Option<i64>,
    pub idle_interval_s: Option<i64>,
    pub mail_interval_s: Option<i64>,
    pub backoff_max_s: Option<i64>,
    pub jitter: Option<f64>,
}

/// Partial update for `sync`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SyncPatch {
    pub lazy_drafts: Option<bool>,
}

/// Partial update for `ui`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiPatch {
    pub default_mode: Option<String>,
    pub bar_color: Option<String>,
    /// Full replacement list for `ui.lineage_views` (use `[]` to clear).
    pub lineage_views: Option<Vec<LineageViewInput>>,
    /// Absent keeps the active view; present `null` clears it.
    #[serde(default, deserialize_with = "double_option")]
    pub active_lineage_view: Option<Option<String>>,
}

/// Partial settings update for `meeting.json`.
///
/// Sections are optional; only supplied fields change. See module docs for the
/// editable/immutable field policy and the JSON representation.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SettingsPatch {
    pub meeting: Option<MeetingPatch>,
    /// Accepted meeting tags for session mail filtering. An empty list resets
    /// to the default `[meeting.id]`.
    pub meeting_tags: Option<Vec<String>>,
    pub source: Option<SourcePatch>,
    /// Absent keeps `mail`, `null` clears it, an object replaces it.
    #[serde(default, deserialize_with = "double_option")]
    pub mail: Option<Option<MailPatch>>,
    pub poll: Option<PollPatch>,
    pub sync: Option<SyncPatch>,
    pub ui: Option<UiPatch>,
}

fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

impl SettingsPatch {
    /// Parse a JSON patch value, rejecting unknown and immutable fields with
    /// typed errors before deserializing the typed model.
    pub fn from_json_value(value: &Value) -> Result<Self, SettingsError> {
        reject_patch_keys(value)?;
        serde_json::from_value(value.clone())
            .map_err(|error| safe_parse_error(error, "settings patch"))
    }

    /// Parse a JSON patch string.
    pub fn from_json_str(input: &str) -> Result<Self, SettingsError> {
        let value: Value =
            serde_json::from_str(input).map_err(|error| SettingsError::InvalidPatch {
                message: format!(
                    "invalid settings patch JSON at line {}, column {}",
                    error.line(),
                    error.column()
                ),
            })?;
        Self::from_json_value(&value)
    }

    /// Apply this patch to a loaded configuration without touching disk.
    ///
    /// The returned [`LoadedConfig`] is validated and preserves unknown keys in
    /// `loaded.raw_value`. On error the input configuration is unchanged.
    pub fn apply(&self, loaded: &LoadedConfig) -> Result<LoadedConfig, SettingsError> {
        let mut config = loaded.config.clone();

        if let Some(meeting) = &self.meeting {
            if let Some(title) = &meeting.title {
                config.meeting.title = title.clone();
            }
            if let Some(timezone) = &meeting.timezone {
                config.meeting.timezone = timezone.clone();
            }
            if let Some(days) = &meeting.days {
                config.meeting.days = days.clone();
            }
            if let Some(hours) = &meeting.hours {
                if let Some(start) = &hours.start {
                    config.meeting.hours.start = start.clone();
                }
                if let Some(end) = &hours.end {
                    config.meeting.hours.end = end.clone();
                }
            }
        }

        if let Some(tags) = &self.meeting_tags {
            config.meeting_tags = tags.clone();
        }

        if let Some(source) = &self.source {
            if let Some(kind) = &source.kind {
                config.source.kind = kind.clone();
            }
            if let Some(protocol) = &source.protocol {
                config.source.protocol = protocol.clone();
            }
            if let Some(host) = &source.host {
                config.source.host = host.clone();
            }
            if let Some(port) = source.port {
                config.source.port = port;
            }
            if let Some(base_path) = &source.base_path {
                config.source.base_path = base_path.clone();
            }
            if let Some(username) = &source.username {
                config.source.username = username.clone();
            }
            if let Some(tls) = &source.tls {
                config.source.tls = tls.clone();
            }
            if let Some(password) = &source.password {
                apply_password_update(&mut config.source, password)?;
            }
        }

        match &self.mail {
            None => {}
            Some(None) => config.mail = None,
            Some(Some(mail)) => {
                config.mail = Some(MailSettings {
                    kind: mail.kind.clone(),
                    path: mail.path.clone(),
                    eml_dir: mail.eml_dir.clone(),
                });
            }
        }

        if let Some(poll) = &self.poll {
            if let Some(auto_sync) = poll.auto_sync {
                config.poll.auto_sync = auto_sync;
            }
            if let Some(interval) = poll.meeting_interval_s {
                config.poll.meeting_interval_s = interval;
            }
            if let Some(interval) = poll.idle_interval_s {
                config.poll.idle_interval_s = interval;
            }
            if let Some(interval) = poll.mail_interval_s {
                config.poll.mail_interval_s = interval;
            }
            if let Some(backoff) = poll.backoff_max_s {
                config.poll.backoff_max_s = backoff;
            }
            if let Some(jitter) = poll.jitter {
                if !jitter.is_finite() {
                    return Err(ConfigError::single("poll.jitter", "must be a number").into());
                }
                config.poll.jitter = jitter;
            }
        }

        if let Some(sync) = &self.sync {
            if let Some(lazy_drafts) = sync.lazy_drafts {
                config.sync.lazy_drafts = lazy_drafts;
            }
        }

        if let Some(ui) = &self.ui {
            if let Some(mode) = &ui.default_mode {
                config.ui.default_mode = mode.clone();
            }
            if let Some(color) = &ui.bar_color {
                config.ui.bar_color = color.clone();
            }
            if let Some(views) = &ui.lineage_views {
                config.ui.lineage_views = views.iter().map(LineageViewInput::to_view).collect();
            }
            if let Some(active) = &ui.active_lineage_view {
                config.ui.active_lineage_view = active.clone().filter(|value| !value.is_empty());
            }
        }

        validate_candidate(loaded, config)
    }
}

fn validate_candidate(
    loaded: &LoadedConfig,
    config: MeetingConfig,
) -> Result<LoadedConfig, SettingsError> {
    let merged = merge_config_json(&loaded.raw_value, &config);
    Ok(MeetingConfig::from_json_value(&merged)?)
}

fn safe_parse_error(error: serde_json::Error, what: &str) -> SettingsError {
    let text = error.to_string();
    if let Some(rest) = text.strip_prefix("unknown field `") {
        if let Some(field) = rest.split('`').next() {
            return SettingsError::UnknownField {
                field: field.to_owned(),
            };
        }
    }
    SettingsError::InvalidPatch {
        message: format!(
            "invalid {what} at line {}, column {}",
            error.line(),
            error.column()
        ),
    }
}

// ---------------------------------------------------------------------------
// Strict JSON key screening (unknown vs immutable fields)
// ---------------------------------------------------------------------------

fn reject_patch_keys(value: &Value) -> Result<(), SettingsError> {
    let Some(root) = value.as_object() else {
        return Err(SettingsError::InvalidPatch {
            message: "settings patch must be an object".to_owned(),
        });
    };
    for (key, child) in root {
        match key.as_str() {
            "meeting" => {
                if let Some(object) = check_keys(
                    child,
                    "meeting",
                    &["title", "timezone", "days", "hours"],
                    &["id", "tdoc_series_prefix"],
                )? {
                    if let Some(hours) = object.get("hours") {
                        check_keys(hours, "meeting.hours", &["start", "end"], &[])?;
                    }
                }
            }
            "source" => {
                if let Some(object) = check_keys(
                    child,
                    "source",
                    &[
                        "kind",
                        "protocol",
                        "host",
                        "port",
                        "base_path",
                        "username",
                        "tls",
                        "password",
                    ],
                    &[],
                )? {
                    if let Some(password) = object.get("password") {
                        prescan_password(password)?;
                    }
                }
            }
            "meeting_tags" => {
                if !(child.is_array() || child.is_null()) {
                    return Err(SettingsError::InvalidPatch {
                        message: "meeting_tags must be an array of strings".to_owned(),
                    });
                }
            }
            "mail" => {
                check_keys(child, "mail", &["kind", "path", "eml_dir"], &[])?;
            }
            "poll" => {
                check_keys(
                    child,
                    "poll",
                    &[
                        "auto_sync",
                        "meeting_interval_s",
                        "idle_interval_s",
                        "mail_interval_s",
                        "backoff_max_s",
                        "jitter",
                    ],
                    &[],
                )?;
            }
            "sync" => {
                check_keys(child, "sync", &["lazy_drafts"], &[])?;
            }
            "ui" => {
                if let Some(object) = check_keys(
                    child,
                    "ui",
                    &[
                        "default_mode",
                        "bar_color",
                        "lineage_views",
                        "active_lineage_view",
                    ],
                    &[],
                )? {
                    if let Some(views) = object.get("lineage_views") {
                        if let Some(items) = views.as_array() {
                            for (index, item) in items.iter().enumerate() {
                                let path = format!("ui.lineage_views[{index}]");
                                if let Some(view) =
                                    check_keys(item, &path, &["id", "label", "filters"], &[])?
                                {
                                    if let Some(filters) = view.get("filters") {
                                        prescan_filters(filters, &format!("{path}.filters"))?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "policy" | "policy_template" | "paths" | "tracked_seed" | "schema_version" => {
                return Err(SettingsError::ImmutableField { field: key.clone() });
            }
            _ => {
                return Err(SettingsError::UnknownField { field: key.clone() });
            }
        }
    }
    Ok(())
}

fn check_keys<'a>(
    value: &'a Value,
    base: &str,
    allowed: &[&str],
    immutable: &[&str],
) -> Result<Option<&'a Map<String, Value>>, SettingsError> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    for key in object.keys() {
        if allowed.contains(&key.as_str()) {
            continue;
        }
        let path = if base.is_empty() {
            key.clone()
        } else {
            format!("{base}.{key}")
        };
        if immutable.contains(&key.as_str()) {
            return Err(SettingsError::ImmutableField { field: path });
        }
        return Err(SettingsError::UnknownField { field: path });
    }
    Ok(Some(object))
}

fn prescan_filters(value: &Value, base: &str) -> Result<(), SettingsError> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    for key in object.keys() {
        if !LINEAGE_FILTER_KEYS.contains(&key.as_str()) {
            return Err(SettingsError::UnknownField {
                field: format!("{base}.{key}"),
            });
        }
    }
    Ok(())
}

fn prescan_password(value: &Value) -> Result<(), SettingsError> {
    match value {
        Value::String(_) | Value::Null => Ok(()),
        Value::Object(object) => {
            for key in object.keys() {
                if !matches!(key.as_str(), "set" | "set_env") {
                    return Err(SettingsError::UnknownField {
                        field: format!("source.password.{key}"),
                    });
                }
            }
            if object.len() != 1 {
                return Err(SettingsError::InvalidPatch {
                    message: "source.password must specify exactly one action".to_owned(),
                });
            }
            if object.values().any(|value| !value.is_string()) {
                return Err(SettingsError::InvalidPatch {
                    message: "source.password action value must be a string".to_owned(),
                });
            }
            Ok(())
        }
        _ => Err(SettingsError::InvalidPatch {
            message: "source.password must be 'keep', 'clear', or an object with set/set_env"
                .to_owned(),
        }),
    }
}

// ---------------------------------------------------------------------------
// Settings view (secret-free) and top-level operations
// ---------------------------------------------------------------------------

/// Secret-free public view of the source settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSettingsView {
    pub kind: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    pub base_path: String,
    pub username: Option<String>,
    pub tls: String,
    /// True when either a literal password or `password_env` is configured.
    pub credential_configured: bool,
    pub password_configured: bool,
    pub password_env_configured: bool,
}

/// Secret-free public settings view.
///
/// Literal passwords and `password_env` names are never stored in this view;
/// the source section exposes only configured flags.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsView {
    pub meeting_id: String,
    pub title: String,
    pub timezone: String,
    pub days: Vec<String>,
    pub hours: Hours,
    pub meeting_tags: Vec<String>,
    pub source: SourceSettingsView,
    pub mail: Option<MailSettings>,
    pub paths: PathSettings,
    pub poll: PollSettings,
    pub sync: SyncSettings,
    pub ui: UiSettings,
}

impl SettingsView {
    /// Build the public view from a loaded configuration.
    pub fn from_loaded(loaded: &LoadedConfig) -> Self {
        Self::from_config(&loaded.config)
    }

    /// Build the public view from a typed configuration.
    pub fn from_config(config: &MeetingConfig) -> Self {
        let password_configured = config.source.password.is_some();
        let password_env_configured = config.source.password_env.is_some();
        Self {
            meeting_id: config.meeting.id.clone(),
            title: config.meeting.title.clone(),
            timezone: config.meeting.timezone.clone(),
            days: config.meeting.days.clone(),
            hours: config.meeting.hours.clone(),
            meeting_tags: config.meeting_tags.clone(),
            source: SourceSettingsView {
                kind: config.source.kind.clone(),
                protocol: config.source.protocol.clone(),
                host: config.source.host.clone(),
                port: config.source.port,
                base_path: config.source.base_path.clone(),
                username: config.source.username.clone(),
                tls: config.source.tls.clone(),
                credential_configured: password_configured || password_env_configured,
                password_configured,
                password_env_configured,
            },
            mail: config.mail.clone(),
            paths: config.paths.clone(),
            poll: config.poll.clone(),
            sync: config.sync.clone(),
            ui: config.ui.clone(),
        }
    }

    /// Deterministic JSON representation without secrets.
    pub fn to_json_value(&self) -> Value {
        json!({
            "meeting": {
                "id": self.meeting_id,
                "title": self.title,
                "timezone": self.timezone,
                "days": self.days,
                "hours": {
                    "start": self.hours.start,
                    "end": self.hours.end,
                },
            },
            "meeting_tags": self.meeting_tags,
            "source": source_view_json(&self.source),
            "mail": self.mail.as_ref().map(mail_json),
            "paths": {
                "drafts": self.paths.drafts,
                "inbox": self.paths.inbox,
                "agenda_glob": self.paths.agenda_glob,
                "excel": self.paths.excel,
            },
            "poll": {
                "auto_sync": self.poll.auto_sync,
                "meeting_interval_s": self.poll.meeting_interval_s,
                "idle_interval_s": self.poll.idle_interval_s,
                "mail_interval_s": self.poll.mail_interval_s,
                "backoff_max_s": self.poll.backoff_max_s,
                "jitter": self.poll.jitter,
            },
            "sync": {
                "lazy_drafts": self.sync.lazy_drafts,
            },
            "ui": ui_json(&self.ui),
        })
    }

    /// Alias for [`Self::to_json_value`].
    pub fn public_json(&self) -> Value {
        self.to_json_value()
    }
}

fn source_view_json(source: &SourceSettingsView) -> Value {
    json!({
        "kind": source.kind,
        "protocol": source.protocol,
        "host": source.host,
        "port": source.port,
        "base_path": source.base_path,
        "username": source.username,
        "tls": source.tls,
        "credential_configured": source.credential_configured,
        "password_configured": source.password_configured,
        "password_env_configured": source.password_env_configured,
    })
}

fn mail_json(mail: &MailSettings) -> Value {
    json!({
        "kind": mail.kind,
        "path": mail.path,
        "eml_dir": mail.eml_dir,
    })
}

/// Apply a patch to `folder`'s `meeting.json`, validate and atomically persist
/// it with mode `0600`, returning the newly persisted configuration.
///
/// The folder handle's cached config is not refreshed automatically; call
/// [`MeetingFolder::reload`] (or reopen) when you need the cached snapshot.
pub fn update_settings(
    folder: &MeetingFolder,
    patch: &SettingsPatch,
) -> Result<LoadedConfig, SettingsError> {
    let current = folder.load_config()?;
    let candidate = patch.apply(&current)?;
    let persisted = folder.update_config(&candidate)?;
    Ok(persisted)
}

/// Like [`update_settings`], returning the secret-free public view.
pub fn update_settings_view(
    folder: &MeetingFolder,
    patch: &SettingsPatch,
) -> Result<SettingsView, SettingsError> {
    let loaded = update_settings(folder, patch)?;
    Ok(SettingsView::from_loaded(&loaded))
}

/// Replace the session's shared central mail source selection
/// (`meeting.json` root `mail_sources`).
///
/// Names are validated through the regular configuration merge (lexical source
/// name grammar, no duplicates); existence/enabled checks against global
/// sources are performed by the caller through the supervisor mail client.
/// Empty `sources` clears the explicit selection, restoring the default "all
/// enabled sources" behavior. Unknown keys and unrelated fields are preserved
/// and `meeting.json` is atomically replaced with mode `0600`.
pub fn update_mail_sources(
    folder: &MeetingFolder,
    sources: &[String],
) -> Result<LoadedConfig, SettingsError> {
    let current = folder.load_config()?;
    let mut config = current.config.clone();
    config.mail_sources = sources.to_vec();
    let candidate = validate_candidate(&current, config)?;
    let persisted = folder.update_config(&candidate)?;
    Ok(persisted)
}

/// Convenience credential mutation (`Keep`/`Set`/`SetEnv`/`Clear`).
pub fn update_password(
    folder: &MeetingFolder,
    update: PasswordUpdate,
) -> Result<LoadedConfig, SettingsError> {
    let patch = SettingsPatch {
        source: Some(SourcePatch {
            password: Some(update),
            ..SourcePatch::default()
        }),
        ..SettingsPatch::default()
    };
    update_settings(folder, &patch)
}

// ---------------------------------------------------------------------------
// Lineage views
// ---------------------------------------------------------------------------

/// Legacy-compatible filter input: single strings are normalized to one-element
/// arrays, arrays stay arrays, and omitted fields use defaults (or keep the
/// existing value for partial updates).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum FilterValues {
    One(String),
    Many(Vec<String>),
}

impl FilterValues {
    fn to_values(&self) -> Vec<String> {
        match self {
            Self::One(value) => {
                if value.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![value.clone()]
                }
            }
            Self::Many(values) => values.clone(),
        }
    }
}

/// Partial/full lineage filter input.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LineageFiltersInput {
    pub agenda: Option<FilterValues>,
    #[serde(rename = "type")]
    pub r#type: Option<FilterValues>,
    pub state: Option<FilterValues>,
    pub source: Option<FilterValues>,
    pub tracked: Option<bool>,
    pub include_ephemeral: Option<bool>,
    pub hide_withdrawn: Option<bool>,
    pub hide_not_treated: Option<bool>,
    pub hide_unknown: Option<bool>,
    pub show_hidden: Option<bool>,
}

impl LineageFiltersInput {
    /// Apply supplied filter fields over `base`; absent fields keep `base`.
    pub fn apply_to(&self, base: &LineageFilters) -> LineageFilters {
        LineageFilters {
            agenda: self
                .agenda
                .as_ref()
                .map(FilterValues::to_values)
                .unwrap_or_else(|| base.agenda.clone()),
            r#type: self
                .r#type
                .as_ref()
                .map(FilterValues::to_values)
                .unwrap_or_else(|| base.r#type.clone()),
            state: self
                .state
                .as_ref()
                .map(FilterValues::to_values)
                .unwrap_or_else(|| base.state.clone()),
            source: self
                .source
                .as_ref()
                .map(FilterValues::to_values)
                .unwrap_or_else(|| base.source.clone()),
            tracked: self.tracked.unwrap_or(base.tracked),
            include_ephemeral: self.include_ephemeral.unwrap_or(base.include_ephemeral),
            hide_withdrawn: self.hide_withdrawn.unwrap_or(base.hide_withdrawn),
            hide_not_treated: self.hide_not_treated.unwrap_or(base.hide_not_treated),
            hide_unknown: self.hide_unknown.unwrap_or(base.hide_unknown),
            show_hidden: self.show_hidden.unwrap_or(base.show_hidden),
        }
    }

    /// Resolve this input over defaults (used for full view replacement).
    pub fn to_filters(&self) -> LineageFilters {
        self.apply_to(&LineageFilters::default())
    }
}

/// Full lineage view input used by create, replacement and settings patches.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineageViewInput {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub filters: Option<LineageFiltersInput>,
}

impl LineageViewInput {
    /// Construct an input view with default filters.
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            filters: None,
        }
    }

    /// Construct an input view with explicit filters.
    pub fn with_filters(
        id: impl Into<String>,
        label: impl Into<String>,
        filters: LineageFiltersInput,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            filters: Some(filters),
        }
    }

    /// Convert to the typed configuration view.
    pub fn to_view(&self) -> LineageView {
        LineageView {
            id: self.id.clone(),
            label: self.label.clone(),
            filters: self
                .filters
                .as_ref()
                .map(LineageFiltersInput::to_filters)
                .unwrap_or_default(),
        }
    }

    /// Parse one view from JSON, rejecting unknown fields.
    pub fn from_json_value(value: &Value) -> Result<Self, SettingsError> {
        if let Some(object) = check_keys(value, "view", &["id", "label", "filters"], &[])? {
            if let Some(filters) = object.get("filters") {
                prescan_filters(filters, "view.filters")?;
            }
        }
        serde_json::from_value(value.clone())
            .map_err(|error| safe_parse_error(error, "lineage view"))
    }
}

/// Partial update for an existing lineage view (the id is supplied separately
/// and cannot be changed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LineageViewUpdate {
    /// Omitted keeps the current label.
    pub label: Option<String>,
    /// Omitted keeps all filters; supplied fields merge over existing filters.
    pub filters: Option<LineageFiltersInput>,
}

impl LineageViewUpdate {
    /// Parse an update payload from JSON, rejecting unknown fields and an
    /// attempted id change.
    pub fn from_json_value(value: &Value) -> Result<Self, SettingsError> {
        if let Some(object) = check_keys(value, "", &["label", "filters"], &["id"])? {
            if let Some(filters) = object.get("filters") {
                prescan_filters(filters, "filters")?;
            }
        }
        serde_json::from_value(value.clone())
            .map_err(|error| safe_parse_error(error, "lineage view update"))
    }
}

/// Legacy-shaped lineage views update payload (`PUT /api/lineage-views`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineageViewsUpdate {
    pub views: Vec<LineageViewInput>,
    #[serde(default)]
    pub active_id: Option<String>,
}

impl LineageViewsUpdate {
    /// Parse a lineage views update from JSON, rejecting unknown fields with
    /// typed errors.
    pub fn from_json_value(value: &Value) -> Result<Self, SettingsError> {
        reject_lineage_update_keys(value)?;
        serde_json::from_value(value.clone())
            .map_err(|error| safe_parse_error(error, "lineage views payload"))
    }

    /// Parse a lineage views update JSON string.
    pub fn from_json_str(input: &str) -> Result<Self, SettingsError> {
        let value: Value =
            serde_json::from_str(input).map_err(|error| SettingsError::InvalidPatch {
                message: format!(
                    "invalid lineage views payload JSON at line {}, column {}",
                    error.line(),
                    error.column()
                ),
            })?;
        Self::from_json_value(&value)
    }
}

fn reject_lineage_update_keys(value: &Value) -> Result<(), SettingsError> {
    let Some(root) = value.as_object() else {
        return Err(SettingsError::InvalidPatch {
            message: "lineage views payload must be an object".to_owned(),
        });
    };
    for (key, child) in root {
        match key.as_str() {
            "views" => {
                if let Some(items) = child.as_array() {
                    for (index, item) in items.iter().enumerate() {
                        let path = format!("views[{index}]");
                        if let Some(view) =
                            check_keys(item, &path, &["id", "label", "filters"], &[])?
                        {
                            if let Some(filters) = view.get("filters") {
                                prescan_filters(filters, &format!("{path}.filters"))?;
                            }
                        }
                    }
                }
            }
            "active_id" => {}
            _ => {
                return Err(SettingsError::UnknownField { field: key.clone() });
            }
        }
    }
    Ok(())
}

/// Secret-free public lineage-views state matching legacy `/api/lineage-views`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageViewsState {
    pub views: Vec<LineageView>,
    pub active_id: Option<String>,
}

impl LineageViewsState {
    /// Build state from a loaded configuration.
    pub fn from_loaded(loaded: &LoadedConfig) -> Self {
        Self::from_config(&loaded.config)
    }

    /// Build state from a typed configuration.
    pub fn from_config(config: &MeetingConfig) -> Self {
        Self {
            views: config.ui.lineage_views.clone(),
            active_id: config.ui.active_lineage_view.clone(),
        }
    }

    /// Deterministic JSON value matching legacy `/api/lineage-views`:
    /// `{"views": [...], "active_id": ...}`.
    pub fn to_json_value(&self) -> Value {
        Value::Object(lineage_views_object(&self.views, self.active_id.as_deref()))
    }
}

fn lineage_views_object(views: &[LineageView], active_id: Option<&str>) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert(
        "views".to_owned(),
        Value::Array(views.iter().map(lineage_view_json).collect()),
    );
    object.insert(
        "active_id".to_owned(),
        active_id
            .map(|id| Value::String(id.to_owned()))
            .unwrap_or(Value::Null),
    );
    object
}

fn lineage_view_json(view: &LineageView) -> Value {
    json!({
        "id": view.id,
        "label": view.label,
        "filters": {
            "agenda": view.filters.agenda,
            "type": view.filters.r#type,
            "state": view.filters.state,
            "source": view.filters.source,
            "tracked": view.filters.tracked,
            "include_ephemeral": view.filters.include_ephemeral,
            "hide_withdrawn": view.filters.hide_withdrawn,
            "hide_not_treated": view.filters.hide_not_treated,
            "hide_unknown": view.filters.hide_unknown,
            "show_hidden": view.filters.show_hidden,
        },
    })
}

fn ui_json(ui: &UiSettings) -> Value {
    json!({
        "default_mode": ui.default_mode,
        "bar_color": ui.bar_color,
        "lineage_views": ui.lineage_views.iter().map(lineage_view_json).collect::<Vec<_>>(),
        "active_lineage_view": ui.active_lineage_view,
    })
}

/// List the current lineage views and active view id.
pub fn list_lineage_views(folder: &MeetingFolder) -> Result<LineageViewsState, SettingsError> {
    let current = folder.load_config()?;
    Ok(LineageViewsState::from_loaded(&current))
}

/// Replace the complete lineage-view list and active view, mirroring legacy
/// `PUT /api/lineage-views`.
///
/// An absent/empty `active_id` clears the active view. Active ids must
/// reference one of the supplied views.
pub fn replace_lineage_views(
    folder: &MeetingFolder,
    update: &LineageViewsUpdate,
) -> Result<LineageViewsState, SettingsError> {
    let current = folder.load_config()?;
    let mut config = current.config.clone();
    config.ui.lineage_views = update.views.iter().map(LineageViewInput::to_view).collect();
    config.ui.active_lineage_view = update.active_id.clone().filter(|value| !value.is_empty());
    let candidate = validate_candidate(&current, config)?;
    let persisted = folder.update_config(&candidate)?;
    Ok(LineageViewsState::from_loaded(&persisted))
}

/// Append a new lineage view. The active view is unchanged; select the new
/// view explicitly with [`select_lineage_view`] if desired.
pub fn create_lineage_view(
    folder: &MeetingFolder,
    input: &LineageViewInput,
) -> Result<LineageViewsState, SettingsError> {
    let current = folder.load_config()?;
    let mut config = current.config.clone();
    if config
        .ui
        .lineage_views
        .iter()
        .any(|view| view.id == input.id)
    {
        return Err(SettingsError::DuplicateLineageView {
            id: input.id.clone(),
        });
    }
    config.ui.lineage_views.push(input.to_view());
    let candidate = validate_candidate(&current, config)?;
    let persisted = folder.update_config(&candidate)?;
    Ok(LineageViewsState::from_loaded(&persisted))
}

/// Update an existing lineage view's label and/or filters. Filter fields merge
/// over the existing filters.
pub fn update_lineage_view(
    folder: &MeetingFolder,
    id: &str,
    update: &LineageViewUpdate,
) -> Result<LineageViewsState, SettingsError> {
    let current = folder.load_config()?;
    let mut config = current.config.clone();
    let index = config
        .ui
        .lineage_views
        .iter()
        .position(|view| view.id == id)
        .ok_or_else(|| SettingsError::LineageViewNotFound { id: id.to_owned() })?;
    let existing = &config.ui.lineage_views[index];
    let mut updated = existing.clone();
    if let Some(label) = &update.label {
        updated.label = label.clone();
    }
    if let Some(filters) = &update.filters {
        updated.filters = filters.apply_to(&existing.filters);
    }
    config.ui.lineage_views[index] = updated;
    let candidate = validate_candidate(&current, config)?;
    let persisted = folder.update_config(&candidate)?;
    Ok(LineageViewsState::from_loaded(&persisted))
}

/// Delete a lineage view by id.
///
/// Deleting the active view selects the next remaining view at the same index
/// (clamped to the last view), matching legacy tab-close behavior; deleting
/// the last view clears the active id.
pub fn delete_lineage_view(
    folder: &MeetingFolder,
    id: &str,
) -> Result<LineageViewsState, SettingsError> {
    let current = folder.load_config()?;
    let mut config = current.config.clone();
    let index = config
        .ui
        .lineage_views
        .iter()
        .position(|view| view.id == id)
        .ok_or_else(|| SettingsError::LineageViewNotFound { id: id.to_owned() })?;
    let was_active = config.ui.active_lineage_view.as_deref() == Some(id);
    config.ui.lineage_views.remove(index);
    if was_active {
        if config.ui.lineage_views.is_empty() {
            config.ui.active_lineage_view = None;
        } else {
            let fallback = index.min(config.ui.lineage_views.len() - 1);
            config.ui.active_lineage_view = Some(config.ui.lineage_views[fallback].id.clone());
        }
    }
    let candidate = validate_candidate(&current, config)?;
    let persisted = folder.update_config(&candidate)?;
    Ok(LineageViewsState::from_loaded(&persisted))
}

/// Select an existing lineage view, or clear the active view with `None`
/// (or an empty id).
pub fn select_lineage_view(
    folder: &MeetingFolder,
    id: Option<&str>,
) -> Result<LineageViewsState, SettingsError> {
    let active = id.filter(|value| !value.is_empty());
    let current = folder.load_config()?;
    let mut config = current.config.clone();
    if let Some(id) = active {
        if !config.ui.lineage_views.iter().any(|view| view.id == id) {
            return Err(SettingsError::LineageViewNotFound { id: id.to_owned() });
        }
    }
    config.ui.active_lineage_view = active.map(str::to_owned);
    let candidate = validate_candidate(&current, config)?;
    let persisted = folder.update_config(&candidate)?;
    Ok(LineageViewsState::from_loaded(&persisted))
}
