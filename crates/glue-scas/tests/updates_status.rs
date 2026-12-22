#[path = "support/fixture.rs"]
mod fixture;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use glue_core::config::Config;
use glue_scas::{
    read_update_log, scas_health, scas_manifest, status_snapshot, update_log_lines, ScasCounts,
    ScasManifest, ScasPaths, DEFAULT_UPDATE_LOG_LINES,
};
use serde_json::json;
use tempfile::tempdir;

fn scas_config(extra: &str) -> Config {
    let toml = format!(
        r#"role = "scas"
state_dir = "/var/lib/glue/scas"
public_listener = "unix:/run/glue/scas/public.sock"
internal_listener = "/run/glue/scas/internal.sock"

[auth]
operator_credential = {{ env = "GLUE_OPERATOR_TOKEN" }}
{extra}
"#
    );
    Config::from_toml_str(&toml).expect("valid SCAS config")
}

#[test]
fn updates_default_limit_returns_latest_100_newest_first() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("update.log");
    let contents = (1..=150)
        .map(|line| format!("line-{line:03}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&path, contents).unwrap();

    assert_eq!(DEFAULT_UPDATE_LOG_LINES, 100);
    let lines = update_log_lines(&path);
    assert_eq!(lines.len(), 100);
    assert_eq!(lines.first().unwrap(), "line-150");
    assert_eq!(lines.last().unwrap(), "line-051");

    assert_eq!(
        read_update_log(&path, 3),
        vec!["line-150", "line-149", "line-148"]
    );
    assert!(read_update_log(&path, 0).is_empty());
    let all = read_update_log(&path, 1_000);
    assert_eq!(all.len(), 150);
    assert_eq!(all.first().unwrap(), "line-150");
    assert_eq!(all.last().unwrap(), "line-001");
}

#[test]
fn updates_handle_empty_missing_and_directory_paths() {
    let dir = tempdir().unwrap();

    let empty = dir.path().join("empty.log");
    fs::write(&empty, "").unwrap();
    assert!(update_log_lines(&empty).is_empty());

    assert!(update_log_lines(dir.path().join("missing.log")).is_empty());
    assert!(update_log_lines(dir.path()).is_empty());
}

#[test]
fn updates_strip_line_endings_and_handle_crlf_and_cr() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("update.log");

    fs::write(&path, "first\nsecond\n").unwrap();
    assert_eq!(update_log_lines(&path), vec!["second", "first"]);

    fs::write(&path, "first\r\nsecond\r\n").unwrap();
    assert_eq!(update_log_lines(&path), vec!["second", "first"]);

    fs::write(&path, "first\rsecond\r").unwrap();
    assert_eq!(update_log_lines(&path), vec!["second", "first"]);

    fs::write(&path, "first\nlast").unwrap();
    assert_eq!(update_log_lines(&path), vec!["last", "first"]);

    // A blank interior/final line is preserved like Python `splitlines()`.
    fs::write(&path, "first\n\n").unwrap();
    assert_eq!(update_log_lines(&path), vec!["", "first"]);
}

#[test]
fn updates_preserve_raw_lines_without_escaping() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("update.log");
    fs::write(&path, "<script>alert('log')</script>\nsecond line\n").unwrap();

    assert_eq!(
        update_log_lines(&path),
        vec!["second line", "<script>alert('log')</script>"]
    );
}

#[test]
fn scas_paths_canonical_defaults() {
    let config = scas_config("");
    let paths = ScasPaths::from_config(&config);

    assert_eq!(paths.state_dir, PathBuf::from("/var/lib/glue/scas"));
    assert_eq!(
        paths.database_path,
        PathBuf::from("/var/lib/glue/scas/scas.db")
    );
    assert_eq!(
        paths.update_log_path,
        PathBuf::from("/var/lib/glue/scas/update.log")
    );
    assert_eq!(
        paths.archive_dir,
        PathBuf::from("/var/lib/glue/scas/archive")
    );
    assert_eq!(
        paths.reports_dir,
        PathBuf::from("/var/lib/glue/scas/reports")
    );
}

