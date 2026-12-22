mod common;

use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use chrono::DateTime;
use common::{create_core_db, create_full_ais_db, exec_sql};
use glue_scas::{status_snapshot, ScasCounts, StatusSnapshot};
use tempfile::tempdir;

fn set_mtime(path: &Path, seconds: u64) {
    let file = File::options().write(true).open(path).expect("open file");
    file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .expect("set mtime");
}

fn assert_rfc3339_utc(value: &str) -> i64 {
    let parsed = DateTime::parse_from_rfc3339(value).expect("valid RFC 3339 timestamp");
    assert_eq!(parsed.offset().local_minus_utc(), 0);
    assert!(value.ends_with('Z'), "timestamp must use Z suffix: {value}");
    parsed.timestamp()
}

fn assert_degraded(snapshot: &StatusSnapshot, database_exists: bool) {
    assert!(!snapshot.health_ok);
    assert!(!snapshot.health_detail.is_empty());
    assert_eq!(snapshot.counts, ScasCounts::default());
    assert_eq!(snapshot.database_exists, database_exists);
}

#[test]
fn status_counts_and_timestamp_preference() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("scas.db");
    let log_path = dir.path().join("update.log");
    create_full_ais_db(&db_path);
    fs::write(&log_path, "line\n").unwrap();
    set_mtime(&log_path, 1_700_000_000);
    set_mtime(&db_path, 1_650_000_000);

    let snapshot = status_snapshot(&db_path, &log_path);
    assert!(snapshot.health_ok);
    assert!(!snapshot.health_detail.is_empty());
    assert!(snapshot.database_exists);
    assert_eq!(
        snapshot.counts,
        ScasCounts {
            documents: 6,
            tests: 3,
            links: 5,
            // All AIS versions, not just the latest.
            ais_refinements: 4,
        }
    );
    let updated_at = snapshot.updated_at.as_deref().expect("updated_at");
    assert_eq!(assert_rfc3339_utc(updated_at), 1_700_000_000);

    // Without update.log the database mtime is used.
    fs::remove_file(&log_path).unwrap();
    let fallback = status_snapshot(&db_path, &log_path);
    assert!(fallback.health_ok);
    assert_eq!(fallback.counts, snapshot.counts);
    let fallback_updated = fallback.updated_at.as_deref().expect("fallback updated_at");
    assert_eq!(assert_rfc3339_utc(fallback_updated), 1_650_000_000);
}

#[test]
fn status_degrades_for_missing_database() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("missing.db");
    let log_path = dir.path().join("update.log");

    let snapshot = status_snapshot(&db_path, &log_path);
    assert_degraded(&snapshot, false);
    assert_eq!(snapshot.updated_at, None);

    // update.log mtime is still reported even when the DB is missing.
    fs::write(&log_path, "line\n").unwrap();
    set_mtime(&log_path, 1_700_000_111);
    let with_log = status_snapshot(&db_path, &log_path);
    assert_degraded(&with_log, false);
    let updated_at = with_log.updated_at.as_deref().expect("updated_at");
    assert_eq!(assert_rfc3339_utc(updated_at), 1_700_000_111);
}

#[test]
fn status_degrades_for_garbage_file() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("garbage.db");
    let log_path = dir.path().join("update.log");
    fs::write(&db_path, b"not a sqlite database at all").unwrap();
    set_mtime(&db_path, 1_700_000_222);

    let snapshot = status_snapshot(&db_path, &log_path);
    assert_degraded(&snapshot, true);
    assert!(snapshot.health_detail.to_lowercase().contains("unreadable"));
    let updated_at = snapshot.updated_at.as_deref().expect("updated_at");
    assert_eq!(assert_rfc3339_utc(updated_at), 1_700_000_222);
}

#[test]
fn status_degrades_for_database_missing_core_tables() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("incomplete.db");
    let log_path = dir.path().join("update.log");
    exec_sql(
        &db_path,
        r#"
        CREATE TABLE doc(
            doc_id PRIMARY KEY, doc_number, nf_name, release, mid_v, min_v
        );
        CREATE TABLE test(
            test_id PRIMARY KEY, section_nr, section_title, threat_refs,
            test_name, req_name, req_ref, req_desc, purpose, pre_conditions,
            exec_steps, exp_results, evidence_form
        );
        "#,
    );
    set_mtime(&db_path, 1_700_000_333);

    let snapshot = status_snapshot(&db_path, &log_path);
    assert_degraded(&snapshot, true);
    assert!(snapshot.health_detail.contains("test_to_doc"));
    let updated_at = snapshot.updated_at.as_deref().expect("updated_at");
    assert_eq!(assert_rfc3339_utc(updated_at), 1_700_000_333);

    // A healthy core-only DB with no AIS tables stays healthy.
    let old_path = dir.path().join("old.db");
    create_core_db(&old_path);
    let old = status_snapshot(&old_path, &log_path);
    assert!(old.health_ok);
    assert_eq!(old.counts.documents, 6);
    assert_eq!(old.counts.ais_refinements, 0);
}
