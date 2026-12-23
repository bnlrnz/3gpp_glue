//! Offline migration tests for legacy SA3 Document Manager state.

use std::fs;
use std::path::{Path, PathBuf};

use glue_core::config::Config;
use glue_sa3::index_cache::{load_manifest, manifest_path, scan_manifests, IndexSource};
use glue_sa3::migrate::{migrate_sa3, Sa3MigrationOptions};
use glue_sa3::paths::Sa3Paths;
use glue_sa3::workbook::Sa3IndexWorkbook;
use tempfile::tempdir;

fn sa3_config(root: &Path) -> Config {
    let state_dir = root.join("target-state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    let toml = format!(
        r#"role = "sa3"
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
    Config::from_toml_str(&toml).expect("valid SA3 config")
}

fn fixture_indexes() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sa3/indexes")
}

fn write_legacy_sa3(root: &Path) -> (PathBuf, Vec<(String, Vec<u8>)>) {
    let legacy = root.join("sa3-workdir");
    fs::create_dir_all(legacy.join("downloads")).unwrap();
    let fixtures = fixture_indexes();
    let mut original = Vec::new();
    for name in [
        "meeting_index_TSGS3_901_Synthetic.xlsx",
        "meeting_index_TSGS3_902_Minimal.xlsx",
    ] {
        let bytes = fs::read(fixtures.join(name)).unwrap();
        fs::write(legacy.join(name), &bytes).unwrap();
        original.push((name.to_owned(), bytes));
    }
    fs::write(legacy.join("downloads/S3-250001.pdf"), b"%PDF-1.7 doc").unwrap();
    fs::write(legacy.join("unrelated.xlsx"), b"ignored").unwrap();
    (legacy, original)
}

#[test]
fn migrate_sa3_copies_workbooks_with_manifests_and_downloads() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path());
    let (legacy, original) = write_legacy_sa3(dir.path());
    let options = Sa3MigrationOptions {
        source_dir: legacy.clone(),
        dry_run: true,
        overwrite: false,
    };
    let plan = migrate_sa3(&config, &options).unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.workbooks.planned, 2);
    assert_eq!(plan.manifests.planned, 2);
    assert_eq!(plan.downloads.planned, 1);
    assert_eq!(plan.workbooks_validated, 2);
    let paths = Sa3Paths::from_config(&config);
    assert!(!paths.workbooks_dir.exists());

    let options = Sa3MigrationOptions {
        dry_run: false,
        ..options
    };
    let report = migrate_sa3(&config, &options).unwrap();
    assert_eq!(report.workbooks.copied, 2);
    assert_eq!(report.manifests.copied, 2);
    assert_eq!(report.downloads.copied, 1);
    assert_eq!(report.workbooks_validated, 2);
    assert!(paths
        .workbooks_dir
        .join("meeting_index_TSGS3_901_Synthetic.xlsx")
        .is_file());
    assert!(paths
        .workbooks_dir
        .join("meeting_index_TSGS3_902_Minimal.xlsx")
        .is_file());
    assert!(paths.downloads_dir.join("S3-250001.pdf").is_file());
    assert!(!paths.workbooks_dir.join("unrelated.xlsx").exists());

    let manifests = scan_manifests(&paths);
    assert_eq!(manifests.len(), 2);
    let manifest = load_manifest(&paths, "TSGS3_901_Synthetic").unwrap();
    assert_eq!(manifest.source, IndexSource::Fallback);
    assert_eq!(
        manifest.local_filename,
        "meeting_index_TSGS3_901_Synthetic.xlsx"
    );
    let workbook =
        Sa3IndexWorkbook::load_path(paths.workbooks_dir.join(&manifest.local_filename)).unwrap();
    assert!(!workbook.rows.is_empty());
    assert!(manifest_path(&paths, "TSGS3_901_Synthetic")
        .unwrap()
        .is_file());

    // Legacy source is untouched.
    for (name, bytes) in original {
        assert_eq!(fs::read(legacy.join(&name)).unwrap(), bytes);
    }
    assert!(legacy.join("downloads/S3-250001.pdf").is_file());

    // Identical rerun skips existing files/manifests.
    let rerun = migrate_sa3(&config, &options).unwrap();
    assert_eq!(rerun.workbooks.copied, 0);
    assert_eq!(rerun.workbooks.skipped, 2);
    assert_eq!(rerun.manifests.copied, 0);
    assert_eq!(rerun.manifests.skipped, 2);
    assert_eq!(rerun.downloads.skipped, 1);
}

