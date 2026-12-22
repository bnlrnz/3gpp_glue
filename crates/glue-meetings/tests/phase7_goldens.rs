#![forbid(unsafe_code)]
//! Phase 7 Mirko golden replays (`S7-29`: `G-MAIL`, `G-MIRKO`, `I-MAIL`).
//!
//! Committed synthetic fixtures under `fixtures/mail/` and
//! `fixtures/mirko/phase7/` are replayed through the real Phase 7
//! implementations and compared exactly with committed JSON goldens under
//! `fixtures/mirko/goldens/phase7/`.
//!
//! Normal tests only read committed inputs and goldens; they never regenerate
//! files and require no network, Python, LibreOffice or legacy state. The
//! ignored `regenerate_phase7_goldens` test is the explicit review helper
//! documented in `fixtures/mirko/goldens/README.md`.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use glue_meetings::config::MeetingConfig;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::consumer::{
    load_central_mail_state, CentralMailClient, CentralMailClientError, CentralMailConsumer,
    CentralOccurrencePage, CentralOccurrenceQuery,
};
use glue_meetings::mail::migration::{
    apply_legacy_migration_to_loaded, derive_legacy_source_name, migrate_legacy_mail_loaded,
    migrate_legacy_mail_raw_json,
};
use glue_meetings::mail::service::CentralMailService;
use glue_meetings::mail::source::MailSourceKind;
use glue_meetings::mail::sources::{
    add_source, list_sources, resolve_session_sources, resolve_session_sources_opt, MailSource,
    MailSourceError, MailSourceInput,
};
use glue_meetings::mail::store::{CentralMailStore, MessageQuery, TaggedOccurrence};
use glue_meetings::policy::TagMatchMode;
use glue_meetings::settings::update_mail_sources;
use glue_meetings::supervisor::models::{
    normalize_display_name, normalize_meeting_tags, validate_session_id, validate_slug,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const REGENERATE_HINT: &str =
    "cargo test -p glue-meetings --test phase7_goldens regenerate_phase7_goldens -- --ignored";
const T0: &str = "2026-10-12T08:00:00Z";
const T1: &str = "2026-10-12T09:00:00Z";
const T2: &str = "2026-10-12T10:00:00Z";
const CONSUMER_NOW: &str = "2026-10-16T12:00:00.000000Z";

// ---------------------------------------------------------------------------
// Paths, normalization and golden IO
// ---------------------------------------------------------------------------

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn mail_root() -> PathBuf {
    repo_root().join("fixtures/mail")
}

fn phase7_root() -> PathBuf {
    support::fixtures_root().join("phase7")
}

fn golden_dir() -> PathBuf {
    support::fixtures_root().join("goldens/phase7")
}

fn golden_path(name: &str) -> PathBuf {
    golden_dir().join(name)
}

fn read_json(path: &Path) -> Result<Value, Box<dyn Error>> {
    let bytes =
        fs::read(path).unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()));
    Ok(serde_json::from_slice(&bytes)?)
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
        "golden mismatch in fixtures/mirko/goldens/phase7/{name}; review and regenerate with: {REGENERATE_HINT}"
    );
    Ok(())
}

fn write_golden_json(name: &str, value: &Value) -> TestResult {
    fs::create_dir_all(golden_dir())?;
    fs::write(golden_path(name), pretty_json(value)?)?;
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Normalizes a checkout-absolute fixture path to `fixtures/mail/...`.
fn normalize_fixture_path(raw: &str, root: &Path) -> String {
    let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    match Path::new(raw).strip_prefix(&canonical_root) {
        Ok(relative) => format!(
            "fixtures/mail/{}",
            relative.to_string_lossy().replace('\\', "/")
        ),
        Err(_) => raw.to_owned(),
    }
}

fn normalize_source_paths(value: &mut Value, root: &Path) {
    if let Some(object) = value.as_object_mut() {
        if let Some(Value::String(path)) = object.get_mut("path") {
            *path = normalize_fixture_path(path, root);
        }
    }
}

fn normalize_source_list(sources: &mut Value, root: &Path) {
    if let Some(items) = sources.as_array_mut() {
        for source in items {
            normalize_source_paths(source, root);
        }
    }
}

fn normalized_sources_json(sources: &[MailSource], root: &Path) -> Result<Value, Box<dyn Error>> {
    let mut value = serde_json::to_value(sources)?;
    normalize_source_list(&mut value, root);
    Ok(value)
}

/// Recomputes the S7-15 source configuration fingerprint over normalized
/// fixture paths. The real API fingerprint is asserted against the
/// unnormalized paths before this normalized form is written.
fn normalized_reload_revision(sources: &[Value]) -> String {
    let mut canonical = String::new();
    for source in sources {
        canonical.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            source["name"].as_str().expect("source name"),
            source["kind"].as_str().expect("source kind"),
            source["path"].as_str().expect("source path"),
            if source["enabled"].as_bool().expect("source enabled") {
                '1'
            } else {
                '0'
            },
            source["config_revision"].as_i64().expect("source revision"),
        ));
    }
    sha256_hex(canonical.as_bytes())
}

fn normalize_reload_outcome(value: &mut Value, root: &Path) -> Result<(), Box<dyn Error>> {
    let sources = value
        .get_mut("sources")
        .ok_or("reload outcome missing sources")?;
    normalize_source_list(sources, root);
    let normalized_revision = normalized_reload_revision(sources.as_array().expect("sources"));
    if value.get("current_revision").is_some() {
        value["current_revision"] = json!(normalized_revision);
    }
    if value
        .get("previous_revision")
        .is_some_and(|previous| !previous.is_null())
    {
        value["previous_revision"] = json!(normalized_revision);
    }
    Ok(())
}

