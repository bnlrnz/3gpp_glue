//! Offline tests for Specs archive/catalog change events (HUB-09).

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use glue_core::config::Config;
use glue_core::db;
use glue_core::events::{Event, EventLog, NewEvent, Severity};
use glue_core::ops::{OperationStatus, OperationStore};
use glue_core::CORE_MIGRATIONS;
use glue_specs::{
    EnvMap, FetchStatus, ScanOutcome, ScanUpdate, SpecIndex, SpecsControlStore, SpecsRuntime,
    SpecsSettings, ENV_NO_WATCHER, SPECS_MIGRATIONS,
};
use serde_json::json;
use tempfile::tempdir;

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

fn write_catalog(path: &Path, generated_at: Option<&str>) {
    let previous = fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    let mut value = json!({
        "source": "test",
        "specs": {
            "33.511": {"type": "TS", "number": "33.511", "title": "Test title"},
            "33.858": {"type": "TS", "number": "33.858", "title": "Another title"}
        }
    });
    if let Some(generated_at) = generated_at {
        value["generated_at"] = json!(generated_at);
    }
    fs::write(path, serde_json::to_string(&value).unwrap()).unwrap();
    if let Some(previous) = previous {
        let target = previous
            .checked_add(Duration::from_secs(2))
            .unwrap_or_else(SystemTime::now);
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(target).unwrap();
    }
}

fn setup(
    initial_files: &[&str],
    initial_generated_at: Option<&str>,
) -> (tempfile::TempDir, SpecsSettings) {
    let dir = tempdir().unwrap();
    let settings = settings_for(dir.path());
    fs::create_dir_all(&settings.archive_dir).unwrap();
    for filename in initial_files {
        fs::write(settings.archive_dir.join(filename), b"%PDF-1.4\n").unwrap();
    }
    write_catalog(&settings.catalog_path, initial_generated_at);
    (dir, settings)
}

fn event_log(settings: &SpecsSettings) -> EventLog {
    EventLog::open(settings.state_dir.join("operations.db")).unwrap()
}

fn read_events(settings: &SpecsSettings) -> Vec<Event> {
    event_log(settings).list_after(0, 1000).unwrap()
}

