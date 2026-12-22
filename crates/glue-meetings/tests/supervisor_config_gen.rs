//! Generated session runtime config tests (S7-11).
//!
//! Offline and deterministic: temporary supervisor paths, registry SQLite,
//! synthetic portable meeting folders and fixed credential hashes. No real
//! session processes, sockets or network are used.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::config::{Config, MeetingsPaths, Role};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::supervisor::config::{
    cleanup_generated_config, generated_config_path, GeneratedSessionConfigProvider,
};
use glue_meetings::supervisor::lifecycle::{
    ConfigPrepError, LifecycleError, SessionConfigProvider,
};
use glue_meetings::supervisor::models::{CredentialHash, NewSession, SessionState};
use glue_meetings::supervisor::registry::SupervisorRegistry;
use glue_meetings::supervisor::runtime::SupervisorRuntime;
use serde_json::{json, Value};
use tempfile::tempdir;

const HASH: &str = "pbkdf2-sha256$1$c2FsdA$ZGlnZXN0";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-22T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn meeting_config(id: &str) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": id,
            "title": "Synthetic Fictional Meeting",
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
            "base_path": "/tmp/synthetic-source",
            "username": "anonymous"
        }
    })
}

struct Env {
    dir: tempfile::TempDir,
    paths: MeetingsPaths,
    registry: SupervisorRegistry,
    supervisor_socket: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempdir().expect("tempdir");
        let paths = MeetingsPaths::from_state_dir(&dir.path().join("state"));
        let registry = SupervisorRegistry::open(&paths.registry_path).expect("registry");
        let supervisor_socket = dir.path().join("state/run/supervisor.sock");
        Self {
            dir,
            paths,
            registry,
            supervisor_socket,
        }
    }

    fn provider(&self) -> GeneratedSessionConfigProvider {
        GeneratedSessionConfigProvider::new(
            self.paths.clone(),
            self.registry.clone(),
            self.supervisor_socket.clone(),
        )
    }

    fn folder_path(&self, id: &str) -> PathBuf {
        self.paths.sessions_dir.join(id)
    }

    fn create_folder(&self, id: &str) -> PathBuf {
        let folder = self.folder_path(id);
        MeetingFolder::create(&folder, meeting_config(id)).expect("create folder");
        folder
    }

    fn create_session(
        &self,
        id: &str,
        slug: &str,
        folder: Option<PathBuf>,
        socket: Option<PathBuf>,
        hash: Option<&str>,
    ) -> glue_meetings::supervisor::models::SessionRecord {
        let folder = folder.unwrap_or_else(|| self.folder_path(id));
        let socket = socket.unwrap_or_else(|| {
            self.paths
                .state_dir
                .join(format!("run/sessions/{slug}.sock"))
        });
        let mut input = NewSession::new(id, slug, &folder, &socket);
        if let Some(hash) = hash {
            input = input.with_credential_hash(CredentialHash::new(hash).expect("hash"));
        }
        self.registry
            .create_session(&input, now())
            .expect("session")
    }

    fn valid_session(
        &self,
        id: &str,
        slug: &str,
    ) -> glue_meetings::supervisor::models::SessionRecord {
        self.create_folder(id);
        self.create_session(id, slug, None, None, Some(HASH))
    }

    fn assert_no_temp_files(&self, dir: &Path) {
        let entries = fs::read_dir(dir).expect("read config dir");
        for entry in entries {
            let name = entry.expect("entry").file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.contains(".tmp."),
                "leftover temporary file in {}: {name}",
                dir.display()
            );
        }
    }
}

fn folder_contains(path: &Path, needle: &str) -> bool {
    if path.is_file() {
        return fs::read(path)
            .map(|bytes| {
                bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
            })
            .unwrap_or(false);
    }
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| folder_contains(&entry.path(), needle))
}

