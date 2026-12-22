//! Generated supervisor-owned session runtime configuration (S7-11).
//!
//! The supervisor launches each session process with a fixed argv
//! (`glue meeting --session <id> --config <path>`). This module owns the
//! preflight that validates the portable folder and registry credential, then
//! renders and atomically writes that per-session runtime TOML file.
//!
//! # Placement and secrecy
//!
//! Generated session configs live at
//! `<state_dir>/run/sessions/<slug>.toml`, parallel to the per-session Unix
//! sockets (`<slug>.sock`) and always outside the portable meeting folder.
//! Files are written atomically with mode `0600` on Unix. The credential hash
//! is read from the supervisor registry at prepare time, embedded only in this
//! supervisor-owned runtime file, and never logged, echoed in errors, written
//! to the portable folder, or included in `Debug` output.
//!
//! # Generated schema
//!
//! ```toml
//! role = "session"
//! state_dir = "<portable folder>"
//! internal_listener = "<session internal Unix socket>"
//!
//! [meetings]
//! session_id = "<id>"
//! session_slug = "<slug>"
//! session_prefix = "/<slug>"
//! credential_hash = "<registry credential hash>"
//! supervisor_socket = "<supervisor internal listener>"
//! supervisor_mail_socket = "<supervisor internal listener>"
//! ```
//!
//! `supervisor_socket` and `supervisor_mail_socket` both point at the
//! supervisor's internal listener: the supervisor mounts its session/admin and
//! shared-mail internal APIs on that single socket. There is no public
//! listener; Mirko sessions sit behind the supervisor gateway (S7-13).
//!
//! # Cleanup
//!
//! [`cleanup_generated_config`] removes a stale generated config file. The
//! provider overwrites stale files atomically on every successful `prepare`;
//! stop/trash/delete wiring may call the cleanup helper explicitly. It is not
//! invoked automatically by the lifecycle manager in this task.

use std::fs;
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::config::{Config, MeetingsPaths, Role};
use glue_core::fs::atomic_write_private;

use super::lifecycle::{ConfigPrepError, SessionConfigProvider, SessionLaunchConfig};
use super::models::{
    bound_text, validate_absolute_path, validate_credential_hash, validate_folder_under,
    validate_session_id, validate_slug, validate_socket_path, SessionRecord, MAX_ERROR_BYTES,
};
use super::registry::SupervisorRegistry;
use crate::config::MeetingConfig;
use crate::folder::CONFIG_FILENAME;

/// Relative directory under `state_dir` holding generated session runtime
/// configs (parallel to per-session Unix sockets).
pub const GENERATED_CONFIG_RUN_DIR: &str = "run/sessions";

/// Default supervisor internal listener for runtimes constructed from paths
/// without a full role config (`<state_dir>/run/supervisor.sock`).
pub const DEFAULT_SUPERVISOR_SOCKET_RELATIVE: &str = "run/supervisor.sock";

/// Default supervisor internal socket path under resolved meeting paths.
pub fn default_supervisor_socket(paths: &MeetingsPaths) -> PathBuf {
    paths.state_dir.join(DEFAULT_SUPERVISOR_SOCKET_RELATIVE)
}

/// Returns the supervisor-owned generated config path for `slug`:
/// `<state_dir>/run/sessions/<slug>.toml`.
pub fn generated_config_path(
    paths: &MeetingsPaths,
    slug: &str,
) -> Result<PathBuf, ConfigPrepError> {
    validate_absolute_path("state_dir", &paths.state_dir)
        .map_err(|_| prep_error("supervisor state_dir is invalid"))?;
    validate_slug(slug).map_err(|error| prep_error(bounded(model_error_text(&error))))?;
    let path = paths
        .state_dir
        .join(GENERATED_CONFIG_RUN_DIR)
        .join(format!("{slug}.toml"));
    super::models::validate_path_text("config_path", &path)
        .map_err(|_| prep_error("generated session config path is invalid"))?;
    glue_core::paths::ensure_under(&paths.state_dir, &path)
        .map_err(|_| prep_error("generated session config path is outside state_dir"))?;
    Ok(path)
}

