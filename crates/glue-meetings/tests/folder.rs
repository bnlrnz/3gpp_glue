//! Offline tests for portable meeting folder layout and atomic config updates
//! (S6-02).

use std::fs;
use std::path::Path;

use glue_meetings::config::{validate_config, ConfigError, MeetingConfig};
use glue_meetings::db::open_mirko_db_read_only;
use glue_meetings::folder::{
    MeetingFolder, MeetingFolderError, CONFIG_FILENAME, DATABASE_FILENAME, LAYOUT_DIRS,
};
use glue_meetings::migrations::{current_schema_version, validate_schema, LATEST_SCHEMA_VERSION};
use serde_json::{json, Value};
use tempfile::tempdir;

fn minimal_config() -> Value {
    json!({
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
            "host": "10.10.10.10",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        }
    })
}

#[test]
fn create_builds_portable_layout() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("SA3-130");
    let folder = MeetingFolder::create(&root, minimal_config()).expect("create folder");

    for relative in LAYOUT_DIRS {
        assert!(root.join(relative).is_dir(), "missing {relative}");
    }
    assert!(folder.config_path().is_file());
    assert!(folder.db_path().is_file());
    assert_eq!(folder.root(), root.as_path());
    assert_eq!(folder.config_path(), root.join(CONFIG_FILENAME));
    assert_eq!(folder.db_path(), root.join(DATABASE_FILENAME));
    assert_eq!(folder.database_path(), folder.db_path());
    assert_eq!(folder.blobs_dir(), root.join("cache/blobs"));
    assert_eq!(folder.mirror_dir(), root.join("cache/mirror"));
    assert_eq!(folder.cache_dir(), root.join("cache"));
    assert_eq!(folder.exports_dir(), root.join("exports"));
    assert_eq!(folder.imports_dir(), root.join("imports"));
    assert_eq!(folder.logs_dir(), root.join("logs"));
    assert_eq!(folder.config().meeting.id, "SA3#130");
    assert_eq!(folder.config().meeting.title, "SA3#130 Prague");
    assert_eq!(folder.config().meeting_tags, vec!["SA3#130".to_owned()]);
    assert!(folder.warnings().is_empty());
    assert_eq!(folder.policy().expect("policy").tdoc.family, "S3");
}

#[test]
fn create_writes_config_securely_and_preserves_input_document() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("SA3-130");
    let input = minimal_config();
    let folder = MeetingFolder::create(&root, input.clone()).expect("create folder");

    let on_disk: Value =
        serde_json::from_slice(&fs::read(folder.config_path()).expect("read config"))
            .expect("parse config");
    assert_eq!(on_disk, input);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(folder.config_path())
            .expect("config metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert!(!folder
        .root()
        .read_dir()
        .expect("list root")
        .flatten()
        .any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with(".meeting.json.tmp")));
}

#[test]
fn create_initializes_database() {
    let dir = tempdir().expect("tempdir");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");

    let db = folder.open_db().expect("open db");
    assert_eq!(db.path(), folder.db_path());
    let connection = folder.open_db_read_only().expect("read-only db");
    assert_eq!(
        current_schema_version(&connection).expect("schema version"),
        LATEST_SCHEMA_VERSION
    );
    validate_schema(&connection).expect("full schema");
    let migration_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM schema_migration", [], |row| {
            row.get(0)
        })
        .expect("count migrations");
    assert_eq!(migration_count, LATEST_SCHEMA_VERSION);
    // Opening directly through S6-03 helpers works too.
    let direct = open_mirko_db_read_only(folder.db_path()).expect("direct read-only");
    validate_schema(&direct).expect("direct schema");
}

#[test]
fn create_allows_existing_empty_directory() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("SA3-130");
    fs::create_dir(&root).expect("create empty root");
    let folder = MeetingFolder::create(&root, minimal_config()).expect("create in empty dir");
    assert_eq!(folder.root(), root.as_path());
    assert!(folder.config_path().is_file());
}

#[test]
fn create_rejects_non_empty_directory_without_touching_it() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("SA3-130");
    fs::create_dir(&root).expect("create root");
    fs::write(root.join("unrelated.txt"), "keep me").expect("write unrelated");

    let error = MeetingFolder::create(&root, minimal_config()).expect_err("non-empty root");
    assert!(matches!(error, MeetingFolderError::NotEmpty { .. }));
    assert!(!root.join(CONFIG_FILENAME).exists());
    assert_eq!(
        fs::read_to_string(root.join("unrelated.txt")).expect("read unrelated"),
        "keep me"
    );
}