#[test]
fn prepared_config_is_written_private_validated_and_outside_portable_folder() {
    let env = Env::new();
    let record = env.valid_session("SA3_130", "sa3-130");
    let provider = env.provider();

    assert!(!format!("{provider:?}").contains(HASH));
    let launch = provider.prepare(&record, now()).expect("prepare");
    let expected_path = env.paths.state_dir.join("run/sessions/sa3-130.toml");
    assert_eq!(launch.config_path, expected_path);
    assert_eq!(provider.config_path_for("sa3-130").unwrap(), expected_path);

    let mode = fs::metadata(&expected_path)
        .expect("generated config metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let text = fs::read_to_string(&expected_path).expect("generated config text");
    let config = Config::from_toml_str(&text).expect("generated config parses and validates");
    assert_eq!(config.role, Role::Session);
    assert_eq!(config.state_dir, record.folder_path);
    assert_eq!(config.internal_listener, record.socket_path);
    assert!(config.public_listener.is_none());
    let meetings = config.meetings.as_ref().expect("meetings section");
    assert_eq!(meetings.session_id.as_deref(), Some("SA3_130"));
    assert_eq!(meetings.session_slug.as_deref(), Some("sa3-130"));
    assert_eq!(meetings.session_prefix.as_deref(), Some("/sa3-130"));
    assert_eq!(meetings.credential_hash.as_deref(), Some(HASH));
    assert_eq!(
        meetings.supervisor_socket.as_deref(),
        Some(env.supervisor_socket.as_path())
    );
    assert_eq!(
        meetings.supervisor_mail_socket.as_deref(),
        Some(env.supervisor_socket.as_path())
    );

    // The portable folder never contains the credential hash.
    assert!(!folder_contains(&record.folder_path, HASH));
    assert!(!format!("{config:?}").contains(HASH));
    assert!(!format!("{meetings:?}").contains(HASH));
    // Hash lives only in the supervisor-generated runtime file and registry DB.
    assert!(text.contains(HASH));
    env.assert_no_temp_files(expected_path.parent().unwrap());
}

#[test]
fn preflight_errors_are_typed_bounded_and_never_echo_hash_or_config_contents() {
    let env = Env::new();

    // Missing credential hash.
    env.create_folder("no-hash");
    let record = env.create_session("no-hash", "no-hash", None, None, None);
    let error = env.provider().prepare(&record, now()).unwrap_err();
    assert!(
        error.message.contains("credential hash is missing"),
        "{error}"
    );

    // Missing folder.
    let record = env.create_session("missing-folder", "missing-folder", None, None, Some(HASH));
    let error = env.provider().prepare(&record, now()).unwrap_err();
    assert!(error.message.contains("folder is missing"), "{error}");

    // Missing meeting.json.
    let missing_config = env.folder_path("empty-folder");
    fs::create_dir_all(&missing_config).unwrap();
    let record = env.create_session(
        "empty-folder",
        "empty-folder",
        Some(missing_config),
        None,
        Some(HASH),
    );
    let error = env.provider().prepare(&record, now()).unwrap_err();
    assert!(error.message.contains("meeting.json"), "{error}");

    // Invalid meeting.json with a secret-looking field value.
    let invalid_folder = env.folder_path("invalid-json");
    fs::create_dir_all(&invalid_folder).unwrap();
    let secret_value = "folder-password-must-not-leak";
    fs::write(
        invalid_folder.join("meeting.json"),
        format!("{{\"schema_version\": 99, \"source\": {{\"password\": \"{secret_value}\"}}}}"),
    )
    .unwrap();
    let record = env.create_session(
        "invalid-json",
        "invalid-json",
        Some(invalid_folder),
        None,
        Some(HASH),
    );
    let error = env.provider().prepare(&record, now()).unwrap_err();
    assert!(error.message.contains("meeting.json is invalid"), "{error}");
    assert!(!error.message.contains(secret_value));
    assert!(!error.message.contains(HASH));

    // Trashed session.
    let record = env.valid_session("trash-me", "trash-me");
    let trash_path = env.paths.trash_dir.join("trash-me-old");
    let trashed = env
        .registry
        .trash_session(&record.id, &trash_path, now())
        .expect("trash");
    let error = env.provider().prepare(&trashed, now()).unwrap_err();
    assert!(error.message.contains("trashed"), "{error}");

    // Session folder outside the sessions root.
    let outside = env.dir.path().join("outside-folder");
    MeetingFolder::create(&outside, meeting_config("outside")).unwrap();
    let record = env.create_session(
        "outside",
        "outside",
        Some(outside.clone()),
        None,
        Some(HASH),
    );
    let error = env.provider().prepare(&record, now()).unwrap_err();
    assert!(
        error.message.contains("outside the sessions root"),
        "{error}"
    );

    // Symlink escape for the session folder itself.
    fs::create_dir_all(&env.paths.sessions_dir).unwrap();
    let link_folder = env.folder_path("symlink-folder");
    std::os::unix::fs::symlink(&outside, &link_folder).unwrap();
    let record = env.create_session(
        "symlink-folder",
        "symlink-folder",
        Some(link_folder),
        None,
        Some(HASH),
    );
    let error = env.provider().prepare(&record, now()).unwrap_err();
    assert!(error.message.contains("symlink"), "{error}");

    // Symlink meeting.json inside an otherwise valid folder.
    let record = env.valid_session("symlink-config", "symlink-config");
    let meeting_json = record.folder_path.join("meeting.json");
    let outside_config = outside.join("meeting.json");
    fs::remove_file(&meeting_json).unwrap();
    std::os::unix::fs::symlink(&outside_config, &meeting_json).unwrap();
    let error = env.provider().prepare(&record, now()).unwrap_err();
    assert!(
        error.message.contains("meeting.json must not be a symlink"),
        "{error}"
    );

    // Bad socket paths: relative, escaping state_dir, or too long.
    let record = env.valid_session("bad-socket", "bad-socket");
    let mut bad = record.clone();
    bad.socket_path = PathBuf::from("relative.sock");
    let error = env.provider().prepare(&bad, now()).unwrap_err();
    assert!(error.message.contains("socket path is invalid"), "{error}");

    let mut bad = record.clone();
    bad.socket_path = env.dir.path().join("elsewhere/session.sock");
    let error = env.provider().prepare(&bad, now()).unwrap_err();
    assert!(error.message.contains("outside state_dir"), "{error}");

    let mut bad = record.clone();
    bad.socket_path = env
        .paths
        .state_dir
        .join(format!("run/sessions/{}.sock", "x".repeat(120)));
    let error = env.provider().prepare(&bad, now()).unwrap_err();
    assert!(error.message.contains("socket path is invalid"), "{error}");

    // Never echo the credential hash.
    assert!(!error.message.contains(HASH));
}

#[test]
fn provider_creates_socket_and_config_parent_dirs() {
    let env = Env::new();
    let record = env.valid_session("parent-dirs", "parent-dirs");
    let run_dir = env.paths.state_dir.join("run");
    assert!(!run_dir.exists());
    let launch = env.provider().prepare(&record, now()).expect("prepare");
    assert!(launch.config_path.is_file());
    assert!(record.socket_path.parent().unwrap().is_dir());
}

#[test]
fn stale_config_is_overwritten_atomically_and_failures_leave_it_untouched() {
    let env = Env::new();
    let record = env.valid_session("stale", "stale");
    let provider = env.provider();
    let target = generated_config_path(&env.paths, "stale").unwrap();
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, "role = \"session\"\nstale = true\n").unwrap();

    let launch = provider.prepare(&record, now()).expect("prepare");
    assert_eq!(launch.config_path, target);
    let text = fs::read_to_string(&target).unwrap();
    assert!(!text.contains("stale = true"));
    assert!(Config::from_toml_str(&text).is_ok());
    let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    env.assert_no_temp_files(target.parent().unwrap());

    // A failed prepare (invalid meeting.json) leaves the previous generated
    // config unchanged.
    let previous = text;
    fs::write(record.folder_path.join("meeting.json"), "{broken").unwrap();
    let error = provider.prepare(&record, now()).unwrap_err();
    assert!(error.message.contains("meeting.json is invalid"), "{error}");
    assert_eq!(fs::read_to_string(&target).unwrap(), previous);

    // A directory at the destination fails safely and leaves no temp files.
    let record = env.valid_session("dir-target", "dir-target");
    let target = generated_config_path(&env.paths, "dir-target").unwrap();
    fs::create_dir_all(&target).unwrap();
    let error = provider.prepare(&record, now()).unwrap_err();
    assert!(error.message.contains("directory"), "{error}");
    assert!(target.is_dir());
    env.assert_no_temp_files(target.parent().unwrap());

    // A symlink at the destination is rejected rather than followed.
    let record = env.valid_session("symlink-target", "symlink-target");
    let target = generated_config_path(&env.paths, "symlink-target").unwrap();
    let outside_target = env.dir.path().join("outside-target.toml");
    fs::write(&outside_target, "untouched").unwrap();
    std::os::unix::fs::symlink(&outside_target, &target).unwrap();
    let error = provider.prepare(&record, now()).unwrap_err();
    assert!(error.message.contains("symlink"), "{error}");
    assert_eq!(fs::read_to_string(&outside_target).unwrap(), "untouched");
}

