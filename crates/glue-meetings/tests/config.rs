//! Offline tests for legacy v1 `meeting.json` parsing/validation/serialization
//! (S6-02).

use std::fs;
use std::path::Path;

use glue_meetings::config::{
    load_config, validate_config, ConfigError, Hours, LineageFilters, LineageView, MailSettings,
    MeetingConfig, PathSettings, PollSettings, SourceSettings, SyncSettings, UiSettings,
    DEFAULT_AGENDA_GLOB, DEFAULT_DRAFTS_PATH, DEFAULT_EXCEL_PATH, DEFAULT_INBOX_PATH,
    SCHEMA_VERSION,
};
use glue_meetings::policy::{PolicyTemplate, SessionPolicy, TagMatchMode};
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

fn error_text(error: &ConfigError) -> String {
    error.messages().join("\n")
}

fn assert_error_contains(data: &Value, expected: &str) {
    let error = validate_config(data).expect_err("expected invalid config");
    let text = error_text(&error);
    assert!(
        text.contains(expected),
        "expected {expected:?} in error:\n{text}"
    );
}

#[test]
fn minimal_config_uses_defaults() {
    let config = validate_config(&minimal_config()).expect("valid minimal config");

    assert_eq!(config.schema_version, SCHEMA_VERSION);
    assert_eq!(config.meeting.hours, Hours::default());
    assert_eq!(config.meeting.hours.start, "09:00");
    assert_eq!(config.meeting.hours.end, "18:00");
    assert_eq!(config.mail, None);
    assert_eq!(config.paths, PathSettings::default());
    assert_eq!(config.paths.drafts, DEFAULT_DRAFTS_PATH);
    assert_eq!(config.paths.inbox, DEFAULT_INBOX_PATH);
    assert_eq!(config.paths.agenda_glob, DEFAULT_AGENDA_GLOB);
    assert_eq!(config.paths.excel, DEFAULT_EXCEL_PATH);
    assert_eq!(config.poll, PollSettings::default());
    assert_eq!(config.sync, SyncSettings::default());
    assert!(config.sync.lazy_drafts);
    assert_eq!(config.ui, UiSettings::default());
    assert!(config.tracked_seed.is_empty());
    assert_eq!(config.meeting_tags, vec!["SA3#130".to_owned()]);
    assert_eq!(config.policy, None);
    assert_eq!(
        config.source.endpoint_id(),
        "ftp://10.10.10.10:21/Meetings_3GPP_SYNC/SA3"
    );
}

#[test]
fn full_config_maps_all_sections() {
    let mut data = minimal_config();
    data["source"]["password_env"] = json!("MIRKO_FTP_PASSWORD");
    data["source"]["tls"] = json!("explicit");
    data["mail"] = json!({"kind": "mbox", "path": "/home/ben/mail/sa3-130.mbox"});
    data["paths"] = json!({
        "drafts": "Inbox/Drafts",
        "inbox": "Inbox",
        "agenda_glob": "AgendaWithTdocAllocation_*.htm",
        "excel": "S3-26_meeting_allocation.xlsx"
    });
    data["poll"] = json!({
        "meeting_interval_s": 30,
        "idle_interval_s": 300,
        "mail_interval_s": 60,
        "backoff_max_s": 120,
        "jitter": 0.1
    });
    data["tracked_seed"] = json!(["S3-264481", "s3-264388"]);
    data["ui"] = json!({"default_mode": "lineage", "bar_color": "#2457c5"});
    data["meeting_tags"] = json!(["sa3 # 130", "SA3#130", "SA3#131"]);

    let loaded = MeetingConfig::from_json_value(&data).expect("valid full config");
    let config = &loaded.config;

    assert_eq!(
        config.source.password_env.as_deref(),
        Some("MIRKO_FTP_PASSWORD")
    );
    assert_eq!(config.source.tls, "explicit");
    assert_eq!(
        config.mail,
        Some(MailSettings {
            kind: "mbox".to_owned(),
            path: Some("/home/ben/mail/sa3-130.mbox".to_owned()),
            eml_dir: None
        })
    );
    assert!((config.poll.jitter - 0.1).abs() < f64::EPSILON);
    assert_eq!(config.tracked_seed, vec!["S3-264481", "S3-264388"]);
    assert_eq!(config.ui.default_mode, "lineage");
    assert_eq!(config.ui.bar_color, "#2457c5");
    assert_eq!(config.meeting_tags, vec!["SA3#130", "SA3#131"]);
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
}

