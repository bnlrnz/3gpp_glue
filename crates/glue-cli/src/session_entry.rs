//! Preflight for the `glue meeting --session <id> --config <path>` session
//! process entry (S7-11).
//!
//! This mode is spawned by the supervisor with a generated session runtime
//! config. Preflight never prints or logs the credential hash or config
//! contents. Errors are bounded and truncate/sanitize unsafe input.

use std::path::{Component, Path};

use glue_core::config::{
    Config, ConfigError, MeetingsConfig, Role, ValidationErrors, MAX_CREDENTIAL_HASH_BYTES,
    MAX_SESSION_SLUG_BYTES,
};
use glue_meetings::folder::{MeetingFolder, MeetingFolderError};

use crate::CliError;

/// Loads a session runtime configuration, sanitizing TOML parse errors so
/// config contents (including a credential hash) are never echoed.
pub(crate) fn load_session_config(path: &Path) -> Result<Config, CliError> {
    match Config::load(path) {
        Ok(config) => Ok(config),
        Err(ConfigError::Read { source, .. }) => Err(CliError::Runtime(format!(
            "failed to read session config `{}`: {}",
            bounded(&path.to_string_lossy(), 256),
            bounded(&source.to_string(), 200)
        ))),
        Err(ConfigError::Parse { .. }) => Err(CliError::Runtime(format!(
            "failed to parse session config `{}`: invalid TOML",
            bounded(&path.to_string_lossy(), 256)
        ))),
        Err(ConfigError::Validation(errors)) => Err(CliError::Runtime(format!(
            "invalid session config `{}`: {}",
            bounded(&path.to_string_lossy(), 256),
            sanitize_validation(&errors)
        ))),
        Err(ConfigError::UnknownRole(_)) => Err(CliError::Runtime(format!(
            "invalid session config `{}`: unknown role",
            bounded(&path.to_string_lossy(), 256)
        ))),
        Err(ConfigError::InvalidSecretRef(_)) | Err(ConfigError::Secret { .. }) => {
            Err(CliError::Runtime(format!(
                "invalid session config `{}`: invalid secret reference",
                bounded(&path.to_string_lossy(), 256)
            )))
        }
    }
}

/// Validates a session runtime config before binding listeners or serving.
///
/// Checks role `session`, no public listener, `internal_listener` as an
/// absolute Unix socket path, exact `[meetings].session_id` match when set,
/// session runtime fields when present, and that `state_dir` opens as an
/// existing portable meeting folder.
pub(crate) fn preflight_session_config(
    config: &Config,
    requested_session: &str,
) -> Result<(), CliError> {
    if config.role != Role::Session {
        return Err(CliError::Runtime(format!(
            "session config has role `{}`, expected `session`",
            config.role
        )));
    }
    crate::validate_session_id(requested_session)?;
    if config.public_listener.is_some() {
        return Err(CliError::Runtime(
            "session configuration must not set `public_listener`".to_owned(),
        ));
    }
    validate_unix_socket_path("internal_listener", &config.internal_listener)?;
    if let Some(meetings) = &config.meetings {
        validate_session_meetings(meetings, requested_session)?;
    }
    MeetingFolder::open(&config.state_dir).map_err(|error| {
        CliError::Runtime(format!(
            "session state_dir `{}` is not an openable meeting folder: {}",
            bounded(&config.state_dir.to_string_lossy(), 256),
            classify_folder_error(&error)
        ))
    })?;
    Ok(())
}

fn validate_session_meetings(
    meetings: &MeetingsConfig,
    requested_session: &str,
) -> Result<(), CliError> {
    if let Some(session_id) = &meetings.session_id {
        if session_id != requested_session {
            return Err(CliError::Runtime(format!(
                "`[meetings].session_id` `{}` does not match `--session` `{}`",
                bounded(session_id, 128),
                bounded(requested_session, 128)
            )));
        }
    }
    if let Some(prefix) = &meetings.session_prefix {
        validate_session_prefix(prefix)?;
    }
    if let Some(credential_hash) = &meetings.credential_hash {
        validate_credential_hash_present(credential_hash)?;
    }
    if let Some(socket) = &meetings.supervisor_socket {
        validate_unix_socket_path("meetings.supervisor_socket", socket)?;
    }
    if let Some(socket) = &meetings.supervisor_mail_socket {
        validate_unix_socket_path("meetings.supervisor_mail_socket", socket)?;
    }
    Ok(())
}