fn normalize_cycle_outcome(value: &mut Value, root: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(reload) = value.get_mut("reload") {
        normalize_reload_outcome(reload, root)?;
    }
    if let Some(results) = value
        .get_mut("ingest")
        .and_then(|ingest| ingest.get_mut("results"))
        .and_then(Value::as_array_mut)
    {
        for result in results {
            normalize_source_paths(result, root);
        }
    }
    Ok(())
}

fn normalize_health(
    health: &Value,
    live_sources: &[MailSource],
    root: &Path,
) -> Result<Value, Box<dyn Error>> {
    let mut value = health.clone();
    value["store_dir"] = json!("<mail_store>");
    let normalized_sources = normalized_sources_json(live_sources, root)?;
    value["config_revision"] = json!(normalized_reload_revision(
        normalized_sources.as_array().expect("sources")
    ));
    Ok(value)
}

fn normalize_source_rows(sources: &[MailSource], root: &Path) -> Result<Value, Box<dyn Error>> {
    normalized_sources_json(sources, root)
}

fn source_file_rows(store: &CentralMailStore) -> Result<Value, Box<dyn Error>> {
    let sources = list_sources(store)?;
    let mut by_source = Map::new();
    for source in sources {
        let rows = store.list_source_files(&source.name)?;
        let rows_json: Vec<Value> = rows
            .into_iter()
            .map(|row| {
                json!({
                    "file_key": row.file_key,
                    "size_bytes": row.size_bytes,
                    "prefix_sha256": row.prefix_sha256,
                    "last_complete_offset": row.last_complete_offset,
                    "status": row.status,
                    "error": row.error,
                    "updated_at": row.updated_at,
                })
            })
            .collect();
        by_source.insert(source.name, Value::Array(rows_json));
    }
    Ok(Value::Object(by_source))
}

fn central_messages_snapshot(store: &CentralMailStore) -> Result<Value, Box<dyn Error>> {
    let mut messages = store.list_messages(&MessageQuery::new().limit(1000))?;
    messages.sort_by_key(|message| message.seq);
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        let mut object = serde_json::to_value(&message)?;
        object["tags"] = serde_json::to_value(store.list_tags(&message.raw_sha256)?)?;
        object["occurrences"] =
            serde_json::to_value(store.list_occurrences_for_message(&message.raw_sha256)?)?;
        out.push(object);
    }
    Ok(Value::Array(out))
}

fn mail_kind_from_str(value: &str) -> MailSourceKind {
    value
        .parse()
        .unwrap_or_else(|error| panic!("parse source kind {value:?}: {error}"))
}

fn selection_cases_snapshot() -> Result<Value, Box<dyn Error>> {
    let root = phase7_root();
    let doc = read_json(&root.join("metadata/mail_selection_cases.json"))?;
    let catalog = doc["source_catalog"]
        .as_array()
        .ok_or("source_catalog array")?;
    let temp = tempdir()?;
    let store = CentralMailStore::open(temp.path().join("selection-store"))?;
    for entry in catalog.iter().rev() {
        let name = entry["name"].as_str().ok_or("catalog name")?;
        let kind = mail_kind_from_str(entry["kind"].as_str().ok_or("catalog kind")?);
        let path = mail_root().join(entry["fixture_path"].as_str().ok_or("fixture_path")?);
        let input = MailSourceInput::new(name, kind, path.to_string_lossy().into_owned())
            .with_enabled(entry["enabled"].as_bool().ok_or("enabled")?);
        add_source(&store, &input, T0)?;
    }
    let all_names: Vec<String> = list_sources(&store)?
        .into_iter()
        .map(|source| source.name)
        .collect();
    let mut cases = Vec::new();
    for case in doc["selection_cases"]
        .as_array()
        .ok_or("selection_cases array")?
    {
        let name = case["name"].as_str().ok_or("case name")?;
        let selection_value = &case["selection"];
        let selection = if selection_value.is_null() {
            None
        } else {
            Some(
                selection_value
                    .as_array()
                    .ok_or("selection array")?
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or("selection strings")?,
            )
        };
        let mut object = Map::new();
        object.insert("name".to_owned(), json!(name));
        object.insert("selection".to_owned(), selection_value.clone());
        if let Some(expected) = case.get("expected").filter(|value| !value.is_null()) {
            let resolved = match &selection {
                Some(names) => resolve_session_sources(&store, names),
                None => resolve_session_sources_opt(&store, None),
            }?;
            let actual: Vec<String> = resolved.into_iter().map(|source| source.name).collect();
            let expected_names: Vec<String> = expected
                .as_array()
                .ok_or("selection expected array")?
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or("selection expected strings")?;
            assert_eq!(actual, expected_names, "selection case {name}");
            object.insert("resolved".to_owned(), json!(actual));
        } else {
            let expected_error = case["expected_error"].as_str().ok_or("expected_error")?;
            let names = selection.as_ref().ok_or("error selection")?;
            let error = resolve_session_sources(&store, names).expect_err("selection must fail");
            let error_kind = match (expected_error, &error) {
                ("disabled", MailSourceError::Disabled { .. }) => "disabled",
                ("unknown", MailSourceError::UnknownSource { .. }) => "unknown",
                ("duplicate_selection", MailSourceError::DuplicateSelection { .. }) => {
                    "duplicate_selection"
                }
                ("validation", MailSourceError::Validation { field: "name", .. }) => "validation",
                other => panic!("selection case {name} unexpected error {other:?}"),
            };
            object.insert("error_kind".to_owned(), json!(error_kind));
        }
        cases.push(Value::Object(object));
    }
    let mut config_cases = Vec::new();
    for case in doc["config_selection_cases"]
        .as_array()
        .ok_or("config_selection_cases array")?
    {
        let name = case["name"].as_str().ok_or("config case name")?;
        let config = case["config"].as_str().ok_or("config case config")?;
        let loaded = MeetingConfig::from_json_str(&fs::read_to_string(root.join(config))?)?;
        let resolved = resolve_session_sources(&store, &loaded.config.mail_sources)?;
        let actual: Vec<String> = resolved.into_iter().map(|source| source.name).collect();
        let expected_names: Vec<String> = case["expected"]
            .as_array()
            .ok_or("config selection expected")?
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or("config selection expected strings")?;
        assert_eq!(actual, expected_names, "config selection {name}");
        config_cases.push(json!({
            "name": name,
            "config": config,
            "config_mail_sources": loaded.config.mail_sources,
            "resolved": actual,
        }));
    }
    Ok(json!({
        "catalog_all_sources": all_names,
        "selection_cases": cases,
        "config_selection_cases": config_cases,
    }))
}