#[test]
fn unknown_keys_warn_at_every_level_and_are_preserved() {
    let mut data = minimal_config();
    data["unexpected"] = json!(true);
    data["meeting"]["subtitle"] = json!("x");
    data["meeting"]["hours"] = json!({"start": "09:00", "end": "17:00", "lunch": true});
    data["source"]["proxy"] = json!("none");
    data["mail"] = json!({"kind": "mbox", "path": "/tmp/mail.mbox", "unknown_mail": 1});
    data["paths"] = json!({"drafts": "Drafts", "extra": "x"});
    data["poll"] = json!({"meeting_interval_s": 30, "unknown": 1});
    data["sync"] = json!({"lazy_drafts": false, "extra_sync": true});
    data["ui"] = json!({
        "default_mode": "auto",
        "theme": "dark",
        "lineage_views": [{
            "id": "lineage-1",
            "label": "Lineage",
            "filters": {"agenda": "5.3", "unexpected": true},
            "extra": true
        }]
    });

    let loaded = MeetingConfig::from_json_value(&data).expect("valid config with unknown keys");
    let warnings = loaded.warnings.join("\n");
    for needle in [
        "unexpected: unknown key ignored",
        "meeting.subtitle: unknown key ignored",
        "meeting.hours.lunch: unknown key ignored",
        "source.proxy: unknown key ignored",
        "mail.unknown_mail: unknown key ignored",
        "paths.extra: unknown key ignored",
        "poll.unknown: unknown key ignored",
        "sync.extra_sync: unknown key ignored",
        "ui.theme: unknown key ignored",
        "ui.lineage_views[0].extra: unknown key ignored",
        "ui.lineage_views[0].filters.unexpected: unknown key ignored",
    ] {
        assert!(
            warnings.contains(needle),
            "missing {needle:?} in:\n{warnings}"
        );
    }

    // Unknown keys stay in the raw value and in the merged serialized value.
    assert_eq!(loaded.raw_value["unexpected"], json!(true));
    assert_eq!(loaded.raw_value["meeting"]["subtitle"], json!("x"));
    assert_eq!(loaded.raw_value["meeting"]["hours"]["lunch"], json!(true));
    let serialized = loaded.to_json_value();
    assert_eq!(serialized["unexpected"], json!(true));
    assert_eq!(serialized["meeting"]["subtitle"], json!("x"));
    assert_eq!(serialized["meeting"]["hours"]["lunch"], json!(true));
    assert_eq!(serialized["source"]["proxy"], json!("none"));
    assert_eq!(serialized["paths"]["extra"], json!("x"));
    assert_eq!(serialized["ui"]["theme"], json!("dark"));
    assert_eq!(serialized["ui"]["lineage_views"][0]["extra"], json!(true));
    assert_eq!(
        serialized["ui"]["lineage_views"][0]["filters"]["unexpected"],
        json!(true)
    );
    // Legacy single-string lineage filters are normalized to arrays.
    assert_eq!(
        serialized["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["5.3"])
    );
}

#[test]
fn schema_version_errors() {
    assert_error_contains(&json!({}), "schema_version: is required");
    assert_error_contains(
        &json!({"schema_version": 2}),
        "schema_version: unsupported version 2; expected 1",
    );
    assert_error_contains(
        &json!({"schema_version": "1"}),
        "schema_version: must be an integer",
    );
    assert_error_contains(
        &json!({"schema_version": true}),
        "schema_version: must be an integer",
    );
    assert_error_contains(
        &json!({"schema_version": null}),
        "schema_version: must be an integer",
    );
    assert_error_contains(
        &json!({"schema_version": 1.0}),
        "schema_version: must be an integer",
    );
}

#[test]
fn required_sections() {
    let error = validate_config(&json!({"schema_version": 1})).expect_err("missing sections");
    let text = error_text(&error);
    assert!(text.contains("meeting: is required"), "{text}");
    assert!(text.contains("source: is required"), "{text}");
}

#[test]
fn meeting_field_errors() {
    let cases: &[(&str, Value, &str)] = &[
        ("id", json!(""), "meeting.id"),
        ("title", json!(""), "meeting.title"),
        ("timezone", json!("Mars Olympus"), "meeting.timezone"),
        ("timezone", json!("Europe//Prague"), "meeting.timezone"),
        ("timezone", json!("../UTC"), "meeting.timezone"),
        ("timezone", json!("/UTC"), "meeting.timezone"),
        ("days", json!(["not-a-date"]), "not an ISO date"),
        ("days", json!(["2026-02-30"]), "not an ISO date"),
        ("days", json!([]), "meeting.days: must not be empty"),
        ("tdoc_series_prefix", json!("banana"), "must look like"),
        ("tdoc_series_prefix", json!("S3 26"), "must look like"),
    ];
    for (field, value, expected) in cases {
        let mut data = minimal_config();
        data["meeting"][field] = value.clone();
        assert_error_contains(&data, expected);
    }
}

#[test]
fn valid_timezones_and_hours() {
    for timezone in [
        "UTC",
        "Europe/Prague",
        "Etc/GMT+5",
        "America/Argentina/Buenos_Aires",
    ] {
        let mut data = minimal_config();
        data["meeting"]["timezone"] = json!(timezone);
        validate_config(&data).unwrap_or_else(|error| panic!("{timezone}: {error}"));
    }

    let mut data = minimal_config();
    data["meeting"]["hours"] = json!({"start": "25:00", "end": "18:00"});
    assert_error_contains(&data, "must be HH:MM");

    data["meeting"]["hours"] = json!({"start": "18:00", "end": "09:00"});
    assert_error_contains(&data, "start must be before end");

    data["meeting"]["hours"] = json!({"start": "09:00", "end": "09:00"});
    assert_error_contains(&data, "start must be before end");

    data["meeting"]["hours"] = json!({"start": "09:00", "end": "09:01"});
    let config = validate_config(&data).expect("valid hours");
    assert_eq!(config.meeting.hours.start, "09:00");
    assert_eq!(config.meeting.hours.end, "09:01");
}

#[test]
fn duplicate_meeting_days_warn() {
    let mut data = minimal_config();
    data["meeting"]["days"] = json!(["2026-10-12", "2026-10-12"]);
    let loaded = MeetingConfig::from_json_value(&data).expect("valid config");
    assert!(
        loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("duplicate date")),
        "{:?}",
        loaded.warnings
    );
}

