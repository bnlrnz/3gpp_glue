//! Offline process-level tests for `glue stats ...` CLI commands.
//!
//! No test contacts the network: fetch tests only exercise missing-credential
//! and argument-validation paths before any portal request could be made.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use tempfile::tempdir;

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

fn run_glue(args: &[&str]) -> Output {
    Command::new(glue())
        .args(args)
        .env_remove("GPPSTATS_USER")
        .env_remove("GPPSTATS_PASSWORD")
        .env_remove("GPPSTATS_DATA_DIR")
        .env_remove("GPPSTATS_RAW_DIR")
        .env_remove("GPPSTATS_DB")
        .output()
        .expect("run glue")
}

fn run_with_config(args: &[&str], config: &Path) -> Output {
    let mut all: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    all.push("-c".to_owned());
    all.push(config.display().to_string());
    let borrowed: Vec<&str> = all.iter().map(String::as_str).collect();
    run_glue(&borrowed)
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

fn assert_exit(output: &Output, code: i32, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{context}: expected exit {code}\nstdout={}\nstderr={}",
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

fn write_stats_config(root: &Path) -> PathBuf {
    let state_dir = root.join("state");
    let internal = root.join("run/internal.sock");
    let config_path = root.join("stats.toml");
    fs::write(
        &config_path,
        format!(
            "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            state_dir.display(),
            internal.display()
        ),
    )
    .expect("write stats config");
    config_path
}

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    fs::write(
        path,
        serde_json::to_vec_pretty(value).expect("serialize JSON"),
    )
    .expect("write JSON fixture");
}

fn participant_json(
    participant_id: i64,
    person_id: i64,
    first: &str,
    last: &str,
    org: &str,
    country: &str,
    role: &str,
) -> Value {
    json!({
        "ParticipantId": participant_id,
        "PersonId": person_id,
        "Firstname": first,
        "Lastname": last,
        "HiringOrganisation": {
            "ShortName": org,
            "Name": org,
            "Country": { "Name": country }
        },
        "RepresentingOrganisation": {
            "ShortName": org,
            "Name": org,
            "Country": { "Name": country }
        },
        "Role": { "Name": role },
        "PresenceType": 2,
        "PresenceStatus": 1,
        "RegistrationDate": "/Date(1704153600000+0100)/",
        "LastPresenceConfirmationDate": "/Date(1704240000000+0100)/"
    })
}

fn write_raw_snapshots(state_dir: &Path, org: &str, country: &str) {
    let raw_dir = state_dir.join("snapshots");
    write_json(
        &raw_dir.join("meetings.json"),
        &json!([{
            "Id": 109,
            "TBId": 369,
            "TB": "3GPP SA 3",
            "Type": "OR",
            "Title": "SA3#109-Toulouse",
            "ShortTitle": "SA3#109-Toulouse",
            "StartDate": "2024-01-15 00:00:00",
            "EndDate": "2024-01-15 00:00:00",
            "Location": "Toulouse",
            "DocCount": 42,
            "Status": "New",
            "Attendeesf2f": 7
        }]),
    );
    write_json(
        &raw_dir.join("part_109.json"),
        &json!([
            participant_json(1001, 501, "Alice", "Smith", org, country, "Delegate"),
            participant_json(1002, 502, "Bob", "Jones", org, country, "Chair"),
            participant_json(1003, 503, "Carol", "White", org, country, "Vice Chair"),
        ]),
    );
}

fn ingest_raw(config: &Path, state_dir: &Path, org: &str, country: &str) {
    write_raw_snapshots(state_dir, org, country);
    let output = run_with_config(&["stats", "ingest", "--json"], config);
    assert_success(&output, "stats ingest");
}

#[test]
fn stats_status_is_read_only_and_reports_degraded_then_healthy() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());
    let state_dir = dir.path().join("state");

    let output = run_with_config(&["stats", "status", "--json"], &config);
    assert_success(&output, "degraded status JSON");
    let status = parse_json(&output, "degraded status JSON");
    assert_eq!(status["role"], "stats");
    assert_eq!(status["name"], "Stats");
    assert_eq!(status["health"]["ok"], false);
    assert!(status["health"]["degraded_reasons"]
        .as_array()
        .expect("degraded reasons")
        .iter()
        .any(|reason| reason
            .as_str()
            .is_some_and(|text| text.contains("stats database missing"))));
    assert_eq!(status["data"]["counts"]["recipes"], 15);
    assert_eq!(status["links"]["status"], "/internal/v1/stats/status");
    assert!(!state_dir.exists(), "status must be read-only");

    let human = run_with_config(&["stats", "status"], &config);
    assert_success(&human, "degraded status human");
    let text = stdout(&human);
    assert!(text.contains("health: degraded"), "{text}");
    assert!(text.contains("counts:"), "{text}");
    assert!(text.contains("latest_run: none"), "{text}");
    assert!(text.contains("links:"), "{text}");
    assert!(text.contains("internal_api: /internal/v1"), "{text}");

    // Global config before the stats command and --config= forms.
    let config_text = config.display().to_string();
    let before = run_glue(&["-c", &config_text, "stats", "status", "--json"]);
    assert_success(&before, "status with leading -c");
    assert_eq!(parse_json(&before, "leading -c")["role"], "stats");
    let eq_arg = format!("--config={config_text}");
    let eq = run_glue(&[&eq_arg, "stats", "status", "--json"]);
    assert_success(&eq, "status with --config=");
    assert_eq!(parse_json(&eq, "--config=")["role"], "stats");
    let after = run_glue(&["stats", "status", "--config", &config_text, "--json"]);
    assert_success(&after, "status with trailing --config");
    assert_eq!(parse_json(&after, "trailing --config")["role"], "stats");

    // Synthetic raw snapshots -> ingest -> healthy status with counts.
    write_raw_snapshots(&state_dir, "ERICSSON", "SWEDEN");
    let output = run_with_config(&["stats", "ingest", "--json"], &config);
    assert_success(&output, "stats ingest JSON");
    let ingest = parse_json(&output, "stats ingest JSON");
    assert!(ingest["operation_id"].is_i64(), "{ingest}");
    assert_eq!(ingest["outcome"]["meetings"], 1);
    assert_eq!(ingest["outcome"]["persons"], 3);
    assert_eq!(ingest["outcome"]["orgs"], 1);
    assert_eq!(ingest["outcome"]["attendance"], 3);
    assert_eq!(ingest["outcome"]["unresolved"], 0);
    assert!(state_dir.join("3gpp.sqlite").is_file());
    assert!(state_dir.join("operations.db").is_file());

    let output = run_with_config(&["stats", "status", "--json"], &config);
    assert_success(&output, "healthy status JSON");
    let status = parse_json(&output, "healthy status JSON");
    assert_eq!(status["health"]["ok"], true, "{status}");
    assert_eq!(status["data"]["counts"]["meetings"], 1);
    assert_eq!(status["data"]["counts"]["persons"], 3);
    assert_eq!(status["data"]["counts"]["orgs"], 1);
    assert_eq!(status["data"]["counts"]["attendance"], 3);
    assert_eq!(status["data"]["counts"]["operations"], 1);
    assert_eq!(status["latest_run"], Value::Null);

    let human = run_with_config(&["stats", "status"], &config);
    assert_success(&human, "healthy status human");
    let text = stdout(&human);
    assert!(text.contains("health: ok"), "{text}");
    assert!(text.contains("meetings=1"), "{text}");
}

