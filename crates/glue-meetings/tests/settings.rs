//! Offline tests for Mirko settings and lineage-view mutations (S6-26).

use std::fs;

use glue_meetings::config::{LineageFilters, LineageView, LoadedConfig, MeetingConfig};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::settings::{
    create_lineage_view, delete_lineage_view, list_lineage_views, replace_lineage_views,
    select_lineage_view, update_lineage_view, update_password, update_settings,
    update_settings_view, FilterValues, LineageFiltersInput, LineageViewInput, LineageViewUpdate,
    LineageViewsUpdate, PasswordUpdate, SettingsError, SettingsPatch, SettingsView,
};
use serde_json::{json, Value};
use tempfile::tempdir;

fn base_config() -> Value {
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
            "username": "anonymous",
            "tls": "none"
        }
    })
}

fn config_with_unknowns() -> Value {
    let mut data = base_config();
    data["custom_root"] = json!({"keep": true});
    data["meeting"]["custom_meeting"] = json!("keep");
    data["meeting"]["hours"] = json!({"start": "09:00", "end": "18:00", "custom_hours": 1});
    data["source"]["custom_source"] = json!(["keep"]);
    data["poll"] = json!({"meeting_interval_s": 45, "custom_poll": "keep"});
    data["sync"] = json!({"lazy_drafts": true, "custom_sync": "keep"});
    data["paths"] = json!({"excel": "S3-26_meeting_allocation.xlsx", "custom_paths": "keep"});
    data["ui"] = json!({
        "default_mode": "auto",
        "bar_color": "#ffffff",
        "custom_ui": "keep",
        "lineage_views": [{
            "id": "lineage-1",
            "label": "Lineage",
            "x_view": "keep",
            "filters": {
                "agenda": "5.3",
                "x_filter": "keep",
                "tracked": false
            }
        }],
        "active_lineage_view": "lineage-1"
    });
    data
}

fn create_folder(root: &std::path::Path, config: Value) -> MeetingFolder {
    MeetingFolder::create(root, &config).expect("create meeting folder")
}

fn disk_json(folder: &MeetingFolder) -> Value {
    serde_json::from_slice(&fs::read(folder.config_path()).expect("read meeting.json"))
        .expect("parse meeting.json")
}

fn disk_bytes(folder: &MeetingFolder) -> Vec<u8> {
    fs::read(folder.config_path()).expect("read meeting.json bytes")
}

