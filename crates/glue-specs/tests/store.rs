use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

use glue_specs::{ScanOutcome, SearchOptions, SpecEntry, SpecIndex, DEFAULT_CUTOFF};
use tempfile::tempdir;

fn catalog_json(generated_at: &str, source: &str, specs: &[(&str, &str, &str)]) -> String {
    let mut map = serde_json::Map::new();
    for (key, doc_type, title) in specs {
        map.insert(
            (*key).to_owned(),
            serde_json::json!({
                "type": doc_type,
                "number": key,
                "title": title,
            }),
        );
    }
    serde_json::json!({
        "generated_at": generated_at,
        "source": source,
        "specs": map,
    })
    .to_string()
}

fn default_catalog(path: &Path) {
    rewrite_catalog(
        path,
        &catalog_json(
            "2026-01-01T00:00:00+00:00",
            "test",
            &[
                (
                    "33.328",
                    "TS",
                    "IP Multimedia Subsystem (IMS) media plane security",
                ),
                (
                    "33.116",
                    "TS",
                    "Security Assurance Specification (SCAS) for the MME network product class",
                ),
            ],
        ),
    );
}

fn rewrite_catalog(path: &Path, json: &str) {
    let previous = fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    fs::write(path, json).unwrap();
    let target = previous
        .unwrap_or_else(SystemTime::now)
        .checked_add(Duration::from_secs(2))
        .unwrap();
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(target).unwrap();
}

fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("static");
    fs::create_dir_all(&archive).unwrap();
    let catalog = dir.path().join("spec_titles.json");
    (dir, archive, catalog)
}

fn by_name(entries: &[SpecEntry]) -> BTreeMap<&str, &SpecEntry> {
    entries
        .iter()
        .map(|entry| (entry.filename.as_str(), entry))
        .collect()
}

#[test]
fn initial_status_and_empty_scan_unchanged() {
    let (_dir, archive, catalog) = setup();
    let index = SpecIndex::new(&archive, &catalog);

    assert_eq!(index.snapshot_revision(), 0);
    assert!(index.entries().is_empty());
    let snapshot = index.snapshot();
    assert_eq!(snapshot.revision, 0);
    assert!(snapshot.entries.is_empty());

    let status = index.status();
    assert_eq!(status.count, 0);
    assert_eq!(status.pdf_count, 0);
    assert_eq!(status.docx_count, 0);
    assert_eq!(status.spec_count, 0);
    assert_eq!(status.scan_count, 0);
    assert!(!status.scanning);
    assert_eq!(status.scan_interval, 60.0);
    assert_eq!(status.last_scan_epoch, None);
    assert_eq!(status.last_scan, None);
    assert_eq!(status.revision, 0);
    assert_eq!(status.last_error, None);
    assert_eq!(status.static_dir, archive.to_string_lossy());
    assert_eq!(status.catalog.path, catalog.to_string_lossy());
    assert_eq!(status.catalog.count, 0);
    assert_eq!(status.catalog.generated_at, None);
    assert_eq!(status.catalog.source, None);
    assert_eq!(status.catalog.error, None);
    assert!(status.releases.is_empty());
    assert!(status.series.is_empty());
    assert!(status.is_healthy());
    assert_eq!(status.updated_at(), None);

    let value = serde_json::to_value(&status).unwrap();
    let object = value.as_object().unwrap();
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut expected = vec![
        "catalog",
        "count",
        "docx_count",
        "last_error",
        "last_scan",
        "last_scan_epoch",
        "pdf_count",
        "revision",
        "scan_count",
        "scan_interval",
        "scanning",
        "series",
        "spec_count",
        "static_dir",
        "releases",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);

    let catalog_value = value["catalog"].as_object().unwrap();
    let mut catalog_keys: Vec<&str> = catalog_value.keys().map(String::as_str).collect();
    catalog_keys.sort_unstable();
    let mut expected_catalog = vec!["path", "count", "generated_at", "source", "error"];
    expected_catalog.sort_unstable();
    assert_eq!(catalog_keys, expected_catalog);

    let outcome = index.scan();
    assert_eq!(
        outcome,
        ScanOutcome::Updated {
            revision: 1,
            entries: 0,
        }
    );
    let status = index.status();
    assert_eq!(status.revision, 1);
    assert_eq!(status.scan_count, 1);
    assert_eq!(status.count, 0);
    assert!(!status.scanning);
    assert_eq!(status.last_error, None);
    let last_scan = status.last_scan.clone().expect("last_scan is set");
    let epoch = status.last_scan_epoch.expect("last_scan_epoch is set");
    assert!(epoch > 0.0);
    assert!(last_scan.ends_with('Z'));
    assert!(chrono::DateTime::parse_from_rfc3339(&last_scan).is_ok());
    assert_eq!(status.updated_at(), Some(last_scan.as_str()));
    assert!(status.is_healthy());

    let outcome = index.scan();
    assert_eq!(
        outcome,
        ScanOutcome::Unchanged {
            revision: 1,
            entries: 0,
        }
    );
    let status = index.status();
    assert_eq!(status.revision, 1);
    assert_eq!(status.scan_count, 2);
    assert_eq!(status.count, 0);
    assert!(!status.scanning);
    assert_eq!(status.last_error, None);
    assert!(status.last_scan_epoch.unwrap() >= epoch);

    assert_eq!(index.scan_interval_secs(), 60.0);
    assert_eq!(index.set_scan_interval_secs(0.1), 0.5);
    assert_eq!(index.scan_interval_secs(), 0.5);
    assert_eq!(index.status().scan_interval, 0.5);
    assert_eq!(index.set_scan_interval_secs(12.5), 12.5);
    assert_eq!(index.status().scan_interval, 12.5);
}