#[test]
fn create_rejects_existing_meeting() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("SA3-130");
    MeetingFolder::create(&root, minimal_config()).expect("create folder");
    let error = MeetingFolder::create(&root, minimal_config()).expect_err("already exists");
    assert!(matches!(error, MeetingFolderError::NotEmpty { .. }));
}

#[test]
fn create_rejects_file_path() {
    let dir = tempdir().expect("tempdir");
    let target = dir.path().join("not-a-folder");
    fs::write(&target, "x").expect("write file");
    let error = MeetingFolder::create(&target, minimal_config()).expect_err("file path");
    assert!(matches!(error, MeetingFolderError::NotADirectory { .. }));
}

#[test]
fn create_validates_before_touching_disk() {
    let dir = tempdir().expect("tempdir");
    let mut data = minimal_config();
    data["schema_version"] = json!(99);
    let root = dir.path().join("SA3-130");

    let error = MeetingFolder::create(&root, &data).expect_err("invalid config");
    assert!(matches!(error, MeetingFolderError::Config(_)));
    assert!(!root.exists());
}

#[test]
fn create_from_typed_config_and_loaded_config() {
    let dir = tempdir().expect("tempdir");

    // MeetingConfig input writes the canonical typed document.
    let mut data = minimal_config();
    data["source"]["password"] = json!("s3cret");
    data["unknown_root"] = json!("keep");
    let loaded = MeetingConfig::from_json_value(&data).expect("valid loaded");
    let folder =
        MeetingFolder::create(dir.path().join("typed"), &loaded.config).expect("create typed");
    let on_disk: Value =
        serde_json::from_slice(&fs::read(folder.config_path()).expect("read")).expect("parse");
    assert_eq!(on_disk["meeting_tags"], json!(["SA3#130"]));
    assert_eq!(on_disk["source"]["password"], json!("s3cret"));
    assert!(on_disk.get("unknown_root").is_none());

    // LoadedConfig input merges raw unknown keys and keeps the password.
    let folder = MeetingFolder::create(dir.path().join("loaded"), &loaded).expect("create loaded");
    let on_disk: Value =
        serde_json::from_slice(&fs::read(folder.config_path()).expect("read")).expect("parse");
    assert_eq!(on_disk["unknown_root"], json!("keep"));
    assert_eq!(on_disk["source"]["password"], json!("s3cret"));
    assert_eq!(on_disk["meeting_tags"], json!(["SA3#130"]));
}

#[test]
fn open_existing_folder() {
    let dir = tempdir().expect("tempdir");
    let created =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    let opened = MeetingFolder::open(created.root()).expect("open folder");
    assert_eq!(opened.root(), created.root());
    assert_eq!(opened.config().meeting.title, "SA3#130 Prague");
    assert!(opened.db_path().is_file());
}

#[test]
fn open_repairs_missing_layout_directories() {
    let dir = tempdir().expect("tempdir");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    fs::remove_dir_all(folder.blobs_dir()).expect("remove blobs");
    assert!(!folder.blobs_dir().exists());

    let reopened = MeetingFolder::open(folder.root()).expect("open folder");
    assert!(reopened.blobs_dir().is_dir());
    assert!(reopened.exports_dir().is_dir());
    assert!(reopened.imports_dir().is_dir());
    assert!(reopened.logs_dir().is_dir());
}

#[test]
fn open_does_not_rewrite_config_or_lose_unknown_keys() {
    let dir = tempdir().expect("tempdir");
    let mut data = minimal_config();
    data["unknown_root"] = json!({"keep": true});
    data["meeting"]["unknown_meeting"] = json!("keep");
    data["ui"] = json!({
        "lineage_views": [{
            "id": "legacy",
            "label": "Legacy",
            "filters": {"agenda": "5.3"}
        }]
    });
    let folder = MeetingFolder::create(dir.path().join("SA3-130"), data).expect("create folder");
    let before = fs::read(folder.config_path()).expect("read config bytes");

    let reopened = MeetingFolder::open(folder.root()).expect("open folder");
    let after = fs::read(reopened.config_path()).expect("read config bytes");
    assert_eq!(before, after, "open must not rewrite meeting.json");
    assert_eq!(reopened.raw_value()["unknown_root"], json!({"keep": true}));
    assert_eq!(
        reopened.raw_value()["meeting"]["unknown_meeting"],
        json!("keep")
    );
    let warnings = reopened.warnings().join("\n");
    assert!(warnings.contains("unknown_root"));
    assert!(warnings.contains("meeting.unknown_meeting"));
    assert_eq!(
        reopened.config().ui.lineage_views[0].filters.agenda,
        vec!["5.3".to_owned()]
    );
}

