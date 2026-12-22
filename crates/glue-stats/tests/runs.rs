//! Stats control DB, immutable run/artifact store, visible bundles, pruning and
//! legacy output import tests (P4-16a).

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use glue_core::db;
use glue_core::events::Severity;
use glue_core::task::SubmitOutcome;
use glue_core::{OperationStatus, INTERRUPTED_ERROR};
use glue_stats::artifacts::{
    classify_artifact_kind, sha256_hex, ArtifactKind, ArtifactOptions, BundleRequest,
    MANIFEST_SCHEMA_VERSION,
};
use glue_stats::control::{
    open_task_runner, stats_control_migrations, StatsControlStore, STATS_CONTROL_MIGRATIONS,
    STATS_SOURCE,
};
use glue_stats::runs::{
    canonical_json, canonical_json_pretty, ImportSource, LegacyImportReport, PrunedRun, RunError,
    RunManifest, RunOrigin, RunRecord, RunSpec, RunStatus, RunStore, LEGACY_IMPORT_RECIPE,
    MAX_ERROR_CHARS, MAX_EVENT_TEXT_CHARS,
};
use serde_json::{json, Value};
use tempfile::tempdir;
use zip::ZipArchive;

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn open_store(dir: &Path) -> RunStore {
    RunStore::open(dir.join("artifacts"), dir.join("operations.db")).expect("open run store")
}

fn spec(recipe: &str, params: Value) -> RunSpec {
    RunSpec::new(recipe, params).expect("valid run spec")
}

fn schema_migrations(path: &Path) -> Vec<(i64, String)> {
    let conn = db::open_read_only(path).expect("open control db");
    let mut statement = conn
        .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
        .expect("prepare migrations");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query migrations")
        .map(Result::unwrap)
        .collect()
}

fn table_names(path: &Path) -> Vec<String> {
    let conn = db::open_read_only(path).expect("open control db");
    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .expect("prepare tables");
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query tables")
        .map(Result::unwrap)
        .collect()
}

fn count_event_kind(store: &RunStore, kind: &str) -> usize {
    store
        .control_store()
        .list_events_after(0, 1000)
        .expect("list events")
        .into_iter()
        .filter(|event| event.kind == kind)
        .count()
}

#[test]
fn control_store_migrations_are_idempotent_and_ops_events_roundtrip() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let db_path = StatsControlStore::path_for_state_dir(&state);
    assert_eq!(db_path, state.join("operations.db"));
    assert_eq!(stats_control_migrations(), STATS_CONTROL_MIGRATIONS);
    assert_eq!(STATS_CONTROL_MIGRATIONS.len(), 1);
    assert_eq!(STATS_CONTROL_MIGRATIONS[0].version, 2);

    let store = StatsControlStore::open(&db_path).unwrap();
    assert_eq!(store.path(), db_path);
    let tables = table_names(&db_path);
    for expected in [
        "events",
        "operations",
        "run_artifacts",
        "runs",
        "schema_migrations",
    ] {
        assert!(
            tables.iter().any(|name| name == expected),
            "missing table {expected} in {tables:?}"
        );
    }
    assert_eq!(
        schema_migrations(&db_path),
        vec![
            (1, "core_operations_events".to_owned()),
            (2, "stats_runs_artifacts".to_owned()),
        ]
    );

    let operation = store
        .operation_store()
        .unwrap()
        .create(
            "stats.run.generate",
            Some("stats.run"),
            Some(r#"{"recipe":"chart.plot"}"#),
            Some("tester"),
        )
        .unwrap();
    let event = store
        .append_event(
            &glue_core::NewEvent::new(
                "stats.run.created",
                STATS_SOURCE,
                Severity::Info,
                json!({"run_id": "abc", "operation_id": operation.id}),
            )
            .with_key("abc"),
        )
        .unwrap();
    assert_eq!(event.source, "stats");
    drop(store);

    let reopened = StatsControlStore::open(&db_path).unwrap();
    assert_eq!(
        schema_migrations(&db_path),
        vec![
            (1, "core_operations_events".to_owned()),
            (2, "stats_runs_artifacts".to_owned()),
        ]
    );
    let operations = reopened.list_operations(10).unwrap();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].id, operation.id);
    assert_eq!(operations[0].kind, "stats.run.generate");
    assert_eq!(operations[0].status, OperationStatus::Queued);
    let events = reopened.list_events_after(0, 10).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, event.id);
    assert_eq!(events[0].kind, "stats.run.created");
    assert_eq!(events[0].source, "stats");
    assert_eq!(events[0].key.as_deref(), Some("abc"));
    assert_eq!(
        reopened.event_log().unwrap().get(event.id).unwrap(),
        Some(event)
    );
}

#[test]
fn control_store_upgrades_core_only_database_without_losing_rows() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("operations.db");
    let orphan = {
        let mut conn = db::open(&db_path).unwrap();
        db::run_migrations(&mut conn, glue_core::CORE_MIGRATIONS).unwrap();
        let store = glue_core::ops::OperationStore::open(&db_path).unwrap();
        let operation = store
            .create("stats.legacy", Some("resource"), Some("{}"), Some("tester"))
            .unwrap();
        let events = glue_core::events::EventLog::open(&db_path).unwrap();
        events
            .append(
                &glue_core::NewEvent::new(
                    "stats.legacy",
                    STATS_SOURCE,
                    Severity::Info,
                    json!({"id": operation.id}),
                )
                .with_operation_id(operation.id),
            )
            .unwrap();
        operation
    };
    assert_eq!(
        schema_migrations(&db_path),
        vec![(1, "core_operations_events".to_owned())]
    );

    let store = StatsControlStore::open(&db_path).unwrap();
    assert_eq!(
        schema_migrations(&db_path),
        vec![
            (1, "core_operations_events".to_owned()),
            (2, "stats_runs_artifacts".to_owned()),
        ]
    );
    let operations = store.list_operations(10).unwrap();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].id, orphan.id);
    let events = store.list_events_after(0, 10).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation_id, Some(orphan.id));
    // Reopening again is a no-op.
    let reopened = StatsControlStore::open(&db_path).unwrap();
    assert_eq!(reopened.list_operations(10).unwrap().len(), 1);
    assert_eq!(reopened.list_events_after(0, 10).unwrap().len(), 1);
}

#[test]
fn task_runner_uses_stats_source_reconciles_orphans_and_runs_operations() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let db_path = StatsControlStore::path_for_state_dir(&state);
    let store = StatsControlStore::open(&db_path).unwrap();
    let operations = store.operation_store().unwrap();
    let orphan = operations
        .create(
            "stats.render",
            Some("stats.run"),
            Some(r#"{"recipe":"attendance.country_pie"}"#),
            Some("tester"),
        )
        .unwrap();
    let started = operations.start(orphan.id, i64::from(i32::MAX)).unwrap();
    assert_eq!(started.status, OperationStatus::Running);
    drop(operations);
    drop(store);

    let runner = open_task_runner(&state, 1).unwrap();
    assert_eq!(runner.source(), STATS_SOURCE);
    assert_eq!(runner.source(), "stats");
    assert_eq!(runner.db_path(), db_path);
    assert!(state.join("locks").is_dir());

    let reconciled = runner.operation(orphan.id).unwrap().unwrap();
    assert_eq!(reconciled.status, OperationStatus::Interrupted);
    assert_eq!(reconciled.error.as_deref(), Some(INTERRUPTED_ERROR));
    let orphan_events = runner.events().for_operation(orphan.id, 20).unwrap();
    assert!(orphan_events
        .iter()
        .any(|event| event.kind == "operation.interrupted" && event.source == "stats"));

    let submitted = runner
        .submit(
            "stats.noop",
            Some("stats.test"),
            Some("{}"),
            Some("tester"),
            || Ok(Some("done".to_owned())),
        )
        .unwrap();
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    };
    let finished = runner
        .wait(operation.id, Duration::from_secs(5))
        .unwrap()
        .expect("operation finished");
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(finished.result.as_deref(), Some("done"));
    let operation_events = runner.events().for_operation(operation.id, 50).unwrap();
    assert!(operation_events
        .iter()
        .any(|event| event.kind == "operation.queued" && event.source == "stats"));
    assert!(operation_events
        .iter()
        .any(|event| event.kind == "operation.started" && event.source == "stats"));
    assert!(operation_events
        .iter()
        .any(|event| event.kind == "operation.succeeded" && event.source == "stats"));
    runner.shutdown();
    drop(runner);

    let restarted = open_task_runner(&state, 1).unwrap();
    assert_eq!(
        restarted.operation(orphan.id).unwrap().unwrap().status,
        OperationStatus::Interrupted
    );
    let interrupted_events = restarted
        .events()
        .for_operation(orphan.id, 20)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "operation.interrupted")
        .count();
    assert_eq!(interrupted_events, 1);
    restarted.shutdown();
}