#[test]
fn scas_paths_apply_toml_overrides() {
    let config = scas_config(
        r#"
[scas]
archive_dir = "/srv/scas/archive"
database_path = "/srv/scas/custom.db"
reports_dir = "/srv/scas/reports-out"
"#,
    );
    let paths = ScasPaths::from_config(&config);

    assert_eq!(paths.state_dir, PathBuf::from("/var/lib/glue/scas"));
    assert_eq!(paths.database_path, PathBuf::from("/srv/scas/custom.db"));
    assert_eq!(paths.archive_dir, PathBuf::from("/srv/scas/archive"));
    assert_eq!(paths.reports_dir, PathBuf::from("/srv/scas/reports-out"));
    assert_eq!(
        paths.update_log_path,
        PathBuf::from("/var/lib/glue/scas/update.log")
    );
}

#[test]
fn scas_paths_env_fallbacks_and_precedence() {
    let config = scas_config("");
    let env = BTreeMap::from([
        ("SCAS_DB".to_owned(), "/env/scas.db".to_owned()),
        ("SCAS_UPDATE_LOG".to_owned(), "/env/update.log".to_owned()),
    ]);
    let from_env = ScasPaths::from_config_and_env(&config, &env);
    assert_eq!(from_env.database_path, PathBuf::from("/env/scas.db"));
    assert_eq!(from_env.update_log_path, PathBuf::from("/env/update.log"));
    assert_eq!(
        from_env.archive_dir,
        PathBuf::from("/var/lib/glue/scas/archive")
    );
    assert_eq!(
        from_env.reports_dir,
        PathBuf::from("/var/lib/glue/scas/reports")
    );

    // Explicit TOML wins over the environment for database_path; update_log
    // has no TOML field so the environment still wins over its default.
    let config = scas_config(
        r#"
[scas]
database_path = "/srv/scas/custom.db"
archive_dir = "/srv/scas/archive"
"#,
    );
    let paths = ScasPaths::from_config_and_env(&config, &env);
    assert_eq!(paths.database_path, PathBuf::from("/srv/scas/custom.db"));
    assert_eq!(paths.update_log_path, PathBuf::from("/env/update.log"));
    assert_eq!(paths.archive_dir, PathBuf::from("/srv/scas/archive"));
}

#[test]
fn scas_paths_ignore_empty_env_and_keep_relative_values_verbatim() {
    let config = scas_config("");
    let empty_env = BTreeMap::from([
        ("SCAS_DB".to_owned(), String::new()),
        ("SCAS_UPDATE_LOG".to_owned(), "   ".to_owned()),
    ]);
    let defaults = ScasPaths::from_config_and_env(&config, &empty_env);
    assert_eq!(
        defaults.database_path,
        PathBuf::from("/var/lib/glue/scas/scas.db")
    );
    assert_eq!(
        defaults.update_log_path,
        PathBuf::from("/var/lib/glue/scas/update.log")
    );

    let relative_env = BTreeMap::from([
        ("SCAS_DB".to_owned(), "relative/scas.db".to_owned()),
        ("SCAS_UPDATE_LOG".to_owned(), "logs/update.log".to_owned()),
    ]);
    let relative = ScasPaths::from_config_and_env(&config, &relative_env);
    assert_eq!(relative.database_path, PathBuf::from("relative/scas.db"));
    assert_eq!(relative.update_log_path, PathBuf::from("logs/update.log"));
}

