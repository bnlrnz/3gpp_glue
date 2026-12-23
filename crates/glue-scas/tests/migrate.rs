//! Offline migration tests for legacy SCAS state.

use std::fs;
use std::path::Path;

use glue_core::config::Config;
use glue_core::migrate::CopyStatus;
use glue_scas::db::ScasDb;
use glue_scas::migrate::{migrate_scas, ScasMigrationOptions};
use glue_scas::status::ScasPaths;
use rusqlite::Connection;
use tempfile::tempdir;

fn scas_config(root: &Path) -> Config {
    let state_dir = root.join("target-state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    let toml = format!(
        r#"role = "scas"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state_dir.display(),
        public.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("valid SCAS config")
}

fn create_scas_db(path: &Path) -> Connection {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE doc(
             doc_id TEXT PRIMARY KEY,
             doc_number TEXT NOT NULL,
             nf_name TEXT,
             release INTEGER,
             mid_v INTEGER,
             min_v INTEGER
         );
         CREATE TABLE test(
             test_id TEXT PRIMARY KEY,
             section_nr TEXT,
             section_title TEXT,
             threat_refs TEXT,
             test_name TEXT,
             req_name TEXT,
             req_ref TEXT,
             req_desc TEXT,
             purpose TEXT,
             pre_conditions TEXT,
             exec_steps TEXT,
             exp_results TEXT,
             evidence_form TEXT
         );
         CREATE TABLE test_to_doc(
             doc_id TEXT NOT NULL,
             test_id TEXT NOT NULL
         );
         INSERT INTO doc(doc_id, doc_number, nf_name, release, mid_v, min_v)
             VALUES ('33511-h00', '33.511', 'gNB', 17, 0, 0),
                    ('33128-h10', '33.128', 'SCAS', 17, 1, 0);
         INSERT INTO test(test_id, section_nr, section_title, test_name)
             VALUES ('t1', '5.1', 'S1', 'first'),
                    ('t2', '5.2', 'S2', 'second'),
                    ('t3', '6.1', 'S3', 'third');
         INSERT INTO test_to_doc(doc_id, test_id)
             VALUES ('33511-h00', 't1'), ('33511-h00', 't2');",
    )
    .unwrap();
    conn
}

fn write_legacy_state(root: &Path) {
    let state = root.join("legacy-hub");
    let scas = state.join("scas");
    fs::create_dir_all(&scas).unwrap();
    let conn = create_scas_db(&scas.join("scas.db"));
    // Keep the legacy writer connection alive while migrating below.
    drop(conn);
    fs::write(
        scas.join("update.log"),
        "2026-12-01 [INFO ] synthetic update\n",
    )
    .unwrap();
    fs::write(scas.join("33129-1-020.zip"), b"PK zip one").unwrap();
    fs::write(scas.join("ignore.txt"), b"not a zip").unwrap();
    fs::write(scas.join("scas.db.bak"), b"old backup").unwrap();
    fs::create_dir_all(scas.join("etsi")).unwrap();
    fs::write(scas.join("etsi/cache.pdf"), b"cached pdf").unwrap();
    let ais = state.join("ais");
    fs::create_dir_all(&ais).unwrap();
    fs::write(ais.join("AIS_N2.pdf"), b"%PDF-1.7 ais").unwrap();
    fs::write(ais.join("Verzeichnisse.pdf"), b"%PDF-1.7 verz").unwrap();
    let reports = state.join("reports");
    fs::create_dir_all(&reports).unwrap();
    fs::write(reports.join("latest.json"), b"{\"refinements\":[]}").unwrap();
    fs::write(reports.join("latest.md"), b"# Report\n").unwrap();
}