#[test]
fn stats_recipe_runs_from_json_and_file_params_and_reuses_runs() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());
    let state_dir = dir.path().join("state");
    ingest_raw(&config, &state_dir, "ERICSSON", "SWEDEN");

    let params = r#"{"dpi":40,"figsize":[4.0,3.0],"top":5}"#;
    let output = run_with_config(
        &[
            "stats",
            "recipe",
            "attendance.country_pie",
            "--params",
            params,
            "--created-at",
            "2026-03-01T00:00:00Z",
            "--json",
        ],
        &config,
    );
    assert_success(&output, "recipe JSON");
    let result = parse_json(&output, "recipe JSON");
    let run_id = result["outcome"]["run"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();
    assert_eq!(run_id.len(), 64);
    assert_eq!(result["outcome"]["run"]["recipe"], "attendance.country_pie");
    assert_eq!(result["outcome"]["run"]["status"], "succeeded");
    assert_eq!(result["outcome"]["reused"], false);
    let artifacts = result["outcome"]["artifacts"]
        .as_array()
        .expect("artifacts");
    assert_eq!(artifacts.len(), 2);
    let names: Vec<&str> = artifacts
        .iter()
        .map(|artifact| artifact["name"].as_str().expect("artifact name"))
        .collect();
    assert!(names.contains(&"country_shares.png"), "{names:?}");
    assert!(names.contains(&"country_shares.txt"), "{names:?}");

    // Repeating the same recipe + params reuses the immutable run; human
    // output prints the run id, status, reused flag and artifact count.
    let human = run_with_config(
        &[
            "stats",
            "recipe",
            "attendance.country_pie",
            "--params",
            params,
            "--created-at",
            "2026-03-02T00:00:00Z",
        ],
        &config,
    );
    assert_success(&human, "recipe human repeat");
    let text = stdout(&human);
    assert!(text.contains(&format!("run {run_id}")), "{text}");
    assert!(text.contains("status=succeeded"), "{text}");
    assert!(text.contains("reused=true"), "{text}");
    assert!(text.contains("artifacts=2"), "{text}");

    // Full recipe JSON in an @file is accepted too.
    let params_file = dir.path().join("roles-params.json");
    fs::write(
        &params_file,
        r#"{"recipe":"attendance.roles_pie","params":{"dpi":40,"figsize":[8.0,4.0],"top":3}}"#,
    )
    .expect("write params file");
    let at_file = format!("@{}", params_file.display());
    let output = run_with_config(
        &[
            "stats",
            "recipe",
            "attendance.roles_pie",
            "--params",
            &at_file,
            "--created-at",
            "2026-03-03T00:00:00Z",
            "--json",
        ],
        &config,
    );
    assert_success(&output, "recipe @file JSON");
    let roles = parse_json(&output, "recipe @file JSON");
    assert_eq!(roles["outcome"]["run"]["recipe"], "attendance.roles_pie");
    assert_ne!(roles["outcome"]["run"]["run_id"], run_id.as_str());
    assert!(roles["outcome"]["artifacts"]
        .as_array()
        .expect("artifacts")
        .iter()
        .any(|artifact| artifact["name"] == "role_shares.png"));

    let status = run_with_config(&["stats", "status", "--json"], &config);
    assert_success(&status, "status after recipes");
    let status = parse_json(&status, "status after recipes");
    assert_eq!(status["data"]["counts"]["runs"], 2);
    assert_eq!(
        status["latest_run"]["recipe"], "attendance.roles_pie",
        "{status}"
    );
}

