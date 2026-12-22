use std::path::Path;
use std::time::Duration;

use glue_core::config::{Config, Role};
use glue_specs::{
    EnvMap, FetchOptions, SpecsFetchSettings, SpecsSettings, SpecsSettingsError,
    DEFAULT_FETCH_TIMEOUT_SECS, DEFAULT_REMOTE_ARCHIVE_ROOT, DEFAULT_REMOTE_PDF_ROOT,
    DEFAULT_SCAN_INTERVAL_SECS, DEFAULT_TRANSPORT_BASE_URL, ENV_CATALOG, ENV_DOWNLOADER,
    ENV_FETCH_TIMEOUT, ENV_NO_WATCHER, ENV_RELEASES, ENV_SCAN_INTERVAL, ENV_STATIC,
};
use tempfile::tempdir;

fn specs_config(dir: &Path, specs_section: &str) -> Config {
    let state_dir = dir.join("state");
    let internal = dir.join("internal.sock");
    let toml = format!(
        r#"
role = "specs"
state_dir = "{}"
public_listener = "127.0.0.1:8080"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_OPERATOR_TOKEN" }}

{specs_section}
"#,
        state_dir.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("test config is valid")
}

fn settings_with_section(dir: &Path, section: &str, env: &EnvMap) -> SpecsSettings {
    let config = specs_config(dir, section);
    SpecsSettings::from_config_and_env(&config, env).expect("settings resolve")
}

#[test]
fn defaults_use_canonical_state_paths_and_legacy_defaults() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path(), "");
    let settings = SpecsSettings::from_config_and_env(&config, &EnvMap::new()).unwrap();

    let state = dir.path().join("state");
    assert_eq!(settings.state_dir, state);
    assert_eq!(settings.archive_dir, state.join("archive"));
    assert_eq!(settings.catalog_path, state.join("catalog.json"));
    assert_eq!(settings.scan_interval, DEFAULT_SCAN_INTERVAL_SECS);
    assert_eq!(settings.effective_scan_interval(), 60.0);
    assert!(settings.watcher_enabled);
    assert!(!settings.fetch_enabled);
    assert!(settings.major_versions.is_empty());
    assert_eq!(
        settings.fetch_timeout,
        Duration::from_secs_f64(DEFAULT_FETCH_TIMEOUT_SECS)
    );
    assert_eq!(settings.fetch_timeout, Duration::from_secs(3600));
    assert_eq!(settings.archive_root, DEFAULT_REMOTE_ARCHIVE_ROOT);
    assert_eq!(settings.pdf_root, DEFAULT_REMOTE_PDF_ROOT);
    assert_eq!(settings.transport_base_url, DEFAULT_TRANSPORT_BASE_URL);
    assert!(settings.seed_catalog_on_startup);

    // Fetch settings conversion preserves P1-09 defaults and resolved fields.
    let fetch: SpecsFetchSettings = settings.to_fetch_settings();
    assert_eq!(fetch.archive_dir, settings.archive_dir);
    assert_eq!(fetch.catalog_path, settings.catalog_path);
    assert_eq!(fetch.timeout, Duration::from_secs(3600));
    assert_eq!(fetch.archive_root, "/ftp/Specs/archive");
    assert_eq!(fetch.pdf_root, "/ftp/Specs/PDF");
    assert!(fetch.major_versions.is_empty());
    assert!(fetch.transport.is_none());
    assert!(fetch.converter.is_none());
    assert!(fetch.index.is_none());
    let defaults = FetchOptions::default();
    assert_eq!(fetch.fetch_options(), defaults);
    assert!(defaults.latest_only);
    assert!(defaults.pdf);
    assert!(defaults.purge);
    assert!(!defaults.extract);
    assert!(!defaults.prefer_pdf);
    assert!(!defaults.force);
    assert!(!defaults.dry_run);
    let _: SpecsFetchSettings = (&settings).into();
}

#[test]
fn explicit_toml_paths_override_env_and_env_fills_missing() {
    let dir = tempdir().unwrap();
    let toml_archive = dir.path().join("toml-archive");
    let toml_catalog = dir.path().join("toml-catalog.json");
    let section = format!(
        "[specs]\narchive_dir = \"{}\"\ncatalog_path = \"{}\"\n",
        toml_archive.display(),
        toml_catalog.display()
    );
    let env = EnvMap::new()
        .with(
            ENV_STATIC,
            dir.path().join("env-archive").display().to_string(),
        )
        .with(
            ENV_CATALOG,
            dir.path().join("env-catalog.json").display().to_string(),
        );
    let settings = settings_with_section(dir.path(), &section, &env);
    assert_eq!(settings.archive_dir, toml_archive);
    assert_eq!(settings.catalog_path, toml_catalog);

    let env_archive = dir.path().join("env-archive");
    let env_catalog = dir.path().join("env-catalog.json");
    let env = EnvMap::new()
        .with(ENV_STATIC, env_archive.display().to_string())
        .with(ENV_CATALOG, env_catalog.display().to_string());
    let settings = settings_with_section(dir.path(), "", &env);
    assert_eq!(settings.archive_dir, env_archive);
    assert_eq!(settings.catalog_path, env_catalog);
}

#[test]
fn empty_env_paths_are_treated_as_unset() {
    let dir = tempdir().unwrap();
    let env = EnvMap::new().with(ENV_STATIC, "   ").with(ENV_CATALOG, "");
    let settings = settings_with_section(dir.path(), "", &env);
    let state = dir.path().join("state");
    assert_eq!(settings.archive_dir, state.join("archive"));
    assert_eq!(settings.catalog_path, state.join("catalog.json"));
}

