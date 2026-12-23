//! Offline tests for the locked Specs title-catalog update/check operation.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use glue_3gpp::{
    Catalog, CatalogEntry, CatalogUpdateSelection, NativeTitleSource,
    DEFAULT_TITLE_SOURCE_BASE_URL, MAX_TITLE_PAGE_BYTES,
};
use glue_core::config::Config;
use glue_core::events::EventLog;
use glue_core::lock::ResourceLock;
use glue_specs::{
    EnvMap, ScanOutcome, SpecsCatalogError, SpecsControlStore, SpecsRuntime, SpecsSettings,
    ENV_NO_WATCHER, SPECS_CATALOG_RESOURCE,
};
use tempfile::tempdir;

const SERIES_33_PAGE: &str = r#"
<table>
  <tr><td>TS <a href="/dynareport/33117.htm">33.117</a></td>
      <td>Catalogue of general security assurance requirements</td></tr>
  <tr><td>TR <a href="/dynareport/33858.htm">33.858</a></td>
      <td>Study on security aspects of enhanced support of Non-Public Networks</td></tr>
</table>
"#;

const SERIES_24_PAGE: &str = r#"
<table>
  <tr><td>TS <a href="/dynareport/24501.htm">24.501</a></td>
      <td>Non-Access-Stratum (NAS) protocol (updated)</td></tr>
</table>
"#;

fn settings_for(root: &Path) -> SpecsSettings {
    let state_dir = root.join("state");
    let internal = root.join("internal.sock");
    let toml = format!(
        r#"
role = "specs"
state_dir = "{}"
public_listener = "127.0.0.1:8080"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_OPERATOR_TOKEN" }}
"#,
        state_dir.display(),
        internal.display()
    );
    let config = Config::from_toml_str(&toml).expect("test config is valid");
    SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_NO_WATCHER, "1"))
        .expect("settings resolve")
}

fn entry(doc_type: &str, number: &str, title: &str, series: &str) -> CatalogEntry {
    CatalogEntry::new(doc_type, number, title, series)
}

fn catalog(
    generated_at: &str,
    source: &str,
    series: &[&str],
    entries: &[(&str, CatalogEntry)],
) -> Catalog {
    Catalog {
        generated_at: Some(generated_at.to_owned()),
        source: Some(source.to_owned()),
        series: series.iter().map(|value| (*value).to_owned()).collect(),
        specs: entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    }
}

fn assert_on_disk_catalog_matches(settings: &SpecsSettings, expected: &Catalog) {
    let loaded = Catalog::load_tolerant(&settings.catalog_path);
    assert!(loaded.is_ok(), "catalog file parses: {:?}", loaded.error);
    let actual = loaded.catalog;
    assert_eq!(actual.generated_at, expected.generated_at);
    assert_eq!(actual.source, expected.source);
    assert_eq!(actual.series, expected.series);
    assert_eq!(actual.specs.len(), expected.specs.len());
    for (key, expected_entry) in &expected.specs {
        let actual_entry = actual
            .specs
            .get(key)
            .unwrap_or_else(|| panic!("missing catalog entry {key}"));
        assert_eq!(
            actual_entry.doc_type, expected_entry.doc_type,
            "type for {key}"
        );
        assert_eq!(actual_entry.title, expected_entry.title, "title for {key}");
    }
}

fn write_catalog(settings: &SpecsSettings, catalog: &Catalog) {
    catalog
        .write_to(&settings.catalog_path)
        .expect("write fixture catalog");
}

fn add_archive_files(settings: &SpecsSettings, names: &[&str]) {
    fs::create_dir_all(&settings.archive_dir).unwrap();
    for name in names {
        fs::write(settings.archive_dir.join(name), b"%PDF-1.4\n").unwrap();
    }
}

fn events(settings: &SpecsSettings) -> Vec<glue_core::events::Event> {
    EventLog::open(settings.state_dir.join("operations.db"))
        .unwrap()
        .list_after(0, 1000)
        .unwrap()
}

fn assert_no_atomic_temp_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".glue-part-") && !name.ends_with(".tmp"),
            "unexpected temporary file {name} in {}",
            dir.display()
        );
    }
}

