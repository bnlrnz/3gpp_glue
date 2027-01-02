//! Offline tests for the session-side central shared mail consumer (S7-21).
//!
//! All data is synthetic and local: temporary portable meeting folders, a
//! temporary central mail store, and a temporary Unix HTTP server. No network,
//! real mailboxes or real data are used.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Utc};
use glue_core::ops::OperationStatus;
use glue_meetings::blobs::BlobStore;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::blobs::sha256_hex;
use glue_meetings::mail::consumer::{
    central_mail_fingerprint, CentralMailClient, CentralMailClientError, CentralMailConsumeReport,
    CentralMailConsumer, CentralMailConsumerError, CentralMailCursorState, CentralOccurrencePage,
    CentralOccurrenceQuery, UnixCentralMailClient, CENTRAL_MAIL_STATE_KEY,
    CENTRAL_MAIL_STATE_VERSION,
};
use glue_meetings::mail::source::{MailParseOptions, MailSourceKind, RawMailMessage};
use glue_meetings::mail::sources::{
    add_source, list_sources, set_enabled, MailSource, MailSourceInput,
};
use glue_meetings::mail::store::{
    CentralMailStore, CentralMessage, MailOccurrence, NewCentralMessage, NewMailTag, StoredMessage,
    TaggedOccurrence,
};
use glue_meetings::policy::{find_meeting_tags, TagMatchMode};
use glue_meetings::repository::collab::{notifications, NotificationKind, NotificationQuery};
use glue_meetings::runtime::{SessionRuntime, OP_CENTRAL_MAIL_INGEST, OP_SYNC};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use tempfile::tempdir;

const T0: &str = "2026-10-12T08:00:00Z";
const T1: &str = "2026-10-12T09:00:00Z";
const T2: &str = "2026-10-12T10:00:00Z";
const FIXED_NOW: &str = "2026-10-16T12:00:00.000000Z";

// ---------------------------------------------------------------------------
// Fixtures and helpers
// ---------------------------------------------------------------------------

fn open_central(dir: &Path) -> Arc<CentralMailStore> {
    Arc::new(CentralMailStore::open(dir.join("central")).expect("open central store"))
}

fn add_central_source(
    store: &CentralMailStore,
    name: &str,
    kind: MailSourceKind,
    enabled: bool,
) -> MailSource {
    add_source(
        store,
        &MailSourceInput::new(name, kind, format!("/synthetic/mail/{name}.source"))
            .with_enabled(enabled),
        T0,
    )
    .expect("add central source")
}

fn session_config(tags: &[&str], mail_sources: &[&str], source_root: &Path) -> Value {
    let meeting_id = tags.first().copied().unwrap_or("SA3#130");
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

fn make_folder(
    root: &Path,
    tags: &[&str],
    mail_sources: &[&str],
    source_root: &Path,
) -> MeetingFolder {
    MeetingFolder::create(root, session_config(tags, mail_sources, source_root))
        .expect("create synthetic meeting folder")
}

fn raw_mail(
    message_id: Option<&str>,
    subject: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Vec<u8> {
    let mut raw = String::new();
    raw.push_str("From: Alice Example <alice@test.invalid>\n");
    raw.push_str("To: SA3 Delegates <delegates@example.invalid>\n");
    raw.push_str(&format!("Subject: {subject}\n"));
    raw.push_str("Date: Mon, 12 Oct 2026 09:00:00 +0000\n");
    if let Some(id) = message_id {
        raw.push_str(&format!("Message-ID: <{id}>\n"));
    }
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\n"));
    }
    raw.push_str("MIME-Version: 1.0\nContent-Type: text/plain; charset=utf-8\n\n");
    raw.push_str(body);
    if !body.ends_with('\n') {
        raw.push('\n');
    }
    raw.into_bytes()
}

fn subject_tags(subject: &str) -> Vec<NewMailTag> {
    find_meeting_tags(subject)
        .into_iter()
        .enumerate()
        .map(|(ordinal, found)| NewMailTag::new(found.raw, found.canonical, ordinal, ordinal == 0))
        .collect()
}

fn insert_central_raw(
    store: &CentralMailStore,
    source_name: &str,
    file_key: &str,
    message_key: &str,
    raw: Vec<u8>,
) -> StoredMessage {
    let parsed = RawMailMessage::new(
        MailSourceKind::Mbox,
        format!("/synthetic/mail/{source_name}.source"),
        file_key,
        Some(0),
        raw,
    )
    .into_parsed(&MailParseOptions::default());
    let tags = subject_tags(&parsed.subject);
    let message = NewCentralMessage::from_parsed(
        &parsed,
        tags,
        source_name,
        file_key,
        Some(message_key.to_owned()),
        T1,
        T1,
    );
    store
        .insert_message(message)
        .expect("insert central message")
}

#[allow(clippy::too_many_arguments)]
fn insert_central_message(
    store: &CentralMailStore,
    source_name: &str,
    file_key: &str,
    message_key: &str,
    message_id: Option<&str>,
    subject: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> StoredMessage {
    insert_central_raw(
        store,
        source_name,
        file_key,
        message_key,
        raw_mail(message_id, subject, body, headers),
    )
}

fn fixed_clock() -> impl Fn() -> String + Send + Sync + 'static {
    || FIXED_NOW.to_owned()
}

fn session_email_count(folder: &MeetingFolder) -> i64 {
    let conn = folder.open_db_read_only().expect("open session db");
    conn.query_row("SELECT COUNT(*) FROM email", [], |row| row.get(0))
        .expect("count emails")
}

fn session_email_ids(folder: &MeetingFolder) -> Vec<String> {
    let conn = folder.open_db_read_only().expect("open session db");
    let mut statement = conn
        .prepare("SELECT message_id FROM email ORDER BY id ASC")
        .expect("prepare email ids");
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query email ids");
    rows.map(|row| row.expect("email id")).collect::<Vec<_>>()
}

fn session_meta(folder: &MeetingFolder, key: &str) -> Option<String> {
    let conn = folder.open_db_read_only().expect("open session db");
    conn.query_row(
        "SELECT value FROM meeting_meta WHERE key = ?1",
        [key],
        |row| row.get(0),
    )
    .optional()
    .expect("query meeting_meta")
}

fn set_session_meta(folder: &MeetingFolder, key: &str, value: &str) {
    let db = folder.open_db().expect("open session db");
    let conn = db.connect().expect("connect session db");
    conn.execute(
        "INSERT INTO meeting_meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, value],
    )
    .expect("write meeting_meta");
}

fn delete_session_meta(folder: &MeetingFolder, key: &str) {
    let db = folder.open_db().expect("open session db");
    let conn = db.connect().expect("connect session db");
    conn.execute("DELETE FROM meeting_meta WHERE key = ?1", [key])
        .expect("delete meeting_meta");
}

fn session_scalar(folder: &MeetingFolder, sql: &str) -> i64 {
    let conn = folder.open_db_read_only().expect("open session db");
    conn.query_row(sql, [], |row| row.get(0))
        .expect("session scalar")
}

fn client_error(message: impl std::fmt::Display) -> CentralMailClientError {
    CentralMailClientError::Transport(message.to_string())
}

// ---------------------------------------------------------------------------
// Store-backed fake central client (no network, real central store types)
// ---------------------------------------------------------------------------

struct StoreClient {
    store: Arc<CentralMailStore>,
    occurrence_queries: Mutex<Vec<CentralOccurrenceQuery>>,
    raw_fetches: Mutex<Vec<i64>>,
    body_fetches: Mutex<Vec<i64>>,
    fail_raw: Mutex<BTreeSet<i64>>,
}

impl StoreClient {
    fn new(store: Arc<CentralMailStore>) -> Self {
        Self {
            store,
            occurrence_queries: Mutex::new(Vec::new()),
            raw_fetches: Mutex::new(Vec::new()),
            body_fetches: Mutex::new(Vec::new()),
            fail_raw: Mutex::new(BTreeSet::new()),
        }
    }

    fn occurrence_queries(&self) -> Vec<CentralOccurrenceQuery> {
        self.occurrence_queries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn raw_fetches(&self) -> Vec<i64> {
        self.raw_fetches
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn fail_raw(&self, message_seq: i64) {
        self.fail_raw
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(message_seq);
    }

    fn clear_fail_raw(&self, message_seq: i64) {
        self.fail_raw
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&message_seq);
    }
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
        self.raw_fetches
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(message_seq);
        if self
            .fail_raw
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&message_seq)
        {
            return Err(CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail blob is missing".to_owned(),
            });
        }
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
        self.body_fetches
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(message_seq);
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

// ---------------------------------------------------------------------------
// Tag mode, untagged exclusion, all-tag compatibility
// ---------------------------------------------------------------------------

#[test]
fn backfill_suppresses_mail_notifications_and_incremental_mail_notifies() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("source root");
    let central = open_central(temp.path());
    add_central_source(&central, "alpha", MailSourceKind::Mbox, true);
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@0",
        Some("old@test.invalid"),
        "[SA3#130] Historical message",
        "Old body.",
        &[],
    );
    let folder = make_folder(
        &temp.path().join("session"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let first = CentralMailConsumer::new(&folder, client.clone())
        .with_clock(fixed_clock())
        .consume()
        .expect("initial backfill");
    assert!(first.backfill);
    assert_eq!(first.new_messages, 1);
    assert_eq!(
        session_meta(&folder, "mail.notification.baseline").as_deref(),
        Some("1")
    );
    assert!(notifications(&folder.open_db().expect("db"), &NotificationQuery::legacy())
        .expect("notifications after backfill")
        .is_empty());

    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@1",
        Some("new@test.invalid"),
        "[SA3#130] Fresh matching message",
        "New body.",
        &[],
    );
    let second = CentralMailConsumer::new(&folder, client)
        .with_clock(fixed_clock())
        .consume()
        .expect("incremental consume");
    assert!(!second.backfill);
    assert_eq!(second.new_messages, 1);
    assert_eq!(
        session_meta(&folder, "mail.notification.baseline").as_deref(),
        Some("1")
    );
    let items = notifications(&folder.open_db().expect("db"), &NotificationQuery::legacy())
        .expect("notifications after incremental");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, NotificationKind::Mail);
    assert_eq!(items[0].reference, "mail-2");
    assert_eq!(items[0].title, "New mail: [SA3#130] Fresh matching message");
}

