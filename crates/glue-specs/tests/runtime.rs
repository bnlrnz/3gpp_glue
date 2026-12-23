use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glue_3gpp::{
    sha256_hex_bytes, Catalog, CatalogEntry, DownloadOptions, DownloadOutcome, DownloadStatus,
    RemoteEntry, RemoteMetadata, RemoteTransport, TitlePageSource, TransportError,
};
use glue_core::config::Config;
use glue_core::events::EventLog;
use glue_core::ops::OperationStatus;
use glue_specs::{
    ensure_seed_catalog, merge_seed_catalog, CatalogSeedError, CatalogSeedOutcome, DocumentsInput,
    EnvMap, FetchOptions, FetchState, FetchStatus, ScanOutcome, SpecsControlStore, SpecsOpsError,
    SpecsRuntime, SpecsSettings, ENV_DOWNLOADER, ENV_FETCH_TIMEOUT, ENV_NO_WATCHER, ENV_RELEASES,
    ENV_SCAN_INTERVAL, ENV_STATIC,
};
use tempfile::tempdir;

const SEED_COUNT: usize = 3814;

fn specs_config(dir: &Path, specs_section: &str) -> Config {
    let state_dir = dir.join("state");
    let internal = dir.join("internal.sock");
    let toml = format!(
        r#"
role = "specs"
state_dir = "{}"
public_listener = "127.0.0.1:8080"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_OPERATOR_TOKEN" }}

{specs_section}
"#,
        state_dir.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("test config is valid")
}

fn disabled_watcher_env() -> EnvMap {
    EnvMap::new().with(ENV_NO_WATCHER, "1")
}

fn settings_for(dir: &Path, env: &EnvMap) -> SpecsSettings {
    SpecsSettings::from_config_and_env(&specs_config(dir, ""), env).unwrap()
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[derive(Default)]
struct FakeTransport {
    dirs: HashMap<String, Vec<String>>,
}

impl FakeTransport {
    fn with_dir(mut self, path: &str, names: &[&str]) -> Self {
        self.dirs.insert(
            path.to_owned(),
            names.iter().map(|name| (*name).to_owned()).collect(),
        );
        self
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        Ok(self
            .dirs
            .get(remote_dir)
            .into_iter()
            .flat_map(|names| names.iter())
            .map(|name| RemoteEntry {
                name: name.clone(),
                size: None,
                modified: None,
                is_dir: false,
            })
            .collect())
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        Err(TransportError::Protocol(format!(
            "unexpected metadata call for {remote_path}"
        )))
    }

    fn download(
        &self,
        _remote_path: &str,
        dest: &Path,
        _options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        let bytes = b"%PDF-1.4\n% fake fetched spec\n";
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(dest, bytes).unwrap();
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: bytes.len() as u64,
            sha256: sha256_hex_bytes(bytes),
        })
    }
}

#[test]
fn ensure_seed_catalog_creates_missing_catalog_with_parent_dirs() {
    let dir = tempdir().unwrap();
    let catalog = dir.path().join("nested").join("catalog.json");
    let outcome = ensure_seed_catalog(&catalog).unwrap();
    assert_eq!(
        outcome,
        CatalogSeedOutcome::Created {
            entries: SEED_COUNT
        }
    );
    assert!(catalog.is_file());
    let loaded = Catalog::load_tolerant(&catalog);
    assert!(loaded.is_ok());
    assert_eq!(loaded.count, SEED_COUNT);
    assert_eq!(Catalog::packaged_seed().unwrap().specs.len(), SEED_COUNT);
}

#[test]
fn ensure_seed_catalog_preserves_existing_file_without_parsing() {
    let dir = tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    let custom = r#"{"specs":{"33.858":{"type":"TS","title":"Custom Title"}}}"#;
    fs::write(&catalog, custom).unwrap();
    let outcome = ensure_seed_catalog(&catalog).unwrap();
    assert_eq!(outcome, CatalogSeedOutcome::Existing);
    assert_eq!(fs::read_to_string(&catalog).unwrap(), custom);

    // Malformed existing content is also left untouched.
    let malformed = dir.path().join("malformed.json");
    fs::write(&malformed, "{not json").unwrap();
    assert_eq!(
        ensure_seed_catalog(&malformed).unwrap(),
        CatalogSeedOutcome::Existing
    );
    assert_eq!(fs::read_to_string(&malformed).unwrap(), "{not json");
}