#[test]
fn run_spec_canonicalizes_params_and_derives_deterministic_key_and_id() {
    let from_text = RunSpec::from_json(
        "chart.plot",
        r#"{ "b": [3, 2, 1], "a": { "y": 1, "x": 2 } }"#,
    )
    .unwrap();
    let from_value = spec("chart.plot", json!({"a": {"x": 2, "y": 1}, "b": [3, 2, 1]}));
    assert_eq!(
        from_text.canonical_params(),
        r#"{"a":{"x":2,"y":1},"b":[3,2,1]}"#
    );
    assert_eq!(from_text.run_key(), from_value.run_key());
    assert_eq!(from_text.run_key().len(), 64);
    assert!(from_text
        .run_key()
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    assert_eq!(from_text.run_id(), from_text.run_key());

    let different_params = spec("chart.plot", json!({"a": {"x": 3, "y": 1}, "b": [3, 2, 1]}));
    let different_recipe = spec(
        "chart.other",
        json!({"a": {"x": 2, "y": 1}, "b": [3, 2, 1]}),
    );
    assert_ne!(from_text.run_key(), different_params.run_key());
    assert_ne!(from_text.run_key(), different_recipe.run_key());

    assert!(matches!(
        RunSpec::new("  ", json!({})),
        Err(RunError::InvalidRunSpec { .. })
    ));
    assert!(matches!(
        RunSpec::new("recipe", json!([1, 2])),
        Err(RunError::InvalidRunSpec { .. })
    ));
    assert!(matches!(
        RunSpec::from_json("recipe", "not json"),
        Err(RunError::Json(_))
    ));

    assert_eq!(
        canonical_json(&json!({"b": 1, "a": {"d": true, "c": null}})),
        r#"{"a":{"c":null,"d":true},"b":1}"#
    );
    assert_eq!(
        canonical_json_pretty(&json!({"b": 1, "a": [2, 3]})),
        "{\n  \"a\": [\n    2,\n    3\n  ],\n  \"b\": 1\n}"
    );
}

#[test]
fn begin_run_is_immutable_reuses_existing_key_and_writes_inspectable_manifest() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let run_spec = spec(
        "chart.plot",
        json!({"meeting": "SA3#109", "width": 1200, "groups": ["a", "b"]}),
    );
    let created_at = ts("2026-01-01T00:00:00Z");
    let handle = store.begin_run(&run_spec, created_at).unwrap();
    assert!(handle.created);
    let run = handle.run.clone();
    assert_eq!(run.run_id, run_spec.run_id());
    assert_eq!(run.run_key, run_spec.run_key());
    assert_eq!(run.recipe, "chart.plot");
    assert_eq!(run.params, *run_spec.params());
    assert_eq!(run.status, RunStatus::Running);
    assert_eq!(run.origin, RunOrigin::Generated);
    assert_eq!(run.source, None);
    assert_eq!(run.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(run.finished_at, None);
    assert_eq!(run.error, None);
    assert_eq!(store.get_run(&run.run_id).unwrap(), Some(run.clone()));

    let staging = store.staging_dir(&run.run_id).unwrap();
    let canonical = store.run_dir(&run.run_id).unwrap();
    assert!(staging.is_dir());
    assert!(!canonical.exists());
    let staging_manifest = store.get_manifest(&run.run_id).unwrap();
    assert_eq!(staging_manifest.schema_version, MANIFEST_SCHEMA_VERSION);
    assert_eq!(staging_manifest.status, RunStatus::Running);
    assert!(staging_manifest.artifacts.is_empty());

    let png_bytes = b"\x89PNG\r\nfake-chart-bytes";
    let added = store
        .add_artifact_bytes(
            &run.run_id,
            "chart.png",
            png_bytes,
            ArtifactOptions::new(),
            created_at,
        )
        .unwrap();
    assert!(added.created);
    let artifact = added.artifact;
    assert_eq!(artifact.name, "chart.png");
    assert_eq!(artifact.kind, ArtifactKind::Png);
    assert_eq!(artifact.relative_path, "files/chart.png");
    assert_eq!(artifact.media_type, "image/png");
    assert_eq!(artifact.size_bytes, png_bytes.len() as u64);
    assert_eq!(artifact.sha256, sha256_hex(png_bytes));
    assert!(artifact.visible);
    assert_eq!(artifact.sidecar_for, None);

    let sidecar_text =
        b"# chart_class: plot\n# kind: static_chart\n# image_file: chart.png\n# ---\na,b\n1,2\n";
    let sidecar = store
        .add_artifact_bytes(
            &run.run_id,
            "chart.txt",
            sidecar_text,
            ArtifactOptions::new(),
            created_at,
        )
        .unwrap();
    assert!(sidecar.created);
    assert_eq!(sidecar.artifact.kind, ArtifactKind::Sidecar);
    assert_eq!(sidecar.artifact.sidecar_for.as_deref(), Some("chart.png"));
    assert_eq!(sidecar.artifact.media_type, "text/plain; charset=utf-8");

    let finished_at = ts("2026-01-01T00:01:00Z");
    let finished = store.finish_run(&run.run_id, finished_at).unwrap();
    assert_eq!(finished.status, RunStatus::Succeeded);
    assert_eq!(
        finished.finished_at.as_deref(),
        Some("2026-01-01T00:01:00.000Z")
    );
    assert_eq!(finished.error, None);
    assert!(!staging.exists());
    assert!(canonical.is_dir());

    let manifest_path = store.manifest_path(&run.run_id).unwrap();
    assert_eq!(
        manifest_path,
        dir.path()
            .join("artifacts")
            .join("runs")
            .join(&run.run_id)
            .join("manifest.json")
    );
    let raw_manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(raw_manifest.ends_with('\n'));
    let value: Value = serde_json::from_str(&raw_manifest).unwrap();
    let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
    let mut sorted_keys = keys.clone();
    sorted_keys.sort();
    assert_eq!(keys, sorted_keys, "manifest object keys must be sorted");
    let parsed: RunManifest = serde_json::from_str(&raw_manifest).unwrap();
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.run_id, run.run_id);
    assert_eq!(parsed.run_key, run.run_key);
    assert_eq!(parsed.recipe, "chart.plot");
    assert_eq!(parsed.params, *run_spec.params());
    assert_eq!(parsed.status, RunStatus::Succeeded);
    assert_eq!(parsed.origin, RunOrigin::Generated);
    assert_eq!(parsed.source, None);
    assert_eq!(parsed.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(
        parsed.finished_at.as_deref(),
        Some("2026-01-01T00:01:00.000Z")
    );
    assert_eq!(parsed.error, None);
    let names: Vec<&str> = parsed
        .artifacts
        .iter()
        .map(|artifact| artifact.name.as_str())
        .collect();
    assert_eq!(names, vec!["chart.png", "chart.txt"]);
    assert_eq!(store.get_manifest(&run.run_id).unwrap(), parsed);

    // Re-creating the same key at a later time returns the existing run
    // without rewriting artifacts or the manifest.
    let raw_before = raw_manifest.clone();
    let reused = store
        .begin_run(&run_spec, ts("2026-02-01T00:00:00Z"))
        .unwrap();
    assert!(!reused.created);
    assert_eq!(reused.run, finished);
    assert_eq!(fs::read_to_string(&manifest_path).unwrap(), raw_before);
    assert_eq!(store.list_artifacts(&run.run_id).unwrap().len(), 2);

    let events = store.control_store().list_events_after(0, 100).unwrap();
    let created_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "stats.run.created")
        .collect();
    let completed_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "stats.run.completed")
        .collect();
    assert_eq!(created_events.len(), 1);
    assert_eq!(completed_events.len(), 1);
    assert_eq!(created_events[0].source, "stats");
    assert_eq!(created_events[0].key.as_deref(), Some(run.run_id.as_str()));
    assert_eq!(created_events[0].payload["run_id"], run.run_id);
    assert_eq!(completed_events[0].payload["artifact_count"], 2);
    assert_eq!(completed_events[0].payload["visible_artifact_count"], 2);
}