#[test]
fn first_tag_compatibility_any_detected_all_tags_and_untagged_exclusion() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("source root");
    let central = open_central(temp.path());
    add_central_source(&central, "alpha", MailSourceKind::Mbox, true);

    let first_ok = insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@0",
        Some("first-ok@test.invalid"),
        "[SA3#130] [SA2#5] First accepted tag",
        "Body for first accepted message.",
        &[],
    );
    let later_ok = insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@1",
        Some("later-ok@test.invalid"),
        "[SA2#5] [SA3#130] Later accepted tag",
        "Body for later accepted message.",
        &[],
    );
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@2",
        Some("untagged@test.invalid"),
        "Lunch plans with no meeting tag",
        "Untagged body.",
        &[],
    );
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@3",
        Some("foreign@test.invalid"),
        "[SA1#7] Foreign meeting tag",
        "Foreign body.",
        &[],
    );

    // FirstDetected compatibility: only the first detected tag matters.
    let folder_first = make_folder(
        &temp.path().join("first-session"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let report = CentralMailConsumer::new(&folder_first, client.clone())
        .with_clock(fixed_clock())
        .consume()
        .expect("consume first-detected");
    assert_eq!(report.mode, TagMatchMode::FirstDetected);
    assert!(report.backfill);
    assert_eq!(report.accepted_tags, vec!["SA3#130".to_owned()]);
    assert_eq!(report.new_messages, 1);
    assert_eq!(report.examined, 1);
    assert_eq!(report.skipped, 0);
    assert_eq!(
        session_email_ids(&folder_first),
        vec!["first-ok@test.invalid".to_owned()]
    );
    assert!(report.cursor_state.cursors.contains_key("SA3#130"));
    assert_eq!(
        report.cursor_state.cursors.get("SA3#130").copied(),
        Some(first_ok.occurrence_seq)
    );
    let queries = client.occurrence_queries();
    assert!(!queries.is_empty());
    assert!(queries.iter().all(|query| query.first_only));
    assert!(queries.iter().all(|query| query.tag == "SA3#130"));
    assert_eq!(client.raw_fetches(), vec![first_ok.seq]);

    // Every detected tag is still indexed in the session email inference.
    let conn = folder_first.open_db_read_only().expect("db");
    let inference: String = conn
        .query_row(
            "SELECT inference FROM email WHERE message_id = 'first-ok@test.invalid'",
            [],
            |row| row.get(0),
        )
        .expect("inference");
    let inference: Value = serde_json::from_str(&inference).expect("inference json");
    assert_eq!(inference["meeting_tags"], json!(["SA3#130", "SA2#5"]));

    // AnyDetected: any detected accepted tag matches, and the later-tag
    // message is backfilled into a new session.
    let folder_any = make_folder(
        &temp.path().join("any-session"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let any_client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let any_report = CentralMailConsumer::new(&folder_any, any_client.clone())
        .with_clock(fixed_clock())
        .with_tag_match_mode(TagMatchMode::AnyDetected)
        .consume()
        .expect("consume any-detected");
    assert_eq!(any_report.mode, TagMatchMode::AnyDetected);
    assert!(any_report.backfill);
    assert_eq!(any_report.new_messages, 2);
    let ids = session_email_ids(&folder_any);
    assert!(ids.contains(&"first-ok@test.invalid".to_owned()));
    assert!(ids.contains(&"later-ok@test.invalid".to_owned()));
    assert!(!ids.contains(&"untagged@test.invalid".to_owned()));
    assert!(!ids.contains(&"foreign@test.invalid".to_owned()));
    assert_eq!(ids.len(), 2);
    assert_eq!(
        any_report.cursor_state.cursors.get("SA3#130").copied(),
        Some(later_ok.occurrence_seq)
    );
    let any_queries = any_client.occurrence_queries();
    assert!(any_queries.iter().all(|query| !query.first_only));

    // The central store is untouched by both sessions.
    assert_eq!(central.storage_report().expect("report").messages, 4);
    assert_eq!(central.storage_report().expect("report").occurrences, 4);
    assert_eq!(central.storage_report().expect("report").sources, 1);

    // Mode switch resets cursors and backfills from 0 without rescanning
    // central sources. `first-session` already has the first-tag message; the
    // any-tag message is now imported once.
    let switched_client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let switched = CentralMailConsumer::new(&folder_first, switched_client)
        .with_clock(fixed_clock())
        .with_tag_match_mode(TagMatchMode::AnyDetected)
        .consume()
        .expect("consume switched mode");
    assert_eq!(switched.mode, TagMatchMode::AnyDetected);
    assert!(switched.backfill);
    assert!(switched
        .reset_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("changed")));
    assert_eq!(switched.new_messages, 1);
    assert_eq!(switched.messages_skipped, 1);
    assert_eq!(session_email_count(&folder_first), 2);
    assert_eq!(switched.cursor_state.mode, TagMatchMode::AnyDetected);
    assert_eq!(central.storage_report().expect("report").occurrences, 4);
}

// ---------------------------------------------------------------------------
// Historical backfill, incremental cursors, dedup, artifacts and central
// non-mutation
// ---------------------------------------------------------------------------

#[test]
fn historical_backfill_occurrence_dedup_portable_artifacts_and_incremental() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("source root");
    let central = open_central(temp.path());
    add_central_source(&central, "source-a", MailSourceKind::Mbox, true);
    add_central_source(&central, "source-b", MailSourceKind::Eml, true);
    add_central_source(&central, "source-disabled", MailSourceKind::Mbox, false);

    let root_raw = raw_mail(
        Some("root@test.invalid"),
        "[SA3#130] [S3-269001] Draft on synthetic API",
        "Body mentions S3-269002 and synthetic keywords.",
        &[],
    );
    let root = insert_central_raw(
        &central,
        "source-a",
        "alpha.mbox",
        "alpha.mbox@0",
        root_raw.clone(),
    );
    let reply = insert_central_message(
        &central,
        "source-a",
        "alpha.mbox",
        "alpha.mbox@1",
        Some("reply@test.invalid"),
        "[SA3#130] Re: [S3-269001] Draft on synthetic API",
        "Reply body mentions S3-269002 too.",
        &[
            ("References", "<root@test.invalid>"),
            ("In-Reply-To", "<root@test.invalid>"),
        ],
    );
    // Duplicate occurrence of the same raw MIME in another enabled source.
    let duplicate = insert_central_raw(&central, "source-b", "single.eml", "single.eml", root_raw);
    assert_eq!(duplicate.seq, root.seq);
    assert!(duplicate.occurrence_seq > reply.occurrence_seq);
    // Matching tag but disabled source: must never enter an all-sources session.
    let disabled = insert_central_message(
        &central,
        "source-disabled",
        "disabled.mbox",
        "disabled.mbox@0",
        Some("disabled@test.invalid"),
        "[SA3#130] Disabled source message",
        "Disabled body.",
        &[],
    );
    // Untagged mail never matches an accepted tag.
    insert_central_message(
        &central,
        "source-a",
        "alpha.mbox",
        "alpha.mbox@2",
        Some("untagged@test.invalid"),
        "Untagged synthetic lunch",
        "No tag.",
        &[],
    );

    let central_messages_before = central
        .list_messages(&glue_meetings::mail::store::MessageQuery::new().limit(1000))
        .expect("central messages before");
    let central_report_before = central.storage_report().expect("central storage before");
    let central_sources_before = list_sources(&central).expect("central sources before");
    let central_verification_before = central.verify_blobs().expect("central blobs before");
    assert!(central_verification_before.is_healthy());

    let folder = make_folder(
        &temp.path().join("session"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let report = CentralMailConsumer::new(&folder, client.clone())
        .with_clock(fixed_clock())
        .consume()
        .expect("backfill session");
    assert_eq!(report.mode, TagMatchMode::FirstDetected);
    assert!(report.backfill);
    assert!(report.reset_reason.is_some());
    assert_eq!(report.selected_sources, vec!["source-a", "source-b"]);
    assert!(!report.explicit_selection);
    assert_eq!(report.accepted_tags, vec!["SA3#130".to_owned()]);
    assert_eq!(report.new_messages, 2);
    // Occurrences: root (a), reply (a), delayed duplicate root (b), disabled.
    assert_eq!(report.examined, 4);
    assert_eq!(report.occurrences_processed, 2);
    assert_eq!(report.occurrences_skipped_source, 1);
    assert_eq!(report.occurrences_deduplicated, 1);
    assert_eq!(report.messages_fetched, 2);
    assert_eq!(report.messages_skipped, 0);
    assert_eq!(report.skipped, 2);
    assert_eq!(report.mentions, 4);
    assert_eq!(report.threads_created, 1);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(report.started_at, FIXED_NOW);
    assert_eq!(report.finished_at, FIXED_NOW);
    assert!(report.provisional.contains(&"S3-269001".to_owned()));
    assert!(report.provisional.contains(&"S3-269002".to_owned()));
    assert_eq!(
        report.cursor_state.cursors.get("SA3#130").copied(),
        Some(disabled.occurrence_seq)
    );
    assert_eq!(report.cursor_state.last_run_at.as_deref(), Some(FIXED_NOW));

    // Report is serde-friendly.
    let encoded = serde_json::to_string(&report).expect("serialize report");
    let decoded: CentralMailConsumeReport =
        serde_json::from_str(&encoded).expect("deserialize report");
    assert_eq!(decoded, report);

    // Cursor state persisted in `meeting_meta`.
    let stored_state = session_meta(&folder, CENTRAL_MAIL_STATE_KEY).expect("stored state");
    let cursor_state: CentralMailCursorState =
        serde_json::from_str(&stored_state).expect("cursor state json");
    assert_eq!(cursor_state, report.cursor_state);
    assert_eq!(cursor_state.version, CENTRAL_MAIL_STATE_VERSION);
    assert_eq!(cursor_state.mode, TagMatchMode::FirstDetected);
    assert!(!cursor_state.fingerprint.is_empty());
    assert_eq!(
        cursor_state.fingerprint,
        central_mail_fingerprint(TagMatchMode::FirstDetected, &[])
    );

    // Session rows, mentions, threads, FTS and provisional TDocs.
    assert_eq!(
        session_email_ids(&folder),
        vec![
            "root@test.invalid".to_owned(),
            "reply@test.invalid".to_owned()
        ]
    );
    let conn = folder.open_db_read_only().expect("session db");
    let (thread_id, body_hash, raw_hash, ingested_at, inference): (
        i64,
        String,
        String,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT thread_id, body_blob_hash, raw_blob_hash, ingested_at, inference \
             FROM email WHERE message_id = 'root@test.invalid'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("root email");
    assert_eq!(ingested_at, FIXED_NOW);
    let root_message = central
        .get_message_by_seq(root.seq)
        .expect("msg")
        .expect("row");
    let root_parsed = central
        .blobs()
        .read(&root_message.body_sha256.clone().expect("body hash"))
        .expect("central body");
    assert_eq!(
        body_hash,
        root_message.body_sha256.clone().expect("body hash")
    );
    assert_eq!(raw_hash, root_message.raw_sha256);
    let reply_thread: i64 = conn
        .query_row(
            "SELECT thread_id FROM email WHERE message_id = 'reply@test.invalid'",
            [],
            |row| row.get(0),
        )
        .expect("reply thread");
    assert_eq!(reply_thread, thread_id);
    let mention_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM email_mention", [], |row| row.get(0))
        .expect("mention count");
    assert_eq!(mention_count, 4);
    let mention_scopes: Vec<(String, String, f64)> = conn
        .prepare("SELECT tdoc_number, scope, confidence FROM email_mention ORDER BY rowid")
        .expect("prepare mentions")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query mentions")
        .collect::<rusqlite::Result<_>>()
        .expect("collect mentions");
    assert!(mention_scopes
        .iter()
        .any(|(tdoc, scope, confidence)| tdoc == "S3-269001"
            && scope == "subject"
            && (*confidence - 0.9).abs() < f64::EPSILON));
    assert!(mention_scopes
        .iter()
        .any(|(tdoc, scope, confidence)| tdoc == "S3-269002"
            && scope == "body"
            && (*confidence - 0.5).abs() < f64::EPSILON));
    let provisional_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tdoc WHERE tdoc_number IN ('S3-269001', 'S3-269002') \
             AND is_provisional = 1 AND state_source = 'email'",
            [],
            |row| row.get(0),
        )
        .expect("provisional count");
    assert_eq!(provisional_count, 2);
    let fts_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_fts WHERE email_fts MATCH 'keywords'",
            [],
            |row| row.get(0),
        )
        .expect("fts query");
    assert_eq!(fts_hits, 1);
    let inference: Value = serde_json::from_str(&inference).expect("inference");
    assert_eq!(inference["meeting_tags"], json!(["SA3#130"]));
    // Body/raw portable copies live in the session blob cache and match the
    // central content hashes.
    let session_blobs = BlobStore::new(folder.blobs_dir());
    let session_raw = session_blobs
        .read_bytes(&raw_hash)
        .expect("session raw blob");
    let session_body = session_blobs
        .read_bytes(&body_hash)
        .expect("session body blob");
    assert_eq!(sha256_hex(&session_raw), root_message.raw_sha256);
    assert_eq!(session_body, root_parsed);
    let inference_tags = inference["meeting_tags"].as_array().expect("tags array");
    assert!(inference_tags.iter().any(|tag| tag == "SA3#130"));

    // Central data is untouched.
    assert_eq!(
        central.storage_report().expect("central report after"),
        central_report_before
    );
    assert_eq!(
        central
            .list_messages(&glue_meetings::mail::store::MessageQuery::new().limit(1000))
            .expect("central messages after"),
        central_messages_before
    );
    assert_eq!(
        list_sources(&central).expect("central sources after"),
        central_sources_before
    );
    assert!(central
        .verify_blobs()
        .expect("central verify after")
        .is_healthy());

    // Incremental after cursor: only new occurrences are pulled.
    let new_message = insert_central_message(
        &central,
        "source-a",
        "alpha.mbox",
        "alpha.mbox@3",
        Some("new@test.invalid"),
        "[SA3#130] Incremental follow-up",
        "Incremental body.",
        &[],
    );
    let incremental_client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let incremental = CentralMailConsumer::new(&folder, incremental_client.clone())
        .with_clock(fixed_clock())
        .consume()
        .expect("incremental consume");
    assert!(!incremental.backfill);
    assert!(incremental.reset_reason.is_none());
    assert_eq!(incremental.new_messages, 1);
    assert_eq!(incremental.examined, 1);
    assert_eq!(incremental.occurrences_processed, 1);
    assert_eq!(
        incremental.cursor_state.cursors.get("SA3#130").copied(),
        Some(new_message.occurrence_seq)
    );
    assert!(incremental_client
        .occurrence_queries()
        .iter()
        .all(|query| query.after == disabled.occurrence_seq));
    assert_eq!(session_email_count(&folder), 3);

    // New duplicate occurrence of an already ingested central message in a
    // later run: MailIngestor dedups by Message-ID.
    let duplicate_new = insert_central_raw(
        &central,
        "source-b",
        "copy.eml",
        "copy.eml",
        raw_mail(
            Some("new@test.invalid"),
            "[SA3#130] Incremental follow-up",
            "Incremental body.",
            &[],
        ),
    );
    assert_eq!(duplicate_new.seq, new_message.seq);
    let duplicate_client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let duplicate_report = CentralMailConsumer::new(&folder, duplicate_client)
        .with_clock(fixed_clock())
        .consume()
        .expect("duplicate occurrence consume");
    assert_eq!(duplicate_report.new_messages, 0);
    assert_eq!(duplicate_report.messages_fetched, 1);
    assert_eq!(duplicate_report.messages_skipped, 1);
    assert_eq!(duplicate_report.skipped, 1);
    assert_eq!(session_email_count(&folder), 3);
}

// ---------------------------------------------------------------------------
// Source selection: explicit, unknown/disabled errors, empty enabled set and
// mode/selection backfill
// ---------------------------------------------------------------------------

#[test]
fn source_selection_explicit_errors_and_enabled_set_changes() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("source root");
    let central = open_central(temp.path());
    add_central_source(&central, "source-a", MailSourceKind::Mbox, true);
    add_central_source(&central, "source-b", MailSourceKind::Eml, true);
    add_central_source(&central, "source-c", MailSourceKind::Mbox, false);

    insert_central_message(
        &central,
        "source-a",
        "a.mbox",
        "a.mbox@0",
        Some("a@test.invalid"),
        "[SA3#130] Source A",
        "A body.",
        &[],
    );
    insert_central_message(
        &central,
        "source-b",
        "b.eml",
        "b.eml",
        Some("b@test.invalid"),
        "[SA3#130] Source B",
        "B body.",
        &[],
    );
    insert_central_message(
        &central,
        "source-c",
        "c.mbox",
        "c.mbox@0",
        Some("c@test.invalid"),
        "[SA3#130] Source C disabled",
        "C body.",
        &[],
    );
    let central_before = central.storage_report().expect("central before");

    // Explicit selection only consumes the named enabled source.
    let explicit = make_folder(
        &temp.path().join("explicit"),
        &["SA3#130"],
        &["source-a"],
        &source_root,
    );
    let client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let report = CentralMailConsumer::new(&explicit, client.clone())
        .with_clock(fixed_clock())
        .consume()
        .expect("explicit selection");
    assert!(report.explicit_selection);
    assert_eq!(report.selected_sources, vec!["source-a"]);
    assert_eq!(report.new_messages, 1);
    assert_eq!(
        session_email_ids(&explicit),
        vec!["a@test.invalid".to_owned()]
    );
    let fingerprint_a = report.cursor_state.fingerprint.clone();
    assert_eq!(
        fingerprint_a,
        central_mail_fingerprint(TagMatchMode::FirstDetected, &["source-a".to_owned()])
    );
    assert_eq!(
        central
            .list_source_files("source-a")
            .expect("central source files"),
        Vec::<glue_meetings::mail::store::SourceFileState>::new()
    );

    // Changing explicit selection resets cursors and backfills without
    // rescanning central sources.
    let explicit2 = make_folder(
        &temp.path().join("explicit-two"),
        &["SA3#130"],
        &["source-a", "source-b"],
        &source_root,
    );
    let client2 = Arc::new(StoreClient::new(Arc::clone(&central)));
    let report2 = CentralMailConsumer::new(&explicit2, client2)
        .with_clock(fixed_clock())
        .consume()
        .expect("explicit two sources");
    assert_eq!(report2.selected_sources, vec!["source-a", "source-b"]);
    assert_eq!(report2.new_messages, 2);
    assert_ne!(
        report2.cursor_state.fingerprint,
        central_mail_fingerprint(TagMatchMode::FirstDetected, &["source-a".to_owned()])
    );
    assert_eq!(
        report2.cursor_state.fingerprint,
        central_mail_fingerprint(
            TagMatchMode::FirstDetected,
            &["source-b".to_owned(), "source-a".to_owned()]
        )
    );

    // Same session: changing selection backfills from 0; the existing message
    // is skipped by Message-ID and the new source's historical mail imports.
    let explicit_change = make_folder(
        &temp.path().join("explicit-change"),
        &["SA3#130"],
        &["source-a"],
        &source_root,
    );
    let first_change_report = CentralMailConsumer::new(
        &explicit_change,
        Arc::new(StoreClient::new(Arc::clone(&central))),
    )
    .with_clock(fixed_clock())
    .consume()
    .expect("initial explicit consume");
    assert_eq!(first_change_report.new_messages, 1);
    // Rewrite mail_sources on disk in the portable meeting.json.
    let updated = session_config(&["SA3#130"], &["source-a", "source-b"], &source_root);
    fs::write(
        explicit_change.config_path(),
        serde_json::to_string_pretty(&updated).expect("config json"),
    )
    .expect("rewrite meeting.json");
    let mut reopened = explicit_change;
    reopened.reload().expect("reload config");
    let selection_client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let changed = CentralMailConsumer::new(&reopened, selection_client)
        .with_clock(fixed_clock())
        .consume()
        .expect("selection change backfill");
    assert!(changed.backfill);
    assert!(changed
        .reset_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("changed")));
    assert_eq!(changed.new_messages, 1);
    assert_eq!(changed.messages_skipped, 1);
    assert_eq!(
        session_email_ids(&reopened),
        vec!["a@test.invalid".to_owned(), "b@test.invalid".to_owned()]
    );
    // Central source cursors were never touched (no mailbox rescan).
    for name in ["source-a", "source-b", "source-c"] {
        assert!(
            central
                .list_source_files(name)
                .expect("source files")
                .is_empty(),
            "central source cursor changed for {name}"
        );
    }
    assert_eq!(
        central.storage_report().expect("central after"),
        central_before
    );

    // Explicit unknown and disabled selections fail with typed errors before
    // touching session state.
    let unknown_folder = make_folder(
        &temp.path().join("unknown"),
        &["SA3#130"],
        &["missing-source"],
        &source_root,
    );
    let error = CentralMailConsumer::new(
        &unknown_folder,
        Arc::new(StoreClient::new(Arc::clone(&central))),
    )
    .with_clock(fixed_clock())
    .consume()
    .expect_err("unknown source must fail");
    assert!(
        matches!(error, CentralMailConsumerError::UnknownSource { ref name } if name == "missing-source"),
        "{error}"
    );
    assert_eq!(session_email_count(&unknown_folder), 0);
    assert!(session_meta(&unknown_folder, CENTRAL_MAIL_STATE_KEY).is_none());

    let disabled_folder = make_folder(
        &temp.path().join("disabled"),
        &["SA3#130"],
        &["source-c"],
        &source_root,
    );
    let error = CentralMailConsumer::new(
        &disabled_folder,
        Arc::new(StoreClient::new(Arc::clone(&central))),
    )
    .with_clock(fixed_clock())
    .consume()
    .expect_err("disabled source must fail");
    assert!(
        matches!(error, CentralMailConsumerError::DisabledSource { ref name } if name == "source-c"),
        "{error}"
    );
    assert_eq!(session_email_count(&disabled_folder), 0);
    assert!(session_meta(&disabled_folder, CENTRAL_MAIL_STATE_KEY).is_none());

    // Empty selection: all enabled sources; enabled set changes preserve the
    // cursor, and a newly added enabled source's new occurrences flow in.
    let all_folder = make_folder(
        &temp.path().join("all-enabled"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let all_first = CentralMailConsumer::new(
        &all_folder,
        Arc::new(StoreClient::new(Arc::clone(&central))),
    )
    .with_clock(fixed_clock())
    .consume()
    .expect("all enabled");
    assert_eq!(all_first.selected_sources, vec!["source-a", "source-b"]);
    assert_eq!(all_first.new_messages, 2);
    let cursor_before = all_first
        .cursor_state
        .cursors
        .get("SA3#130")
        .copied()
        .expect("cursor");

    // Disable source-b and add a new enabled source-d with a new occurrence.
    set_enabled(&central, "source-b", false, T2).expect("disable source-b");
    add_central_source(&central, "source-d", MailSourceKind::Mbox, true);
    let d_message = insert_central_message(
        &central,
        "source-d",
        "d.mbox",
        "d.mbox@0",
        Some("d@test.invalid"),
        "[SA3#130] New source D",
        "D body.",
        &[],
    );
    let all_second = CentralMailConsumer::new(
        &all_folder,
        Arc::new(StoreClient::new(Arc::clone(&central))),
    )
    .with_clock(fixed_clock())
    .consume()
    .expect("all enabled after change");
    assert!(!all_second.backfill);
    assert!(all_second.reset_reason.is_none());
    assert_eq!(all_second.selected_sources, vec!["source-a", "source-d"]);
    assert_eq!(all_second.new_messages, 1);
    assert_eq!(
        all_second.cursor_state.cursors.get("SA3#130").copied(),
        Some(d_message.occurrence_seq)
    );
    assert!(all_second
        .cursor_state
        .cursors
        .get("SA3#130")
        .copied()
        .is_some_and(|value| value > cursor_before));
    assert_eq!(
        session_email_ids(&all_folder),
        vec![
            "a@test.invalid".to_owned(),
            "b@test.invalid".to_owned(),
            "d@test.invalid".to_owned()
        ]
    );
}

// ---------------------------------------------------------------------------
// Cursor persistence across reopen, malformed state and crash/replay
// ---------------------------------------------------------------------------

#[test]
fn cursor_persistence_reopen_crash_replay_and_malformed_state() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("source root");
    let central = open_central(temp.path());
    add_central_source(&central, "alpha", MailSourceKind::Mbox, true);
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@0",
        Some("m1@test.invalid"),
        "[SA3#130] [S3-269001] First historical",
        "Body one mentions S3-269002.",
        &[],
    );
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@1",
        Some("m2@test.invalid"),
        "[SA3#130] Second historical",
        "Body two.",
        &[],
    );

    let root = temp.path().join("session");
    let folder = make_folder(&root, &["SA3#130"], &[], &source_root);
    let first = CentralMailConsumer::new(&folder, Arc::new(StoreClient::new(Arc::clone(&central))))
        .with_clock(fixed_clock())
        .consume()
        .expect("first consume");
    assert_eq!(first.new_messages, 2);
    assert_eq!(session_email_count(&folder), 2);

    // Reopen the portable folder: cursor state resumes with no re-ingest.
    let reopened = MeetingFolder::open(&root).expect("reopen folder");
    let resumed_client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let resumed = CentralMailConsumer::new(&reopened, resumed_client.clone())
        .with_clock(fixed_clock())
        .consume()
        .expect("resume consume");
    assert!(!resumed.backfill);
    assert_eq!(resumed.new_messages, 0);
    assert_eq!(resumed.examined, 0);
    assert_eq!(resumed.cursor_state.cursors, first.cursor_state.cursors);
    assert_eq!(session_email_count(&reopened), 2);
    // Query after cursor started from the persisted occurrence sequence.
    assert!(resumed_client
        .occurrence_queries()
        .iter()
        .all(|query| query.after == first.cursor_state.cursors["SA3#130"]));

    // Add a new occurrence after the cursor.
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@2",
        Some("m3@test.invalid"),
        "[SA3#130] Third incremental",
        "Body three.",
        &[],
    );
    let incremental =
        CentralMailConsumer::new(&reopened, Arc::new(StoreClient::new(Arc::clone(&central))))
            .with_clock(fixed_clock())
            .consume()
            .expect("incremental after reopen");
    assert_eq!(incremental.new_messages, 1);
    assert_eq!(
        session_email_ids(&reopened),
        vec![
            "m1@test.invalid".to_owned(),
            "m2@test.invalid".to_owned(),
            "m3@test.invalid".to_owned()
        ]
    );

    let emails_before = session_scalar(&reopened, "SELECT COUNT(*) FROM email");
    let mentions_before = session_scalar(&reopened, "SELECT COUNT(*) FROM email_mention");
    let fts_before = session_scalar(&reopened, "SELECT COUNT(*) FROM email_fts");
    let threads_before = session_scalar(&reopened, "SELECT COUNT(*) FROM thread");
    let tdocs_before = session_scalar(&reopened, "SELECT COUNT(*) FROM tdoc");

    // Crash before cursor persistence: delete the state after emails committed
    // and replay the entire store. Dedup keeps rows/mentions/FTS stable.
    delete_session_meta(&reopened, CENTRAL_MAIL_STATE_KEY);
    let replay =
        CentralMailConsumer::new(&reopened, Arc::new(StoreClient::new(Arc::clone(&central))))
            .with_clock(fixed_clock())
            .consume()
            .expect("replay consume");
    assert!(replay.backfill);
    assert_eq!(replay.new_messages, 0);
    assert_eq!(replay.messages_fetched, 3);
    assert_eq!(replay.messages_skipped, 3);
    assert_eq!(replay.skipped, 3);
    assert_eq!(
        session_scalar(&reopened, "SELECT COUNT(*) FROM email"),
        emails_before
    );
    assert_eq!(
        session_scalar(&reopened, "SELECT COUNT(*) FROM email_mention"),
        mentions_before
    );
    assert_eq!(
        session_scalar(&reopened, "SELECT COUNT(*) FROM email_fts"),
        fts_before
    );
    assert_eq!(
        session_scalar(&reopened, "SELECT COUNT(*) FROM thread"),
        threads_before
    );
    assert_eq!(
        session_scalar(&reopened, "SELECT COUNT(*) FROM tdoc"),
        tdocs_before
    );
    assert!(session_meta(&reopened, CENTRAL_MAIL_STATE_KEY).is_some());

    // Malformed state resets with a warning and replay remains idempotent.
    set_session_meta(&reopened, CENTRAL_MAIL_STATE_KEY, "not-valid-json");
    let malformed =
        CentralMailConsumer::new(&reopened, Arc::new(StoreClient::new(Arc::clone(&central))))
            .with_clock(fixed_clock())
            .consume()
            .expect("malformed state consume");
    assert!(malformed.backfill);
    assert!(malformed
        .warnings
        .iter()
        .any(|warning| warning.contains("malformed")));
    assert_eq!(malformed.new_messages, 0);
    assert_eq!(
        session_scalar(&reopened, "SELECT COUNT(*) FROM email"),
        emails_before
    );
    let stored: CentralMailCursorState = serde_json::from_str(
        &session_meta(&reopened, CENTRAL_MAIL_STATE_KEY).expect("repaired state"),
    )
    .expect("valid repaired state");
    assert_eq!(stored.version, CENTRAL_MAIL_STATE_VERSION);
}