/// Removes a generated session runtime config for `slug`, returning whether a
/// file was removed.
///
/// Missing files are not an error. Symlinks and directories at the generated
/// path are rejected rather than followed or removed. Error messages never
/// include config contents or credential hashes.
pub fn cleanup_generated_config(
    paths: &MeetingsPaths,
    slug: &str,
) -> Result<bool, ConfigPrepError> {
    let path = generated_config_path(paths, slug)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(prep_error(
                    "generated session config path must not be a symlink",
                ));
            }
            if metadata.is_dir() {
                return Err(prep_error("generated session config path is a directory"));
            }
            fs::remove_file(&path)
                .map_err(|_| prep_error("failed to remove generated session configuration"))?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(prep_error(
            "failed to inspect generated session configuration",
        )),
    }
}

/// Inputs for the pure [`render_session_runtime_config`] helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRuntimeConfigSpec<'a> {
    pub folder_path: &'a Path,
    pub socket_path: &'a Path,
    pub session_id: &'a str,
    pub session_slug: &'a str,
    pub credential_hash: &'a str,
    pub supervisor_socket: &'a Path,
}

/// Renders generated session runtime TOML, validates it through
/// [`Config::from_toml_str`], and returns the validated text.
///
/// Strings are escaped as TOML basic strings. Validation errors are bounded
/// and never echo the credential hash or rendered config contents.
pub fn render_session_runtime_config(
    spec: &SessionRuntimeConfigSpec<'_>,
) -> Result<String, ConfigPrepError> {
    validate_session_id(spec.session_id)
        .map_err(|error| prep_error(bounded(model_error_text(&error))))?;
    validate_slug(spec.session_slug)
        .map_err(|error| prep_error(bounded(model_error_text(&error))))?;
    validate_credential_hash(spec.credential_hash)
        .map_err(|error| prep_error(bounded(model_error_text(&error))))?;
    validate_absolute_path("state_dir", spec.folder_path)
        .map_err(|_| prep_error("session folder path is invalid"))?;
    validate_socket_path(spec.socket_path)
        .map_err(|_| prep_error("session socket path is invalid"))?;
    validate_absolute_path("supervisor_socket", spec.supervisor_socket)
        .map_err(|_| prep_error("supervisor socket path is invalid"))?;

    let folder_path = path_text("session folder path", spec.folder_path)?;
    let socket_path = path_text("session socket path", spec.socket_path)?;
    let supervisor_socket = path_text("supervisor socket path", spec.supervisor_socket)?;
    let session_id = toml_basic_string(spec.session_id);
    let session_slug = toml_basic_string(spec.session_slug);
    let prefix = toml_basic_string(&format!("/{}", spec.session_slug));
    let credential_hash = toml_basic_string(spec.credential_hash);
    let folder_path = toml_basic_string(folder_path);
    let socket_path = toml_basic_string(socket_path);
    let supervisor_socket_toml = toml_basic_string(supervisor_socket);

    let rendered = format!(
        "role = \"session\"\n\
         state_dir = {folder_path}\n\
         internal_listener = {socket_path}\n\
         \n\
         [meetings]\n\
         session_id = {session_id}\n\
         session_slug = {session_slug}\n\
         session_prefix = {prefix}\n\
         credential_hash = {credential_hash}\n\
         supervisor_socket = {supervisor_socket_toml}\n\
         supervisor_mail_socket = {supervisor_socket_toml}\n"
    );

    let parsed = Config::from_toml_str(&rendered)
        .map_err(|_| prep_error("generated session configuration failed validation"))?;
    if parsed.role != Role::Session {
        return Err(prep_error(
            "generated session configuration has an unexpected role",
        ));
    }
    Ok(rendered)
}

