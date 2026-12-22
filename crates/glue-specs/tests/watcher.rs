use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use glue_specs::{scan_once, start_watcher, ScanOutcome, SpecIndex};
use tempfile::tempdir;

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn watcher_indexes_new_file_and_stops_promptly() {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("static");
    fs::create_dir_all(&archive).unwrap();
    let catalog = dir.path().join("spec_titles.json");

    let index = Arc::new(SpecIndex::new(&archive, &catalog));
    assert_eq!(
        index.scan(),
        ScanOutcome::Updated {
            revision: 1,
            entries: 0,
        }
    );

    let handle = start_watcher(Arc::clone(&index), 0.5);
    assert!(handle.is_running());
    assert_eq!(index.scan_interval_secs(), 0.5);
    assert_eq!(index.status().scan_interval, 0.5);

    fs::write(archive.join("33858-i10.pdf"), b"%PDF-1.4\n").unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            index.snapshot_revision() >= 2 && index.status().count == 1
        }),
        "watcher did not index new file; status: {:?}",
        index.status()
    );
    assert!(wait_until(Duration::from_secs(1), || {
        index.status().scan_count >= 2
    }));
    let hits = index.search("33.858", false, None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].filename, "33858-i10.pdf");
    assert!(handle.is_running());

    let started = Instant::now();
    handle.stop();
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(1), "stop took {elapsed:?}");
    assert!(handle.is_stopped());
    assert!(!handle.is_running());
    // Idempotent stop.
    handle.stop();

    let revision = index.snapshot_revision();
    let scan_count = index.status().scan_count;
    fs::write(archive.join("33116-h00.pdf"), b"%PDF-1.4\n").unwrap();
    thread::sleep(Duration::from_millis(750));
    assert_eq!(index.snapshot_revision(), revision);
    assert_eq!(index.status().scan_count, scan_count);
    assert!(index.search("33.116", false, None).is_empty());
}

#[test]
fn watcher_records_scan_errors_and_recovers() {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("static-missing");
    let catalog = dir.path().join("spec_titles.json");

    let index = Arc::new(SpecIndex::new(&archive, &catalog));
    let handle = start_watcher(Arc::clone(&index), 0.5);
    assert!(handle.is_running());

    assert!(
        wait_until(Duration::from_secs(3), || {
            let status = index.status();
            status.scan_count >= 1 && status.last_error.is_some()
        }),
        "watcher did not record scan error; status: {:?}",
        index.status()
    );
    assert!(handle.is_running());
    let status = index.status();
    assert!(status
        .last_error
        .as_deref()
        .unwrap()
        .contains("cannot read archive directory"));
    assert_eq!(status.revision, 0);
    assert_eq!(status.count, 0);
    assert!(!status.scanning);

    fs::create_dir_all(&archive).unwrap();
    fs::write(archive.join("33328-i00.pdf"), b"%PDF-1.4\n").unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            let status = index.status();
            status.revision == 1 && status.last_error.is_none() && status.count == 1
        }),
        "watcher did not recover after scan error; status: {:?}",
        index.status()
    );
    assert!(handle.is_running());

    let started = Instant::now();
    handle.stop();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(handle.is_stopped());
}

#[test]
fn scan_once_and_clamped_interval_and_drop_joins() {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("static");
    fs::create_dir_all(&archive).unwrap();
    let catalog = dir.path().join("spec_titles.json");

    let index = Arc::new(SpecIndex::new(&archive, &catalog));
    assert_eq!(index.scan_interval_secs(), 60.0);

    let started = Instant::now();
    {
        let handle = start_watcher(Arc::clone(&index), 0.01);
        assert_eq!(index.scan_interval_secs(), 0.5);
        assert_eq!(index.status().scan_interval, 0.5);
        assert!(handle.is_running());
        // Dropping the handle stops and joins even with a long interval.
        drop(handle);
    }
    assert!(started.elapsed() < Duration::from_secs(1));

    let started = Instant::now();
    {
        let _handle = start_watcher(Arc::clone(&index), 60.0);
        assert!(index.scan_interval_secs() == 60.0);
    }
    assert!(started.elapsed() < Duration::from_secs(1));

    fs::write(archive.join("33328-i00.pdf"), b"%PDF-1.4\n").unwrap();
    assert_eq!(
        scan_once(&index),
        ScanOutcome::Updated {
            revision: 1,
            entries: 1,
        }
    );
}