#[test]
fn source_field_errors() {
    let cases: &[(&str, Value, &str)] = &[
        ("kind", json!("sneakernet"), "source.kind"),
        ("protocol", json!("gopher"), "source.protocol"),
        ("host", json!(""), "source.host"),
        (
            "host",
            json!("ftp.example.org\nEVIL"),
            "source.host: must not contain control characters",
        ),
        ("host", json!("ftp example"), "must not contain whitespace"),
        ("base_path", json!("relative/path"), "must start with '/'"),
        (
            "base_path",
            json!("/Meetings_3GPP_SYNC/../etc"),
            "must not contain '..'",
        ),
        ("tls", json!("maybe"), "source.tls"),
        ("port", json!(0), "must be between 1 and 65535"),
        ("port", json!(70000), "must be between 1 and 65535"),
        ("port", json!("21"), "source.port: must be an integer"),
        ("port", json!(true), "source.port: must be an integer"),
    ];
    for (field, value, expected) in cases {
        let mut data = minimal_config();
        data["source"][field] = value.clone();
        assert_error_contains(&data, expected);
    }
}

#[test]
fn password_and_password_env_validation() {
    let mut data = minimal_config();
    data["source"]["password"] = json!("secret");
    data["source"]["password_env"] = json!("MIRKO_PASSWORD");
    assert_error_contains(&data, "not both");

    let mut data = minimal_config();
    data["source"]["password_env"] = json!("NOT-VALID");
    assert_error_contains(&data, "must be a valid environment variable");

    let mut data = minimal_config();
    data["source"]["password_env"] = json!("1INVALID");
    assert_error_contains(&data, "must be a valid environment variable");
}

#[test]
fn password_redaction_and_public_views() {
    let mut data = minimal_config();
    data["source"]["password"] = json!("s3cret");
    let loaded = MeetingConfig::from_json_value(&data).expect("valid config");
    let config = &loaded.config;

    assert_eq!(
        config.source.resolve_password(|_| None).unwrap(),
        Some("s3cret".to_owned())
    );
    assert!(!format!("{:?}", config.source).contains("s3cret"));
    assert!(!format!("{:?}", config).contains("s3cret"));
    assert!(!format!("{:?}", loaded).contains("s3cret"));
    assert_eq!(config.source.password.as_deref(), Some("s3cret"));

    // Persisted JSON keeps the literal password.
    assert_eq!(
        loaded.persisted_json()["source"]["password"],
        json!("s3cret")
    );
    assert!(loaded
        .persisted_json_string()
        .expect("serialize")
        .contains("s3cret"));
    assert_eq!(
        config.persisted_json()["source"]["password"],
        json!("s3cret")
    );

    // Public/redacted views remove secrets.
    for value in [
        loaded.public_json(),
        loaded.redacted_json(),
        config.public_json(),
        config.redacted_json(),
    ] {
        assert!(value["source"].get("password").is_none(), "{value}");
        assert!(value["source"].get("password_env").is_none(), "{value}");
        assert!(!value.to_string().contains("s3cret"));
    }
    assert!(!loaded
        .public_json_string()
        .expect("serialize")
        .contains("s3cret"));
    assert!(!loaded
        .redacted_json_string()
        .expect("serialize")
        .contains("s3cret"));
    assert!(!config
        .public_json_string()
        .expect("serialize")
        .contains("s3cret"));

    // password_env is also removed from public view.
    let mut env_data = minimal_config();
    env_data["source"]["password_env"] = json!("MIRKO_TEST_PASSWORD");
    let env_loaded = MeetingConfig::from_json_value(&env_data).expect("valid config");
    let public = env_loaded.public_json();
    assert!(public["source"].get("password_env").is_none());
    assert!(env_loaded
        .persisted_json()
        .get("source")
        .and_then(|source| source.get("password_env"))
        .is_some());
}