#[test]
fn cleanup_generated_config_removes_only_generated_files() {
    let env = Env::new();
    let record = env.valid_session("cleanup", "cleanup");
    let launch = env.provider().prepare(&record, now()).expect("prepare");
    assert!(launch.config_path.is_file());

    assert!(cleanup_generated_config(&env.paths, "cleanup").unwrap());
    assert!(!launch.config_path.exists());
    assert!(!cleanup_generated_config(&env.paths, "cleanup").unwrap());

    let error = cleanup_generated_config(&env.paths, "../bad").unwrap_err();
    assert!(!error.message.contains(HASH));

    // A symlink or directory at the generated path is not followed/removed.
    let target = generated_config_path(&env.paths, "cleanup-link").unwrap();
    let outside = env.dir.path().join("cleanup-outside");
    fs::write(&outside, "keep").unwrap();
    std::os::unix::fs::symlink(&outside, &target).unwrap();
    let error = cleanup_generated_config(&env.paths, "cleanup-link").unwrap_err();
    assert!(error.message.contains("symlink"), "{error}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
}

#[test]
fn default_runtime_uses_generated_provider_for_from_config_and_from_paths() {
    let dir = tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let internal_listener = state_dir.join("run/supervisor.sock");
    let config_text = format!(
        "role = \"meetings-supervisor\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        state_dir.display(),
        internal_listener.display()
    );
    let config = Config::from_toml_str(&config_text).expect("supervisor config");
    let runtime = SupervisorRuntime::from_config(&config).expect("runtime from config");
    let paths = runtime.paths().clone();
    let folder = paths.sessions_dir.join("SA3_130");
    MeetingFolder::create(&folder, meeting_config("SA3_130")).unwrap();
    let socket = paths.state_dir.join("run/sessions/sa3-130.sock");
    let record = runtime
        .registry()
        .create_session(
            &NewSession::new("SA3_130", "sa3-130", &folder, &socket)
                .with_credential_hash(CredentialHash::new(HASH).unwrap()),
            now(),
        )
        .unwrap();
    let launch = runtime
        .lifecycle()
        .config_provider()
        .prepare(&record, now())
        .expect("default provider prepare");
    assert_eq!(
        launch.config_path,
        paths.state_dir.join("run/sessions/sa3-130.toml")
    );
    let text = fs::read_to_string(&launch.config_path).unwrap();
    let generated = Config::from_toml_str(&text).expect("generated config");
    let meetings = generated.meetings.expect("meetings");
    assert_eq!(
        meetings.supervisor_socket.as_deref(),
        Some(internal_listener.as_path())
    );
    assert_eq!(
        meetings.supervisor_mail_socket.as_deref(),
        Some(internal_listener.as_path())
    );
    assert_eq!(meetings.credential_hash.as_deref(), Some(HASH));
    assert_eq!(generated.internal_listener, socket);

    // Lifecycle uses the generated provider: a missing credential fails the
    // preflight visibly without spawning and without a restart schedule or
    // credential leak.
    let failed_folder = paths.sessions_dir.join("no-cred");
    MeetingFolder::create(&failed_folder, meeting_config("no-cred")).unwrap();
    let failed_socket = paths.state_dir.join("run/sessions/no-cred.sock");
    runtime
        .registry()
        .create_session(
            &NewSession::new("no-cred", "no-cred", &failed_folder, &failed_socket),
            now(),
        )
        .unwrap();
    let error = runtime.lifecycle().spawn_session("no-cred").unwrap_err();
    match error {
        LifecycleError::ConfigError { message, .. } => {
            assert!(message.contains("credential hash is missing"), "{message}");
            assert!(!message.contains(HASH));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let failed = runtime.registry().get_session("no-cred").unwrap().unwrap();
    assert_eq!(failed.state, SessionState::Failed);
    assert!(failed.next_restart_at.is_none());
    assert!(failed.last_error.is_some_and(|error| !error.contains(HASH)));
    runtime.shutdown();

    // `from_paths` derives `<state_dir>/run/supervisor.sock` for generated
    // supervisor socket fields.
    let from_paths_paths = MeetingsPaths::from_state_dir(&dir.path().join("paths-state"));
    let runtime_from_paths = SupervisorRuntime::from_paths(&from_paths_paths).expect("from paths");
    let folder = from_paths_paths.sessions_dir.join("path-session");
    MeetingFolder::create(&folder, meeting_config("path-session")).unwrap();
    let socket = from_paths_paths
        .state_dir
        .join("run/sessions/path-session.sock");
    let record = runtime_from_paths
        .registry()
        .create_session(
            &NewSession::new("path-session", "path-session", &folder, &socket)
                .with_credential_hash(CredentialHash::new(HASH).unwrap()),
            now(),
        )
        .unwrap();
    let launch = runtime_from_paths
        .lifecycle()
        .config_provider()
        .prepare(&record, now())
        .expect("from_paths default provider prepare");
    let text = fs::read_to_string(&launch.config_path).unwrap();
    let generated = Config::from_toml_str(&text).expect("generated config");
    let meetings = generated.meetings.expect("meetings");
    assert_eq!(
        meetings.supervisor_socket.as_deref(),
        Some(
            from_paths_paths
                .state_dir
                .join("run/supervisor.sock")
                .as_path()
        )
    );
    runtime_from_paths.shutdown();
}

#[test]
fn render_helper_escapes_toml_and_rejects_unvalidated_input() {
    use glue_meetings::supervisor::config::{
        render_session_runtime_config, SessionRuntimeConfigSpec,
    };

    let hash = "pbkdf2-sha256$1$c2FsdA$ZGlnZXN0";
    let spec = SessionRuntimeConfigSpec {
        folder_path: Path::new("/tmp/quote\"dir/back\\slash"),
        socket_path: Path::new("/tmp/run/sessions/slug.sock"),
        session_id: "SA3_130",
        session_slug: "sa3-130",
        credential_hash: hash,
        supervisor_socket: Path::new("/tmp/run/supervisor.sock"),
    };
    let rendered = render_session_runtime_config(&spec).expect("render");
    let parsed = Config::from_toml_str(&rendered).expect("parse rendered");
    assert_eq!(
        parsed.state_dir,
        PathBuf::from("/tmp/quote\"dir/back\\slash")
    );
    assert_eq!(
        parsed.meetings.unwrap().credential_hash.as_deref(),
        Some(hash)
    );

    let mut bad = spec;
    bad.credential_hash = "bad hash value";
    let error: ConfigPrepError = render_session_runtime_config(&bad).unwrap_err();
    assert!(!error.message.contains("bad hash value"));
}