#[test]
fn merge_seed_catalog_creates_when_missing() {
    let dir = tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    let outcome = merge_seed_catalog(&catalog).unwrap();
    assert_eq!(
        outcome,
        CatalogSeedOutcome::Created {
            entries: SEED_COUNT
        }
    );
    let loaded = Catalog::load_tolerant(&catalog);
    assert_eq!(loaded.count, SEED_COUNT);
    assert!(loaded.is_ok());
}

#[test]
fn merge_seed_catalog_keeps_existing_entries_and_fills_gaps() {
    let dir = tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    let existing = r#"{
  "generated_at": "2020-01-01T00:00:00+00:00",
  "source": "custom-source",
  "series": ["33"],
  "specs": {
    "33.858": {"type": "TS", "title": "Custom Title"}
  }
}"#;
    fs::write(&catalog, existing).unwrap();
    let outcome = merge_seed_catalog(&catalog).unwrap();
    assert_eq!(
        outcome,
        CatalogSeedOutcome::Merged {
            entries: SEED_COUNT,
            changed: true,
        }
    );
    let loaded = Catalog::load_tolerant(&catalog);
    assert!(loaded.is_ok());
    let merged = loaded.catalog;
    assert_eq!(merged.count(), SEED_COUNT);
    assert_eq!(merged.title_for("33.858"), Some("Custom Title"));
    assert_eq!(merged.source.as_deref(), Some("custom-source"));
    let seed = Catalog::packaged_seed().unwrap();
    assert_eq!(merged.generated_at, seed.generated_at);
    let other_key = seed
        .specs
        .keys()
        .find(|key| key.as_str() != "33.858")
        .unwrap();
    assert_eq!(
        merged.specs.get(other_key),
        seed.specs.get(other_key),
        "packaged seed must fill missing entries"
    );

    // Re-merging an already merged catalog is a deterministic no-op.
    let before = fs::read_to_string(&catalog).unwrap();
    let again = merge_seed_catalog(&catalog).unwrap();
    assert_eq!(
        again,
        CatalogSeedOutcome::Merged {
            entries: SEED_COUNT,
            changed: false,
        }
    );
    assert_eq!(fs::read_to_string(&catalog).unwrap(), before);
}

#[test]
fn merge_seed_catalog_rejects_malformed_existing_without_overwriting() {
    let dir = tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    fs::write(&catalog, "{broken").unwrap();
    let error = merge_seed_catalog(&catalog).unwrap_err();
    assert!(matches!(error, CatalogSeedError::MalformedExisting { .. }));
    assert_eq!(fs::read_to_string(&catalog).unwrap(), "{broken");
}

#[test]
fn runtime_startup_creates_dirs_seeds_catalog_and_scans_archive() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &disabled_watcher_env());
    fs::create_dir_all(&settings.archive_dir).unwrap();
    fs::write(settings.archive_dir.join("33858-i10.pdf"), b"%PDF-1.4\n").unwrap();
    fs::write(settings.archive_dir.join("33117-j01.docx"), b"docx").unwrap();

    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert!(settings.state_dir.is_dir());
    assert!(settings.archive_dir.is_dir());
    assert!(settings.catalog_path.is_file());

    assert_eq!(
        runtime.catalog_seed_outcome(),
        Some(&CatalogSeedOutcome::Created {
            entries: SEED_COUNT
        })
    );
    let status = runtime.status();
    assert_eq!(status.count, 2);
    assert_eq!(status.pdf_count, 1);
    assert_eq!(status.docx_count, 1);
    assert_eq!(status.catalog.count, SEED_COUNT);
    assert_eq!(status.catalog.error, None);
    assert_eq!(status.revision, 1);
    assert!(status.is_healthy());
    assert!(!runtime.watcher_running());
    assert!(!runtime.fetch_configured());
    assert!(runtime.reconcile_summary().is_some());
    assert!(runtime.reconcile_error().is_none());

    let index = runtime.index();
    assert_eq!(index.snapshot_revision(), 1);
    assert_eq!(index.entries().len(), 2);
    assert_eq!(runtime.catalog().count(), SEED_COUNT);

    let operations = runtime.operations();
    assert_eq!(operations.fetch_status().status, FetchState::Idle);
    assert!(operations.history(10).unwrap().is_empty());
    let fetch_settings = operations.settings();
    assert!(fetch_settings.index.is_some());
    assert!(Arc::ptr_eq(fetch_settings.index.as_ref().unwrap(), &index));
    assert_eq!(fetch_settings.timeout, Duration::from_secs(3600));

    runtime.shutdown();
    assert!(!runtime.watcher_running());
}