#[test]
fn resolve_password_literal_env_and_missing() {
    let mut data = minimal_config();
    data["source"]["password_env"] = json!("MIRKO_TEST_PASSWORD");
    let config = validate_config(&data).expect("valid config");

    assert_eq!(
        config
            .source
            .resolve_password(|name| {
                assert_eq!(name, "MIRKO_TEST_PASSWORD");
                Some("from-env".to_owned())
            })
            .expect("env present"),
        Some("from-env".to_owned())
    );

    let error = config
        .source
        .resolve_password(|_| None)
        .expect_err("missing env");
    assert!(error_text(&error).contains("is not set"), "{error}");
    assert!(error.paths().contains(&"source.password_env"));

    let anonymous = validate_config(&minimal_config()).expect("valid config");
    assert_eq!(anonymous.source.resolve_password(|_| None).unwrap(), None);
}

#[test]
fn endpoint_id_uses_protocol_default_port() {
    let mut data = minimal_config();
    data["source"]["protocol"] = json!("https");
    data["source"].as_object_mut().unwrap().remove("port");
    let config = validate_config(&data).expect("valid config");
    assert_eq!(config.source.effective_port(), 443);
    assert_eq!(
        config.source.endpoint_id(),
        "https://10.10.10.10:443/Meetings_3GPP_SYNC/SA3"
    );

    let mut ftps = minimal_config();
    ftps["source"]["protocol"] = json!("FTPS");
    ftps["source"].as_object_mut().unwrap().remove("port");
    let config = validate_config(&ftps).expect("valid config");
    assert_eq!(config.source.protocol, "ftps");
    assert_eq!(config.source.effective_port(), 21);
}

#[test]
fn mail_validation_and_warnings() {
    let mut data = minimal_config();
    data["mail"] = json!({"kind": "mbox"});
    assert_error_contains(&data, "mail.path");

    data["mail"] = json!({"kind": "eml"});
    assert_error_contains(&data, "mail.eml_dir");

    data["mail"] = json!({"kind": "carrier-pigeon"});
    assert_error_contains(&data, "mail.kind");

    data["mail"] = json!("not-an-object");
    assert_error_contains(&data, "mail: must be an object");

    data["mail"] = json!({
        "kind": "mbox",
        "path": "/tmp/mail.mbox",
        "eml_dir": "/tmp/mail"
    });
    let loaded = MeetingConfig::from_json_value(&data).expect("valid mbox");
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("ignored when kind is 'mbox'")));
    assert_eq!(
        loaded.config.mail.as_ref().unwrap().path.as_deref(),
        Some("/tmp/mail.mbox")
    );

    data["mail"] = Value::Null;
    let loaded = MeetingConfig::from_json_value(&data).expect("null mail");
    assert_eq!(loaded.config.mail, None);
}

#[test]
fn paths_must_stay_inside_meeting_folder() {
    for value in [
        "/absolute/path",
        "../escape",
        "~/mail",
        "Drafts\\..\\escape",
    ] {
        let mut data = minimal_config();
        data["paths"] = json!({"drafts": value});
        let error = validate_config(&data).expect_err("unsafe path");
        let text = error_text(&error);
        assert!(
            text.contains("must be relative") || text.contains("must not contain '..'"),
            "{value}: {text}"
        );
    }

    let mut data = minimal_config();
    data["paths"] = json!({"drafts": "bad\npath"});
    assert_error_contains(&data, "must not contain control characters");

    // Empty optional strings fall back to defaults without errors.
    data["paths"] = json!({"drafts": ""});
    let config = validate_config(&data).expect("default path");
    assert_eq!(config.paths.drafts, DEFAULT_DRAFTS_PATH);
}

#[test]
fn sync_validation() {
    let mut data = minimal_config();
    data["sync"] = json!({"lazy_drafts": "yes"});
    assert_error_contains(&data, "sync.lazy_drafts: must be true or false");

    data["sync"] = json!({"lazy_drafts": false});
    let config = validate_config(&data).expect("valid sync");
    assert!(!config.sync.lazy_drafts);
}

#[test]
fn poll_validation() {
    let cases: &[(&str, Value, &str)] = &[
        ("meeting_interval_s", json!(0), ">= 1"),
        ("idle_interval_s", json!(-1), ">= 1"),
        ("mail_interval_s", json!(1.5), "must be an integer"),
        ("jitter", json!(-0.1), ">= 0"),
        ("jitter", json!(1.5), "<= 1"),
        ("jitter", json!("0.2"), "must be a number"),
        ("jitter", json!(true), "must be a number"),
        (
            "auto_sync",
            json!("yes"),
            "poll.auto_sync: must be true or false",
        ),
    ];
    for (field, value, expected) in cases {
        let mut data = minimal_config();
        let mut poll = serde_json::Map::new();
        poll.insert((*field).to_owned(), value.clone());
        data["poll"] = Value::Object(poll);
        assert_error_contains(&data, expected);
    }
}

#[test]
fn tracked_seed_validation_and_duplicates() {
    let mut data = minimal_config();
    data["tracked_seed"] = json!(["S3-264481", "S3-26abcd", "s3-264388"]);
    let error = validate_config(&data).expect_err("invalid seed");
    assert!(error_text(&error).contains("tracked_seed[1]"));
    assert!(error_text(&error).contains("must be a canonical TDoc"));

    data["tracked_seed"] = json!(["S3-264481", "S3-264481", "s3-264388"]);
    let loaded = MeetingConfig::from_json_value(&data).expect("valid seeds");
    assert_eq!(loaded.config.tracked_seed, vec!["S3-264481", "S3-264388"]);
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("duplicate TDoc")));
}