#[test]
fn staging_publish_failure_cleanup_and_terminal_transitions() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let run_spec = spec("chart.plot", json!({"run": 1}));
    let t1 = ts("2026-01-01T00:00:00Z");
    let handle = store.begin_run(&run_spec, t1).unwrap();
    let run_id = handle.run.run_id;
    let staging = store.staging_dir(&run_id).unwrap();
    let canonical = store.run_dir(&run_id).unwrap();
    assert!(staging.is_dir());
    assert!(!canonical.exists());

    store
        .add_artifact_bytes(
            &run_id,
            "chart.png",
            b"image-data",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap();
    // Reject bad paths while staged; no canonical directory appears.
    let escaped = store
        .add_artifact_bytes(
            &run_id,
            "../escape.png",
            b"nope",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap_err();
    assert!(matches!(escaped, RunError::InvalidArtifactName { .. }));
    assert!(!canonical.exists());
    assert!(staging.is_dir());
    assert_eq!(store.get_manifest(&run_id).unwrap().artifacts.len(), 1);

    let long_error = format!("{}END-SECRET", "e".repeat(5000));
    let failed = store
        .fail_run(&run_id, &long_error, ts("2026-01-01T00:02:00Z"))
        .unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(
        failed.finished_at.as_deref(),
        Some("2026-01-01T00:02:00.000Z")
    );
    let stored_error = failed.error.clone().unwrap();
    assert_eq!(stored_error.chars().count(), MAX_ERROR_CHARS);
    assert!(stored_error.ends_with("..."));
    assert!(!stored_error.contains("END-SECRET"));
    assert!(!staging.exists());
    assert!(canonical.is_dir());
    let manifest = store.get_manifest(&run_id).unwrap();
    assert_eq!(manifest.status, RunStatus::Failed);
    assert_eq!(manifest.error.as_deref(), Some(stored_error.as_str()));
    assert_eq!(manifest.artifacts.len(), 1);

    // Published terminal runs are immutable for artifact adds.
    let add_after = store
        .add_artifact_bytes(&run_id, "late.png", b"late", ArtifactOptions::new(), t1)
        .unwrap_err();
    assert!(matches!(
        add_after,
        RunError::RunNotActive {
            status: RunStatus::Failed,
            ..
        }
    ));
    let fail_again = store
        .fail_run(&run_id, "again", ts("2026-01-01T00:03:00Z"))
        .unwrap_err();
    assert!(matches!(fail_again, RunError::RunNotActive { .. }));

    let failed_events: Vec<_> = store
        .control_store()
        .list_events_after(0, 100)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "stats.run.failed")
        .collect();
    assert_eq!(failed_events.len(), 1);
    assert_eq!(failed_events[0].severity, Severity::Error);
    let payload_error = failed_events[0].payload["error"]
        .as_str()
        .expect("error string");
    assert!(payload_error.chars().count() <= MAX_EVENT_TEXT_CHARS);
    assert!(!payload_error.contains("END-SECRET"));

    // Interrupted transition publishes atomically too.
    let second = store
        .begin_run(&spec("chart.plot", json!({"run": 2})), t1)
        .unwrap();
    let interrupted = store
        .interrupt_run(
            &second.run.run_id,
            "process restarted",
            ts("2026-01-01T00:04:00Z"),
        )
        .unwrap();
    assert_eq!(interrupted.status, RunStatus::Interrupted);
    assert_eq!(interrupted.error.as_deref(), Some("process restarted"));
    assert!(store.run_dir(&second.run.run_id).unwrap().is_dir());
    assert!(!store.staging_dir(&second.run.run_id).unwrap().exists());
    assert_eq!(
        store.get_manifest(&second.run.run_id).unwrap().status,
        RunStatus::Interrupted
    );
    let interrupted_events: Vec<_> = store
        .control_store()
        .list_events_after(0, 100)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "stats.run.interrupted")
        .collect();
    assert_eq!(interrupted_events.len(), 1);
    assert_eq!(interrupted_events[0].severity, Severity::Warning);

    // Orphan staging directories are cleaned on open; active staging is kept.
    let active = store
        .begin_run(&spec("chart.plot", json!({"run": 3})), t1)
        .unwrap();
    let artifacts_root = dir.path().join("artifacts");
    let staging_root = artifacts_root.join("runs").join(".staging");
    let orphan = staging_root.join("deadbeef");
    fs::create_dir_all(orphan.join("files")).unwrap();
    fs::write(orphan.join("files").join("junk.bin"), b"junk").unwrap();
    let active_staging = store.staging_dir(&active.run.run_id).unwrap();
    drop(store);

    let reopened = RunStore::open(&artifacts_root, dir.path().join("operations.db")).unwrap();
    assert!(!orphan.exists());
    assert!(active_staging.is_dir());
    assert_eq!(
        reopened.get_manifest(&active.run.run_id).unwrap().status,
        RunStatus::Running
    );
    let finished = reopened
        .finish_run(&active.run.run_id, ts("2026-01-01T00:05:00Z"))
        .unwrap();
    assert_eq!(finished.status, RunStatus::Succeeded);
}

#[test]
fn concurrent_begin_and_add_for_same_key_are_idempotent() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let run_spec = spec("chart.plot", json!({"concurrent": true}));
    let joins: Vec<_> = (0..8)
        .map(|_| {
            let store = store.clone();
            let run_spec = run_spec.clone();
            std::thread::spawn(move || {
                let now = ts("2026-03-01T00:00:00Z");
                let handle = store.begin_run(&run_spec, now).unwrap();
                let added = store
                    .add_artifact_bytes(
                        &handle.run.run_id,
                        "chart.png",
                        b"shared-image",
                        ArtifactOptions::new(),
                        now,
                    )
                    .unwrap();
                (handle, added)
            })
        })
        .collect();
    let results: Vec<_> = joins
        .into_iter()
        .map(|join| join.join().expect("thread joins"))
        .collect();
    let created_runs = results.iter().filter(|(handle, _)| handle.created).count();
    assert_eq!(created_runs, 1);
    let run_id = results[0].0.run.run_id.clone();
    assert!(results
        .iter()
        .all(|(handle, _)| handle.run.run_id == run_id));
    let created_artifacts = results.iter().filter(|(_, added)| added.created).count();
    assert_eq!(created_artifacts, 1);
    assert!(results
        .iter()
        .all(|(_, added)| added.artifact.sha256 == sha256_hex(b"shared-image")));

    assert_eq!(store.count_runs().unwrap(), 1);
    assert_eq!(store.list_artifacts(&run_id).unwrap().len(), 1);
    let finished = store
        .finish_run(&run_id, ts("2026-03-01T00:01:00Z"))
        .unwrap();
    assert_eq!(finished.status, RunStatus::Succeeded);
    assert_eq!(store.get_manifest(&run_id).unwrap().artifacts.len(), 1);
    assert_eq!(count_event_kind(&store, "stats.run.created"), 1);
    assert_eq!(count_event_kind(&store, "stats.run.completed"), 1);
}