fn validate_session_prefix(prefix: &str) -> Result<(), CliError> {
    if prefix.is_empty() {
        return Err(CliError::Runtime(
            "`[meetings].session_prefix` must not be empty".to_owned(),
        ));
    }
    let Some(segment) = prefix.strip_prefix('/') else {
        return Err(CliError::Runtime(
            "`[meetings].session_prefix` must start with `/`".to_owned(),
        ));
    };
    if segment.is_empty() || segment.contains('/') {
        return Err(CliError::Runtime(
            "`[meetings].session_prefix` must be a single path segment after `/`".to_owned(),
        ));
    }
    if segment.len() > MAX_SESSION_SLUG_BYTES {
        return Err(CliError::Runtime(format!(
            "`[meetings].session_prefix` segment must be at most {MAX_SESSION_SLUG_BYTES} bytes"
        )));
    }
    if !segment
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(CliError::Runtime(
            "`[meetings].session_prefix` segment must contain only ASCII letters, digits, `-` or `_`"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_credential_hash_present(value: &str) -> Result<(), CliError> {
    if value.is_empty() {
        return Err(CliError::Runtime(
            "`[meetings].credential_hash` must not be empty".to_owned(),
        ));
    }
    if value.len() > MAX_CREDENTIAL_HASH_BYTES {
        return Err(CliError::Runtime(format!(
            "`[meetings].credential_hash` must be at most {MAX_CREDENTIAL_HASH_BYTES} bytes"
        )));
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(CliError::Runtime(
            "`[meetings].credential_hash` must not contain whitespace or control characters"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_unix_socket_path(field: &str, path: &Path) -> Result<(), CliError> {
    let text = path.to_str().ok_or_else(|| {
        CliError::Runtime(format!(
            "session configuration `{field}` must be a valid UTF-8 absolute Unix socket path"
        ))
    })?;
    if text.is_empty() || !path.is_absolute() {
        return Err(CliError::Runtime(format!(
            "session configuration `{field}` must be an absolute Unix socket path"
        )));
    }
    if text.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(CliError::Runtime(format!(
            "session configuration `{field}` must not contain control characters"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(CliError::Runtime(format!(
            "session configuration `{field}` must not contain `.` or `..` components"
        )));
    }
    Ok(())
}

fn classify_folder_error(error: &MeetingFolderError) -> &'static str {
    match error {
        MeetingFolderError::Config(_) => "invalid meeting.json",
        MeetingFolderError::Db(_) => "meeting database error",
        MeetingFolderError::Fs(_) => "filesystem error",
        MeetingFolderError::NotFound { .. } => "folder not found",
        MeetingFolderError::NotADirectory { .. } => "not a directory",
        MeetingFolderError::NotEmpty { .. } => "directory is not empty",
        MeetingFolderError::MissingConfig { .. } => "missing meeting.json",
        MeetingFolderError::Symlink { .. } => "symlink rejected",
        MeetingFolderError::Io { .. } => "I/O error",
    }
}

fn sanitize_validation(errors: &ValidationErrors) -> String {
    let mut parts = Vec::new();
    for issue in errors.issues().iter().take(8) {
        parts.push(format!(
            "{}: {}",
            bounded(&issue.field, 64),
            bounded(&issue.message, 200)
        ));
    }
    if errors.issues().len() > 8 {
        parts.push(format!("and {} more", errors.issues().len() - 8));
    }
    if parts.is_empty() {
        "configuration validation failed".to_owned()
    } else {
        parts.join("; ")
    }
}

fn bounded(raw: &str, max_bytes: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use chrono::{DateTime, Utc};
    use glue_core::config::MeetingsPaths;
    use glue_meetings::config::MeetingConfig;
    use glue_meetings::supervisor::config::GeneratedSessionConfigProvider;
    use glue_meetings::supervisor::lifecycle::SessionConfigProvider;
    use glue_meetings::supervisor::models::{CredentialHash, NewSession};
    use glue_meetings::supervisor::registry::SupervisorRegistry;
    use tempfile::tempdir;

    const HASH: &str = "pbkdf2-sha256$1$c2FsdA$ZGlnZXN0";
    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-22T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn error_text(error: &CliError) -> String {
        match error {
            CliError::Runtime(message) | CliError::Usage(message) => message.clone(),
            CliError::Help => "help".to_owned(),
            CliError::Exit(code) => code.to_string(),
        }
    }

    fn create_folder(root: &Path, meeting_id: &str) -> PathBuf {
        let folder_root = root.join("folder");
        let config = serde_json::json!({
            "schema_version": 1,
            "meeting": {
                "id": meeting_id,
                "title": "Synthetic Session",
                "timezone": "UTC",
                "days": ["2026-12-22"],
                "hours": {"start": "09:00", "end": "18:00"},
                "tdoc_series_prefix": "S3-26"
            },
            "source": {
                "kind": "local",
                "protocol": "ftp",
                "host": "local.invalid",
                "port": 21,
                "base_path": folder_root.join("source").to_string_lossy(),
                "username": "anonymous"
            }
        });
        MeetingFolder::create(&folder_root, config).expect("create meeting folder");
        folder_root
    }

    fn generated_config(root: &Path, session_id: &str) -> (PathBuf, String) {
        let state_dir = root.join("supervisor");
        let paths = MeetingsPaths::from_state_dir(&state_dir);

        fs::create_dir_all(&paths.sessions_dir).unwrap();
        let registry = SupervisorRegistry::open(&paths.registry_path).unwrap();
        // Build a folder under the resolved sessions root.
        let folder_root = paths.sessions_dir.join(session_id);
        let config = serde_json::json!({
            "schema_version": 1,
            "meeting": {
                "id": session_id,
                "title": "Synthetic Session",
                "timezone": "UTC",
                "days": ["2026-12-22"],
                "hours": {"start": "09:00", "end": "18:00"},
                "tdoc_series_prefix": "S3-26"
            },
            "source": {
                "kind": "local",
                "protocol": "ftp",
                "host": "local.invalid",
                "port": 21,
                "base_path": root.join("source").to_string_lossy(),
                "username": "anonymous"
            }
        });
        fs::create_dir_all(root.join("source")).unwrap();
        MeetingFolder::create(&folder_root, config).expect("create session folder");
        let socket = paths.state_dir.join("run/sessions/sa3-130.sock");
        let input = NewSession::new(session_id, "sa3-130", &folder_root, &socket)
            .with_credential_hash(CredentialHash::new(HASH).unwrap());
        let record = registry.create_session(&input, fixed_now()).unwrap();
        let provider = GeneratedSessionConfigProvider::new(
            paths,
            registry,
            state_dir.join("run/supervisor.sock"),
        );
        let launch = provider
            .prepare(&record, fixed_now())
            .expect("prepare config");
        let text = fs::read_to_string(&launch.config_path).unwrap();
        (folder_root, text)
    }

    fn session_config_toml(folder: &Path, socket: &Path, extra: &str) -> String {
        format!(
            "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n{extra}",
            folder.display(),
            socket.display()
        )
    }

    #[test]
    fn accepts_generated_session_config_after_preflight() {
        let dir = tempdir().unwrap();
        let (folder, text) = generated_config(dir.path(), "SA3_130");
        let config = Config::from_toml_str(&text).expect("generated config parses");
        assert_eq!(config.role, Role::Session);
        assert_eq!(config.state_dir, folder);
        assert!(preflight_session_config(&config, "SA3_130").is_ok());
        assert!(MeetingConfig::load_path(folder.join("meeting.json")).is_ok());
    }

    #[test]
    fn rejects_mismatched_session_prefix_and_missing_folder() {
        let dir = tempdir().unwrap();
        let folder = create_folder(dir.path(), "SA3#900");
        let socket = dir.path().join("run/internal.sock");

        let valid = session_config_toml(
            &folder,
            &socket,
            "\n[meetings]\nsession_id = \"SA3#900\"\nsession_prefix = \"/sa3\"\ncredential_hash = \"hash\"\n",
        );
        let config = Config::from_toml_str(&valid).unwrap();
        assert!(preflight_session_config(&config, "SA3#900").is_ok());
        let mismatch = preflight_session_config(&config, "SA3_130").unwrap_err();
        assert!(
            error_text(&mismatch).contains("does not match"),
            "{mismatch:?}"
        );

        let bad_prefix =
            session_config_toml(&folder, &socket, "\n[meetings]\nsession_prefix = \"sa3\"\n");
        assert!(Config::from_toml_str(&bad_prefix).is_err());

        let mut config =
            Config::from_toml_str(&session_config_toml(&folder, &socket, "\n[meetings]\n"))
                .unwrap();
        config.meetings.as_mut().unwrap().session_prefix = Some("sa3".to_owned());
        let error = preflight_session_config(&config, "SA3#900").unwrap_err();
        assert!(error_text(&error).contains("start with `/`"), "{error:?}");

        config.meetings.as_mut().unwrap().session_prefix = None;
        config.state_dir = dir.path().join("missing");
        let error = preflight_session_config(&config, "SA3#900").unwrap_err();
        assert!(error_text(&error).contains("not an openable"), "{error:?}");
    }

    #[test]
    fn rejects_relative_socket_and_does_not_echo_hash() {
        let dir = tempdir().unwrap();
        let folder = create_folder(dir.path(), "SA3#900");
        let socket = dir.path().join("run/internal.sock");

        let mut config = Config::from_toml_str(&session_config_toml(&folder, &socket, "")).unwrap();
        config.meetings = Some(MeetingsConfig {
            credential_hash: Some("secret hash value".to_owned()),
            ..MeetingsConfig::default()
        });
        let error = preflight_session_config(&config, "SA3#900").unwrap_err();
        assert!(!error_text(&error).contains("secret hash value"));

        config.meetings = Some(MeetingsConfig {
            session_prefix: Some("/bad/prefix".to_owned()),
            ..MeetingsConfig::default()
        });
        let error = preflight_session_config(&config, "SA3#900").unwrap_err();
        assert!(
            error_text(&error).contains("single path segment"),
            "{error:?}"
        );

        let mut config = Config::from_toml_str(&session_config_toml(&folder, &socket, "")).unwrap();
        config.internal_listener = PathBuf::from("relative/internal.sock");
        let error = preflight_session_config(&config, "SA3#900").unwrap_err();
        assert!(
            error_text(&error).contains("absolute Unix socket"),
            "{error:?}"
        );

        config.internal_listener = socket.clone();
        config.public_listener = Some(glue_core::config::ListenerSpec::Unix(
            dir.path().join("run/public.sock"),
        ));
        let error = preflight_session_config(&config, "SA3#900").unwrap_err();
        assert!(error_text(&error).contains("public_listener"), "{error:?}");
    }

    #[test]
    fn sanitized_loader_hides_parse_contents_and_invalid_hash() {
        let dir = tempdir().unwrap();
        let folder = create_folder(dir.path(), "SA3#900");
        let secret_hash = "secret-hash-value-not-to-print";
        let parse_bad = dir.path().join("parse-bad.toml");
        fs::write(
            &parse_bad,
            format!(
                "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n[meetings\ncredential_hash = \"{secret_hash}\"\n",
                folder.display(),
                dir.path().join("run/internal.sock").display()
            ),
        )
        .unwrap();
        let error = load_session_config(&parse_bad).unwrap_err();
        let text = error_text(&error);
        assert!(!text.contains(secret_hash), "{text}");
        assert!(text.contains("invalid TOML"), "{text}");

        let bad_hash = dir.path().join("bad-hash.toml");
        let spaced_hash = "secret hash with spaces";
        fs::write(
            &bad_hash,
            format!(
                "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n\n[meetings]\ncredential_hash = \"{}\"\n",
                folder.display(),
                dir.path().join("run/internal.sock").display(),
                spaced_hash
            ),
        )
        .unwrap();
        let error = load_session_config(&bad_hash).unwrap_err();
        let text = error_text(&error);
        assert!(!text.contains(spaced_hash), "{text}");
        assert!(text.contains("credential_hash"), "{text}");
    }
}