#[test]
fn migrate_sa3_requires_overwrite_when_workbook_changes_and_rejects_bad_names() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path());
    let (legacy, _) = write_legacy_sa3(dir.path());
    let options = Sa3MigrationOptions {
        source_dir: legacy.clone(),
        dry_run: false,
        overwrite: false,
    };
    migrate_sa3(&config, &options).unwrap();
    let paths = Sa3Paths::from_config(&config);

    let fixtures = fixture_indexes();
    fs::copy(
        fixtures.join("meeting_index_TSGS3_902_Minimal.xlsx"),
        legacy.join("meeting_index_TSGS3_901_Synthetic.xlsx"),
    )
    .unwrap();
    let error = migrate_sa3(&config, &options).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    let original = fs::read(fixtures.join("meeting_index_TSGS3_901_Synthetic.xlsx")).unwrap();
    assert_eq!(
        fs::read(
            paths
                .workbooks_dir
                .join("meeting_index_TSGS3_901_Synthetic.xlsx")
        )
        .unwrap(),
        original
    );

    let overwrite = Sa3MigrationOptions {
        overwrite: true,
        ..options
    };
    let report = migrate_sa3(&config, &overwrite).unwrap();
    assert_eq!(report.workbooks.copied, 1);
    assert_eq!(report.manifests.copied, 1);
    assert!(report.workbooks.skipped >= 1);
    assert_eq!(
        fs::read(
            paths
                .workbooks_dir
                .join("meeting_index_TSGS3_901_Synthetic.xlsx")
        )
        .unwrap(),
        fs::read(fixtures.join("meeting_index_TSGS3_902_Minimal.xlsx")).unwrap()
    );
    let manifest = load_manifest(&paths, "TSGS3_901_Synthetic").unwrap();
    assert_eq!(manifest.source, IndexSource::Fallback);

    let bad = tempdir().unwrap();
    let legacy_bad = bad.path().join("legacy");
    fs::create_dir_all(&legacy_bad).unwrap();
    fs::write(legacy_bad.join("meeting_index_bad name.xlsx"), b"x").unwrap();
    let error = migrate_sa3(
        &config,
        &Sa3MigrationOptions {
            source_dir: legacy_bad,
            dry_run: true,
            overwrite: false,
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("meeting identifier"), "{error}");
}

#[test]
fn migrate_sa3_validates_role_and_source_directory() {
    let dir = tempdir().unwrap();
    let config = sa3_config(dir.path());
    let options = Sa3MigrationOptions {
        source_dir: dir.path().join("missing"),
        dry_run: true,
        overwrite: false,
    };
    assert!(migrate_sa3(&config, &options).is_err());

    let wrong = Config::from_toml_str(&format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        dir.path().join("stats-state").display(),
        dir.path().join("run/stats.sock").display()
    ))
    .unwrap();
    assert!(migrate_sa3(
        &wrong,
        &Sa3MigrationOptions {
            source_dir: dir.path().to_path_buf(),
            dry_run: true,
            overwrite: false,
        }
    )
    .is_err());

    // Empty legacy dir succeeds with a zero-workbook plan.
    let empty = dir.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let report = migrate_sa3(
        &config,
        &Sa3MigrationOptions {
            source_dir: empty,
            dry_run: true,
            overwrite: false,
        },
    )
    .unwrap();
    assert_eq!(report.workbooks_validated, 0);
    assert_eq!(report.workbooks.planned, 0);
}