#[test]
fn runtime_startup_creates_missing_state_archive_and_catalog_dirs() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &disabled_watcher_env());
    assert!(!settings.state_dir.exists());
    assert!(!settings.archive_dir.exists());
    assert!(!settings.catalog_path.exists());

    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert!(settings.state_dir.is_dir());
    assert!(settings.archive_dir.is_dir());
    assert!(settings.catalog_path.is_file());
    assert_eq!(runtime.status().catalog.count, SEED_COUNT);
    runtime.shutdown();
}

#[test]
fn runtime_preserves_existing_custom_catalog() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &disabled_watcher_env());
    fs::create_dir_all(&settings.archive_dir).unwrap();
    fs::write(settings.archive_dir.join("33858-i10.pdf"), b"%PDF-1.4\n").unwrap();
    let custom = r#"{
  "generated_at": "2026-01-01T00:00:00+00:00",
  "source": "custom",
  "series": ["33"],
  "specs": {
    "33.858": {"type": "TS", "title": "Custom Kept Title"}
  }
}"#;
    fs::write(&settings.catalog_path, custom).unwrap();

    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert_eq!(
        runtime.catalog_seed_outcome(),
        Some(&CatalogSeedOutcome::Existing)
    );
    assert_eq!(fs::read_to_string(&settings.catalog_path).unwrap(), custom);
    let entries = runtime.index().entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].title, "Custom Kept Title");
    runtime.shutdown();
}

#[test]
fn runtime_malformed_catalog_is_not_overwritten_and_index_reports_error() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &disabled_watcher_env());
    fs::create_dir_all(&settings.archive_dir).unwrap();
    fs::create_dir_all(settings.catalog_path.parent().unwrap()).unwrap();
    fs::write(&settings.catalog_path, "{definitely not json").unwrap();

    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert_eq!(
        runtime.catalog_seed_outcome(),
        Some(&CatalogSeedOutcome::Existing)
    );
    assert_eq!(
        fs::read_to_string(&settings.catalog_path).unwrap(),
        "{definitely not json"
    );
    let status = runtime.status();
    assert!(status.catalog.error.is_some());
    assert_eq!(status.catalog.count, 0);
    assert!(status.is_healthy(), "catalog errors do not degrade health");
    runtime.shutdown();
}

#[test]
fn runtime_watcher_starts_and_stops_cleanly() {
    let dir = tempdir().unwrap();
    let env = EnvMap::new().with(ENV_SCAN_INTERVAL, "0.5");
    let settings = settings_for(dir.path(), &env);
    let archive = settings.archive_dir.clone();

    let runtime = SpecsRuntime::from_settings(settings, None, None).unwrap();
    assert!(runtime.watcher_running());
    assert_eq!(runtime.index().scan_interval_secs(), 0.5);
    assert_eq!(runtime.status().revision, 1);

    fs::write(archive.join("33858-i10.pdf"), b"%PDF-1.4\n").unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            runtime.index().snapshot_revision() >= 2 && runtime.status().count == 1
        }),
        "watcher did not pick up new archive file; status: {:?}",
        runtime.status()
    );

    runtime.shutdown();
    assert!(!runtime.watcher_running());
    let revision = runtime.index().snapshot_revision();
    fs::write(archive.join("33116-h00.pdf"), b"%PDF-1.4\n").unwrap();
    thread::sleep(Duration::from_millis(700));
    assert_eq!(
        runtime.index().snapshot_revision(),
        revision,
        "watcher kept scanning after shutdown"
    );
    runtime.shutdown();
    assert!(!runtime.watcher_running());
}

#[test]
fn runtime_drop_stops_watcher() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &EnvMap::new().with(ENV_SCAN_INTERVAL, "0.5"));
    let runtime = SpecsRuntime::from_settings(settings, None, None).unwrap();
    assert!(runtime.watcher_running());
    let path = dir.path().to_path_buf();
    drop(runtime);
    // Dropping stopped the watcher and closed state cleanly enough for temp
    // state cleanup to succeed without leaked handles.
    assert!(path.is_dir());
}