#[test]
fn open_is_idempotent_for_migrations() {
    let dir = tempdir().expect("tempdir");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    MeetingFolder::open(folder.root()).expect("open once");
    MeetingFolder::open(folder.root()).expect("open twice");
    let connection = folder.open_db_read_only().expect("read-only");
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM schema_migration", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(count, LATEST_SCHEMA_VERSION);
}

#[test]
fn open_missing_folder_and_config() {
    let dir = tempdir().expect("tempdir");
    let error = MeetingFolder::open(dir.path().join("missing")).expect_err("missing folder");
    assert!(matches!(error, MeetingFolderError::NotFound { .. }));

    let root = dir.path().join("SA3-130");
    fs::create_dir(&root).expect("create root");
    let error = MeetingFolder::open(&root).expect_err("missing config");
    assert!(matches!(error, MeetingFolderError::MissingConfig { .. }));
    assert!(error.to_string().contains("missing meeting.json"));
}

#[test]
fn open_rejects_invalid_config() {
    let dir = tempdir().expect("tempdir");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    fs::write(folder.config_path(), "{}").expect("write invalid config");
    let error = MeetingFolder::open(folder.root()).expect_err("invalid config");
    assert!(matches!(error, MeetingFolderError::Config(_)));
}

#[test]
fn update_config_atomic_success_preserves_unknown_keys_and_mode() {
    let dir = tempdir().expect("tempdir");
    let mut data = minimal_config();
    data["source"]["password"] = json!("s3cret");
    data["unknown_root"] = json!({"keep": true});
    data["meeting"]["unknown_meeting"] = json!("keep");
    data["ui"] = json!({
        "lineage_views": [{
            "id": "legacy",
            "label": "Legacy",
            "x_view": "keep",
            "filters": {"agenda": "5.3", "x_filter": "keep"}
        }]
    });
    let folder = MeetingFolder::create(dir.path().join("SA3-130"), data).expect("create folder");

    // Mutate typed settings through a loaded config, then update.
    let mut candidate = folder.load_config().expect("load candidate");
    candidate.config.meeting.title = "SA3#130 Updated".to_owned();
    candidate.config.poll.meeting_interval_s = 30;
    candidate.config.ui.lineage_views[0].filters.tracked = true;

    let updated = folder.update_config(&candidate).expect("update config");
    assert_eq!(updated.config.meeting.title, "SA3#130 Updated");
    assert_eq!(updated.config.poll.meeting_interval_s, 30);
    assert!(updated.config.ui.lineage_views[0].filters.tracked);

    let on_disk: Value =
        serde_json::from_slice(&fs::read(folder.config_path()).expect("read")).expect("parse");
    assert_eq!(on_disk["meeting"]["title"], json!("SA3#130 Updated"));
    assert_eq!(on_disk["poll"]["meeting_interval_s"], json!(30));
    assert_eq!(on_disk["source"]["password"], json!("s3cret"));
    assert_eq!(on_disk["unknown_root"], json!({"keep": true}));
    assert_eq!(on_disk["meeting"]["unknown_meeting"], json!("keep"));
    assert_eq!(on_disk["ui"]["lineage_views"][0]["x_view"], json!("keep"));
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["x_filter"],
        json!("keep")
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["5.3"])
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["tracked"],
        json!(true)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(folder.config_path())
            .expect("config metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    // Handle cache is only refreshed on reload.
    assert_eq!(folder.config().meeting.title, "SA3#130 Prague");
    let mut folder = folder;
    folder.reload().expect("reload");
    assert_eq!(folder.config().meeting.title, "SA3#130 Updated");
}

#[test]
fn update_config_with_value_candidate_merges_existing_unknown_keys() {
    let dir = tempdir().expect("tempdir");
    let mut existing = minimal_config();
    existing["unknown_root"] = json!("keep");
    existing["meeting"]["unknown_meeting"] = json!("keep");
    let folder = MeetingFolder::create(dir.path().join("SA3-130"), existing).expect("create");

    let mut candidate = minimal_config();
    candidate["meeting"]["title"] = json!("New title");
    candidate["candidate_unknown"] = json!("not merged into existing raw");

    let updated = folder.update_config(&candidate).expect("update with Value");
    assert_eq!(updated.config.meeting.title, "New title");
    let on_disk: Value =
        serde_json::from_slice(&fs::read(folder.config_path()).expect("read")).expect("parse");
    assert_eq!(on_disk["meeting"]["title"], json!("New title"));
    assert_eq!(on_disk["unknown_root"], json!("keep"));
    assert_eq!(on_disk["meeting"]["unknown_meeting"], json!("keep"));
    assert!(on_disk.get("candidate_unknown").is_none());
    assert_eq!(on_disk["meeting_tags"], json!(["SA3#130"]));
}

