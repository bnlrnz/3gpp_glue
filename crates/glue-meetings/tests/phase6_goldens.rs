#![forbid(unsafe_code)]
//! Phase 6 Mirko golden replays (`S6-35`: `G-MIRKO`, `P`, `G-MAIL`, `I-MIRKO`).
//!
//! Committed synthetic fixtures under `fixtures/mirko/` are replayed through
//! the real S6-01..S6-30 implementations and compared byte-for-byte with
//! committed JSON/Markdown goldens under `fixtures/mirko/goldens/phase6/`.
//!
//! Normal tests only read committed inputs and goldens; they never regenerate
//! files and require no network, Python, LibreOffice or legacy state. The
//! ignored `regenerate_phase6_goldens` test is the explicit review helper
//! documented in `fixtures/mirko/goldens/README.md`.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use glue_meetings::blobs::BlobStore;
use glue_meetings::config::MeetingConfig;
use glue_meetings::db::{open_mirko_db, open_mirko_db_read_only};
use glue_meetings::export::{export_markdown, render_markdown, ExportOptions};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::lineage::filter::{filters_from_config, visible_lineage, LineageFilters};
use glue_meetings::lineage::layout::layout_visible_lineage_with_options;
use glue_meetings::mail::ingest::{
    MailIngestResult, MailIngestor, PruneSummary, EML_STATE_KEY, MBOX_STATE_KEY,
    THUNDERBIRD_STATE_KEY,
};
use glue_meetings::mail::source::{MailScanOptions, MailSourceKind, MailSourceState};
use glue_meetings::migrations::LATEST_SCHEMA_VERSION;
use glue_meetings::policy::{
    find_meeting_tags, IdentityPolicy, MeetingTagMatch, SessionPolicy, TagMatchMode, TdocMatch,
    TextContext,
};
use glue_meetings::repository::collab::{sync_status, SyncStatusQuery};
use glue_meetings::repository::lineage::{lineage, LineageQuery};
use glue_meetings::repository::tdocs::{
    get_tdoc, list_mail, list_tdocs, search_mail, timeline, MailListQuery, TdocListQuery,
};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const REGENERATE_HINT: &str =
    "cargo test -p glue-meetings --test phase6_goldens regenerate_phase6_goldens -- --ignored";
const FIXED_AT: &str = "2026-10-16T15:00:00Z";
const EXPORT_DEFAULT_GOLDEN: &str = "export_default.golden.md";
const EXPORT_ALL_MAIL_GOLDEN: &str = "export_all_mail.golden.md";
const FIXED_MAIL_INGESTED_AT: &str = "2026-10-16T12:00:00.000000Z";
const FIXED_LEGACY_META_AT: &str = "2026-10-16T10:00:00.000000Z";
const CONFIG_FILES: [&str; 5] = [
    "minimal.json",
    "full.json",
    "legacy_lineage.json",
    "unknown_keys.json",
    "meeting_tags_override.json",
];
const MAIL_FTS_QUERIES: [&str; 6] = [
    "fictional",
    "review",
    "duplicate",
    "decoy",
    "S3-269002",
    "S3-269012",
];

fn fixed_at() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(FIXED_AT)
        .expect("valid fixed timestamp")
        .with_timezone(&Utc)
}

fn fixed_legacy_at() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-16T12:00:00Z")
        .expect("valid fixed timestamp")
        .with_timezone(&Utc)
}

fn golden_dir() -> PathBuf {
    support::fixtures_root().join("goldens/phase6")
}

fn golden_path(name: &str) -> PathBuf {
    golden_dir().join(name)
}

fn pretty_json(value: &Value) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn read_golden_json(name: &str) -> Result<Value, Box<dyn Error>> {
    let path = golden_path(name);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read golden {}: {error}", path.display()));
    Ok(serde_json::from_str(&text)?)
}

fn assert_golden_json(name: &str, actual: &Value) -> TestResult {
    let expected = read_golden_json(name)?;
    assert_eq!(
        actual, &expected,
        "golden mismatch in fixtures/mirko/goldens/phase6/{name}; review and regenerate with: {REGENERATE_HINT}"
    );
    Ok(())
}

fn write_golden_json(name: &str, value: &Value) -> TestResult {
    fs::create_dir_all(golden_dir())?;
    fs::write(golden_path(name), pretty_json(value)?)?;
    Ok(())
}

fn assert_golden_text(name: &str, actual: &str) -> TestResult {
    let path = golden_path(name);
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read golden {}: {error}", path.display()));
    assert_eq!(
        actual, expected,
        "golden mismatch in fixtures/mirko/goldens/phase6/{name}; review and regenerate with: {REGENERATE_HINT}"
    );
    Ok(())
}

fn write_golden_text(name: &str, text: &str) -> TestResult {
    fs::create_dir_all(golden_dir())?;
    fs::write(golden_path(name), text)?;
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Normalize an absolute fixture path to the repository-relative form used in
/// committed goldens. Temporary directory paths are never written.
fn normalized_fixture_path(raw: &str) -> String {
    if let Some(index) = raw.find("fixtures/mirko") {
        raw[index..].replace('\\', "/")
    } else {
        raw.to_owned()
    }
}

fn sqlite_value_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => json!(value),
        ValueRef::Real(value) => serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(value.to_string())),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(format!("blob:{}", sha256_hex(bytes))),
    }
}

fn dump_table(conn: &Connection, table: &str) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut info = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let columns: Vec<String> = info
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\" ORDER BY rowid"))?;
    let mut rows = statement.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let mut object = Map::new();
        for (index, column) in columns.iter().enumerate() {
            object.insert(column.clone(), sqlite_value_json(row.get_ref(index)?));
        }
        result.push(Value::Object(object));
    }
    Ok(result)
}

fn table_counts(conn: &Connection) -> Result<BTreeMap<String, i64>, Box<dyn Error>> {
    let mut counts = BTreeMap::new();
    for table in glue_meetings::migrations::REQUIRED_TABLES {
        let count: i64 =
            conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
                row.get(0)
            })?;
        counts.insert((*table).to_owned(), count);
    }
    Ok(counts)
}

fn migration_rows(conn: &Connection) -> Result<Vec<(i64, String)>, Box<dyn Error>> {
    let mut statement =
        conn.prepare("SELECT version, applied_at FROM schema_migration ORDER BY version")?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn schema_tables(conn: &Connection) -> Result<Vec<String>, Box<dyn Error>> {
    let mut statement = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' \
         AND name NOT IN ('schema_migration', 'email_fts', 'tdoc_fts') \
         AND name NOT LIKE 'email_fts_%' AND name NOT LIKE 'tdoc_fts_%' \
         ORDER BY name",
    )?;
    let tables = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(tables)
}

fn database_snapshot(conn: &Connection) -> Result<Value, Box<dyn Error>> {
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let mut rows = BTreeMap::new();
    for table in glue_meetings::migrations::REQUIRED_TABLES {
        rows.insert((*table).to_owned(), Value::Array(dump_table(conn, table)?));
    }
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    let mut foreign_keys = conn.prepare("PRAGMA foreign_key_check")?;
    let mut foreign_key_rows = foreign_keys.query([])?;
    let mut foreign_key_violations = 0usize;
    while foreign_key_rows.next()?.is_some() {
        foreign_key_violations += 1;
    }
    Ok(json!({
        "user_version": user_version,
        "schema_migration": migration_rows(conn)?,
        "table_counts": table_counts(conn)?,
        "rows": rows,
        "integrity_check": integrity,
        "foreign_key_violations": foreign_key_violations,
    }))
}