#[test]
fn manifest_and_health_for_full_fixture() {
    let dir = tempdir().unwrap();
    let db_path = fixture::build_full_db(dir.path());
    let log_path = fixture::write_update_log(dir.path());
    let snapshot = status_snapshot(&db_path, &log_path);
    assert!(snapshot.health_ok);

    let manifest = scas_manifest(&snapshot);
    assert_eq!(manifest.name, "SCAS Browser");
    assert_eq!(manifest.role, "scas");
    assert_eq!(manifest.version, env!("CARGO_PKG_VERSION"));
    assert!(manifest.health.ok);
    assert!(!manifest.health.detail.is_empty());
    assert_eq!(manifest.health.detail, snapshot.health_detail);
    assert_eq!(manifest.data.updated_at, snapshot.updated_at);
    assert!(manifest.data.updated_at.is_some());
    assert_eq!(manifest.data.counts, snapshot.counts);
    assert_eq!(
        manifest.data.counts,
        ScasCounts {
            documents: 10,
            tests: 18,
            links: 19,
            ais_refinements: 3,
        }
    );
    assert!(manifest.capabilities.is_empty());
    assert_eq!(manifest.links.home, "/");
    assert_eq!(manifest.links.health, "/healthz");
    assert_eq!(manifest.links.status, "/api/status");
    assert_eq!(manifest.links.updates, "/updates");
    assert_eq!(manifest.links.search, "/search");

    let value = serde_json::to_value(&manifest).unwrap();
    assert_eq!(
        value,
        json!({
            "name": "SCAS Browser",
            "role": "scas",
            "version": env!("CARGO_PKG_VERSION"),
            "health": {
                "ok": true,
                "detail": snapshot.health_detail,
            },
            "data": {
                "updated_at": snapshot.updated_at,
                "counts": {
                    "documents": 10,
                    "tests": 18,
                    "links": 19,
                    "ais_refinements": 3,
                },
            },
            "capabilities": [],
            "links": {
                "home": "/",
                "health": "/healthz",
                "status": "/api/status",
                "updates": "/updates",
                "search": "/search",
            },
        })
    );
    let roundtrip: ScasManifest = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, manifest);

    // The helper accepts owned snapshots as well as references.
    assert_eq!(scas_manifest(snapshot.clone()), manifest);

    let health = scas_health(&snapshot);
    assert_eq!(health.status, "ok");
    assert_eq!(health.role, "scas");
    assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(health.detail, snapshot.health_detail);
    assert_eq!(health.counts, snapshot.counts);
    let health_value = serde_json::to_value(&health).unwrap();
    assert_eq!(health_value["status"], "ok");
    assert_eq!(health_value["role"], "scas");
    assert_eq!(health_value["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(health_value["counts"]["documents"], 10);

    // Integration with the synthetic fixture update log: newest first, raw
    // HTML preserved for the template layer to escape.
    assert_eq!(
        update_log_lines(&log_path),
        vec![
            "2026-12-22 synthetic refresh",
            "<script>alert('synthetic fixture')</script>",
        ]
    );
}

#[test]
fn manifest_and_health_degrade_for_missing_db() {
    let dir = tempdir().unwrap();
    let snapshot = status_snapshot(dir.path().join("missing.db"), dir.path().join("update.log"));
    assert!(!snapshot.health_ok);

    let manifest = scas_manifest(&snapshot);
    assert_eq!(manifest.name, "SCAS Browser");
    assert_eq!(manifest.role, "scas");
    assert!(!manifest.health.ok);
    assert!(!manifest.health.detail.is_empty());
    assert_eq!(manifest.data.counts, ScasCounts::default());
    assert_eq!(manifest.data.updated_at, None);
    assert_eq!(manifest.links.updates, "/updates");
    assert_eq!(manifest.links.search, "/search");

    let value = serde_json::to_value(&manifest).unwrap();
    assert!(value["data"]["updated_at"].is_null());

    let health = scas_health(&snapshot);
    assert_eq!(health.status, "degraded");
    assert_eq!(health.role, "scas");
    assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
    assert!(!health.detail.is_empty());
    assert_eq!(health.counts, ScasCounts::default());
}

#[test]
fn manifest_and_health_degrade_for_unreadable_db() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("garbage.db");
    let log_path = dir.path().join("update.log");
    fs::write(&db_path, b"not a sqlite database").unwrap();
    fs::write(&log_path, "line\n").unwrap();

    let snapshot = status_snapshot(&db_path, &log_path);
    assert!(!snapshot.health_ok);

    let manifest = scas_manifest(&snapshot);
    assert!(!manifest.health.ok);
    assert!(manifest.health.detail.to_lowercase().contains("unreadable"));
    assert_eq!(manifest.data.counts, ScasCounts::default());
    assert!(manifest.data.updated_at.is_some());

    let health = scas_health(&snapshot);
    assert_eq!(health.status, "degraded");
    assert!(!health.detail.is_empty());
    assert_eq!(health.counts, ScasCounts::default());
}