#[test]
fn hot_scan_add_update_and_delete() {
    let (_dir, archive, catalog) = setup();
    default_catalog(&catalog);
    let index = SpecIndex::new(&archive, &catalog);
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 0,
        }
    );

    fs::write(archive.join("33328-h10.pdf"), b"%PDF-1.4\n").unwrap();
    fs::write(archive.join("33328-i00.pdf"), b"%PDF-1.4 longer\n").unwrap();
    fs::write(archive.join("33116-h00.pdf"), b"%PDF-1.4\n").unwrap();
    fs::write(archive.join("33116-h00 (1).pdf"), b"%PDF-1.4 dup\n").unwrap();
    fs::write(archive.join("33117-j01.docx"), b"PK\x03\x04docx").unwrap();

    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 2,
            entries: 5,
        }
    );
    let entries = index.entries();
    let map = by_name(&entries);
    assert_eq!(entries.len(), 5);

    let h10 = map["33328-h10.pdf"];
    let i00 = map["33328-i00.pdf"];
    assert_eq!(
        h10.title,
        "IP Multimedia Subsystem (IMS) media plane security"
    );
    assert_eq!(h10.display_title, h10.title);
    assert!(h10.release == Some(17));
    assert!(!h10.latest);
    assert!(i00.latest);
    assert_eq!(i00.release, Some(18));

    let canonical = map["33116-h00.pdf"];
    let duplicate = map["33116-h00 (1).pdf"];
    assert!(canonical.latest);
    assert!(!canonical.duplicate);
    assert!(!duplicate.latest);
    assert!(duplicate.duplicate);

    let docx = map["33117-j01.docx"];
    assert_eq!(docx.format, "docx");
    assert!(docx.fallback);
    assert_eq!(docx.doc_key, "33.117");
    assert!(docx.latest);

    let status = index.status();
    assert_eq!(status.revision, 2);
    assert_eq!(status.count, 5);
    assert_eq!(status.pdf_count, 4);
    assert_eq!(status.docx_count, 1);
    assert_eq!(status.spec_count, 3);
    assert_eq!(status.releases, vec![17, 18, 19]);
    assert_eq!(status.series, vec!["33"]);
    assert_eq!(status.catalog.count, 2);
    assert_eq!(status.last_error, None);
    assert!(!status.scanning);

    fs::remove_file(archive.join("33328-h10.pdf")).unwrap();
    fs::remove_file(archive.join("33117-j01.docx")).unwrap();
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 3,
            entries: 3,
        }
    );
    let names: BTreeSet<String> = index
        .entries()
        .iter()
        .map(|entry| entry.filename.clone())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "33116-h00 (1).pdf".to_owned(),
            "33116-h00.pdf".to_owned(),
            "33328-i00.pdf".to_owned(),
        ])
    );
    assert_eq!(index.search("33.328", false, None).len(), 1);
    assert!(index
        .entries()
        .iter()
        .all(|entry| entry.filename != "33117-j01.docx"));
    assert!(index
        .search("33.117", false, None)
        .iter()
        .all(|entry| entry.filename != "33117-j01.docx"));
}

