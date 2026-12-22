//! Session mail consumer/ingest tests (S6-19).
//!
//! All data comes from the committed synthetic fixture corpus or test-local
//! fictional messages; no network or real mail is used.

mod support;

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use glue_meetings::blobs::BlobStore;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::ingest::{
    MailIngestError, MailIngestor, PruneSummary, EML_STATE_KEY, MBOX_STATE_KEY,
    THUNDERBIRD_STATE_KEY,
};
use glue_meetings::mail::source::{
    MailParseOptions, MailScanOptions, MailSourceKind, MailSourceState, ParsedMailMessage,
    RawMailMessage,
};
use glue_meetings::policy::{SessionPolicy, TagMatchMode};
use rusqlite::Connection;
use serde_json::{json, Value};
use support::{fixture_path, sha256_hex};
use tempfile::tempdir;

const FIXED_NOW: &str = "2026-10-16T12:00:00.000000Z";

fn config_json(tags: &[&str], mail: Option<Value>) -> Value {
    let meeting_id = tags.first().copied().unwrap_or("SA3#900");
    let mut value = json!({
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
    });
    if let Some(mail) = mail {
        value["mail"] = mail;
    }
    value
}

fn make_folder(root: &Path, tags: &[&str], mail: Option<Value>) -> MeetingFolder {
    MeetingFolder::create(root, config_json(tags, mail)).expect("create synthetic folder")
}

fn ingestor_for(folder: &MeetingFolder) -> MailIngestor {
    MailIngestor::new(folder)
        .expect("build ingestor")
        .with_clock(|| FIXED_NOW.to_owned())
}

fn read_conn(folder: &MeetingFolder) -> Connection {
    folder.open_db_read_only().expect("read-only connection")
}

fn write_conn(folder: &MeetingFolder) -> Connection {
    folder
        .open_db()
        .expect("open db")
        .connect()
        .expect("writable connection")
}

fn message_raw(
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

fn parse_raw(raw: Vec<u8>) -> ParsedMailMessage {
    RawMailMessage::new(
        MailSourceKind::Mbox,
        "memory",
        "synthetic.mbox",
        Some(0),
        raw,
    )
    .into_parsed(&MailParseOptions::default())
}

fn synthetic_message(
    message_id: Option<&str>,
    subject: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> ParsedMailMessage {
    parse_raw(message_raw(message_id, subject, body, headers))
}

fn mbox_entry(id: Option<&str>, subject: &str, body: &str) -> String {
    let mut raw = String::new();
    raw.push_str("From alice@test.invalid Mon Oct 12 09:00:00 2026\n");
    raw.push_str("From: Alice Example <alice@test.invalid>\n");
    raw.push_str("To: SA3 Delegates <delegates@example.invalid>\n");
    raw.push_str(&format!("Subject: {subject}\n"));
    raw.push_str("Date: Mon, 12 Oct 2026 09:00:00 +0000\n");
    if let Some(id) = id {
        raw.push_str(&format!("Message-ID: <{id}>\n"));
    }
    raw.push_str("MIME-Version: 1.0\nContent-Type: text/plain; charset=utf-8\n\n");
    raw.push_str(body);
    raw.push('\n');
    raw
}

fn write_mbox(path: &Path, entries: &[String]) {
    let mut content = String::new();
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(entry);
    }
    fs::write(path, content).expect("write mbox");
}

fn append_mbox(path: &Path, entry: &str) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open mbox for append");
    file.write_all(b"\n").expect("write separator");
    file.write_all(entry.as_bytes()).expect("write mbox entry");
}

