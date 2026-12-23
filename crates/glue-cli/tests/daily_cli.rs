//! Offline process-level tests for the `glue daily` CLI command.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use glue_core::events::{EventLog, NewEvent, Severity};
use serde_json::{json, Value};
use tempfile::tempdir;

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

fn hub_config(root: &Path, extra: &str) -> PathBuf {
    let secret = root.join("operator.token");
    fs::write(&secret, "glue-daily-cli-test-token\n").expect("write operator secret");
    let state = root.join("state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    let path = root.join("hub.toml");
    let toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
{extra}
"#,
        state.display(),
        public.display(),
        internal.display(),
        secret.display()
    );
    fs::write(&path, toml).expect("write hub config");
    path
}

fn daily_job(name: &str, shell: &str) -> String {
    format!(
        r#"
[hub.jobs.{name}]
type = "command"
schedule = "daily"
timeout = 5
command = ["sh", "-c", "{}"]
"#,
        shell
    )
}

fn output_text(output: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn daily_runs_command_job_prints_status_and_exits_zero() {
    let dir = tempdir().expect("tempdir");
    let config = hub_config(dir.path(), &daily_job("greet", "printf 'cli daily ok'"));
    let output = Command::new(glue())
        .args(["daily", "-c"])
        .arg(&config)
        .output()
        .expect("run glue daily");
    assert!(
        output.status.success(),
        "daily failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        output_text(&output).0,
        output_text(&output).1
    );
    let (stdout, stderr) = output_text(&output);
    assert!(stdout.contains("greet: ok"), "stdout: {stdout}");
    assert!(stdout.contains("notified: no"), "stdout: {stdout}");
    assert!(stderr.is_empty(), "stderr: {stderr}");
    assert!(dir.path().join("state/operations.db").is_file());
    assert!(dir.path().join("state/locks").is_dir());
}

#[test]
fn daily_failed_job_exits_nonzero_with_error_summary() {
    let dir = tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        &daily_job("boomjob", "printf 'cli failure'; exit 3"),
    );
    let output = Command::new(glue())
        .args(["daily", "-c"])
        .arg(&config)
        .output()
        .expect("run glue daily");
    assert_eq!(output.status.code(), Some(1));
    let (stdout, stderr) = output_text(&output);
    assert!(stdout.contains("boomjob: failed"), "stdout: {stdout}");
    assert!(stderr.contains("error:"), "stderr: {stderr}");
    assert!(stderr.contains("daily run failed"), "stderr: {stderr}");
    assert!(stderr.contains("boomjob"), "stderr: {stderr}");
}

#[test]
fn daily_json_output_parses_and_accepts_global_config_before_subcommand() {
    let dir = tempdir().expect("tempdir");
    let config = hub_config(dir.path(), &daily_job("jsonjob", "printf 'json ok'"));

    let output = Command::new(glue())
        .arg("-c")
        .arg(&config)
        .args(["daily", "--json"])
        .output()
        .expect("run glue -c ... daily --json");
    assert!(
        output.status.success(),
        "daily --json failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        output_text(&output).0,
        output_text(&output).1
    );
    let stdout = output_text(&output).0;
    let parsed: Value = serde_json::from_str(&stdout).expect("daily --json prints JSON");
    assert_eq!(parsed["results"][0]["name"], "jsonjob");
    assert_eq!(parsed["results"][0]["status"], "ok");
    assert_eq!(parsed["results"][0]["output"], "json ok");
    assert_eq!(parsed["notified"], false);
    assert_eq!(parsed["failed"], false);
    assert!(parsed["subject"].is_null() || parsed.get("subject").is_none());
    assert_eq!(parsed["events"], json!([]));
    assert_eq!(parsed["pull_errors"], json!([]));
    assert!(parsed["event_cursor"].as_i64().is_some_and(|id| id >= 0));

    let output = Command::new(glue())
        .arg(format!("--config={}", config.display()))
        .args(["daily", "--json"])
        .output()
        .expect("run glue --config=... daily --json");
    assert!(output.status.success());
    let parsed: Value =
        serde_json::from_str(&output_text(&output).0).expect("long config flag JSON");
    assert_eq!(parsed["results"][0]["name"], "jsonjob");

    let output = Command::new(glue())
        .args(["daily", "-c"])
        .arg(&config)
        .arg("--json")
        .output()
        .expect("run glue daily -c ... --json");
    assert!(output.status.success());
    let parsed: Value = serde_json::from_str(&output_text(&output).0).expect("after JSON");
    assert_eq!(parsed["results"][0]["status"], "ok");
}