// ---------------------------------------------------------------------------
// Recovered parse and per-occurrence fetch failure cursor safety
// ---------------------------------------------------------------------------

#[test]
fn malformed_recovered_message_and_fetch_failure_preserve_cursor() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("source root");
    let central = open_central(temp.path());
    add_central_source(&central, "alpha", MailSourceKind::Mbox, true);

    let recovered_raw = "From: Bob <bob@test.invalid>\n\
        BadHeaderWithoutColon\n\
        Subject: [SA3#130] Recovered message\n\
        Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
        Message-ID: <recovered@test.invalid>\n\
        \n\
        Recovered body text.\n"
        .to_owned()
        .into_bytes();
    let recovered = insert_central_raw(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@0",
        recovered_raw,
    );
    let stored = central
        .get_message_by_seq(recovered.seq)
        .expect("get recovered")
        .expect("recovered row");
    assert_eq!(stored.parse_status, "recovered");

    let folder = make_folder(
        &temp.path().join("session"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let recovered_report =
        CentralMailConsumer::new(&folder, Arc::new(StoreClient::new(Arc::clone(&central))))
            .with_clock(fixed_clock())
            .consume()
            .expect("recovered consume");
    assert_eq!(recovered_report.new_messages, 1);
    assert!(recovered_report.errors.is_empty());
    assert_eq!(
        session_email_ids(&folder),
        vec!["recovered@test.invalid".to_owned()]
    );
    assert_eq!(
        recovered_report
            .cursor_state
            .cursors
            .get("SA3#130")
            .copied(),
        Some(recovered.occurrence_seq)
    );

    // One good message followed by one whose raw fetch fails: the good message
    // is ingested and the cursor stops before the failing occurrence.
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@1",
        Some("good@test.invalid"),
        "[SA3#130] Good before failure",
        "Good body.",
        &[],
    );
    let failing = insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@2",
        Some("failing@test.invalid"),
        "[SA3#130] Failing raw fetch",
        "Failing body.",
        &[],
    );
    let client = Arc::new(StoreClient::new(Arc::clone(&central)));
    client.fail_raw(failing.seq);
    let partial = CentralMailConsumer::new(&folder, client.clone())
        .with_clock(fixed_clock())
        .consume()
        .expect("partial consume");
    assert_eq!(partial.new_messages, 1);
    assert_eq!(partial.occurrences_processed, 1);
    assert_eq!(partial.errors.len(), 1, "{:?}", partial.errors);
    assert!(partial.errors[0].contains("failed to fetch raw MIME"));
    // Cursor advanced to the last successful occurrence (good), not past the
    // failing one.
    let good_occurrence_seq = partial
        .cursor_state
        .cursors
        .get("SA3#130")
        .copied()
        .expect("cursor");
    assert!(good_occurrence_seq < failing.occurrence_seq);
    assert_eq!(
        session_email_ids(&folder),
        vec![
            "recovered@test.invalid".to_owned(),
            "good@test.invalid".to_owned()
        ]
    );

    // Clearing the failure resumes exactly at the failed occurrence.
    client.clear_fail_raw(failing.seq);
    let resumed = CentralMailConsumer::new(&folder, client)
        .with_clock(fixed_clock())
        .consume()
        .expect("resumed consume");
    assert_eq!(resumed.new_messages, 1);
    assert_eq!(resumed.examined, 1);
    assert_eq!(
        resumed.cursor_state.cursors.get("SA3#130").copied(),
        Some(failing.occurrence_seq)
    );
    assert_eq!(session_email_count(&folder), 3);
}