/// Formats a string as a TOML basic string with quotes, backslashes, control
/// characters and newlines escaped.
pub fn toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{7F}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Default production config provider (S7-11).
///
/// Validates the portable folder and registry credential on every prepare,
/// renders the session runtime TOML, validates it through [`Config`] and
/// atomically writes it with mode `0600` to
/// `<state_dir>/run/sessions/<slug>.toml`.
#[derive(Debug, Clone)]
pub struct GeneratedSessionConfigProvider {
    paths: MeetingsPaths,
    registry: SupervisorRegistry,
    supervisor_socket: PathBuf,
}

impl GeneratedSessionConfigProvider {
    /// Creates a provider over supervisor paths, registry handle and supervisor
    /// internal Unix socket path. Both `supervisor_socket` and
    /// `supervisor_mail_socket` in generated configs point at
    /// `supervisor_socket`.
    pub fn new(
        paths: MeetingsPaths,
        registry: SupervisorRegistry,
        supervisor_socket: impl Into<PathBuf>,
    ) -> Self {
        Self {
            paths,
            registry,
            supervisor_socket: supervisor_socket.into(),
        }
    }

    /// Creates a provider from a validated supervisor role config, using
    /// `config.internal_listener` as the supervisor socket.
    pub fn from_config(config: &Config, registry: SupervisorRegistry) -> Self {
        Self::new(
            MeetingsPaths::from_config(config),
            registry,
            config.internal_listener.clone(),
        )
    }

    /// Resolved supervisor paths.
    pub fn paths(&self) -> &MeetingsPaths {
        &self.paths
    }

    /// Supervisor internal socket path written into generated configs.
    pub fn supervisor_socket(&self) -> &Path {
        &self.supervisor_socket
    }

    /// Generated config path for a public slug.
    pub fn config_path_for(&self, slug: &str) -> Result<PathBuf, ConfigPrepError> {
        generated_config_path(&self.paths, slug)
    }

    fn prepare_inner(
        &self,
        session: &SessionRecord,
    ) -> Result<SessionLaunchConfig, ConfigPrepError> {
        if session.is_trashed() {
            return Err(prep_error("session is trashed"));
        }
        validate_session_id(&session.id)
            .map_err(|error| prep_error(bounded(model_error_text(&error))))?;
        validate_slug(&session.slug)
            .map_err(|error| prep_error(bounded(model_error_text(&error))))?;
        validate_folder_under(&self.paths.sessions_dir, &session.folder_path)
            .map_err(|_| prep_error("session folder is outside the sessions root"))?;
        validate_present_folder(&self.paths.sessions_dir, &session.folder_path)?;

        let config_path = session.folder_path.join(CONFIG_FILENAME);
        let metadata = fs::symlink_metadata(&config_path)
            .map_err(|_| prep_error("meeting.json is missing or not a regular file"))?;
        if metadata.file_type().is_symlink() {
            return Err(prep_error("meeting.json must not be a symlink"));
        }
        if !metadata.is_file() {
            return Err(prep_error("meeting.json is missing or not a regular file"));
        }
        MeetingConfig::load_path(&config_path)
            .map_err(|_| prep_error("meeting.json is invalid"))?;

        validate_socket_path(&session.socket_path)
            .map_err(|_| prep_error("session socket path is invalid"))?;
        let socket_contained =
            glue_core::paths::ensure_under(&self.paths.state_dir, &session.socket_path)
                .map_err(|_| prep_error("session socket path is outside state_dir"))?;
        if socket_contained == self.paths.state_dir {
            return Err(prep_error("session socket path must be below state_dir"));
        }
        let socket_parent = session
            .socket_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| prep_error("session socket path has no parent directory"))?;
        ensure_contained_dir(
            &self.paths.state_dir,
            socket_parent,
            "session socket directory",
        )?;