// ---------------------------------------------------------------------------
// Policy equivalence golden (P, G-MIRKO)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct PolicyFixture {
    schema_version: u32,
    policy_cases: Vec<PolicyCaseFixture>,
    tag_cases: Vec<TagCaseFixture>,
    identity_cases: Vec<IdentityCaseFixture>,
}

#[derive(Debug, Deserialize)]
struct PolicyCaseFixture {
    name: String,
    template: String,
    mode: String,
    #[serde(default)]
    context: Option<String>,
    text: String,
    expected: Vec<TdocMatch>,
}

#[derive(Debug, Deserialize)]
struct TagCaseFixture {
    name: String,
    text: String,
    expected: Vec<MeetingTagMatch>,
}

#[derive(Debug, Deserialize)]
struct IdentityCaseFixture {
    name: String,
    accepted_tags: Vec<String>,
    detected_tags: Vec<String>,
    expected_first: bool,
    expected_any: bool,
}

fn policy_snapshot() -> Result<Value, Box<dyn Error>> {
    let fixture: PolicyFixture =
        serde_json::from_str(&support::read_fixture_text("policy_cases.json"))?;
    assert_eq!(fixture.schema_version, 1);

    let templates = json!({
        "sa3": serde_json::to_value(SessionPolicy::sa3())?,
        "sa2": serde_json::to_value(SessionPolicy::sa2())?,
        "sa1": serde_json::to_value(SessionPolicy::sa1())?,
    });
    assert_eq!(templates["sa3"]["agenda"]["certified"], true);
    assert_eq!(templates["sa2"]["agenda"]["certified"], false);
    assert_eq!(templates["sa1"]["agenda"]["certified"], false);
    assert_eq!(templates["sa3"]["tdoc"]["serial_digits"], 4);
    assert_eq!(templates["sa2"]["tdoc"]["serial_digits"], 5);
    assert_eq!(templates["sa1"]["tdoc"]["serial_digits"], 4);

    let mut policy_cases = Vec::new();
    for case in &fixture.policy_cases {
        let policy = match case.template.as_str() {
            "sa3" => SessionPolicy::sa3(),
            "sa2" => SessionPolicy::sa2(),
            other => panic!("unexpected policy template {other:?}"),
        };
        let matches = match case.mode.as_str() {
            "find_full_matches" => policy.tdoc.find_full_matches(&case.text),
            "context" => {
                let context_name = case
                    .context
                    .as_deref()
                    .unwrap_or_else(|| panic!("case {} missing context", case.name));
                let context: TextContext =
                    serde_json::from_value(Value::String(context_name.to_owned()))?;
                policy.tdoc.matches_for_context(&case.text, context)
            }
            other => panic!("case {} has unknown mode {other:?}", case.name),
        };
        assert_eq!(matches, case.expected, "policy case {}", case.name);
        for item in &matches {
            assert_eq!(&case.text[item.start..item.end], item.raw);
        }
        policy_cases.push(json!({
            "name": case.name,
            "template": case.template,
            "mode": case.mode,
            "context": case.context,
            "text": case.text,
            "matches": matches,
        }));
    }

    let mut tag_cases = Vec::new();
    for case in &fixture.tag_cases {
        let matches = find_meeting_tags(&case.text);
        assert_eq!(matches, case.expected, "tag case {}", case.name);
        tag_cases.push(json!({
            "name": case.name,
            "text": case.text,
            "matches": matches,
        }));
    }

    let mut identity_cases = Vec::new();
    for case in &fixture.identity_cases {
        let identity = IdentityPolicy::new(
            "SA3#900",
            "SA3#900 Synthetic Fictional Meeting",
            Some(&case.accepted_tags),
        )?;
        let first = identity.accepts_detected(&case.detected_tags);
        let mut any_identity = identity.clone();
        any_identity.tag_match_mode = TagMatchMode::AnyDetected;
        let any = any_identity.accepts_detected(&case.detected_tags);
        assert_eq!(first, case.expected_first, "identity {}", case.name);
        assert_eq!(any, case.expected_any, "identity {}", case.name);
        identity_cases.push(json!({
            "name": case.name,
            "accepted_tags": case.accepted_tags,
            "detected_tags": case.detected_tags,
            "first_detected_accepts": first,
            "any_detected_accepts": any,
        }));
    }

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Replay of fixtures/mirko/policy_cases.json through S6-01 SessionPolicy SA3/SA2 templates, tag extraction and identity matching; all cases are synthetic/fictional.",
        "fixture": "fixtures/mirko/policy_cases.json",
        "templates": templates,
        "sa1_template_note": "SA1 is a named generic template with assumed 2+4 TDoc width and uncertified agenda/workbook dialect; it is not claimed as certified until real fixtures exist (SPEC 2.1/12).",
        "policy_cases": policy_cases,
        "tag_cases": tag_cases,
        "identity_cases": identity_cases,
    }))
}

// ---------------------------------------------------------------------------
// Legacy migration/config golden (G-MIRKO, P)
// ---------------------------------------------------------------------------

fn config_snapshot(file: &str) -> Result<Value, Box<dyn Error>> {
    let text = support::read_fixture_text(&format!("configs/{file}"));
    let loaded = MeetingConfig::from_json_str(&text)?;
    let warnings = loaded.warnings.clone();
    let normalized = loaded.to_json_value();
    let public = loaded.public_json();
    let effective_policy = serde_json::to_value(loaded.policy()?)?;
    assert!(
        public["source"].get("password_env").is_none(),
        "{file} public view must redact password_env"
    );
    assert!(
        public["source"].get("password").is_none(),
        "{file} public view must redact password"
    );
    assert_eq!(
        normalized["meeting_tags"],
        json!(loaded.config.meeting_tags),
        "{file} meeting_tags"
    );
    assert_eq!(
        effective_policy["identity"]["accepted_tags"],
        json!(loaded.config.meeting_tags),
        "{file} policy accepted_tags"
    );
    Ok(json!({
        "warnings": warnings,
        "normalized_json": normalized,
        "public_json": public,
        "effective_policy": effective_policy,
    }))
}

fn config_snapshots() -> Result<Value, Box<dyn Error>> {
    let mut configs = Map::new();
    for file in CONFIG_FILES {
        configs.insert(file.to_owned(), config_snapshot(file)?);
    }
    // Explicit normalization facts pinned in tests as well as golden JSON.
    let legacy = &configs["legacy_lineage.json"]["normalized_json"];
    for view in legacy["ui"]["lineage_views"]
        .as_array()
        .expect("lineage views")
    {
        let filters = view["filters"].as_object().expect("filters object");
        for key in ["agenda", "type", "state", "source"] {
            if let Some(value) = filters.get(key) {
                assert!(
                    value.is_array(),
                    "legacy {key} filter must normalize to array"
                );
            }
        }
    }
    let unknown = &configs["unknown_keys.json"]["normalized_json"];
    assert_eq!(
        unknown["future_top_level"]["nested"],
        json!(["keep", "verbatim"])
    );
    assert_eq!(unknown["meeting"]["future_meeting_hint"]["preserve"], true);
    assert_eq!(unknown["source"]["future_source_option"], "keep-verbatim");
    assert_eq!(unknown["paths"]["future_path_note"], "keep-verbatim");
    let override_cfg = &configs["meeting_tags_override.json"];
    assert_eq!(
        override_cfg["normalized_json"]["meeting_tags"],
        json!(["SA3#901", "SA3#902"])
    );
    assert_eq!(
        override_cfg["effective_policy"]["remote"]["excel"],
        "custom-allocation.xlsx"
    );
    Ok(Value::Object(configs))
}