#[test]
fn first_startup_writes_baseline_silently_and_scans_emit_diff_events() {
    let (_dir, settings) = setup(
        &["33328-h10.pdf", "33117-j01.docx"],
        Some("2026-01-01T00:00:00+00:00"),
    );
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert_eq!(runtime.status().count, 2);
    assert!(read_events(&settings).is_empty());

    let store = SpecsControlStore::open(settings.state_dir.join("operations.db")).unwrap();
    let baseline = store
        .scan_baseline()
        .unwrap()
        .expect("startup writes the baseline");
    assert_eq!(baseline.pdf_filenames, vec!["33328-h10.pdf".to_owned()]);
    assert_eq!(baseline.docx_fallbacks, vec!["33117-j01.docx".to_owned()]);
    assert_eq!(
        baseline.catalog_generated_at.as_deref(),
        Some("2026-01-01T00:00:00+00:00")
    );

    // Add a PDF and a DOC/DOCX fallback.
    fs::write(settings.archive_dir.join("33858-i10.pdf"), b"%PDF-1.4\n").unwrap();
    fs::write(settings.archive_dir.join("23117-j01.docx"), b"docx").unwrap();
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Updated { revision: 2, .. }
    ));
    let events = read_events(&settings);
    assert_eq!(events.len(), 2, "events: {events:?}");

    assert_eq!(events[0].kind, "spec.new_pdf");
    assert_eq!(events[0].source, "specs");
    assert_eq!(events[0].severity, Severity::Info);
    assert_eq!(events[0].key.as_deref(), Some("spec.new_pdf:33858-i10.pdf"));
    assert_eq!(events[0].payload["filename"], "33858-i10.pdf");
    assert_eq!(events[0].payload["subject"], "33.858");
    assert_eq!(events[0].payload["title"], "New spec PDF 33858-i10.pdf");

    assert_eq!(events[1].kind, "spec.docx_fallback");
    assert_eq!(events[1].source, "specs");
    assert_eq!(events[1].severity, Severity::Warning);
    assert_eq!(
        events[1].key.as_deref(),
        Some("spec.docx_fallback:23117-j01.docx")
    );
    assert_eq!(events[1].payload["filename"], "23117-j01.docx");
    assert_eq!(events[1].payload["subject"], "23.117");
    assert_eq!(
        events[1].payload["title"],
        "Spec PDF conversion failed: DOCX fallback 23117-j01.docx"
    );
    assert_eq!(
        events[1].payload["detail"],
        "A newer document version is available as DOC/DOCX only; the PDF is missing."
    );

    // Unchanged scan emits nothing.
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Unchanged { .. }
    ));
    assert_eq!(read_events(&settings).len(), 2);

    // Catalog generated_at change emits catalog_updated once.
    write_catalog(&settings.catalog_path, Some("2026-02-02T00:00:00+00:00"));
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Updated { .. }
    ));
    let events = read_events(&settings);
    assert_eq!(events.len(), 3, "events: {events:?}");
    let catalog_event = events.last().unwrap();
    assert_eq!(catalog_event.kind, "spec.catalog_updated");
    assert_eq!(catalog_event.source, "specs");
    assert_eq!(catalog_event.severity, Severity::Info);
    assert_eq!(
        catalog_event.key.as_deref(),
        Some("spec.catalog_updated:2026-02-02T00:00:00+00:00")
    );
    assert_eq!(
        catalog_event.payload["generated_at"],
        "2026-02-02T00:00:00+00:00"
    );
    assert_eq!(catalog_event.payload["subject"], "");
    assert_eq!(catalog_event.payload["title"], "Spec catalog updated");
    assert_eq!(
        catalog_event.payload["detail"],
        "Catalog generated at 2026-02-02T00:00:00+00:00"
    );
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Unchanged { .. }
    ));
    assert_eq!(read_events(&settings).len(), 3);

    // Removing a PDF emits removed_pdf.
    fs::remove_file(settings.archive_dir.join("33328-h10.pdf")).unwrap();
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Updated { .. }
    ));
    let events = read_events(&settings);
    assert_eq!(events.len(), 4, "events: {events:?}");
    let removed = events.last().unwrap();
    assert_eq!(removed.kind, "spec.removed_pdf");
    assert_eq!(removed.source, "specs");
    assert_eq!(removed.severity, Severity::Warning);
    assert_eq!(
        removed.key.as_deref(),
        Some("spec.removed_pdf:33328-h10.pdf")
    );
    assert_eq!(removed.payload["filename"], "33328-h10.pdf");
    assert_eq!(removed.payload["subject"], "33.328");
    assert_eq!(removed.payload["title"], "Spec PDF removed 33328-h10.pdf");

    // Replacing a DOCX fallback with a same-stem PDF emits new_pdf followed
    // by docx_fallback_cleared.
    fs::remove_file(settings.archive_dir.join("23117-j01.docx")).unwrap();
    fs::write(settings.archive_dir.join("23117-j01.pdf"), b"%PDF-1.4\n").unwrap();
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Updated { .. }
    ));
    let events = read_events(&settings);
    let added = &events[4..];
    assert_eq!(added.len(), 2, "events: {added:?}");
    assert_eq!(added[0].kind, "spec.new_pdf");
    assert_eq!(added[0].key.as_deref(), Some("spec.new_pdf:23117-j01.pdf"));
    assert_eq!(added[0].payload["subject"], "23.117");
    assert_eq!(added[1].kind, "spec.docx_fallback_cleared");
    assert_eq!(added[1].source, "specs");
    assert_eq!(added[1].severity, Severity::Info);
    assert_eq!(
        added[1].key.as_deref(),
        Some("spec.docx_fallback_cleared:23117-j01.docx")
    );
    assert_eq!(added[1].payload["filename"], "23117-j01.docx");
    assert_eq!(added[1].payload["subject"], "23.117");
    assert_eq!(
        added[1].payload["title"],
        "Spec DOCX fallback cleared 23117-j01.docx"
    );
    assert_eq!(
        added[1].payload["detail"],
        "A PDF is now available or the DOC/DOCX file was removed."
    );

    // Malformed/non-conforming filenames are handled with best-effort subjects.
    fs::write(settings.archive_dir.join("33511.pdf"), b"%PDF-1.4\n").unwrap();
    fs::write(settings.archive_dir.join("bad notes.pdf"), b"%PDF-1.4\n").unwrap();
    fs::write(settings.archive_dir.join("raw.docx"), b"docx").unwrap();
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Updated { .. }
    ));
    let events = read_events(&settings);
    let malformed = &events[6..];
    assert_eq!(malformed.len(), 3, "events: {malformed:?}");
    assert_eq!(
        malformed[0].payload["filename"], "33511.pdf",
        "sorted PDF filenames"
    );
    assert_eq!(malformed[0].payload["subject"], "33.511");
    assert_eq!(malformed[1].payload["filename"], "bad notes.pdf");
    assert_eq!(malformed[1].payload["subject"], "bad notes");
    assert_eq!(malformed[2].kind, "spec.docx_fallback");
    assert_eq!(malformed[2].payload["filename"], "raw.docx");
    assert_eq!(malformed[2].payload["subject"], "raw");

    // A restart with unchanged state does not re-emit baseline events.
    let total_before_restart = read_events(&settings).len();
    runtime.shutdown();
    let restarted = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert_eq!(read_events(&settings).len(), total_before_restart);
    restarted.shutdown();
}