#[cfg(unix)]
fn assert_mode_0600(folder: &MeetingFolder) {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(folder.config_path())
        .expect("config metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[cfg(not(unix))]
fn assert_mode_0600(_folder: &MeetingFolder) {}

fn patch_from_json(value: Value) -> SettingsPatch {
    SettingsPatch::from_json_value(&value).expect("valid settings patch")
}

#[test]
fn partial_settings_update_preserves_unknown_keys_and_validates() {
    let dir = tempdir().expect("tempdir");
    let folder = create_folder(&dir.path().join("SA3-130"), config_with_unknowns());

    let patch = patch_from_json(json!({
        "meeting": {
            "title": "SA3#130 Updated",
            "timezone": "Europe/Berlin",
            "days": ["2026-10-13", "2026-10-16"],
            "hours": {"start": "08:30", "end": "17:30"}
        },
        "source": {
            "protocol": "https",
            "host": "files.example.test",
            "port": 443,
            "base_path": "/Meetings_3GPP_SYNC/SA3/",
            "username": "operator",
            "tls": "implicit",
            "password": {"set": "s3cret-literal"}
        },
        "meeting_tags": ["sa3 # 131", "SA3#130", "SA3#132"],
        "mail": {"kind": "mbox", "path": "/tmp/sa3-130.mbox"},
        "poll": {
            "auto_sync": false,
            "meeting_interval_s": 30,
            "idle_interval_s": 180,
            "mail_interval_s": 60,
            "backoff_max_s": 300,
            "jitter": 0.15
        },
        "sync": {"lazy_drafts": false},
        "ui": {"default_mode": "lineage", "bar_color": "#2457c5"}
    }));

    let updated = update_settings(&folder, &patch).expect("update settings");
    assert_eq!(updated.config.meeting.id, "SA3#130");
    assert_eq!(updated.config.meeting.title, "SA3#130 Updated");
    assert_eq!(updated.config.meeting.timezone, "Europe/Berlin");
    assert_eq!(
        updated.config.meeting.days,
        vec!["2026-10-13", "2026-10-16"]
    );
    assert_eq!(updated.config.meeting.hours.start, "08:30");
    assert_eq!(updated.config.meeting.hours.end, "17:30");
    assert_eq!(
        updated.config.meeting_tags,
        vec!["SA3#131", "SA3#130", "SA3#132"]
    );
    assert_eq!(updated.config.source.protocol, "https");
    assert_eq!(updated.config.source.host, "files.example.test");
    assert_eq!(updated.config.source.port, Some(443));
    assert_eq!(updated.config.source.base_path, "/Meetings_3GPP_SYNC/SA3/");
    assert_eq!(updated.config.source.username.as_deref(), Some("operator"));
    assert_eq!(updated.config.source.tls, "implicit");
    assert_eq!(
        updated.config.source.password.as_deref(),
        Some("s3cret-literal")
    );
    assert_eq!(updated.config.source.password_env, None);
    assert_eq!(
        updated
            .config
            .mail
            .as_ref()
            .map(|mail| mail.path.as_deref()),
        Some(Some("/tmp/sa3-130.mbox"))
    );
    assert!(!updated.config.poll.auto_sync);
    assert_eq!(updated.config.poll.meeting_interval_s, 30);
    assert_eq!(updated.config.poll.idle_interval_s, 180);
    assert_eq!(updated.config.poll.mail_interval_s, 60);
    assert_eq!(updated.config.poll.backoff_max_s, 300);
    assert!((updated.config.poll.jitter - 0.15).abs() < f64::EPSILON);
    assert!(!updated.config.sync.lazy_drafts);
    assert_eq!(updated.config.ui.default_mode, "lineage");
    assert_eq!(updated.config.ui.bar_color, "#2457c5");
    assert_eq!(updated.config.ui.lineage_views.len(), 1);
    assert_eq!(updated.config.ui.lineage_views[0].id, "lineage-1");
    assert_eq!(
        updated.config.ui.lineage_views[0].filters.agenda,
        vec!["5.3"]
    );
    assert_eq!(
        updated.config.ui.active_lineage_view.as_deref(),
        Some("lineage-1")
    );

    let on_disk = disk_json(&folder);
    assert_eq!(on_disk["custom_root"], json!({"keep": true}));
    assert_eq!(on_disk["meeting"]["custom_meeting"], json!("keep"));
    assert_eq!(on_disk["meeting"]["hours"]["custom_hours"], json!(1));
    assert_eq!(on_disk["source"]["custom_source"], json!(["keep"]));
    assert_eq!(on_disk["poll"]["custom_poll"], json!("keep"));
    assert_eq!(on_disk["sync"]["custom_sync"], json!("keep"));
    assert_eq!(on_disk["paths"]["custom_paths"], json!("keep"));
    assert_eq!(
        on_disk["paths"]["excel"],
        json!("S3-26_meeting_allocation.xlsx")
    );
    assert_eq!(on_disk["ui"]["custom_ui"], json!("keep"));
    assert_eq!(on_disk["ui"]["lineage_views"][0]["x_view"], json!("keep"));
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["x_filter"],
        json!("keep")
    );
    assert_eq!(on_disk["source"]["password"], json!("s3cret-literal"));
    assert!(on_disk["source"].get("password_env").is_none());
    assert_eq!(on_disk["meeting"]["title"], json!("SA3#130 Updated"));
    assert_eq!(on_disk["meeting"]["timezone"], json!("Europe/Berlin"));
    assert_eq!(
        on_disk["meeting"]["days"],
        json!(["2026-10-13", "2026-10-16"])
    );
    assert_eq!(
        on_disk["meeting"]["hours"],
        json!({"start": "08:30", "end": "17:30", "custom_hours": 1})
    );
    assert_eq!(on_disk["source"]["port"], json!(443));
    assert_eq!(on_disk["poll"]["jitter"], json!(0.15));
    assert_eq!(on_disk["sync"]["lazy_drafts"], json!(false));
    assert_eq!(on_disk["ui"]["bar_color"], json!("#2457c5"));
    assert_eq!(
        on_disk["meeting_tags"],
        json!(["SA3#131", "SA3#130", "SA3#132"])
    );
    assert_mode_0600(&folder);

    let reopened = MeetingFolder::open(folder.root()).expect("reopen");
    assert_eq!(reopened.config().meeting.title, "SA3#130 Updated");
    assert_eq!(reopened.config().source.host, "files.example.test");
    assert_eq!(
        reopened.config().source.password.as_deref(),
        Some("s3cret-literal")
    );
}

#[test]
fn settings_patch_rejects_unknown_and_immutable_fields() {
    let unknown =
        SettingsPatch::from_json_value(&json!({"nope": 1})).expect_err("unknown root field");
    assert!(matches!(
        unknown,
        SettingsError::UnknownField { ref field } if field == "nope"
    ));

    for (value, expected_field) in [
        (json!({"source": {"proxy": "x"}}), "source.proxy"),
        (json!({"meeting": {"subtitle": "x"}}), "meeting.subtitle"),
        (
            json!({"meeting": {"hours": {"lunch": true}}}),
            "meeting.hours.lunch",
        ),
        (json!({"poll": {"unknown": 1}}), "poll.unknown"),
        (json!({"sync": {"unknown": 1}}), "sync.unknown"),
        (json!({"ui": {"theme": "dark"}}), "ui.theme"),
        (
            json!({"ui": {"lineage_views": [{"id": "a", "label": "A", "extra": 1}]}}),
            "ui.lineage_views[0].extra",
        ),
        (
            json!({"ui": {"lineage_views": [{"id": "a", "label": "A", "filters": {"bogus": true}}]}}),
            "ui.lineage_views[0].filters.bogus",
        ),
        (
            json!({"source": {"password": {"set": "x", "extra": 1}}}),
            "source.password.extra",
        ),
    ] {
        let error = SettingsPatch::from_json_value(&value).expect_err("unknown field");
        assert!(
            matches!(
                error,
                SettingsError::UnknownField { ref field } if field == expected_field
            ),
            "unexpected error for {value}: {error:?}"
        );
    }

    for (value, expected_field) in [
        (json!({"meeting": {"id": "OTHER"}}), "meeting.id"),
        (
            json!({"meeting": {"tdoc_series_prefix": "S3-27"}}),
            "meeting.tdoc_series_prefix",
        ),
        (json!({"policy": {"template": "sa3"}}), "policy"),
        (json!({"policy_template": "sa3"}), "policy_template"),
        (json!({"paths": {"excel": "x.xlsx"}}), "paths"),
        (json!({"tracked_seed": []}), "tracked_seed"),
        (json!({"schema_version": 1}), "schema_version"),
    ] {
        let error = SettingsPatch::from_json_value(&value).expect_err("immutable field");
        assert!(
            matches!(
                error,
                SettingsError::ImmutableField { ref field } if field == expected_field
            ),
            "unexpected error for {value}: {error:?}"
        );
    }
}

#[test]
fn invalid_settings_leave_old_file_unchanged() {
    let dir = tempdir().expect("tempdir");
    let folder = create_folder(&dir.path().join("SA3-130"), base_config());
    let before = disk_bytes(&folder);

    let cases = [
        (json!({"source": {"host": "bad host"}}), "source.host"),
        (json!({"source": {"protocol": "gopher"}}), "source.protocol"),
        (json!({"source": {"tls": "maybe"}}), "source.tls"),
        (
            json!({"source": {"base_path": "relative"}}),
            "source.base_path",
        ),
        (
            json!({"source": {"base_path": "/a/../b"}}),
            "source.base_path",
        ),
        (json!({"ui": {"bar_color": "blue"}}), "ui.bar_color"),
        (json!({"ui": {"default_mode": "grid"}}), "ui.default_mode"),
        (
            json!({"poll": {"meeting_interval_s": 0}}),
            "poll.meeting_interval_s",
        ),
        (json!({"poll": {"backoff_max_s": -1}}), "poll.backoff_max_s"),
        (json!({"poll": {"jitter": 1.5}}), "poll.jitter"),
        (json!({"meeting": {"title": ""}}), "meeting.title"),
        (
            json!({"meeting": {"timezone": "Mars Olympus"}}),
            "meeting.timezone",
        ),
        (json!({"meeting": {"days": ["not-a-date"]}}), "meeting.days"),
        (
            json!({"meeting": {"hours": {"start": "25:00"}}}),
            "meeting.hours.start",
        ),
        (
            json!({"meeting": {"hours": {"start": "18:00", "end": "09:00"}}}),
            "meeting.hours",
        ),
        (json!({"mail": {"kind": "mbox"}}), "mail.path"),
        (json!({"meeting_tags": ["SA3#130", ""]}), "meeting_tags[1]"),
    ];
    for (value, expected_path) in cases {
        let patch = patch_from_json(value);
        let error = update_settings(&folder, &patch).expect_err("invalid settings");
        assert!(
            matches!(error, SettingsError::Config(_)),
            "expected config error, got {error:?}"
        );
        let text = error.to_string();
        assert!(
            text.contains(expected_path),
            "expected {expected_path:?} in {text}"
        );
        assert_eq!(
            disk_bytes(&folder),
            before,
            "file changed for path {expected_path}"
        );
        assert_mode_0600(&folder);
    }

    // A raw string where a typed PasswordUpdate is expected must not echo the
    // value in the parse error.
    let error = SettingsPatch::from_json_value(&json!({
        "source": {"password": "raw-secret-value"}
    }))
    .expect_err("raw password rejected");
    assert!(!error.to_string().contains("raw-secret-value"));
    assert!(!format!("{error:?}").contains("raw-secret-value"));
    assert_eq!(disk_bytes(&folder), before);
}

#[test]
fn credentials_set_keep_switch_clear_and_redaction() {
    let dir = tempdir().expect("tempdir");
    let folder = create_folder(&dir.path().join("SA3-130"), base_config());

    // Set literal password.
    let set_patch = patch_from_json(json!({
        "source": {"password": {"set": "first-secret-value"}}
    }));
    assert!(!format!("{set_patch:?}").contains("first-secret-value"));
    let updated = update_settings(&folder, &set_patch).expect("set password");
    assert_eq!(
        updated.config.source.password.as_deref(),
        Some("first-secret-value")
    );
    assert_eq!(updated.config.source.password_env, None);
    assert_eq!(
        updated
            .config
            .source
            .resolve_password(|_| None)
            .expect("resolve literal"),
        Some("first-secret-value".to_owned())
    );
    assert!(!format!("{updated:?}").contains("first-secret-value"));
    let view = SettingsView::from_loaded(&updated);
    assert!(view.source.credential_configured);
    assert!(view.source.password_configured);
    assert!(!view.source.password_env_configured);
    assert!(!view
        .to_json_value()
        .to_string()
        .contains("first-secret-value"));
    assert!(!view
        .public_json()
        .to_string()
        .contains("first-secret-value"));
    assert!(view.to_json_value()["source"].get("password").is_none());
    assert!(view.to_json_value()["source"].get("password_env").is_none());
    assert!(!format!("{view:?}").contains("first-secret-value"));
    let on_disk = disk_json(&folder);
    assert_eq!(on_disk["source"]["password"], json!("first-secret-value"));
    assert!(on_disk["source"].get("password_env").is_none());
    assert_mode_0600(&folder);

    // Keep preserves the literal secret while other fields change.
    let keep_patch = patch_from_json(json!({
        "source": {"host": "10.10.10.11", "password": "keep"}
    }));
    let kept = update_settings(&folder, &keep_patch).expect("keep password");
    assert_eq!(kept.config.source.host, "10.10.10.11");
    assert_eq!(
        kept.config.source.password.as_deref(),
        Some("first-secret-value")
    );
    assert_eq!(
        disk_json(&folder)["source"]["password"],
        json!("first-secret-value")
    );

    // Switch to env reference: literal is removed and env name is not exposed.
    let env_name = "MIRKO_FTP_PASSWORD_TEST";
    let env_patch = patch_from_json(json!({
        "source": {"password": {"set_env": env_name}}
    }));
    assert!(!format!("{env_patch:?}").contains(env_name));
    assert!(!format!("{env_patch:?}").contains("first-secret-value"));
    let env_loaded = update_settings(&folder, &env_patch).expect("set env");
    assert_eq!(env_loaded.config.source.password, None);
    assert_eq!(
        env_loaded.config.source.password_env.as_deref(),
        Some(env_name)
    );
    assert_eq!(
        env_loaded
            .config
            .source
            .resolve_password(|name| {
                assert_eq!(name, env_name);
                Some("from-environment".to_owned())
            })
            .expect("resolve env"),
        Some("from-environment".to_owned())
    );
    let on_disk = disk_json(&folder);
    assert!(on_disk["source"].get("password").is_none());
    assert_eq!(on_disk["source"]["password_env"], json!(env_name));
    let view = SettingsView::from_loaded(&env_loaded);
    assert!(view.source.credential_configured);
    assert!(!view.source.password_configured);
    assert!(view.source.password_env_configured);
    let view_text = view.to_json_value().to_string();
    assert!(!view_text.contains(env_name), "{view_text}");
    assert!(!view_text.contains("password_env\""), "{view_text}");
    assert!(!format!("{view:?}").contains(env_name));
    assert!(!format!("{env_loaded:?}").contains(env_name));
    assert!(!format!("{env_loaded:?}").contains("first-secret-value"));
    assert!(!env_loaded.public_json().to_string().contains(env_name));
    assert!(!env_loaded.public_json_string().unwrap().contains(env_name));
    assert_mode_0600(&folder);

    // Switch back to a literal password: env reference is removed.
    let second_patch = patch_from_json(json!({
        "source": {"password": {"set": "second-secret-value"}}
    }));
    let second = update_settings(&folder, &second_patch).expect("switch to literal");
    assert_eq!(
        second.config.source.password.as_deref(),
        Some("second-secret-value")
    );
    assert_eq!(second.config.source.password_env, None);
    let on_disk = disk_json(&folder);
    assert_eq!(on_disk["source"]["password"], json!("second-secret-value"));
    assert!(on_disk["source"].get("password_env").is_none());

    // Clear removes both secrets.
    let cleared = update_settings(
        &folder,
        &patch_from_json(json!({"source": {"password": "clear"}})),
    )
    .expect("clear password");
    assert_eq!(cleared.config.source.password, None);
    assert_eq!(cleared.config.source.password_env, None);
    assert_eq!(
        cleared
            .config
            .source
            .resolve_password(|_| None)
            .expect("no credential"),
        None
    );
    let on_disk = disk_json(&folder);
    assert!(on_disk["source"].get("password").is_none());
    assert!(on_disk["source"].get("password_env").is_none());
    let cleared_view = SettingsView::from_loaded(&cleared);
    assert!(!cleared_view.source.credential_configured);
    assert!(!cleared_view.source.password_configured);
    assert!(!cleared_view.source.password_env_configured);
    assert_mode_0600(&folder);
}

#[test]
fn invalid_credentials_leave_old_file_unchanged_and_do_not_leak() {
    let dir = tempdir().expect("tempdir");
    let folder = create_folder(&dir.path().join("SA3-130"), base_config());
    let secret = "existing-secret-value";
    update_settings(
        &folder,
        &patch_from_json(json!({"source": {"password": {"set": secret}}})),
    )
    .expect("initial set");
    let before = disk_bytes(&folder);

    let cases = [
        json!({"source": {"password": {"set": ""}}}),
        json!({"source": {"password": {"set": "   "}}}),
        json!({"source": {"password": {"set_env": ""}}}),
        json!({"source": {"password": {"set_env": "NOT-VALID-NAME"}}}),
        // Both actions in one update object is rejected.
        json!({"source": {"password": {"set": "another-secret", "set_env": "MIRKO_ENV"}}}),
    ];
    for value in cases {
        let error = if matches!(value["source"]["password"].get("set"), Some(v) if v == "another-secret")
        {
            // Pre-scan rejects the combined object before deserialization.
            SettingsPatch::from_json_value(&value).expect_err("invalid combination")
        } else {
            let patch = patch_from_json(value);
            update_settings(&folder, &patch).expect_err("invalid credential")
        };
        let rendered = format!("{error} {error:?}");
        for forbidden in [secret, "another-secret", "MIRKO_ENV", "NOT-VALID-NAME"] {
            assert!(
                !rendered.contains(forbidden),
                "error leaked {forbidden:?}: {rendered}"
            );
        }
        assert_eq!(disk_bytes(&folder), before);
        assert_eq!(disk_json(&folder)["source"]["password"], json!(secret));
    }

    // PasswordUpdate's Debug redacts both literal values and env names.
    for update in [
        PasswordUpdate::Set("debug-secret".to_owned()),
        PasswordUpdate::SetEnv("DEBUG_ENV_NAME".to_owned()),
    ] {
        let rendered = format!("{update:?}");
        assert!(!rendered.contains("debug-secret"));
        assert!(!rendered.contains("DEBUG_ENV_NAME"));
    }
    assert_eq!(format!("{:?}", PasswordUpdate::Keep), "Keep");
    assert_eq!(format!("{:?}", PasswordUpdate::Clear), "Clear");

    // Direct helper keeps old file untouched on failure too.
    let error = update_password(&folder, PasswordUpdate::SetEnv("BAD-NAME".to_owned()))
        .expect_err("bad env");
    assert!(!error.to_string().contains("BAD-NAME"));
    assert_eq!(disk_bytes(&folder), before);

    // Successful helper updates through the same atomic path.
    let updated = update_password(&folder, PasswordUpdate::Set("helper-secret".to_owned()))
        .expect("helper set");
    assert_eq!(
        updated.config.source.password.as_deref(),
        Some("helper-secret")
    );
    assert_mode_0600(&folder);
}

#[test]
fn lineage_views_crud_select_list_and_normalization() {
    let dir = tempdir().expect("tempdir");
    let folder = create_folder(&dir.path().join("SA3-130"), config_with_unknowns());

    let initial = list_lineage_views(&folder).expect("list views");
    assert_eq!(initial.views.len(), 1);
    assert_eq!(initial.views[0].id, "lineage-1");
    assert_eq!(initial.views[0].filters.agenda, vec!["5.3"]);
    assert_eq!(initial.active_id.as_deref(), Some("lineage-1"));
    assert_eq!(
        initial.to_json_value(),
        json!({
            "views": [{
                "id": "lineage-1",
                "label": "Lineage",
                "filters": {
                    "agenda": ["5.3"],
                    "type": [],
                    "state": [],
                    "source": [],
                    "tracked": false,
                    "include_ephemeral": true,
                    "hide_withdrawn": false,
                    "hide_not_treated": false,
                    "hide_unknown": false,
                    "show_hidden": false
                }
            }],
            "active_id": "lineage-1"
        })
    );

    // Create a view from legacy single-string filters -> normalized to arrays.
    let input = LineageViewInput::from_json_value(&json!({
        "id": "lineage-2",
        "label": "Tracked",
        "filters": {
            "agenda": ["5.3.1", "5.3.2"],
            "type": "CR",
            "source": "Huawei",
            "state": "",
            "tracked": true
        }
    }))
    .expect("view input");
    let after_create = create_lineage_view(&folder, &input).expect("create view");
    assert_eq!(
        after_create
            .views
            .iter()
            .map(|view| view.id.as_str())
            .collect::<Vec<_>>(),
        vec!["lineage-1", "lineage-2"]
    );
    assert_eq!(after_create.active_id.as_deref(), Some("lineage-1"));
    let second = &after_create.views[1];
    assert_eq!(second.filters.agenda, vec!["5.3.1", "5.3.2"]);
    assert_eq!(second.filters.r#type, vec!["CR"]);
    assert_eq!(second.filters.source, vec!["Huawei"]);
    assert!(second.filters.state.is_empty());
    assert!(second.filters.tracked);
    let on_disk = disk_json(&folder);
    assert_eq!(on_disk["custom_root"], json!({"keep": true}));
    assert_eq!(
        on_disk["ui"]["lineage_views"][1]["filters"]["agenda"],
        json!(["5.3.1", "5.3.2"])
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][1]["filters"]["type"],
        json!(["CR"])
    );
    assert_eq!(on_disk["ui"]["lineage_views"][0]["x_view"], json!("keep"));
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["x_filter"],
        json!("keep")
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["5.3"])
    );
    assert_mode_0600(&folder);

    // Duplicate id rejected with old file intact.
    let before = disk_bytes(&folder);
    let duplicate = LineageViewInput::new("lineage-2", "Duplicate");
    let error = create_lineage_view(&folder, &duplicate).expect_err("duplicate id");
    assert!(matches!(
        error,
        SettingsError::DuplicateLineageView { ref id } if id == "lineage-2"
    ));
    assert_eq!(disk_bytes(&folder), before);

    // Invalid id and too-long label are rejected by config validation.
    let bad_id = LineageViewInput::new("bad id", "Bad");
    let error = create_lineage_view(&folder, &bad_id).expect_err("bad id");
    assert!(matches!(error, SettingsError::Config(_)));
    assert!(error.to_string().contains("ui.lineage_views[2].id"));
    assert_eq!(disk_bytes(&folder), before);

    let long_label = "x".repeat(81);
    let bad_label = LineageViewInput::new("lineage-3", long_label);
    let error = create_lineage_view(&folder, &bad_label).expect_err("long label");
    assert!(matches!(error, SettingsError::Config(_)));
    assert!(error.to_string().contains("ui.lineage_views[2].label"));
    assert_eq!(disk_bytes(&folder), before);

    // Partial update merges filters, normalizes strings, keeps unknown keys.
    let update = LineageViewUpdate::from_json_value(&json!({
        "label": "Main lineage",
        "filters": {
            "agenda": "5.4",
            "type": "LS in",
            "hide_withdrawn": true
        }
    }))
    .expect("view update");
    let after_update = update_lineage_view(&folder, "lineage-1", &update).expect("update view");
    let first = &after_update.views[0];
    assert_eq!(first.id, "lineage-1");
    assert_eq!(first.label, "Main lineage");
    assert_eq!(first.filters.agenda, vec!["5.4"]);
    assert_eq!(first.filters.r#type, vec!["LS in"]);
    assert!(first.filters.hide_withdrawn);
    let on_disk = disk_json(&folder);
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["5.4"])
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["type"],
        json!(["LS in"])
    );
    assert_eq!(on_disk["ui"]["lineage_views"][0]["x_view"], json!("keep"));
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["x_filter"],
        json!("keep")
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][1]["filters"]["tracked"],
        json!(true)
    );

    // Attempting to change an id in an update is rejected.
    let error = LineageViewUpdate::from_json_value(&json!({"id": "other", "label": "X"}))
        .expect_err("id immutable");
    assert!(matches!(
        error,
        SettingsError::ImmutableField { ref field } if field == "id"
    ));
    let unknown = LineageViewUpdate::from_json_value(&json!({"bogus": true}))
        .expect_err("unknown update field");
    assert!(matches!(unknown, SettingsError::UnknownField { .. }));

    // Update/delete/select missing view rejected with old file intact.
    let before = disk_bytes(&folder);
    let error = update_lineage_view(&folder, "missing", &LineageViewUpdate::default())
        .expect_err("missing view");
    assert!(matches!(
        error,
        SettingsError::LineageViewNotFound { ref id } if id == "missing"
    ));
    let error = delete_lineage_view(&folder, "missing").expect_err("missing delete");
    assert!(matches!(error, SettingsError::LineageViewNotFound { .. }));
    let error = select_lineage_view(&folder, Some("missing")).expect_err("missing select");
    assert!(matches!(error, SettingsError::LineageViewNotFound { .. }));
    assert_eq!(disk_bytes(&folder), before);

    // Select / clear active.
    let selected = select_lineage_view(&folder, Some("lineage-2")).expect("select");
    assert_eq!(selected.active_id.as_deref(), Some("lineage-2"));
    assert_eq!(
        disk_json(&folder)["ui"]["active_lineage_view"],
        json!("lineage-2")
    );
    let cleared = select_lineage_view(&folder, None).expect("clear active");
    assert_eq!(cleared.active_id, None);
    assert!(disk_json(&folder)["ui"]
        .get("active_lineage_view")
        .is_none());
    let selected = select_lineage_view(&folder, Some("lineage-1")).expect("select again");
    assert_eq!(selected.active_id.as_deref(), Some("lineage-1"));
    // Empty string also clears, matching legacy falsy active_id handling.
    let cleared = select_lineage_view(&folder, Some("")).expect("clear empty");
    assert_eq!(cleared.active_id, None);

    // Deleting the active view moves active to the same index (clamped).
    select_lineage_view(&folder, Some("lineage-1")).expect("select first");
    let after_delete = delete_lineage_view(&folder, "lineage-1").expect("delete active");
    assert_eq!(
        after_delete
            .views
            .iter()
            .map(|view| view.id.as_str())
            .collect::<Vec<_>>(),
        vec!["lineage-2"]
    );
    assert_eq!(after_delete.active_id.as_deref(), Some("lineage-2"));
    assert_eq!(
        disk_json(&folder)["ui"]["active_lineage_view"],
        json!("lineage-2")
    );

    // Deleting a non-active view leaves active unchanged.
    let third = LineageViewInput::new("lineage-3", "Third");
    create_lineage_view(&folder, &third).expect("create third");
    let after_delete = delete_lineage_view(&folder, "lineage-3").expect("delete inactive");
    assert_eq!(after_delete.active_id.as_deref(), Some("lineage-2"));

    // Deleting the last active view clears active.
    let after_delete = delete_lineage_view(&folder, "lineage-2").expect("delete last");
    assert!(after_delete.views.is_empty());
    assert_eq!(after_delete.active_id, None);
    assert!(disk_json(&folder)["ui"]
        .get("active_lineage_view")
        .is_none());

    // Unknown keys at root survived all mutation cycles.
    assert_eq!(disk_json(&folder)["custom_root"], json!({"keep": true}));
    assert_mode_0600(&folder);
}