fn minimal_config_value() -> Value {
    support::read_fixture_json("configs/minimal.json")
}

fn legacy_folder_snapshot() -> Result<Value, Box<dyn Error>> {
    let temp = tempdir()?;
    let root = temp.path().join("SA3-900");
    fs::create_dir_all(&root)?;
    let config_text = support::read_fixture_text("configs/minimal.json");
    let config_path = root.join("meeting.json");
    fs::write(&config_path, &config_text)?;
    let config_bytes_before = fs::read(&config_path)?;

    let endpoint_id = "ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3";
    let db_path = root.join("mirko.sqlite");
    {
        let db = open_mirko_db(&db_path)?;
        let conn = db.connect()?;
        support::seed_synthetic_meeting(&conn);
        // Synthetic legacy-v7 preparation: fixed timestamps for columns with
        // SQLite defaults and endpoint identifiers aligned with the v1
        // `configs/minimal.json` source (same fixture host/root).
        conn.execute(
            "UPDATE blob SET created_at = ?1",
            params![FIXED_LEGACY_META_AT],
        )?;
        conn.execute(
            "UPDATE remote_entry SET endpoint_id = ?1, first_seen_at = ?2, last_seen_at = ?2",
            params![endpoint_id, FIXED_LEGACY_META_AT],
        )?;
        conn.execute(
            "UPDATE artifact SET endpoint_id = ?1, first_seen_at = ?2, last_seen_at = ?2",
            params![endpoint_id, FIXED_LEGACY_META_AT],
        )?;
        conn.execute(
            "UPDATE sync_state SET endpoint_id = ?1",
            params![endpoint_id],
        )?;
        conn.execute(
            "UPDATE ingest_run SET endpoint_id = ?1",
            params![endpoint_id],
        )?;
        for version in 1..=LATEST_SCHEMA_VERSION {
            conn.execute(
                "UPDATE schema_migration SET applied_at = ?1 WHERE version = ?2",
                params![format!("2026-10-16T10:00:{version:02}.000000Z"), version],
            )?;
        }
        // Legacy writer state: migration rows exist through v7 but the legacy
        // `PRAGMA user_version` metadata is still zero. Adoption reconciles
        // only this metadata pragma; existing migration rows and user data are
        // never rewritten.
        conn.execute_batch("PRAGMA user_version = 0;")?;
    }

    let before = {
        let conn = open_mirko_db_read_only(&db_path)?;
        database_snapshot(&conn)?
    };
    assert_eq!(before["user_version"], 0);
    let schema_before = {
        let conn = open_mirko_db_read_only(&db_path)?;
        schema_tables(&conn)?
    };

    let folder = MeetingFolder::open(&root)?;
    let config_bytes_after = fs::read(folder.config_path())?;
    assert_eq!(config_bytes_after, config_bytes_before);
    assert_eq!(folder.config().meeting_tags, vec!["SA3#900".to_owned()]);
    let opened_policy = serde_json::to_value(folder.policy()?)?;
    assert_eq!(
        opened_policy,
        config_snapshot("minimal.json")?["effective_policy"]
    );

    let applied_after_open = folder.open_db()?.apply_migrations()?;
    assert!(applied_after_open.is_empty());

    let after = {
        let conn = folder.open_db_read_only()?;
        database_snapshot(&conn)?
    };
    assert_eq!(after["user_version"], LATEST_SCHEMA_VERSION);
    assert_eq!(after["schema_migration"], before["schema_migration"]);
    assert_eq!(after["table_counts"], before["table_counts"]);
    assert_eq!(after["rows"], before["rows"]);
    assert_eq!(after["integrity_check"], "ok");
    assert_eq!(before["integrity_check"], "ok");
    assert_eq!(after["foreign_key_violations"], 0);
    assert_eq!(before["foreign_key_violations"], 0);
    let schema_after = {
        let conn = folder.open_db_read_only()?;
        schema_tables(&conn)?
    };
    assert_eq!(schema_after, schema_before);

    let conn = folder.open_db_read_only()?;
    let read_models = json!({
        "tdocs": list_tdocs(&conn, &TdocListQuery::default())?,
        "tdoc_detail_S3-269001": get_tdoc(&conn, "S3-269001")?,
        "timeline_S3-269001": timeline(&conn, "S3-269001")?,
        "mail": list_mail(&conn, &MailListQuery::default())?,
        "lineage_active": lineage(&conn, &LineageQuery::legacy())?,
        "lineage_include_inactive": lineage(
            &conn,
            &LineageQuery {
                include_inactive: true,
                ..LineageQuery::legacy()
            }
        )?,
        "sync_status": sync_status(
            &folder.open_db()?,
            &SyncStatusQuery::new(endpoint_id, 45, "meeting").with_now(fixed_legacy_at())
        )?,
    });
    drop(conn);
    let export_markdown = render_markdown(&folder, &ExportOptions::default(), fixed_legacy_at())?;

    Ok(json!({
        "fixture": {
            "config": "fixtures/mirko/configs/minimal.json",
            "database": "SyntheticMeetingDb seed (S6-05 support) upgraded/rewritten to legacy v7 metadata: user_version=0, schema_migration rows 1..=7 with fixed applied_at, deterministic endpoint/timestamp normalization",
        },
        "config": {
            "file": "configs/minimal.json",
            "meeting_tags_synthesized": folder.config().meeting_tags,
            "effective_policy": opened_policy,
            "config_bytes_preserved": true,
        },
        "database": {
            "before": before,
            "after": after,
            "applied_migrations_after_open": applied_after_open,
            "schema_tables_before": schema_before,
            "schema_tables_after": schema_after,
            "migration_rows_unchanged": true,
            "data_rows_unchanged": true,
        },
        "read_models": read_models,
        "export_markdown": export_markdown,
    }))
}

fn migration_snapshot() -> Result<Value, Box<dyn Error>> {
    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Synthetic legacy v1 configs and synthetic v7 Mirko DB replay for S6-35; no legacy state, real meeting folder, login-gated content or private data.",
        "normalization": [
            "schema_migration.applied_at fixed for the synthetic legacy DB fixture; user_version deliberately reset to 0 to exercise legacy adoption reconciliation",
            "blob/remote_entry/artifact/ingest_run default or seeded endpoint/timestamp values normalized to the synthetic fixture constants",
            "meeting.json files preserve unknown keys; legacy single-string lineage filters normalize to arrays; public JSON redacts source.password and source.password_env while normalized/persisted JSON retains them",
            "no temporary directory paths, wall-clock timestamps or process identifiers are stored"
        ],
        "configs": config_snapshots()?,
        "legacy_folder": legacy_folder_snapshot()?,
    }))
}

// ---------------------------------------------------------------------------
// Rich export/lineage golden (G-MIRKO)
// ---------------------------------------------------------------------------

const RICH_MEETING_SQL: &str = r#"
INSERT INTO meeting_meta(key, value) VALUES
    ('meeting_id', 'SA3#900'),
    ('title', 'SA3#900 Synthetic Fictional Meeting');

INSERT INTO sync_state(
    source_kind, endpoint_id, last_attempt_at, last_success_at, last_error,
    next_due_at, health
) VALUES (
    'local', 'ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3',
    '2026-10-16T14:55:00.000Z', '2026-10-16T14:55:00.000Z', NULL,
    '2026-10-16T15:00:45.000Z', 'ok'
);

INSERT INTO blob(hash, size, created_at) VALUES
    ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 5,
     '2026-10-16T10:00:00.000000Z'),
    ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 4,
     '2026-10-16T10:00:00.000000Z'),
    ('cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', 6,
     '2026-10-16T10:00:00.000000Z');