#[test]
fn stats_recipe_rejects_invalid_recipe_json_and_missing_inputs() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());

    for args in [
        vec!["stats", "recipe", "bogus", "--params", "{}"],
        vec![
            "stats",
            "recipe",
            "attendance.country_pie",
            "--params",
            "{bad",
        ],
        vec!["stats", "recipe", "attendance.country_pie"],
        vec![
            "stats",
            "recipe",
            "attendance.country_pie",
            "--params",
            "@missing-file.json",
        ],
    ] {
        let output = run_with_config(&args, &config);
        assert_exit(&output, 2, &format!("invalid recipe args {args:?}"));
        assert!(stderr(&output).contains("error:"), "{}", stderr(&output));
    }

    // Valid recipe on a state without a canonical database is a runtime error.
    let output = run_with_config(
        &[
            "stats",
            "recipe",
            "attendance.country_pie",
            "--params",
            r#"{"dpi":40,"figsize":[4.0,3.0]}"#,
        ],
        &config,
    );
    assert_exit(&output, 1, "recipe missing database");
    let error = stderr(&output);
    assert!(error.contains("error:"), "{error}");
    assert!(error.contains("canonical Stats database"), "{error}");
}

#[test]
fn stats_alias_commands_map_options_and_report_missing_sa3_inputs() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());

    for args in [
        vec![
            "stats",
            "plot",
            "--only",
            "wi",
            "--dpi",
            "40",
            "--figsize",
            "5x3",
            "--no-data",
        ],
        vec![
            "stats",
            "animate",
            "--graph",
            "meetings",
            "--mode",
            "cumulative",
            "--sort",
            "name",
            "--scale",
            "frame",
            "--fps",
            "2",
            "--dry-run",
            "--no-data",
        ],
        vec![
            "stats",
            "single",
            "--meeting",
            "TDoc_List_Meeting_SA3#109.xlsx",
            "--dpi",
            "40",
        ],
        vec!["stats", "all", "--skip-countries"],
        vec![
            "stats",
            "countries",
            "--presence",
            "confirmed_f2f",
            "--basis",
            "owner",
            "--version",
            "1",
            "--weighted",
            "--start",
            "2024-01-01",
            "--end",
            "2024-12-31",
            "--grain",
            "quarter",
        ],
    ] {
        let output = run_with_config(&args, &config);
        assert_exit(&output, 1, &format!("alias missing workbooks {args:?}"));
        let error = stderr(&output);
        assert!(error.contains("error:"), "{error}");
        assert!(
            error.contains("SA3 meeting entries")
                || error.contains("SA3 workbooks")
                || error.contains("no TDoc_List_Meeting_SA3"),
            "{error}"
        );
    }

    let unsupported = run_with_config(&["stats", "countries", "--top", "5"], &config);
    assert_exit(&unsupported, 2, "countries --top");
    let error = stderr(&unsupported);
    assert!(error.contains("unsupported option"), "{error}");
    assert!(error.contains("--top"), "{error}");

    for args in [
        vec!["stats", "plot", "--variant", "bogus"],
        vec!["stats", "animate", "--graph", "bogus"],
        vec!["stats", "animate", "--graph", "meetings", "--unknown"],
        vec![
            "stats",
            "animate",
            "--graph",
            "meetings",
            "--fps",
            "2",
            "--frame-duration",
            "2",
        ],
        vec!["stats", "single"],
        vec!["stats", "all", "--top", "5"],
        vec!["stats", "countries", "--basis", "bogus"],
    ] {
        let output = run_with_config(&args, &config);
        assert_exit(&output, 2, &format!("invalid alias args {args:?}"));
        assert!(stderr(&output).contains("error:"), "{}", stderr(&output));
    }

    let help = run_glue(&["stats", "--help"]);
    assert_success(&help, "stats --help");
    assert!(stdout(&help).contains("glue stats status"));
    let alias_help = run_glue(&["stats", "plot", "--help"]);
    assert_success(&alias_help, "stats plot --help");
    assert!(stdout(&alias_help).contains("glue stats"));
}

