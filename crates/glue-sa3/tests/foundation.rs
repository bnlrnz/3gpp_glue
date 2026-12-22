//! S5-01 foundation tests: SA3 settings, paths, models and status manifest.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use glue_core::config::Config;
use glue_sa3::config::{
    normalize_meeting_identifier, Sa3Settings, DEFAULT_BASE_PATH, DEFAULT_FTP_PORT,
    DEFAULT_FTP_SERVER, DEFAULT_MY_COMPANY, DEFAULT_SYNC_PATH, DEFAULT_TIMEOUT_SECS,
    INDEX_FILE_PREFIX, INDEX_FILE_SUFFIX,
};
use glue_sa3::model::{CachedIndex, Sa3Error, Sa3Meeting, Sa3Tdoc, TdocRow};
use glue_sa3::paths::Sa3Paths;
use glue_sa3::status::{
    collect_status, format_utc_iso, is_index_filename, meeting_from_index_filename,
    scan_cached_indexes, Sa3StatusManifest, SA3_STATUS_NAME, SA3_VERSION,
};
use serde_json::{json, Value};
use tempfile::tempdir;

fn sa3_config(dir: &Path, sa3_section: &str) -> Config {
    let state_dir = dir.join("state");
    let public = dir.join("run/public.sock");
    let internal = dir.join("run/internal.sock");
    let toml = format!(
        r#"
role = "sa3"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}

{sa3_section}
"#,
        state_dir.display(),
        public.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("test SA3 config is valid")
}

fn cached_index(meeting: &str, modified_at: DateTime<Utc>) -> CachedIndex {
    CachedIndex {
        meeting: meeting.to_owned(),
        filename: format!("{INDEX_FILE_PREFIX}{meeting}{INDEX_FILE_SUFFIX}"),
        path: Path::new("/var/lib/glue/sa3/workbooks")
            .join(format!("{INDEX_FILE_PREFIX}{meeting}{INDEX_FILE_SUFFIX}")),
        size_bytes: 42,
        modified_at,
        sha256: None,
    }
}

fn object_keys(value: &Value) -> BTreeSet<String> {
    value
        .as_object()
        .expect("JSON object")
        .keys()
        .cloned()
        .collect()
}

fn keys(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn settings_defaults_match_legacy_sa3_values() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path(), "");
    let state = dir.path().join("state");
    let settings = Sa3Settings::from_config(&config);

    assert_eq!(settings.ftp_server, DEFAULT_FTP_SERVER);
    assert_eq!(settings.ftp_server, "ftp.3gpp.org");
    assert_eq!(settings.ftp_port, DEFAULT_FTP_PORT);
    assert_eq!(settings.ftp_port, 21);
    assert_eq!(settings.base_path, DEFAULT_BASE_PATH);
    assert_eq!(settings.base_path, "/tsg_sa/WG3_Security");
    assert_eq!(settings.sync_path, DEFAULT_SYNC_PATH);
    assert_eq!(settings.sync_path, "/Meetings_3GPP_SYNC/SA3");
    assert_eq!(settings.my_company, DEFAULT_MY_COMPANY);
    assert_eq!(settings.my_company, "BSI");
    assert_eq!(settings.timeout_secs, DEFAULT_TIMEOUT_SECS);
    assert_eq!(settings.timeout_secs, 30);
    assert_eq!(settings.timeout(), Duration::from_secs(30));

    assert_eq!(settings.paths.state_dir, state);
    assert_eq!(settings.paths.workbooks_dir, state.join("workbooks"));
    assert_eq!(settings.paths.downloads_dir, state.join("downloads"));
    assert_eq!(settings.paths.control_db_path, state.join("operations.db"));
    assert_eq!(settings.paths.lock_dir, state.join("locks"));
    assert_eq!(settings.paths(), &settings.paths);
}