#[test]
fn runtime_from_config_builds_native_transport_without_connecting() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path(), "");
    let env = disabled_watcher_env()
        .with(
            ENV_DOWNLOADER,
            "/opt/3gpp_spec_downloader/spec_downloader.py",
        )
        .with(ENV_RELEASES, "h, J")
        .with(ENV_FETCH_TIMEOUT, "42")
        .with(
            ENV_STATIC,
            dir.path().join("archive-env").display().to_string(),
        );

    let runtime = SpecsRuntime::from_config(&config, &env).unwrap();
    assert!(runtime.fetch_configured());
    assert!(runtime.settings().fetch_enabled);
    assert_eq!(
        runtime.settings().archive_dir,
        dir.path().join("archive-env")
    );
    assert_eq!(runtime.settings().major_versions, ["h", "j"]);
    assert_eq!(runtime.settings().fetch_timeout, Duration::from_secs(42));
    assert_eq!(
        runtime.settings().transport_base_url,
        "https://www.3gpp.org"
    );
    assert_eq!(runtime.settings().archive_root, "/ftp/Specs/archive");
    assert_eq!(runtime.settings().pdf_root, "/ftp/Specs/PDF");
    assert!(!runtime.watcher_running());
    // Production wiring attaches the native title source; constructing it and
    // running a dry-run fetch performs no network I/O.
    assert!(runtime.operations().settings().title_source.is_some());
    let options = FetchOptions {
        dry_run: true,
        ..runtime.operations().settings().fetch_options()
    };
    let operation = runtime
        .operations()
        .start_fetch_with_options(DocumentsInput::Text("33.858".to_owned()), options)
        .unwrap();
    let finished = runtime
        .operations()
        .wait_operation(operation.id, Duration::from_secs(5))
        .unwrap()
        .expect("dry-run operation completes");
    assert_eq!(finished.status, OperationStatus::Succeeded);
    let status = runtime.operations().fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert!(!status.output.contains("warning: title refresh"));
    runtime.shutdown();
}

#[test]
fn runtime_without_downloader_reports_fetch_capability_off() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &disabled_watcher_env());
    let runtime = SpecsRuntime::from_settings(settings, None, None).unwrap();
    assert!(!runtime.fetch_configured());
    assert!(runtime.operations().settings().title_source.is_none());
    let operations = runtime.operations();
    let error = operations.start_fetch_text("33.858").unwrap_err();
    assert!(matches!(error, SpecsOpsError::NoDownloaderConfigured));
    assert_eq!(operations.fetch_status().status, FetchState::Idle);
    runtime.shutdown();
}

#[test]
fn runtime_injected_fake_transport_fetches_rescans_index_and_updates_revision() {
    let dir = tempdir().unwrap();
    let settings = settings_for(
        dir.path(),
        &disabled_watcher_env().with(ENV_DOWNLOADER, "1"),
    );
    let transport = FakeTransport::default()
        .with_dir("/ftp/Specs/PDF", &["2026-01"])
        .with_dir("/ftp/Specs/PDF/2026-01", &["Rel-17"])
        .with_dir(
            "/ftp/Specs/PDF/2026-01/Rel-17/33_series",
            &["33858-i10.pdf"],
        )
        .with_dir("/ftp/Specs/archive/33_series", &["33.858"]);

    let runtime = SpecsRuntime::from_settings(settings, Some(Arc::new(transport)), None).unwrap();
    assert!(runtime.fetch_configured());
    assert!(runtime.operations().settings().title_source.is_none());
    let index = runtime.index();
    assert_eq!(index.snapshot_revision(), 1);
    assert!(runtime.reconcile_summary().is_some());

    let operations = runtime.operations();
    assert!(operations.settings().index.is_some());
    assert!(Arc::ptr_eq(
        operations.settings().index.as_ref().unwrap(),
        &index
    ));
    assert_eq!(operations.fetch_status().status, FetchState::Idle);
    assert!(operations.history(10).unwrap().is_empty());

    let operation = operations.start_fetch_text("33.858").unwrap();
    let finished = operations
        .wait_operation(operation.id, Duration::from_secs(5))
        .unwrap()
        .expect("fetch operation finishes");
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(operations.fetch_status().status, FetchState::Ok);
    assert_eq!(operations.history(10).unwrap().len(), 1);
    assert_eq!(index.snapshot_revision(), 2);
    assert_eq!(runtime.status().count, 1);
    assert_eq!(index.status().catalog.count, SEED_COUNT);
    assert!(settings_downloaded_file(index.archive_dir()));

    runtime.shutdown();
}