#[test]
fn missing_archive_dir_keeps_snapshot_and_restore_recovers() {
    let (dir, archive, catalog) = setup();
    default_catalog(&catalog);
    fs::write(archive.join("33328-i00.pdf"), b"%PDF-1.4\n").unwrap();

    let index = SpecIndex::new(&archive, &catalog);
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 1,
        }
    );
    let before_entries = index.entries();
    let before_status = index.status();
    assert_eq!(before_status.scan_count, 1);

    let moved = dir.path().join("static-moved");
    fs::rename(&archive, &moved).unwrap();

    let outcome = index.scan();
    let ScanOutcome::Failed { revision, error } = &outcome else {
        panic!("expected failed scan, got {outcome:?}");
    };
    assert_eq!(*revision, 1);
    assert!(error.contains("ReadDir"));
    assert!(error.contains("cannot read archive directory"));

    let status = index.status();
    assert_eq!(status.revision, 1);
    assert_eq!(status.scan_count, 2);
    assert_eq!(status.count, 1);
    assert!(!status.scanning);
    assert_eq!(status.last_error.as_deref(), Some(error.as_str()));
    assert!(!status.is_healthy());
    assert_eq!(index.entries(), before_entries);
    assert_eq!(index.search("33.328", false, None).len(), 1);

    // Restoring the directory with the same signature must clear the error and
    // rebuild (revision bump) rather than taking the unchanged early return.
    fs::rename(&moved, &archive).unwrap();
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 2,
            entries: 1,
        }
    );
    let status = index.status();
    assert_eq!(status.revision, 2);
    assert_eq!(status.scan_count, 3);
    assert_eq!(status.count, 1);
    assert_eq!(status.last_error, None);
    assert!(status.is_healthy());
    assert!(!status.scanning);

    assert_eq!(
        index.scan(),
        ScanOutcome::Unchanged {
            revision: 2,
            entries: 1,
        }
    );
    assert_eq!(index.status().scan_count, 4);
}

#[test]
fn catalog_only_change_rebuilds_index_without_archive_changes() {
    let (_dir, archive, catalog) = setup();
    fs::write(archive.join("33328-i00.pdf"), b"%PDF-1.4\n").unwrap();
    rewrite_catalog(
        &catalog,
        &catalog_json(
            "2026-01-01T00:00:00+00:00",
            "source-1",
            &[("33.328", "TS", "Original title")],
        ),
    );

    let index = SpecIndex::new(&archive, &catalog);
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 1,
        }
    );
    assert_eq!(index.entries()[0].title, "Original title");
    let status = index.status();
    assert_eq!(status.catalog.count, 1);
    assert_eq!(
        status.catalog.generated_at.as_deref(),
        Some("2026-01-01T00:00:00+00:00")
    );
    assert_eq!(status.catalog.source.as_deref(), Some("source-1"));

    rewrite_catalog(
        &catalog,
        &catalog_json(
            "2026-02-01T00:00:00+00:00",
            "source-2",
            &[("33.328", "TS", "Updated title")],
        ),
    );
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 2,
            entries: 1,
        }
    );
    let entries = index.entries();
    assert_eq!(entries[0].title, "Updated title");
    assert_eq!(entries[0].display_title, "Updated title");
    let status = index.status();
    assert_eq!(status.revision, 2);
    assert_eq!(status.last_error, None);
    assert_eq!(status.catalog.count, 1);
    assert_eq!(
        status.catalog.generated_at.as_deref(),
        Some("2026-02-01T00:00:00+00:00")
    );
    assert_eq!(status.catalog.source.as_deref(), Some("source-2"));
    assert_eq!(status.catalog.error, None);

    rewrite_catalog(
        &catalog,
        &catalog_json("2026-03-01T00:00:00+00:00", "source-3", &[]),
    );
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 3,
            entries: 1,
        }
    );
    let entries = index.entries();
    assert_eq!(entries[0].title, "");
    assert_eq!(entries[0].display_title, "33328-i00.pdf");
    let status = index.status();
    assert_eq!(status.catalog.count, 0);
    assert_eq!(status.catalog.error, None);
    assert_eq!(status.last_error, None);
}

