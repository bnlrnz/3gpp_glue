//! Golden replay tests for the synthetic Specs archive, catalog and search
//! fixtures under `fixtures/specs/`.
//!
//! All fixture data is synthetic; see `fixtures/specs/README.md` for provenance
//! and regeneration instructions.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use glue_3gpp::Catalog;
use glue_specs::{
    build_entries, discover_archive_files, search_entries, SpecEntry, DEFAULT_CUTOFF,
};
use serde::Deserialize;
use serde_json::Value;
use tempfile::TempDir;

const MANIFEST_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/specs/archive_manifest.json"
));
const CATALOG_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/specs/catalog.json"
));
const EXPECTED_ENTRIES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/specs/expected_entries.json"
));
const SEARCH_CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/specs/search_cases.json"
));
const EXPECTED_ENTRIES_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/specs/expected_entries.json"
);

#[derive(Debug, Deserialize)]
struct ManifestFile {
    filename: String,
    size: u64,
    mtime: f64,
}

#[derive(Debug, Deserialize)]
struct SearchCases {
    cases: Vec<SearchCase>,
}

#[derive(Debug, Deserialize)]
struct SearchCase {
    name: String,
    query: String,
    latest_only: bool,
    release: Option<u32>,
    expected_filenames: Vec<String>,
}

fn manifest_files() -> Vec<ManifestFile> {
    serde_json::from_str(MANIFEST_JSON).expect("archive manifest is valid JSON")
}

fn fixture_catalog() -> Catalog {
    Catalog::from_json_str(CATALOG_JSON).expect("fixture catalog is valid JSON")
}

/// Materialize the synthetic archive with exact fixture sizes and mtimes so the
/// real discovery path (including DOC/DOCX same-stem suppression) is exercised
/// before `build_entries`.
fn materialize_manifest(dir: &Path, manifest: &[ManifestFile]) {
    for entry in manifest {
        let path = dir.join(&entry.filename);
        let size = usize::try_from(entry.size).expect("fixture file size fits usize");
        let mut file = File::create(&path).expect("create fixture archive file");
        file.write_all(&vec![0u8; size])
            .expect("write fixture archive bytes");
        let modified = UNIX_EPOCH + Duration::from_secs_f64(entry.mtime);
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .expect("set fixture archive mtime");
    }
}

/// Build the golden entries from the synthetic archive manifest and catalog.
///
/// The manifest is a raw archive listing: it includes two same-stem `.docx`
/// files that discovery suppresses because a PDF with the exact same stem
/// exists. The returned entries therefore come from the real discovery plus
/// entry-building pipeline.
fn golden_entries() -> Vec<SpecEntry> {
    let manifest = manifest_files();
    let temp = TempDir::new().expect("create fixture tempdir");
    materialize_manifest(temp.path(), &manifest);

    let discovered = discover_archive_files(temp.path()).expect("discover fixture archive");
    let discovered_names: Vec<&str> = discovered
        .iter()
        .map(|file| file.filename.as_str())
        .collect();
    assert!(!discovered_names.contains(&"33118-j00.DOCX"));
    assert!(!discovered_names.contains(&"33328-h10.docx"));
    assert_eq!(discovered.len(), manifest.len() - 2);

    build_entries(discovered, fixture_catalog())
}

#[test]
fn fixtures_parse_with_expected_shapes() {
    let manifest = manifest_files();
    assert_eq!(manifest.len(), 23);
    assert!(manifest
        .iter()
        .all(|file| file.size > 0 && file.mtime > 0.0));

    let catalog = fixture_catalog();
    assert_eq!(catalog.count(), 6);
    assert!(catalog
        .title_for("28.541")
        .is_some_and(|title| title.contains('é')));
    assert_eq!(catalog.title_for("33.511"), None);

    let search = serde_json::from_str::<SearchCases>(SEARCH_CASES_JSON)
        .expect("search cases are valid JSON");
    assert!(search.cases.len() >= 10);
    for case in &search.cases {
        assert!(!case.name.is_empty());
        assert!(!case.expected_filenames.is_empty() || case.query.is_empty());
    }
}

#[test]
fn archive_manifest_and_catalog_match_expected_entries_golden() {
    let entries = golden_entries();
    let actual = serde_json::to_value(&entries).expect("serialize entries");
    let expected: Value =
        serde_json::from_str(EXPECTED_ENTRIES_JSON).expect("expected entries are valid JSON");
    assert_eq!(
        actual, expected,
        "golden entry mismatch; regenerate with: cargo test -p glue-specs --test goldens regenerate_expected_entries -- --ignored"
    );

    let expected_entries: Vec<SpecEntry> = serde_json::from_str(EXPECTED_ENTRIES_JSON)
        .expect("expected entries match SpecEntry shape");
    assert_eq!(entries, expected_entries);
    assert_eq!(entries.len(), 21);
}

#[test]
fn search_cases_match_expected_filenames_golden() {
    let entries = golden_entries();
    let search = serde_json::from_str::<SearchCases>(SEARCH_CASES_JSON)
        .expect("search cases are valid JSON");

    for case in search.cases {
        let results = search_entries(
            &entries,
            &case.query,
            case.latest_only,
            case.release,
            DEFAULT_CUTOFF,
        );
        let actual: Vec<String> = results.into_iter().map(|entry| entry.filename).collect();
        assert_eq!(
            actual, case.expected_filenames,
            "search golden mismatch for case {:?} (query {:?}, latest_only={}, release={:?})",
            case.name, case.query, case.latest_only, case.release
        );
    }
}

/// Regenerate `expected_entries.json` from the synthetic inputs after an
/// intentional behavior change. Review the diff by hand before committing.
#[test]
#[ignore = "regenerates fixtures/specs/expected_entries.json from synthetic inputs"]
fn regenerate_expected_entries() {
    let entries = golden_entries();
    let mut json = serde_json::to_string_pretty(&entries).expect("serialize entries");
    json.push('\n');
    fs::write(EXPECTED_ENTRIES_PATH, json).expect("write expected entries fixture");
}