INSERT INTO tdoc(
    tdoc_number, agenda_item, topic, title, source, type, for_action, release,
    wi_code, avail, treated, treated_note, decision, state_source,
    first_seen_at, last_seen_at, is_tracked, is_provisional, raw_meta
) VALUES
    ('S3-269001', '5.1', 'Synthetic security topics',
     'Baseline CR on fictional interface', 'Firma Alpha', 'CR', 'Approval',
     'Rel-20', 'WI-1', 1, 1, 'Discussed in session.', 'revised', 'html',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 1, 0, NULL),
    ('S3-269002', '5.1', 'Synthetic security topics',
     'Revision CR on fictional interface', 'Firma Beta', 'CR', 'Decision',
     'Rel-19', 'WI-2', 1, 1, NULL, 'agreed', 'html',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 1, 0, NULL),
    ('S3-269003', '5.2', 'Synthetic merge topic',
     'Merged CR with | pipe
second line', 'Firma Gamma', 'CR', 'Approval', 'Rel-19', 'WI-3',
     1, 0, NULL, 'merged', 'html',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0, NULL),
    ('S3-269004', '6.1', 'Synthetic withdrawn topic',
     'Withdrawn "quoted" CR', 'Firma Delta', 'CR', 'Decision', 'Rel-18',
     'WI-4', 0, 0, NULL, 'withdrawn', 'agenda',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0, NULL),
    ('S3-269005', '2.1', 'Synthetic provisional topic',
     'Provisional ghost from mail', NULL, NULL, NULL, NULL, NULL, NULL,
     NULL, NULL, NULL, 'email',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 1,
     '{"discovered_by":"email"}'),
    ('S3-269006', '5.1', 'Synthetic security topics',
     'Superseded branch CR', 'Firma Alpha', 'CR', 'Approval', 'Rel-18',
     'WI-5', 1, 0, NULL, 'agreed', 'html',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0, NULL),
    ('S3-269007', NULL, NULL, 'Unfiled synthetic document', 'Firma Echo',
     'TDoc', NULL, NULL, NULL, NULL, NULL, NULL, 'noted', 'filename',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0, NULL);

INSERT INTO tracked_tdoc(tdoc_number, added_at, added_by, origin) VALUES
    ('S3-269001', '2026-10-16T12:00:00.000Z', 'synthetic-operator', 'manual'),
    ('S3-269002', '2026-10-16T12:00:00.000Z', 'synthetic-operator', 'manual');

INSERT INTO artifact(
    id, kind, logical_path, filename, tdoc_number, blob_hash, remote_size,
    remote_mtime, first_seen_at, last_seen_at, source_kind, endpoint_id,
    is_ephemeral, status, raw_meta
) VALUES
    (1, 'inbox_document', 'Inbox/a.docx', 'a.docx', 'S3-269001',
     'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 5,
     '2026-10-16T08:00:00.000Z', '2026-10-16T12:01:00.000Z',
     '2026-10-16T12:01:00.000Z', 'ftp', NULL, 0, 'present', NULL),
    (2, 'working_draft', 'Inbox/Drafts/draft S3-269001-r1.docx',
     'draft S3-269001-r1.docx', 'S3-269001',
     'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 4,
     '2026-10-16T08:00:00.000Z', '2026-10-16T12:01:30.000Z',
     '2026-10-16T12:01:30.000Z', 'ftp', NULL, 1, 'present', NULL),
    (3, 'working_draft', 'Inbox/Drafts/draft S3-269002-r1.docx',
     'draft S3-269002-r1.docx', 'S3-269002', NULL, 12,
     '2026-10-16T08:05:00.000Z', '2026-10-16T12:02:00.000Z',
     '2026-10-16T12:02:00.000Z', 'ftp', NULL, 0, 'remote', NULL),
    (4, 'inbox_document', 'Inbox/notes.pdf', 'notes.pdf', NULL,
     'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', 6,
     '2026-10-16T08:10:00.000Z', '2026-10-16T12:02:30.000Z',
     '2026-10-16T12:02:30.000Z', 'ftp', NULL, 0, 'present', NULL);

INSERT INTO artifact_observation(
    id, artifact_id, observed_at, remote_size, remote_mtime, blob_hash, change_kind
) VALUES (
    1, 1, '2026-10-16T12:01:00.000Z', 5, '2026-10-16T08:00:00.000Z',
    'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'added'
);

INSERT INTO note(
    id, target_kind, target_ref, body, author, source, created_at, updated_at
) VALUES
    (1, 'tdoc', 'S3-269001', 'First note with `code`', 'ben', 'user',
     '2026-10-16T12:02:00.000Z', '2026-10-16T12:02:00.000Z'),
    (2, 'tdoc', 'S3-269001', 'Support this CR.', 'ben', 'user',
     '2026-10-16T12:03:00.000Z', '2026-10-16T12:03:00.000Z'),
    (3, 'tdoc', 'S3-269002', 'Clarify the synthetic revision.', 'ben', 'user',
     '2026-10-16T12:04:00.000Z', '2026-10-16T12:04:00.000Z'),
    (4, 'draft', '2', 'Draft note for synthetic draft.', 'ben', 'user',
     '2026-10-16T12:05:00.000Z', '2026-10-16T12:05:00.000Z');

INSERT INTO node_status(target_kind, target_ref, status, updated_at) VALUES
    ('tdoc', 'S3-269001', 'Support', '2026-10-16T12:04:30.000Z'),
    ('tdoc', 'S3-269002', 'Clarify', '2026-10-16T12:04:45.000Z'),
    ('draft', '2', 'Object', '2026-10-16T12:05:30.000Z');

INSERT INTO hidden_node(target_kind, target_ref, hidden_at) VALUES
    ('tdoc', 'S3-269004', '2026-10-16T12:06:00.000Z');

INSERT INTO assertion(
    id, subject_kind, subject_ref, predicate, object_kind, object_ref, value,
    source, source_ref, confidence, verified, active, muted, observed_at,
    detail
) VALUES
    (1, 'tdoc', 'S3-269002', 'revision_of', 'tdoc', 'S3-269001', NULL,
     'html', 'agenda_synthetic.htm', 1.0, 1, 1, 0,
     '2026-10-16T12:00:30.000Z', NULL),
    (2, 'tdoc', 'S3-269003', 'merged_into', 'tdoc', 'S3-269002', NULL,
     'html', 'agenda_synthetic.htm', 0.8, 0, 1, 0,
     '2026-10-16T12:01:00.000Z', NULL),
    (3, 'tdoc', 'S3-269004', 'based_on', 'tdoc', 'S3-269001', NULL,
     'filename', NULL, 0.5, 0, 0, 0,
     '2026-10-16T12:02:00.000Z', NULL),
    (4, 'tdoc', 'S3-269004', 'based_on', 'tdoc', 'S3-269002', NULL,
     'email', 'm1@test.invalid', 0.4, 0, 1, 1,
     '2026-10-16T12:03:00.000Z', NULL),
    (5, 'tdoc', 'S3-269001', 'decision', NULL, NULL, 'revised', 'html',
     NULL, 1.0, 1, 1, 0, '2026-10-16T12:00:15.000Z', NULL),
    (6, 'tdoc', 'S3-269002', 'decision', NULL, NULL, 'agreed', 'html',
     NULL, 1.0, 1, 1, 0, '2026-10-16T12:00:45.000Z', NULL),
    (7, 'tdoc', 'S3-269006', 'revision_of', 'tdoc', 'S3-269002', NULL,
     'html', NULL, 0.9, 1, 1, 0, '2026-10-16T12:04:00.000Z', NULL),
    (8, 'tdoc', 'S3-269006', 'based_on', 'tdoc', 'S3-269001', NULL,
     'user', NULL, 0.9, 1, 1, 0, '2026-10-16T12:04:30.000Z', NULL),
    (9, 'tdoc', 'S3-269004', 'decision', NULL, NULL, 'withdrawn', 'agenda',
     NULL, 1.0, 1, 1, 0, '2026-10-16T12:05:00.000Z', NULL),
    (10, 'tdoc', 'S3-269007', 'revision_of', 'tdoc', 'S3-999999', NULL,
     'filename', NULL, 0.4, 0, 1, 0, '2026-10-16T12:06:30.000Z', NULL);

