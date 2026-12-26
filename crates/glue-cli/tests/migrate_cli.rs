//! Offline process tests for `glue migrate <role>` CLI commands.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use glue_core::config::Config;
use glue_meetings::folder::MeetingFolder;
use glue_stats::schema::ensure_stats_schema;
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::tempdir;

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

fn run_glue(args: &[String]) -> Output {
    Command::new(glue())
        .args(args)
        .env_remove("GLUE_OPERATOR_TOKEN")
        .env_remove("GPPSTATS_DATA_DIR")
        .env_remove("GPPSTATS_RAW_DIR")
        .env_remove("GPPSTATS_DB")
        .env_remove("SPEC_BUTLER_STATIC")
        .env_remove("SPEC_BUTLER_CATALOG")
        .env_remove("SCAS_DB")
        .env_remove("SCAS_UPDATE_LOG")
        .output()
        .expect("run glue")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn parse_json(output: &Output, context: &str) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{context}: invalid JSON stdout: {error}\nstdout={}\nstderr={}",
            stdout(output),
            stderr(output)
        )
    })
}

fn write_config(root: &Path, role: &str, name: &str) -> PathBuf {
    let state = root.join(format!("state-{name}"));
    let internal = root.join(format!("run/{name}-internal.sock"));
    let extra = if matches!(role, "specs" | "scas" | "sa3" | "hub") {
        let public = root.join(format!("run/{name}-public.sock"));
        format!(
            "public_listener = \"{}\"\n\n[auth]\noperator_credential = {{ env = \"GLUE_TEST_OPERATOR\" }}\n",
            public.display()
        )
    } else {
        String::new()
    };
    let config = root.join(format!("{name}.toml"));
    fs::write(
        &config,
        format!(
            "role = \"{role}\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n{extra}",
            state.display(),
            internal.display()
        ),
    )
    .unwrap();
    config
}

fn write_specs_legacy(root: &Path) -> PathBuf {
    let legacy = root.join("legacy-spec-butler");
    fs::create_dir_all(legacy.join("static")).unwrap();
    fs::write(legacy.join("static/33511-k00.pdf"), b"%PDF-1.7 fixture").unwrap();
    fs::create_dir_all(legacy.join("data")).unwrap();
    fs::write(
        legacy.join("data/spec_titles.json"),
        r#"{"generated_at":"2026-12-11T00:00:00Z","source":"fixture","series":["33"],"specs":{"33.511":{"type":"TS","title":"Synthetic SCAS","number":"33.511","series":"33"}}}"#,
    )
    .unwrap();
    legacy
}