#[test]
fn settings_overrides_paths_and_normalizes_remote_slashes() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let workbooks = dir.path().join("custom-workbooks");
    let downloads = dir.path().join("custom-downloads");
    let section = format!(
        r#"
[sa3]
workbooks_dir = "{}"
downloads_dir = "{}"
ftp_server = "ftp.example.org"
ftp_port = 2121
base_path = "/tsg_sa/WG3_Security///"
sync_path = "/Meetings_3GPP_SYNC/SA3/"
my_company = "Example Corp"
timeout_secs = 45
"#,
        workbooks.display(),
        downloads.display()
    );
    let config = sa3_config(dir.path(), &section);
    let settings = Sa3Settings::from_config(&config);

    assert_eq!(settings.ftp_server, "ftp.example.org");
    assert_eq!(settings.ftp_port, 2121);
    assert_eq!(settings.base_path, "/tsg_sa/WG3_Security");
    assert_eq!(settings.sync_path, "/Meetings_3GPP_SYNC/SA3");
    assert_eq!(settings.my_company, "Example Corp");
    assert_eq!(settings.timeout_secs, 45);
    assert_eq!(settings.timeout(), Duration::from_secs(45));

    assert_eq!(settings.paths.state_dir, state);
    assert_eq!(settings.paths.workbooks_dir, workbooks);
    assert_eq!(settings.paths.downloads_dir, downloads);
    assert_eq!(settings.paths.control_db_path, state.join("operations.db"));
    assert_eq!(settings.paths.lock_dir, state.join("locks"));
    assert_eq!(settings.paths.cache_dir(), workbooks);

    assert_eq!(
        settings.meeting_docs_path("TSGS3_125_Dallas").unwrap(),
        "/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );
    assert_eq!(
        settings.meeting_docs_https_url("TSGS3_125_Dallas").unwrap(),
        "https://ftp.example.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );
    assert_eq!(
        settings.meeting_index_filename("TSGS3_125_Dallas").unwrap(),
        "meeting_index_TSGS3_125_Dallas.xlsx"
    );
}

#[test]
fn default_meeting_paths_and_https_urls_match_legacy_derivation() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path(), "");
    let settings = Sa3Settings::from_config(&config);

    assert_eq!(
        settings.meeting_docs_path("TSGS3_125_Dallas").unwrap(),
        "/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );
    assert_eq!(
        settings.meeting_docs_https_url("TSGS3_125_Dallas").unwrap(),
        "https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );

    // Whitespace around an otherwise valid identifier is trimmed.
    assert_eq!(
        settings.meeting_docs_path("  TSGS3_125_Dallas  ").unwrap(),
        "/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs"
    );
    assert_eq!(
        normalize_meeting_identifier("  TSGS3_124  ").unwrap(),
        "TSGS3_124"
    );

    // A root base path still joins with a single slash.
    let root_section = "[sa3]\nbase_path = \"/\"\nsync_path = \"/\"\n";
    let root_config = sa3_config(dir.path(), root_section);
    let root_settings = Sa3Settings::from_config(&root_config);
    assert_eq!(root_settings.base_path, "/");
    assert_eq!(root_settings.sync_path, "/");
    assert_eq!(
        root_settings.meeting_docs_path("TSGS3_124").unwrap(),
        "/TSGS3_124/Docs"
    );
    assert_eq!(
        root_settings.meeting_docs_https_url("TSGS3_124").unwrap(),
        "https://ftp.3gpp.org/TSGS3_124/Docs"
    );
}

#[test]
fn invalid_meeting_identifiers_are_rejected() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path(), "");
    let settings = Sa3Settings::from_config(&config);

    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../secret",
        "TSGS3_125_Dallas/../../etc",
        "TSGS3/125",
        "TSGS3\\125",
        "TSGS3 125",
        "TSGS3_125\n",
        "TSGS3_125..",
        "TSGS3_125;rm",
    ] {
        assert!(
            matches!(
                settings.meeting_docs_path(bad),
                Err(Sa3Error::InvalidMeeting(identifier)) if identifier == bad
            ),
            "meeting {bad:?} must be rejected"
        );
        assert!(matches!(
            settings.meeting_docs_https_url(bad),
            Err(Sa3Error::InvalidMeeting(_))
        ));
        assert!(matches!(
            settings.meeting_index_filename(bad),
            Err(Sa3Error::InvalidMeeting(_))
        ));
    }
}