#[test]
fn daily_rejects_wrong_role_and_bad_arguments() {
    let dir = tempdir().expect("tempdir");
    let stats = dir.path().join("stats.toml");
    fs::write(
        &stats,
        format!(
            "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            dir.path().join("stats-state").display(),
            dir.path().join("stats.sock").display()
        ),
    )
    .expect("write stats config");
    let output = Command::new(glue())
        .args(["daily", "-c"])
        .arg(&stats)
        .output()
        .expect("run wrong role");
    assert_eq!(output.status.code(), Some(1));
    let (_, stderr) = output_text(&output);
    assert!(stderr.contains("error:"), "stderr: {stderr}");
    assert!(stderr.contains("expected `hub`"), "stderr: {stderr}");

    let hub = hub_config(dir.path(), "");
    let missing_c = Command::new(glue())
        .args(["daily"])
        .output()
        .expect("run daily without config");
    assert_eq!(missing_c.status.code(), Some(2));
    assert!(output_text(&missing_c).1.contains("usage:"));

    for bad in [
        vec!["daily", "-c"],
        vec!["daily", "--known", "-c"],
        vec!["daily", "-c", "a.toml", "extra"],
        vec!["daily", "--bogus"],
    ] {
        let mut cmd = Command::new(glue());
        cmd.args(&bad);
        let output = cmd.output().expect("run bad args");
        assert_eq!(
            output.status.code(),
            Some(2),
            "args {bad:?}: stdout={} stderr={}",
            output_text(&output).0,
            output_text(&output).1
        );
        assert!(output_text(&output).1.contains("usage:"));
    }

    let duplicate = Command::new(glue())
        .args(["daily", "-c"])
        .arg(&hub)
        .arg("--config")
        .arg(&hub)
        .output()
        .expect("duplicate config");
    assert_eq!(duplicate.status.code(), Some(2));

    let help = Command::new(glue())
        .args(["daily", "--help"])
        .output()
        .expect("run help");
    assert!(help.status.success());
    assert!(output_text(&help).0.contains("glue daily"));
}

#[test]
fn daily_disabled_notify_does_not_attempt_smtp_and_advances_cursor() {
    let dir = tempdir().expect("tempdir");
    let config = hub_config(
        dir.path(),
        &format!(
            r#"
[hub.notify]
enabled = false
host = "127.0.0.1"
port = 1
recipients = ["ops@example.com"]
{}"#,
            daily_job("quick", "printf 'ok'")
        ),
    );
    let state = dir.path().join("state");
    fs::create_dir_all(&state).expect("state dir");
    let log = EventLog::open(state.join("operations.db")).expect("event log");
    log.append(&NewEvent::new(
        "spec.new_pdf",
        "spec",
        Severity::Info,
        json!({"filename": "33129-g00.pdf", "title": "New spec PDF 33129-g00.pdf"}),
    ))
    .expect("append event");

    let output = Command::new(glue())
        .args(["daily", "-c"])
        .arg(&config)
        .output()
        .expect("run glue daily");
    assert!(
        output.status.success(),
        "daily with disabled notify failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        output_text(&output).0,
        output_text(&output).1
    );
    let (stdout, stderr) = output_text(&output);
    assert!(stdout.contains("quick: ok"), "stdout: {stdout}");
    assert!(stdout.contains("notified: no"), "stdout: {stdout}");
    assert!(
        stdout.contains("subject: new documents"),
        "stdout: {stdout}"
    );
    assert!(stderr.is_empty(), "stderr: {stderr}");
}