#[test]
fn artifacts_support_kinds_sidecars_reads_streams_hashes_and_visibility() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let t1 = ts("2026-01-01T00:00:00Z");
    let handle = store
        .begin_run(&spec("chart.plot", json!({"artifacts": true})), t1)
        .unwrap();
    let run_id = handle.run.run_id;

    let sidecar_text = b"# chart_class: country_pie\n# kind: static_chart\n# image_file: chart.png\n# ---\ncategory,value\nDE,3\n";
    let png = b"png-bytes";
    let gif = b"gif-bytes";
    let entries: [(&str, &[u8]); 7] = [
        ("chart.png", png),
        ("chart.txt", sidecar_text),
        ("anim.gif", gif),
        ("series.csv", b"year,value\n2026,1\n"),
        ("meta.json", b"{\"ok\":true}"),
        ("report.md", b"# Report\n"),
        ("notes.bin", b"opaque"),
    ];
    for (name, bytes) in entries {
        store
            .add_artifact_bytes(&run_id, name, bytes, ArtifactOptions::new(), t1)
            .unwrap();
    }
    let custom = store
        .add_artifact_bytes(
            &run_id,
            "custom.dat",
            b"custom",
            ArtifactOptions::new()
                .kind(ArtifactKind::Markdown)
                .media_type("text/x-custom")
                .visible(false)
                .sidecar_for("chart.png"),
            t1,
        )
        .unwrap();
    assert_eq!(custom.artifact.kind, ArtifactKind::Markdown);
    assert_eq!(custom.artifact.media_type, "text/x-custom");
    assert!(!custom.artifact.visible);
    assert_eq!(custom.artifact.sidecar_for.as_deref(), Some("chart.png"));

    let artifacts = store.list_artifacts(&run_id).unwrap();
    let names: Vec<&str> = artifacts.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "anim.gif",
            "chart.png",
            "chart.txt",
            "custom.dat",
            "meta.json",
            "notes.bin",
            "report.md",
            "series.csv",
        ]
    );
    let by_name: BTreeMap<&str, &glue_stats::ArtifactRecord> = artifacts
        .iter()
        .map(|artifact| (artifact.name.as_str(), artifact))
        .collect();
    assert_eq!(by_name["anim.gif"].kind, ArtifactKind::Gif);
    assert_eq!(by_name["anim.gif"].media_type, "image/gif");
    assert_eq!(by_name["chart.png"].kind, ArtifactKind::Png);
    assert_eq!(by_name["chart.txt"].kind, ArtifactKind::Sidecar);
    assert_eq!(
        by_name["chart.txt"].sidecar_for.as_deref(),
        Some("chart.png")
    );
    assert_eq!(by_name["series.csv"].kind, ArtifactKind::Csv);
    assert_eq!(by_name["meta.json"].kind, ArtifactKind::Json);
    assert_eq!(by_name["report.md"].kind, ArtifactKind::Markdown);
    assert_eq!(by_name["notes.bin"].kind, ArtifactKind::Other);
    assert_eq!(by_name["notes.bin"].media_type, "application/octet-stream");
    assert_eq!(by_name["chart.png"].sha256, sha256_hex(png));
    assert_eq!(by_name["chart.png"].size_bytes, png.len() as u64);

    assert_eq!(classify_artifact_kind("UPPER.PNG"), ArtifactKind::Png);
    assert_eq!(classify_artifact_kind("a.markdown"), ArtifactKind::Markdown);
    assert_eq!(classify_artifact_kind("a.txt"), ArtifactKind::Sidecar);
    assert_eq!(classify_artifact_kind("a"), ArtifactKind::Other);

    assert_eq!(
        store
            .read_artifact_bytes(&run_id, "chart.png", true)
            .unwrap(),
        png
    );
    let mut streamed = Vec::new();
    let summary = store
        .stream_artifact(&run_id, "chart.png", &mut streamed, true)
        .unwrap();
    assert_eq!(streamed, png);
    assert_eq!(summary.bytes_written, png.len() as u64);
    assert_eq!(summary.sha256, sha256_hex(png));
    assert!(summary.verified);

    let sidecar = store.verify_sidecar(&run_id, "chart.txt").unwrap();
    assert_eq!(sidecar.get("chart_class"), Some("country_pie"));
    assert_eq!(sidecar.rows().len(), 2);

    // Identical re-add is idempotent; different bytes conflict.
    let duplicate_same = store
        .add_artifact_bytes(&run_id, "chart.png", png, ArtifactOptions::new(), t1)
        .unwrap();
    assert!(!duplicate_same.created);
    assert_eq!(duplicate_same.artifact, *by_name["chart.png"]);
    let duplicate_conflict = store
        .add_artifact_bytes(&run_id, "chart.png", b"other", ArtifactOptions::new(), t1)
        .unwrap_err();
    assert!(matches!(
        duplicate_conflict,
        RunError::DuplicateArtifact { .. }
    ));
    assert_eq!(store.list_artifacts(&run_id).unwrap().len(), 8);

    // Visibility update rewrites the staged manifest.
    let hidden = store
        .set_artifact_visibility(&run_id, "series.csv", false)
        .unwrap();
    assert!(!hidden.visible);
    let manifest = store.get_manifest(&run_id).unwrap();
    let manifest_hidden = manifest
        .artifacts
        .iter()
        .find(|artifact| artifact.name == "series.csv")
        .unwrap();
    assert!(!manifest_hidden.visible);
    assert_eq!(store.get_artifact(&run_id, "missing.png").unwrap(), None);
    let missing_visibility = store
        .set_artifact_visibility(&run_id, "missing.png", true)
        .unwrap_err();
    assert!(matches!(
        missing_visibility,
        RunError::ArtifactNotFound { .. }
    ));

    let finished = store
        .finish_run(&run_id, ts("2026-01-01T00:01:00Z"))
        .unwrap();
    assert_eq!(finished.status, RunStatus::Succeeded);
    // Visibility can also be changed after publication.
    let visible_again = store
        .set_artifact_visibility(&run_id, "series.csv", true)
        .unwrap();
    assert!(visible_again.visible);
    let manifest = store.get_manifest(&run_id).unwrap();
    assert!(
        manifest
            .artifacts
            .iter()
            .find(|artifact| artifact.name == "series.csv")
            .unwrap()
            .visible
    );

    // Tampering with bytes is detected when verification is requested.
    let data_path = store.run_dir(&run_id).unwrap().join("files/notes.bin");
    fs::write(&data_path, b"OPAQUE").unwrap();
    let hash_error = store
        .read_artifact_bytes(&run_id, "notes.bin", true)
        .unwrap_err();
    assert!(matches!(hash_error, RunError::HashMismatch { .. }));
    assert_eq!(
        store
            .read_artifact_bytes(&run_id, "notes.bin", false)
            .unwrap(),
        b"OPAQUE"
    );
    fs::write(&data_path, b"short").unwrap();
    let size_error = store
        .read_artifact_bytes(&run_id, "notes.bin", true)
        .unwrap_err();
    assert!(matches!(size_error, RunError::SizeMismatch { .. }));
}

