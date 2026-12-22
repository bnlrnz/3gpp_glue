//! Offline tests for session-side shared-mail settings helpers (S7-22):
//! `settings::update_mail_sources` persistence/validation and
//! `consumer::load_central_mail_state` cursor-state reads.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::consumer::{
    load_central_mail_state, CentralMailCursorState, CENTRAL_MAIL_STATE_KEY,
    CENTRAL_MAIL_STATE_VERSION,
};
use glue_meetings::policy::TagMatchMode;
use glue_meetings::settings::{update_mail_sources, SettingsError};
use rusqlite::params;
use serde_json::{json, Value};
use tempfile::tempdir;

fn meeting_config(source_root: &Path, mail_sources: &[&str]) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#900",
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "hours": {"start": "09:00", "end": "18:00"},
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": source_root.to_string_lossy(),
            "username": "anonymous"
        },
        "mail_sources": mail_sources,
        "poll": {"meeting_interval_s": 45},
        "custom_unknown": {"keep": true, "nested": [1, 2, 3]}
    })
}

fn make_folder(root: &Path, source_root: &Path, mail_sources: &[&str]) -> MeetingFolder {
    fs::create_dir_all(source_root).expect("source root");
    MeetingFolder::create(root, meeting_config(source_root, mail_sources))
        .expect("create meeting folder")
}

fn read_meeting_json(folder: &MeetingFolder) -> Value {
    let text = fs::read_to_string(folder.config_path()).expect("read meeting.json");
    serde_json::from_str(&text).expect("meeting.json JSON")
}

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn write_meta(folder: &MeetingFolder, value: &str) {
    let database = folder.open_db().expect("open db");
    let connection = database.connect().expect("connect");
    connection
        .execute(
            "INSERT INTO meeting_meta(key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![CENTRAL_MAIL_STATE_KEY, value],
        )
        .expect("write meeting_meta");
}

#[test]
fn update_mail_sources_persists_selection_preserves_unknown_keys_and_mode_0600() {
    let dir = tempdir().expect("tempdir");
    let source_root = dir.path().join("source");
    let root = dir.path().join("SA3-900");
    let folder = make_folder(&root, &source_root, &[]);
    assert_eq!(mode_bits(&folder.config_path()), 0o600);

    let updated = update_mail_sources(&folder, &["alpha".to_owned(), "beta".to_owned()])
        .expect("update mail sources");
    assert_eq!(updated.config.mail_sources, vec!["alpha", "beta"]);

    let persisted = read_meeting_json(&folder);
    assert_eq!(persisted["mail_sources"], json!(["alpha", "beta"]));
    assert_eq!(
        persisted["custom_unknown"],
        json!({"keep": true, "nested": [1, 2, 3]})
    );
    assert_eq!(persisted["meeting"]["id"], "SA3#900");
    assert_eq!(persisted["poll"]["meeting_interval_s"], 45);
    assert_eq!(mode_bits(&folder.config_path()), 0o600);

    // A fresh folder load sees the persisted selection.
    let reopened = MeetingFolder::open(&root).expect("reopen folder");
    assert_eq!(reopened.config().mail_sources, vec!["alpha", "beta"]);

    // Empty selection clears the explicit selection (default all enabled).
    let cleared = update_mail_sources(&folder, &[]).expect("clear mail sources");
    assert!(cleared.config.mail_sources.is_empty());
    let persisted = read_meeting_json(&folder);
    assert_eq!(persisted["mail_sources"], json!([]));
    assert_eq!(
        persisted["custom_unknown"],
        json!({"keep": true, "nested": [1, 2, 3]})
    );
    assert_eq!(mode_bits(&folder.config_path()), 0o600);
}

#[test]
fn update_mail_sources_rejects_invalid_duplicate_and_reserved_names_without_writing() {
    let dir = tempdir().expect("tempdir");
    let source_root = dir.path().join("source");
    let root = dir.path().join("SA3-900");
    let folder = make_folder(&root, &source_root, &["alpha"]);
    let before = fs::read(folder.config_path()).expect("read before");

    for bad in [
        vec!["bad name".to_owned()],
        vec!["alpha".to_owned(), "alpha".to_owned()],
        vec!["all".to_owned()],
        vec!["..".to_owned()],
        vec![String::new()],
        vec!["a".repeat(65)],
    ] {
        let error = update_mail_sources(&folder, &bad).expect_err("must reject");
        assert!(
            matches!(error, SettingsError::Config(_)),
            "unexpected error for {bad:?}: {error}"
        );
        assert_eq!(
            fs::read(folder.config_path()).expect("read after"),
            before,
            "invalid update must not touch meeting.json"
        );
    }
}

#[test]
fn load_central_mail_state_reads_valid_state_and_reports_missing_or_malformed() {
    let dir = tempdir().expect("tempdir");
    let source_root = dir.path().join("source");
    let root = dir.path().join("SA3-900");
    let folder = make_folder(&root, &source_root, &["alpha"]);

    assert!(load_central_mail_state(&folder)
        .expect("missing state")
        .is_none());

    let state = CentralMailCursorState {
        version: CENTRAL_MAIL_STATE_VERSION,
        fingerprint: "fingerprint-1".to_owned(),
        mode: TagMatchMode::FirstDetected,
        explicit_selection: true,
        selection_sources: vec!["alpha".to_owned()],
        selected_sources: vec!["alpha".to_owned()],
        cursors: [("SA3#900".to_owned(), 7i64)].into_iter().collect(),
        last_run_at: Some("2026-10-16T12:00:00.000000Z".to_owned()),
    };
    write_meta(
        &folder,
        &serde_json::to_string(&state).expect("encode state"),
    );
    let loaded = load_central_mail_state(&folder)
        .expect("load state")
        .expect("state present");
    assert_eq!(loaded, state);

    write_meta(&folder, "{not valid json");
    let error = load_central_mail_state(&folder).expect_err("malformed state");
    assert!(
        matches!(
            error,
            glue_meetings::mail::consumer::CentralMailConsumerError::Json(_)
        ),
        "unexpected error: {error}"
    );
}