        let target_path = generated_config_path(&self.paths, &session.slug)?;
        let target_parent = target_path
            .parent()
            .ok_or_else(|| prep_error("generated session config path has no parent directory"))?;
        ensure_contained_dir(
            &self.paths.state_dir,
            target_parent,
            "session config directory",
        )?;

        let credential_hash = self
            .registry
            .get_credential_hash(&session.id)
            .map_err(|_| prep_error("failed to load session credential hash"))?
            .ok_or_else(|| prep_error("session credential hash is missing"))?;
        let rendered = render_session_runtime_config(&SessionRuntimeConfigSpec {
            folder_path: &session.folder_path,
            socket_path: &session.socket_path,
            session_id: &session.id,
            session_slug: &session.slug,
            credential_hash: credential_hash.as_str(),
            supervisor_socket: &self.supervisor_socket,
        })?;

        write_generated_config(&target_path, rendered.as_bytes())?;
        Ok(SessionLaunchConfig {
            config_path: target_path,
        })
    }
}

impl SessionConfigProvider for GeneratedSessionConfigProvider {
    fn prepare(
        &self,
        session: &SessionRecord,
        _now: DateTime<Utc>,
    ) -> Result<SessionLaunchConfig, ConfigPrepError> {
        self.prepare_inner(session)
    }
}

fn write_generated_config(path: &Path, contents: &[u8]) -> Result<(), ConfigPrepError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(prep_error(
                    "generated session config path must not be a symlink",
                ));
            }
            if metadata.is_dir() {
                return Err(prep_error("generated session config path is a directory"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(prep_error(
                "failed to inspect generated session configuration",
            ));
        }
    }
    atomic_write_private(path, contents)
        .map_err(|_| prep_error("failed to write generated session configuration"))
}

fn validate_present_folder(sessions_root: &Path, folder: &Path) -> Result<(), ConfigPrepError> {
    let metadata = fs::symlink_metadata(folder)
        .map_err(|_| prep_error("session folder is missing or unreadable"))?;
    if metadata.file_type().is_symlink() {
        return Err(prep_error("session folder must not be a symlink"));
    }
    if !metadata.is_dir() {
        return Err(prep_error("session folder is not a directory"));
    }
    reject_symlink_components(sessions_root, folder, "session folder")?;
    let root_canonical =
        fs::canonicalize(sessions_root).map_err(|_| prep_error("sessions root is unreadable"))?;
    let folder_canonical =
        fs::canonicalize(folder).map_err(|_| prep_error("session folder is unreadable"))?;
    if folder_canonical == root_canonical || !folder_canonical.starts_with(&root_canonical) {
        return Err(prep_error("session folder is outside the sessions root"));
    }
    Ok(())
}

fn ensure_contained_dir(root: &Path, dir: &Path, field: &str) -> Result<(), ConfigPrepError> {
    validate_absolute_path("root", root)
        .map_err(|_| prep_error("supervisor state_dir is invalid"))?;
    validate_absolute_path("directory", dir)
        .map_err(|_| prep_error(format!("{field} path is invalid")))?;
    glue_core::paths::ensure_under(root, dir)
        .map_err(|_| prep_error(format!("{field} is outside state_dir")))?;
    if dir == root {
        return Err(prep_error(format!("{field} must be below state_dir")));
    }
    fs::create_dir_all(dir).map_err(|_| prep_error(format!("failed to create {field}")))?;
    let root_metadata =
        fs::symlink_metadata(root).map_err(|_| prep_error("state_dir is unreadable"))?;
    if root_metadata.file_type().is_symlink() {
        return Err(prep_error("state_dir must not be a symlink"));
    }
    if !root_metadata.is_dir() {
        return Err(prep_error("state_dir is not a directory"));
    }
    reject_symlink_components(root, dir, field)?;
    let root_canonical =
        fs::canonicalize(root).map_err(|_| prep_error("state_dir is unreadable"))?;
    let dir_canonical =
        fs::canonicalize(dir).map_err(|_| prep_error(format!("{field} is unreadable")))?;
    if dir_canonical != root_canonical && !dir_canonical.starts_with(&root_canonical) {
        return Err(prep_error(format!("{field} is outside state_dir")));
    }
    Ok(())
}