#[test]
fn artifact_paths_are_confined_and_reject_traversal_absolute_and_symlink_escapes() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let t1 = ts("2026-01-01T00:00:00Z");
    let handle = store
        .begin_run(&spec("chart.plot", json!({"paths": true})), t1)
        .unwrap();
    let run_id = handle.run.run_id;
    for bad_name in [
        "",
        "../escape.png",
        "/absolute.png",
        "dir/../../escape.png",
        "dir/./escape.png",
        "dir//escape.png",
        "dir\\escape.png",
    ] {
        let error = store
            .add_artifact_bytes(&run_id, bad_name, b"x", ArtifactOptions::new(), t1)
            .unwrap_err();
        assert!(
            matches!(error, RunError::InvalidArtifactName { .. }),
            "unexpected error for {bad_name:?}: {error:?}"
        );
    }
    let bad_run_id = store
        .add_artifact_bytes(
            "../escape-run",
            "chart.png",
            b"x",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap_err();
    assert!(matches!(bad_run_id, RunError::InvalidRunId { .. }));
    let bad_sidecar = store
        .add_artifact_bytes(
            &run_id,
            "chart.txt",
            b"x",
            ArtifactOptions::new().sidecar_for("../escape.png"),
            t1,
        )
        .unwrap_err();
    assert!(matches!(bad_sidecar, RunError::InvalidArtifactName { .. }));

    store
        .add_artifact_bytes(
            &run_id,
            "chart.png",
            b"chart-bytes",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap();
    store
        .finish_run(&run_id, ts("2026-01-01T00:01:00Z"))
        .unwrap();

    // Symlink placed at the stored artifact path must never be followed.
    let secret = dir.path().join("secret.txt");
    fs::write(&secret, b"TOP-SECRET").unwrap();
    let artifact_path = store.run_dir(&run_id).unwrap().join("files/chart.png");
    fs::remove_file(&artifact_path).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, &artifact_path).unwrap();
    #[cfg(unix)]
    {
        let read_error = store
            .read_artifact_bytes(&run_id, "chart.png", false)
            .unwrap_err();
        assert!(matches!(read_error, RunError::PathEscape { .. }));
        let bundle_error = store
            .build_visible_bundle_content(&[BundleRequest::run(&run_id)])
            .unwrap_err();
        assert!(matches!(bundle_error, RunError::PathEscape { .. }));
    }

    // Unsafe stored relative paths are rejected even if present in the DB.
    let second = store
        .begin_run(&spec("chart.plot", json!({"paths": 2})), t1)
        .unwrap();
    let second_id = second.run.run_id;
    store
        .add_artifact_bytes(
            &second_id,
            "chart.png",
            b"second",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap();
    store
        .finish_run(&second_id, ts("2026-01-01T00:01:00Z"))
        .unwrap();
    let conn = db::open(store.control_db_path()).unwrap();
    conn.execute(
        "UPDATE run_artifacts SET relative_path = '../secret.txt'
         WHERE run_id = ?1 AND name = 'chart.png'",
        rusqlite::params![second_id],
    )
    .unwrap();
    drop(conn);
    let relative_error = store
        .read_artifact_bytes(&second_id, "chart.png", false)
        .unwrap_err();
    assert!(matches!(
        relative_error,
        RunError::InvalidPath { .. } | RunError::PathEscape { .. }
    ));

    // A symlinked manifest is rejected on read.
    let manifest_path = store.manifest_path(&second_id).unwrap();
    #[cfg(unix)]
    {
        let external_manifest = dir.path().join("external-manifest.json");
        fs::write(&external_manifest, b"{}").unwrap();
        fs::remove_file(&manifest_path).unwrap();
        std::os::unix::fs::symlink(&external_manifest, &manifest_path).unwrap();
        let manifest_error = store.get_manifest(&second_id).unwrap_err();
        assert!(matches!(manifest_error, RunError::PathEscape { .. }));
    }
}

#[test]
fn visible_bundle_zip_is_deterministic_sorted_timestamped_and_excludes_hidden() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let t1 = ts("2026-01-01T00:00:00Z");
    let t2 = ts("2026-01-01T00:01:00Z");

    let run1 = store
        .begin_run(&spec("chart.plot", json!({"bundle": 1})), t1)
        .unwrap()
        .run;
    store
        .add_artifact_bytes(
            &run1.run_id,
            "b.png",
            b"b-image",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap();
    store
        .add_artifact_bytes(
            &run1.run_id,
            "a.txt",
            b"a-sidecar",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap();
    store
        .add_artifact_bytes(
            &run1.run_id,
            "hidden.csv",
            b"hidden-data",
            ArtifactOptions::new().visible(false),
            t1,
        )
        .unwrap();
    store
        .add_artifact_bytes(
            &run1.run_id,
            "chart.gif",
            b"gif-image",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap();
    store.finish_run(&run1.run_id, t2).unwrap();

    let run2 = store
        .begin_run(&spec("chart.plot", json!({"bundle": 2})), t1)
        .unwrap()
        .run;
    store
        .add_artifact_bytes(
            &run2.run_id,
            "img.png",
            b"second-image",
            ArtifactOptions::new(),
            t1,
        )
        .unwrap();
    store.finish_run(&run2.run_id, t2).unwrap();

    let requests = [
        BundleRequest::run(&run1.run_id),
        BundleRequest::run(&run2.run_id),
    ];
    let path1 = dir.path().join("bundles").join("one.zip");
    let path2 = dir.path().join("bundles").join("two.zip");
    let summary1 = store.build_visible_bundle(&requests, &path1).unwrap();
    let summary2 = store.build_visible_bundle(&requests, &path2).unwrap();
    assert_eq!(summary1.path, path1);
    assert_eq!(summary1.bytes, fs::metadata(&path1).unwrap().len());
    let bytes1 = fs::read(&path1).unwrap();
    let bytes2 = fs::read(&path2).unwrap();
    assert_eq!(bytes1, bytes2);
    assert_eq!(summary1.entries, summary2.entries);

    let mut expected_names = vec![
        format!("{}/a.txt", run1.run_id),
        format!("{}/b.png", run1.run_id),
        format!("{}/chart.gif", run1.run_id),
        format!("{}/img.png", run2.run_id),
    ];
    expected_names.sort();
    assert_eq!(summary1.entry_names(), expected_names);
    assert!(!summary1
        .entry_names()
        .iter()
        .any(|name| name.contains("hidden.csv") || name.ends_with("manifest.json")));

    let content = store.build_visible_bundle_content(&requests).unwrap();
    assert_eq!(content.bytes, bytes1);
    assert_eq!(content.entries, summary1.entries);

    let temp_dir = dir.path().join("bundle-temp");
    let summary_temp = store
        .build_visible_bundle_temp(&requests, &temp_dir)
        .unwrap();
    assert!(summary_temp.path.starts_with(&temp_dir));
    assert_eq!(summary_temp.entry_names(), expected_names);
    assert_eq!(fs::read(&summary_temp.path).unwrap(), bytes1);

    let by_runs = dir.path().join("bundles").join("by-runs.zip");
    let summary_runs = store
        .build_visible_bundle_for_runs(&[run1.run_id.as_str(), run2.run_id.as_str()], &by_runs)
        .unwrap();
    assert_eq!(fs::read(&by_runs).unwrap(), bytes1);
    assert_eq!(summary_runs.entries, summary1.entries);

    let mut archive = ZipArchive::new(Cursor::new(bytes1.clone())).unwrap();
    assert_eq!(archive.len(), expected_names.len());
    let expected_timestamp = zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).unwrap();
    let mut archive_names = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        assert_eq!(entry.last_modified(), Some(expected_timestamp));
        let entry_name = entry.name().unwrap().into_owned();
        archive_names.push(entry_name.clone());
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
        if entry_name.ends_with("b.png") {
            assert_eq!(data, b"b-image");
        }
    }
    assert_eq!(archive_names, expected_names);

    // Explicit artifact selection includes only requested visible artifacts.
    let only = store
        .build_visible_bundle_content(&[BundleRequest::artifacts(&run1.run_id, ["b.png"])])
        .unwrap();
    assert_eq!(only.entries.len(), 1);
    assert_eq!(only.entries[0].entry_name, format!("{}/b.png", run1.run_id));

    assert!(matches!(
        store
            .build_visible_bundle_content(&[BundleRequest::artifacts(&run1.run_id, ["hidden.csv"])])
            .unwrap_err(),
        RunError::ArtifactNotVisible { .. }
    ));
    assert!(matches!(
        store
            .build_visible_bundle_content(&[BundleRequest::artifacts(&run1.run_id, ["nope.png"])])
            .unwrap_err(),
        RunError::ArtifactNotFound { .. }
    ));
    assert!(matches!(
        store
            .build_visible_bundle_content(&[BundleRequest::run("0123456789abcdef")])
            .unwrap_err(),
        RunError::RunNotFound { .. }
    ));
    assert!(matches!(
        store
            .build_visible_bundle_content(&[BundleRequest::run("../escape")])
            .unwrap_err(),
        RunError::InvalidRunId { .. }
    ));
    assert!(matches!(
        store
            .build_visible_bundle_content(&[
                BundleRequest::run(&run1.run_id),
                BundleRequest::run(&run1.run_id)
            ])
            .unwrap_err(),
        RunError::InvalidBundleRequest { .. }
    ));
    assert!(matches!(
        store.build_visible_bundle_content(&[]).unwrap_err(),
        RunError::InvalidBundleRequest { .. }
    ));
    assert!(matches!(
        store
            .build_visible_bundle_content(&[BundleRequest::artifacts(
                &run1.run_id,
                Vec::<String>::new()
            )])
            .unwrap_err(),
        RunError::InvalidBundleRequest { .. }
    ));

    // A run with only hidden artifacts yields a valid empty deterministic ZIP.
    let hidden_run = store
        .begin_run(&spec("chart.plot", json!({"bundle": 3})), t1)
        .unwrap()
        .run;
    store
        .add_artifact_bytes(
            &hidden_run.run_id,
            "secret.png",
            b"secret",
            ArtifactOptions::new().visible(false),
            t1,
        )
        .unwrap();
    store.finish_run(&hidden_run.run_id, t2).unwrap();
    let empty = store
        .build_visible_bundle_content(&[BundleRequest::run(&hidden_run.run_id)])
        .unwrap();
    assert!(empty.entries.is_empty());
    let archive = ZipArchive::new(Cursor::new(empty.bytes)).unwrap();
    assert_eq!(archive.len(), 0);
    assert_eq!(empty.entries, Vec::new());
}

#[test]
fn prune_runs_keeps_newest_skips_running_removes_dirs_and_emits_events() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let artifacts_dir = dir.path().join("artifacts");

    // r0: oldest finished run whose directory is already missing.
    let r0 = store
        .begin_run(
            &spec("chart.plot", json!({"prune": 0})),
            ts("2026-01-01T00:00:00Z"),
        )
        .unwrap()
        .run;
    store
        .finish_run(&r0.run_id, ts("2026-01-01T00:01:00Z"))
        .unwrap();
    fs::remove_dir_all(store.run_dir(&r0.run_id).unwrap()).unwrap();

    // r1: finished run with an artifact.
    let r1 = store
        .begin_run(
            &spec("chart.plot", json!({"prune": 1})),
            ts("2026-01-01T00:02:00Z"),
        )
        .unwrap()
        .run;
    store
        .add_artifact_bytes(
            &r1.run_id,
            "chart.png",
            b"prunable",
            ArtifactOptions::new(),
            ts("2026-01-01T00:02:00Z"),
        )
        .unwrap();
    store
        .finish_run(&r1.run_id, ts("2026-01-01T00:03:00Z"))
        .unwrap();

    // r2: still running and older than the newest two.
    let r2 = store
        .begin_run(
            &spec("chart.plot", json!({"prune": 2})),
            ts("2026-01-01T00:04:00Z"),
        )
        .unwrap()
        .run;
    store
        .add_artifact_bytes(
            &r2.run_id,
            "draft.png",
            b"draft",
            ArtifactOptions::new(),
            ts("2026-01-01T00:04:00Z"),
        )
        .unwrap();

    // r3 and r4: newest finished runs.
    let r3 = store
        .begin_run(
            &spec("chart.plot", json!({"prune": 3})),
            ts("2026-01-01T00:05:00Z"),
        )
        .unwrap()
        .run;
    store
        .finish_run(&r3.run_id, ts("2026-01-01T00:06:00Z"))
        .unwrap();
    let r4 = store
        .begin_run(
            &spec("chart.plot", json!({"prune": 4})),
            ts("2026-01-01T00:07:00Z"),
        )
        .unwrap()
        .run;
    store
        .add_artifact_bytes(
            &r4.run_id,
            "keep.png",
            b"keep",
            ArtifactOptions::new(),
            ts("2026-01-01T00:07:00Z"),
        )
        .unwrap();
    store
        .finish_run(&r4.run_id, ts("2026-01-01T00:08:00Z"))
        .unwrap();

    let report = store.prune_runs(2).unwrap();
    assert_eq!(report.keep_latest, 2);
    assert_eq!(report.kept, vec![r4.run_id.clone(), r3.run_id.clone()]);
    assert_eq!(report.skipped_running, vec![r2.run_id.clone()]);
    assert_eq!(report.removed_count(), 2);
    let removed_by_id: BTreeMap<&str, &PrunedRun> = report
        .removed
        .iter()
        .map(|removed| (removed.run_id.as_str(), removed))
        .collect();
    let removed_r1 = removed_by_id[r1.run_id.as_str()];
    assert_eq!(removed_r1.status, RunStatus::Succeeded);
    assert_eq!(removed_r1.artifacts_removed, 1);
    assert_eq!(removed_r1.artifact_bytes, b"prunable".len() as u64);
    assert!(removed_r1.directory_removed);
    let removed_r0 = removed_by_id[r0.run_id.as_str()];
    assert_eq!(removed_r0.artifacts_removed, 0);
    assert!(!removed_r0.directory_removed);

    assert!(store.get_run(&r1.run_id).unwrap().is_none());
    assert!(store.get_run(&r0.run_id).unwrap().is_none());
    assert!(!store.run_dir(&r1.run_id).unwrap().exists());
    assert_eq!(
        store.get_run(&r2.run_id).unwrap().unwrap().status,
        RunStatus::Running
    );
    assert!(store.staging_dir(&r2.run_id).unwrap().is_dir());
    assert!(store.get_run(&r3.run_id).unwrap().is_some());
    assert!(store.get_run(&r4.run_id).unwrap().is_some());
    assert_eq!(
        store
            .read_artifact_bytes(&r4.run_id, "keep.png", true)
            .unwrap(),
        b"keep"
    );
    assert_eq!(store.list_artifacts(&r3.run_id).unwrap().len(), 0);
    let conn = db::open_read_only(store.control_db_path()).unwrap();
    let remaining_artifacts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM run_artifacts WHERE run_id IN (?1, ?2)",
            rusqlite::params![r0.run_id, r1.run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_artifacts, 0);
    drop(conn);

    let prune_events: Vec<_> = store
        .control_store()
        .list_events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "stats.run.pruned")
        .collect();
    assert_eq!(prune_events.len(), 2);
    assert!(prune_events
        .iter()
        .all(|event| event.source == "stats" && event.severity == Severity::Info));
    let event_run_ids: Vec<&str> = prune_events
        .iter()
        .map(|event| event.payload["run_id"].as_str().unwrap())
        .collect();
    assert!(event_run_ids.contains(&r0.run_id.as_str()));
    assert!(event_run_ids.contains(&r1.run_id.as_str()));

    // Keeping more than exist removes nothing.
    let noop = store.prune_runs(10).unwrap();
    assert!(noop.removed.is_empty());
    assert_eq!(
        noop.kept,
        vec![r4.run_id.clone(), r3.run_id.clone(), r2.run_id.clone()]
    );
    assert_eq!(count_event_kind(&store, "stats.run.pruned"), 2);

    // Keeping zero still never deletes the active running run.
    let aggressive = store.prune_runs(0).unwrap();
    assert!(aggressive.kept.is_empty());
    assert_eq!(aggressive.skipped_running, vec![r2.run_id.clone()]);
    assert_eq!(aggressive.removed_count(), 2);
    assert_eq!(store.count_runs().unwrap(), 1);
    assert!(store.get_run(&r2.run_id).unwrap().is_some());
    assert!(store.staging_dir(&r2.run_id).unwrap().is_dir());
    assert_eq!(count_event_kind(&store, "stats.run.pruned"), 4);
    assert!(store.get_run(&r4.run_id).unwrap().is_none());
    assert!(!store.run_dir(&r4.run_id).unwrap().exists());
    assert!(artifacts_dir.join("runs").join(".staging").is_dir());
}

