//! Offline process-level tests for `glue specs catalog ...`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use glue_core::lock::ResourceLock;
use glue_specs::{SPECS_CATALOG_RESOURCE, SPECS_DOWNLOAD_RESOURCE};
use serde_json::{json, Value};
use tempfile::TempDir;

const OPERATOR_TOKEN: &str = "glue-specs-cli-test-operator-token";

const ISOLATED_ENV_KEYS: [&str; 8] = [
    "SPEC_BUTLER_STATIC",
    "SPEC_BUTLER_CATALOG",
    "SPEC_BUTLER_SCAN_INTERVAL",
    "SPEC_BUTLER_NO_WATCHER",
    "SPEC_DOWNLOADER",
    "SPEC_BUTLER_RELEASES",
    "SPEC_BUTLER_FETCH_TIMEOUT",
    "SPEC_BUTLER_LOG_LEVEL",
];

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    config: PathBuf,
    archive_dir: PathBuf,
    catalog_path: PathBuf,
    state_dir: PathBuf,
}

fn write_archive(archive_dir: &Path) {
    fs::create_dir_all(archive_dir).expect("create archive dir");
    fs::write(archive_dir.join("33128-g30.pdf"), b"%PDF-1.4 33128\n")
        .expect("write archive fixture");
    fs::write(archive_dir.join("33511-k00.pdf"), b"%PDF-1.4 33511\n")
        .expect("write archive fixture");
}

fn write_catalog(catalog_path: &Path, include_511: bool) {
    let mut specs = json!({
        "33.128": {
            "type": "TS",
            "number": "33.128",
            "title": "Security of the 5G core network"
        }
    });
    if include_511 {
        specs["33.511"] = json!({
            "type": "TS",
            "number": "33.511",
            "title": "Security assurance specification for the NG-RAN"
        });
    }
    let catalog = json!({
        "generated_at": "2026-01-01T00:00:00+00:00",
        "source": "test",
        "series": ["33"],
        "specs": specs
    });
    fs::write(
        catalog_path,
        serde_json::to_vec_pretty(&catalog).expect("serialize catalog"),
    )
    .expect("write catalog fixture");
}

fn fixture(include_511: bool) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let state_dir = root.join("state");
    let archive_dir = root.join("archive");
    let catalog_path = root.join("catalog.json");
    write_archive(&archive_dir);
    write_catalog(&catalog_path, include_511);
    let secret_path = root.join("operator.token");
    fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
    let config = root.join("specs.toml");
    let toml = format!(
        r#"role = "specs"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[specs]
archive_dir = "{}"
catalog_path = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state_dir.display(),
        root.join("run/public.sock").display(),
        root.join("run/internal.sock").display(),
        archive_dir.display(),
        catalog_path.display(),
        secret_path.display()
    );
    fs::write(&config, toml).expect("write specs config");
    Fixture {
        _dir: dir,
        root,
        config,
        archive_dir,
        catalog_path,
        state_dir,
    }
}

fn run_glue(args: &[&str]) -> Output {
    run_glue_with_env(args, &[])
}

