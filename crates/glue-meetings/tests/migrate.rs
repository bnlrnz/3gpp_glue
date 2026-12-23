//! Offline migration tests for legacy Mirko meeting folders.

use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use glue_core::config::Config;
use glue_core::migrate::CopyStatus;
use glue_meetings::db::open_mirko_db_read_only;
use glue_meetings::folder::{MeetingFolder, CONFIG_FILENAME, DATABASE_FILENAME};
use glue_meetings::mail::sources::list_sources;
use glue_meetings::mail::store::CentralMailStore;
use glue_meetings::migrate::{migrate_meetings, MeetingsMigrationOptions};
use glue_meetings::supervisor::credentials::verify_session_password;
use glue_meetings::supervisor::registry::SupervisorRegistry;
use serde_json::{json, Value};
use tempfile::tempdir;

fn supervisor_config(root: &Path) -> Config {
    let state_dir = root.join("target-state");
    let internal = root.join("run/supervisor.sock");
    let toml = format!(
        r#"role = "meetings-supervisor"
state_dir = "{}"
internal_listener = "{}"

[meetings]
max_sessions = 4
"#,
        state_dir.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("valid supervisor config")
}

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-23T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn write_legacy_mirko(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let meetings = root.join("mirko/meetings");
    let folder = meetings.join("SA3-130");
    fs::create_dir_all(&folder).unwrap();
    let mailbox = root.join("legacy-mail.mbox");
    fs::write(
        &mailbox,
        b"From sender@example.invalid Thu Jan  1 00:00:00 2026\n",
    )
    .unwrap();
    let config = json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#130",
            "title": "SA3#130 Prague",
            "timezone": "Europe/Prague",
            "days": ["2026-10-12", "2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "127.0.0.1",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        },
        "mail": { "kind": "mbox", "path": mailbox.to_string_lossy() }
    });
    MeetingFolder::create(&folder, config).unwrap();
    fs::write(folder.join("cache/blobs/blob-a"), b"blob bytes").unwrap();
    fs::write(folder.join("cache/mirror/doc.pdf"), b"mirror bytes").unwrap();
    fs::write(
        folder.join("imports/TDoc_List_Meeting_SA3#130.xlsx"),
        b"xlsx bytes",
    )
    .unwrap();
    (root.join("mirko"), folder)
}

#[test]
fn migrate_meetings_imports_folder_registers_session_and_migrates_mail_settings() {
    let dir = tempdir().unwrap();
    let config = supervisor_config(dir.path());
    let (source_root, source_folder) = write_legacy_mirko(dir.path());
    let source_config_before = fs::read(source_folder.join(CONFIG_FILENAME)).unwrap();

    let mut options = MeetingsMigrationOptions::with_source_root(&source_root);
    options.dry_run = true;
    options.now = Some(fixed_now());
    let plan = migrate_meetings(&config, &options).unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.sessions.len(), 1);
    let planned = &plan.sessions[0];
    assert_eq!(planned.id, "SA3-130");
    assert_eq!(planned.slug, "sa3-130");
    assert_eq!(planned.share_path, "/sa3-130/");
    assert_eq!(planned.one_time_password, None);
    assert!(planned.files.planned >= 4);
    assert_eq!(planned.database.status, CopyStatus::WouldCopy);
    let paths = glue_core::config::MeetingsPaths::from_config(&config);
    assert!(!paths.state_dir.exists());
    assert!(!paths.sessions_dir.join("SA3-130").exists());

    options.dry_run = false;
    let report = migrate_meetings(&config, &options).unwrap();
    assert_eq!(report.sessions.len(), 1);
    let session = &report.sessions[0];
    assert_eq!(session.id, "SA3-130");
    assert_eq!(session.slug, "sa3-130");
    assert_eq!(session.display_name.as_deref(), Some("SA3#130 Prague"));
    assert_eq!(session.meeting_tags, vec!["SA3#130".to_owned()]);
    assert_eq!(session.files.copied, session.files.planned);
    assert_eq!(session.database.status, CopyStatus::Copied);
    assert!(!session.mail_sources.is_empty());
    let password = session
        .one_time_password
        .clone()
        .expect("one-time password on real migration");
    assert_eq!(password.len(), 24);
    assert_eq!(session.folder_path, paths.sessions_dir.join("SA3-130"));
    assert!(session.folder_path.join("cache/blobs/blob-a").is_file());
    assert!(session.folder_path.join("cache/mirror/doc.pdf").is_file());
    assert!(session
        .folder_path
        .join("imports/TDoc_List_Meeting_SA3#130.xlsx")
        .is_file());
    assert!(session.folder_path.join(DATABASE_FILENAME).is_file());
    // The copied folder opens and holds a valid current-schema Mirko DB.
    let _conn = open_mirko_db_read_only(session.folder_path.join(DATABASE_FILENAME)).unwrap();
    let opened = MeetingFolder::open(&session.folder_path).unwrap();
    assert_eq!(opened.config().meeting.id, "SA3#130");

    // Legacy mail block is preserved verbatim and `mail_sources` is added on
    // the migrated config only.
    let migrated_json: Value =
        serde_json::from_slice(&fs::read(session.folder_path.join(CONFIG_FILENAME)).unwrap())
            .unwrap();
    assert_eq!(migrated_json["mail"]["kind"], json!("mbox"));
    assert_eq!(migrated_json["mail_sources"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read(source_folder.join(CONFIG_FILENAME)).unwrap(),
        source_config_before,
        "legacy meeting.json must stay untouched"
    );
    assert!(source_folder.join("cache/blobs/blob-a").is_file());

    let store = CentralMailStore::open(&paths.mail_store_dir).unwrap();
    let sources = list_sources(&store).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, session.mail_sources[0]);
    assert!(sources[0].path.ends_with("legacy-mail.mbox"));
    assert!(sources[0].enabled);

    let registry = SupervisorRegistry::open(&paths.registry_path).unwrap();
    let record = registry
        .get_session("SA3-130")
        .unwrap()
        .expect("session row");
    assert_eq!(record.slug, "sa3-130");
    assert_eq!(record.folder_path, session.folder_path);
    assert_eq!(record.display_name.as_deref(), Some("SA3#130 Prague"));
    assert_eq!(record.meeting_tags, vec!["SA3#130".to_owned()]);
    assert!(verify_session_password(&registry, "SA3-130", &password).unwrap());
    assert!(!verify_session_password(&registry, "SA3-130", "wrong-password").unwrap());
    assert!(!registry.list_sessions(false).unwrap().is_empty());
}