#[test]
fn stats_run_no_fetch_ingests_and_executes_attendance_run() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());
    let state_dir = dir.path().join("state");
    write_raw_snapshots(&state_dir, "ERICSSON", "SWEDEN");

    let output = run_with_config(
        &[
            "stats",
            "run",
            "--no-fetch",
            "--created-at",
            "2026-03-01T00:00:00Z",
            "--json",
        ],
        &config,
    );
    assert_success(&output, "run --no-fetch JSON");
    let result = parse_json(&output, "run --no-fetch JSON");
    let run_id = result["outcome"]["run"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();
    assert_eq!(result["outcome"]["run"]["recipe"], "attendance.run");
    assert_eq!(result["outcome"]["run"]["status"], "succeeded");
    assert_eq!(result["outcome"]["reused"], false);
    let artifacts = result["outcome"]["artifacts"]
        .as_array()
        .expect("artifacts");
    assert_eq!(artifacts.len(), 4, "{artifacts:?}");
    assert_eq!(result["ingest"]["outcome"]["meetings"], 1);
    assert!(result.get("fetch_meetings").is_none());
    assert!(result.get("fetch_participants").is_none());

    let human = run_with_config(&["stats", "run", "--no-fetch"], &config);
    assert_success(&human, "run --no-fetch human");
    let text = stdout(&human);
    assert!(text.contains("ingested raw snapshots"), "{text}");
    assert!(text.contains(&format!("run {run_id}")), "{text}");
    assert!(text.contains("reused=true"), "{text}");
    assert!(text.contains("artifacts=4"), "{text}");

    // Fetch mode without credentials fails before any portal request.
    let missing = run_with_config(&["stats", "run"], &config);
    assert_exit(&missing, 1, "run fetch missing credentials");
    let error = stderr(&missing);
    assert!(error.contains("portal credentials"), "{error}");
}