#[test]
fn tracked_seed_is_generalized_via_policy() {
    let mut data = minimal_config();
    data["meeting"]["id"] = json!("SA2#42");
    data["meeting"]["title"] = json!("SA2#42");
    data["meeting"]["tdoc_series_prefix"] = json!("S2-26");
    data["meeting_tags"] = json!(["SA2#42"]);
    data["tracked_seed"] = json!(["S2-2600001", "s2-2600002", "S3-264481"]);

    let error = validate_config(&data).expect_err("cross-group seed");
    let text = error_text(&error);
    assert!(text.contains("tracked_seed[2]"), "{text}");

    data["tracked_seed"] = json!(["S2-2600001", "s2-2600002"]);
    let config = validate_config(&data).expect("valid SA2 seeds");
    assert_eq!(config.tracked_seed, vec!["S2-2600001", "S2-2600002"]);
}

#[test]
fn ui_validation() {
    let mut data = minimal_config();
    data["ui"] = json!({"default_mode": "hologram"});
    assert_error_contains(&data, "ui.default_mode");

    for bar_color in ["#12345", "2457c5", "#2457c5ff", "red"] {
        data["ui"] = json!({"bar_color": bar_color});
        assert_error_contains(&data, "ui.bar_color");
    }

    data["ui"] = json!({"lineage_views": "not-a-list"});
    assert_error_contains(&data, "ui.lineage_views");

    data["ui"] = json!({"lineage_views": [{"label": "No id"}]});
    assert_error_contains(&data, "ui.lineage_views[0].id");

    data["ui"] = json!({"lineage_views": [{"id": "view", "label": ""}]});
    assert_error_contains(&data, "ui.lineage_views[0].label");

    data["ui"] = json!({"lineage_views": [{"id": "bad id", "label": "View"}]});
    assert_error_contains(&data, "ui.lineage_views[0].id");

    data["ui"] = json!({
        "lineage_views": [
            {"id": "same", "label": "One"},
            {"id": "same", "label": "Two"}
        ]
    });
    assert_error_contains(&data, "duplicate lineage view id");

    data["ui"] = json!({"lineage_views": [{"id": "view", "label": "x".repeat(81)}]});
    assert_error_contains(&data, "ui.lineage_views[0].label");

    data["ui"] = json!({
        "lineage_views": [{"id": "view", "label": "View", "filters": {"tracked": "yes"}}]
    });
    assert_error_contains(&data, "ui.lineage_views[0].filters.tracked");

    data["ui"] = json!({
        "lineage_views": [{"id": "view", "label": "View", "filters": {"agenda": [1]}}]
    });
    assert_error_contains(&data, "ui.lineage_views[0].filters.agenda[0]");

    data["ui"] = json!({
        "lineage_views": [{"id": "view", "label": "View", "filters": {"state": 3}}]
    });
    assert_error_contains(&data, "ui.lineage_views[0].filters.state");

    data["ui"] = json!({
        "lineage_views": [{"id": "view", "label": "View", "filters": "all"}]
    });
    assert_error_contains(&data, "ui.lineage_views[0].filters");

    data["ui"] = json!({
        "lineage_views": [{"id": "lineage-1", "label": "Lineage"}],
        "active_lineage_view": "missing"
    });
    assert_error_contains(&data, "ui.active_lineage_view");
}

#[test]
fn lineage_views_map_names_and_filters() {
    let mut data = minimal_config();
    data["ui"] = json!({
        "bar_color": "#2457c5",
        "lineage_views": [
            {
                "id": "lineage-1",
                "label": "Agenda 5.3.1.3",
                "filters": {
                    "agenda": ["5.3.1.3", "5.3.1.4"],
                    "type": ["CR", "LS in"],
                    "state": ["agreed"],
                    "source": ["Huawei", "Nokia"],
                    "tracked": true,
                    "include_ephemeral": false,
                    "hide_withdrawn": true,
                    "hide_not_treated": true,
                    "hide_unknown": true,
                    "show_hidden": true
                }
            },
            {
                "id": "tracked",
                "label": "Tracked only",
                "filters": {"tracked": true}
            }
        ],
        "active_lineage_view": "tracked"
    });

    let config = validate_config(&data).expect("valid lineage views");
    assert_eq!(
        config.ui.lineage_views,
        vec![
            LineageView {
                id: "lineage-1".to_owned(),
                label: "Agenda 5.3.1.3".to_owned(),
                filters: LineageFilters {
                    agenda: vec!["5.3.1.3".to_owned(), "5.3.1.4".to_owned()],
                    r#type: vec!["CR".to_owned(), "LS in".to_owned()],
                    state: vec!["agreed".to_owned()],
                    source: vec!["Huawei".to_owned(), "Nokia".to_owned()],
                    tracked: true,
                    include_ephemeral: false,
                    hide_withdrawn: true,
                    hide_not_treated: true,
                    hide_unknown: true,
                    show_hidden: true,
                }
            },
            LineageView {
                id: "tracked".to_owned(),
                label: "Tracked only".to_owned(),
                filters: LineageFilters {
                    tracked: true,
                    ..LineageFilters::default()
                }
            }
        ]
    );
    assert_eq!(config.ui.active_lineage_view.as_deref(), Some("tracked"));
}