// ---------------------------------------------------------------------------
// Store-backed fake central client for session consumer replays
// ---------------------------------------------------------------------------

struct StoreClient {
    store: Arc<CentralMailStore>,
    occurrence_queries: Mutex<Vec<CentralOccurrenceQuery>>,
}

impl StoreClient {
    fn new(store: Arc<CentralMailStore>) -> Self {
        Self {
            store,
            occurrence_queries: Mutex::new(Vec::new()),
        }
    }

    fn occurrence_queries(&self) -> Vec<CentralOccurrenceQuery> {
        self.occurrence_queries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

fn client_error(message: impl std::fmt::Display) -> CentralMailClientError {
    CentralMailClientError::Transport(message.to_string())
}

impl CentralMailClient for StoreClient {
    fn list_sources(&self) -> Result<Vec<MailSource>, CentralMailClientError> {
        list_sources(&self.store).map_err(client_error)
    }

    fn list_occurrences(
        &self,
        query: &CentralOccurrenceQuery,
    ) -> Result<CentralOccurrencePage, CentralMailClientError> {
        self.occurrence_queries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(query.clone());
        let fetch = |after: i64, limit: usize| {
            if query.first_only {
                self.store
                    .list_messages_by_first_tag_after_occurrence(&query.tag, after, limit)
            } else {
                self.store
                    .list_messages_by_tag_after_occurrence(&query.tag, after, limit)
            }
        };
        let occurrences: Vec<TaggedOccurrence> = if let Some(source) = &query.source {
            fetch(query.after, 1000)
                .map_err(client_error)?
                .into_iter()
                .filter(|tagged| &tagged.occurrence.source_name == source)
                .take(query.limit)
                .collect()
        } else {
            fetch(query.after, query.limit).map_err(client_error)?
        };
        let count = occurrences.len();
        let next_after = occurrences
            .last()
            .map(|tagged| tagged.occurrence.seq)
            .unwrap_or(query.after);
        let has_more = count == query.limit;
        Ok(CentralOccurrencePage {
            occurrences,
            count,
            limit: query.limit,
            after: query.after,
            next_after,
            has_more,
        })
    }

    fn fetch_raw(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        let message = self
            .store
            .get_message_by_seq(message_seq)
            .map_err(client_error)?
            .ok_or_else(|| CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message not found".to_owned(),
            })?;
        self.store
            .blobs()
            .read(&message.raw_sha256)
            .map_err(client_error)
    }

    fn fetch_body(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        let message = self
            .store
            .get_message_by_seq(message_seq)
            .map_err(client_error)?
            .ok_or_else(|| CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message not found".to_owned(),
            })?;
        let Some(body_sha256) = message.body_sha256 else {
            return Err(CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message has no decoded body".to_owned(),
            });
        };
        self.store.blobs().read(&body_sha256).map_err(client_error)
    }
}

fn session_config(tags: &[&str], mail_sources: &[&str], source_root: &Path) -> Value {
    let meeting_id = tags.first().copied().unwrap_or("SA3#900");
    json!({
        "schema_version": 1,
        "meeting": {
            "id": meeting_id,
            "title": format!("{meeting_id} Synthetic Fictional Meeting"),
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "meeting_tags": tags,
        "mail_sources": mail_sources,
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": source_root.to_string_lossy(),
            "username": "anonymous"
        }
    })
}

fn make_session_folder(
    root: &Path,
    tags: &[&str],
    mail_sources: &[&str],
    source_root: &Path,
) -> Result<MeetingFolder, Box<dyn Error>> {
    Ok(MeetingFolder::create(
        root,
        session_config(tags, mail_sources, source_root),
    )?)
}