INSERT INTO conflict(
    id, predicate, subject_ref, assertion_ids, status, resolution,
    created_at, resolved_at
) VALUES
    (1, 'merged_into', 'S3-269003', '[2]', 'open', NULL,
     '2026-10-16T12:07:00.000Z', NULL),
    (2, 'revision_of', 'S3-269002', '[1]', 'resolved', 'accepted',
     '2026-10-16T12:07:30.000Z', '2026-10-16T12:08:00.000Z');

INSERT INTO thread(id, root_message_id, normalized_subject) VALUES
    (1, 'm1@test.invalid', '[sa3#900] fixture thread');

INSERT INTO email(
    id, message_id, thread_id, subject, from_addr, to_addrs, cc_addrs,
    date_utc, agenda_item, meeting_id, body_blob_hash, raw_blob_hash,
    ingested_at, inference
) VALUES
    (1, 'm1@test.invalid', 1, '[SA3#900][S3-269001] Draft CR on fictional API',
     'Alice Example <alice@test.invalid>',
     'SA3 Delegates <delegates@example.invalid>', NULL,
     '2026-10-16T14:00:00.000000Z', '5.1', 'SA3#900', NULL, NULL,
     '2026-10-16T15:00:00.000000Z',
     '{"meeting_id":"SA3#900","meeting_tags":["SA3#900"]}'),
    (2, 'm2@test.invalid', 1, '[SA3#900] Follow-up on revision',
     'Bob Example <bob@test.invalid>',
     'SA3 Delegates <delegates@example.invalid>', NULL,
     '2026-10-16T14:05:00.000000Z', '5.1', 'SA3#900', NULL, NULL,
     '2026-10-16T15:00:00.000000Z',
     '{"meeting_id":"SA3#900","meeting_tags":["SA3#900"]}');

INSERT INTO email_mention(email_id, tdoc_number, scope, confidence) VALUES
    (1, 'S3-269001', 'subject', 0.9),
    (1, 'S3-269002', 'body', 0.5),
    (2, 'S3-269002', 'subject', 0.9),
    (2, 'S3-269003', 'body', 0.5);

INSERT INTO user_action(id, action, target_kind, target_ref, detail, created_at) VALUES
    (1, 'note.added', 'tdoc', 'S3-269001', 'First note with `code`',
     '2026-10-16T12:02:00.000Z');

INSERT INTO notification_seen(ref, seen_at) VALUES
    ('conflict:1', '2026-10-16T12:09:00.000Z');
"#;

struct RichFixture {
    _temp: tempfile::TempDir,
    folder: MeetingFolder,
}

fn rich_fixture() -> Result<RichFixture, Box<dyn Error>> {
    let temp = tempdir()?;
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), minimal_config_value())?;
    {
        let conn = folder.open_db()?.connect()?;
        conn.execute_batch(RICH_MEETING_SQL)?;
    }
    Ok(RichFixture {
        _temp: temp,
        folder,
    })
}

fn rich_export_snapshot(folder: &MeetingFolder) -> Result<(Value, String, String), Box<dyn Error>> {
    let default_options = ExportOptions::default();
    let default_markdown = render_markdown(folder, &default_options, fixed_at())?;
    let all_mail_options = ExportOptions {
        tracked_only: false,
        include_mail: true,
        ..ExportOptions::default()
    };
    let all_mail_markdown = render_markdown(folder, &all_mail_options, fixed_at())?;
    let exported = export_markdown(folder, &default_options, fixed_at())?;
    assert_eq!(exported.markdown, default_markdown);
    assert_eq!(
        exported.relative_path,
        "exports/mirko-SA3-900-20261016T150000Z.md"
    );
    assert_eq!(fs::read_to_string(&exported.path)?, default_markdown);
    let snapshot = json!({
        "fixed_timestamp": FIXED_AT,
        "default": {
            "options": default_options,
            "golden_file": "export_default.golden.md",
            "sha256": sha256_hex(default_markdown.as_bytes()),
            "relative_path": exported.relative_path,
        },
        "all_with_mail": {
            "options": all_mail_options,
            "golden_file": "export_all_mail.golden.md",
            "sha256": sha256_hex(all_mail_markdown.as_bytes()),
        },
    });
    Ok((snapshot, default_markdown, all_mail_markdown))
}

fn rich_lineage_snapshot(folder: &MeetingFolder) -> Result<Value, Box<dyn Error>> {
    let conn = folder.open_db_read_only()?;
    let legacy_active = lineage(&conn, &LineageQuery::legacy())?;
    let include_inactive = lineage(
        &conn,
        &LineageQuery {
            include_inactive: true,
            ..LineageQuery::legacy()
        },
    )?;
    let tracked_only = lineage(
        &conn,
        &LineageQuery {
            tracked_only: true,
            ..LineageQuery::legacy()
        },
    )?;
    let include_drafts = lineage(
        &conn,
        &LineageQuery {
            include_drafts: true,
            ..LineageQuery::legacy()
        },
    )?;
    let full_graph = lineage(
        &conn,
        &LineageQuery {
            include_inactive: true,
            include_drafts: true,
            ..LineageQuery::legacy()
        },
    )?;

    let legacy_config = support::read_fixture_json("configs/legacy_lineage.json");
    let legacy_filters = filters_from_config(&legacy_config["ui"]["lineage_views"][0]["filters"]);
    let default_filters = LineageFilters::default();
    let show_hidden_filters = LineageFilters {
        show_hidden: true,
        ..LineageFilters::default()
    };

    let mut cases = Vec::new();
    for (name, filters, include_layout) in [
        ("default_no_filters", default_filters.clone(), true),
        ("legacy_view_5_1_tracked", legacy_filters.clone(), true),
        ("show_hidden_inactive_branch", show_hidden_filters, false),
    ] {
        let visible = visible_lineage(&full_graph, &filters);
        let layout = if include_layout {
            Some(serde_json::to_value(layout_visible_lineage_with_options(
                &full_graph,
                &filters,
                &Default::default(),
            ))?)
        } else {
            None
        };
        let mut case = json!({
            "name": name,
            "filters": filters,
            "visible": visible,
        });
        if let Some(layout) = layout {
            case["layout"] = layout;
        }
        cases.push(case);
    }

    Ok(json!({
        "queries": {
            "legacy_active": legacy_active,
            "include_inactive": include_inactive,
            "tracked_only": tracked_only,
            "include_drafts": include_drafts,
            "include_inactive_and_drafts": full_graph,
        },
        "legacy_config_filters": legacy_filters,
        "filtered_cases": cases,
    }))
}

// ---------------------------------------------------------------------------
// Local G-MAIL subset golden (G-MAIL, G-MIRKO)
// ---------------------------------------------------------------------------