fn write_scas_legacy(root: &Path) -> PathBuf {
    let state = root.join("legacy-hub");
    let scas = state.join("scas");
    fs::create_dir_all(&scas).unwrap();
    // Real deployments can have a stale/empty state/scas directory alongside
    // the canonical scas/scas.db; source detection must pick the real database.
    fs::create_dir_all(state.join("state/scas")).unwrap();
    fs::create_dir_all(state.join("ais")).unwrap();
    fs::create_dir_all(state.join("reports")).unwrap();
    let conn = Connection::open(scas.join("scas.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE doc(doc_id TEXT PRIMARY KEY, doc_number TEXT, nf_name TEXT, release INTEGER, mid_v INTEGER, min_v INTEGER);
         CREATE TABLE test(test_id TEXT PRIMARY KEY, section_nr TEXT, section_title TEXT, threat_refs TEXT, test_name TEXT, req_name TEXT, req_ref TEXT, req_desc TEXT, purpose TEXT, pre_conditions TEXT, exec_steps TEXT, exp_results TEXT, evidence_form TEXT);
         CREATE TABLE test_to_doc(doc_id TEXT, test_id TEXT);
         INSERT INTO doc VALUES ('33511-h00','33.511','gNB',17,0,0);
         INSERT INTO test(test_id, section_nr, section_title, test_name) VALUES ('t1','5.1','S','T');
         INSERT INTO test_to_doc VALUES ('33511-h00','t1');",
    )
    .unwrap();
    fs::write(scas.join("update.log"), "log line\n").unwrap();
    fs::write(scas.join("33511-k00.zip"), b"PK fixture").unwrap();
    fs::write(state.join("ais/AIS_N2.pdf"), b"%PDF fixture").unwrap();
    fs::write(state.join("reports/latest.json"), b"{}").unwrap();
    state
}

fn write_stats_legacy(root: &Path) -> PathBuf {
    let legacy = root.join("legacy-stats");
    fs::create_dir_all(legacy.join("cache")).unwrap();
    fs::write(legacy.join("cache/meetings.json"), b"{}").unwrap();
    fs::create_dir_all(legacy.join("db")).unwrap();
    let mut conn = Connection::open(legacy.join("db/3gpp.sqlite")).unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    conn.execute(
        "INSERT INTO snapshot(kind,key,fetched_at,sha256,body) VALUES ('meetings','m','2026-01-01T00:00:00Z','x','{}')",
        [],
    )
    .unwrap();
    legacy
}

fn write_meetings_legacy(root: &Path) -> PathBuf {
    let legacy = root.join("legacy-mirko/meetings/SA3-130");
    fs::create_dir_all(&legacy).unwrap();
    let config = json!({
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
            "host": "127.0.0.1",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        }
    });
    MeetingFolder::create(&legacy, config).unwrap();
    fs::write(legacy.join("cache/blobs/blob"), b"blob").unwrap();
    root.join("legacy-mirko")
}