#[test]
fn stats_resolve_export_and_apply_review_workflow() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());
    let state_dir = dir.path().join("state");
    ingest_raw(&config, &state_dir, "Brand New Unknown Startup", "Atlantis");

    let custom = run_with_config(
        &[
            "stats",
            "resolve",
            "export",
            "--out",
            "review-custom.csv",
            "--version",
            "1",
            "--min-attendance",
            "0",
            "--json",
        ],
        &config,
    );
    assert_success(&custom, "resolve export custom");
    let custom = parse_json(&custom, "resolve export custom");
    assert_eq!(custom["outcome"]["rows"], 1);
    assert_eq!(custom["outcome"]["version"], 1);
    assert_eq!(custom["outcome"]["min_attendance"], 0);
    let custom_path = PathBuf::from(custom["outcome"]["path"].as_str().expect("path"));
    assert_eq!(custom_path, state_dir.join("review-custom.csv"));
    assert!(custom_path.is_file());

    let exported = run_with_config(&["stats", "resolve", "export", "--json"], &config);
    assert_success(&exported, "resolve export default");
    let exported = parse_json(&exported, "resolve export default");
    assert_eq!(exported["outcome"]["rows"], 1);
    let review_path = PathBuf::from(exported["outcome"]["path"].as_str().expect("path"));
    assert_eq!(review_path, state_dir.join("resolution/review.csv"));
    let text = fs::read_to_string(&review_path).expect("read review CSV");
    assert!(text.starts_with("org_id,name,attendance,registration_country,country,note\r\n"));
    assert!(text.contains("Brand New Unknown Startup"), "{text}");

    let mut updated = String::new();
    for (index, line) in text.lines().enumerate() {
        if index == 0 {
            updated.push_str(line);
            updated.push_str("\r\n");
        } else if line.contains("Brand New Unknown Startup") {
            let prefix = line.strip_suffix(",,").expect("empty country/note");
            updated.push_str(prefix);
            updated.push_str(",SWEDEN,\r\n");
        } else {
            updated.push_str(line);
            updated.push_str("\r\n");
        }
    }
    fs::write(&review_path, updated).expect("write review decisions");

    let applied = run_with_config(&["stats", "resolve", "apply", "--json"], &config);
    assert_success(&applied, "resolve apply");
    let applied = parse_json(&applied, "resolve apply");
    assert_eq!(applied["outcome"]["decisions"], 1);
    assert_eq!(applied["outcome"]["version"], 1);
    let overrides_path =
        PathBuf::from(applied["outcome"]["overrides_path"].as_str().expect("path"));
    assert_eq!(overrides_path, state_dir.join("resolution/overrides.csv"));
    let overrides = fs::read_to_string(&overrides_path).expect("read overrides CSV");
    assert!(
        overrides.contains("Brand New Unknown Startup,SWEDEN,review"),
        "{overrides}"
    );

    let decisions = state_dir.join("decisions.csv");
    fs::write(
        &decisions,
        "org_id,name,attendance,registration_country,country,note\r\n",
    )
    .expect("write decisions file");
    let applied = run_with_config(
        &[
            "stats",
            "resolve",
            "apply",
            "--decisions",
            decisions.to_str().expect("utf8 path"),
            "--version",
            "1",
            "--json",
        ],
        &config,
    );
    assert_success(&applied, "resolve apply custom decisions");
    let applied = parse_json(&applied, "resolve apply custom decisions");
    assert_eq!(applied["outcome"]["decisions"], 0);
}

