//! Offline migration tests for legacy Hub feed/daily state.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use glue_core::config::Config;
use glue_web::hub::EventQuery;
use glue_web::hub_activity::EventView;
use glue_web::hub_daily::{daily_event_cursor, last_daily_report};
use glue_web::hub_migrate::{migrate_hub, HubMigrationOptions};
use glue_web::HubRuntime;
use rusqlite::Connection;
use tempfile::tempdir;

fn hub_config(root: &Path) -> Config {
    let state_dir = root.join("target-state");
    let secret = root.join("operator.token");
    fs::write(&secret, "test-operator-token\n").unwrap();
    let toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "127.0.0.1:8090"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state_dir.display(),
        root.join("run/internal.sock").display(),
        secret.display()
    );
    Config::from_toml_str(&toml).expect("valid hub config")
}

fn create_feed(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            key TEXT NOT NULL UNIQUE,
            kind TEXT NOT NULL,
            source TEXT NOT NULL,
            severity TEXT NOT NULL DEFAULT 'info',
            title TEXT NOT NULL,
            detail TEXT NOT NULL DEFAULT '',
            subject TEXT NOT NULL DEFAULT '',
            url TEXT NOT NULL DEFAULT '',
            payload TEXT NOT NULL DEFAULT '{}',
            created_at TEXT NOT NULL
        );
        CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        INSERT INTO events(key, kind, source, severity, title, detail, subject, url, payload, created_at)
        VALUES
          ('scas.new_document:33511-k00', 'scas.new_document', 'scas', 'info',
           'New SCAS document 33511-k00', '', '33.511', '',
           '{\"document\":\"33511-k00\",\"job\":\"update\"}', '2026-12-01T10:00:00+00:00'),
          ('spec.docx_fallback:33858-i10.docx', 'spec.docx_fallback', 'spec', 'warn',
           'Spec DOCX fallback', 'PDF missing', '33.858', '/health',
           '{\"filename\":\"33858-i10.docx\"}', '2026-12-02T11:30:00+00:00'),
          ('bad.timestamp', 'job.failed', 'hub', 'error',
           'Bad timestamp', '', '', '', '{}', 'not-a-timestamp');",
    )
    .unwrap();
}

fn write_legacy_hub(root: &Path) -> std::path::PathBuf {
    let state = root.join("legacy-hub");
    fs::create_dir_all(&state).unwrap();
    create_feed(&state.join("feed.sqlite"));
    fs::write(
        state.join("daily.json"),
        r#"{
  "ran_at": "2026-12-03T03:00:00+00:00",
  "results": [
    {"name": "scas_update", "status": "ok", "started": "2026-12-03T03:00:00+00:00",
     "finished": "2026-12-03T03:00:02+00:00", "duration_s": 2.0,
     "output": "rebuilt", "new_documents": ["33511-k00"]}
  ],
  "notified": true,
  "events": [
    {"kind": "scas.new_document", "severity": "warn", "title": "New doc",
     "detail": "detail", "created_at": "2026-12-03T03:00:01+00:00"}
  ]
}"#,
    )
    .unwrap();
    state
}