#[test]
fn releases_parse_trim_lowercase_dedupe_and_preserve_order() {
    let dir = tempdir().unwrap();
    let env = EnvMap::new().with(ENV_RELEASES, " J, h, , H , k, j ,9 ");
    let settings = settings_with_section(dir.path(), "", &env);
    assert_eq!(settings.major_versions, ["j", "h", "k", "9"]);

    let empty = settings_with_section(dir.path(), "", &EnvMap::new().with(ENV_RELEASES, " , "));
    assert!(empty.major_versions.is_empty());

    let error = SpecsSettings::from_config_and_env(
        &specs_config(dir.path(), ""),
        &EnvMap::new().with(ENV_RELEASES, "hh,k"),
    )
    .unwrap_err();
    assert!(matches!(error, SpecsSettingsError::InvalidReleases { .. }));

    let error = SpecsSettings::from_config_and_env(
        &specs_config(dir.path(), ""),
        &EnvMap::new().with(ENV_RELEASES, "!"),
    )
    .unwrap_err();
    assert!(matches!(error, SpecsSettingsError::InvalidReleases { .. }));
}

#[test]
fn fetch_timeout_parses_integer_and_fraction_and_rejects_invalid() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path(), "");
    let settings =
        SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_FETCH_TIMEOUT, "12"))
            .unwrap();
    assert_eq!(settings.fetch_timeout, Duration::from_secs(12));

    let settings =
        SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_FETCH_TIMEOUT, "12.5"))
            .unwrap();
    assert_eq!(settings.fetch_timeout, Duration::from_secs_f64(12.5));

    for bad in ["0", "-1", "abc", "NaN", "inf", ""] {
        let error = SpecsSettings::from_config_and_env(
            &config,
            &EnvMap::new().with(ENV_FETCH_TIMEOUT, bad),
        )
        .unwrap_err();
        assert!(
            matches!(error, SpecsSettingsError::InvalidFetchTimeout { .. }),
            "value {bad:?} -> {error:?}"
        );
    }
}

#[test]
fn scan_interval_parses_and_rejects_negative_or_non_finite_values() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path(), "");
    for bad in ["abc", "-1", "NaN", "inf", "-inf", ""] {
        let error = SpecsSettings::from_config_and_env(
            &config,
            &EnvMap::new().with(ENV_SCAN_INTERVAL, bad),
        )
        .unwrap_err();
        assert!(
            matches!(error, SpecsSettingsError::InvalidScanInterval { .. }),
            "value {bad:?} -> {error:?}"
        );
    }

    let settings =
        SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_SCAN_INTERVAL, "15.5"))
            .unwrap();
    assert_eq!(settings.scan_interval, 15.5);
    assert_eq!(settings.effective_scan_interval(), 15.5);

    let settings =
        SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_SCAN_INTERVAL, "0"))
            .unwrap();
    assert_eq!(settings.scan_interval, 0.0);
    assert_eq!(settings.effective_scan_interval(), 0.5);

    let settings =
        SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_SCAN_INTERVAL, "0.1"))
            .unwrap();
    assert_eq!(settings.effective_scan_interval(), 0.5);
}

#[test]
fn no_watcher_only_disables_when_exactly_one() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path(), "");

    let disabled =
        SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_NO_WATCHER, "1"))
            .unwrap();
    assert!(!disabled.watcher_enabled);

    for value in ["0", "true", "yes", " 1", "1 ", "", "2"] {
        let settings =
            SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_NO_WATCHER, value))
                .unwrap();
        assert!(
            settings.watcher_enabled,
            "SPEC_BUTLER_NO_WATCHER={value:?} must keep the watcher enabled"
        );
    }
}

#[test]
fn downloader_env_enables_native_transport_configuration() {
    let dir = tempdir().unwrap();
    let config = specs_config(dir.path(), "");

    for value in ["", "   "] {
        let settings =
            SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_DOWNLOADER, value))
                .unwrap();
        assert!(!settings.fetch_enabled);
    }

    let settings = SpecsSettings::from_config_and_env(
        &config,
        &EnvMap::new().with(
            ENV_DOWNLOADER,
            "/opt/3gpp_spec_downloader/spec_downloader.py",
        ),
    )
    .unwrap();
    assert!(settings.fetch_enabled);
    assert_eq!(settings.transport_base_url, "https://www.3gpp.org");
    assert_eq!(settings.archive_root, "/ftp/Specs/archive");
    assert_eq!(settings.pdf_root, "/ftp/Specs/PDF");
    assert_eq!(settings.major_versions, Vec::<String>::new());
}

#[test]
fn non_specs_role_is_rejected_with_clear_error() {
    let dir = tempdir().unwrap();
    let toml = format!(
        r#"
role = "stats"
state_dir = "{}"
internal_listener = "{}"
"#,
        dir.path().join("state").display(),
        dir.path().join("internal.sock").display()
    );
    let config = Config::from_toml_str(&toml).unwrap();
    assert_eq!(config.role, Role::Stats);
    let error = SpecsSettings::from_config_and_env(&config, &EnvMap::new()).unwrap_err();
    match error {
        SpecsSettingsError::WrongRole { actual } => assert_eq!(actual, Role::Stats),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(error.to_string().contains("expected role `specs`"));
}

#[test]
fn env_map_can_be_built_from_process_environment_snapshot() {
    let snapshot = EnvMap::from_process_env();
    // The current process always has some environment on supported hosts; we
    // only verify the API works without panicking and returns consistent data.
    let _ = snapshot.is_empty();
    let _ = snapshot.len();
    let _ = snapshot.contains("PATH");
}

#[test]
fn seed_catalog_settings_default_true() {
    let dir = tempdir().unwrap();
    let settings = settings_with_section(dir.path(), "", &EnvMap::new());
    assert!(settings.seed_catalog_on_startup);
}