fn write_legacy_source(source: &Path) {
    fs::create_dir_all(source.join("out").join("series")).unwrap();
    fs::create_dir_all(source.join("graph").join("deep")).unwrap();
    fs::write(
        source.join("out").join("country.png"),
        b"legacy-png-country",
    )
    .unwrap();
    fs::write(
        source.join("out").join("country.txt"),
        b"# chart_class: country_pie\n# kind: static_chart\n# image_file: country.png\n# ---\ncategory,value\nDE,3\n",
    )
    .unwrap();
    fs::write(
        source.join("out").join("series").join("timeline.csv"),
        b"year,value\n2024,3\n",
    )
    .unwrap();
    fs::write(source.join("graph").join("report.md"), b"# Legacy report\n").unwrap();
    fs::write(source.join("graph").join("notes.json"), b"{\"ok\":true}").unwrap();
    fs::write(
        source.join("graph").join("deep").join("anim.gif"),
        b"legacy-gif",
    )
    .unwrap();
    fs::write(
        source.join("graph").join("deep").join("anim.txt"),
        b"# chart_class: animated_pie\n# kind: animation_timeline\n# ---\nframe,value\n1,2\n",
    )
    .unwrap();
    fs::write(source.join("ignore.bin"), b"unsupported").unwrap();
    fs::write(source.join(".DS_Store"), b"junk").unwrap();
    fs::create_dir_all(source.join(".hidden")).unwrap();
    fs::write(source.join(".hidden").join("secret.png"), b"hidden").unwrap();
}