#[test]
fn migrate_hub_imports_feed_history_and_last_daily_report() {
    let dir = tempdir().unwrap();
    let config = hub_config(dir.path());
    let state = write_legacy_hub(dir.path());
    let daily_before = fs::read(state.join("daily.json")).unwrap();

    let mut options = HubMigrationOptions::with_source_root(&state);
    options.dry_run = true;
    let plan = migrate_hub(&config, &options).unwrap();
    assert!(plan.dry_run);
    let feed = plan.feed.as_ref().unwrap();
    assert_eq!(feed.legacy_events, 3);
    assert_eq!(feed.imported_events, 2);
    assert_eq!(feed.invalid_events, 1);
    let daily = plan.daily.as_ref().unwrap();
    assert_eq!(daily.ran_at, "2026-12-03T03:00:00+00:00");
    assert_eq!(daily.results, 1);
    assert!(!daily.applied);
    assert!(!config.state_dir.exists());

    options.dry_run = false;
    let report = migrate_hub(&config, &options).unwrap();
    let feed = report.feed.as_ref().unwrap();
    assert_eq!(feed.imported_events, 2);
    assert_eq!(feed.already_present, 0);
    assert_eq!(feed.invalid_events, 1);
    assert_eq!(report.daily_event_cursor, Some(2));

    let runtime = HubRuntime::open(&config.state_dir, BTreeMap::new()).unwrap();
    let events = runtime
        .query_events(&EventQuery {
            limit: 10,
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(events.len(), 2);
    let scas = events
        .iter()
        .find(|event| event.kind == "scas.new_document")
        .expect("scas event imported");
    assert_eq!(scas.source, "legacy-scas");
    assert_eq!(scas.severity.as_str(), "info");
    assert_eq!(scas.key.as_deref(), Some("scas.new_document:33511-k00"));
    assert_eq!(scas.created_at.to_rfc3339(), "2026-12-01T10:00:00+00:00");
    let view = EventView::from_aggregated(scas);
    assert_eq!(view.title, "New SCAS document 33511-k00");
    assert_eq!(view.subject, "33.511");
    assert_eq!(view.detail, "");

    let spec = events
        .iter()
        .find(|event| event.kind == "spec.docx_fallback")
        .expect("spec event imported");
    assert_eq!(spec.source, "legacy-spec");
    assert_eq!(spec.severity.as_str(), "warning");
    assert_eq!(spec.payload["legacy_source"], "spec");
    let view = EventView::from_aggregated(spec);
    assert_eq!(view.title, "Spec DOCX fallback");
    assert_eq!(view.detail, "PDF missing");
    assert_eq!(view.subject, "33.858");
    assert_eq!(view.url, "/health");
    assert_eq!(view.safe_link_href(), "/health");

    let daily = last_daily_report(&runtime)
        .unwrap()
        .expect("migrated daily report");
    assert_eq!(daily.ran_at, "2026-12-03T03:00:00+00:00");
    assert!(daily.notified);
    assert!(!daily.failed);
    assert_eq!(daily.results.len(), 1);
    assert_eq!(daily.results[0].name, "scas_update");
    assert_eq!(daily.results[0].new_documents, vec!["33511-k00"]);
    assert_eq!(daily.events.len(), 1);
    assert_eq!(daily.events[0].severity.as_str(), "warning");
    assert_eq!(daily_event_cursor(&runtime).unwrap(), 2);

    // Legacy state is untouched.
    assert_eq!(fs::read(state.join("daily.json")).unwrap(), daily_before);
    let source = Connection::open(state.join("feed.sqlite")).unwrap();
    let rows: i64 = source
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 3);
}

#[test]
fn migrate_hub_is_idempotent_and_preserves_existing_daily_unless_overwritten() {
    let dir = tempdir().unwrap();
    let config = hub_config(dir.path());
    let state = write_legacy_hub(dir.path());
    let options = HubMigrationOptions::with_source_root(&state);
    migrate_hub(&config, &options).unwrap();

    // Append a new legacy event and change the legacy daily report.
    let source = Connection::open(state.join("feed.sqlite")).unwrap();
    source
        .execute(
            "INSERT INTO events(key, kind, source, severity, title, detail, subject, url, payload, created_at)
             VALUES ('spec.new_pdf:33511-k00.pdf', 'spec.new_pdf', 'spec', 'info',
                     'New spec PDF', '', '33.511', '', '{\"filename\":\"33511-k00.pdf\"}',
                     '2026-12-04T09:00:00+00:00')",
            [],
        )
        .unwrap();
    fs::write(
        state.join("daily.json"),
        r#"{"ran_at":"2026-12-04T03:00:00+00:00","results":[],"notified":false,"events":[]}"#,
    )
    .unwrap();

    let report = migrate_hub(&config, &options).unwrap();
    let feed = report.feed.as_ref().unwrap();
    assert_eq!(feed.legacy_events, 4);
    assert_eq!(feed.imported_events, 1);
    assert_eq!(feed.already_present, 2);
    let daily = report.daily.as_ref().unwrap();
    assert!(!daily.applied);
    assert!(daily.skipped_existing);
    assert_eq!(report.daily_event_cursor, Some(2));
    let runtime = HubRuntime::open(&config.state_dir, BTreeMap::new()).unwrap();
    assert_eq!(
        last_daily_report(&runtime).unwrap().unwrap().ran_at,
        "2026-12-03T03:00:00+00:00"
    );

    let overwrite = HubMigrationOptions {
        overwrite: true,
        ..options
    };
    let report = migrate_hub(&config, &overwrite).unwrap();
    assert!(report.daily.as_ref().unwrap().applied);
    assert!(!report.daily.as_ref().unwrap().skipped_existing);
    let latest_event_id: i64 = runtime
        .query_events(&EventQuery {
            limit: 1,
            ..EventQuery::default()
        })
        .unwrap()
        .first()
        .map(|event| event.id)
        .expect("imported events");
    assert_eq!(report.daily_event_cursor, Some(latest_event_id));
    assert!(latest_event_id >= 3);
    assert_eq!(
        last_daily_report(&runtime).unwrap().unwrap().ran_at,
        "2026-12-04T03:00:00+00:00"
    );
    assert_eq!(daily_event_cursor(&runtime).unwrap(), latest_event_id);
}

#[test]
fn migrate_hub_tolerates_empty_state_and_rejects_wrong_role() {
    let dir = tempdir().unwrap();
    let config = hub_config(dir.path());
    let empty = dir.path().join("empty-state");
    fs::create_dir_all(&empty).unwrap();
    let options = HubMigrationOptions::with_source_root(&empty);
    let report = migrate_hub(&config, &options).unwrap();
    assert!(report.feed.is_none());
    assert!(report.daily.is_none());
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("no legacy")));

    let wrong = Config::from_toml_str(&format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        dir.path().join("stats-state").display(),
        dir.path().join("run/stats.sock").display()
    ))
    .unwrap();
    assert!(migrate_hub(&wrong, &options).is_err());
}