#[test]
fn migrate_scas_snapshots_database_and_copies_optional_state() {
    let dir = tempdir().unwrap();
    let config = scas_config(dir.path());
    write_legacy_state(dir.path());
    let state = dir.path().join("legacy-hub");
    let options = ScasMigrationOptions {
        source_database: state.join("scas/scas.db"),
        source_update_log: Some(state.join("scas/update.log")),
        source_archive_dir: Some(state.join("scas")),
        source_ais_dir: Some(state.join("ais")),
        source_reports_dir: Some(state.join("reports")),
        dry_run: true,
        overwrite: false,
    };
    let plan = migrate_scas(&config, &options).unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.database.status, CopyStatus::WouldCopy);
    assert_eq!(plan.database.documents, 2);
    assert_eq!(plan.database.tests, 3);
    assert_eq!(plan.database.links, 2);
    assert_eq!(plan.archive.planned, 1);
    assert_eq!(plan.ais.planned, 2);
    assert_eq!(plan.reports.planned, 2);
    let paths = ScasPaths::from_config(&config);
    assert!(!paths.state_dir.exists());

    let options = ScasMigrationOptions {
        dry_run: false,
        ..options
    };
    let report = migrate_scas(&config, &options).unwrap();
    assert_eq!(report.database.status, CopyStatus::Copied);
    assert_eq!(report.database.documents, 2);
    assert_eq!(report.database.tests, 3);
    assert_eq!(report.database.links, 2);
    assert_eq!(report.archive.copied, 1);
    assert_eq!(report.ais.copied, 2);
    assert_eq!(report.reports.copied, 2);
    assert_eq!(
        report.update_log.as_ref().map(|log| log.outcome.status),
        Some(CopyStatus::Copied)
    );
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("etsi/")));

    let db = ScasDb::open(&paths.database_path).unwrap();
    assert_eq!(db.document_count().unwrap(), 2);
    assert_eq!(db.test_count().unwrap(), 3);
    assert_eq!(db.link_count().unwrap(), 2);
    assert!(paths.update_log_path.is_file());
    assert!(paths.archive_dir.join("33129-1-020.zip").is_file());
    assert!(!paths.archive_dir.join("scas.db").exists());
    assert!(!paths.archive_dir.join("scas.db.bak").exists());
    assert!(!paths.archive_dir.join("etsi").exists());
    assert!(paths.state_dir.join("ais/AIS_N2.pdf").is_file());
    assert!(paths.state_dir.join("ais/Verzeichnisse.pdf").is_file());
    assert!(paths.reports_dir.join("latest.json").is_file());
    assert!(paths.reports_dir.join("latest.md").is_file());

    // Source state remains intact.
    let source_db = ScasDb::open(state.join("scas/scas.db")).unwrap();
    assert_eq!(source_db.document_count().unwrap(), 2);
    assert!(state.join("scas/scas.db.bak").is_file());
    assert!(state.join("scas/33129-1-020.zip").is_file());
    assert!(state.join("scas/etsi/cache.pdf").is_file());
}

#[test]
fn migrate_scas_conflicts_require_overwrite_and_refresh_snapshot() {
    let dir = tempdir().unwrap();
    let config = scas_config(dir.path());
    write_legacy_state(dir.path());
    let state = dir.path().join("legacy-hub");
    let options = ScasMigrationOptions {
        source_database: state.join("scas/scas.db"),
        source_update_log: Some(state.join("scas/update.log")),
        source_archive_dir: Some(state.join("scas")),
        source_ais_dir: Some(state.join("ais")),
        source_reports_dir: Some(state.join("reports")),
        dry_run: false,
        overwrite: false,
    };
    migrate_scas(&config, &options).unwrap();
    let paths = ScasPaths::from_config(&config);

    let error = migrate_scas(&config, &options).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    assert_eq!(
        ScasDb::open(&paths.database_path)
            .unwrap()
            .document_count()
            .unwrap(),
        2
    );

    // A live legacy writer adds a document while the legacy service keeps
    // running. Overwrite re-snapshots the new state.
    let writer = Connection::open(state.join("scas/scas.db")).unwrap();
    writer
        .execute(
            "INSERT INTO doc(doc_id, doc_number, nf_name, release, mid_v, min_v) \
             VALUES ('33512-h00', '33.512', 'new', 17, 0, 0)",
            [],
        )
        .unwrap();
    let overwrite = ScasMigrationOptions {
        overwrite: true,
        ..options
    };
    let report = migrate_scas(&config, &overwrite).unwrap();
    assert_eq!(report.database.documents, 3);
    assert_eq!(
        ScasDb::open(&paths.database_path)
            .unwrap()
            .document_count()
            .unwrap(),
        3
    );
    assert_eq!(
        ScasDb::open(state.join("scas/scas.db"))
            .unwrap()
            .document_count()
            .unwrap(),
        3
    );
    // The file copies skip identical existing targets on rerun.
    assert_eq!(report.archive.copied, 0);
    assert_eq!(report.archive.skipped, 1);
    assert_eq!(report.ais.skipped, 2);
    assert_eq!(report.reports.skipped, 2);
}

#[test]
fn migrate_scas_validates_role_database_and_missing_inputs() {
    let dir = tempdir().unwrap();
    let config = scas_config(dir.path());
    let options = ScasMigrationOptions {
        source_database: dir.path().join("missing.db"),
        source_update_log: None,
        source_archive_dir: None,
        source_ais_dir: None,
        source_reports_dir: None,
        dry_run: true,
        overwrite: false,
    };
    let error = migrate_scas(&config, &options).unwrap_err();
    assert!(error.to_string().contains("not found"), "{error}");

    let bad = dir.path().join("bad.db");
    fs::write(&bad, b"not sqlite").unwrap();
    let options = ScasMigrationOptions {
        source_database: bad,
        ..options
    };
    assert!(migrate_scas(&config, &options).is_err());

    let wrong = Config::from_toml_str(&format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        dir.path().join("stats-state").display(),
        dir.path().join("run/stats.sock").display()
    ))
    .unwrap();
    assert!(migrate_scas(&wrong, &options).is_err());
}