#[test]
fn update_config_failure_leaves_old_file_unchanged() {
    let dir = tempdir().expect("tempdir");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    let before = fs::read(folder.config_path()).expect("read config");

    let mut invalid = minimal_config();
    invalid["schema_version"] = json!(2);
    let error = folder
        .update_config(&invalid)
        .expect_err("invalid candidate");
    assert!(matches!(error, MeetingFolderError::Config(_)));
    assert_eq!(fs::read(folder.config_path()).expect("read config"), before);

    // Also verify a validation error in a typed config leaves the file alone.
    let mut bad_typed = validate_config(&minimal_config()).expect("valid");
    bad_typed.meeting.hours.start = "25:00".to_owned();
    let error = folder
        .update_config(&bad_typed)
        .expect_err("invalid typed candidate");
    assert!(matches!(error, MeetingFolderError::Config(_)));
    assert_eq!(fs::read(folder.config_path()).expect("read config"), before);
}

#[cfg(unix)]
#[test]
fn update_config_write_failure_leaves_old_file_unchanged() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().expect("tempdir");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create");
    let before = fs::read(folder.config_path()).expect("read config");
    let original_mode = fs::metadata(folder.root())
        .expect("root metadata")
        .permissions()
        .mode()
        & 0o777;
    fs::set_permissions(folder.root(), fs::Permissions::from_mode(0o500))
        .expect("make root read-only");

    // Running as root bypasses directory permissions; skip the failure check.
    let probe = folder.root().join(".write-probe");
    if fs::write(&probe, "x").is_ok() {
        let _ = fs::remove_file(&probe);
        fs::set_permissions(folder.root(), fs::Permissions::from_mode(original_mode))
            .expect("restore permissions");
        return;
    }

    let mut candidate = folder.config().clone();
    candidate.meeting.title = "Should not persist".to_owned();
    let error = folder
        .update_config(&candidate)
        .expect_err("read-only root write failure");
    assert!(
        matches!(
            error,
            MeetingFolderError::Fs(_) | MeetingFolderError::Io { .. }
        ),
        "{error}"
    );

    fs::set_permissions(folder.root(), fs::Permissions::from_mode(original_mode))
        .expect("restore permissions");
    assert_eq!(fs::read(folder.config_path()).expect("read config"), before);
    let parsed: Value = serde_json::from_slice(&before).expect("parse original config");
    assert_eq!(parsed["meeting"]["title"], json!("SA3#130 Prague"));
}

#[test]
fn update_config_and_reload_updates_handle() {
    let dir = tempdir().expect("tempdir");
    let mut folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    let mut candidate = folder.config().clone();
    candidate.meeting.title = "Reloaded".to_owned();
    folder
        .update_config_and_reload(&candidate)
        .expect("update and reload");
    assert_eq!(folder.config().meeting.title, "Reloaded");
}

#[test]
fn load_config_and_reload_read_from_disk() {
    let dir = tempdir().expect("tempdir");
    let mut folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    let mut external = minimal_config();
    external["meeting"]["title"] = json!("External edit");
    fs::write(folder.config_path(), external.to_string()).expect("external write");

    let loaded = folder.load_config().expect("load from disk");
    assert_eq!(loaded.config.meeting.title, "External edit");
    assert_eq!(folder.config().meeting.title, "SA3#130 Prague");
    folder.reload().expect("reload");
    assert_eq!(folder.config().meeting.title, "External edit");
}

#[test]
fn debug_output_redacts_literal_password() {
    let dir = tempdir().expect("tempdir");
    let mut data = minimal_config();
    data["source"]["password"] = json!("super-secret-password");
    let folder = MeetingFolder::create(dir.path().join("SA3-130"), &data).expect("create");

    assert!(!format!("{:?}", folder).contains("super-secret-password"));
    assert!(!format!("{:?}", folder.loaded()).contains("super-secret-password"));
    assert!(!format!("{:?}", folder.config()).contains("super-secret-password"));
    assert!(!format!("{:?}", folder.config().source).contains("super-secret-password"));
    assert!(folder
        .loaded()
        .public_json()
        .to_string()
        .find("super-secret-password")
        .is_none());

    // The persisted file still carries the password for sync use.
    let on_disk = fs::read_to_string(folder.config_path()).expect("read config");
    assert!(on_disk.contains("super-secret-password"));
}