#[test]
fn legacy_import_copies_supported_files_recursively_with_provenance_and_is_idempotent() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let source = dir.path().join("legacy-out");
    write_legacy_source(&source);
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.png"), b"outside-secret").unwrap();
    fs::write(outside.join("secret.txt"), b"outside-secret-sidecar").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), source.join("escaped.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("escape_dir")).unwrap();
    }
    let source_before: Vec<(PathBuf, Vec<u8>)> = [
        "out/country.png",
        "out/country.txt",
        "out/series/timeline.csv",
        "graph/report.md",
        "graph/notes.json",
        "graph/deep/anim.gif",
        "graph/deep/anim.txt",
        "ignore.bin",
        ".DS_Store",
    ]
    .into_iter()
    .map(|relative| {
        let path = source.join(relative);
        let bytes = fs::read(&path).unwrap();
        (path, bytes)
    })
    .collect();

    let created_at = ts("2026-01-01T00:00:00Z");
    let report: LegacyImportReport = store
        .import_legacy_outputs(&source, Some("legacy-fixtures"), created_at)
        .unwrap();
    assert!(report.created);
    let canonical_source = fs::canonicalize(&source).unwrap();
    assert_eq!(report.source_dir, canonical_source);
    assert_eq!(report.source_label, "legacy-fixtures");
    let run = report.run.clone();
    assert_eq!(run.recipe, LEGACY_IMPORT_RECIPE);
    assert_eq!(run.status, RunStatus::Imported);
    assert_eq!(run.origin, RunOrigin::Imported);
    assert_eq!(
        run.source,
        Some(ImportSource {
            label: "legacy-fixtures".to_owned(),
            path: canonical_source.to_string_lossy().into_owned(),
        })
    );
    assert_eq!(run.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(run.finished_at.as_deref(), Some("2026-01-01T00:00:00.000Z"));
    assert_eq!(run.error, None);
    let import_params = &run.params["import"];
    assert_eq!(import_params["source_label"], "legacy-fixtures");
    assert_eq!(
        import_params["source_path"],
        canonical_source.to_string_lossy().as_ref()
    );
    assert_eq!(import_params["content_sha256"], report.content_sha256);
    assert_eq!(import_params["file_count"], 7);
    assert_eq!(report.content_sha256.len(), 64);

    let names: Vec<&str> = report
        .artifacts
        .iter()
        .map(|artifact| artifact.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "graph/deep/anim.gif",
            "graph/deep/anim.txt",
            "graph/notes.json",
            "graph/report.md",
            "out/country.png",
            "out/country.txt",
            "out/series/timeline.csv",
        ]
    );
    let by_name: BTreeMap<&str, &glue_stats::ArtifactRecord> = report
        .artifacts
        .iter()
        .map(|artifact| (artifact.name.as_str(), artifact))
        .collect();
    assert_eq!(by_name["out/country.png"].kind, ArtifactKind::Png);
    assert_eq!(by_name["out/country.txt"].kind, ArtifactKind::Sidecar);
    assert_eq!(
        by_name["out/country.txt"].sidecar_for.as_deref(),
        Some("out/country.png")
    );
    assert_eq!(by_name["graph/deep/anim.gif"].kind, ArtifactKind::Gif);
    assert_eq!(
        by_name["graph/deep/anim.txt"].sidecar_for.as_deref(),
        Some("graph/deep/anim.gif")
    );
    assert_eq!(by_name["out/series/timeline.csv"].kind, ArtifactKind::Csv);
    assert_eq!(by_name["graph/notes.json"].kind, ArtifactKind::Json);
    assert_eq!(by_name["graph/report.md"].kind, ArtifactKind::Markdown);
    assert!(report.artifacts.iter().all(|artifact| artifact.visible));
    assert_eq!(
        by_name["out/country.png"].sha256,
        sha256_hex(b"legacy-png-country")
    );
    assert_eq!(
        by_name["out/country.png"].relative_path,
        "files/out/country.png"
    );
    assert_eq!(
        report.artifact_bytes,
        report
            .artifacts
            .iter()
            .map(|artifact| artifact.size_bytes)
            .sum::<u64>()
    );
    assert_eq!(
        store
            .read_artifact_bytes(&run.run_id, "out/country.png", true)
            .unwrap(),
        b"legacy-png-country"
    );
    let sidecar = store
        .verify_sidecar(&run.run_id, "out/country.txt")
        .unwrap();
    assert_eq!(sidecar.get("chart_class"), Some("country_pie"));

    assert!(report
        .skipped
        .iter()
        .any(|skipped| skipped.path == "ignore.bin" && skipped.reason == "unsupported_extension"));
    assert!(report
        .skipped
        .iter()
        .any(|skipped| skipped.path == ".DS_Store" && skipped.reason == "hidden"));
    assert!(report
        .skipped
        .iter()
        .any(|skipped| skipped.path == ".hidden" && skipped.reason == "hidden"));
    #[cfg(unix)]
    {
        assert!(report
            .skipped
            .iter()
            .any(|skipped| skipped.path == "escaped.txt" && skipped.reason == "symlink"));
        assert!(report
            .skipped
            .iter()
            .any(|skipped| skipped.path == "escape_dir" && skipped.reason == "symlink"));
        assert!(report
            .artifacts
            .iter()
            .all(|artifact| !artifact.name.starts_with("escape")));
    }
    for artifact in &report.artifacts {
        let bytes = store
            .read_artifact_bytes(&run.run_id, &artifact.name, true)
            .unwrap();
        assert!(!bytes.starts_with(b"outside-secret"));
    }

    // Manifest is inspectable and records provenance.
    let manifest_path = store.manifest_path(&run.run_id).unwrap();
    let manifest = store.get_manifest(&run.run_id).unwrap();
    assert_eq!(manifest.status, RunStatus::Imported);
    assert_eq!(manifest.origin, RunOrigin::Imported);
    assert_eq!(manifest.source, run.source);
    assert_eq!(manifest.artifacts, report.artifacts);
    let raw_manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(raw_manifest.contains("\"source_label\": \"legacy-fixtures\""));
    assert!(raw_manifest.contains("\"content_sha256\""));
    let manifest_before = raw_manifest.clone();

    // Source files are untouched (copied, never moved or modified).
    for (path, bytes) in &source_before {
        assert_eq!(&fs::read(path).unwrap(), bytes, "source changed: {path:?}");
    }
    #[cfg(unix)]
    {
        assert_eq!(
            fs::read(outside.join("secret.txt")).unwrap(),
            b"outside-secret-sidecar"
        );
        assert_eq!(
            fs::read(outside.join("secret.png")).unwrap(),
            b"outside-secret"
        );
    }

    // Re-importing identical content with the same path/label is idempotent.
    let repeated = store
        .import_legacy_outputs(&source, Some("legacy-fixtures"), ts("2026-02-01T00:00:00Z"))
        .unwrap();
    assert!(!repeated.created);
    assert_eq!(repeated.run.run_id, run.run_id);
    assert_eq!(repeated.run.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(repeated.artifacts, report.artifacts);
    assert_eq!(repeated.content_sha256, report.content_sha256);
    assert_eq!(store.list_artifacts(&run.run_id).unwrap().len(), 7);
    assert_eq!(fs::read_to_string(&manifest_path).unwrap(), manifest_before);
    assert_eq!(count_event_kind(&store, "stats.run.imported"), 1);
    let conn = db::open_read_only(store.control_db_path()).unwrap();
    let artifact_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM run_artifacts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(artifact_rows, 7);
    drop(conn);

    // Changed content creates a new immutable run; reverting reuses the first.
    fs::write(source.join("out").join("new.png"), b"new-image").unwrap();
    let changed = store
        .import_legacy_outputs(&source, Some("legacy-fixtures"), ts("2026-03-01T00:00:00Z"))
        .unwrap();
    assert!(changed.created);
    assert_ne!(changed.run.run_id, run.run_id);
    assert_ne!(changed.content_sha256, report.content_sha256);
    assert_eq!(changed.artifacts.len(), 8);
    assert_eq!(store.list_runs(10).unwrap().len(), 2);
    assert_eq!(store.list_artifacts(&run.run_id).unwrap().len(), 7);
    fs::remove_file(source.join("out").join("new.png")).unwrap();
    let reverted = store
        .import_legacy_outputs(&source, Some("legacy-fixtures"), ts("2026-04-01T00:00:00Z"))
        .unwrap();
    assert!(!reverted.created);
    assert_eq!(reverted.run.run_id, run.run_id);

    // Same content with a different label or source path is a new run.
    let relabelled = store
        .import_legacy_outputs(&source, Some("other-label"), ts("2026-04-01T00:00:00Z"))
        .unwrap();
    assert!(relabelled.created);
    assert_ne!(relabelled.run.run_id, run.run_id);
    assert_eq!(relabelled.run.source.unwrap().label, "other-label");

    // Default label uses the source directory name; missing/empty sources error.
    let second_source = dir.path().join("named-legacy");
    fs::create_dir_all(&second_source).unwrap();
    fs::write(second_source.join("only.png"), b"only").unwrap();
    let defaulted = store
        .import_legacy_outputs(&second_source, None, created_at)
        .unwrap();
    assert_eq!(defaulted.source_label, "named-legacy");
    assert!(matches!(
        store
            .import_legacy_outputs(dir.path().join("missing"), None, created_at)
            .unwrap_err(),
        RunError::SourceNotFound { .. }
    ));
    let file_source = dir.path().join("not-a-dir.txt");
    fs::write(&file_source, b"file").unwrap();
    assert!(matches!(
        store
            .import_legacy_outputs(&file_source, None, created_at)
            .unwrap_err(),
        RunError::SourceNotDirectory { .. }
    ));
    let empty_source = dir.path().join("empty-legacy");
    fs::create_dir_all(&empty_source).unwrap();
    fs::write(empty_source.join("skip.bin"), b"unsupported").unwrap();
    assert!(matches!(
        store
            .import_legacy_outputs(&empty_source, None, created_at)
            .unwrap_err(),
        RunError::NoImportableFiles { .. }
    ));
}