#[test]
fn paths_resolve_defaults_overrides_and_validate_non_empty() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");

    let defaults = Sa3Paths::from_config(&sa3_config(dir.path(), ""));
    assert_eq!(
        defaults,
        Sa3Paths {
            state_dir: state.clone(),
            workbooks_dir: state.join("workbooks"),
            downloads_dir: state.join("downloads"),
            control_db_path: state.join("operations.db"),
            lock_dir: state.join("locks"),
        }
    );
    assert!(defaults.validate().is_ok());
    assert_eq!(defaults.cache_dir(), defaults.workbooks_dir.as_path());

    let workbooks = dir.path().join("indexes");
    let downloads = dir.path().join("docs");
    let section = format!(
        "[sa3]\nworkbooks_dir = \"{}\"\ndownloads_dir = \"{}\"\n",
        workbooks.display(),
        downloads.display()
    );
    let overridden = Sa3Paths::from_config(&sa3_config(dir.path(), &section));
    assert_eq!(overridden.workbooks_dir, workbooks);
    assert_eq!(overridden.downloads_dir, downloads);
    assert_eq!(overridden.control_db_path, state.join("operations.db"));
    assert_eq!(overridden.lock_dir, state.join("locks"));
    assert!(overridden.validate().is_ok());

    let empty = Sa3Paths {
        state_dir: state,
        workbooks_dir: Default::default(),
        downloads_dir: dir.path().join("downloads"),
        control_db_path: dir.path().join("operations.db"),
        lock_dir: dir.path().join("locks"),
    };
    assert!(
        matches!(empty.validate(), Err(Sa3Error::Config(message)) if message.contains("workbooks_dir"))
    );
}

#[test]
fn status_manifest_matches_legacy_json_shape_and_health_strings() {
    let older = DateTime::from_timestamp(1_699_999_940, 0).unwrap();
    let newer = DateTime::from_timestamp(1_700_000_000, 0).unwrap();

    let none = Sa3StatusManifest::from_cached_indexes(&[]);
    let none_json = serde_json::to_value(&none).unwrap();
    assert_eq!(
        object_keys(&none_json),
        keys(&["name", "version", "health", "data", "capabilities", "links"])
    );
    assert_eq!(none.name, SA3_STATUS_NAME);
    assert_eq!(none.name, "SA3 Document Manager");
    assert_eq!(none.version, SA3_VERSION);
    assert_eq!(none.version, env!("CARGO_PKG_VERSION"));
    assert!(!none.version.is_empty());
    assert!(none.health.ok);
    assert_eq!(
        none.health.detail,
        "No cached meeting index found; select a meeting to download one."
    );
    assert_eq!(none.data.updated_at, None);
    assert_eq!(none.data.counts.indexes, 0);
    assert_eq!(none_json["data"]["counts"], json!({ "indexes": 0 }));
    assert_eq!(none_json["data"]["updated_at"], Value::Null);
    assert_eq!(none_json["capabilities"], json!([]));
    assert_eq!(
        none_json["links"],
        json!({
            "home": "/",
            "meetings": "/meetings",
            "filter_options": "/filter_options"
        })
    );
    assert_eq!(object_keys(&none_json["health"]), keys(&["ok", "detail"]));
    assert_eq!(
        object_keys(&none_json["data"]),
        keys(&["updated_at", "counts"])
    );
    assert_eq!(
        object_keys(&none_json["links"]),
        keys(&["home", "meetings", "filter_options"])
    );

    let single = Sa3StatusManifest::from_cached_indexes(&[cached_index("TSGS3_125_Dallas", older)]);
    assert!(single.health.ok);
    assert_eq!(single.health.detail, "1 cached meeting index available.");
    assert_eq!(single.data.counts.indexes, 1);
    assert_eq!(
        single.data.updated_at.as_deref(),
        Some("2023-11-14T22:12:20+00:00")
    );

    let multiple = Sa3StatusManifest::from_cached_indexes(&[
        cached_index("TSGS3_125_Dallas", older),
        cached_index("TSGS3_126_Goa", newer),
    ]);
    let multiple_json = serde_json::to_value(&multiple).unwrap();
    assert!(multiple.health.ok);
    assert_eq!(
        multiple.health.detail,
        "2 cached meeting indexes available."
    );
    assert_eq!(multiple.data.counts.indexes, 2);
    assert_eq!(
        multiple.data.updated_at.as_deref(),
        Some("2023-11-14T22:13:20+00:00")
    );
    assert_eq!(multiple_json["data"]["counts"], json!({ "indexes": 2 }));
    assert_eq!(
        multiple_json["data"]["updated_at"],
        json!("2023-11-14T22:13:20+00:00")
    );
    assert_eq!(multiple_json["capabilities"], json!([]));
}