#[test]
fn lineage_view_legacy_string_filters_are_migrated() {
    let mut data = minimal_config();
    data["ui"] = json!({
        "lineage_views": [{
            "id": "lineage-1",
            "label": "Legacy",
            "filters": {
                "agenda": "5.3.1.3",
                "type": "CR",
                "state": "agreed",
                "source": "Huawei"
            }
        }]
    });

    let loaded = MeetingConfig::from_json_value(&data).expect("valid legacy filters");
    assert_eq!(
        loaded.config.ui.lineage_views[0].filters,
        LineageFilters {
            agenda: vec!["5.3.1.3".to_owned()],
            r#type: vec!["CR".to_owned()],
            state: vec!["agreed".to_owned()],
            source: vec!["Huawei".to_owned()],
            ..LineageFilters::default()
        }
    );
    // Raw value is untouched; serialization normalizes the legacy strings.
    assert_eq!(
        loaded.raw_value["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!("5.3.1.3")
    );
    assert_eq!(
        loaded.to_json_value()["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["5.3.1.3"])
    );
}

#[test]
fn lineage_views_default_to_empty() {
    let config = validate_config(&minimal_config()).expect("valid config");
    assert!(config.ui.lineage_views.is_empty());
    assert_eq!(config.ui.active_lineage_view, None);
}

#[test]
fn meeting_tags_synthesis_validation_and_policy() {
    // Missing tags synthesize [meeting.id].
    let loaded = MeetingConfig::from_json_str(&minimal_config().to_string()).expect("valid");
    assert_eq!(loaded.config.meeting_tags, vec!["SA3#130".to_owned()]);
    let policy = loaded.policy().expect("policy");
    assert_eq!(policy.identity.accepted_tags, vec!["SA3#130".to_owned()]);
    assert_eq!(policy.identity.tag_match_mode, TagMatchMode::FirstDetected);
    assert_eq!(policy.tdoc.family, "S3");
    assert_eq!(policy.tdoc.series_prefix, "S3-26");
    assert_eq!(policy.tdoc.year_digits, 2);
    assert_eq!(policy.tdoc.serial_digits, 4);
    assert!(policy.agenda.certified);

    // Empty explicit tags also synthesize [meeting.id].
    let mut data = minimal_config();
    data["meeting_tags"] = json!([]);
    let loaded = MeetingConfig::from_json_value(&data).expect("valid");
    assert_eq!(loaded.config.meeting_tags, vec!["SA3#130".to_owned()]);

    // Explicit tags are validated/normalized via S6-01 identity policy.
    data["meeting_tags"] = json!([" sa3 # 131 ", "SA3#131", "SA3#132"]);
    let loaded = MeetingConfig::from_json_value(&data).expect("valid");
    assert_eq!(
        loaded.config.meeting_tags,
        vec!["SA3#131".to_owned(), "SA3#132".to_owned()]
    );
    assert_eq!(
        loaded.policy().expect("policy").identity.accepted_tags,
        vec!["SA3#131".to_owned(), "SA3#132".to_owned()]
    );

    data["meeting_tags"] = json!(["SA3#130", ""]);
    let error = validate_config(&data).expect_err("empty tag");
    assert!(error_text(&error).contains("meeting_tags[1]"));

    data["meeting_tags"] = json!("not-an-array");
    assert_error_contains(&data, "meeting_tags: must be an array of strings");

    data["meeting_tags"] = json!(["!!!"]);
    let error = validate_config(&data).expect_err("tag without letters/digits");
    assert!(error_text(&error).contains("meeting_tags"), "{error}");
}

#[test]
fn policy_synthesis_and_overrides() {
    // Legacy prefix family selects template.
    let mut data = minimal_config();
    data["meeting"]["tdoc_series_prefix"] = json!("S2-26");
    data["meeting"]["id"] = json!("SA2#1");
    data["meeting"]["title"] = json!("SA2#1");
    let loaded = MeetingConfig::from_json_value(&data).expect("valid SA2");
    let policy = loaded.policy().expect("policy");
    assert_eq!(policy.tdoc.family, "S2");
    assert_eq!(policy.tdoc.serial_digits, 5);
    assert_eq!(policy.tdoc.total_digits(), 7);
    assert!(!policy.agenda.certified);

    // policy_template shorthand is normalized into policy.template.
    data["policy_template"] = json!("sa2");
    let loaded = MeetingConfig::from_json_value(&data).expect("valid template");
    assert_eq!(
        loaded.config.policy.as_ref().unwrap().template,
        Some(PolicyTemplate::Sa2)
    );
    let policy = loaded.policy().expect("policy");
    assert_eq!(policy.tdoc.serial_digits, 5);
    let serialized = loaded.to_json_value();
    assert_eq!(serialized["policy"]["template"], json!("sa2"));
    assert!(serialized.get("policy_template").is_none());

    // Explicit policy object with template works too.
    data.as_object_mut().unwrap().remove("policy_template");
    data["policy"] = json!({"template": "sa2"});
    let loaded = MeetingConfig::from_json_value(&data).expect("valid policy");
    assert_eq!(loaded.policy().expect("policy").tdoc.serial_digits, 5);

    // Template mismatch is a validation error.
    data["policy"] = json!({"template": "sa3"});
    let error = validate_config(&data).expect_err("template mismatch");
    assert!(error_text(&error).contains("policy"), "{error}");

    // Conflicting policy_template and policy.template is an error.
    let mut conflict = minimal_config();
    conflict["policy_template"] = json!("sa3");
    conflict["policy"] = json!({"template": "sa2"});
    let error = validate_config(&conflict).expect_err("conflict");
    assert!(
        error_text(&error).contains("conflicts with policy_template"),
        "{error}"
    );

    // Explicit policy override of remote layout is applied.
    let mut override_data = minimal_config();
    override_data["policy"] = json!({
        "remote": {
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "drafts": "Custom/Drafts",
            "inbox": "Custom/Inbox",
            "agenda_glob": "Agenda_*.htm",
            "excel": "custom.xlsx"
        }
    });
    let loaded = MeetingConfig::from_json_value(&override_data).expect("valid override");
    let policy = loaded.policy().expect("policy");
    assert_eq!(policy.remote.drafts, "Custom/Drafts");
    assert_eq!(policy.remote.excel, "custom.xlsx");
    let serialized = loaded.to_json_value();
    assert_eq!(
        serialized["policy"]["remote"]["drafts"],
        json!("Custom/Drafts")
    );
    assert_eq!(
        serialized["policy"]["remote"]["excel"],
        json!("custom.xlsx")
    );

    // Unknown keys inside policy produce warnings, not errors.
    override_data["policy"]["unknown_policy_key"] = json!(1);
    override_data["policy"]["remote"]["unknown_remote_key"] = json!(1);
    let loaded = MeetingConfig::from_json_value(&override_data).expect("valid policy unknown");
    let warnings = loaded.warnings.join("\n");
    assert!(warnings.contains("policy.unknown_policy_key"));
    assert!(warnings.contains("policy.remote.unknown_remote_key"));
}

#[test]
fn policy_error_is_reported_for_unknown_family_prefix() {
    let mut data = minimal_config();
    data["meeting"]["tdoc_series_prefix"] = json!("123-26");
    let error = validate_config(&data).expect_err("policy rejects family without letters");
    assert!(
        error.paths().contains(&"meeting.tdoc_series_prefix"),
        "{error}"
    );
}

#[test]
fn load_config_from_file_and_bom() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("meeting.json");
    fs::write(&path, minimal_config().to_string()).expect("write config");

    let loaded = load_config(&path).expect("load config");
    assert_eq!(loaded.config.meeting.id, "SA3#130");
    assert_eq!(loaded.config.meeting.title, "SA3#130 Prague");
    assert!(loaded.warnings.is_empty());

    // UTF-8 BOM is accepted for files, strings and bytes.
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(minimal_config().to_string().as_bytes());
    fs::write(&path, &bytes).expect("write BOM config");
    let loaded = MeetingConfig::load_path(&path).expect("load BOM file");
    assert_eq!(loaded.config.meeting.id, "SA3#130");
    let loaded = MeetingConfig::from_json_bytes(&bytes).expect("load BOM bytes");
    assert_eq!(loaded.config.meeting.id, "SA3#130");
    let text = String::from_utf8(bytes).expect("utf8");
    let loaded = MeetingConfig::from_json_str(&text).expect("load BOM string");
    assert_eq!(loaded.config.meeting.id, "SA3#130");
}

#[test]
fn load_config_errors() {
    let dir = tempdir().expect("tempdir");
    let missing = dir.path().join("missing.json");
    let error = MeetingConfig::load_path(&missing).expect_err("missing file");
    assert!(error_text(&error).contains("file not found"));

    let invalid_json = dir.path().join("bad.json");
    fs::write(&invalid_json, "{not json").expect("write bad json");
    let error = MeetingConfig::load_path(&invalid_json).expect_err("invalid json");
    assert!(error_text(&error).contains("invalid JSON"));
    assert!(error_text(&error).contains("line 1"));

    let array = dir.path().join("array.json");
    fs::write(&array, "[]").expect("write array");
    let error = MeetingConfig::load_path(&array).expect_err("non-object root");
    assert!(error_text(&error).contains("configuration root must be an object"));

    let error = MeetingConfig::from_json_bytes(&[0xFF, 0xFE]).expect_err("invalid utf8");
    assert!(error_text(&error).contains("UTF-8"));

    let error = MeetingConfig::from_json_str("[]").expect_err("non-object root");
    assert!(error_text(&error).contains("root must be an object"));
}

#[cfg(unix)]
#[test]
fn load_config_warns_when_literal_password_is_world_readable() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().expect("tempdir");
    let mut data = minimal_config();
    data["source"]["password"] = json!("s3cret");
    let path = dir.path().join("meeting.json");
    fs::write(&path, data.to_string()).expect("write config");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 644");

    let loaded = MeetingConfig::load_path(&path).expect("load config");
    assert!(
        loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("chmod 600")),
        "{:?}",
        loaded.warnings
    );
    assert!(!format!("{:?}", loaded).contains("s3cret"));

    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    let loaded = MeetingConfig::load_path(&path).expect("load config");
    assert!(!loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("chmod 600")));
}