fn run_glue_with_env(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(glue());
    command.args(args);
    for key in ISOLATED_ENV_KEYS {
        command.env_remove(key);
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run glue")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn catalog_check_reports_missing_and_success_without_rewriting_catalog() {
    let fx = fixture(false);
    let before = fs::read_to_string(&fx.catalog_path).expect("read catalog before");
    let config = fx.config.display().to_string();
    let archive = fx.archive_dir.display().to_string();

    let output = run_glue(&[
        "specs", "catalog", "--check", "--static", &archive, "-c", &config,
    ]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("missing catalog titles: 33.511"),
        "output: {combined}"
    );
    assert!(
        !stderr(&output).contains("usage:"),
        "unexpected usage dump: {}",
        stderr(&output)
    );
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog after"),
        before
    );

    // Leading and inline config/static forms are accepted.
    let output = run_glue(&[
        "-c",
        &config,
        "specs",
        "catalog",
        "--check",
        &format!("--static={archive}"),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(format!("{}{}", stdout(&output), stderr(&output))
        .contains("missing catalog titles: 33.511"));
    let output = run_glue(&[
        "specs",
        "catalog",
        "--check",
        &format!("--config={config}"),
        "--static",
        &archive,
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog after"),
        before
    );

    // JSON summary for a failing check has stable fields and exit code 1.
    let output = run_glue(&[
        "specs", "catalog", "--check", "--json", "--static", &archive, "-c", &config,
    ]);
    assert_eq!(output.status.code(), Some(1));
    let summary: Value = serde_json::from_str(stdout(&output).trim()).expect("valid JSON summary");
    assert_eq!(summary["exit_code"], 1);
    assert_eq!(summary["check_missing"], json!(["33.511"]));
    assert_eq!(summary["wrote_catalog"], false);
    assert_eq!(summary["catalog_count"], 1);
    assert_eq!(summary["catalog_generated_at"], "2026-01-01T00:00:00+00:00");
    assert_eq!(summary["fetched_series"], json!([]));
    assert_eq!(summary["failed_series"], json!([]));
    assert_eq!(summary["warnings"], json!([]));
    assert_eq!(summary["missing_requested"], json!([]));
    assert!(summary["error"].is_null());
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog after"),
        before
    );

    // Complete catalog: default static dir from settings and explicit --static
    // both pass with exit code 0 and leave the catalog untouched.
    let complete = fixture(true);
    let before_complete = fs::read_to_string(&complete.catalog_path).expect("read catalog before");
    let complete_config = complete.config.display().to_string();
    let complete_archive = complete.archive_dir.display().to_string();
    let output = run_glue(&["specs", "catalog", "--check", "-c", &complete_config]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains(&format!(
            "all documents in {} have a catalog title",
            complete_archive
        )),
        "stdout: {}",
        stdout(&output)
    );
    let output = run_glue(&[
        "specs",
        "catalog",
        "--check",
        "--static",
        &complete_archive,
        "--json",
        "-c",
        &complete_config,
    ]);
    assert_eq!(output.status.code(), Some(0));
    let summary: Value = serde_json::from_str(stdout(&output).trim()).expect("valid JSON summary");
    assert_eq!(summary["exit_code"], 0);
    assert_eq!(summary["check_missing"], json!([]));
    assert_eq!(summary["wrote_catalog"], false);
    assert_eq!(summary["catalog_count"], 2);
    assert_eq!(summary["catalog_generated_at"], "2026-01-01T00:00:00+00:00");
    assert_eq!(
        fs::read_to_string(&complete.catalog_path).expect("read catalog after"),
        before_complete
    );
}

#[test]
fn catalog_output_override_reads_the_selected_catalog() {
    let fx = fixture(false);
    let custom_catalog = fx.root.join("custom-catalog.json");
    write_catalog(&custom_catalog, true);
    let before_existing = fs::read_to_string(&fx.catalog_path).expect("read default catalog");
    let output = run_glue(&[
        "specs",
        "catalog",
        "--check",
        "--static",
        &fx.archive_dir.display().to_string(),
        "--output",
        &custom_catalog.display().to_string(),
        "-c",
        &fx.config.display().to_string(),
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    assert!(stdout(&output).contains("have a catalog title"));
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read default catalog"),
        before_existing
    );
}

#[test]
fn catalog_cli_rejects_invalid_selection_usage_errors_and_wrong_role_without_network() {
    let fx = fixture(false);
    let before = fs::read_to_string(&fx.catalog_path).expect("read catalog before");
    let config = fx.config.display().to_string();
    let archive = fx.archive_dir.display().to_string();

    // Invalid selector: exit code 2, error line, no usage dump, no state written.
    let output = run_glue(&[
        "specs", "catalog", "--series", "3x", "--check", "--static", &archive, "-c", &config,
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("error: invalid series"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("usage:"), "{}", stderr(&output));
    assert!(
        !fx.state_dir.exists(),
        "invalid selection must not create state"
    );
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog after"),
        before
    );

    // JSON mode still emits the summary object for selector validation errors.
    let output = run_glue(&[
        "specs", "catalog", "--series", "3x", "--json", "-c", &config,
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("error: invalid series"));
    assert!(!stderr(&output).contains("usage:"));
    let summary: Value = serde_json::from_str(stdout(&output).trim()).expect("valid JSON summary");
    assert_eq!(summary["exit_code"], 2);
    assert!(summary["error"]
        .as_str()
        .is_some_and(|message| message.contains("invalid series")));
    assert_eq!(summary["check_missing"], json!([]));
    assert_eq!(summary["catalog_count"], 0);
    assert_eq!(summary["catalog_generated_at"], Value::Null);

    // Missing config, unknown/duplicate/conflicting flags, bad timeout: usage
    // errors exit 2 with the usage block and never touch state.
    for args in [
        vec!["specs", "catalog", "--check"],
        vec!["specs", "catalog", "--check", "--unknown", "-c", &config],
        vec![
            "specs", "catalog", "--series", "33", "--series", "36", "-c", &config,
        ],
        vec![
            "specs",
            "catalog",
            "--all-series",
            "--series",
            "33",
            "-c",
            &config,
        ],
        vec!["specs", "catalog", "--timeout", "0", "-c", &config],
        vec!["specs", "catalog", "extra", "-c", &config],
    ] {
        let output = run_glue(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains("usage:"), "{args:?}");
    }

    // Wrong role config: runtime error exit 1.
    let hub_secret = fx.root.join("hub.token");
    fs::write(&hub_secret, format!("{OPERATOR_TOKEN}\n")).expect("write hub token");
    let hub_config = fx.root.join("hub.toml");
    fs::write(
        &hub_config,
        format!(
            r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
            fx.root.join("hub-state").display(),
            fx.root.join("hub-run/public.sock").display(),
            fx.root.join("hub-run/internal.sock").display(),
            hub_secret.display()
        ),
    )
    .expect("write hub config");
    let output = run_glue(&[
        "specs",
        "catalog",
        "--check",
        "-c",
        &hub_config.display().to_string(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("expected `specs`"),
        "stderr: {}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("usage:"));
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog after"),
        before
    );
}

#[test]
fn catalog_check_reports_busy_and_malformed_catalog_as_runtime_errors() {
    let fx = fixture(false);
    let config = fx.config.display().to_string();
    let archive = fx.archive_dir.display().to_string();
    let before = fs::read_to_string(&fx.catalog_path).expect("read catalog before");

    let held = ResourceLock::acquire(fx.state_dir.join("locks"), SPECS_CATALOG_RESOURCE)
        .expect("acquire catalog lock");
    let output = run_glue(&[
        "specs", "catalog", "--check", "--static", &archive, "-c", &config,
    ]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    let error_text = stderr(&output);
    assert!(
        error_text.contains("busy") && error_text.contains("already running"),
        "stderr: {error_text}"
    );
    assert!(!error_text.contains("usage:"));
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog during busy"),
        before
    );
    drop(held);

    fs::write(&fx.catalog_path, "{not valid catalog json").expect("write malformed catalog");
    let malformed = fs::read_to_string(&fx.catalog_path).expect("read malformed catalog");
    let output = run_glue(&[
        "specs", "catalog", "--check", "--static", &archive, "-c", &config,
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("failed to load title catalog"),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read malformed catalog after"),
        malformed
    );
}

const OFFLINE_DOWNLOADER: (&str, &str) = ("SPEC_DOWNLOADER", "http://127.0.0.1:9/unused");

fn operation_params(summary: &Value) -> Value {
    let raw = summary["operation"]["params_json"]
        .as_str()
        .expect("operation params_json");
    serde_json::from_str(raw).expect("params JSON")
}

#[test]
fn fetch_and_sync_cli_dry_run_are_offline_and_apply_flags() {
    let fx = fixture(false);
    let config = fx.config.display().to_string();
    let archive_before: Vec<(String, Vec<u8>)> = fs::read_dir(&fx.archive_dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();

    // Sync auto-discovers the fixture archive and succeeds offline in dry-run.
    let output = run_glue_with_env(
        &["specs", "sync", "--dry-run", "--json", "-c", &config],
        &[OFFLINE_DOWNLOADER],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    let summary: Value = serde_json::from_str(stdout(&output).trim()).expect("JSON summary");
    assert_eq!(summary["operation"]["kind"], "specs.sync");
    assert_eq!(summary["operation"]["status"], "succeeded");
    assert!(summary["status"].is_object());
    assert_eq!(summary["status"]["status"], "idle");
    let params = operation_params(&summary);
    assert_eq!(params["documents"], json!(["33.128", "33.511"]));
    assert_eq!(params["purge"], true);
    assert_eq!(params["prefer_pdf"], false);
    assert_eq!(params["force"], false);
    assert_eq!(params["dry_run"], true);
    assert!(summary["operation"]["result"]
        .as_str()
        .is_some_and(|result| result.contains("sync")));
    assert_eq!(
        stderr(&output).trim(),
        "",
        "dry run must not emit errors: {}",
        stderr(&output)
    );
    assert_eq!(
        fs::read_dir(&fx.archive_dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .collect::<Vec<_>>(),
        archive_before
    );

    // Explicit documents, flag overrides and releases with leading config form.
    let output = run_glue_with_env(
        &[
            "-c",
            &config,
            "specs",
            "sync",
            "--documents",
            "33.511,33.128",
            "--releases",
            "H,k,h",
            "--no-purge",
            "--prefer-pdf",
            "--force",
            "--dry-run",
            "--json",
        ],
        &[OFFLINE_DOWNLOADER],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    let summary: Value = serde_json::from_str(stdout(&output).trim()).expect("JSON summary");
    let params = operation_params(&summary);
    assert_eq!(params["documents"], json!(["33.128", "33.511"]));
    assert_eq!(params["purge"], false);
    assert_eq!(params["prefer_pdf"], true);
    assert_eq!(params["force"], true);
    assert_eq!(params["dry_run"], true);

    // Fetch dry-run with explicit documents and default flags.
    let output = run_glue_with_env(
        &[
            "specs",
            "fetch",
            "--documents",
            "33.328,33.116",
            "--dry-run",
            "--json",
            "--config",
            &config,
        ],
        &[OFFLINE_DOWNLOADER],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    let summary: Value = serde_json::from_str(stdout(&output).trim()).expect("JSON summary");
    assert_eq!(summary["operation"]["kind"], "specs.fetch");
    assert_eq!(summary["operation"]["status"], "succeeded");
    assert_eq!(summary["status"]["status"], "ok");
    assert_eq!(summary["status"]["documents"], json!(["33.116", "33.328"]));
    let params = operation_params(&summary);
    assert_eq!(params["documents"], json!(["33.116", "33.328"]));
    assert_eq!(params["purge"], true);
    assert_eq!(params["prefer_pdf"], false);
    assert_eq!(params["force"], false);
    assert_eq!(params["dry_run"], true);

    // Human output for sync shows the dry-run plan including the release filter.
    let output = run_glue_with_env(
        &[
            "specs",
            "sync",
            "--documents",
            "33.117",
            "--releases",
            "h",
            "--dry-run",
            "-c",
            &config,
        ],
        &[OFFLINE_DOWNLOADER],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("Dry run: tracking 1 document(s) (h)"),
        "stdout: {}",
        stdout(&output)
    );
    assert!(stdout(&output).contains("33.117"));
    assert!(!stderr(&output).contains("usage:"));
}

#[test]
fn fetch_and_sync_cli_errors_and_busy_exit_codes() {
    let fx = fixture(false);
    let config = fx.config.display().to_string();

    // Missing downloader: runtime error exit 1 and no state created.
    let output = run_glue(&["specs", "sync", "--dry-run", "-c", &config]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("no downloader configured (set SPEC_DOWNLOADER)"),
        "stderr: {}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("usage:"));
    assert!(!fx.state_dir.exists());

    // Invalid explicit documents: exit 2 with an error line, no usage dump.
    for args in [
        vec!["specs", "fetch", "--documents", "33.328; rm", "-c", &config],
        vec!["specs", "sync", "--documents", "33.328; rm", "-c", &config],
    ] {
        let output = run_glue_with_env(&args, &[OFFLINE_DOWNLOADER]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            stderr(&output).contains("invalid document number(s)"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(!stderr(&output).contains("usage:"), "{args:?}");
        assert!(!fx.state_dir.exists(), "{args:?}");
    }

    // Missing config / missing fetch documents / flag conflicts are usage
    // errors (exit 2 with usage block).
    for args in [
        vec!["specs", "fetch", "--documents", "33.328"],
        vec!["specs", "sync"],
        vec!["specs", "fetch", "-c", &config],
        vec!["specs", "sync", "--purge", "--no-purge", "-c", &config],
        vec!["specs", "sync", "--releases", "rel17", "-c", &config],
        vec!["specs", "sync", "--unknown", "-c", &config],
    ] {
        let output = run_glue_with_env(&args, &[OFFLINE_DOWNLOADER]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains("usage:"), "{args:?}");
    }

    // Wrong role config: runtime error exit 1.
    let hub_secret = fx.root.join("hub.token");
    fs::write(&hub_secret, format!("{OPERATOR_TOKEN}\n")).expect("write hub token");
    let hub_config = fx.root.join("hub.toml");
    fs::write(
        &hub_config,
        format!(
            r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
            fx.root.join("hub-state").display(),
            fx.root.join("hub-run/public.sock").display(),
            fx.root.join("hub-run/internal.sock").display(),
            hub_secret.display()
        ),
    )
    .expect("write hub config");
    let output = run_glue_with_env(
        &[
            "specs",
            "sync",
            "--dry-run",
            "-c",
            &hub_config.display().to_string(),
        ],
        &[OFFLINE_DOWNLOADER],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("expected `specs`"),
        "stderr: {}",
        stderr(&output)
    );

    // Held downloader lock: busy runtime error exit 1 without creating work.
    let held = ResourceLock::acquire(fx.state_dir.join("locks"), SPECS_DOWNLOAD_RESOURCE)
        .expect("acquire download lock");
    let output = run_glue_with_env(
        &["specs", "sync", "--dry-run", "-c", &config],
        &[OFFLINE_DOWNLOADER],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout={}\nstderr={}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("already running"),
        "stderr: {}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("usage:"));
    drop(held);
}