#[test]
fn stats_import_and_prune_manage_immutable_runs() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());

    let legacy_one = dir.path().join("legacy-one");
    fs::create_dir_all(&legacy_one).expect("legacy one dir");
    fs::write(legacy_one.join("chart.png"), b"legacy-png-1").expect("write chart");
    fs::write(
        legacy_one.join("chart.txt"),
        b"# chart_class: country_pie\n",
    )
    .expect("write sidecar");

    let output = run_with_config(
        &[
            "stats",
            "import",
            legacy_one.to_str().expect("utf8 path"),
            "--label",
            "legacy-fixture",
            "--created-at",
            "2026-05-01T00:00:00Z",
            "--json",
        ],
        &config,
    );
    assert_success(&output, "stats import JSON");
    let imported = parse_json(&output, "stats import JSON");
    let first_run_id = imported["outcome"]["run"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();
    assert_eq!(imported["outcome"]["run"]["status"], "imported");
    assert_eq!(imported["outcome"]["created"], true);
    assert_eq!(imported["outcome"]["source_label"], "legacy-fixture");
    assert_eq!(
        imported["outcome"]["artifacts"]
            .as_array()
            .expect("artifacts")
            .len(),
        2
    );

    let repeated = run_with_config(
        &[
            "stats",
            "import",
            legacy_one.to_str().expect("utf8 path"),
            "--label",
            "legacy-fixture",
            "--created-at",
            "2026-05-02T00:00:00Z",
            "--json",
        ],
        &config,
    );
    assert_success(&repeated, "stats import repeat");
    let repeated = parse_json(&repeated, "stats import repeat");
    assert_eq!(repeated["outcome"]["created"], false);
    assert_eq!(repeated["outcome"]["run"]["run_id"], first_run_id);

    let legacy_two = dir.path().join("legacy-two");
    fs::create_dir_all(&legacy_two).expect("legacy two dir");
    fs::write(legacy_two.join("other.png"), b"legacy-png-2").expect("write chart");
    let output = run_with_config(
        &[
            "stats",
            "import",
            legacy_two.to_str().expect("utf8 path"),
            "--label",
            "legacy-two",
            "--created-at",
            "2026-05-03T00:00:00Z",
            "--json",
        ],
        &config,
    );
    assert_success(&output, "stats import second");
    let second = parse_json(&output, "stats import second");
    let second_run_id = second["outcome"]["run"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();
    assert_ne!(second_run_id, first_run_id);

    let human_import = run_with_config(
        &[
            "stats",
            "import",
            legacy_two.to_str().expect("utf8 path"),
            "--label",
            "legacy-two",
        ],
        &config,
    );
    assert_success(&human_import, "stats import human");
    let text = stdout(&human_import);
    assert!(
        text.contains(&format!("imported run {second_run_id}")),
        "{text}"
    );
    assert!(text.contains("status=imported"), "{text}");
    assert!(text.contains("artifacts=1"), "{text}");

    let pruned = run_with_config(&["stats", "prune", "--keep", "1", "--json"], &config);
    assert_success(&pruned, "stats prune JSON");
    let pruned = parse_json(&pruned, "stats prune JSON");
    assert_eq!(pruned["outcome"]["keep_latest"], 1);
    assert_eq!(pruned["outcome"]["kept"].as_array().expect("kept").len(), 1);
    let removed = pruned["outcome"]["removed"].as_array().expect("removed");
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0]["run_id"], first_run_id);

    let human_prune = run_with_config(&["stats", "prune", "--keep", "1"], &config);
    assert_success(&human_prune, "stats prune human");
    let text = stdout(&human_prune);
    assert!(text.contains("pruned runs: removed=0 kept=1"), "{text}");

    let missing = run_with_config(&["stats", "import"], &config);
    assert_exit(&missing, 2, "stats import missing dir");
    let missing = run_with_config(&["stats", "prune"], &config);
    assert_exit(&missing, 2, "stats prune missing keep");
    let absent = run_with_config(&["stats", "import", "/definitely/not/here"], &config);
    assert_exit(&absent, 1, "stats import missing source");
    assert!(stderr(&absent).contains("error:"), "{}", stderr(&absent));
}