#[test]
fn updated_at_format_matches_python_isoformat_for_zero_and_fractional_microseconds() {
    let zero = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    assert_eq!(format_utc_iso(zero), "2023-11-14T22:13:20+00:00");

    let fractional = DateTime::from_timestamp(1_700_000_000, 123_456_000).unwrap();
    assert_eq!(
        format_utc_iso(fractional),
        "2023-11-14T22:13:20.123456+00:00"
    );

    let half = DateTime::from_timestamp(1_700_000_000, 500_000_000).unwrap();
    assert_eq!(format_utc_iso(half), "2023-11-14T22:13:20.500000+00:00");

    let manifest = Sa3StatusManifest::from_cached_indexes(&[cached_index("TSGS3_1", fractional)]);
    assert_eq!(
        manifest.data.updated_at.as_deref(),
        Some("2023-11-14T22:13:20.123456+00:00")
    );
}

fn write_index_file(path: &Path, bytes: &[u8], modified: SystemTime) {
    fs::write(path, bytes).unwrap();
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(modified).unwrap();
}

#[test]
fn collect_status_scans_cached_indexes_read_only_and_ignores_other_files() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path(), "");
    let paths = Sa3Paths::from_config(&config);
    fs::create_dir_all(&paths.workbooks_dir).unwrap();

    let older_secs = 1_700_000_000u64 - 60;
    let newer_secs = 1_700_000_000u64;
    let older_time = SystemTime::UNIX_EPOCH + Duration::from_secs(older_secs);
    let newer_time = SystemTime::UNIX_EPOCH + Duration::from_secs(newer_secs);

    let older_path = paths
        .workbooks_dir
        .join("meeting_index_TSGS3_998_Test.xlsx");
    let newer_path = paths
        .workbooks_dir
        .join("meeting_index_TSGS3_999_Test.xlsx");
    write_index_file(&older_path, b"older cached index", older_time);
    write_index_file(&newer_path, b"newer cached index", newer_time);
    fs::write(paths.workbooks_dir.join("notes.txt"), "not an index").unwrap();
    fs::write(paths.workbooks_dir.join("other.xlsx"), "also not an index").unwrap();
    fs::create_dir_all(paths.workbooks_dir.join("meeting_index_dir.xlsx")).unwrap();

    let before: BTreeSet<_> = fs::read_dir(&paths.workbooks_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();

    let manifest = collect_status(&paths);
    assert!(manifest.health.ok);
    assert_eq!(
        manifest.health.detail,
        "2 cached meeting indexes available."
    );
    assert_eq!(manifest.data.counts.indexes, 2);
    assert_eq!(
        manifest.data.updated_at.as_deref(),
        Some("2023-11-14T22:13:20+00:00")
    );

    let after: BTreeSet<_> = fs::read_dir(&paths.workbooks_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "status scan must not mutate cache directory");

    let entries = scan_cached_indexes(&paths);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].meeting, "TSGS3_998_Test");
    assert_eq!(entries[0].filename, "meeting_index_TSGS3_998_Test.xlsx");
    assert_eq!(entries[0].path, older_path);
    assert_eq!(entries[0].size_bytes, b"older cached index".len() as u64);
    assert_eq!(entries[0].modified_at.timestamp(), older_secs as i64);
    assert_eq!(entries[0].sha256, None);
    assert_eq!(entries[1].meeting, "TSGS3_999_Test");
    assert_eq!(entries[1].path, newer_path);
    assert_eq!(entries[1].modified_at.timestamp(), newer_secs as i64);

    // The pure builder and scan agree on the manifest.
    assert_eq!(Sa3StatusManifest::from_cached_indexes(&entries), manifest);
}

