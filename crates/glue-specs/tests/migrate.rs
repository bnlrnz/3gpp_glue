//! Offline migration tests for Specs legacy archive/catalog state.

use std::fs;
use std::path::Path;

use glue_3gpp::Catalog;
use glue_core::config::Config;
use glue_core::migrate::CopyStatus;
use glue_specs::index::scan_archive_dir;
use glue_specs::migrate::{migrate_specs, SpecsMigrationOptions};
use glue_specs::EnvMap;
use glue_specs::SpecsSettings;
use tempfile::tempdir;

fn specs_config(root: &Path) -> Config {
    let state_dir = root.join("target-state");
    let internal = root.join("run/internal.sock");
    let toml = format!(
        r#"role = "specs"
state_dir = "{}"
public_listener = "127.0.0.1:8080"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state_dir.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("valid specs config")
}

fn write_legacy_specs(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let legacy = root.join("spec-butler");
    let static_dir = legacy.join("static");
    fs::create_dir_all(&static_dir).unwrap();
    fs::write(static_dir.join("33511-k00.pdf"), b"%PDF-1.7 synthetic").unwrap();
    fs::write(static_dir.join("33128-h10.pdf"), b"%PDF-1.7 synthetic 2").unwrap();
    fs::write(static_dir.join("33858-i10.docx"), b"PK synthetic docx").unwrap();
    fs::write(static_dir.join("notes.txt"), b"ignored").unwrap();
    fs::write(static_dir.join("app.js"), b"static asset").unwrap();
    let data = legacy.join("data");
    fs::create_dir_all(&data).unwrap();
    let catalog = data.join("spec_titles.json");
    fs::write(
        &catalog,
        r#"{
  "generated_at": "2026-12-11T15:22:28+00:00",
  "source": "fixture",
  "series": ["33"],
  "specs": {
    "33.511": {"type": "TS", "title": "SCAS gNB", "number": "33.511", "series": "33"},
    "33.128": {"type": "TS", "title": "SCAS core", "number": "33.128", "series": "33"},
    "33.858": {"type": "TS", "title": "SCAS relay", "number": "33.858", "series": "33"}
  }
}"#,
    )
    .unwrap();
    (static_dir, catalog)
}

#[test]
fn migrate_specs_copies_archive_and_catalog_and_validates_index() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path());
    let (archive_dir, catalog_path) = write_legacy_specs(dir.path());
    let before_archive: Vec<(String, Vec<u8>)> = fs::read_dir(&archive_dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    let catalog_before = fs::read(&catalog_path).unwrap();

    let options = SpecsMigrationOptions {
        source_archive: archive_dir.clone(),
        source_catalog: Some(catalog_path.clone()),
        dry_run: true,
        overwrite: false,
    };
    let plan = migrate_specs(&config, &options).unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.archive.planned, 3);
    assert_eq!(plan.archive.copied, 0);
    assert_eq!(plan.archive_entries, 3);
    assert_eq!(plan.catalog_entries, 3);
    let settings = SpecsSettings::from_config_and_env(&config, &EnvMap::new()).unwrap();
    assert!(!settings.archive_dir.exists());
    assert!(!settings.catalog_path.exists());

    let options = SpecsMigrationOptions {
        dry_run: false,
        ..options
    };
    let report = migrate_specs(&config, &options).unwrap();
    assert!(!report.dry_run);
    assert_eq!(report.archive.planned, 3);
    assert_eq!(report.archive.copied, 3);
    assert_eq!(report.archive_entries, 3);
    assert_eq!(report.catalog_entries, 3);
    assert_eq!(
        report.catalog_copied.map(|outcome| outcome.status),
        Some(CopyStatus::Copied)
    );
    assert!(settings.archive_dir.join("33511-k00.pdf").is_file());
    assert!(settings.archive_dir.join("33858-i10.docx").is_file());
    assert!(!settings.archive_dir.join("app.js").exists());
    assert!(!settings.archive_dir.join("notes.txt").exists());
    assert_eq!(fs::read(&settings.catalog_path).unwrap(), catalog_before);

    let catalog = Catalog::load_tolerant(&settings.catalog_path);
    assert!(catalog.error.is_none());
    assert_eq!(catalog.count, 3);
    let entries = scan_archive_dir(&settings.archive_dir, &catalog.catalog).unwrap();
    assert_eq!(entries.len(), 3);
    assert!(entries
        .iter()
        .any(|entry| entry.filename == "33511-k00.pdf"));
    assert!(entries
        .iter()
        .any(|entry| entry.filename == "33858-i10.docx" && entry.fallback));

    // Legacy source files and bytes are untouched.
    assert_eq!(fs::read(&catalog_path).unwrap(), catalog_before);
    let after_archive: Vec<(String, Vec<u8>)> = fs::read_dir(&archive_dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    assert_eq!(after_archive, before_archive);

    // Identical rerun skips existing identical files.
    let rerun = migrate_specs(&config, &options).unwrap();
    assert_eq!(rerun.archive.skipped, 3);
    assert_eq!(rerun.archive.copied, 0);
    assert_eq!(rerun.catalog_entries, 3);
}

#[test]
fn migrate_specs_requires_overwrite_on_conflict_and_missing_catalog_is_allowed() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path());
    let (archive_dir, catalog_path) = write_legacy_specs(dir.path());
    let options = SpecsMigrationOptions {
        source_archive: archive_dir.clone(),
        source_catalog: Some(catalog_path.clone()),
        dry_run: false,
        overwrite: false,
    };
    migrate_specs(&config, &options).unwrap();
    let settings = SpecsSettings::from_config_and_env(&config, &EnvMap::new()).unwrap();

    fs::write(archive_dir.join("33511-k00.pdf"), b"%PDF-1.7 changed").unwrap();
    let error = migrate_specs(&config, &options).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    assert_eq!(
        fs::read(settings.archive_dir.join("33511-k00.pdf")).unwrap(),
        b"%PDF-1.7 synthetic"
    );

    let overwrite = SpecsMigrationOptions {
        overwrite: true,
        source_catalog: None,
        ..options
    };
    let report = migrate_specs(&config, &overwrite).unwrap();
    assert_eq!(
        fs::read(settings.archive_dir.join("33511-k00.pdf")).unwrap(),
        b"%PDF-1.7 changed"
    );
    assert_eq!(report.catalog_entries, 0);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("catalog")));
}

#[test]
fn migrate_specs_rejects_wrong_role_and_malformed_catalog() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path());
    let (archive_dir, catalog_path) = write_legacy_specs(dir.path());
    fs::write(&catalog_path, b"not json").unwrap();
    let options = SpecsMigrationOptions {
        source_archive: archive_dir,
        source_catalog: Some(catalog_path),
        dry_run: true,
        overwrite: false,
    };
    let error = migrate_specs(&config, &options).unwrap_err();
    assert!(error.to_string().contains("invalid catalog"), "{error}");

    let stats_like = Config::from_toml_str(&format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        dir.path().join("stats-state").display(),
        dir.path().join("run/stats.sock").display()
    ))
    .unwrap();
    let error = migrate_specs(&stats_like, &options).unwrap_err();
    assert!(error.to_string().contains("role `specs`"), "{error}");
}