#[test]
fn legacy_lineage_views_replace_and_settings_patch_ui() {
    let dir = tempdir().expect("tempdir");
    let folder = create_folder(&dir.path().join("SA3-130"), config_with_unknowns());

    let payload = LineageViewsUpdate::from_json_value(&json!({
        "views": [
            {
                "id": "lineage-1",
                "label": "Replaced",
                "filters": {"agenda": "6.1", "tracked": true}
            },
            {
                "id": "new-view",
                "label": "New",
                "filters": {"type": "CR"}
            }
        ],
        "active_id": "new-view"
    }))
    .expect("legacy payload");
    let state = replace_lineage_views(&folder, &payload).expect("replace views");
    assert_eq!(
        state
            .views
            .iter()
            .map(|view| view.id.as_str())
            .collect::<Vec<_>>(),
        vec!["lineage-1", "new-view"]
    );
    assert_eq!(state.active_id.as_deref(), Some("new-view"));
    assert_eq!(state.views[0].filters.agenda, vec!["6.1"]);
    assert_eq!(state.views[1].filters.r#type, vec!["CR"]);
    let on_disk = disk_json(&folder);
    assert_eq!(on_disk["custom_root"], json!({"keep": true}));
    // Existing view unknown keys are preserved through S6-02 raw merge.
    assert_eq!(on_disk["ui"]["lineage_views"][0]["x_view"], json!("keep"));
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["x_filter"],
        json!("keep")
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["6.1"])
    );
    assert_eq!(on_disk["ui"]["active_lineage_view"], json!("new-view"));
    assert_mode_0600(&folder);

    // Select nonexistent active id rejected atomically.
    let before = disk_bytes(&folder);
    let invalid = LineageViewsUpdate::from_json_value(&json!({
        "views": [{"id": "lineage-1", "label": "Replaced"}],
        "active_id": "missing"
    }))
    .expect("payload");
    let error = replace_lineage_views(&folder, &invalid).expect_err("bad active");
    assert!(matches!(error, SettingsError::Config(_)));
    assert!(error.to_string().contains("ui.active_lineage_view"));
    assert_eq!(disk_bytes(&folder), before);

    // Invalid filter field rejected before touching file.
    let error = LineageViewsUpdate::from_json_value(&json!({
        "views": [{"id": "a", "label": "A", "filters": {"nope": 1}}]
    }))
    .expect_err("unknown filter field");
    assert!(matches!(
        error,
        SettingsError::UnknownField { ref field } if field == "views[0].filters.nope"
    ));
    assert_eq!(disk_bytes(&folder), before);

    // Invalid filter value type rejected.
    let error = LineageViewsUpdate::from_json_value(&json!({
        "views": [{"id": "a", "label": "A", "filters": {"agenda": [1, 2]}}]
    }))
    .expect_err("bad filter value type");
    assert!(matches!(error, SettingsError::InvalidPatch { .. }));
    assert_eq!(disk_bytes(&folder), before);

    // Legacy empty active_id clears the active view.
    let cleared = replace_lineage_views(
        &folder,
        &LineageViewsUpdate::from_json_value(&json!({
            "views": [{"id": "lineage-1", "label": "Only", "filters": {"agenda": "7.1"}}],
            "active_id": ""
        }))
        .expect("payload"),
    )
    .expect("replace clear active");
    assert_eq!(cleared.active_id, None);
    assert!(disk_json(&folder)["ui"]
        .get("active_lineage_view")
        .is_none());

    // SettingsPatch can also edit UI fields, including lineage_views with string
    // normalization, and rejects bad active references atomically.
    let before = disk_bytes(&folder);
    let invalid_patch = patch_from_json(json!({
        "ui": {"active_lineage_view": "missing"}
    }));
    let error = update_settings(&folder, &invalid_patch).expect_err("bad active selection");
    assert!(matches!(error, SettingsError::Config(_)));
    assert!(error.to_string().contains("ui.active_lineage_view"));
    assert_eq!(disk_bytes(&folder), before);

    let ui_patch = patch_from_json(json!({
        "ui": {
            "default_mode": "table",
            "bar_color": "#112233",
            "lineage_views": [
                {"id": "ui-view", "label": "UI view", "filters": {"agenda": "8.2", "source": "Nokia"}}
            ],
            "active_lineage_view": "ui-view"
        }
    }));
    let view = update_settings_view(&folder, &ui_patch).expect("update ui via settings");
    assert_eq!(view.ui.default_mode, "table");
    assert_eq!(view.ui.bar_color, "#112233");
    assert_eq!(view.ui.lineage_views.len(), 1);
    assert_eq!(view.ui.lineage_views[0].id, "ui-view");
    assert_eq!(view.ui.lineage_views[0].filters.agenda, vec!["8.2"]);
    assert_eq!(view.ui.lineage_views[0].filters.source, vec!["Nokia"]);
    assert_eq!(view.ui.active_lineage_view.as_deref(), Some("ui-view"));
    let on_disk = disk_json(&folder);
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["8.2"])
    );
    assert_eq!(
        on_disk["ui"]["lineage_views"][0]["filters"]["source"],
        json!(["Nokia"])
    );
    assert_eq!(on_disk["custom_root"], json!({"keep": true}));

    // Clearing active_lineage_view with null removes it from meeting.json.
    let clear_patch = patch_from_json(json!({"ui": {"active_lineage_view": null}}));
    let cleared_view = update_settings_view(&folder, &clear_patch).expect("clear active");
    assert_eq!(cleared_view.ui.active_lineage_view, None);
    assert!(disk_json(&folder)["ui"]
        .get("active_lineage_view")
        .is_none());

    // Clearing mail with null removes it, and port/username null clear them.
    update_settings(
        &folder,
        &patch_from_json(json!({
            "mail": {"kind": "eml", "eml_dir": "/tmp/eml"},
            "source": {"username": "u"}
        })),
    )
    .expect("set mail");
    let cleared = update_settings(
        &folder,
        &patch_from_json(json!({
            "mail": null,
            "source": {"username": null, "port": null}
        })),
    )
    .expect("clear mail/username/port");
    assert_eq!(cleared.config.mail, None);
    assert_eq!(cleared.config.source.username, None);
    assert_eq!(cleared.config.source.port, None);
    let on_disk = disk_json(&folder);
    assert!(on_disk.get("mail").is_none());
    assert!(on_disk["source"].get("username").is_none());
    assert!(on_disk["source"].get("port").is_none());
    assert_eq!(on_disk["source"]["custom_source"], json!(["keep"]));
}