fn session_email_rows(folder: &MeetingFolder) -> Result<Value, Box<dyn Error>> {
    let connection = folder.open_db_read_only()?;
    let mut statement = connection.prepare(
        "SELECT id, message_id, subject, meeting_id, inference, ingested_at, \
                raw_blob_hash, body_blob_hash FROM email ORDER BY id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        let id: i64 = row.get(0)?;
        let message_id: String = row.get(1)?;
        let subject: Option<String> = row.get(2)?;
        let meeting_id: Option<String> = row.get(3)?;
        let inference: Option<String> = row.get(4)?;
        let ingested_at: String = row.get(5)?;
        let raw_blob_hash: Option<String> = row.get(6)?;
        let body_blob_hash: Option<String> = row.get(7)?;
        Ok((
            id,
            message_id,
            subject,
            meeting_id,
            inference,
            ingested_at,
            raw_blob_hash,
            body_blob_hash,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            message_id,
            subject,
            meeting_id,
            inference,
            ingested_at,
            raw_blob_hash,
            body_blob_hash,
        ) = row?;
        let inference: Option<Value> = match inference {
            Some(text) => Some(serde_json::from_str(&text)?),
            None => None,
        };
        let mut mentions_statement = connection.prepare(
            "SELECT tdoc_number, scope, confidence FROM email_mention \
             WHERE email_id = ?1 ORDER BY tdoc_number ASC, scope ASC",
        )?;
        let mentions = mentions_statement
            .query_map([id], |row| {
                Ok(json!({
                    "tdoc_number": row.get::<_, String>(0)?,
                    "scope": row.get::<_, String>(1)?,
                    "confidence": row.get::<_, f64>(2)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.push(json!({
            "id": id,
            "message_id": message_id,
            "subject": subject,
            "meeting_id": meeting_id,
            "inference": inference,
            "ingested_at": ingested_at,
            "raw_blob_hash": raw_blob_hash,
            "body_blob_hash": body_blob_hash,
            "mentions": mentions,
        }));
    }
    Ok(Value::Array(out))
}

fn consume_once(
    folder: &MeetingFolder,
    store: Arc<CentralMailStore>,
    mode: TagMatchMode,
) -> Result<(Value, Vec<CentralOccurrenceQuery>), Box<dyn Error>> {
    let client = Arc::new(StoreClient::new(store));
    let report = CentralMailConsumer::new(folder, client.clone())
        .with_clock(|| CONSUMER_NOW.to_owned())
        .with_tag_match_mode(mode)
        .consume()?;
    let persisted = load_central_mail_state(folder)?;
    assert_eq!(
        persisted.as_ref(),
        Some(&report.cursor_state),
        "persisted cursor state must match report"
    );
    let queries = client.occurrence_queries();
    let value = json!({
        "report": report,
        "persisted_cursor_state": persisted,
        "session_emails": session_email_rows(folder)?,
        "occurrence_queries": queries,
    });
    Ok((value, client.occurrence_queries()))
}

// ---------------------------------------------------------------------------
// mail_central.golden.json
// ---------------------------------------------------------------------------

fn tag_occurrence_queries_snapshot(store: &CentralMailStore) -> Result<Value, Box<dyn Error>> {
    let doc = read_json(&phase7_root().join("metadata/mail_selection_cases.json"))?;
    let mut cases = Vec::new();
    for case in doc["tag_match_cases"]
        .as_array()
        .ok_or("tag_match_cases array")?
    {
        let name = case["name"].as_str().ok_or("tag case name")?;
        let accepted_tags: Vec<String> = case["accepted_tags"]
            .as_array()
            .ok_or("accepted_tags")?
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or("accepted_tags strings")?;
        let mode = case["mode"].as_str().ok_or("tag case mode")?;
        let mut by_occurrence: BTreeMap<i64, TaggedOccurrence> = BTreeMap::new();
        for tag in &accepted_tags {
            let rows = match mode {
                "first_detected" => {
                    store.list_messages_by_first_tag_after_occurrence(tag, 0, 1000)?
                }
                "any_detected" => store.list_messages_by_tag_after_occurrence(tag, 0, 1000)?,
                other => panic!("{name} unsupported mode {other:?}"),
            };
            for row in rows {
                by_occurrence.entry(row.occurrence.seq).or_insert(row);
            }
        }
        let mut by_source: BTreeMap<String, usize> = BTreeMap::new();
        let mut occurrences = Vec::new();
        let mut message_ids = BTreeSet::new();
        for row in by_occurrence.values() {
            *by_source
                .entry(row.occurrence.source_name.clone())
                .or_default() += 1;
            if let Some(message_id) = &row.message.message_id {
                message_ids.insert(message_id.clone());
            }
            occurrences.push(json!({
                "occurrence_seq": row.occurrence.seq,
                "source_name": row.occurrence.source_name,
                "file_key": row.occurrence.file_key,
                "message_key": row.occurrence.message_key,
                "raw_sha256": row.message.raw_sha256,
                "message_id": row.message.message_id,
                "parse_status": row.message.parse_status,
            }));
        }
        let expected_total = case["expected_total_occurrences"]
            .as_u64()
            .ok_or("expected_total_occurrences")? as usize;
        assert_eq!(by_occurrence.len(), expected_total, "{name} total");
        let expected_by_source = case["expected_by_source"]
            .as_object()
            .ok_or("expected_by_source")?;
        assert_eq!(
            by_source.len(),
            expected_by_source.len(),
            "{name} source count"
        );
        for (source, expected) in expected_by_source {
            assert_eq!(
                by_source.get(source).copied().unwrap_or(0) as u64,
                expected.as_u64().ok_or("expected source count")?,
                "{name} source {source}"
            );
        }
        if let Some(included) = case.get("included_message_ids") {
            for id in included.as_array().ok_or("included ids")? {
                let id = id.as_str().ok_or("included id")?;
                assert!(message_ids.contains(id), "{name} must include {id}");
            }
        }
        if let Some(excluded) = case.get("excluded_message_ids") {
            for id in excluded.as_array().ok_or("excluded ids")? {
                let id = id.as_str().ok_or("excluded id")?;
                assert!(!message_ids.contains(id), "{name} must exclude {id}");
            }
        }
        cases.push(json!({
            "name": name,
            "accepted_tags": accepted_tags,
            "mode": mode,
            "total_occurrences": by_occurrence.len(),
            "by_source": by_source,
            "distinct_message_ids": message_ids,
            "occurrences": occurrences,
        }));
    }
    Ok(Value::Array(cases))
}

fn mail_central_snapshot() -> Result<Value, Box<dyn Error>> {
    let mail_root = mail_root();
    let manifest = read_json(&mail_root.join("sources.json"))?;
    let temp = tempdir()?;
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root)?;
    let clock = Arc::new(Mutex::new(T0.to_owned()));
    let service_clock = clock.clone();
    let service_dir = temp.path().join("central-mail");
    let service = CentralMailService::from_store_dir(&service_dir)?
        .with_clock(move || service_clock.lock().expect("clock lock").clone());

    for source in manifest["sources"].as_array().ok_or("sources array")? {
        let name = source["name"].as_str().ok_or("source name")?;
        let kind = mail_kind_from_str(source["kind"].as_str().ok_or("source kind")?);
        let path = mail_root.join(source["path"].as_str().ok_or("source path")?);
        add_source(
            service.store(),
            &MailSourceInput::new(name, kind, path.to_string_lossy().into_owned()),
            T0,
        )?;
    }

    // Initial reload + ingest at T1.
    *clock.lock().expect("clock lock") = T1.to_owned();
    let first_cycle = service.run_cycle()?;
    assert!(first_cycle.success);
    assert!(first_cycle.reload.changed);
    assert_eq!(first_cycle.ingest.sources_processed, 3);
    assert_eq!(first_cycle.ingest.examined, 21);
    assert_eq!(first_cycle.ingest.new_messages, 20);
    assert_eq!(first_cycle.ingest.deduplicated_messages, 1);
    assert_eq!(first_cycle.ingest.occurrences_added, 21);
    assert_eq!(first_cycle.ingest.tags_indexed, 24);
    assert_eq!(first_cycle.ingest.recovered_messages, 1);
    let health_after_first = service.health();
    let live_after_first = list_sources(service.store())?;
    let actual_revision_after_first =
        glue_meetings::mail::sources::reload_sources(service.store())?.config_revision;
    assert_eq!(
        health_after_first.config_revision.as_deref(),
        Some(actual_revision_after_first.as_str())
    );

    // Idempotent unchanged rescan at T2.
    *clock.lock().expect("clock lock") = T2.to_owned();
    let second_cycle = service.run_cycle()?;
    assert!(second_cycle.success);
    assert!(!second_cycle.reload.changed);
    assert_eq!(
        second_cycle.reload.previous_revision.as_deref(),
        Some(first_cycle.reload.current_revision.as_str())
    );
    assert_eq!(second_cycle.ingest.examined, 0);
    assert_eq!(second_cycle.ingest.new_messages, 0);
    assert_eq!(second_cycle.ingest.deduplicated_messages, 0);
    assert_eq!(second_cycle.ingest.occurrences_added, 0);
    assert_eq!(second_cycle.ingest.tags_indexed, 0);
    for result in &second_cycle.ingest.results {
        assert!(
            result.unchanged_files > 0,
            "{} unchanged files",
            result.source_name
        );
        assert!(result.cursor_updated, "{} cursor", result.source_name);
    }
    let verification = service.verify_storage()?;
    assert!(verification.healthy);
    assert!(verification.verification.missing.is_empty());
    assert!(verification.verification.corrupt.is_empty());
    assert!(verification.verification.unreferenced.is_empty());
    let storage = service.store().storage_report()?;
    assert_eq!(storage.messages, 20);
    assert_eq!(storage.tags, 24);
    assert_eq!(storage.occurrences, 21);
    assert_eq!(storage.sources, 3);
    assert_eq!(storage.source_files, 8);

    let mut first_cycle_value = serde_json::to_value(&first_cycle)?;
    normalize_cycle_outcome(&mut first_cycle_value, &mail_root)?;
    let mut second_cycle_value = serde_json::to_value(&second_cycle)?;
    normalize_cycle_outcome(&mut second_cycle_value, &mail_root)?;
    let first_health_value = serde_json::to_value(&health_after_first)?;
    let first_health_value = normalize_health(&first_health_value, &live_after_first, &mail_root)?;
    let source_files = source_file_rows(service.store())?;
    let sources_after_rescan = normalize_source_rows(&list_sources(service.store())?, &mail_root)?;
    let messages = central_messages_snapshot(service.store())?;
    let tag_queries = tag_occurrence_queries_snapshot(service.store())?;

    // Consumer scenarios over the same central store (all three sources enabled).
    let central_store = Arc::new(service.store().clone());
    let central_storage_before_consumers = central_store.storage_report()?;
    let mut consumer_scenarios = Vec::new();

    // 1. Default all-enabled sources, FirstDetected, initial backfill + idempotent rerun.
    let folder_default = make_session_folder(
        &temp.path().join("session-default-first"),
        &["SA3#900"],
        &[],
        &source_root,
    )?;
    let (first_default, _) = consume_once(
        &folder_default,
        Arc::clone(&central_store),
        TagMatchMode::FirstDetected,
    )?;
    let first_default_report = &first_default["report"];
    assert_eq!(first_default_report["mode"], "first_detected");
    assert_eq!(first_default_report["backfill"], true);
    assert_eq!(
        first_default_report["selected_sources"],
        json!(["shared-eml", "shared-mbox", "shared-thunderbird"])
    );
    assert_eq!(first_default_report["accepted_tags"], json!(["SA3#900"]));
    assert_eq!(first_default_report["new_messages"], 11);
    let (second_default, _) = consume_once(
        &folder_default,
        Arc::clone(&central_store),
        TagMatchMode::FirstDetected,
    )?;
    assert_eq!(second_default["report"]["backfill"], false);
    assert_eq!(second_default["report"]["examined"], 0);
    assert_eq!(second_default["report"]["new_messages"], 0);
    assert_eq!(
        second_default["report"]["cursor_state"],
        first_default["report"]["cursor_state"]
    );
    consumer_scenarios.push(json!({
        "name": "default_all_first_detected_backfill_and_idempotent_rescan",
        "initial": first_default,
        "second_run": second_default,
    }));

    // 2. Explicit selection from session_mail_selection fixture.
    let folder_explicit = make_session_folder(
        &temp.path().join("session-explicit"),
        &["SA3#901"],
        &["shared-mbox", "shared-eml"],
        &source_root,
    )?;
    let (explicit, _) = consume_once(
        &folder_explicit,
        Arc::clone(&central_store),
        TagMatchMode::FirstDetected,
    )?;
    assert_eq!(explicit["report"]["explicit_selection"], true);
    assert_eq!(
        explicit["report"]["selected_sources"],
        json!(["shared-mbox", "shared-eml"])
    );
    assert_eq!(explicit["report"]["backfill"], true);
    consumer_scenarios.push(json!({
        "name": "explicit_selection_first_detected",
        "initial": explicit,
    }));

    // 3. Selection change resets cursors and backfills historical occurrences.
    let folder_selection_change = make_session_folder(
        &temp.path().join("session-selection-change"),
        &["SA3#901"],
        &["shared-eml"],
        &source_root,
    )?;
    let (before_change, _) = consume_once(
        &folder_selection_change,
        Arc::clone(&central_store),
        TagMatchMode::FirstDetected,
    )?;
    assert_eq!(before_change["report"]["new_messages"], 1);
    let updated_config = update_mail_sources(
        &folder_selection_change,
        &["shared-eml".to_owned(), "shared-mbox".to_owned()],
    )?;
    let (after_change, _) = consume_once(
        &folder_selection_change,
        Arc::clone(&central_store),
        TagMatchMode::FirstDetected,
    )?;
    assert_eq!(after_change["report"]["backfill"], true);
    assert_eq!(after_change["report"]["explicit_selection"], true);
    assert_eq!(
        after_change["report"]["selected_sources"],
        json!(["shared-eml", "shared-mbox"])
    );
    assert!(after_change["report"]["reset_reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("changed")));
    assert!(after_change["report"]["warnings"]
        .as_array()
        .is_some_and(|warnings| warnings.iter().any(|warning| warning
            .as_str()
            .is_some_and(|text| text.contains("changed")))));
    assert!(after_change["report"]["new_messages"].as_u64().unwrap_or(0) >= 1);
    consumer_scenarios.push(json!({
        "name": "selection_change_reset_and_backfill",
        "mail_sources_after_update": updated_config.config.mail_sources,
        "initial": before_change,
        "after_selection_change": after_change,
    }));

    // 4. AnyDetected initial backfill includes the later-accepted-tag message.
    let folder_any = make_session_folder(
        &temp.path().join("session-any"),
        &["SA3#900"],
        &[],
        &source_root,
    )?;
    let (any_detected, _) = consume_once(
        &folder_any,
        Arc::clone(&central_store),
        TagMatchMode::AnyDetected,
    )?;
    assert_eq!(any_detected["report"]["mode"], "any_detected");
    assert_eq!(any_detected["report"]["backfill"], true);
    assert_eq!(any_detected["report"]["new_messages"], 12);
    consumer_scenarios.push(json!({
        "name": "any_detected_backfill",
        "initial": any_detected,
    }));

    // 5. Mode switch on an existing session resets cursors and backfills once.
    let folder_mode_switch = make_session_folder(
        &temp.path().join("session-mode-switch"),
        &["SA3#900"],
        &[],
        &source_root,
    )?;
    let (before_mode_switch, _) = consume_once(
        &folder_mode_switch,
        Arc::clone(&central_store),
        TagMatchMode::FirstDetected,
    )?;
    let (after_mode_switch, _) = consume_once(
        &folder_mode_switch,
        Arc::clone(&central_store),
        TagMatchMode::AnyDetected,
    )?;
    assert_eq!(after_mode_switch["report"]["backfill"], true);
    assert!(after_mode_switch["report"]["reset_reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("changed")));
    assert_eq!(after_mode_switch["report"]["new_messages"], 1);
    assert!(
        after_mode_switch["report"]["messages_skipped"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    consumer_scenarios.push(json!({
        "name": "mode_switch_reset_and_backfill",
        "initial": before_mode_switch,
        "after_mode_switch": after_mode_switch,
    }));

    assert_eq!(
        central_store.storage_report()?,
        central_storage_before_consumers,
        "session consumers must never mutate the central store"
    );

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Replay of fixtures/mail named sources and fixtures/mirko/phase7 metadata through S7-15 sources, S7-17 central ingestion, S7-18 central service, S7-16 durable cursors and S7-21 session consumer using a deterministic store-backed fake client; all data is synthetic/fictional.",
        "fixtures": [
            "fixtures/mail/sources.json",
            "fixtures/mail/mbox/shared.mbox",
            "fixtures/mail/eml_tree/",
            "fixtures/mail/thunderbird/",
            "fixtures/mirko/phase7/metadata/mail_selection_cases.json"
        ],
        "fixed_clocks": {
            "sources_created_at": T0,
            "initial_cycle": T1,
            "rescan_and_verification": T2,
            "session_consumer": CONSUMER_NOW
        },
        "normalization": [
            "Absolute fixture mailbox paths are normalized from the checkout path to fixtures/mail/...; temporary store directories are normalized to <mail_store> and temp dirs are never written.",
            "The S7-15 source configuration fingerprint (config_revision/current_revision/previous_revision) is recomputed over normalized fixture paths using the documented canonical source-row formula; per-source integer config_revision values are exact.",
            "Source-file cursor rows omit host-dependent inode and mtime_ns; file_key, size_bytes, prefix_sha256, last_complete_offset, status, error and fixed-clock updated_at stay exact.",
            "Central message/occurrence/tag sequences are exact because ingestion order is deterministic (source-name ascending, reader file/offset order); all timestamps use the injected fixed clocks.",
            "Session consumer scenarios use a deterministic store-backed CentralMailClient over the same temporary central store; session email rows are ordered by deterministic insertion id."
        ],
        "initial_cycle": first_cycle_value,
        "health_after_initial_cycle": first_health_value,
        "idempotent_rescan_cycle": second_cycle_value,
        "sources_after_rescan": sources_after_rescan,
        "source_files_after_rescan": source_files,
        "storage_report": storage,
        "storage_verification": verification,
        "central_messages": messages,
        "tag_occurrence_queries": tag_queries,
        "source_selection_cases": selection_cases_snapshot()?,
        "consumer_scenarios": consumer_scenarios,
        "central_store_unchanged_by_consumers": true,
    }))
}

// ---------------------------------------------------------------------------
// mail_migration.golden.json
// ---------------------------------------------------------------------------

fn mail_migration_snapshot() -> Result<Value, Box<dyn Error>> {
    let root = phase7_root();
    let meta = read_json(&root.join("metadata/migration_cases.json"))?;
    assert_eq!(meta["schema_version"], 1);
    let now = meta["now"].as_str().ok_or("migration now")?;
    let cases_meta = meta["cases"].as_array().ok_or("migration cases")?;

    let mut cases = Vec::new();
    for case in cases_meta {
        let name = case["name"].as_str().ok_or("case name")?;
        let config = case["config"].as_str().ok_or("case config")?;
        let session_key = case["session_key"].as_str().ok_or("session_key")?;
        let raw = read_json(&root.join(config))?;
        let loaded = MeetingConfig::from_json_value(&raw)?;
        for needle in case["expected_config_warnings_contains"]
            .as_array()
            .ok_or("expected_config_warnings_contains")?
        {
            let needle = needle.as_str().ok_or("warning needle")?;
            assert!(
                loaded
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(needle)),
                "{name} config warnings missing {needle:?}: {:?}",
                loaded.warnings
            );
        }

        let temp = tempdir()?;
        let store = CentralMailStore::open(temp.path().join("loaded-store"))?;
        let outcome = migrate_legacy_mail_loaded(&store, &loaded, session_key, None, now)?;
        let expected = &case["expected"];
        assert_eq!(
            outcome.legacy_present,
            expected["legacy_present"].as_bool().unwrap()
        );
        assert_eq!(outcome.reused, expected["reused"].as_bool().unwrap());
        assert_eq!(
            outcome.sources.len(),
            expected["sources"].as_array().unwrap().len(),
            "{name} source count"
        );
        for (actual, expected_source) in outcome
            .sources
            .iter()
            .zip(expected["sources"].as_array().unwrap())
        {
            assert_eq!(actual.name, expected_source["name"].as_str().unwrap());
            assert_eq!(
                actual.kind.as_str(),
                expected_source["kind"].as_str().unwrap()
            );
            assert_eq!(actual.path, expected_source["path"].as_str().unwrap());
            assert_eq!(
                actual.name,
                derive_legacy_source_name(session_key, actual.kind, &actual.path)
            );
        }
        let expected_warnings: Vec<String> = expected["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| warning.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(outcome.warnings, expected_warnings, "{name} warnings");
        let stored_sources = normalize_source_rows(&list_sources(&store)?, &root)?;
        assert_eq!(
            stored_sources.as_array().unwrap().len(),
            outcome.sources.len(),
            "{name} stored source count"
        );

        let updated = apply_legacy_migration_to_loaded(&loaded, &outcome)?;
        let expected_selection: Vec<String> = case["expected_mail_sources_after_apply"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            updated.config.mail_sources, expected_selection,
            "{name} mail_sources after apply"
        );
        let mut preserved_unknown_keys = Vec::new();
        if let Some(preserved) = case.get("preserve_unknown_keys") {
            for entry in preserved.as_array().ok_or("preserve_unknown_keys")? {
                let pointer = entry["pointer"].as_str().ok_or("pointer")?;
                let actual = updated
                    .raw_value
                    .pointer(pointer)
                    .ok_or_else(|| format!("{name} missing preserved pointer {pointer}"))?;
                assert_eq!(actual, &entry["value"], "{name} preserved {pointer}");
                preserved_unknown_keys.push(json!({
                    "pointer": pointer,
                    "value": actual,
                }));
            }
        }

        let raw_store = CentralMailStore::open(temp.path().join("raw-store"))?;
        let raw_outcome = migrate_legacy_mail_raw_json(&raw_store, &raw, session_key, None, now)?;
        assert_eq!(raw_outcome, outcome, "{name} raw/loaded migration parity");
        assert_eq!(
            list_sources(&raw_store)?.len(),
            outcome.sources.len(),
            "{name} raw store source count"
        );

        let repeat = migrate_legacy_mail_loaded(&store, &loaded, session_key, None, now)?;
        assert_eq!(
            repeat.reused,
            case["repeat_reused"].as_bool().ok_or("repeat_reused")?,
            "{name} repeat reused"
        );
        assert_eq!(
            repeat.source_names(),
            outcome.source_names(),
            "{name} repeat names"
        );
        assert_eq!(repeat.warnings, outcome.warnings, "{name} repeat warnings");
        assert_eq!(
            list_sources(&store)?.len(),
            outcome.sources.len(),
            "{name} repeat must not duplicate sources"
        );

        cases.push(json!({
            "name": name,
            "config": config,
            "session_key": session_key,
            "loaded_config_warnings": loaded.warnings,
            "outcome": outcome,
            "stored_sources": stored_sources,
            "mail_sources_after_apply": updated.config.mail_sources,
            "preserved_unknown_keys": preserved_unknown_keys,
            "raw_helper_matches_loaded": true,
            "repeat": repeat,
            "source_count_after_repeat": list_sources(&store)?.len(),
        }));
    }

    let mut reuse_cases = Vec::new();
    for reuse in meta["reuse_cases"].as_array().ok_or("reuse_cases")? {
        let name = reuse["name"].as_str().ok_or("reuse case name")?;
        let base_case = cases_meta
            .iter()
            .find(|case| case["name"] == reuse["base_case"])
            .ok_or("reuse base case")?;
        let temp = tempdir()?;
        let store = CentralMailStore::open(temp.path().join("reuse-store"))?;
        let base_loaded = MeetingConfig::from_json_value(&read_json(
            &root.join(base_case["config"].as_str().unwrap()),
        )?)?;
        let base = migrate_legacy_mail_loaded(
            &store,
            &base_loaded,
            base_case["session_key"].as_str().unwrap(),
            None,
            now,
        )?;
        let next_loaded = MeetingConfig::from_json_value(&read_json(
            &root.join(reuse["next_config"].as_str().unwrap()),
        )?)?;
        let next = migrate_legacy_mail_loaded(
            &store,
            &next_loaded,
            reuse["next_session_key"].as_str().unwrap(),
            None,
            now,
        )?;
        assert!(next.legacy_present && next.reused, "{name} reused");
        assert_eq!(next.sources.len(), 1);
        assert_eq!(
            next.sources[0].name,
            reuse["expected_source_name"].as_str().unwrap()
        );
        assert_eq!(next.sources[0].name, base.sources[0].name);
        assert_eq!(
            next.sources[0].kind.as_str(),
            reuse["expected_kind"].as_str().unwrap()
        );
        assert_eq!(
            next.sources[0].path,
            reuse["expected_path"].as_str().unwrap()
        );
        assert_eq!(
            next.warnings,
            reuse["expected_warnings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        );
        let stored_sources = normalize_source_rows(&list_sources(&store)?, &root)?;
        assert_eq!(
            stored_sources.as_array().unwrap().len() as u64,
            reuse["expected_source_count_after"].as_u64().unwrap()
        );
        reuse_cases.push(json!({
            "name": name,
            "base_case": reuse["base_case"],
            "next_config": reuse["next_config"],
            "next_session_key": reuse["next_session_key"],
            "base_outcome": base,
            "next_outcome": next,
            "stored_sources": stored_sources,
            "source_count_after": list_sources(&store)?.len(),
        }));
    }

    // Replay phase7 session metadata against the linked config fixtures.
    let sessions_meta = read_json(&root.join("metadata/sessions.json"))?;
    let mut sessions = Vec::new();
    for session in sessions_meta["sessions"]
        .as_array()
        .ok_or("sessions array")?
    {
        let id = session["id"].as_str().ok_or("session id")?;
        let slug = session["slug"].as_str().ok_or("session slug")?;
        let display_name = session["display_name"].as_str().ok_or("display_name")?;
        let meeting_tags: Vec<String> = session["meeting_tags"]
            .as_array()
            .ok_or("meeting_tags")?
            .iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or("meeting_tags strings")?;
        let share_path = session["share_path"].as_str().ok_or("share_path")?;
        let config_fixture = session["config_fixture"].as_str().ok_or("config_fixture")?;
        validate_session_id(id)?;
        validate_slug(slug)?;
        assert_eq!(
            normalize_display_name(Some(display_name))?,
            Some(display_name.to_owned())
        );
        assert_eq!(normalize_meeting_tags(&meeting_tags)?, meeting_tags);
        assert_eq!(share_path, format!("/{slug}/"));
        let loaded = MeetingConfig::from_json_value(&read_json(&root.join(config_fixture))?)?;
        let expected_selection: Vec<String> = session["expected_mail_sources_selection"]
            .as_array()
            .ok_or("expected_mail_sources_selection")?
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            loaded.config.mail_sources, expected_selection,
            "{id} selection"
        );
        sessions.push(json!({
            "id": id,
            "slug": slug,
            "display_name": display_name,
            "meeting_tags": meeting_tags,
            "share_path": share_path,
            "config_fixture": config_fixture,
            "expected_mail_sources_selection": expected_selection,
            "config_mail_sources": loaded.config.mail_sources,
        }));
    }

    Ok(json!({
        "schema_version": 1,
        "synthetic": true,
        "provenance": "Replay of fixtures/mirko/phase7/configs and metadata through S7-15 legacy mail migration helpers (loaded, raw JSON, apply) with the fixed metadata timestamp; all data is synthetic/fictional and fake /srv/glue-fixtures paths need not exist.",
        "fixtures": [
            "fixtures/mirko/phase7/configs/",
            "fixtures/mirko/phase7/metadata/migration_cases.json",
            "fixtures/mirko/phase7/metadata/sessions.json",
            "fixtures/mirko/phase7/metadata/mail_selection_cases.json"
        ],
        "fixed_clock": now,
        "normalization": [
            "All timestamps use the metadata fixed clock; fake /srv/glue-fixtures paths are fixture constants and no host filesystem state is read.",
            "Temporary central store directories are never serialized; stored source rows contain only fixture names/kinds/paths and fixed-clock timestamps.",
            "Unknown keys are asserted preserved verbatim at their JSON pointers and recorded verbatim.",
            "Selection metadata replay uses a temporary central store populated from the fixture source catalog with shared-thunderbird disabled."
        ],
        "cases": cases,
        "reuse_cases": reuse_cases,
        "sessions_metadata": sessions,
        "source_selection_cases": selection_cases_snapshot()?,
    }))
}

// ---------------------------------------------------------------------------
// Tests and ignored regeneration helper
// ---------------------------------------------------------------------------

#[test]
fn mail_central_golden() -> TestResult {
    let snapshot = mail_central_snapshot()?;
    assert_golden_json("mail_central.golden.json", &snapshot)
}

#[test]
fn mail_migration_golden() -> TestResult {
    let snapshot = mail_migration_snapshot()?;
    assert_golden_json("mail_migration.golden.json", &snapshot)
}

#[test]
#[ignore = "regeneration helper; normal tests only read committed goldens"]
fn regenerate_phase7_goldens() -> TestResult {
    let central = mail_central_snapshot()?;
    write_golden_json("mail_central.golden.json", &central)?;
    let migration = mail_migration_snapshot()?;
    write_golden_json("mail_migration.golden.json", &migration)?;
    Ok(())
}