fn assert_lock_released(settings: &SpecsSettings) {
    let lock = ResourceLock::try_acquire(settings.state_dir.join("locks"), SPECS_CATALOG_RESOURCE)
        .expect("acquire check succeeds");
    assert!(
        lock.is_some(),
        "catalog lock must be released after the operation"
    );
}

#[test]
fn series_and_documents_update_merges_writes_rescans_events_and_releases_lock() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    add_archive_files(
        &settings,
        &[
            "33117-j01.pdf",
            "33858-i10.pdf",
            "24501-j01.pdf",
            "33999-j01.pdf",
        ],
    );
    let existing = catalog(
        "2025-01-01T00:00:00+00:00",
        "old-source",
        &["24", "38"],
        &[
            ("24.501", entry("TS", "24.501", "Old mobility title", "24")),
            ("33.999", entry("TR", "33.999", "Kept existing title", "33")),
            ("38.133", entry("TS", "38.133", "Existing 38 title", "38")),
        ],
    );
    write_catalog(&settings, &existing);

    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert!(events(&settings).is_empty());
    let scan_count_before = runtime.status().scan_count;
    let revision_before = runtime.index().snapshot_revision();

    let selection =
        CatalogUpdateSelection::from_cli(Some("33"), Some("24.501"), false, false, None).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&calls);
    let source = move |series: &str| -> Result<String, String> {
        recorder.lock().unwrap().push(series.to_owned());
        match series {
            "24" => Ok(SERIES_24_PAGE.to_owned()),
            "33" => Ok(SERIES_33_PAGE.to_owned()),
            other => Err(format!("unexpected series {other}")),
        }
    };

    let outcome = runtime
        .update_catalog_with_source(&selection, &source)
        .expect("catalog update succeeds");
    assert_eq!(*calls.lock().unwrap(), vec!["24", "33"]);
    assert_eq!(outcome.fetched_series, vec!["24", "33"]);
    assert!(outcome.failed_series.is_empty());
    assert!(outcome.warnings.is_empty());
    assert!(outcome.wrote_catalog);
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.success());

    let updated = &outcome.catalog;
    assert_eq!(
        updated.title_for("33.117"),
        Some("Catalogue of general security assurance requirements")
    );
    assert_eq!(
        updated.title_for("33.858"),
        Some("Study on security aspects of enhanced support of Non-Public Networks")
    );
    assert_eq!(
        updated.title_for("24.501"),
        Some("Non-Access-Stratum (NAS) protocol (updated)")
    );
    assert_eq!(updated.title_for("33.999"), Some("Kept existing title"));
    assert_eq!(updated.title_for("38.133"), Some("Existing 38 title"));
    assert_eq!(updated.series, vec!["24", "33", "38"]);
    assert_eq!(
        updated.source.as_deref(),
        Some(DEFAULT_TITLE_SOURCE_BASE_URL)
    );

    let generated_at = updated
        .generated_at
        .as_deref()
        .expect("generated_at is set");
    assert_ne!(generated_at, "2025-01-01T00:00:00+00:00");
    chrono::DateTime::parse_from_rfc3339(generated_at).expect("generated_at is RFC3339");
    assert!(generated_at.ends_with("+00:00"));

    // The tolerant loader intentionally consumes only type/title from entry
    // objects, so compare content fields rather than number/series metadata.
    assert_on_disk_catalog_matches(&settings, updated);
    assert_no_atomic_temp_files(&settings.state_dir);
    assert_no_atomic_temp_files(settings.catalog_path.parent().unwrap());

    let runtime_catalog = runtime.catalog();
    assert_eq!(
        runtime_catalog.title_for("33.858"),
        Some("Study on security aspects of enhanced support of Non-Public Networks")
    );
    let results = runtime.index().search("33.858", false, None);
    assert!(
        results.iter().any(|entry| {
            entry.doc_key == "33.858"
                && entry.title
                    == "Study on security aspects of enhanced support of Non-Public Networks"
        }),
        "rescan must expose updated title in search results: {results:?}"
    );
    assert_eq!(runtime.index().snapshot_revision(), revision_before + 1);
    assert_eq!(runtime.status().scan_count, scan_count_before + 1);

    let emitted = events(&settings);
    assert_eq!(emitted.len(), 1, "events: {emitted:?}");
    assert_eq!(emitted[0].kind, "spec.catalog_updated");
    assert_eq!(emitted[0].source, "specs");
    assert_eq!(emitted[0].payload["generated_at"], generated_at);
    let expected_key = format!("spec.catalog_updated:{generated_at}");
    assert_eq!(emitted[0].key.as_deref(), Some(expected_key.as_str()));

    // A second unchanged scan emits no duplicate catalog event.
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Unchanged { .. }
    ));
    assert_eq!(events(&settings).len(), 1);

    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn all_series_continues_after_failed_and_empty_series_and_writes() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    let existing = catalog(
        "2025-01-01T00:00:00+00:00",
        "old-source",
        &["38"],
        &[("38.133", entry("TS", "38.133", "Existing latest", "38"))],
    );
    write_catalog(&settings, &existing);
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();

    let selection = CatalogUpdateSelection::from_cli(None, None, true, false, None).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&calls);
    let source = move |series: &str| -> Result<String, String> {
        recorder.lock().unwrap().push(series.to_owned());
        match series {
            "21" => Err("connection refused".to_owned()),
            "22" => Ok("<html><body>no table rows</body></html>".to_owned()),
            other => Ok(format!(
                "<tr><td>TS <a>{other}.001</a></td><td>Series {other} title</td></tr>"
            )),
        }
    };

    let outcome = runtime
        .update_catalog_with_source(&selection, &source)
        .expect("partial all-series update succeeds");
    assert_eq!(calls.lock().unwrap().len(), 18);
    assert_eq!(outcome.failed_series, vec!["21", "22"]);
    assert_eq!(outcome.fetched_series.len(), 16);
    assert_eq!(outcome.warnings.len(), 2, "{:?}", outcome.warnings);
    assert!(outcome.warnings[0].contains("could not fetch series 21"));
    assert!(outcome.warnings[0].contains("connection refused"));
    assert!(outcome.warnings[1].contains("no titles found for series 22"));
    assert!(outcome.wrote_catalog);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.catalog.title_for("38.133"), Some("Existing latest"));
    assert_eq!(outcome.catalog.title_for("33.001"), Some("Series 33 title"));
    assert!(outcome.catalog.specs.contains_key("23.001"));

    assert_on_disk_catalog_matches(&settings, &outcome.catalog);
    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn all_sources_failing_existing_catalog_rewrites_and_exits_one() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    let existing = catalog(
        "2025-01-01T00:00:00+00:00",
        "old-source",
        &["33"],
        &[("33.999", entry("TR", "33.999", "Existing kept", "33"))],
    );
    write_catalog(&settings, &existing);
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();

    let selection =
        CatalogUpdateSelection::from_cli(Some("24,33"), None, false, false, None).unwrap();
    let source = |_series: &str| -> Result<String, String> { Err("network down".to_owned()) };
    let outcome = runtime
        .update_catalog_with_source(&selection, &source)
        .expect("all-failure refresh still returns an outcome");
    assert!(outcome.fetched_series.is_empty());
    assert_eq!(outcome.failed_series, vec!["24", "33"]);
    assert!(outcome
        .warnings
        .iter()
        .any(|warning| warning.contains("network down")));
    assert!(outcome.wrote_catalog);
    assert_eq!(outcome.exit_code, 1);
    assert!(!outcome.success());
    assert_eq!(outcome.catalog.title_for("33.999"), Some("Existing kept"));
    assert_ne!(
        outcome.catalog.generated_at.as_deref(),
        Some("2025-01-01T00:00:00+00:00")
    );

    assert_on_disk_catalog_matches(&settings, &outcome.catalog);
    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn all_sources_failing_empty_catalog_does_not_write_or_scan() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    let existing = catalog("2025-01-01T00:00:00+00:00", "old-source", &[], &[]);
    write_catalog(&settings, &existing);
    let before = fs::read_to_string(&settings.catalog_path).unwrap();
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    let scan_count_before = runtime.status().scan_count;
    let revision_before = runtime.index().snapshot_revision();

    let selection =
        CatalogUpdateSelection::from_cli(Some("24,33"), None, false, false, None).unwrap();
    let source = |_series: &str| -> Result<String, String> { Err("network down".to_owned()) };
    let outcome = runtime
        .update_catalog_with_source(&selection, &source)
        .expect("outcome returned");
    assert!(outcome.fetched_series.is_empty());
    assert_eq!(outcome.failed_series, vec!["24", "33"]);
    assert!(!outcome.wrote_catalog);
    assert_eq!(outcome.exit_code, 1);
    assert!(outcome
        .warnings
        .iter()
        .any(|warning| warning == "no metadata could be fetched"));

    assert_eq!(fs::read_to_string(&settings.catalog_path).unwrap(), before);
    assert_eq!(runtime.status().scan_count, scan_count_before);
    assert_eq!(runtime.index().snapshot_revision(), revision_before);
    assert!(events(&settings).is_empty());
    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn check_only_reports_missing_without_fetch_write_or_scan_event() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    add_archive_files(&settings, &["33117-j01.pdf", "33328-h10.pdf"]);
    let existing = catalog(
        "2025-01-01T00:00:00+00:00",
        "old-source",
        &["33"],
        &[("33.117", entry("TS", "33.117", "Present title", "33"))],
    );
    write_catalog(&settings, &existing);
    let before = fs::read_to_string(&settings.catalog_path).unwrap();
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    let scan_count_before = runtime.status().scan_count;
    let revision_before = runtime.index().snapshot_revision();

    let selection = CatalogUpdateSelection::from_cli(
        None,
        None,
        false,
        true,
        Some(settings.archive_dir.clone()),
    )
    .unwrap();
    let source = |_series: &str| -> Result<String, String> {
        panic!("check-only mode must not fetch series pages")
    };
    let outcome = runtime
        .update_catalog_with_source(&selection, &source)
        .expect("check returns an outcome");
    assert_eq!(outcome.check_missing, vec!["33.328"]);
    assert_eq!(outcome.exit_code, 1);
    assert!(!outcome.success());
    assert!(!outcome.wrote_catalog);
    assert!(outcome.fetched_series.is_empty());
    assert!(outcome.failed_series.is_empty());
    assert!(outcome.warnings.is_empty());
    assert_eq!(fs::read_to_string(&settings.catalog_path).unwrap(), before);
    assert_eq!(runtime.status().scan_count, scan_count_before);
    assert_eq!(runtime.index().snapshot_revision(), revision_before);
    assert!(events(&settings).is_empty());
    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn check_catalog_exit_zero_when_complete_and_exit_two_for_invalid_selection() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    add_archive_files(&settings, &["33117-j01.pdf", "33328-h10.pdf"]);
    let existing = catalog(
        "2025-01-01T00:00:00+00:00",
        "old-source",
        &["33"],
        &[
            ("33.117", entry("TS", "33.117", "Present 117", "33")),
            ("33.328", entry("TS", "33.328", "Present 328", "33")),
        ],
    );
    write_catalog(&settings, &existing);
    let before = fs::read_to_string(&settings.catalog_path).unwrap();
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    let scan_count_before = runtime.status().scan_count;

    let selection = CatalogUpdateSelection::from_cli(
        None,
        None,
        false,
        false,
        Some(settings.archive_dir.clone()),
    )
    .unwrap();
    let outcome = runtime.check_catalog(&selection).expect("check succeeds");
    assert!(outcome.check_missing.is_empty());
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.success());
    assert!(!outcome.wrote_catalog);
    assert_eq!(fs::read_to_string(&settings.catalog_path).unwrap(), before);
    assert_eq!(runtime.status().scan_count, scan_count_before);
    assert!(events(&settings).is_empty());

    let invalid = CatalogUpdateSelection {
        series: vec!["bad".to_owned()],
        check: true,
        static_dir: Some(settings.archive_dir.clone()),
        ..CatalogUpdateSelection::default()
    };
    let outcome = runtime
        .check_catalog(&invalid)
        .expect("selection failure is an Ok outcome");
    assert_eq!(outcome.exit_code, 2);
    assert!(!outcome.wrote_catalog);
    assert!(outcome
        .error
        .as_deref()
        .is_some_and(|error| error.contains("invalid series")));
    assert_eq!(outcome.warnings.len(), 1);
    assert_eq!(fs::read_to_string(&settings.catalog_path).unwrap(), before);
    assert_eq!(runtime.status().scan_count, scan_count_before);
    assert!(events(&settings).is_empty());

    let missing_static = CatalogUpdateSelection {
        check: true,
        static_dir: None,
        ..CatalogUpdateSelection::default()
    };
    let outcome = runtime
        .check_catalog(&missing_static)
        .expect("missing static dir is an Ok outcome");
    assert_eq!(outcome.exit_code, 2);
    assert!(!outcome.wrote_catalog);
    assert!(outcome
        .error
        .as_deref()
        .is_some_and(|error| error.contains("no static directory")));
    assert_eq!(fs::read_to_string(&settings.catalog_path).unwrap(), before);
    assert_eq!(runtime.status().scan_count, scan_count_before);

    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn busy_lock_returns_typed_busy_without_mutation_and_releases_after_success() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    let existing = catalog(
        "2025-01-01T00:00:00+00:00",
        "old-source",
        &["33"],
        &[("33.999", entry("TR", "33.999", "Existing kept", "33"))],
    );
    write_catalog(&settings, &existing);
    let before = fs::read_to_string(&settings.catalog_path).unwrap();
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    let scan_count_before = runtime.status().scan_count;
    let revision_before = runtime.index().snapshot_revision();

    let held = ResourceLock::acquire(settings.state_dir.join("locks"), SPECS_CATALOG_RESOURCE)
        .expect("test acquires catalog lock");
    let selection = CatalogUpdateSelection::from_cli(Some("33"), None, false, false, None).unwrap();
    let panicking = |_: &str| -> Result<String, String> { panic!("locked update must not fetch") };
    let error = runtime
        .update_catalog_with_source(&selection, &panicking)
        .expect_err("busy lock rejects update");
    assert!(matches!(error, SpecsCatalogError::Busy));
    assert!(error.to_string().contains("already running"));
    assert_eq!(fs::read_to_string(&settings.catalog_path).unwrap(), before);
    assert_eq!(runtime.status().scan_count, scan_count_before);
    assert_eq!(runtime.index().snapshot_revision(), revision_before);
    assert!(events(&settings).is_empty());
    drop(held);

    let source = |series: &str| -> Result<String, String> {
        if series == "33" {
            Ok(SERIES_33_PAGE.to_owned())
        } else {
            Err(format!("unexpected series {series}"))
        }
    };
    let outcome = runtime
        .update_catalog_with_source(&selection, &source)
        .expect("update succeeds after lock release");
    assert!(outcome.wrote_catalog);
    assert_eq!(outcome.exit_code, 0);
    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn malformed_existing_catalog_returns_typed_load_error_without_overwrite() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    fs::create_dir_all(settings.catalog_path.parent().unwrap()).unwrap();
    fs::write(&settings.catalog_path, "{definitely not json").unwrap();
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    let scan_count_before = runtime.status().scan_count;
    let revision_before = runtime.index().snapshot_revision();

    let selection = CatalogUpdateSelection::from_cli(Some("33"), None, false, false, None).unwrap();
    let panicking = |_: &str| -> Result<String, String> { panic!("malformed load must not fetch") };
    let error = runtime
        .update_catalog_with_source(&selection, &panicking)
        .expect_err("malformed catalog rejects update");
    match &error {
        SpecsCatalogError::Load { path, message } => {
            assert_eq!(path, &settings.catalog_path);
            assert!(message.contains("cannot read metadata catalog"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(error.to_string().contains("failed to load title catalog"));
    assert_eq!(
        fs::read_to_string(&settings.catalog_path).unwrap(),
        "{definitely not json"
    );
    assert_eq!(runtime.status().scan_count, scan_count_before);
    assert_eq!(runtime.index().snapshot_revision(), revision_before);
    assert!(events(&settings).is_empty());
    assert_lock_released(&settings);
    runtime.shutdown();
}

#[test]
fn runtime_catalog_types_and_constants_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync + ?Sized>() {}
    assert_send_sync::<SpecsCatalogError>();
    assert_send_sync::<NativeTitleSource>();
    assert_eq!(MAX_TITLE_PAGE_BYTES, 4 * 1024 * 1024);
    assert_eq!(SPECS_CATALOG_RESOURCE, "specs.catalog");
    // Control store remains usable alongside catalog updates.
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    let store = SpecsControlStore::open(settings.state_dir.join("operations.db")).unwrap();
    assert!(store.scan_baseline().unwrap().is_some());
    runtime.shutdown();
}