// ---------------------------------------------------------------------------
// SessionRuntime wiring and sync cycle integration
// ---------------------------------------------------------------------------

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-16T12:00:00Z")
        .expect("timestamp")
        .with_timezone(&Utc)
}

#[test]
fn runtime_sync_cycle_and_operation_use_central_client() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("Inbox/Drafts")).expect("source root");
    let central = open_central(temp.path());
    add_central_source(&central, "alpha", MailSourceKind::Mbox, true);
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@0",
        Some("runtime-1@test.invalid"),
        "[SA3#130] Runtime central message",
        "Runtime body.",
        &[],
    );

    let folder = make_folder(
        &temp.path().join("runtime-session"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let client = Arc::new(StoreClient::new(Arc::clone(&central)));
    let runtime = SessionRuntime::from_folder(folder)
        .expect("session runtime")
        .with_now(fixed_now())
        .with_central_mail_client(client.clone());
    assert!(runtime.central_mail_client().is_some());

    let cycle = runtime.sync_cycle().expect("sync cycle");
    assert_eq!(cycle.outcome.status, "ok", "{:?}", cycle.outcome.errors);
    assert!(
        cycle.outcome.errors.is_empty(),
        "{:?}",
        cycle.outcome.errors
    );
    assert!(cycle.outcome.mail.is_none());
    let central_report = cycle
        .outcome
        .central_mail
        .as_ref()
        .expect("central mail report in cycle");
    assert_eq!(central_report.new_messages, 1);
    assert_eq!(central_report.started_at, FIXED_NOW);
    assert_eq!(central_report.finished_at, FIXED_NOW);
    assert_eq!(
        session_email_ids(runtime.folder()),
        vec!["runtime-1@test.invalid".to_owned()]
    );
    let cycle_op = runtime
        .operation(cycle.operation_id)
        .expect("operation")
        .expect("operation row");
    assert_eq!(cycle_op.kind, OP_SYNC);
    assert_eq!(cycle_op.status, OperationStatus::Succeeded);
    let cycle_summary: Value =
        serde_json::from_str(cycle_op.result.as_deref().expect("summary")).expect("json");
    assert_eq!(cycle_summary["central_mail"]["new_messages"], 1);

    // Explicit ingest operation uses the central consumer and records a
    // portable operation/event with no central mailbox paths.
    insert_central_message(
        &central,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@1",
        Some("runtime-2@test.invalid"),
        "[SA3#130] Runtime second message",
        "Second body.",
        &[],
    );
    let operation = runtime
        .ingest_central_mail()
        .expect("central ingest operation");
    assert_eq!(operation.outcome.new_messages, 1);
    let row = runtime
        .operation(operation.operation_id)
        .expect("operation")
        .expect("operation row");
    assert_eq!(row.kind, OP_CENTRAL_MAIL_INGEST);
    assert_eq!(row.status, OperationStatus::Succeeded);
    let events = runtime
        .events_for_operation(operation.operation_id, 10)
        .expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, OP_CENTRAL_MAIL_INGEST);
    let repeat = runtime
        .ingest_central_mail()
        .expect("repeat central ingest");
    assert_eq!(repeat.outcome.new_messages, 0);
    assert_eq!(session_email_count(runtime.folder()), 2);

    // Without a central client the runtime keeps legacy local behavior and
    // returns a typed configuration error for explicit central ingest.
    let local_folder = make_folder(
        &temp.path().join("local-session"),
        &["SA3#130"],
        &[],
        &source_root,
    );
    let local_runtime = SessionRuntime::from_folder(local_folder)
        .expect("local session runtime")
        .with_now(fixed_now());
    assert!(local_runtime.central_mail_client().is_none());
    let error = local_runtime
        .ingest_central_mail()
        .expect_err("missing central client must error");
    assert!(
        matches!(
            error,
            glue_meetings::runtime::MeetingOpsError::InvalidConfig(_)
        ),
        "{error}"
    );
    let local_cycle = local_runtime.sync_cycle().expect("local sync cycle");
    assert!(local_cycle.outcome.central_mail.is_none());
    assert!(local_cycle.outcome.mail.is_some());
}