#[test]
fn serialization_is_deterministic_and_preserves_unknown_fields() {
    let mut data = minimal_config();
    data["x_unknown"] = json!({"nested": [1, 2, 3]});
    data["meeting"]["x_meeting"] = json!("keep");
    data["source"]["x_source"] = json!("keep");
    data["ui"] = json!({
        "lineage_views": [{
            "id": "view",
            "label": "View",
            "x_view": true,
            "filters": {"agenda": "5.3", "x_filter": "keep"}
        }]
    });
    let loaded = MeetingConfig::from_json_value(&data).expect("valid config");

    let first = loaded.to_json_string().expect("serialize");
    let second = loaded.to_json_string().expect("serialize");
    assert_eq!(first, second);
    assert!(first.ends_with('\n'));
    assert_eq!(first, loaded.persisted_json_string().expect("serialize"));

    let parsed: Value = serde_json::from_str(&first).expect("parse serialized");
    assert_eq!(parsed["x_unknown"], json!({"nested": [1, 2, 3]}));
    assert_eq!(parsed["meeting"]["x_meeting"], json!("keep"));
    assert_eq!(parsed["source"]["x_source"], json!("keep"));
    assert_eq!(parsed["ui"]["lineage_views"][0]["x_view"], json!(true));
    assert_eq!(
        parsed["ui"]["lineage_views"][0]["filters"]["x_filter"],
        json!("keep")
    );
    assert_eq!(
        parsed["ui"]["lineage_views"][0]["filters"]["agenda"],
        json!(["5.3"])
    );
    assert_eq!(parsed["meeting_tags"], json!(["SA3#130"]));

    // Typed canonical serialization is also deterministic and round-trips.
    let config = loaded.config.clone();
    let canonical = config.to_json_string().expect("canonical");
    assert_eq!(canonical, config.to_json_string().expect("canonical"));
    let reloaded = MeetingConfig::from_json_str(&canonical).expect("reload canonical");
    assert_eq!(reloaded.config.meeting, config.meeting);
    assert_eq!(reloaded.config.source, config.source);
    assert_eq!(reloaded.config.poll, config.poll);
    assert_eq!(reloaded.config.ui, config.ui);
    assert_eq!(reloaded.config.meeting_tags, config.meeting_tags);
}