#[test]
fn malformed_catalog_retains_previous_catalog_without_degrading_health() {
    let (_dir, archive, catalog) = setup();
    fs::write(archive.join("33328-i00.pdf"), b"%PDF-1.4\n").unwrap();
    rewrite_catalog(
        &catalog,
        &catalog_json(
            "2026-01-01T00:00:00+00:00",
            "test",
            &[("33.328", "TS", "Stable title")],
        ),
    );

    let index = SpecIndex::new(&archive, &catalog);
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 1,
        }
    );

    rewrite_catalog(&catalog, "{not valid json");
    assert_eq!(
        index.scan(),
        ScanOutcome::Unchanged {
            revision: 1,
            entries: 1,
        }
    );
    let status = index.status();
    assert_eq!(status.revision, 1);
    assert_eq!(status.last_error, None);
    assert!(status.is_healthy());
    assert_eq!(status.catalog.count, 1);
    assert_eq!(
        status.catalog.generated_at.as_deref(),
        Some("2026-01-01T00:00:00+00:00")
    );
    assert_eq!(status.catalog.source.as_deref(), Some("test"));
    let catalog_error = status.catalog.error.as_deref().expect("catalog error set");
    assert!(!catalog_error.is_empty());
    assert!(catalog_error.contains("cannot read metadata catalog"));
    assert_eq!(index.search("33.328", false, None)[0].title, "Stable title");

    // The failed mtime is not recorded, so the next scan retries the load.
    let before_count = status.scan_count;
    assert_eq!(
        index.scan(),
        ScanOutcome::Unchanged {
            revision: 1,
            entries: 1,
        }
    );
    let status = index.status();
    assert_eq!(status.scan_count, before_count + 1);
    assert!(status.catalog.error.is_some());
    assert_eq!(status.revision, 1);
    assert_eq!(status.last_error, None);

    rewrite_catalog(
        &catalog,
        &catalog_json(
            "2026-04-01T00:00:00+00:00",
            "fixed",
            &[("33.328", "TS", "Fixed title")],
        ),
    );
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 2,
            entries: 1,
        }
    );
    let status = index.status();
    assert_eq!(status.catalog.error, None);
    assert_eq!(status.catalog.count, 1);
    assert_eq!(
        status.catalog.generated_at.as_deref(),
        Some("2026-04-01T00:00:00+00:00")
    );
    assert_eq!(status.catalog.source.as_deref(), Some("fixed"));
    assert_eq!(status.last_error, None);
    assert_eq!(index.search("33.328", false, None)[0].title, "Fixed title");
}

#[test]
fn catalog_removal_and_reappearance_are_picked_up() {
    let (_dir, archive, catalog) = setup();
    fs::write(archive.join("33328-i00.pdf"), b"%PDF-1.4\n").unwrap();
    rewrite_catalog(
        &catalog,
        &catalog_json(
            "2026-01-01T00:00:00+00:00",
            "test",
            &[("33.328", "TS", "Present title")],
        ),
    );

    let index = SpecIndex::new(&archive, &catalog);
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 1,
        }
    );
    assert_eq!(index.entries()[0].title, "Present title");

    fs::remove_file(&catalog).unwrap();
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 2,
            entries: 1,
        }
    );
    let entries = index.entries();
    assert_eq!(entries[0].title, "");
    assert_eq!(entries[0].display_title, "33328-i00.pdf");
    let status = index.status();
    assert_eq!(status.catalog.count, 0);
    assert_eq!(status.catalog.generated_at, None);
    assert_eq!(status.catalog.source, None);
    assert_eq!(status.catalog.error, None);
    assert_eq!(status.last_error, None);

    rewrite_catalog(
        &catalog,
        &catalog_json(
            "2026-05-01T00:00:00+00:00",
            "reappeared",
            &[("33.328", "TS", "Back again")],
        ),
    );
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 3,
            entries: 1,
        }
    );
    assert_eq!(index.entries()[0].title, "Back again");
    let status = index.status();
    assert_eq!(status.catalog.count, 1);
    assert_eq!(status.catalog.error, None);
}

#[test]
fn status_counts_pdf_docx_specs_releases_and_series() {
    let (_dir, archive, catalog) = setup();
    for name in [
        "33328-h10.pdf",
        "33328-i00.pdf",
        "33116-h00.pdf",
        "33116-h00 (1).pdf",
        "33226-k10.docx",
        "33117-j01.doc",
        "24123-h00.docx",
    ] {
        fs::write(archive.join(name), b"data").unwrap();
    }
    rewrite_catalog(
        &catalog,
        &catalog_json(
            "2026-01-01T00:00:00+00:00",
            "counts-source",
            &[
                ("33.328", "TS", "IMS security"),
                ("24.123", "TS", "Charging"),
            ],
        ),
    );

    let index = SpecIndex::new(&archive, &catalog);
    let outcome = index.scan();
    assert_eq!(
        outcome,
        ScanOutcome::Updated {
            revision: 1,
            entries: 7,
        }
    );
    let status = index.status();
    assert_eq!(status.count, 7);
    assert_eq!(status.pdf_count, 4);
    assert_eq!(status.docx_count, 3);
    // 33.328 (multipart? two releases -> once), 33.116 twice -> once,
    // 33.226, 33.117, 24.123.
    assert_eq!(status.spec_count, 5);
    assert_eq!(status.releases, vec![17, 18, 19, 20]);
    assert_eq!(status.series, vec!["24", "33"]);
    assert_eq!(status.catalog.path, catalog.to_string_lossy());
    assert_eq!(status.catalog.count, 2);
    assert_eq!(
        status.catalog.generated_at.as_deref(),
        Some("2026-01-01T00:00:00+00:00")
    );
    assert_eq!(status.catalog.source.as_deref(), Some("counts-source"));
    assert_eq!(status.catalog.error, None);
    assert!(status.last_error.is_none());
}

