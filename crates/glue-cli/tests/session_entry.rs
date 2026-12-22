//! Offline CLI tests for the `glue meeting --session <id> --config <path>`
//! session process entry preflight and preserved S7-23 admin dispatch.
//!
//! Invalid preflight configurations exit before binding listeners, so no
//! long-lived session server is spawned.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use glue_meetings::folder::MeetingFolder;
use serde_json::json;
use tempfile::TempDir;

const SESSION_ID: &str = "SA3#900";

fn glue(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(args)
        .output()
        .expect("run glue binary")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn create_folder(root: &Path) -> PathBuf {
    let folder = root.join("session-folder");
    let source = root.join("source");
    fs::create_dir_all(&source).expect("create source");
    let config = json!({
        "schema_version": 1,
        "meeting": {
            "id": SESSION_ID,
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": source.to_string_lossy(),
            "username": "anonymous"
        }
    });
    MeetingFolder::create(&folder, config).expect("create meeting folder");
    folder
}

fn session_config(folder: &Path, internal: &Path, extra: &str) -> String {
    format!(
        "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n{extra}",
        folder.display(),
        internal.display()
    )
}

fn write_config(dir: &TempDir, name: &str, text: &str) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, text).expect("write config");
    path
}

fn run_meeting(config: &Path, session_id: &str) -> Output {
    let config_text = config.to_string_lossy().into_owned();
    let args = [
        "meeting",
        "--session",
        session_id,
        "--config",
        config_text.as_str(),
    ];
    glue(&args)
}

#[test]
fn help_and_admin_dispatch_are_preserved() {
    let help = glue(&["meeting", "--help"]);
    assert!(help.status.success(), "{}", stderr(&help));
    let text = stdout(&help);
    assert!(
        text.contains("glue meeting --session <id> --config <session-config>"),
        "{text}"
    );
    assert!(text.contains("commands:"), "{text}");

    let admin_help = glue(&["meeting", "help"]);
    assert!(admin_help.status.success(), "{}", stderr(&admin_help));
    assert!(stdout(&admin_help).contains("glue meeting <command>"));

    let list_without_socket = glue(&["meeting", "list"]);
    assert_eq!(list_without_socket.status.code(), Some(2));
    let error = stderr(&list_without_socket);
    assert!(
        error.contains("missing `-c <supervisor-config>` or `--socket <path>`"),
        "{error}"
    );
}

#[test]
fn rejects_wrong_role_public_listener_and_mismatched_session_without_binding() {
    let dir = tempfile::tempdir().unwrap();
    let folder = create_folder(dir.path());
    let internal = dir.path().join("run/internal.sock");

    // Wrong role.
    let secret = dir.path().join("operator.token");
    fs::write(&secret, "test-token\n").unwrap();
    let hub_config = write_config(
        &dir,
        "hub.toml",
        &format!(
            "role = \"hub\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\n",
            dir.path().join("hub-state").display(),
            dir.path().join("hub-public.sock").display(),
            dir.path().join("hub-internal.sock").display(),
            secret.display()
        ),
    );
    let output = run_meeting(&hub_config, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("expected `session`"),
        "{}",
        stderr(&output)
    );
    assert!(!dir.path().join("hub-internal.sock").exists());

    // Session public_listener is rejected by config validation.
    let public_config = write_config(
        &dir,
        "public.toml",
        &format!(
            "role = \"session\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n",
            folder.display(),
            dir.path().join("public.sock").display(),
            internal.display()
        ),
    );
    let output = run_meeting(&public_config, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("must not configure a public listener"),
        "{}",
        stderr(&output)
    );
    assert!(!internal.exists());

    // Configured [meetings].session_id must match --session exactly.
    let mismatch = write_config(
        &dir,
        "mismatch.toml",
        &session_config(
            &folder,
            &internal,
            "\n[meetings]\nsession_id = \"SA3_900\"\nsession_prefix = \"/sa3-900\"\ncredential_hash = \"test-hash-value\"\n",
        ),
    );
    let output = run_meeting(&mismatch, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("does not match"),
        "{}",
        stderr(&output)
    );
    assert!(!internal.exists());
}