#[test]
fn identical_inputs_produce_identical_manifest_bytes_across_stores() {
    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    let store_a = open_store(dir_a.path());
    let store_b = open_store(dir_b.path());
    let run_spec = spec(
        "chart.plot",
        json!({"z": [1, 2], "a": {"y": false, "x": "value"}}),
    );
    let created = ts("2026-05-01T00:00:00Z");
    let finished = ts("2026-05-01T00:01:00Z");
    let mut manifests = Vec::new();
    for store in [&store_a, &store_b] {
        let handle = store.begin_run(&run_spec, created).unwrap();
        assert!(handle.created);
        store
            .add_artifact_bytes(
                &handle.run.run_id,
                "chart.png",
                b"deterministic-bytes",
                ArtifactOptions::new(),
                created,
            )
            .unwrap();
        store
            .add_artifact_bytes(
                &handle.run.run_id,
                "chart.txt",
                b"# chart_class: plot\n# ---\na,b\n1,2\n",
                ArtifactOptions::new(),
                created,
            )
            .unwrap();
        store.finish_run(&handle.run.run_id, finished).unwrap();
        let path = store.manifest_path(&handle.run.run_id).unwrap();
        manifests.push((handle.run.run_id, fs::read(&path).unwrap()));
        let raw = fs::read_to_string(&path).unwrap();
        let parsed = RunManifest::from_json(&raw).unwrap();
        assert_eq!(RunManifest::from_json(&raw).unwrap(), parsed);
        assert_eq!(parsed.to_canonical_json().unwrap(), raw);
    }
    assert_eq!(manifests[0], manifests[1]);
}

#[test]
fn list_runs_paginates_newest_first_and_persists_manifest_across_reopen() {
    let dir = tempdir().unwrap();
    let store = open_store(dir.path());
    let mut run_ids = Vec::new();
    for index in 0..4 {
        let handle = store
            .begin_run(
                &spec("chart.plot", json!({"index": index})),
                ts(&format!("2026-01-0{}T00:00:00Z", index + 1)),
            )
            .unwrap();
        store
            .add_artifact_bytes(
                &handle.run.run_id,
                "chart.png",
                format!("image-{index}").as_bytes(),
                ArtifactOptions::new(),
                ts("2026-01-05T00:00:00Z"),
            )
            .unwrap();
        store
            .finish_run(
                &handle.run.run_id,
                ts(&format!("2026-01-0{}T01:00:00Z", index + 1)),
            )
            .unwrap();
        run_ids.push(handle.run.run_id);
    }
    let all = store.list_runs(10).unwrap();
    let expected: Vec<String> = run_ids.iter().rev().cloned().collect();
    let actual: Vec<String> = all.iter().map(|run| run.run_id.clone()).collect();
    assert_eq!(actual, expected);
    assert!(store.list_runs(0).unwrap().is_empty());
    assert_eq!(store.count_runs().unwrap(), 4);
    let page1 = store.list_runs_page(2, 0).unwrap();
    let page2 = store.list_runs_page(2, 2).unwrap();
    assert_eq!(
        page1
            .iter()
            .map(|run| run.run_id.clone())
            .collect::<Vec<_>>(),
        vec![run_ids[3].clone(), run_ids[2].clone()]
    );
    assert_eq!(
        page2
            .iter()
            .map(|run| run.run_id.clone())
            .collect::<Vec<_>>(),
        vec![run_ids[1].clone(), run_ids[0].clone()]
    );
    assert!(store.list_runs_page(2, 4).unwrap().is_empty());

    // Metadata survives reopening the store.
    drop(store);
    let reopened = RunStore::open(
        dir.path().join("artifacts"),
        dir.path().join("operations.db"),
    )
    .unwrap();
    assert_eq!(reopened.list_runs(10).unwrap(), all);
    for run_id in &run_ids {
        let manifest = reopened.get_manifest(run_id).unwrap();
        assert_eq!(manifest.status, RunStatus::Succeeded);
        assert_eq!(manifest.artifacts.len(), 1);
    }
    let record: RunRecord = reopened.get_run(&run_ids[0]).unwrap().unwrap();
    assert_eq!(record.recipe, "chart.plot");
    assert_eq!(record.params, json!({"index": 0}));
}

#[test]
fn sidecar_candidate_scan_handles_multibyte_names_without_panicking() {
    use glue_stats::artifacts::sidecar_image_candidates;

    assert!(sidecar_image_candidates("😀é").is_empty());
    assert_eq!(
        sidecar_image_candidates("😀é.txt"),
        vec!["😀é.png".to_owned(), "😀é.gif".to_owned()]
    );
    assert_eq!(
        sidecar_image_candidates("chart.png.txt")
            .first()
            .map(String::as_str),
        Some("chart.png")
    );
    assert_eq!(
        sidecar_image_candidates("chart.txt"),
        vec!["chart.png".to_owned(), "chart.gif".to_owned()]
    );
}