#[test]
fn migrate_meetings_supports_single_folder_overrides_and_conflict_rules() {
    let dir = tempdir().unwrap();
    let config = supervisor_config(dir.path());
    let (_, source_folder) = write_legacy_mirko(dir.path());
    let mut options = MeetingsMigrationOptions::with_source_root(&source_folder);
    options.id_override = Some("custom-id".to_owned());
    options.slug_override = Some("custom-slug".to_owned());
    options.display_name_override = Some("Custom meeting".to_owned());
    options.tags_override = vec!["SA3#999".to_owned()];
    options.now = Some(fixed_now());
    let report = migrate_meetings(&config, &options).unwrap();
    let session = &report.sessions[0];
    assert_eq!(session.id, "custom-id");
    assert_eq!(session.slug, "custom-slug");
    assert_eq!(session.display_name.as_deref(), Some("Custom meeting"));
    assert_eq!(session.meeting_tags, vec!["SA3#999".to_owned()]);
    assert_eq!(
        session.folder_path,
        dir.path().join("target-state/sessions/custom-id")
    );

    // Re-running against an already registered id is rejected before writing.
    let error = migrate_meetings(&config, &options).unwrap_err();
    assert!(
        error.to_string().contains("already contains session id"),
        "{error}"
    );

    // A different state directory gets its own target; matching folder exists
    // in it only when created. Simulate unregistered target folder conflict.
    let other_root = dir.path().join("other-target");
    let other_config = Config::from_toml_str(&format!(
        "role = \"meetings-supervisor\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        other_root.display(),
        dir.path().join("run/other.sock").display()
    ))
    .unwrap();
    fs::create_dir_all(other_root.join("sessions/custom-id")).unwrap();
    fs::write(other_root.join("sessions/custom-id/stray.txt"), b"keep").unwrap();
    let error = migrate_meetings(&other_config, &options).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    let overwrite = MeetingsMigrationOptions {
        overwrite: true,
        ..options.clone()
    };
    let report = migrate_meetings(&other_config, &overwrite).unwrap();
    let session = &report.sessions[0];
    assert_eq!(session.folder_path, other_root.join("sessions/custom-id"));
    assert!(!session.folder_path.join("stray.txt").exists());
    assert!(session.folder_path.join(CONFIG_FILENAME).is_file());

    // Missing source and wrong role are typed errors.
    let missing = MeetingsMigrationOptions::with_source_root(dir.path().join("missing"));
    assert!(migrate_meetings(&config, &missing).is_err());
    let wrong = Config::from_toml_str(&format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        dir.path().join("stats-state").display(),
        dir.path().join("run/stats.sock").display()
    ))
    .unwrap();
    assert!(migrate_meetings(&wrong, &options).is_err());
}