#[test]
fn multipart_and_release_editions_count_once_in_spec_count() {
    let (_dir, archive, catalog) = setup();
    for name in [
        "33129-1-010.pdf",
        "33129-1-020.pdf",
        "33129-1-010 (1).pdf",
        "33129-2-00e.pdf",
    ] {
        fs::write(archive.join(name), b"data").unwrap();
    }
    let index = SpecIndex::new(&archive, &catalog);
    assert!(matches!(index.scan(), ScanOutcome::Updated { .. }));
    let status = index.status();
    assert_eq!(status.count, 4);
    assert_eq!(status.pdf_count, 4);
    assert_eq!(status.docx_count, 0);
    assert_eq!(status.spec_count, 2);
    assert_eq!(status.series, vec!["33"]);
}

#[test]
fn search_delegates_to_current_snapshot() {
    let (_dir, archive, catalog) = setup();
    default_catalog(&catalog);
    for name in ["33328-h10.pdf", "33328-i00.pdf", "33116-h00.pdf"] {
        fs::write(archive.join(name), b"%PDF-1.4\n").unwrap();
    }
    let index = SpecIndex::new(&archive, &catalog);
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 3,
        }
    );

    let all = index.search("33.328", false, None);
    assert_eq!(all.len(), 2);
    assert_eq!(
        all.iter()
            .map(|entry| entry.filename.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["33328-h10.pdf", "33328-i00.pdf"])
    );

    let latest = index.search("33.328", true, None);
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].filename, "33328-i00.pdf");

    let release_17 = index.search("33.328", false, Some(17));
    assert_eq!(release_17.len(), 1);
    assert_eq!(release_17[0].filename, "33328-h10.pdf");

    let title = index.search("SCAS MME", false, None);
    assert_eq!(title.len(), 1);
    assert_eq!(title[0].filename, "33116-h00.pdf");

    let with_options = index.search_with(SearchOptions {
        query: "SCAS MME",
        latest_only: false,
        release: None,
        cutoff: DEFAULT_CUTOFF,
    });
    assert_eq!(with_options.len(), 1);
    assert_eq!(with_options[0].filename, "33116-h00.pdf");

    let raw = index.search_entries("33.328", false, None, DEFAULT_CUTOFF);
    assert_eq!(raw.len(), 2);
}

#[test]
fn concurrent_readers_observe_complete_monotonic_snapshots() {
    let (_dir, archive, catalog) = setup();
    default_catalog(&catalog);
    fs::write(archive.join("33100-h00.pdf"), b"%PDF-1.4\n").unwrap();
    let index = Arc::new(SpecIndex::new(&archive, &catalog));
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 1,
        }
    );

    let done = Arc::new(AtomicBool::new(false));
    let reader_index = Arc::clone(&index);
    let reader_done = Arc::clone(&done);
    let reader = thread::spawn(move || {
        let mut last_revision = 0u64;
        let mut observations = 0usize;
        while !reader_done.load(Ordering::Acquire) {
            let snapshot = reader_index.snapshot();
            assert!(snapshot.revision >= last_revision);
            last_revision = snapshot.revision;
            let unique: BTreeSet<&str> = snapshot
                .entries
                .iter()
                .map(|entry| entry.filename.as_str())
                .collect();
            assert_eq!(unique.len(), snapshot.entries.len());
            assert!(snapshot
                .entries
                .iter()
                .any(|entry| entry.filename == "33100-h00.pdf"));
            let status = reader_index.status();
            assert!(status.revision >= snapshot.revision);
            let _ = reader_index.search("33.100", false, None);
            observations += 1;
            thread::yield_now();
        }
        (last_revision, observations)
    });

    for offset in 1..=20 {
        let name = format!("33{:03}-h00.pdf", offset);
        fs::write(archive.join(&name), b"%PDF-1.4\n").unwrap();
        let outcome = index.scan();
        assert!(matches!(outcome, ScanOutcome::Updated { .. }));
        thread::yield_now();
    }
    done.store(true, Ordering::Release);
    let (last_revision, observations) = reader.join().unwrap();
    assert!(last_revision >= 2);
    assert!(observations > 0);
    assert_eq!(index.snapshot_revision(), 21);
    assert_eq!(index.status().count, 21);
}