fn mail_config_json(tags: &[&str]) -> Value {
    let meeting_id = tags.first().copied().unwrap_or("SA3#900");
    json!({
        "schema_version": 1,
        "meeting": {
            "id": meeting_id,
            "title": format!("{meeting_id} Synthetic Fictional Meeting"),
            "timezone": "Europe/Prague",
            "days": ["2026-10-12", "2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "meeting_tags": tags,
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "ftp.example.invalid",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        }
    })
}

fn mail_result_summary(result: &MailIngestResult) -> Value {
    json!({
        "kind": result.kind.map(|kind| kind.as_str()),
        "path": result.path.as_deref().map(normalized_fixture_path),
        "examined": result.examined,
        "new_messages": result.new_messages,
        "skipped": result.skipped,
        "mentions": result.mentions,
        "provisional": result.provisional,
        "threads_created": result.threads_created,
        "errors": result.errors,
        "warnings": result.warnings,
        "pruned": result.pruned,
    })
}

fn normalized_mail_state(state: &MailSourceState) -> Result<Value, Box<dyn Error>> {
    match state {
        MailSourceState::Mbox(state) | MailSourceState::Thunderbird(state) => {
            let mut files = Map::new();
            for (path, cursor) in &state.files {
                files.insert(
                    path.clone(),
                    json!({
                        "size": cursor.size,
                        "prefix_hash": cursor.prefix_hash,
                        "prefix_len": cursor.prefix_len,
                        "last_complete_offset": cursor.last_complete_offset,
                        "reached_eof": cursor.reached_eof,
                    }),
                );
            }
            Ok(json!({
                "schema_version": state.schema_version,
                "root": normalized_fixture_path(&state.root),
                "files": files,
                "omitted_volatile_fields": ["file_id", "dev", "inode", "mtime_unix_nanos"],
            }))
        }
        MailSourceState::Eml(state) => {
            let mut files = Map::new();
            for (path, cursor) in &state.files {
                files.insert(
                    path.clone(),
                    json!({
                        "size": cursor.size,
                        "sha256": cursor.sha256,
                        "oversize": cursor.oversize,
                    }),
                );
            }
            Ok(json!({
                "schema_version": state.schema_version,
                "root": normalized_fixture_path(&state.root),
                "files": files,
                "omitted_volatile_fields": ["mtime_unix_nanos"],
            }))
        }
    }
}

fn mail_database_snapshot(
    folder: &MeetingFolder,
    ingestor: &MailIngestor,
    state_key: &str,
    result: &MailIngestResult,
) -> Result<Value, Box<dyn Error>> {
    let conn = folder.open_db_read_only()?;
    let mut email_statement = conn.prepare(
        "SELECT e.message_id, e.subject, e.from_addr, e.to_addrs, e.cc_addrs, \
                e.date_utc, e.agenda_item, e.meeting_id, e.body_blob_hash, \
                e.raw_blob_hash, e.ingested_at, e.inference, t.root_message_id, \
                t.normalized_subject \
         FROM email e LEFT JOIN thread t ON t.id = e.thread_id \
         ORDER BY e.message_id",
    )?;
    let mut emails = Vec::new();
    let rows = email_statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, Option<String>>(9)?,
            row.get::<_, String>(10)?,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, Option<String>>(12)?,
            row.get::<_, Option<String>>(13)?,
        ))
    })?;
    for row in rows {
        let (
            message_id,
            subject,
            from_addr,
            to_addrs,
            cc_addrs,
            date_utc,
            agenda_item,
            meeting_id,
            body_blob_hash,
            raw_blob_hash,
            ingested_at,
            inference,
            thread_root,
            thread_subject,
        ) = row?;
        let inference = inference
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()?;
        emails.push(json!({
            "message_id": message_id,
            "thread_root_message_id": thread_root,
            "thread_normalized_subject": thread_subject,
            "subject": subject,
            "from_addr": from_addr,
            "to_addrs": to_addrs,
            "cc_addrs": cc_addrs,
            "date_utc": date_utc,
            "agenda_item": agenda_item,
            "meeting_id": meeting_id,
            "body_blob_hash": body_blob_hash,
            "raw_blob_hash": raw_blob_hash,
            "ingested_at": ingested_at,
            "inference": inference,
        }));
    }

    let mut mention_statement = conn.prepare(
        "SELECT e.message_id, m.tdoc_number, m.scope, m.confidence \
         FROM email_mention m JOIN email e ON e.id = m.email_id \
         ORDER BY e.message_id, m.tdoc_number, m.scope",
    )?;
    let mentions = mention_statement
        .query_map([], |row| {
            Ok(json!({
                "message_id": row.get::<_, String>(0)?,
                "tdoc_number": row.get::<_, String>(1)?,
                "scope": row.get::<_, String>(2)?,
                "confidence": row.get::<_, f64>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut tdoc_statement = conn.prepare(
        "SELECT tdoc_number, title, source, type, decision, state_source, \
                is_tracked, is_provisional, raw_meta, first_seen_at, last_seen_at \
         FROM tdoc ORDER BY tdoc_number",
    )?;
    let tdocs = tdoc_statement
        .query_map([], |row| {
            Ok(json!({
                "tdoc_number": row.get::<_, String>(0)?,
                "title": row.get::<_, Option<String>>(1)?,
                "source": row.get::<_, Option<String>>(2)?,
                "type": row.get::<_, Option<String>>(3)?,
                "decision": row.get::<_, Option<String>>(4)?,
                "state_source": row.get::<_, Option<String>>(5)?,
                "is_tracked": row.get::<_, i64>(6)? != 0,
                "is_provisional": row.get::<_, i64>(7)? != 0,
                "raw_meta": row.get::<_, Option<String>>(8)?,
                "first_seen_at": row.get::<_, String>(9)?,
                "last_seen_at": row.get::<_, String>(10)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut thread_statement = conn.prepare(
        "SELECT root_message_id, normalized_subject FROM thread \
         ORDER BY normalized_subject, root_message_id",
    )?;
    let threads = thread_statement
        .query_map([], |row| {
            Ok(json!({
                "root_message_id": row.get::<_, Option<String>>(0)?,
                "normalized_subject": row.get::<_, String>(1)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut blob_statement = conn.prepare("SELECT hash, size FROM blob ORDER BY hash")?;
    let blobs = blob_statement
        .query_map([], |row| {
            Ok(json!({
                "hash": row.get::<_, String>(0)?,
                "size": row.get::<_, i64>(1)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let db_hashes: Vec<String> = blobs
        .iter()
        .map(|blob| blob["hash"].as_str().unwrap_or_default().to_owned())
        .collect();
    let mut store_hashes = ingestor.blobs().list_hashes()?;
    store_hashes.sort();
    assert_eq!(store_hashes, db_hashes);
    for hash in &db_hashes {
        assert!(
            ingestor.blobs().has(hash)?,
            "portable blob copy missing {hash}"
        );
        let bytes = ingestor.blobs().read_bytes(hash)?;
        assert_eq!(sha256_hex(&bytes), *hash);
    }

    let state_text: String = conn.query_row(
        "SELECT value FROM meeting_meta WHERE key = ?1",
        [state_key],
        |row| row.get(0),
    )?;
    let state: MailSourceState = serde_json::from_str(&state_text)?;

    let mut fts = Vec::new();
    for query in MAIL_FTS_QUERIES {
        let hits = search_mail(&conn, query, 20)?;
        fts.push(json!({
            "query": query,
            "message_ids": hits.into_iter().map(|hit| hit.message_id).collect::<Vec<_>>(),
        }));
    }

    let email_count: i64 = conn.query_row("SELECT COUNT(*) FROM email", [], |row| row.get(0))?;
    let mention_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM email_mention", [], |row| row.get(0))?;
    let fts_count: i64 = conn.query_row("SELECT COUNT(*) FROM email_fts", [], |row| row.get(0))?;

    Ok(json!({
        "result": mail_result_summary(result),
        "counts": {
            "emails": email_count,
            "mentions": mention_count,
            "threads": threads.len(),
            "tdocs": tdocs.len(),
            "blobs": blobs.len(),
            "email_fts_rows": fts_count,
        },
        "emails": emails,
        "mentions": mentions,
        "tdocs": tdocs,
        "threads": threads,
        "blobs": blobs,
        "state": normalized_mail_state(&state)?,
        "fts_queries": fts,
    }))
}

fn ingest_mail_fixture_snapshot(
    kind: MailSourceKind,
    fixture: &str,
    tags: &[&str],
    state_key: &str,
    any_detected: bool,
) -> Result<Value, Box<dyn Error>> {
    let temp = tempdir()?;
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), mail_config_json(tags))?;
    let ingestor = if any_detected {
        let db = folder.open_db()?;
        let blobs = BlobStore::new(folder.blobs_dir());
        let mut policy = folder.policy()?;
        policy.identity.tag_match_mode = TagMatchMode::AnyDetected;
        MailIngestor::from_parts(db, blobs, policy).with_clock(|| FIXED_MAIL_INGESTED_AT.to_owned())
    } else {
        MailIngestor::new(&folder)?.with_clock(|| FIXED_MAIL_INGESTED_AT.to_owned())
    };
    let source_path = support::fixture_path(fixture);
    let result = ingestor.ingest_source(kind, &source_path, &MailScanOptions::default())?;
    let snapshot = mail_database_snapshot(&folder, &ingestor, state_key, &result)?;
    Ok(snapshot)
}

fn mail_snapshot() -> Result<Value, Box<dyn Error>> {
    let mbox = ingest_mail_fixture_snapshot(
        MailSourceKind::Mbox,
        "mail/corpus.mbox",
        &["SA3#900", "SA3#901"],
        MBOX_STATE_KEY,
        false,
    )?;
    assert_eq!(mbox["result"]["examined"], 13);
    assert_eq!(mbox["result"]["new_messages"], 9);
    assert_eq!(mbox["result"]["skipped"], 4);
    assert_eq!(mbox["result"]["mentions"], 12);
    assert_eq!(mbox["result"]["threads_created"], 7);
    assert_eq!(mbox["result"]["pruned"], json!(PruneSummary::default()));
    assert!(!mbox["emails"]
        .as_array()
        .expect("emails")
        .iter()
        .any(|email| email["subject"]
            .as_str()
            .is_some_and(|subject| subject.contains("Foreign meeting"))));

    let first_tag_only = ingest_mail_fixture_snapshot(
        MailSourceKind::Mbox,
        "mail/corpus.mbox",
        &["SA3#900"],
        MBOX_STATE_KEY,
        false,
    )?;
    let first_tag_ids: Vec<&str> = first_tag_only["emails"]
        .as_array()
        .expect("emails")
        .iter()
        .filter_map(|email| email["message_id"].as_str())
        .collect();
    assert!(first_tag_ids.contains(&"msg-sa3-900-002@mail.example.invalid"));
    assert!(
        !first_tag_ids.contains(&"msg-sa3-900-013@mail.example.invalid"),
        "first-tag compatibility must reject first tag SA3#902 with later SA3#900"
    );

    let any_detected = ingest_mail_fixture_snapshot(
        MailSourceKind::Mbox,
        "mail/corpus.mbox",
        &["SA3#900"],
        MBOX_STATE_KEY,
        true,
    )?;
    let any_ids: Vec<&str> = any_detected["emails"]
        .as_array()
        .expect("emails")
        .iter()
        .filter_map(|email| email["message_id"].as_str())
        .collect();
    assert!(
        any_ids.contains(&"msg-sa3-900-013@mail.example.invalid"),
        "AnyDetected accepts a later accepted tag while all tags stay indexed"
    );

    let eml = ingest_mail_fixture_snapshot(
        MailSourceKind::Eml,
        "mail/eml_tree",
        &["SA3#900", "SA3#901"],
        EML_STATE_KEY,
        false,
    )?;
    assert_eq!(eml["result"]["examined"], 3);
    assert_eq!(eml["result"]["new_messages"], 3);
    assert_eq!(eml["result"]["mentions"], 3);

    let thunderbird = ingest_mail_fixture_snapshot(
        MailSourceKind::Thunderbird,
        "mail/thunderbird",
        &["SA3#900", "SA3#901"],
        THUNDERBIRD_STATE_KEY,
        false,
    )?;
    assert_eq!(thunderbird["result"]["examined"], 3);
    assert_eq!(thunderbird["result"]["new_messages"], 3);
    assert_eq!(thunderbird["result"]["mentions"], 4);
    let tb_state_keys: Vec<&str> = thunderbird["state"]["files"]
        .as_object()
        .expect("state files")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        tb_state_keys,
        vec!["Inbox", "Inbox.sbd/SA3", "Inbox.sbd/SA3.sbd/Archive"]
    );

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Local G-MAIL subset replay of synthetic fixtures/mirko/mail/{corpus.mbox,eml_tree,thunderbird} through S6-18 source scan and S6-19 session MailIngestor; central shared mail store is Phase 7 and not claimed here.",
        "normalization": [
            "injected fixed MailIngestor clock 2026-10-16T12:00:00.000000Z for ingested_at/provisional first/last_seen_at",
            "absolute fixture paths normalized to fixtures/mirko/...",
            "durable cursor mtime/dev/inode/file_id fields omitted as host/checkout-dependent; offsets, sizes, prefix hashes and file hashes retained",
            "row ids omitted from semantic snapshots; message ids, thread keys, tags, mentions, blob digests and FTS hits retained"
        ],
        "mbox_tags_SA3_900_and_901": mbox,
        "mbox_tags_SA3_900_first_tag_only": first_tag_only,
        "mbox_tags_SA3_900_any_detected": any_detected,
        "eml_tree": eml,
        "thunderbird_sbd": thunderbird,
    }))
}

// ---------------------------------------------------------------------------
// Session OpenAPI golden reference (I-OPENAPI)
// ---------------------------------------------------------------------------

fn openapi_fixture_check() -> TestResult {
    let text = support::read_fixture_text("goldens/session_openapi.json");
    assert!(!text.contains('\r'));
    let value: Value = serde_json::from_str(&text)?;
    assert_eq!(value["openapi"], "3.0.3");
    assert_eq!(value["info"]["title"], "Glue Mirko Session API");
    let paths = value["paths"].as_object().expect("OpenAPI paths object");
    assert_eq!(paths.len(), 38);
    for path in [
        "/api/v1/status",
        "/api/v1/meeting",
        "/api/v1/tdocs/{tdoc}",
        "/api/v1/lineage",
        "/api/v1/lineage/layout",
        "/api/v1/lineage-views",
        "/api/v1/mail",
        "/api/v1/mail/settings",
        "/api/v1/mail/backfill",
        "/api/v1/conflicts",
        "/api/v1/sync/status",
        "/api/v1/sync",
        "/api/v1/settings",
        "/api/v1/artifacts/{id}/content",
        "/api/v1/export/markdown",
        "/api/v1/events",
        "/api/v1/openapi.json",
    ] {
        assert!(paths.contains_key(path), "missing OpenAPI path {path}");
    }
    assert!(!text.contains("http://"));
    assert!(!text.contains("https://"));
    Ok(())
}

// ---------------------------------------------------------------------------
// Snapshots and tests
// ---------------------------------------------------------------------------

#[test]
fn policy_equivalence_golden() -> TestResult {
    let actual = policy_snapshot()?;
    assert_eq!(actual["templates"]["sa3"]["tdoc"]["year_digits"], 2);
    assert_eq!(actual["templates"]["sa3"]["tdoc"]["serial_digits"], 4);
    assert_eq!(actual["templates"]["sa2"]["tdoc"]["year_digits"], 2);
    assert_eq!(actual["templates"]["sa2"]["tdoc"]["serial_digits"], 5);
    assert_eq!(actual["templates"]["sa1"]["agenda"]["certified"], false);
    assert_eq!(actual["policy_cases"].as_array().unwrap().len(), 23);
    assert_eq!(actual["tag_cases"].as_array().unwrap().len(), 4);
    assert_eq!(actual["identity_cases"].as_array().unwrap().len(), 4);
    assert_golden_json("policy_equivalence.golden.json", &actual)
}

#[test]
fn legacy_migration_and_config_golden() -> TestResult {
    let actual = migration_snapshot()?;
    assert_eq!(
        actual["configs"].as_object().unwrap().len(),
        CONFIG_FILES.len()
    );
    assert_eq!(
        actual["legacy_folder"]["database"]["before"]["user_version"],
        0
    );
    assert_eq!(
        actual["legacy_folder"]["database"]["after"]["user_version"],
        LATEST_SCHEMA_VERSION
    );
    assert_eq!(
        actual["legacy_folder"]["database"]["after"]["schema_migration"],
        actual["legacy_folder"]["database"]["before"]["schema_migration"]
    );
    assert_eq!(
        actual["legacy_folder"]["database"]["after"]["rows"],
        actual["legacy_folder"]["database"]["before"]["rows"]
    );
    assert_eq!(
        actual["legacy_folder"]["database"]["applied_migrations_after_open"],
        json!([])
    );
    assert_eq!(
        actual["legacy_folder"]["database"]["after"]["integrity_check"],
        "ok"
    );
    assert_golden_json("migration_legacy.golden.json", &actual)
}

#[test]
fn export_and_lineage_golden() -> TestResult {
    let fixture = rich_fixture()?;
    let (export_snapshot, default_markdown, all_mail_markdown) =
        rich_export_snapshot(&fixture.folder)?;
    let lineage_snapshot = rich_lineage_snapshot(&fixture.folder)?;
    let actual = json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Rich synthetic Mirko folder/DB replay for S6-35 export, lineage projection, filters and layout; every TDoc, company, address, note and timestamp is fictional test data.",
        "export": export_snapshot,
        "lineage": lineage_snapshot,
    });
    assert_eq!(
        actual["export"]["default"]["sha256"],
        sha256_hex(default_markdown.as_bytes())
    );
    assert_eq!(
        actual["export"]["all_with_mail"]["sha256"],
        sha256_hex(all_mail_markdown.as_bytes())
    );
    assert!(default_markdown.contains("# SA3#900 Synthetic Fictional Meeting"));
    assert!(default_markdown.contains("| S3-269001 |"));
    assert!(!default_markdown.contains("### Mail"));
    assert!(all_mail_markdown.contains("### Mail"));
    assert!(all_mail_markdown.contains("Muted / inactive branches:"));
    assert_eq!(
        actual["export"]["default"]["golden_file"],
        EXPORT_DEFAULT_GOLDEN
    );
    assert_eq!(
        actual["export"]["all_with_mail"]["golden_file"],
        EXPORT_ALL_MAIL_GOLDEN
    );
    assert_golden_text(EXPORT_DEFAULT_GOLDEN, &default_markdown)?;
    assert_golden_text(EXPORT_ALL_MAIL_GOLDEN, &all_mail_markdown)?;
    assert_eq!(
        actual["lineage"]["filtered_cases"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(actual["lineage"]["filtered_cases"][0]["layout"]["nodes"].is_array());
    assert_golden_json("lineage_export.golden.json", &actual)
}

#[test]
fn mail_ingest_local_subset_golden() -> TestResult {
    let actual = mail_snapshot()?;
    let mbox_emails = actual["mbox_tags_SA3_900_and_901"]["emails"]
        .as_array()
        .expect("mbox emails");
    let stored_ids: BTreeSet<&str> = mbox_emails
        .iter()
        .filter_map(|email| email["message_id"].as_str())
        .collect();
    assert_eq!(stored_ids.len(), 9);
    assert!(stored_ids.contains("msg-sa3-900-011@mail.example.invalid"));
    assert!(
        !stored_ids.contains("msg-sa3-900-013@mail.example.invalid"),
        "first tag SA3#902 is foreign even though SA3#900 appears later"
    );
    assert!(!stored_ids.contains("msg-sa3-900-003@mail.example.invalid"));
    assert!(!stored_ids.contains("msg-sa3-900-004@mail.example.invalid"));
    let b2 = mbox_emails
        .iter()
        .find(|email| email["message_id"] == "msg-sa3-900-002@mail.example.invalid")
        .expect("shared-tag message");
    assert_eq!(b2["meeting_id"], "SA3#900");
    assert_eq!(
        b2["inference"]["meeting_tags"],
        json!(["SA3#900", "SA3#901"])
    );
    assert_eq!(
        actual["mbox_tags_SA3_900_first_tag_only"]["result"]["new_messages"],
        9
    );
    assert_eq!(
        actual["mbox_tags_SA3_900_first_tag_only"]["counts"]["emails"],
        9
    );
    assert_eq!(
        actual["mbox_tags_SA3_900_any_detected"]["result"]["new_messages"],
        10
    );
    let any_ids: BTreeSet<&str> = actual["mbox_tags_SA3_900_any_detected"]["emails"]
        .as_array()
        .expect("any-detected emails")
        .iter()
        .filter_map(|email| email["message_id"].as_str())
        .collect();
    assert!(any_ids.contains("msg-sa3-900-013@mail.example.invalid"));
    assert_golden_json("mail_ingest.golden.json", &actual)
}

#[test]
fn session_openapi_golden_fixture_reference() -> TestResult {
    openapi_fixture_check()
}

#[test]
#[ignore = "regenerates committed Phase 6 Mirko goldens; run with --ignored after reviewing behavior/fixture changes"]
fn regenerate_phase6_goldens() -> TestResult {
    fs::create_dir_all(golden_dir())?;
    write_golden_json("policy_equivalence.golden.json", &policy_snapshot()?)?;
    write_golden_json("migration_legacy.golden.json", &migration_snapshot()?)?;

    let fixture = rich_fixture()?;
    let (export, default_markdown, all_mail_markdown) = rich_export_snapshot(&fixture.folder)?;
    write_golden_text(EXPORT_DEFAULT_GOLDEN, &default_markdown)?;
    write_golden_text(EXPORT_ALL_MAIL_GOLDEN, &all_mail_markdown)?;
    write_golden_json(
        "lineage_export.golden.json",
        &json!({
            "schema_version": 1,
            "synthetic": true,
            "provenance": "Rich synthetic Mirko folder/DB replay for S6-35 export, lineage projection, filters and layout; every TDoc, company, address, note and timestamp is fictional test data.",
            "export": export,
            "lineage": rich_lineage_snapshot(&fixture.folder)?,
        }),
    )?;
    write_golden_json("mail_ingest.golden.json", &mail_snapshot()?)?;
    Ok(())
}
