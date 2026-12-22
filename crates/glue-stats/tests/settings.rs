//! Stats settings/paths resolution tests (P4-02).

use std::fs;
use std::path::Path;

use glue_core::config::Config;
use glue_stats::settings::{
    EnvMap, StatsPaths, StatsSettings, DEFAULT_PERIOD_START, ENV_DATA_DIR, ENV_DB, ENV_RAW_DIR,
};
use tempfile::tempdir;

fn stats_config(dir: &Path, stats_section: &str) -> Config {
    let state_dir = dir.join("state");
    let internal = dir.join("internal.sock");
    let toml = format!(
        r#"
role = "stats"
state_dir = "{}"
internal_listener = "{}"

{stats_section}
"#,
        state_dir.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("test config is valid")
}

fn settings_with_section(dir: &Path, section: &str, env: &EnvMap) -> StatsSettings {
    let config = stats_config(dir, section);
    StatsSettings::from_config_and_env(&config, env)
}

#[test]
fn defaults_use_canonical_state_paths() {
    let dir = tempdir().unwrap();
    let config = stats_config(dir.path(), "");
    let state = dir.path().join("state");
    let settings = StatsSettings::from_config_and_env(&config, &EnvMap::new());

    assert_eq!(settings.paths.state_dir, state);
    assert_eq!(settings.paths.snapshots_dir, state.join("snapshots"));
    assert_eq!(settings.paths.database_path, state.join("3gpp.sqlite"));
    assert_eq!(settings.paths.artifacts_dir, state.join("artifacts"));
    assert_eq!(settings.paths.workbooks_dir, state.join("workbooks"));
    assert_eq!(settings.paths.registry_path, state.join("meetings.toml"));
    assert_eq!(settings.paths.resolution_dir, state.join("resolution"));
    assert_eq!(settings.paths.control_db_path, state.join("operations.db"));
    assert_eq!(settings.paths.lock_dir, state.join("locks"));

    assert_eq!(settings.paths(), &settings.paths);
    assert_eq!(settings.database_path(), settings.paths.database_path);
    assert_eq!(settings.snapshots_dir(), settings.paths.snapshots_dir);
    assert_eq!(settings.artifacts_dir(), settings.paths.artifacts_dir);
    assert_eq!(DEFAULT_PERIOD_START, "2016-01-01");

    // `from_config` is equivalent to resolving with an empty env map.
    let from_config = StatsSettings::from_config(&config);
    assert_eq!(from_config, settings);
    let paths = StatsPaths::from_config(&config);
    assert_eq!(paths, settings.paths);
    let converted: StatsPaths = (&settings).into();
    assert_eq!(converted, settings.paths);
    let owned: StatsPaths = settings.clone().into();
    assert_eq!(owned, settings.paths);
}

#[test]
fn explicit_toml_overrides_env_and_env_fills_missing_paths() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let toml_snapshots = dir.path().join("toml-snapshots");
    let toml_db = dir.path().join("toml-3gpp.sqlite");
    let toml_artifacts = dir.path().join("toml-artifacts");
    let section = format!(
        "[stats]\nsnapshots_dir = \"{}\"\ndatabase_path = \"{}\"\nartifacts_dir = \"{}\"\n",
        toml_snapshots.display(),
        toml_db.display(),
        toml_artifacts.display()
    );
    let env = EnvMap::new()
        .with(
            ENV_RAW_DIR,
            dir.path().join("env-raw").display().to_string(),
        )
        .with(ENV_DB, dir.path().join("env.sqlite").display().to_string())
        .with(
            ENV_DATA_DIR,
            dir.path().join("env-data").display().to_string(),
        );
    let settings = settings_with_section(dir.path(), &section, &env);
    assert_eq!(settings.paths.snapshots_dir, toml_snapshots);
    assert_eq!(settings.paths.database_path, toml_db);
    assert_eq!(settings.paths.artifacts_dir, toml_artifacts);

    let env_raw = dir.path().join("env-raw");
    let env_db = dir.path().join("env.sqlite");
    let env_artifacts = dir.path().join("toml-artifacts");
    let section = format!("[stats]\nartifacts_dir = \"{}\"\n", env_artifacts.display());
    let settings = settings_with_section(dir.path(), &section, &env);
    assert_eq!(settings.paths.snapshots_dir, env_raw);
    assert_eq!(settings.paths.database_path, env_db);
    assert_eq!(settings.paths.artifacts_dir, env_artifacts);
    assert_eq!(settings.paths.workbooks_dir, state.join("workbooks"));
    assert_eq!(settings.paths.registry_path, state.join("meetings.toml"));
    assert_eq!(settings.paths.resolution_dir, state.join("resolution"));
    assert_eq!(settings.paths.control_db_path, state.join("operations.db"));
    assert_eq!(settings.paths.lock_dir, state.join("locks"));
}