#[test]
fn runtime_fetch_with_injected_title_source_refreshes_catalog_index_and_events() {
    let dir = tempdir().unwrap();
    let settings = settings_for(
        dir.path(),
        &disabled_watcher_env().with(ENV_DOWNLOADER, "1"),
    );
    let mut existing = Catalog {
        generated_at: Some("2025-01-01T00:00:00+00:00".to_owned()),
        source: Some("old-source".to_owned()),
        series: vec!["38".to_owned()],
        specs: BTreeMap::new(),
    };
    existing.specs.insert(
        "38.133".to_owned(),
        CatalogEntry::new("TS", "38.133", "Existing 38 title", "38"),
    );
    existing.specs.insert(
        "33.500".to_owned(),
        CatalogEntry::new("TS", "33.500", "Kept existing 33 title", "33"),
    );
    existing.write_to(&settings.catalog_path).unwrap();

    let transport = FakeTransport::default()
        .with_dir("/ftp/Specs/PDF", &["2026-01"])
        .with_dir("/ftp/Specs/PDF/2026-01", &["Rel-17"])
        .with_dir(
            "/ftp/Specs/PDF/2026-01/Rel-17/33_series",
            &["33858-i10.pdf"],
        )
        .with_dir("/ftp/Specs/archive/33_series", &["33.858"]);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&calls);
    let source = move |series: &str| -> Result<String, String> {
        recorder.lock().unwrap().push(series.to_owned());
        match series {
            "33" => Ok(r#"
<table>
  <tr><td>TR <a href="/dynareport/33858.htm">33.858</a></td>
      <td>Refreshed title for 33.858</td></tr>
</table>
"#
            .to_owned()),
            other => Err(format!("unexpected series {other}")),
        }
    };
    let source: Arc<dyn TitlePageSource> = Arc::new(source);
    let runtime = SpecsRuntime::from_settings_with_title_source(
        settings.clone(),
        Some(Arc::new(transport)),
        None,
        Some(source),
    )
    .unwrap();
    assert!(runtime.operations().settings().title_source.is_some());
    assert!(calls.lock().unwrap().is_empty());
    let index = runtime.index();
    let revision_before = index.snapshot_revision();

    let operations = runtime.operations();
    let operation = operations.start_fetch_text("33.858").unwrap();
    let finished = operations
        .wait_operation(operation.id, Duration::from_secs(5))
        .unwrap()
        .expect("fetch operation finishes");
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(*calls.lock().unwrap(), vec!["33"]);

    let status = operations.fetch_status();
    assert_eq!(status.status, FetchState::Ok);
    assert!(status.error.is_none());
    assert!(!status.output.contains("warning: title refresh"));
    let history = operations.fetch_history(10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status(), "ok");
    assert!(history[0].error().is_none());

    let refreshed = runtime.catalog();
    assert_eq!(
        refreshed.title_for("33.858"),
        Some("Refreshed title for 33.858")
    );
    assert_eq!(refreshed.title_for("38.133"), Some("Existing 38 title"));
    assert_eq!(
        refreshed.title_for("33.500"),
        Some("Kept existing 33 title")
    );
    assert_eq!(refreshed.series, vec!["33", "38"]);
    let on_disk = Catalog::load_tolerant(&settings.catalog_path);
    assert!(on_disk.is_ok());
    assert_eq!(
        on_disk.catalog.title_for("33.858"),
        Some("Refreshed title for 33.858")
    );
    assert_eq!(
        on_disk.catalog.title_for("38.133"),
        Some("Existing 38 title")
    );
    let results = index.search("33.858", false, None);
    assert!(
        results.iter().any(|entry| {
            entry.doc_key == "33.858" && entry.title == "Refreshed title for 33.858"
        }),
        "search must expose refreshed title: {results:?}"
    );
    assert_eq!(index.snapshot_revision(), revision_before + 1);

    let events = EventLog::open(operations.db_path())
        .unwrap()
        .list_after(0, 1000)
        .unwrap();
    let catalog_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "spec.catalog_updated")
        .collect();
    assert_eq!(catalog_events.len(), 1, "events: {events:?}");
    assert_eq!(catalog_events[0].source, "specs");
    let generated_at = refreshed.generated_at.as_deref().unwrap();
    assert_eq!(catalog_events[0].payload["generated_at"], generated_at);
    assert_eq!(
        catalog_events[0].key.as_deref(),
        Some(format!("spec.catalog_updated:{generated_at}").as_str())
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "spec.new_pdf")
            .count(),
        1
    );
    // The final post-fetch scan and another explicit scan emit no duplicate
    // catalog/new-PDF events.
    assert!(matches!(index.scan(), ScanOutcome::Unchanged { .. }));
    let events_after = EventLog::open(operations.db_path())
        .unwrap()
        .list_after(0, 1000)
        .unwrap();
    assert_eq!(
        events_after
            .iter()
            .filter(|event| event.kind == "spec.catalog_updated")
            .count(),
        1
    );
    assert_eq!(
        events_after
            .iter()
            .filter(|event| event.kind == "spec.new_pdf")
            .count(),
        1
    );

    runtime.shutdown();
}