fn write_hub_legacy(root: &Path) -> PathBuf {
    let legacy = root.join("legacy-hub-state");
    fs::create_dir_all(&legacy).unwrap();
    let conn = Connection::open(legacy.join("feed.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            key TEXT NOT NULL UNIQUE, kind TEXT NOT NULL, source TEXT NOT NULL,
            severity TEXT NOT NULL DEFAULT 'info', title TEXT NOT NULL,
            detail TEXT NOT NULL DEFAULT '', subject TEXT NOT NULL DEFAULT '',
            url TEXT NOT NULL DEFAULT '', payload TEXT NOT NULL DEFAULT '{}',
            created_at TEXT NOT NULL
        );
        INSERT INTO events(key,kind,source,severity,title,subject,payload,created_at)
        VALUES ('scas.new_document:33511-k00','scas.new_document','scas','info',
                'New SCAS document 33511-k00','33.511','{\"document\":\"33511-k00\"}',
                '2026-12-01T10:00:00+00:00');",
    )
    .unwrap();
    fs::write(
        legacy.join("daily.json"),
        r#"{"ran_at":"2026-12-03T03:00:00+00:00","results":[],"notified":true,"events":[]}"#,
    )
    .unwrap();
    legacy
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn migrate_specs_cli_dry_run_real_overwrite_and_global_config_flag() {
    let dir = tempdir().unwrap();
    let config = write_config(dir.path(), "specs", "specs");
    let legacy = write_specs_legacy(dir.path());
    let base = strings(&[
        "migrate",
        "specs",
        "--source",
        legacy.to_str().unwrap(),
        "--json",
        "--dry-run",
    ]);
    let mut args = base.clone();
    args.push("-c".to_owned());
    args.push(config.display().to_string());
    let output = run_glue(&args);
    assert_success(&output, "specs dry-run");
    let plan = parse_json(&output, "specs dry-run");
    assert_eq!(plan["role"], "specs");
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["archive"]["planned"], 1);
    assert_eq!(plan["archive"]["copied"], 0);
    assert_eq!(plan["catalog_entries"], 1);
    let settings_config = Config::load(&config).unwrap();
    assert!(!settings_config.state_dir.join("archive").exists());

    // Leading global `-c` before `migrate` is accepted too.
    let args = strings(&[
        "-c",
        config.to_str().unwrap(),
        "migrate",
        "specs",
        "--source",
        legacy.to_str().unwrap(),
        "--json",
    ]);
    let output = run_glue(&args);
    assert_success(&output, "specs real");
    let report = parse_json(&output, "specs real");
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["archive"]["copied"], 1);
    assert_eq!(report["catalog_entries"], 1);
    assert!(settings_config
        .state_dir
        .join("archive/33511-k00.pdf")
        .is_file());
    assert!(settings_config.state_dir.join("catalog.json").is_file());

    // Modified legacy file conflicts without --overwrite and succeeds with it.
    fs::write(legacy.join("static/33511-k00.pdf"), b"%PDF-1.7 updated").unwrap();
    let mut args = strings(&[
        "migrate",
        "specs",
        "--source",
        legacy.to_str().unwrap(),
        "-c",
        config.to_str().unwrap(),
    ]);
    let output = run_glue(&args);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("already exists"),
        "{}",
        stderr(&output)
    );
    args.push("--overwrite".to_owned());
    let output = run_glue(&args);
    assert_success(&output, "specs overwrite");
    assert_eq!(
        fs::read(settings_config.state_dir.join("archive/33511-k00.pdf")).unwrap(),
        b"%PDF-1.7 updated"
    );

    // Wrong role config and malformed usage exit nonzero with clear messages.
    let wrong_config = write_config(dir.path(), "stats", "wrong-role");
    let output = run_glue(&strings(&[
        "migrate",
        "specs",
        "--source",
        legacy.to_str().unwrap(),
        "-c",
        wrong_config.to_str().unwrap(),
    ]));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("role `specs`"),
        "{}",
        stderr(&output)
    );
    let output = run_glue(&strings(&["migrate", "specs", "--source"]));
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("missing value"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn migrate_scas_stats_sa3_meetings_and_hub_cli_dry_runs_report_json() {
    let dir = tempdir().unwrap();

    let scas_config = write_config(dir.path(), "scas", "scas");
    let scas_legacy = write_scas_legacy(dir.path());
    let output = run_glue(&strings(&[
        "migrate",
        "scas",
        "-c",
        scas_config.to_str().unwrap(),
        "--source",
        scas_legacy.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]));
    assert_success(&output, "scas dry-run");
    let report = parse_json(&output, "scas dry-run");
    assert_eq!(report["role"], "scas");
    assert_eq!(report["database"]["status"], "WouldCopy");
    assert_eq!(report["database"]["documents"], 1);
    assert_eq!(report["database"]["tests"], 1);
    assert_eq!(report["archive"]["planned"], 1);
    assert_eq!(report["ais"]["planned"], 1);
    assert_eq!(report["reports"]["planned"], 1);
    assert!(!Config::load(&scas_config).unwrap().state_dir.exists());

    let stats_config = write_config(dir.path(), "stats", "stats");
    let stats_legacy = write_stats_legacy(dir.path());
    let output = run_glue(&strings(&[
        "migrate",
        "stats",
        "-c",
        stats_config.to_str().unwrap(),
        "--source",
        stats_legacy.to_str().unwrap(),
        "--no-artifacts",
        "--dry-run",
        "--json",
    ]));
    assert_success(&output, "stats dry-run");
    let report = parse_json(&output, "stats dry-run");
    assert_eq!(report["role"], "stats");
    assert_eq!(report["database"]["status"], "WouldCopy");
    assert_eq!(report["database"]["snapshots"], 1);
    assert_eq!(report["snapshots"]["planned"], 1);
    assert!(report["artifacts"].is_null());
    assert!(!Config::load(&stats_config).unwrap().state_dir.exists());

    let sa3_config = write_config(dir.path(), "sa3", "sa3");
    let sa3_legacy = dir.path().join("legacy-sa3");
    fs::create_dir_all(sa3_legacy.join("downloads")).unwrap();
    let fixture_index = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/sa3/indexes/meeting_index_TSGS3_901_Synthetic.xlsx");
    fs::copy(
        &fixture_index,
        sa3_legacy.join("meeting_index_TSGS3_901_Synthetic.xlsx"),
    )
    .unwrap();
    fs::write(sa3_legacy.join("downloads/S3-1.pdf"), b"%PDF").unwrap();
    let output = run_glue(&strings(&[
        "migrate",
        "sa3",
        "-c",
        sa3_config.to_str().unwrap(),
        "--source",
        sa3_legacy.to_str().unwrap(),
        "--dry-run",
        "--json",
        "--overwrite",
    ]));
    assert_success(&output, "sa3 dry-run");
    let report = parse_json(&output, "sa3 dry-run");
    assert_eq!(report["role"], "sa3");
    assert_eq!(report["workbooks"]["planned"], 1);
    assert_eq!(report["manifests"]["planned"], 1);
    assert_eq!(report["downloads"]["planned"], 1);
    assert_eq!(report["workbooks_validated"], 1);

    let meetings_config = write_config(dir.path(), "meetings-supervisor", "meetings");
    let meetings_legacy = write_meetings_legacy(dir.path());
    let output = run_glue(&strings(&[
        "migrate",
        "mirko",
        "-c",
        meetings_config.to_str().unwrap(),
        "--source",
        meetings_legacy.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]));
    assert_success(&output, "meetings dry-run");
    let report = parse_json(&output, "meetings dry-run");
    assert_eq!(report["role"], "meetings");
    assert_eq!(report["sessions"][0]["id"], "SA3-130");
    assert_eq!(report["sessions"][0]["slug"], "sa3-130");
    assert_eq!(report["sessions"][0]["share_path"], "/sa3-130/");
    assert!(report["sessions"][0]["one_time_password"].is_null());
    assert_eq!(report["sessions"][0]["database"]["status"], "WouldCopy");
    assert!(!Config::load(&meetings_config).unwrap().state_dir.exists());

    let hub_config = write_config(dir.path(), "hub", "hub");
    let hub_legacy = write_hub_legacy(dir.path());
    let output = run_glue(&strings(&[
        "migrate",
        "hub",
        "-c",
        hub_config.to_str().unwrap(),
        "--source",
        hub_legacy.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]));
    assert_success(&output, "hub dry-run");
    let report = parse_json(&output, "hub dry-run");
    assert_eq!(report["role"], "hub");
    assert_eq!(report["feed"]["legacy_events"], 1);
    assert_eq!(report["feed"]["imported_events"], 1);
    assert_eq!(report["daily"]["ran_at"], "2026-12-03T03:00:00+00:00");
    assert_eq!(report["daily"]["applied"], false);
    assert!(!Config::load(&hub_config).unwrap().state_dir.exists());
}

#[test]
fn migrate_cli_human_output_and_argument_errors() {
    let dir = tempdir().unwrap();
    let config = write_config(dir.path(), "hub", "hub-human");
    let legacy = write_hub_legacy(dir.path());
    let output = run_glue(&strings(&[
        "-c",
        config.to_str().unwrap(),
        "migrate",
        "hub",
        "--source",
        legacy.to_str().unwrap(),
        "--dry-run",
    ]));
    assert_success(&output, "hub human dry-run");
    let text = stdout(&output);
    assert!(text.contains("hub migration (dry-run)"), "{text}");
    assert!(text.contains("feed:"), "{text}");
    assert!(text.contains("daily:"), "{text}");

    let output = run_glue(&strings(&["migrate"]));
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("missing migration role"),
        "{}",
        stderr(&output)
    );
    let output = run_glue(&strings(&["migrate", "unknown"]));
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("unknown migration role"),
        "{}",
        stderr(&output)
    );
    let output = run_glue(&strings(&["migrate", "specs", "--dry-run"]));
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("missing `-c <config>`"),
        "{}",
        stderr(&output)
    );
    let output = run_glue(&strings(&["migrate", "--help"]));
    assert_eq!(output.status.code(), Some(0));
    assert!(
        stdout(&output).contains("usage: glue"),
        "{}",
        stdout(&output)
    );
    let output = run_glue(&strings(&["migrate", "hub", "--help"]));
    assert_eq!(output.status.code(), Some(0));
    assert!(
        stdout(&output).contains("usage: glue"),
        "{}",
        stdout(&output)
    );
}
