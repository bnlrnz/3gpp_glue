//! Offline process-level tests for `glue scas ...` CLI commands.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use glue_core::OperationStatus;
use glue_scas::control::ScasControlStore;
use tempfile::tempdir;

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

fn fixture_zip() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/operations/33129-1-020.zip")
}

#[test]
fn scas_ingest_and_report_commands_write_role_state_and_logs() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let update_log = dir.path().join("update.log");
    let output = Command::new(glue())
        .args(["scas", "ingest", "-d"])
        .arg(fixture_zip())
        .arg("--db")
        .arg(&db_path)
        .arg("--update-log")
        .arg(&update_log)
        .output()
        .expect("run glue scas ingest");
    assert!(
        output.status.success(),
        "ingest failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("ingested"), "stdout: {stdout}");
    assert!(stdout.contains("33129-1-020"), "stdout: {stdout}");
    assert!(
        stdout.contains("1 archive(s): 1 succeeded, 0 failed"),
        "{stdout}"
    );
    assert!(db_path.is_file());
    assert!(dir.path().join("operations.db").is_file());
    assert!(dir.path().join("locks").is_dir());
    let log_text = fs::read_to_string(&update_log).expect("read update log");
    assert!(log_text.contains("[INFO ]"));
    assert!(log_text.contains("ingested"));

    // The CLI wrote a persisted succeeded operation and SCAS event.
    let store = ScasControlStore::open(dir.path().join("operations.db")).expect("control store");
    let operations = store.list_operations(10).expect("operations");
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].kind, "scas.ingest");
    assert_eq!(operations[0].status, OperationStatus::Succeeded);
    let events = store.list_events_after(0, 100).expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ingest.succeeded"));
    assert!(events.iter().all(|event| event.source == "scas"));

    let old_verz = dir.path().join("old.csv");
    fs::write(&old_verz, "spec,version\nTS 33.117,19.0.0\n").expect("write csv");
    let report_md = dir.path().join("reports").join("report.md");
    let report_json = dir.path().join("reports").join("report.json");
    let output = Command::new(glue())
        .args(["scas", "report", "--db"])
        .arg(&db_path)
        .arg("--verz-old")
        .arg(&old_verz)
        .arg("--no-check-latest")
        .arg("--out")
        .arg(&report_md)
        .arg("--json")
        .arg(&report_json)
        .arg("--update-log")
        .arg(&update_log)
        .output()
        .expect("run glue scas report");
    assert!(
        output.status.success(),
        "report failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("wrote"), "stdout: {stdout}");
    assert!(stdout.contains("warnings="), "stdout: {stdout}");
    assert!(report_md.is_file());
    let json_text = fs::read_to_string(&report_json).expect("read report json");
    assert!(json_text.ends_with('\n'));
    let log_text = fs::read_to_string(&update_log).expect("read update log");
    assert!(log_text.contains("wrote"));
}

#[test]
fn scas_update_command_rebuilds_database_and_creates_backup() {
    let dir = tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archive");
    fs::create_dir_all(&archive_dir).expect("archive dir");
    fs::copy(fixture_zip(), archive_dir.join("33129-1-020.zip")).expect("copy fixture zip");
    let db_path = dir.path().join("scas.db");

    let run = || {
        Command::new(glue())
            .args(["scas", "update", "--db"])
            .arg(&db_path)
            .arg("--archive-dir")
            .arg(&archive_dir)
            .output()
            .expect("run glue scas update")
    };
    let output = run();
    assert!(
        output.status.success(),
        "update failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("SCAS database rebuilt at"), "{stdout}");
    assert!(stdout.contains("documents=1"), "{stdout}");
    assert!(
        stdout.contains("zips: 1 processed, 1 succeeded, 0 failed"),
        "{stdout}"
    );
    assert!(db_path.is_file());
    assert!(!dir.path().join("scas.db.bak").exists());
    let log_text = fs::read_to_string(dir.path().join("update.log")).expect("read log");
    assert!(log_text.contains("[INFO ]"));
    assert!(log_text.contains("SCAS database rebuilt at"));

    let output = run();
    assert!(output.status.success());
    assert!(dir.path().join("scas.db.bak").is_file());
    let store = ScasControlStore::open(dir.path().join("operations.db")).expect("control store");
    let events = store.list_events_after(0, 100).expect("events");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "scas.update.succeeded")
            .count(),
        2
    );
}

#[test]
fn scas_cli_reports_typed_runtime_failures_and_usage_errors() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let missing = dir.path().join("missing.zip");
    let output = Command::new(glue())
        .args(["scas", "ingest", "-d"])
        .arg(&missing)
        .arg("--db")
        .arg(&db_path)
        .output()
        .expect("run failing ingest");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("error:"));
    assert!(!db_path.exists());
    // Failed operation row/event persisted.
    let store = ScasControlStore::open(dir.path().join("operations.db")).expect("control store");
    let operations = store.list_operations(10).expect("operations");
    assert_eq!(operations[0].status, OperationStatus::Failed);
    let events = store.list_events_after(0, 100).expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ingest.failed"));

    let output = Command::new(glue())
        .args(["scas", "ingest", "--db"])
        .arg(&db_path)
        .output()
        .expect("run usage error");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));

    let output = Command::new(glue())
        .args(["scas", "--help"])
        .output()
        .expect("run help");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("glue scas ingest"));
}