#[test]
fn catalog_without_generated_at_emits_nothing_and_tracks_empty_values() {
    let (_dir, settings) = setup(&["33328-h10.pdf"], None);
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    assert!(read_events(&settings).is_empty());

    let store = SpecsControlStore::open(settings.state_dir.join("operations.db")).unwrap();
    assert_eq!(
        store.scan_baseline().unwrap().unwrap().catalog_generated_at,
        None
    );

    write_catalog(&settings.catalog_path, Some(""));
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Updated { .. }
    ));
    assert!(read_events(&settings).is_empty());
    assert_eq!(
        store.scan_baseline().unwrap().unwrap().catalog_generated_at,
        None
    );

    write_catalog(&settings.catalog_path, Some("2026-03-03T00:00:00+00:00"));
    assert!(matches!(
        runtime.index().scan(),
        ScanOutcome::Updated { .. }
    ));
    let events = read_events(&settings);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "spec.catalog_updated");
    assert_eq!(
        store
            .scan_baseline()
            .unwrap()
            .unwrap()
            .catalog_generated_at
            .as_deref(),
        Some("2026-03-03T00:00:00+00:00")
    );
    runtime.shutdown();
}

#[test]
fn failed_scan_emits_no_events_and_leaves_baseline_untouched() {
    let (_dir, settings) = setup(&["33328-h10.pdf"], Some("2026-01-01T00:00:00+00:00"));
    let runtime = SpecsRuntime::from_settings(settings.clone(), None, None).unwrap();
    let store = SpecsControlStore::open(settings.state_dir.join("operations.db")).unwrap();
    let baseline_before = store.scan_baseline().unwrap();
    let events_before = read_events(&settings);

    fs::remove_dir_all(&settings.archive_dir).unwrap();
    let outcome = runtime.index().scan();
    assert!(outcome.is_failed(), "outcome: {outcome:?}");
    assert_eq!(read_events(&settings), events_before);
    assert_eq!(store.scan_baseline().unwrap(), baseline_before);
    runtime.shutdown();
}