#[cfg(unix)]
#[test]
fn lineage_write_failure_leaves_old_file_unchanged() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().expect("tempdir");
    let folder = create_folder(&dir.path().join("SA3-130"), config_with_unknowns());
    let before = disk_bytes(&folder);
    let original_mode = fs::metadata(folder.root())
        .expect("root metadata")
        .permissions()
        .mode()
        & 0o777;
    fs::set_permissions(folder.root(), fs::Permissions::from_mode(0o500))
        .expect("make root read-only");

    // Running as root bypasses directory permissions; skip write failure check.
    let probe = folder.root().join(".write-probe");
    if fs::write(&probe, "x").is_ok() {
        let _ = fs::remove_file(&probe);
        fs::set_permissions(folder.root(), fs::Permissions::from_mode(original_mode))
            .expect("restore permissions");
        return;
    }

    let input = LineageViewInput::new("new-view", "New");
    let error = create_lineage_view(&folder, &input).expect_err("write failure");
    assert!(
        matches!(error, SettingsError::Folder(_)),
        "unexpected error: {error:?}"
    );
    fs::set_permissions(folder.root(), fs::Permissions::from_mode(original_mode))
        .expect("restore permissions");
    assert_eq!(disk_bytes(&folder), before);
}

#[test]
fn settings_view_and_loaded_config_redact_secrets() {
    let dir = tempdir().expect("tempdir");
    let mut data = base_config();
    data["source"]["password"] = json!("loaded-secret-value");
    data["custom_root"] = json!({"keep": true});
    let folder = create_folder(&dir.path().join("SA3-130"), data);
    let loaded: LoadedConfig = folder.load_config().expect("load config");
    let view = SettingsView::from_loaded(&loaded);

    for text in [
        view.to_json_value().to_string(),
        format!("{view:?}"),
        format!("{loaded:?}"),
        loaded.public_json().to_string(),
        loaded.public_json_string().expect("public json string"),
    ] {
        assert!(!text.contains("loaded-secret-value"), "{text}");
    }
    assert_eq!(
        loaded.persisted_json()["source"]["password"],
        json!("loaded-secret-value")
    );
    assert_eq!(
        loaded.persisted_json()["custom_root"],
        json!({"keep": true})
    );
    // SourceSettings Debug redacts env references too.
    let mut env_data = base_config();
    env_data["source"]["password_env"] = json!("MIRKO_ENV_NAME");
    let loaded = MeetingConfig::from_json_value(&env_data).expect("env config");
    assert!(!format!("{loaded:?}").contains("MIRKO_ENV_NAME"));
    let view = SettingsView::from_loaded(&loaded);
    assert!(!view.to_json_value().to_string().contains("MIRKO_ENV_NAME"));
    assert!(view.source.password_env_configured);
    assert!(view.source.credential_configured);

    // Basic typed filter input default behavior.
    let input = LineageFiltersInput {
        agenda: Some(FilterValues::One("1.1".to_owned())),
        r#type: Some(FilterValues::Many(vec!["CR".to_owned()])),
        ..LineageFiltersInput::default()
    };
    assert_eq!(
        input.to_filters(),
        LineageFilters {
            agenda: vec!["1.1".to_owned()],
            r#type: vec!["CR".to_owned()],
            ..LineageFilters::default()
        }
    );
    let view = LineageView {
        id: "x".to_owned(),
        label: "X".to_owned(),
        filters: LineageFilters::default(),
    };
    assert_eq!(LineageViewInput::new("x", "X").to_view(), view);
}