#[test]
fn rejects_invalid_runtime_fields_and_folders_with_safe_errors() {
    let dir = tempfile::tempdir().unwrap();
    let folder = create_folder(dir.path());
    let internal = dir.path().join("run/internal.sock");

    // Invalid prefix.
    let bad_prefix = write_config(
        &dir,
        "prefix.toml",
        &session_config(
            &folder,
            &internal,
            "\n[meetings]\nsession_prefix = \"sa3-900\"\n",
        ),
    );
    let output = run_meeting(&bad_prefix, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("meetings.session_prefix"),
        "{}",
        stderr(&output)
    );
    assert!(!internal.exists());

    // Relative internal listener socket.
    let relative_socket = write_config(
        &dir,
        "relative.toml",
        &format!(
            "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"run/internal.sock\"\n",
            folder.display()
        ),
    );
    let output = run_meeting(&relative_socket, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("internal_listener"),
        "{}",
        stderr(&output)
    );
    assert!(!internal.exists());

    // Relative supervisor sockets in [meetings].
    let relative_supervisor = write_config(
        &dir,
        "relative-supervisor.toml",
        &session_config(
            &folder,
            &internal,
            "\n[meetings]\nsupervisor_socket = \"run/supervisor.sock\"\n",
        ),
    );
    let output = run_meeting(&relative_supervisor, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("meetings.supervisor_socket"),
        "{}",
        stderr(&output)
    );
    assert!(!internal.exists());

    // Missing / unopenable state_dir folder.
    let missing_folder = write_config(
        &dir,
        "missing-folder.toml",
        &session_config(&dir.path().join("no-such-folder"), &internal, ""),
    );
    let output = run_meeting(&missing_folder, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("not an openable meeting folder"),
        "{}",
        stderr(&output)
    );
    assert!(!internal.exists());

    // Missing meeting.json inside an existing directory.
    let empty_folder = dir.path().join("empty-folder");
    fs::create_dir_all(&empty_folder).unwrap();
    let missing_meeting_json = write_config(
        &dir,
        "missing-meeting.toml",
        &session_config(&empty_folder, &internal, ""),
    );
    let output = run_meeting(&missing_meeting_json, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("not an openable meeting folder"),
        "{}",
        stderr(&output)
    );

    // Missing config file.
    let output = run_meeting(&dir.path().join("missing.toml"), SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("failed to read session config"),
        "{}",
        stderr(&output)
    );
    assert!(!internal.exists());
}

#[test]
fn errors_never_echo_credential_hash_and_bad_session_ids_exit_usage() {
    let dir = tempfile::tempdir().unwrap();
    let folder = create_folder(dir.path());
    let internal = dir.path().join("run/internal.sock");

    let secret_hash = "secret hash with spaces";
    let bad_hash = write_config(
        &dir,
        "bad-hash.toml",
        &session_config(
            &folder,
            &internal,
            &format!("\n[meetings]\ncredential_hash = \"{secret_hash}\"\n"),
        ),
    );
    let output = run_meeting(&bad_hash, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    let error = stderr(&output);
    assert!(!error.contains(secret_hash), "{error}");
    assert!(error.contains("credential_hash"), "{error}");
    assert!(!internal.exists());

    let parse_secret = "parse-secret-hash-value";
    let bad_toml = write_config(
        &dir,
        "bad-toml.toml",
        &format!(
            "role = \"session\"\nstate_dir = \"{}\"\n[meetings\ncredential_hash = \"{parse_secret}\"\n",
            folder.display()
        ),
    );
    let output = run_meeting(&bad_toml, SESSION_ID);
    assert_eq!(output.status.code(), Some(1));
    let error = stderr(&output);
    assert!(!error.contains(parse_secret), "{error}");
    assert!(error.contains("invalid TOML"), "{error}");

    let output = glue(&["meeting", "--session", "bad id", "--config", "unused.toml"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("must contain only ASCII letters, digits"),
        "{}",
        stderr(&output)
    );
}