// ---------------------------------------------------------------------------
// Real Unix HTTP client against a fake Unix HTTP server
// ---------------------------------------------------------------------------

struct FakeUnixServer {
    socket: PathBuf,
    handle: Option<thread::JoinHandle<Vec<String>>>,
}

impl FakeUnixServer {
    fn spawn<F>(root: &Path, name: &str, requests: usize, handler: F) -> Self
    where
        F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    {
        let socket = root.join(name);
        let listener = UnixListener::bind(&socket).expect("bind fake unix socket");
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().expect("accept fake request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("set read timeout");
                let request_line = read_request_line(&mut stream);
                seen.push(request_line.clone());
                let response = handler(&request_line);
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
            seen
        });
        Self {
            socket,
            handle: Some(handle),
        }
    }

    fn join(mut self) -> Vec<String> {
        self.handle
            .take()
            .expect("server handle")
            .join()
            .expect("fake server thread")
    }
}

fn read_request_line(stream: &mut UnixStream) -> String {
    let mut data = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                data.extend_from_slice(&buffer[..read]);
                if data.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&data);
    text.lines().next().unwrap_or("").to_owned()
}

fn http_response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn chunked_response(status: &str, header: &[(&str, &str)], parts: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in header {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    for part in parts {
        bytes.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        bytes.extend_from_slice(part);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(b"0\r\n\r\n");
    bytes
}

fn sample_source() -> MailSource {
    MailSource {
        name: "alpha".to_owned(),
        kind: MailSourceKind::Mbox,
        path: "/synthetic/mail/alpha.mbox".to_owned(),
        enabled: true,
        created_at: T0.to_owned(),
        updated_at: T0.to_owned(),
        last_scan_at: None,
        last_success_at: None,
        last_error: None,
        config_revision: 1,
    }
}

fn sample_tagged_occurrence() -> TaggedOccurrence {
    let raw_sha256 = sha256_hex(b"sample raw bytes");
    let body_sha256 = sha256_hex(b"sample body");
    TaggedOccurrence {
        occurrence: MailOccurrence {
            seq: 9,
            raw_sha256: raw_sha256.clone(),
            source_name: "alpha".to_owned(),
            file_key: "alpha.mbox".to_owned(),
            message_key: Some("alpha.mbox@0".to_owned()),
            discovered_at: T1.to_owned(),
        },
        message: CentralMessage {
            seq: 7,
            raw_sha256,
            body_sha256: Some(body_sha256),
            message_id: Some("encoded@test.invalid".to_owned()),
            subject: Some("[SA3#130] Encoded".to_owned()),
            normalized_subject: Some("sa3#130 encoded".to_owned()),
            from_addr: Some("Alice <alice@test.invalid>".to_owned()),
            to_addrs: Some("Delegates <delegates@example.invalid>".to_owned()),
            cc_addrs: Some(String::new()),
            date_utc: Some("2026-10-12T09:00:00.000000Z".to_owned()),
            references: vec!["parent@test.invalid".to_owned()],
            in_reply_to: Some("parent@test.invalid".to_owned()),
            parse_status: "ok".to_owned(),
            size_bytes: 16,
            ingested_at: T1.to_owned(),
        },
    }
}

#[test]
fn unix_client_occurrences_raw_body_chunked_and_errors() {
    let temp = tempdir().expect("tempdir");
    let tagged = sample_tagged_occurrence();
    let page_json = serde_json::to_vec(&json!({
        "occurrences": [tagged],
        "count": 1,
        "limit": 10,
        "after": 5,
        "next_after": 9,
        "has_more": false,
    }))
    .expect("page json");
    let sources_json = serde_json::to_vec(&json!({
        "sources": [sample_source()],
        "count": 1,
        "config_revision": null,
        "reloaded_at": null,
    }))
    .expect("sources json");
    let raw_bytes = b"raw mime bytes for message 7".to_vec();
    let body_bytes = b"decoded plain text body".to_vec();
    let raw_for_server = raw_bytes.clone();
    let body_for_server = body_bytes.clone();
    let response_for = move |request_line: &str| -> Vec<u8> {
        if request_line.starts_with("GET /internal/v1/meetings/mail/sources ") {
            http_response(
                "200 OK",
                &[("Content-Type", "application/json")],
                &sources_json,
            )
        } else if request_line
            .starts_with("GET /internal/v1/meetings/mail/occurrences?tag=SA3%23130")
        {
            chunked_response(
                "200 OK",
                &[("Content-Type", "application/json")],
                &[
                    &page_json[..page_json.len() / 2],
                    &page_json[page_json.len() / 2..],
                ],
            )
        } else if request_line == "GET /internal/v1/meetings/mail/messages/7/raw HTTP/1.1" {
            http_response(
                "200 OK",
                &[("Content-Type", "message/rfc822")],
                &raw_for_server,
            )
        } else if request_line == "GET /internal/v1/meetings/mail/messages/7/body HTTP/1.1" {
            chunked_response(
                "200 OK",
                &[("Content-Type", "text/plain; charset=utf-8")],
                &[&body_for_server[..7], &body_for_server[7..]],
            )
        } else if request_line == "GET /internal/v1/meetings/mail/messages/8/raw HTTP/1.1" {
            http_response(
                "404 Not Found",
                &[("Content-Type", "application/json")],
                br#"{"error":"not_found","message":"mail message not found"}"#,
            )
        } else {
            http_response(
                "400 Bad Request",
                &[("Content-Type", "application/json")],
                br#"{"error":"invalid_query","message":"bad request"}"#,
            )
        }
    };
    let server = FakeUnixServer::spawn(temp.path(), "mail.sock", 6, response_for);
    let client = UnixCentralMailClient::new(&server.socket);

    let sources = client.list_sources().expect("list sources");
    assert_eq!(sources, vec![sample_source()]);

    let query = CentralOccurrenceQuery {
        tag: "SA3#130".to_owned(),
        after: 5,
        limit: 10,
        first_only: true,
        source: Some("alpha".to_owned()),
    };
    let page = client.list_occurrences(&query).expect("list occurrences");
    assert_eq!(page.occurrences, vec![tagged.clone()]);
    assert_eq!(page.count, 1);
    assert_eq!(page.limit, 10);
    assert_eq!(page.after, 5);
    assert_eq!(page.next_after, 9);
    assert!(!page.has_more);

    assert_eq!(client.fetch_raw(7).expect("raw"), raw_bytes);
    assert_eq!(client.fetch_body(7).expect("body"), body_bytes);
    let not_found = client.fetch_raw(8).expect_err("404");
    assert!(
        matches!(
            not_found,
            CentralMailClientError::Http {
                status: 404,
                ref code,
                ..
            } if code == "not_found"
        ),
        "{not_found}"
    );
    let bad_request = client
        .list_occurrences(&CentralOccurrenceQuery {
            tag: String::new(),
            after: 0,
            limit: 1,
            first_only: false,
            source: None,
        })
        .expect_err("400");
    assert!(
        matches!(
            bad_request,
            CentralMailClientError::Http {
                status: 400,
                ref code,
                ..
            } if code == "invalid_query"
        ),
        "{bad_request}"
    );

    let seen = server.join();
    assert_eq!(seen.len(), 6);
    assert_eq!(seen[0], "GET /internal/v1/meetings/mail/sources HTTP/1.1");
    assert!(seen[1].starts_with(
        "GET /internal/v1/meetings/mail/occurrences?tag=SA3%23130&after=5&limit=10&first_only=true&source=alpha HTTP/1.1"
    ));
    assert_eq!(
        seen[2],
        "GET /internal/v1/meetings/mail/messages/7/raw HTTP/1.1"
    );
    assert_eq!(
        seen[3],
        "GET /internal/v1/meetings/mail/messages/7/body HTTP/1.1"
    );

    // Connection failure is a typed error, never network access.
    let missing = UnixCentralMailClient::new(temp.path().join("missing.sock"));
    let error = missing.list_sources().expect_err("missing socket");
    assert!(
        matches!(error, CentralMailClientError::Connect(_)),
        "{error}"
    );

    // Response size bound.
    let too_large = FakeUnixServer::spawn(temp.path(), "large.sock", 1, |_| {
        http_response("200 OK", &[], b"0123456789")
    });
    let limited = UnixCentralMailClient::new(&too_large.socket).with_max_response_bytes(4);
    let error = limited.fetch_raw(7).expect_err("oversized response");
    assert!(
        matches!(error, CentralMailClientError::ResponseTooLarge { limit: 4 }),
        "{error}"
    );
    let _ = too_large.join();

    // Timeout bound.
    let slow = FakeUnixServer::spawn(temp.path(), "slow.sock", 1, |_| {
        thread::sleep(Duration::from_millis(250));
        http_response("200 OK", &[], b"late")
    });
    let timeout_client =
        UnixCentralMailClient::new(&slow.socket).with_timeout(Duration::from_millis(40));
    let error = timeout_client.list_sources().expect_err("timeout");
    assert!(matches!(error, CentralMailClientError::Timeout), "{error}");
    let _ = slow.join();

    // Invalid request parameters are rejected before connecting.
    let error = UnixCentralMailClient::new(temp.path().join("unused.sock"))
        .fetch_raw(0)
        .expect_err("invalid seq");
    assert!(
        matches!(error, CentralMailClientError::InvalidRequest(_)),
        "{error}"
    );
    let error = UnixCentralMailClient::new("")
        .list_sources()
        .expect_err("empty socket");
    assert!(
        matches!(error, CentralMailClientError::InvalidSocket),
        "{error}"
    );
}