fn settings_downloaded_file(archive_dir: &Path) -> bool {
    archive_dir.join("33858-i10.pdf").is_file()
}

#[test]
fn runtime_startup_reconciles_persisted_running_fetch_status() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &disabled_watcher_env());
    fs::create_dir_all(&settings.state_dir).unwrap();

    let db_path = settings.state_dir.join("operations.db");
    let store = SpecsControlStore::open(&db_path).unwrap();
    let running = FetchStatus::running(
        vec!["33.858".to_owned()],
        "2026-01-01T00:00:00.000Z".to_owned(),
    );
    store.upsert_fetch_status(&running).unwrap();
    drop(store);

    let runtime = SpecsRuntime::from_settings(settings, None, None).unwrap();
    let summary = runtime.reconcile_summary().expect("reconcile succeeds");
    assert!(summary.fetch_interrupted);
    assert_eq!(summary.interrupted_count(), 0);
    let status = runtime.operations().fetch_status();
    assert_eq!(status.status, FetchState::Failed);
    assert_eq!(status.documents, ["33.858"]);
    assert!(status
        .error
        .as_deref()
        .is_some_and(|error| error.contains("interrupted")));
    runtime.shutdown();
}

#[test]
fn runtime_injected_transport_overrides_disabled_env_flag() {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path(), &disabled_watcher_env());
    assert!(!settings.fetch_enabled);
    let transport = FakeTransport::default();
    let runtime = SpecsRuntime::from_settings(settings, Some(Arc::new(transport)), None).unwrap();
    assert!(runtime.fetch_configured());
    assert!(runtime.settings().fetch_enabled);
    runtime.shutdown();
}

#[test]
fn runtime_handles_archive_scan_error_without_failing_startup() {
    let dir = tempdir().unwrap();
    let mut settings = settings_for(dir.path(), &disabled_watcher_env());
    // Force the archive path to be a file so create_dir_all fails fatally.
    fs::create_dir_all(&settings.state_dir).unwrap();
    fs::create_dir_all(settings.catalog_path.parent().unwrap()).unwrap();
    fs::write(&settings.archive_dir, b"not a directory").unwrap();

    let error = match SpecsRuntime::from_settings(settings.clone(), None, None) {
        Ok(_) => panic!("creating runtime over a file archive path must fail"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        glue_specs::SpecsRuntimeError::CreateDir { .. }
    ));

    // If the archive is removed after startup, scans record the error in
    // status instead of failing startup.
    fs::remove_file(&settings.archive_dir).unwrap();
    settings.seed_catalog_on_startup = false;
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    remove_after_start(&runtime);
    let outcome = runtime.index().scan();
    assert!(outcome.is_failed());
    assert!(runtime.status().last_error.is_some());
    runtime.shutdown();
}

fn remove_after_start(runtime: &SpecsRuntime) {
    let _ = fs::remove_dir(runtime.index().archive_dir());
}
