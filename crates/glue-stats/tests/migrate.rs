//! Offline migration tests for legacy Stats state.

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use glue_core::config::Config;
use glue_core::migrate::CopyStatus;
use glue_stats::migrate::{migrate_stats, StatsMigrationOptions};
use glue_stats::resolve::Resolver;
use glue_stats::runs::RunStore;
use glue_stats::schema::ensure_stats_schema;
use glue_stats::settings::{EnvMap, StatsSettings};
use rusqlite::Connection;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
  </cellXfs>
</styleSheet>
"#;

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn column_letter(index: usize) -> String {
    let mut number = index + 1;
    let mut out = String::new();
    while number > 0 {
        let remainder = (number - 1) % 26;
        out.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    out
}

fn sheet_row(row: usize, cells: &[&str]) -> String {
    let mut xml = format!(r#"<row r="{row}">"#);
    for (column, text) in cells.iter().enumerate() {
        let reference = format!("{}{}", column_letter(column), row);
        xml.push_str(&format!(
            r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
            xml_escape(text)
        ));
    }
    xml.push_str("</row>");
    xml
}

fn build_sa3_xlsx() -> Vec<u8> {
    let headers = [
        "Source",
        "Spec",
        "Type",
        "TDoc Status",
        "Related WIs",
        "Agenda item description",
        "Contact",
        "Title",
    ];
    let rows = [
        [
            "BSI (DE)",
            "33.501",
            "CR",
            "approved",
            "SCAS_5G",
            "A",
            "Ben",
            "Title 501",
        ],
        [
            "Huawei",
            "33.501",
            "CR",
            "agreed",
            "SCAS_5G",
            "B",
            "Other",
            "Huawei doc",
        ],
    ];
    let mut sheet = sheet_row(1, &headers);
    for (index, row) in rows.iter().enumerate() {
        sheet.push_str(&sheet_row(index + 2, row));
    }
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>
"#;
    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="TDoc List" sheetId="1" r:id="rId1"/></sheets>
</workbook>
"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
    let sheet_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet}</sheetData>
</worksheet>
"#
    );
    let entries = [
        ("[Content_Types].xml", content_types.as_bytes().to_vec()),
        ("_rels/.rels", package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml", workbook.as_bytes().to_vec()),
        (
            "xl/_rels/workbook.xml.rels",
            workbook_rels.as_bytes().to_vec(),
        ),
        ("xl/styles.xml", STYLES_XML.as_bytes().to_vec()),
        ("xl/worksheets/sheet1.xml", sheet_xml.into_bytes()),
    ];
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        writer
            .start_file(
                name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(&data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn stats_config(root: &Path) -> Config {
    let state_dir = root.join("target-state");
    let internal = root.join("run/internal.sock");
    let toml = format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        state_dir.display(),
        internal.display()
    );
    Config::from_toml_str(&toml).expect("valid Stats config")
}

fn create_stats_db(path: &Path) -> Connection {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut conn = Connection::open(path).unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    conn.execute(
        "INSERT INTO snapshot(kind, key, fetched_at, sha256, body) \
         VALUES ('meetings', 'm', '2026-01-01T00:00:00Z', 'abc', '{}')",
        [],
    )
    .unwrap();
    conn
}

fn write_legacy_stats(root: &Path) -> PathBuf {
    let legacy = root.join("legacy-stats");
    fs::create_dir_all(legacy.join("cache")).unwrap();
    fs::write(legacy.join("cache/meetings.json"), b"{\"meetings\":[]}").unwrap();
    fs::write(legacy.join("cache/part_1.json"), b"{\"participants\":[]}").unwrap();
    let _conn = create_stats_db(&legacy.join("db/3gpp.sqlite"));
    let workbook_dir = legacy.clone();
    fs::write(
        workbook_dir.join("TDoc_List_Meeting_SA3#130.xlsx"),
        build_sa3_xlsx(),
    )
    .unwrap();
    fs::write(
        workbook_dir.join("TDoc_List_Meeting_SA3#131.xlsx"),
        build_sa3_xlsx(),
    )
    .unwrap();
    fs::write(
        legacy.join("meetings.toml"),
        "meetings = [\n  { file = \"TDoc_List_Meeting_SA3#130.xlsx\", label = \"SA3#130-Prague\", date = \"2026-10-23\" },\n]\n",
    )
    .unwrap();
    fs::create_dir_all(legacy.join("gpp_stats/resolve")).unwrap();
    fs::write(
        legacy.join("gpp_stats/resolve/overrides.csv"),
        "name,country,source\nAcme GmbH,Germany,review\n",
    )
    .unwrap();
    fs::write(
        legacy.join("gpp_stats/resolve/review.csv"),
        "org_id,name,attendance,registration_country,country,note\n1,Acme GmbH,3,DE,,\n",
    )
    .unwrap();
    // Curated output artifacts: root images + matching sidecar, out/ tree, and
    // unrelated files that must not be imported.
    fs::write(legacy.join("contributions_per_spec.png"), b"fake png").unwrap();
    fs::write(legacy.join("contributions_per_spec.txt"), b"sidecar").unwrap();
    fs::write(legacy.join("requirements.txt"), b"must not import").unwrap();
    fs::create_dir_all(legacy.join("out")).unwrap();
    fs::write(legacy.join("out/country_shares.png"), b"out png").unwrap();
    fs::write(legacy.join("out/country_shares.txt"), b"out sidecar").unwrap();
    legacy
}

#[test]
fn migrate_stats_copies_snapshots_database_workbooks_registry_resolution_and_artifacts() {
    let dir = tempdir().unwrap();
    let config = stats_config(dir.path());
    let legacy = write_legacy_stats(dir.path());
    let mut options = StatsMigrationOptions::with_source_root(&legacy);
    options.dry_run = true;
    options.created_at = Some(
        chrono::DateTime::parse_from_rfc3339("2026-12-23T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    );
    let plan = migrate_stats(&config, &options).unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.database.status, CopyStatus::WouldCopy);
    assert_eq!(plan.database.snapshots, 1);
    assert_eq!(plan.snapshots.planned, 2);
    assert_eq!(plan.workbooks.planned, 1);
    assert!(plan.registry.is_some());
    assert_eq!(plan.resolution.planned, 2);
    let artifacts = plan.artifacts.as_ref().expect("artifact plan");
    assert_eq!(artifacts.planned_files, 4);
    assert_eq!(artifacts.artifact_count, 0);
    assert_eq!(artifacts.run_id, None);
    let settings = StatsSettings::from_config_and_env(&config, &EnvMap::new());
    assert!(!settings.paths.state_dir.exists());

    options.dry_run = false;
    let report = migrate_stats(&config, &options).unwrap();
    assert_eq!(report.database.status, CopyStatus::Copied);
    assert_eq!(report.database.snapshots, 1);
    assert_eq!(report.snapshots.copied, 2);
    assert_eq!(report.workbooks.copied, 1);
    assert_eq!(
        report.registry.as_ref().map(|item| item.outcome.status),
        Some(CopyStatus::Copied)
    );
    assert_eq!(report.resolution.copied, 2);
    let artifacts = report.artifacts.as_ref().expect("artifact import");
    assert!(artifacts.created);
    assert_eq!(artifacts.artifact_count, 4);
    assert_eq!(artifacts.skipped_count, 0);
    let run_id = artifacts.run_id.clone().expect("run id");

    let paths = &settings.paths;
    assert!(paths.snapshots_dir.join("meetings.json").is_file());
    assert!(paths.snapshots_dir.join("part_1.json").is_file());
    assert!(paths
        .workbooks_dir
        .join("TDoc_List_Meeting_SA3#130.xlsx")
        .is_file());
    assert!(!paths
        .workbooks_dir
        .join("TDoc_List_Meeting_SA3#131.xlsx")
        .exists());
    assert!(paths.registry_path.is_file());
    Resolver::new(Some(&paths.resolution_dir.join("overrides.csv"))).unwrap();
    assert!(paths.resolution_dir.join("review.csv").is_file());

    let store = RunStore::open(&paths.artifacts_dir, &paths.control_db_path).unwrap();
    let runs = store.list_runs(10).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].run_id, run_id);
    let names: Vec<String> = store
        .list_artifacts(&run_id)
        .unwrap()
        .into_iter()
        .map(|artifact| artifact.name)
        .collect();
    assert!(names.contains(&"contributions_per_spec.png".to_owned()));
    assert!(names.contains(&"contributions_per_spec.txt".to_owned()));
    assert!(names.contains(&"out/country_shares.png".to_owned()));
    assert!(names.contains(&"out/country_shares.txt".to_owned()));
    assert!(!names.iter().any(|name| name.contains("requirements")));

    // Legacy source untouched.
    assert!(legacy.join("gpp_stats/resolve/overrides.csv").is_file());
    assert!(legacy.join("out/country_shares.png").is_file());
    assert!(legacy.join("requirements.txt").is_file());
    assert!(legacy.join("TDoc_List_Meeting_SA3#131.xlsx").is_file());
}

#[test]
fn migrate_stats_is_idempotent_for_artifacts_and_requires_overwrite_for_database_changes() {
    let dir = tempdir().unwrap();
    let config = stats_config(dir.path());
    let legacy = write_legacy_stats(dir.path());
    let mut options = StatsMigrationOptions::with_source_root(&legacy);
    options.created_at = Some(
        chrono::DateTime::parse_from_rfc3339("2026-12-23T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    );
    migrate_stats(&config, &options).unwrap();
    let settings = StatsSettings::from_config_and_env(&config, &EnvMap::new());
    let paths = &settings.paths;

    let writer = Connection::open(legacy.join("db/3gpp.sqlite")).unwrap();
    writer
        .execute(
            "INSERT INTO snapshot(kind, key, fetched_at, sha256, body) \
             VALUES ('participants', 'p', '2026-01-02T00:00:00Z', 'def', '{}')",
            [],
        )
        .unwrap();
    let error = migrate_stats(&config, &options).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    let target_db = Connection::open(&paths.database_path).unwrap();
    let rows: i64 = target_db
        .query_row("SELECT COUNT(*) FROM snapshot", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    drop(target_db);

    options.overwrite = true;
    let report = migrate_stats(&config, &options).unwrap();
    assert_eq!(report.database.snapshots, 2);
    let target_db = Connection::open(&paths.database_path).unwrap();
    let rows: i64 = target_db
        .query_row("SELECT COUNT(*) FROM snapshot", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 2);
    // Files are identical and skipped; artifacts reuse the existing run.
    assert_eq!(report.snapshots.copied, 0);
    assert_eq!(report.snapshots.skipped, 2);
    assert_eq!(report.workbooks.skipped, 1);
    let artifacts = report.artifacts.expect("artifact import");
    assert!(!artifacts.created);
    let store = RunStore::open(&paths.artifacts_dir, &paths.control_db_path).unwrap();
    assert_eq!(store.count_runs().unwrap(), 1);
}

#[test]
fn migrate_stats_validates_role_and_skips_artifacts_when_requested() {
    let dir = tempdir().unwrap();
    let config = stats_config(dir.path());
    let legacy = write_legacy_stats(dir.path());
    let mut options = StatsMigrationOptions::with_source_root(&legacy);
    options.import_artifacts = false;
    options.dry_run = true;
    let plan = migrate_stats(&config, &options).unwrap();
    assert!(plan.artifacts.is_none());
    assert_eq!(plan.database.status, CopyStatus::WouldCopy);

    let wrong = Config::from_toml_str(&format!(
        "role = \"scas\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n[auth]\noperator_credential = {{ env = \"X\" }}\n",
        dir.path().join("scas-state").display(),
        dir.path().join("run/scas-pub.sock").display(),
        dir.path().join("run/scas.sock").display()
    ))
    .unwrap();
    assert!(migrate_stats(&wrong, &options).is_err());

    let missing = dir.path().join("missing");
    let mut missing_options = StatsMigrationOptions::with_source_root(missing);
    missing_options.dry_run = true;
    assert!(migrate_stats(&config, &missing_options).is_err());
}