#[test]
fn collect_status_tolerates_missing_or_non_directory_cache_without_mutating() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path(), "");
    let paths = Sa3Paths::from_config(&config);
    let state_dir = paths.state_dir.clone();
    assert!(!state_dir.exists());

    let manifest = collect_status(&paths);
    assert!(manifest.health.ok);
    assert_eq!(
        manifest.health.detail,
        "No cached meeting index found; select a meeting to download one."
    );
    assert_eq!(manifest.data.counts.indexes, 0);
    assert_eq!(manifest.data.updated_at, None);
    assert!(
        !state_dir.exists(),
        "status collection must not create the state directory"
    );

    // A regular file at the cache path is tolerated like a missing directory.
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(&paths.workbooks_dir, "not a directory").unwrap();
    let manifest = collect_status(&paths);
    assert!(manifest.health.ok);
    assert_eq!(manifest.data.counts.indexes, 0);
    assert_eq!(manifest.data.updated_at, None);

    // Only non-index files yield zero indexes and a healthy manifest.
    fs::remove_file(&paths.workbooks_dir).unwrap();
    fs::create_dir_all(&paths.workbooks_dir).unwrap();
    fs::write(paths.workbooks_dir.join("notes.txt"), "no indexes").unwrap();
    let manifest = collect_status(&paths);
    assert!(manifest.health.ok);
    assert_eq!(manifest.data.counts.indexes, 0);
    assert_eq!(manifest.data.updated_at, None);
}

#[test]
fn collect_status_uses_fractional_file_mtime_in_updated_at() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path(), "");
    let paths = Sa3Paths::from_config(&config);
    fs::create_dir_all(&paths.workbooks_dir).unwrap();

    let modified = SystemTime::UNIX_EPOCH
        + Duration::from_secs(1_700_000_000)
        + Duration::from_micros(123_456);
    let path = paths
        .workbooks_dir
        .join("meeting_index_TSGS3_997_Fractional.xlsx");
    write_index_file(&path, b"fractional", modified);

    let manifest = collect_status(&paths);
    assert_eq!(manifest.data.counts.indexes, 1);
    assert_eq!(
        manifest.data.updated_at.as_deref(),
        Some("2023-11-14T22:13:20.123456+00:00")
    );
}

#[test]
fn index_filename_helpers_match_legacy_glob() {
    assert!(is_index_filename("meeting_index_TSGS3_125_Dallas.xlsx"));
    assert!(is_index_filename("meeting_index_.xlsx"));
    assert!(!is_index_filename("meeting_index_TSGS3_125_Dallas.xls"));
    assert!(!is_index_filename("other_meeting_index_125.xlsx"));
    assert!(!is_index_filename("notes.txt"));
    assert!(!is_index_filename("meeting_index_125.xlsx.bak"));
    assert_eq!(
        meeting_from_index_filename("meeting_index_TSGS3_125_Dallas.xlsx"),
        Some("TSGS3_125_Dallas")
    );
    assert_eq!(meeting_from_index_filename("meeting_index_.xlsx"), Some(""));
    assert_eq!(meeting_from_index_filename("notes.txt"), None);
}