fn reject_symlink_components(
    root: &Path,
    target: &Path,
    field: &str,
) -> Result<(), ConfigPrepError> {
    let relative = target
        .strip_prefix(root)
        .map_err(|_| prep_error(format!("{field} is outside state_dir")))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(part) => current.push(part),
            Component::CurDir => continue,
            _ => {
                return Err(prep_error(format!(
                    "{field} contains an unsupported path component"
                )));
            }
        }
        let metadata = fs::symlink_metadata(&current)
            .map_err(|_| prep_error(format!("{field} is unreadable")))?;
        if metadata.file_type().is_symlink() {
            return Err(prep_error(format!("{field} must not traverse symlinks")));
        }
        if !metadata.is_dir() {
            return Err(prep_error(format!("{field} is not a directory")));
        }
    }
    Ok(())
}

fn path_text<'a>(field: &str, path: &'a Path) -> Result<&'a str, ConfigPrepError> {
    let text = path
        .to_str()
        .ok_or_else(|| prep_error(format!("{field} is not valid UTF-8")))?;
    if text.chars().any(char::is_control) {
        return Err(prep_error(format!("{field} contains control characters")));
    }
    Ok(text)
}

fn model_error_text(error: &super::models::ModelError) -> String {
    error.to_string()
}

fn prep_error(message: impl Into<String>) -> ConfigPrepError {
    ConfigPrepError::new(bounded(message.into()))
}

fn bounded(message: String) -> String {
    let bounded = bound_text(message.trim(), MAX_ERROR_BYTES);
    if bounded.is_empty() {
        "session configuration error".to_owned()
    } else {
        bounded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_basic_string_escapes_quotes_backslashes_controls_and_newlines() {
        assert_eq!(toml_basic_string("plain/path"), "\"plain/path\"");
        assert_eq!(
            toml_basic_string("a\"b\\c\nd\te\r\u{0001}\u{007f}"),
            "\"a\\\"b\\\\c\\nd\\te\\r\\u0001\\u007F\""
        );
    }

    #[test]
    fn render_accepts_quoted_and_backslash_folder_paths() {
        let rendered = render_session_runtime_config(&SessionRuntimeConfigSpec {
            folder_path: Path::new("/var/lib/glue/sessions/quote\"slash\\dir"),
            socket_path: Path::new("/var/lib/glue/run/sessions/demo.sock"),
            session_id: "SA3_130",
            session_slug: "sa3-130",
            credential_hash: "pbkdf2-sha256$1$abcd$ef01",
            supervisor_socket: Path::new("/var/lib/glue/run/supervisor.sock"),
        })
        .expect("render");
        let parsed = Config::from_toml_str(&rendered).expect("valid generated config");
        assert_eq!(
            parsed.state_dir,
            PathBuf::from("/var/lib/glue/sessions/quote\"slash\\dir")
        );
        assert_eq!(
            parsed
                .meetings
                .expect("meetings")
                .credential_hash
                .as_deref(),
            Some("pbkdf2-sha256$1$abcd$ef01")
        );
    }

    #[test]
    fn render_rejects_invalid_values_without_echoing_hash() {
        let secret_hash = "bad hash with spaces";
        let error = render_session_runtime_config(&SessionRuntimeConfigSpec {
            folder_path: Path::new("/var/lib/glue/sessions/demo"),
            socket_path: Path::new("/var/lib/glue/run/sessions/demo.sock"),
            session_id: "SA3_130",
            session_slug: "sa3-130",
            credential_hash: secret_hash,
            supervisor_socket: Path::new("/var/lib/glue/run/supervisor.sock"),
        })
        .unwrap_err();
        assert!(!error.message.contains(secret_hash));
    }
}