#[test]
fn policy_defaults_for_legacy_sa3_prefix_and_explicit_template() {
    let loaded = MeetingConfig::from_json_str(&minimal_config().to_string()).expect("valid");
    let policy: SessionPolicy = loaded.policy().expect("policy");
    assert_eq!(policy.identity.meeting_id, "SA3#130");
    assert_eq!(policy.identity.display_title, "SA3#130 Prague");
    assert_eq!(policy.identity.accepted_tags, vec!["SA3#130".to_owned()]);
    assert_eq!(policy.tdoc.family, "S3");

    let mut data = minimal_config();
    data["meeting"]["tdoc_series_prefix"] = json!("S1-26");
    data["meeting"]["id"] = json!("SA1#1");
    data["meeting"]["title"] = json!("SA1#1");
    let loaded = MeetingConfig::from_json_value(&data).expect("valid SA1");
    let policy = loaded.policy().expect("policy");
    assert_eq!(policy.tdoc.family, "S1");
    assert!(!policy.agenda.certified);
    assert_eq!(loaded.config.meeting_tags, vec!["SA1#1".to_owned()]);
}

#[test]
fn paths_are_not_rewritten_to_absolute_in_serialization() {
    let loaded = MeetingConfig::from_json_str(&minimal_config().to_string()).expect("valid");
    let value = loaded.to_json_value();
    for key in ["drafts", "inbox", "agenda_glob", "excel"] {
        let path = value["paths"][key].as_str().expect("string path");
        assert!(!Path::new(path).is_absolute(), "{key}: {path}");
        assert!(!path.starts_with('~'), "{key}: {path}");
    }
    assert_eq!(value["paths"]["drafts"], json!(DEFAULT_DRAFTS_PATH));
    assert_eq!(
        loaded.config.source,
        SourceSettings {
            kind: "local".to_owned(),
            protocol: "ftp".to_owned(),
            host: "10.10.10.10".to_owned(),
            port: Some(21),
            base_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
            username: Some("anonymous".to_owned()),
            password: None,
            password_env: None,
            tls: "none".to_owned(),
        }
    );
}