#[test]
fn model_serde_uses_legacy_column_names_and_defaults_missing_cells() {
    let row = Sa3Tdoc {
        tdoc: "S3-250001".to_owned(),
        agenda_item: "7.1".to_owned(),
        spec: "33.501".to_owned(),
        title: "Example".to_owned(),
        source: "BSI".to_owned(),
        doc_type: "CR".to_owned(),
        agenda_description: "Security architecture".to_owned(),
        release: "Rel-18".to_owned(),
        current_version: "18.0.0".to_owned(),
        related_wis: "WI1".to_owned(),
        tdoc_status: "Agreed".to_owned(),
        comment: "note".to_owned(),
        status: "ok".to_owned(),
    };
    let value = serde_json::to_value(&row).unwrap();
    assert_eq!(
        object_keys(&value),
        keys(&[
            "TDoc",
            "Agenda item",
            "Spec",
            "Title",
            "Source",
            "Type",
            "Agenda item description",
            "Release",
            "Current Version",
            "Related WIs",
            "TDoc Status",
            "Comment",
            "Status",
        ])
    );
    assert_eq!(value["TDoc"], "S3-250001");
    assert_eq!(value["Agenda item"], "7.1");
    assert_eq!(value["Type"], "CR");
    assert_eq!(value["Agenda item description"], "Security architecture");
    assert_eq!(value["Current Version"], "18.0.0");
    assert_eq!(value["Related WIs"], "WI1");
    assert_eq!(value["TDoc Status"], "Agreed");

    let legacy_json = json!({
        "TDoc": "S3-250002",
        "Agenda item": "7.2",
        "Spec": "33.501",
        "Title": "Second",
        "Source": "Nokia",
        "Type": "CR",
        "Agenda item description": "Desc",
        "Release": "Rel-19",
        "Current Version": "19.0.0",
        "Related WIs": "WI2",
        "TDoc Status": "Agreed",
        "Comment": "",
        "Status": ""
    });
    let decoded: Sa3Tdoc = serde_json::from_value(legacy_json.clone()).unwrap();
    assert_eq!(decoded.tdoc, "S3-250002");
    assert_eq!(decoded.doc_type, "CR");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), legacy_json);

    let partial: TdocRow = serde_json::from_value(json!({ "TDoc": "S3-250003" })).unwrap();
    assert_eq!(partial.tdoc, "S3-250003");
    assert_eq!(partial.agenda_item, "");
    assert_eq!(partial.title, "");
    assert_eq!(partial.comment, "");
    assert_eq!(partial.status, "");
    assert_eq!(
        partial,
        Sa3Tdoc {
            tdoc: "S3-250003".to_owned(),
            ..Default::default()
        }
    );

    let meeting = Sa3Meeting {
        name: "TSGS3_125_Dallas".to_owned(),
        number: Some(125),
        docs_ftp_path: "/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs".to_owned(),
        docs_https_url: "https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs".to_owned(),
    };
    let meeting_value = serde_json::to_value(&meeting).unwrap();
    assert_eq!(
        object_keys(&meeting_value),
        keys(&["name", "number", "docs_ftp_path", "docs_https_url"])
    );
    assert_eq!(meeting_value["number"], 125);
    let decoded_meeting: Sa3Meeting = serde_json::from_value(meeting_value).unwrap();
    assert_eq!(decoded_meeting, meeting);
    let unnamed: Sa3Meeting = serde_json::from_value(json!({
        "name": "TSGS3_125",
        "number": null,
        "docs_ftp_path": "/x/Docs",
        "docs_https_url": "https://ftp.3gpp.org/x/Docs"
    }))
    .unwrap();
    assert_eq!(unnamed.number, None);

    let cached = cached_index(
        "TSGS3_125_Dallas",
        DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    );
    let cached_value = serde_json::to_value(&cached).unwrap();
    assert_eq!(
        object_keys(&cached_value),
        keys(&[
            "meeting",
            "filename",
            "path",
            "size_bytes",
            "modified_at",
            "sha256"
        ])
    );
    assert_eq!(cached_value["meeting"], "TSGS3_125_Dallas");
    assert_eq!(cached_value["size_bytes"], 42);
    assert_eq!(cached_value["sha256"], Value::Null);
    let decoded_cached: CachedIndex = serde_json::from_value(cached_value).unwrap();
    assert_eq!(decoded_cached, cached);
}

#[test]
fn sa3_error_display_and_io_helper_are_informative() {
    let invalid = Sa3Error::InvalidMeeting("bad/id".to_owned());
    let message = invalid.to_string();
    assert!(message.contains("invalid meeting identifier"));
    assert!(message.contains("bad/id"));

    assert!(Sa3Error::Config("bad timeout".to_owned())
        .to_string()
        .contains("bad timeout"));
    assert!(Sa3Error::Parse("missing column".to_owned())
        .to_string()
        .contains("missing column"));
    assert!(Sa3Error::Status("unreadable".to_owned())
        .to_string()
        .contains("unreadable"));

    let io = Sa3Error::io(
        "/tmp/example.xlsx",
        std::io::Error::new(std::io::ErrorKind::NotFound, "file missing"),
    );
    let io_message = io.to_string();
    assert!(io_message.contains("/tmp/example.xlsx"));
    assert!(io_message.contains("file missing"));
}