#[test]
fn stats_fetch_missing_credentials_fails_before_network() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());
    let state_dir = dir.path().join("state");

    let output = run_with_config(&["stats", "fetch", "meetings"], &config);
    assert_exit(&output, 1, "fetch meetings missing credentials");
    let error = stderr(&output);
    assert!(error.contains("error:"), "{error}");
    assert!(error.contains("portal credentials"), "{error}");
    assert!(
        !state_dir.exists(),
        "credentials must fail before opening state"
    );

    let output = run_with_config(&["stats", "fetch", "participants", "--all"], &config);
    assert_exit(&output, 1, "fetch participants missing credentials");
    assert!(
        stderr(&output).contains("portal credentials"),
        "{}",
        stderr(&output)
    );
    assert!(!state_dir.exists());

    let output = run_with_config(&["stats", "fetch", "meetings", "--user", "alice"], &config);
    assert_exit(&output, 1, "fetch meetings missing password");
    let error = stderr(&output);
    assert!(error.contains("GPPSTATS_PASSWORD"), "{error}");
    assert!(!state_dir.exists());

    let password = run_with_config(
        &["stats", "fetch", "meetings", "--password", "super-secret"],
        &config,
    );
    assert_exit(&password, 2, "fetch password flag");
    let error = stderr(&password);
    assert!(error.contains("unknown option `--password`"), "{error}");
    assert!(!error.contains("super-secret"), "{error}");
    assert!(!stdout(&password).contains("super-secret"));

    let inline_password = run_with_config(
        &["stats", "fetch", "meetings", "--password=super-secret"],
        &config,
    );
    assert_exit(&inline_password, 2, "fetch inline password flag");
    let error = stderr(&inline_password);
    assert!(error.contains("unknown option `--password`"), "{error}");
    assert!(!error.contains("super-secret"), "{error}");

    let missing_sub = run_with_config(&["stats", "fetch"], &config);
    assert_exit(&missing_sub, 2, "fetch missing subcommand");
    let missing_value = run_with_config(&["stats", "fetch", "meetings", "--start"], &config);
    assert_exit(&missing_value, 2, "fetch missing --start value");

    let help = run_glue(&["stats", "fetch", "--help"]);
    assert_success(&help, "stats fetch --help");
    assert!(stdout(&help).contains("glue stats"));
}

#[test]
fn stats_cli_reports_usage_config_and_role_errors() {
    let dir = tempdir().expect("tempdir");
    let config = write_stats_config(dir.path());

    let no_command = run_glue(&["stats"]);
    assert_exit(&no_command, 2, "stats without command");
    assert!(
        stderr(&no_command).contains("usage:"),
        "{}",
        stderr(&no_command)
    );

    let no_config = run_glue(&["stats", "status"]);
    assert_exit(&no_config, 2, "stats status without config");
    assert!(
        stderr(&no_config).contains("-c <config>"),
        "{}",
        stderr(&no_config)
    );

    let missing_config = dir.path().join("missing.toml");
    let output = run_with_config(&["stats", "status"], &missing_config);
    assert_exit(&output, 1, "stats missing config file");
    assert!(stderr(&output).contains("error:"), "{}", stderr(&output));

    let unknown = run_with_config(&["stats", "status", "--unknown"], &config);
    assert_exit(&unknown, 2, "stats status unknown option");
    assert!(
        stderr(&unknown).contains("unknown option"),
        "{}",
        stderr(&unknown)
    );

    let bad_time = run_with_config(
        &[
            "stats",
            "recipe",
            "attendance.country_pie",
            "--params",
            "{}",
            "--created-at",
            "not-a-time",
        ],
        &config,
    );
    assert_exit(&bad_time, 2, "invalid --created-at");
    assert!(
        stderr(&bad_time).contains("--created-at"),
        "{}",
        stderr(&bad_time)
    );

    // A valid non-Stats config is a runtime role mismatch, not a usage error.
    let token = dir.path().join("operator.token");
    fs::write(&token, "test-token\n").expect("write token");
    let hub_config = dir.path().join("hub.toml");
    fs::write(
        &hub_config,
        format!(
            "role = \"hub\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
            dir.path().join("hub-state").display(),
            dir.path().join("hub-public.sock").display(),
            dir.path().join("hub-internal.sock").display(),
            token.display()
        ),
    )
    .expect("write hub config");
    let mismatch = run_with_config(&["stats", "status"], &hub_config);
    assert_exit(&mismatch, 1, "stats with hub config");
    let error = stderr(&mismatch);
    assert!(error.contains("expected `stats`"), "{error}");
}