#[test]
fn corpus_mbox_ingest_scopes_tags_blobs_threads_mentions_fts_inference() {
    let temp = tempdir().expect("tempdir");
    let folder = make_folder(&temp.path().join("SA3-900"), &["SA3#900", "SA3#901"], None);
    let ingestor = ingestor_for(&folder);
    let mbox_path = fixture_path("mail/corpus.mbox");

    let result = ingestor
        .ingest_source(
            MailSourceKind::Mbox,
            &mbox_path,
            &MailScanOptions::default(),
        )
        .expect("ingest corpus mbox");

    assert_eq!(result.kind, Some(MailSourceKind::Mbox));
    let mbox_path_text = mbox_path.to_string_lossy().into_owned();
    assert_eq!(result.path.as_deref(), Some(mbox_path_text.as_str()));
    assert_eq!(result.examined, 13);
    assert_eq!(result.new_messages, 9);
    assert_eq!(result.skipped, 4);
    assert_eq!(result.mentions, 12);
    assert_eq!(result.threads_created, 7);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    assert_eq!(result.pruned, PruneSummary::default());

    let expected_provisional: BTreeSet<String> = [
        "S3-269001",
        "S3-269002",
        "S3-269003",
        "S3-269004",
        "S3-269006",
        "S3-269007",
        "S3-269008",
        "S3-269009",
        "S3-269010",
        "S3-269011",
        "S3-269012",
        "S3-269013",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(
        result.provisional.iter().cloned().collect::<BTreeSet<_>>(),
        expected_provisional
    );
    assert_eq!(result.provisional.len(), expected_provisional.len());

    let conn = read_conn(&folder);
    let email_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM email", [], |row| row.get(0))
        .unwrap();
    assert_eq!(email_count, 9);

    let (subject, from_addr, to_addrs, cc_addrs, date_utc, meeting_id, ingested_at): (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT subject, from_addr, to_addrs, cc_addrs, date_utc, meeting_id, ingested_at \
             FROM email WHERE message_id = 'msg-sa3-900-001@mail.example.invalid'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .expect("first corpus email");
    assert_eq!(subject, "[SA3#900][S3-269001] Draft CR on fictional API");
    assert_eq!(from_addr, "Alice Example <alice@test.invalid>");
    assert_eq!(to_addrs, "SA3 Delegates <delegates@example.invalid>");
    assert_eq!(cc_addrs, "Bob Example <bob@test.invalid>");
    assert_eq!(date_utc.as_deref(), Some("2026-10-12T09:00:00.000000Z"));
    assert_eq!(meeting_id.as_deref(), Some("SA3#900"));
    assert_eq!(ingested_at, FIXED_NOW);

    let (raw_hash, body_hash): (String, String) = conn
        .query_row(
            "SELECT raw_blob_hash, body_blob_hash FROM email \
             WHERE message_id = 'msg-sa3-900-001@mail.example.invalid'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        raw_hash,
        "f0cf6f41c438d55874e84fd9d0b8113c29213dd01cf9c2d6df5c0787b54fb947"
    );
    assert!(ingestor.blobs().has(&raw_hash).unwrap());
    assert!(ingestor.blobs().has(&body_hash).unwrap());
    let body_bytes = ingestor.blobs().read_bytes(&body_hash).expect("body blob");
    assert_eq!(sha256_hex(&body_bytes), body_hash);
    let body_text = String::from_utf8(body_bytes).expect("utf8 body");
    assert!(body_text.contains("Please review S3-269002"));
    assert!(!body_text.contains("Duplicate Message-ID"));
    let raw_bytes = ingestor.blobs().read_bytes(&raw_hash).expect("raw blob");
    assert_eq!(sha256_hex(&raw_bytes), raw_hash);
    let corpus_bytes = fs::read(&mbox_path).unwrap();
    let raw_start = corpus_bytes
        .windows(b"From: Alice".len())
        .position(|window| window == b"From: Alice")
        .expect("raw message start in fixture");
    assert_eq!(
        raw_bytes,
        corpus_bytes[raw_start..raw_start + raw_bytes.len()]
    );

    // Duplicate Message-ID copy (message 10) was skipped before parsing/storing.
    let stored_ids: BTreeSet<String> = {
        let mut statement = conn.prepare("SELECT message_id FROM email").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(stored_ids.len(), 9);
    assert!(stored_ids.contains("msg-sa3-900-011@mail.example.invalid"));
    let recovered_id = stored_ids
        .iter()
        .find(|id| id.starts_with("mirko-") && id.ends_with("@local"))
        .expect("missing Message-ID fallback row");
    assert_eq!(
        recovered_id,
        &format!(
            "mirko-{}@local",
            "65db06191e65c6bc065e32c3e30815a56f9d570a4112c5b5af103d4e4b11b29f"
        )
    );
    let (recovered_date, recovered_subject): (Option<String>, String) = conn
        .query_row(
            "SELECT date_utc, subject FROM email WHERE message_id = ?1",
            [recovered_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(recovered_date, None);
    assert!(recovered_subject.contains("S3-269012"));

    // Blob metadata rows mirror the content-addressed blob files.
    let blob_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM blob", [], |row| row.get(0))
        .unwrap();
    assert_eq!(blob_count, 18);
    let blob_hashes: Vec<String> = {
        let mut statement = conn.prepare("SELECT hash FROM blob").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    for hash in &blob_hashes {
        assert!(ingestor.blobs().has(hash).unwrap());
    }
    assert_eq!(ingestor.blobs().list_hashes().unwrap().len(), 18);

    // Mention scopes/confidences and the cross-group decoy rejection.
    let mentions: BTreeSet<(String, String, String, u8)> = {
        let mut statement = conn
            .prepare(
                "SELECT e.message_id, m.tdoc_number, m.scope, m.confidence \
                 FROM email_mention m JOIN email e ON e.id = m.email_id",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                let confidence: f64 = row.get(3)?;
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    (confidence * 10.0).round() as u8,
                ))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    let expected_mentions: BTreeSet<(String, String, String, u8)> = [
        (
            "msg-sa3-900-001@mail.example.invalid",
            "S3-269001",
            "subject",
            9,
        ),
        (
            "msg-sa3-900-001@mail.example.invalid",
            "S3-269002",
            "body",
            5,
        ),
        (
            "msg-sa3-900-002@mail.example.invalid",
            "S3-269003",
            "subject",
            9,
        ),
        (
            "msg-sa3-900-002@mail.example.invalid",
            "S3-269004",
            "body",
            5,
        ),
        (
            "msg-sa3-900-005@mail.example.invalid",
            "S3-269006",
            "subject",
            9,
        ),
        (
            "msg-sa3-900-006@mail.example.invalid",
            "S3-269007",
            "body",
            5,
        ),
        (
            "msg-sa3-900-006@mail.example.invalid",
            "S3-269008",
            "body",
            5,
        ),
        (
            "msg-sa3-900-008@mail.example.invalid",
            "S3-269009",
            "subject",
            9,
        ),
        (
            "msg-sa3-900-009@mail.example.invalid",
            "S3-269010",
            "body",
            5,
        ),
        (
            "msg-sa3-900-011@mail.example.invalid",
            "S3-269011",
            "body",
            5,
        ),
        (recovered_id.as_str(), "S3-269012", "subject", 9),
        (recovered_id.as_str(), "S3-269013", "body", 5),
    ]
    .into_iter()
    .map(|(email, tdoc, scope, conf)| (email.to_owned(), tdoc.to_owned(), scope.to_owned(), conf))
    .collect();
    assert_eq!(mentions, expected_mentions);
    let decoy_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tdoc WHERE tdoc_number LIKE 'S2-%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(decoy_count, 0);

    // All mentioned TDocs are provisional email discoveries.
    assert_eq!(
        {
            let mut statement = conn
                .prepare(
                    "SELECT tdoc_number FROM tdoc WHERE is_provisional = 1 \
                     AND is_tracked = 0 AND state_source = 'email' AND source IS NULL",
                )
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect::<BTreeSet<_>>()
        },
        expected_provisional
    );
    let raw_meta_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tdoc WHERE json_extract(raw_meta, '$.discovered_by') = 'email' \
             AND first_seen_at = ?1 AND last_seen_at = ?1",
            [FIXED_NOW],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(raw_meta_count, 12);

    // Threads: references resolve to the root thread; subject fallback/new
    // threads count matches the expected seven.
    let thread_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM thread", [], |row| row.get(0))
        .unwrap();
    assert_eq!(thread_count, 7);
    let thread_of = |message_id: &str| -> i64 {
        conn.query_row(
            "SELECT thread_id FROM email WHERE message_id = ?1",
            [message_id],
            |row| row.get(0),
        )
        .unwrap()
    };
    let root_thread = thread_of("msg-sa3-900-001@mail.example.invalid");
    assert_eq!(
        thread_of("msg-sa3-900-002@mail.example.invalid"),
        root_thread
    );
    assert_eq!(
        thread_of("msg-sa3-900-009@mail.example.invalid"),
        root_thread
    );
    let root_message_id: String = conn
        .query_row(
            "SELECT root_message_id FROM thread WHERE id = ?1",
            [root_thread],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(root_message_id, "msg-sa3-900-001@mail.example.invalid");

    // Inference JSON keeps legacy fields plus references/message_id/all tags.
    let inference_text: String = conn
        .query_row(
            "SELECT inference FROM email WHERE message_id = 'msg-sa3-900-002@mail.example.invalid'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let inference: Value = serde_json::from_str(&inference_text).expect("inference JSON");
    assert_eq!(inference["meeting_id"], "SA3#900");
    assert_eq!(inference["meeting_tags"], json!(["SA3#900", "SA3#901"]));
    assert_eq!(
        inference["references"],
        json!(["msg-sa3-900-001@mail.example.invalid"])
    );
    assert_eq!(
        inference["message_id"],
        "msg-sa3-900-002@mail.example.invalid"
    );
    assert_eq!(inference["tdocs"], json!(["S3-269003"]));

    let (agenda_item, inference_text): (Option<String>, String) = conn
        .query_row(
            "SELECT agenda_item, inference FROM email \
             WHERE message_id = 'msg-sa3-900-005@mail.example.invalid'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(agenda_item.as_deref(), Some("5.2"));
    let inference: Value = serde_json::from_str(&inference_text).unwrap();
    assert_eq!(inference["agenda_items"], json!(["5.2"]));
    assert_eq!(inference["working_rev"], json!(2));
    assert_eq!(inference["tdocs"], json!(["S3-269006"]));

    // FTS contains subject + body for every stored email, and no duplicates.
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM email_fts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(fts_count, 9);
    let review_hits: Vec<String> = {
        let mut statement = conn
            .prepare("SELECT message_id FROM email_fts WHERE email_fts MATCH 'review'")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        review_hits,
        vec!["msg-sa3-900-001@mail.example.invalid".to_owned()]
    );
    let duplicate_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_fts WHERE email_fts MATCH 'duplicate'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(duplicate_hits, 0);
    let decoy_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_fts WHERE email_fts MATCH 'decoy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(decoy_hits, 1);

    // Cursor state persisted under the legacy key with complete offset at EOF.
    let state_json: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [MBOX_STATE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    let state: MailSourceState = serde_json::from_str(&state_json).expect("state JSON");
    let MailSourceState::Mbox(state) = state else {
        panic!("expected mbox state");
    };
    let cursor = state.files.get("corpus.mbox").expect("corpus.mbox cursor");
    assert_eq!(
        cursor.last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );
    assert!(cursor.reached_eof);
}

#[test]
fn eml_tree_and_thunderbird_fixtures_ingest_and_persist_state() {
    let temp = tempdir().expect("tempdir");
    let folder = make_folder(&temp.path().join("eml"), &["SA3#900", "SA3#901"], None);
    let ingestor = ingestor_for(&folder);
    let eml_root = fixture_path("mail/eml_tree");

    let first = ingestor
        .ingest_source(MailSourceKind::Eml, &eml_root, &MailScanOptions::default())
        .expect("ingest eml tree");
    assert_eq!(first.kind, Some(MailSourceKind::Eml));
    assert_eq!(first.examined, 3);
    assert_eq!(first.new_messages, 3);
    assert_eq!(first.skipped, 0);
    assert_eq!(first.mentions, 3);
    assert_eq!(first.threads_created, 3);
    assert_eq!(
        first.provisional.iter().cloned().collect::<BTreeSet<_>>(),
        ["S3-269020", "S3-269021", "S3-269022"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );
    assert!(first.errors.is_empty(), "{:?}", first.errors);

    let conn = read_conn(&folder);
    let email_ids: BTreeSet<String> = {
        let mut statement = conn.prepare("SELECT message_id FROM email").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        email_ids,
        [
            "eml-root-001@mail.example.invalid",
            "eml-nested-001@mail.example.invalid",
            "eml-nested-deep-001@mail.example.invalid",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
    );
    let state_json: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [EML_STATE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    let state: MailSourceState = serde_json::from_str(&state_json).unwrap();
    let MailSourceState::Eml(state) = state else {
        panic!("expected EML state");
    };
    let keys: BTreeSet<String> = state.files.keys().cloned().collect();
    assert_eq!(
        keys,
        ["nested/deeper/two.eml", "nested/one.eml", "root.eml",]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );
    drop(conn);

    let second = ingestor
        .ingest_source(MailSourceKind::Eml, &eml_root, &MailScanOptions::default())
        .unwrap();
    assert_eq!(second.examined, 0);
    assert_eq!(second.new_messages, 0);
    assert_eq!(second.skipped, 3);
    assert_eq!(second.mentions, 0);
    let conn = read_conn(&folder);
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM email_fts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(fts_count, 3);
    drop(conn);

    // Thunderbird / .sbd fixture in a separate folder.
    let folder = make_folder(
        &temp.path().join("thunderbird"),
        &["SA3#900", "SA3#901"],
        None,
    );
    let ingestor = ingestor_for(&folder);
    let tb_root = fixture_path("mail/thunderbird");
    let result = ingestor
        .ingest_source(
            MailSourceKind::Thunderbird,
            &tb_root,
            &MailScanOptions::default(),
        )
        .expect("ingest thunderbird");
    assert_eq!(result.kind, Some(MailSourceKind::Thunderbird));
    assert_eq!(result.examined, 3);
    assert_eq!(result.new_messages, 3);
    assert_eq!(result.mentions, 4);
    assert_eq!(result.threads_created, 3);
    assert_eq!(
        result.provisional.iter().cloned().collect::<BTreeSet<_>>(),
        ["S3-269030", "S3-269031", "S3-269032", "S3-269033"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    let conn = read_conn(&folder);
    let email_ids: BTreeSet<String> = {
        let mut statement = conn.prepare("SELECT message_id FROM email").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        email_ids,
        [
            "tb-inbox-001@mail.example.invalid",
            "tb-sa3-001@mail.example.invalid",
            "tb-archive-001@mail.example.invalid",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
    );
    let state_json: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [THUNDERBIRD_STATE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    let state: MailSourceState = serde_json::from_str(&state_json).unwrap();
    let MailSourceState::Thunderbird(state) = state else {
        panic!("expected Thunderbird state");
    };
    assert_eq!(state.files.len(), 3);
    assert!(state.files.contains_key("Inbox"));
    assert!(state.files.contains_key("Inbox.sbd/SA3"));
    assert!(state.files.contains_key("Inbox.sbd/SA3.sbd/Archive"));
    assert!(!state.files.keys().any(|key| key.ends_with(".msf")));
}

#[test]
fn first_tag_compatibility_and_any_detected_mode() {
    let temp = tempdir().expect("tempdir");
    let folder = make_folder(&temp.path().join("first-tag"), &["SA3#900"], None);
    let ingestor = ingestor_for(&folder);
    let messages = vec![
        synthetic_message(
            Some("accepted@test.invalid"),
            "[SA3#900][SA3#901] First tag accepted",
            "Accepted body.",
            &[],
        ),
        synthetic_message(
            Some("later@test.invalid"),
            "[SA3#901][SA3#900] First tag not accepted",
            "Rejected body.",
            &[],
        ),
        synthetic_message(
            Some("untagged@test.invalid"),
            "No tag here",
            "Untagged.",
            &[],
        ),
        synthetic_message(
            Some("foreign@test.invalid"),
            "[SA3#902] Foreign meeting",
            "Foreign body.",
            &[],
        ),
    ];

    let result = ingestor
        .ingest_messages(&messages)
        .expect("ingest messages");
    assert_eq!(result.examined, 4);
    assert_eq!(result.new_messages, 1);
    assert_eq!(result.skipped, 3);
    let conn = read_conn(&folder);
    let stored: Vec<(String, String)> = {
        let mut statement = conn
            .prepare("SELECT message_id, meeting_id FROM email")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        stored,
        vec![("accepted@test.invalid".to_owned(), "SA3#900".to_owned())]
    );
    let inference_text: String = conn
        .query_row(
            "SELECT inference FROM email WHERE message_id = 'accepted@test.invalid'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let inference: Value = serde_json::from_str(&inference_text).unwrap();
    assert_eq!(inference["meeting_id"], "SA3#900");
    assert_eq!(inference["meeting_tags"], json!(["SA3#900", "SA3#901"]));
    drop(conn);

    // Same database/policy with AnyDetected accepts both later-tag messages.
    let mut any_policy = folder.policy().expect("folder policy");
    any_policy.identity.tag_match_mode = TagMatchMode::AnyDetected;
    let any_ingestor = MailIngestor::from_parts(
        folder.open_db().unwrap(),
        BlobStore::new(folder.blobs_dir()),
        any_policy,
    )
    .with_clock(|| FIXED_NOW.to_owned());
    let later_messages = vec![
        messages[1].clone(), // [SA3#901][SA3#900] accepted now
        messages[2].clone(), // untagged rejected
        messages[3].clone(), // foreign rejected
        synthetic_message(
            Some("later-second@test.invalid"),
            "[SA3#902][SA3#900] Later accepted in any mode",
            "Body.",
            &[],
        ),
    ];
    let any_result = any_ingestor
        .ingest_messages(&later_messages)
        .expect("ingest any detected");
    assert_eq!(any_result.examined, 4);
    assert_eq!(any_result.new_messages, 2);
    assert_eq!(any_result.skipped, 2);
    let conn = read_conn(&folder);
    let ids: BTreeSet<String> = {
        let mut statement = conn.prepare("SELECT message_id FROM email").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        ids,
        [
            "accepted@test.invalid",
            "later@test.invalid",
            "later-second@test.invalid",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
    );
    let (meeting_id, inference_text): (String, String) = conn
        .query_row(
            "SELECT meeting_id, inference FROM email WHERE message_id = 'later-second@test.invalid'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(meeting_id, "SA3#902");
    let inference: Value = serde_json::from_str(&inference_text).unwrap();
    assert_eq!(inference["meeting_id"], "SA3#902");
    assert_eq!(inference["meeting_tags"], json!(["SA3#902", "SA3#900"]));
    drop(conn);
    // Prune under AnyDetected keeps the message because a later detected tag
    // is accepted.
    let summary = any_ingestor.prune_foreign().expect("prune any mode");
    assert_eq!(summary.emails, 0);
}

#[test]
fn threading_references_fallback_duplicates_and_missing_id_recovery() {
    let temp = tempdir().expect("tempdir");
    let folder = make_folder(&temp.path().join("threads"), &["SA3#900"], None);
    let ingestor = ingestor_for(&folder);
    let messages = vec![
        synthetic_message(
            Some("root@test.invalid"),
            "[SA3#900] Original Topic",
            "Root body.",
            &[],
        ),
        synthetic_message(
            Some("reply@test.invalid"),
            "[SA3#900] Different Reply Subject",
            "Reply body.",
            &[("References", "<root@test.invalid>")],
        ),
        synthetic_message(
            Some("reply2@test.invalid"),
            "[SA3#900] Another Different Subject",
            "Reply via In-Reply-To.",
            &[("In-Reply-To", "<reply@test.invalid>")],
        ),
        synthetic_message(
            Some("subject-fallback@test.invalid"),
            "Re: [SA3#900] Original Topic",
            "Subject fallback.",
            &[],
        ),
        synthetic_message(
            Some("new-thread@test.invalid"),
            "[SA3#900] New Topic",
            "New thread body.",
            &[],
        ),
        // Duplicate Message-ID: skipped before subject parsing, so its TDoc is
        // never stored.
        synthetic_message(
            Some("root@test.invalid"),
            "[SA3#900][S3-269999] Duplicate attempt",
            "Duplicate body.",
            &[],
        ),
    ];

    let result = ingestor.ingest_messages(&messages).expect("ingest threads");
    assert_eq!(result.examined, 6);
    assert_eq!(result.new_messages, 5);
    assert_eq!(result.skipped, 1);
    assert_eq!(result.threads_created, 2);

    let conn = read_conn(&folder);
    let thread_rows: Vec<(i64, String, String)> = {
        let mut statement = conn
            .prepare("SELECT id, root_message_id, normalized_subject FROM thread ORDER BY id")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(thread_rows.len(), 2);
    let root_thread_id = thread_rows[0].0;
    assert_eq!(thread_rows[0].1, "root@test.invalid");
    assert_eq!(thread_rows[0].2, "[sa3#900] original topic");
    assert_eq!(thread_rows[1].1, "new-thread@test.invalid");
    assert_eq!(thread_rows[1].2, "[sa3#900] new topic");

    let thread_of = |message_id: &str| -> i64 {
        conn.query_row(
            "SELECT thread_id FROM email WHERE message_id = ?1",
            [message_id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(thread_of("reply@test.invalid"), root_thread_id);
    assert_eq!(thread_of("reply2@test.invalid"), root_thread_id);
    assert_eq!(thread_of("subject-fallback@test.invalid"), root_thread_id);
    assert_eq!(thread_of("new-thread@test.invalid"), thread_rows[1].0);
    let duplicate_tdoc: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tdoc WHERE tdoc_number = 'S3-269999'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(duplicate_tdoc, 0);
    let root_body_hash: String = conn
        .query_row(
            "SELECT body_blob_hash FROM email WHERE message_id = 'root@test.invalid'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let root_body = ingestor.blobs().read_bytes(&root_body_hash).unwrap();
    assert_eq!(String::from_utf8(root_body).unwrap(), "Root body.");
    drop(conn);

    // Missing Message-ID and Date recover via the legacy fallback id.
    let malformed_raw = b"From: Broken <broken@test.invalid>\n\
Subject: [SA3#900] Malformed recovery\n\
Date: not-a-date\n\
MIME-Version: 1.0\n\
Content-Type: text/plain; charset=utf-8\n\
\n\
Malformed body mentions S3-269998.\n"
        .to_vec();
    let malformed = parse_raw(malformed_raw);
    assert!(malformed.is_recovered());
    let effective_id = malformed.effective_message_id();
    let recovered = ingestor
        .ingest_message(&malformed)
        .expect("ingest malformed message");
    assert_eq!(recovered.examined, 1);
    assert_eq!(recovered.new_messages, 1);
    assert_eq!(recovered.skipped, 0);
    assert_eq!(recovered.mentions, 1);
    assert_eq!(recovered.threads_created, 1);
    assert_eq!(recovered.provisional, vec!["S3-269998".to_owned()]);

    let conn = read_conn(&folder);
    let (stored_id, date_utc): (String, Option<String>) = conn
        .query_row(
            "SELECT message_id, date_utc FROM email WHERE message_id = ?1",
            [effective_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("recovered email row");
    assert_eq!(stored_id, effective_id);
    assert_eq!(date_utc, None);
    let mention_scope: String = conn
        .query_row(
            "SELECT m.scope FROM email_mention m JOIN email e ON e.id = m.email_id \
             WHERE e.message_id = ?1 AND m.tdoc_number = 'S3-269998'",
            [effective_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mention_scope, "body");
}

#[test]
fn mentions_respect_policy_widths_scopes_and_provisional_rules() {
    let temp = tempdir().expect("tempdir");
    let folder = make_folder(&temp.path().join("mentions"), &["SA3#900"], None);
    {
        let conn = write_conn(&folder);
        conn.execute(
            "INSERT INTO tdoc(tdoc_number, title, source, state_source, is_provisional, \
             is_tracked, first_seen_at, last_seen_at, raw_meta) \
             VALUES ('S3-269101', 'Existing title', 'Firma Alpha', 'agenda', 0, 0, \
             '2026-01-01T00:00:00.000000Z', '2026-01-01T00:00:00.000000Z', '{\"keep\":true}')",
            [],
        )
        .unwrap();
    }
    let ingestor = ingestor_for(&folder);
    let message = synthetic_message(
        Some("mentions@test.invalid"),
        "[SA3#900][S3-269101] Mention policy check",
        "Review S3-269102 and S3-269102 again, plus S3_269104. \
         Ignore S2-2599999, S3-26910, S3-2691021, 269103 and S3-269101.",
        &[],
    );
    let result = ingestor.ingest_message(&message).expect("ingest mentions");
    assert_eq!(result.examined, 1);
    assert_eq!(result.new_messages, 1);
    assert_eq!(result.mentions, 3);
    assert_eq!(
        result.provisional.iter().cloned().collect::<BTreeSet<_>>(),
        ["S3-269102", "S3-269104"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );

    let conn = read_conn(&folder);
    let mentions: BTreeSet<(String, String, u8)> = {
        let mut statement = conn
            .prepare("SELECT tdoc_number, scope, confidence FROM email_mention")
            .unwrap();
        statement
            .query_map([], |row| {
                let confidence: f64 = row.get(2)?;
                Ok((row.get(0)?, row.get(1)?, (confidence * 10.0).round() as u8))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    let expected: BTreeSet<(String, String, u8)> = [
        ("S3-269101", "subject", 9),
        ("S3-269102", "body", 5),
        ("S3-269104", "body", 5),
    ]
    .into_iter()
    .map(|(tdoc, scope, conf)| (tdoc.to_owned(), scope.to_owned(), conf))
    .collect();
    assert_eq!(mentions, expected);
    let subject_mention_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_mention WHERE tdoc_number = 'S3-269101'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(subject_mention_count, 1);

    // Existing TDoc was not overwritten or flagged provisional.
    let existing: (String, String, i64, i64, String) = conn
        .query_row(
            "SELECT title, state_source, is_provisional, is_tracked, raw_meta \
             FROM tdoc WHERE tdoc_number = 'S3-269101'",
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
        .unwrap();
    assert_eq!(
        existing,
        (
            "Existing title".to_owned(),
            "agenda".to_owned(),
            0,
            0,
            "{\"keep\":true}".to_owned()
        )
    );
    let new_tdoc: (String, i64, i64, String, String) = conn
        .query_row(
            "SELECT state_source, is_provisional, is_tracked, raw_meta, first_seen_at \
             FROM tdoc WHERE tdoc_number = 'S3-269102'",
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
        .unwrap();
    assert_eq!(new_tdoc.0, "email");
    assert_eq!(new_tdoc.1, 1);
    assert_eq!(new_tdoc.2, 0);
    let raw_meta: Value = serde_json::from_str(&new_tdoc.3).unwrap();
    assert_eq!(raw_meta["discovered_by"], "email");
    assert_eq!(new_tdoc.4, FIXED_NOW);

    let bad_tdocs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tdoc WHERE tdoc_number NOT IN ('S3-269101','S3-269102','S3-269104')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(bad_tdocs, 0);
}

#[test]
fn incremental_mbox_append_truncation_rotation_and_corrupt_state() {
    let temp = tempdir().expect("tempdir");
    let mbox_path = temp.path().join("inbox.mbox");
    write_mbox(
        &mbox_path,
        &[mbox_entry(
            Some("one@test.invalid"),
            "[SA3#900][S3-269301] First message",
            "First body mentions S3-269302.",
        )],
    );
    let folder = make_folder(
        &temp.path().join("incremental-mbox"),
        &["SA3#900"],
        Some(json!({"kind": "mbox", "path": mbox_path.to_string_lossy()})),
    );
    let ingestor = ingestor_for(&folder);

    let first = ingestor.ingest().expect("first ingest");
    assert_eq!(first.kind, Some(MailSourceKind::Mbox));
    assert_eq!(first.examined, 1);
    assert_eq!(first.new_messages, 1);
    assert_eq!(first.skipped, 0);
    assert_eq!(first.mentions, 2);
    assert_eq!(first.threads_created, 1);

    let count = |sql: &str| -> i64 {
        read_conn(&folder)
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(count("SELECT COUNT(*) FROM email"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM email_fts"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM blob"), 2);
    let cursor_after_first = fs::metadata(&mbox_path).unwrap().len();

    let second = ingestor.ingest().expect("second ingest");
    assert_eq!(second.kind, Some(MailSourceKind::Mbox));
    assert_eq!(second.examined, 0);
    assert_eq!(second.new_messages, 0);
    assert_eq!(second.skipped, 1);
    assert_eq!(second.mentions, 0);
    assert_eq!(second.threads_created, 0);
    assert_eq!(count("SELECT COUNT(*) FROM email"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM email_fts"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM blob"), 2);

    // Append a second message; only the appended message is read.
    append_mbox(
        &mbox_path,
        &mbox_entry(
            Some("two@test.invalid"),
            "[SA3#900] Second message",
            "Second body.",
        ),
    );
    let appended = ingestor.ingest().expect("append ingest");
    assert_eq!(appended.examined, 1);
    assert_eq!(appended.new_messages, 1);
    assert_eq!(appended.skipped, 0);
    assert_eq!(count("SELECT COUNT(*) FROM email"), 2);
    assert_eq!(count("SELECT COUNT(*) FROM email_fts"), 2);
    let stored_ids: BTreeSet<String> = {
        let conn = read_conn(&folder);
        let mut statement = conn.prepare("SELECT message_id FROM email").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        stored_ids,
        ["one@test.invalid", "two@test.invalid"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );
    assert!(fs::metadata(&mbox_path).unwrap().len() > cursor_after_first);

    // Truncation on the same inode resets the cursor to offset 0 and reads the
    // replacement message.
    write_mbox(
        &mbox_path,
        &[mbox_entry(
            Some("truncated@test.invalid"),
            "[SA3#900] After truncation",
            "Truncated body.",
        )],
    );
    let truncated = ingestor.ingest().expect("truncated ingest");
    assert_eq!(truncated.examined, 1);
    assert_eq!(truncated.new_messages, 1);
    assert_eq!(count("SELECT COUNT(*) FROM email"), 3);

    // Rotation to a new inode also resets the cursor and processes the file.
    fs::remove_file(&mbox_path).expect("remove rotated mbox");
    write_mbox(
        &mbox_path,
        &[mbox_entry(
            Some("rotated@test.invalid"),
            "[SA3#900] After rotation",
            "Rotated body.",
        )],
    );
    let rotated = ingestor.ingest().expect("rotated ingest");
    assert_eq!(rotated.examined, 1);
    assert_eq!(rotated.new_messages, 1);
    assert_eq!(count("SELECT COUNT(*) FROM email"), 4);

    // Corrupt persisted state is treated as empty with a warning and repaired.
    {
        let conn = write_conn(&folder);
        conn.execute(
            "UPDATE meeting_meta SET value = 'not valid json' WHERE key = ?1",
            [MBOX_STATE_KEY],
        )
        .unwrap();
    }
    let recovered = ingestor.ingest().expect("corrupt state recovery");
    assert!(
        recovered
            .warnings
            .iter()
            .any(|warning| warning.contains("malformed")),
        "{:?}",
        recovered.warnings
    );
    // The same single message is rescanned but deduplicated by Message-ID.
    assert_eq!(recovered.examined, 1);
    assert_eq!(recovered.new_messages, 0);
    assert_eq!(recovered.skipped, 1);
    assert_eq!(count("SELECT COUNT(*) FROM email"), 4);
    let conn = read_conn(&folder);
    let repaired: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [MBOX_STATE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    let state: MailSourceState = serde_json::from_str(&repaired).expect("repaired state");
    assert!(matches!(state, MailSourceState::Mbox(_)));
}

#[test]
fn incremental_eml_tree_processes_new_files() {
    let temp = tempdir().expect("tempdir");
    let eml_root = temp.path().join("mail");
    fs::create_dir_all(&eml_root).unwrap();
    fs::write(
        eml_root.join("one.eml"),
        message_raw(
            Some("eml-one@test.invalid"),
            "[SA3#900] First EML",
            "First EML body mentions S3-269401.",
            &[],
        ),
    )
    .unwrap();
    let folder = make_folder(
        &temp.path().join("incremental-eml"),
        &["SA3#900"],
        Some(json!({"kind": "eml", "eml_dir": eml_root.to_string_lossy()})),
    );
    let ingestor = ingestor_for(&folder);

    let first = ingestor.ingest().expect("first eml ingest");
    assert_eq!(first.kind, Some(MailSourceKind::Eml));
    assert_eq!(first.examined, 1);
    assert_eq!(first.new_messages, 1);
    assert_eq!(first.mentions, 1);
    let conn = read_conn(&folder);
    let state_json: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [EML_STATE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    let state: MailSourceState = serde_json::from_str(&state_json).unwrap();
    let MailSourceState::Eml(state) = state else {
        panic!("expected EML state");
    };
    assert_eq!(state.files.len(), 1);
    assert!(state.files.contains_key("one.eml"));
    drop(conn);

    let second = ingestor.ingest().unwrap();
    assert_eq!(second.examined, 0);
    assert_eq!(second.new_messages, 0);
    assert_eq!(second.skipped, 1);

    fs::create_dir_all(eml_root.join("nested")).unwrap();
    fs::write(
        eml_root.join("nested").join("two.eml"),
        message_raw(
            Some("eml-two@test.invalid"),
            "[SA3#900] Nested EML",
            "Nested EML body.",
            &[],
        ),
    )
    .unwrap();
    let third = ingestor.ingest().expect("new eml file");
    assert_eq!(third.examined, 1);
    assert_eq!(third.new_messages, 1);
    assert_eq!(third.skipped, 0);

    let conn = read_conn(&folder);
    let stored_ids: BTreeSet<String> = {
        let mut statement = conn.prepare("SELECT message_id FROM email").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        stored_ids,
        ["eml-one@test.invalid", "eml-two@test.invalid"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );
    let state_json: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [EML_STATE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    let state: MailSourceState = serde_json::from_str(&state_json).unwrap();
    let MailSourceState::Eml(state) = state else {
        panic!("expected EML state");
    };
    assert_eq!(state.files.len(), 2);
    assert!(state.files.contains_key("nested/two.eml"));
}

#[test]
fn prune_foreign_on_policy_change_removes_foreign_and_preserves_session_rows() {
    let temp = tempdir().expect("tempdir");
    let mbox_path = temp.path().join("prune.mbox");
    write_mbox(
        &mbox_path,
        &[
            mbox_entry(
                Some("keep@test.invalid"),
                "[SA3#900][S3-269201] Kept message",
                "Kept body.",
            ),
            mbox_entry(
                Some("foreign-later@test.invalid"),
                "[SA3#901][S3-269202] Foreign after policy change",
                "Foreign body mentions S3-269203 and S3-269204.",
            ),
        ],
    );
    let mut folder = make_folder(
        &temp.path().join("prune"),
        &["SA3#900", "SA3#901"],
        Some(json!({"kind": "mbox", "path": mbox_path.to_string_lossy()})),
    );
    let ingestor = ingestor_for(&folder);
    let first = ingestor.ingest().expect("initial ingest");
    assert_eq!(first.new_messages, 2);
    assert_eq!(first.mentions, 4);
    assert_eq!(first.threads_created, 2);

    // Seed additional email-only provisional TDocs with preserved references.
    {
        let conn = write_conn(&folder);
        for tdoc in [
            "S3-269210",
            "S3-269211",
            "S3-269212",
            "S3-269213",
            "S3-269214",
            "S3-269215",
            "S3-269216",
            "S3-269217",
        ] {
            conn.execute(
                "INSERT INTO tdoc(tdoc_number, state_source, first_seen_at, last_seen_at, \
                 is_tracked, is_provisional, raw_meta) \
                 VALUES (?1, 'email', ?2, ?2, ?3, 1, '{\"discovered_by\":\"email\"}')",
                rusqlite::params![
                    tdoc,
                    FIXED_NOW,
                    if tdoc == "S3-269212" { 1_i64 } else { 0_i64 }
                ],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO tdoc(tdoc_number, state_source, first_seen_at, last_seen_at, \
             is_tracked, is_provisional, raw_meta) \
             VALUES ('S3-269218', 'agenda', ?1, ?1, 0, 1, NULL)",
            [FIXED_NOW],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tdoc(tdoc_number, source, state_source, first_seen_at, last_seen_at, \
             is_tracked, is_provisional, raw_meta) \
             VALUES ('S3-269219', 'email', 'email', ?1, ?1, 0, 0, NULL)",
            [FIXED_NOW],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO artifact(kind, logical_path, filename, tdoc_number, source_kind, status) \
             VALUES ('draft', 'Inbox/Drafts/keep.txt', 'keep.txt', 'S3-269211', 'ftp', 'present')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO assertion(subject_kind, subject_ref, predicate, object_kind, object_ref, \
             source, confidence) \
             VALUES ('tdoc', 'S3-269213', 'revision_of', 'tdoc', 'S3-269211', 'test', 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO note(target_kind, target_ref, body, source) \
             VALUES ('tdoc', 'S3-269214', 'Keep note', 'user')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO node_status(target_kind, target_ref, status) \
             VALUES ('tdoc', 'S3-269215', 'Clarify')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO hidden_node(target_kind, target_ref) VALUES ('tdoc', 'S3-269216')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tracked_tdoc(tdoc_number, added_by, origin) \
             VALUES ('S3-269217', 'operator', 'manual')",
            [],
        )
        .unwrap();
    }

    let mut updated = folder.raw_value().clone();
    updated["meeting_tags"] = json!(["SA3#900"]);
    folder
        .update_config_and_reload(updated)
        .expect("update meeting_tags");
    let ingestor = ingestor_for(&folder);
    let pruned = ingestor.ingest().expect("prune ingest");

    assert_eq!(pruned.kind, Some(MailSourceKind::Mbox));
    assert_eq!(pruned.pruned.emails, 1);
    assert_eq!(pruned.pruned.mentions, 3);
    assert_eq!(pruned.pruned.fts_rows, 1);
    assert_eq!(pruned.pruned.threads, 1);
    assert_eq!(pruned.pruned.tdocs, 4);
    assert_eq!(pruned.skipped, 1);

    let conn = read_conn(&folder);
    let emails: Vec<(String, String)> = {
        let mut statement = conn
            .prepare("SELECT message_id, meeting_id FROM email")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        emails,
        vec![("keep@test.invalid".to_owned(), "SA3#900".to_owned())]
    );
    let mention_tdocs: BTreeSet<String> = {
        let mut statement = conn
            .prepare("SELECT tdoc_number FROM email_mention")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(
        mention_tdocs,
        ["S3-269201".to_owned()]
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM email_fts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(fts_count, 1);
    let foreign_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_fts WHERE email_fts MATCH 'Foreign'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(foreign_hits, 0);
    let kept_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_fts WHERE email_fts MATCH 'Kept'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept_hits, 1);
    let thread_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM thread", [], |row| row.get(0))
        .unwrap();
    assert_eq!(thread_count, 1);

    let tdocs: BTreeSet<String> = {
        let mut statement = conn.prepare("SELECT tdoc_number FROM tdoc").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    for removed in ["S3-269202", "S3-269203", "S3-269204", "S3-269210"] {
        assert!(!tdocs.contains(removed), "{removed} should be pruned");
    }
    for preserved in [
        "S3-269201",
        "S3-269211",
        "S3-269212",
        "S3-269213",
        "S3-269214",
        "S3-269215",
        "S3-269216",
        "S3-269217",
        "S3-269218",
        "S3-269219",
    ] {
        assert!(tdocs.contains(preserved), "{preserved} should be preserved");
    }
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM artifact WHERE tdoc_number = 'S3-269211'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM assertion WHERE subject_ref = 'S3-269213'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM note WHERE target_ref = 'S3-269214'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM node_status WHERE target_ref = 'S3-269215'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM hidden_node WHERE target_ref = 'S3-269216'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM tracked_tdoc WHERE tdoc_number = 'S3-269217'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    drop(conn);

    // Clearing the cursor rescans the same mbox: the kept message is a
    // duplicate and the now-foreign message is skipped rather than re-added.
    {
        let conn = write_conn(&folder);
        conn.execute("DELETE FROM meeting_meta WHERE key = ?1", [MBOX_STATE_KEY])
            .unwrap();
    }
    let rescan = ingestor.ingest().expect("rescan after policy change");
    assert_eq!(rescan.examined, 2);
    assert_eq!(rescan.new_messages, 0);
    assert_eq!(rescan.skipped, 2);
    let conn = read_conn(&folder);
    let email_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM email", [], |row| row.get(0))
        .unwrap();
    assert_eq!(email_count, 1);
}

#[test]
fn missing_mail_config_and_missing_source_are_typed_errors() {
    let temp = tempdir().expect("tempdir");
    let folder = make_folder(&temp.path().join("no-mail"), &["SA3#900"], None);
    let ingestor = ingestor_for(&folder);
    let result = ingestor.ingest().expect("no configured mail is a no-op");
    assert_eq!(result.kind, None);
    assert_eq!(result.path, None);
    assert_eq!(result.examined, 0);
    assert_eq!(result.new_messages, 0);

    let missing_path = temp.path().join("does-not-exist.mbox");
    let err = ingestor
        .ingest_source(
            MailSourceKind::Mbox,
            &missing_path,
            &MailScanOptions::default(),
        )
        .expect_err("missing source must fail");
    assert!(matches!(err, MailIngestError::Source(_)));
    let conn = read_conn(&folder);
    let state_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM meeting_meta WHERE key = ?1",
            [MBOX_STATE_KEY],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state_count, 0);

    let folder = {
        // Build MailSettings via MailIngestor::from_parts to test the typed
        // missing-path branch independently of config validation.
        let folder = make_folder(&temp.path().join("mbox-missing-path"), &["SA3#900"], None);
        let db = folder.open_db().unwrap();
        let policy: SessionPolicy = folder.policy().unwrap();
        MailIngestor::from_parts(db, BlobStore::new(folder.blobs_dir()), policy).with_mail_settings(
            Some(glue_meetings::config::MailSettings {
                kind: "mbox".to_owned(),
                path: None,
                eml_dir: None,
            }),
        )
    };
    let err = folder.ingest().expect_err("missing mbox path");
    assert!(matches!(
        err,
        MailIngestError::MissingMailPath { ref kind, field: "path" } if kind == "mbox"
    ));

    let unsupported = folder.with_mail_settings(Some(glue_meetings::config::MailSettings {
        kind: "imap".to_owned(),
        path: None,
        eml_dir: None,
    }));
    let err = unsupported.ingest().expect_err("unsupported kind");
    assert!(matches!(err, MailIngestError::UnsupportedMailKind(ref kind) if kind == "imap"));
}