#[test]
fn config_file_contains_no_absolute_folder_paths() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("SA3-130");
    let config = validate_config(&minimal_config()).expect("valid config");
    let folder = MeetingFolder::create(&root, &config).expect("create");
    let text = fs::read_to_string(folder.config_path()).expect("read config");
    let root_text = root.to_string_lossy();
    assert!(
        !text.contains(root_text.as_ref()),
        "meeting.json must not contain folder root path:\n{text}"
    );
    let parsed: Value = serde_json::from_str(&text).expect("parse");
    for key in ["drafts", "inbox", "agenda_glob", "excel"] {
        let path = parsed["paths"][key].as_str().expect("string path");
        assert!(!Path::new(path).is_absolute(), "{key}: {path}");
    }
    // Raw Value creation also never injects the folder root path.
    let raw_root = dir.path().join("SA3-raw");
    let raw_folder = MeetingFolder::create(&raw_root, minimal_config()).expect("create raw");
    let raw_text = fs::read_to_string(raw_folder.config_path()).expect("read raw config");
    assert!(!raw_text.contains(raw_root.to_string_lossy().as_ref()));
}

#[cfg(unix)]
#[test]
fn rejects_config_symlink_escape_on_open_and_update() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().expect("tempdir");
    let outside = dir.path().join("outside.json");
    let mut outside_data = minimal_config();
    outside_data["meeting"]["title"] = json!("Outside");
    fs::write(&outside, outside_data.to_string()).expect("write outside config");

    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    fs::remove_file(folder.config_path()).expect("remove config");
    symlink(&outside, folder.config_path()).expect("symlink config");

    let error = MeetingFolder::open(folder.root()).expect_err("config symlink");
    assert!(
        matches!(error, MeetingFolderError::Symlink { .. }),
        "{error}"
    );

    let mut candidate = minimal_config();
    candidate["meeting"]["title"] = json!("Attempted update");
    let error = folder
        .update_config(&candidate)
        .expect_err("config symlink update");
    assert!(
        matches!(error, MeetingFolderError::Symlink { .. }),
        "{error}"
    );

    let outside_after: Value =
        serde_json::from_slice(&fs::read(&outside).expect("read outside")).expect("parse");
    assert_eq!(outside_after["meeting"]["title"], json!("Outside"));
    assert!(fs::symlink_metadata(folder.config_path())
        .expect("config link metadata")
        .file_type()
        .is_symlink());
}

#[cfg(unix)]
#[test]
fn rejects_layout_symlink_escape_on_open() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().expect("tempdir");
    let outside = dir.path().join("outside-blobs");
    fs::create_dir(&outside).expect("create outside dir");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    fs::remove_dir_all(folder.blobs_dir()).expect("remove blobs");
    symlink(&outside, folder.blobs_dir()).expect("symlink blobs");

    let error = MeetingFolder::open(folder.root()).expect_err("layout symlink");
    assert!(
        matches!(error, MeetingFolderError::Symlink { .. }),
        "{error}"
    );
    assert_eq!(
        fs::read_dir(&outside).expect("read outside").count(),
        0,
        "open must not create files through layout symlink"
    );
}

#[cfg(unix)]
#[test]
fn rejects_db_symlink_escape() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().expect("tempdir");
    let outside = dir.path().join("outside.sqlite");
    fs::write(&outside, "not a db").expect("write outside");
    let folder =
        MeetingFolder::create(dir.path().join("SA3-130"), minimal_config()).expect("create folder");
    fs::remove_file(folder.db_path()).expect("remove db");
    symlink(&outside, folder.db_path()).expect("symlink db");

    let error = folder.open_db().expect_err("db symlink");
    assert!(
        matches!(error, MeetingFolderError::Symlink { .. }),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(&outside).expect("read outside"),
        "not a db"
    );
}

#[test]
fn invalid_config_create_leaves_no_canonical_config() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("SA3-130");
    let mut invalid = minimal_config();
    invalid["meeting"]["timezone"] = json!("bad timezone");
    let error = MeetingFolder::create(&root, invalid).expect_err("invalid config");
    assert!(matches!(error, MeetingFolderError::Config(_)));
    assert!(!root.exists());
    assert!(!root.join(CONFIG_FILENAME).exists());
}

#[test]
fn folder_config_error_type_is_config_error() {
    let dir = tempdir().expect("tempdir");
    let mut invalid = minimal_config();
    invalid["schema_version"] = json!("one");
    let error = MeetingFolder::create(dir.path().join("SA3-130"), invalid).expect_err("invalid");
    let MeetingFolderError::Config(config_error) = error else {
        panic!("expected Config error");
    };
    let _: ConfigError = config_error;
}