#[test]
fn scan_listener_errors_and_panics_do_not_break_or_poison_scans() {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("archive");
    fs::create_dir_all(&archive).unwrap();
    let catalog = dir.path().join("catalog.json");
    write_catalog(&catalog, Some("2026-01-01T00:00:00+00:00"));

    let index = SpecIndex::new(&archive, &catalog);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    index.set_scan_listener(Arc::new(move |update: ScanUpdate| {
        assert_eq!(update.previous.revision, 0);
        assert_eq!(update.current.revision, 1);
        calls_clone.fetch_add(1, Ordering::SeqCst);
        Err("simulated listener error".to_owned())
    }));
    fs::write(archive.join("33328-h10.pdf"), b"%PDF-1.4\n").unwrap();
    assert!(matches!(
        index.scan(),
        ScanOutcome::Updated { revision: 1, .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(index.status().count, 1);
    assert!(index.status().is_healthy());

    index.set_scan_listener(Arc::new(|_| panic!("simulated listener panic")));
    fs::write(archive.join("33858-i10.pdf"), b"%PDF-1.4\n").unwrap();
    assert!(matches!(
        index.scan(),
        ScanOutcome::Updated { revision: 2, .. }
    ));
    assert_eq!(index.status().count, 2);
    assert!(index.status().is_healthy());
    assert!(matches!(
        index.scan(),
        ScanOutcome::Unchanged { revision: 2, .. }
    ));
}

#[test]
fn migration_v2_to_v3_preserves_history_and_creates_scan_baseline() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let db_path = state.join("operations.db");

    let mut conn = db::open(&db_path).unwrap();
    let mut migrations: Vec<_> = CORE_MIGRATIONS.to_vec();
    migrations.push(SPECS_MIGRATIONS[0]);
    db::run_migrations(&mut conn, &migrations).unwrap();
    let running = FetchStatus::running(
        vec!["33.858".to_owned()],
        "2026-01-01T00:00:00.000Z".to_owned(),
    );
    conn.execute(
        "INSERT INTO specs_fetch_state (id, status_json, updated_at)
         VALUES (1, ?1, ?2)",
        rusqlite::params![
            serde_json::to_string(&running).unwrap(),
            "2026-01-01T00:00:00.000Z"
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO specs_fetch_history
            (operation_id, kind, documents_json, status, started_at, finished_at, output, error)
         VALUES (7, 'fetch', '[\"33.858\"]', 'ok', '2026-01-01T00:00:00.000Z',
                 '2026-01-01T00:00:01.000Z', 'fetched', NULL)",
        [],
    )
    .unwrap();
    drop(conn);

    let operations = OperationStore::open(&db_path).unwrap();
    let operation = operations
        .create(
            "specs.fetch",
            Some("specs.download"),
            Some("{\"legacy\":true}"),
            Some("tester"),
        )
        .unwrap();
    let events = EventLog::open(&db_path).unwrap();
    let legacy_event = events
        .append(&NewEvent::new(
            "legacy.event",
            "specs",
            Severity::Info,
            json!({"kept": true}),
        ))
        .unwrap();

    let store = SpecsControlStore::open(&db_path).unwrap();
    assert_eq!(store.fetch_status().unwrap(), Some(running));
    assert_eq!(store.history(None, 10).unwrap().len(), 1);
    assert_eq!(store.scan_baseline().unwrap(), None);

    let conn = db::open(&db_path).unwrap();
    let mut statement = conn
        .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
        .unwrap();
    let applied: Vec<(i64, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        applied,
        vec![
            (1, "core_operations_events".to_owned()),
            (2, "specs_fetch_state_history".to_owned()),
            (3, "specs_scan_baseline".to_owned()),
        ]
    );
    drop(statement);
    drop(conn);

    let preserved = OperationStore::open(&db_path)
        .unwrap()
        .get(operation.id)
        .unwrap()
        .expect("operation row preserved");
    assert_eq!(preserved.status, OperationStatus::Queued);
    assert_eq!(preserved.params_json.as_deref(), Some("{\"legacy\":true}"));
    let preserved_event = EventLog::open(&db_path)
        .unwrap()
        .get(legacy_event.id)
        .unwrap()
        .expect("event row preserved");
    assert_eq!(preserved_event.kind, "legacy.event");

    let baseline = glue_specs::ScanBaseline {
        pdf_filenames: vec!["33328-h10.pdf".to_owned()],
        docx_fallbacks: Vec::new(),
        catalog_generated_at: Some("2026-01-01T00:00:00+00:00".to_owned()),
    };
    let stored = store
        .apply_scan_update(&baseline, |previous| {
            assert!(previous.is_none());
            Vec::new()
        })
        .unwrap();
    assert!(stored.is_empty());
    assert_eq!(store.scan_baseline().unwrap(), Some(baseline));

    // Idempotent reopen keeps the baseline and history.
    let reopened = SpecsControlStore::open(&db_path).unwrap();
    assert_eq!(reopened.history(None, 10).unwrap().len(), 1);
    assert!(reopened.scan_baseline().unwrap().is_some());
}