#[test]
fn data_dir_env_provides_legacy_snapshot_and_database_defaults() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let data = dir.path().join("legacy-data");
    fs::create_dir_all(&data).unwrap();

    // Without a `raw/` directory, the legacy snapshot default is `cache/`.
    let env = EnvMap::new().with(ENV_DATA_DIR, data.display().to_string());
    let settings = settings_with_section(dir.path(), "", &env);
    assert_eq!(settings.paths.snapshots_dir, data.join("cache"));
    assert_eq!(
        settings.paths.database_path,
        data.join("db").join("3gpp.sqlite")
    );
    // New role-owned paths remain under the configured state_dir.
    assert_eq!(settings.paths.artifacts_dir, state.join("artifacts"));
    assert_eq!(settings.paths.workbooks_dir, state.join("workbooks"));
    assert_eq!(settings.paths.registry_path, state.join("meetings.toml"));
    assert_eq!(settings.paths.resolution_dir, state.join("resolution"));
    assert_eq!(settings.paths.control_db_path, state.join("operations.db"));
    assert_eq!(settings.paths.lock_dir, state.join("locks"));

    // If `raw/` exists, legacy prefers it over `cache/`.
    fs::create_dir_all(data.join("raw")).unwrap();
    let settings = settings_with_section(dir.path(), "", &env);
    assert_eq!(settings.paths.snapshots_dir, data.join("raw"));

    // Individual env overrides still win over GPPSTATS_DATA_DIR.
    let raw_override = dir.path().join("raw-override");
    let db_override = dir.path().join("db-override.sqlite");
    let env_with_overrides = EnvMap::new()
        .with(ENV_DATA_DIR, data.display().to_string())
        .with(ENV_RAW_DIR, raw_override.display().to_string())
        .with(ENV_DB, db_override.display().to_string());
    let settings = settings_with_section(dir.path(), "", &env_with_overrides);
    assert_eq!(settings.paths.snapshots_dir, raw_override);
    assert_eq!(settings.paths.database_path, db_override);

    // TOML wins over GPPSTATS_DATA_DIR.
    let toml_snapshots = dir.path().join("toml-snapshots");
    let toml_db = dir.path().join("toml.sqlite");
    let section = format!(
        "[stats]\nsnapshots_dir = \"{}\"\ndatabase_path = \"{}\"\n",
        toml_snapshots.display(),
        toml_db.display()
    );
    let settings = settings_with_section(dir.path(), &section, &env);
    assert_eq!(settings.paths.snapshots_dir, toml_snapshots);
    assert_eq!(settings.paths.database_path, toml_db);
}

#[test]
fn empty_or_whitespace_env_values_are_ignored() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let env = EnvMap::new()
        .with(ENV_DATA_DIR, "")
        .with(ENV_RAW_DIR, "   ")
        .with(ENV_DB, "\t");
    let settings = settings_with_section(dir.path(), "", &env);
    assert_eq!(settings.paths.snapshots_dir, state.join("snapshots"));
    assert_eq!(settings.paths.database_path, state.join("3gpp.sqlite"));
}

#[test]
fn env_map_helpers_treat_blank_as_unset_and_snapshot_values() {
    let env = EnvMap::new()
        .with("A", "")
        .with("B", "  ")
        .with("C", " value ");
    assert_eq!(env.non_empty("A"), None);
    assert_eq!(env.non_empty("B"), None);
    assert_eq!(env.non_empty("C"), Some("value"));
    assert!(env.contains("A"));
    assert_eq!(env.get("A"), Some(""));
    assert_eq!(env.len(), 3);
    assert!(!env.is_empty());

    let mut mutable = EnvMap::new();
    mutable.insert("X", "1");
    assert_eq!(mutable.get("X"), Some("1"));
    assert!(EnvMap::new().is_empty());

    let collected: EnvMap = [("K".to_owned(), "V".to_owned())].into_iter().collect();
    assert_eq!(collected.get("K"), Some("V"));
}
