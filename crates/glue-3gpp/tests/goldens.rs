//! Golden replay tests for shared 3GPP downloader selection/artifact rules and
//! title-catalog merge fixtures under `fixtures/specs/`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use glue_3gpp::downloader::{output_exists, select_downloads, select_versions};
use glue_3gpp::{merge_packaged_seed, merge_series_update, Catalog, CatalogEntry};
use serde::Deserialize;
use serde_json::Value;
use tempfile::tempdir;

const DOWNLOADER_CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/specs/downloader_cases.json"
));
const CATALOG_UPDATE_CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/specs/catalog_update_cases.json"
));

#[derive(Debug, Deserialize)]
struct DownloaderCases {
    select_versions: Vec<SelectVersionsCase>,
    select_downloads: Vec<SelectDownloadsCase>,
    output_exists: Vec<OutputExistsCase>,
}

#[derive(Debug, Deserialize)]
struct SelectVersionsCase {
    name: String,
    filenames: Vec<String>,
    major_versions: Vec<String>,
    latest_only: bool,
    suffix: Option<String>,
    expected: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SelectDownloadsCase {
    name: String,
    archive_filenames: Vec<String>,
    pdf_filenames: Vec<String>,
    major_versions: Vec<String>,
    latest_only: bool,
    prefer_pdf: bool,
    expected: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OutputExistsCase {
    name: String,
    base_name: String,
    files: Vec<String>,
    extract: bool,
    pdf: bool,
    #[serde(default)]
    missing_dir: bool,
    expected: bool,
}

#[derive(Debug, Deserialize)]
struct CatalogUpdateCases {
    merge_series_update: Vec<MergeSeriesCase>,
    merge_packaged_seed: Vec<MergeSeedCase>,
}

#[derive(Debug, Deserialize)]
struct MergeSeriesCase {
    name: String,
    existing: Value,
    fetched: BTreeMap<String, CatalogEntry>,
    series_fetched: Vec<String>,
    source_base: String,
    generated_at: String,
    expected: Value,
}

#[derive(Debug, Deserialize)]
struct MergeSeedCase {
    name: String,
    packaged: Value,
    existing: Option<Value>,
    expected: Value,
}

fn catalog_from_value(value: &Value) -> Catalog {
    Catalog::from_json_str(&serde_json::to_string(value).expect("serialize catalog value"))
        .expect("fixture catalog is valid")
}

#[test]
fn downloader_selection_cases_match_expected_golden() {
    let cases: DownloaderCases =
        serde_json::from_str(DOWNLOADER_CASES_JSON).expect("downloader cases are valid JSON");

    for case in cases.select_versions {
        let actual = select_versions(
            &case.filenames,
            &case.major_versions,
            case.latest_only,
            case.suffix.as_deref(),
        );
        assert_eq!(
            actual, case.expected,
            "select_versions mismatch for case {:?}",
            case.name
        );
    }

    for case in cases.select_downloads {
        let actual = select_downloads(
            &case.archive_filenames,
            &case.pdf_filenames,
            &case.major_versions,
            case.latest_only,
            case.prefer_pdf,
        );
        assert_eq!(
            actual, case.expected,
            "select_downloads mismatch for case {:?}",
            case.name
        );
    }

    for case in cases.output_exists {
        let temp = tempdir().expect("create output_exists tempdir");
        for name in &case.files {
            fs::write(Path::new(temp.path()).join(name), b"content")
                .expect("write output_exists fixture file");
        }
        let output_dir = if case.missing_dir {
            temp.path().join("missing")
        } else {
            temp.path().to_path_buf()
        };
        let actual = output_exists(&case.base_name, &output_dir, case.extract, case.pdf);
        assert_eq!(
            actual, case.expected,
            "output_exists mismatch for case {:?}",
            case.name
        );
    }
}

#[test]
fn catalog_update_cases_match_expected_golden() {
    let cases: CatalogUpdateCases =
        serde_json::from_str(CATALOG_UPDATE_CASES_JSON).expect("catalog update cases are valid");

    for case in cases.merge_series_update {
        let existing = catalog_from_value(&case.existing);
        let merged = merge_series_update(
            &existing,
            &case.fetched,
            &case.series_fetched,
            &case.source_base,
            case.generated_at,
        );
        assert_eq!(
            serde_json::to_value(&merged).expect("serialize merged catalog"),
            case.expected,
            "merge_series_update mismatch for case {:?}",
            case.name
        );
    }

    for case in cases.merge_packaged_seed {
        let packaged = catalog_from_value(&case.packaged);
        let existing = case.existing.as_ref().map(catalog_from_value);
        let merged = merge_packaged_seed(&packaged, existing.as_ref());
        assert_eq!(
            serde_json::to_value(&merged).expect("serialize merged catalog"),
            case.expected,
            "merge_packaged_seed mismatch for case {:?}",
            case.name
        );
    }
}
