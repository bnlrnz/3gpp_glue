//! Central shared mail store schema, blobs, accounting and query tests (S7-14).

use std::fs;
use std::path::Path;

use glue_core::db;
use glue_meetings::blobs::BlobError;
use glue_meetings::ingest::mail_subject::SubjectMeetingTag;
use glue_meetings::mail::blobs::{sha256_hex, BlobStatus, MailBlobError, MailBlobStore};
use glue_meetings::mail::schema::{self, SchemaError, REQUIRED_INDEXES, REQUIRED_TABLES};
use glue_meetings::mail::source::{MailParseOptions, MailSourceKind, RawMailMessage};
use glue_meetings::mail::store::{
    tags_from_subject, CentralMailStore, MailStoreError, MessageQuery, NewCentralMessage,
    NewMailTag, SourceFileState, StorageReport, MAX_QUERY_LIMIT,
};
use rusqlite::params;
use serde_json::json;
use tempfile::tempdir;

fn raw_message(id: &str, subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: Alice Example <alice@test.invalid>\n\
         To: SA3 Delegates <delegates@example.invalid>\n\
         Cc: Bob <bob@example.invalid>\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
         Message-ID: <{id}>\n\
         References: <root@test.invalid> <parent@test.invalid>\n\
         In-Reply-To: <parent@test.invalid>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         {body}\n"
    )
    .into_bytes()
}

fn three_tags() -> Vec<NewMailTag> {
    vec![
        NewMailTag::new("[SA3#900]", "SA3#900", 0, true),
        NewMailTag::new("[SA3#901]", "SA3#901", 1, false),
        NewMailTag::new("[SA3#902]", "SA3#902", 2, false),
    ]
}

fn message(
    raw: &[u8],
    message_id: &str,
    subject: &str,
    source_name: &str,
    file_key: &str,
    message_key: Option<&str>,
) -> NewCentralMessage {
    let raw_sha256 = sha256_hex(raw);
    NewCentralMessage {
        raw_bytes: raw.to_vec(),
        raw_sha256,
        body_text: Some("Body text.\n".to_owned()),
        body_sha256: None,
        message_id: Some(message_id.to_owned()),
        subject: Some(subject.to_owned()),
        normalized_subject: Some(subject.to_lowercase()),
        from_addr: Some("Alice Example <alice@test.invalid>".to_owned()),
        to_addrs: Some("SA3 Delegates <delegates@example.invalid>".to_owned()),
        cc_addrs: Some("Bob <bob@example.invalid>".to_owned()),
        date_utc: Some("2026-10-12T09:00:00.000000Z".to_owned()),
        references: vec![
            "root@test.invalid".to_owned(),
            "parent@test.invalid".to_owned(),
        ],
        in_reply_to: Some("parent@test.invalid".to_owned()),
        parse_status: "ok".to_owned(),
        tags: three_tags(),
        source_name: source_name.to_owned(),
        file_key: file_key.to_owned(),
        message_key: message_key.map(str::to_owned),
        discovered_at: "2026-10-12T10:00:00Z".to_owned(),
        ingested_at: "2026-10-12T10:00:01Z".to_owned(),
    }
}

fn open_store(dir: &Path) -> CentralMailStore {
    CentralMailStore::open(dir).expect("open central mail store")
}

fn sqlite_object_names(path: &Path, kind: &str) -> Vec<String> {
    let conn = db::open_read_only(path).expect("open read-only");
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = ?1 AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .expect("prepare objects");
    stmt.query_map(params![kind], |row| row.get::<_, String>(0))
        .expect("query objects")
        .map(|row| row.expect("object row"))
        .collect()
}

#[test]
fn open_creates_layout_migrates_idempotently_and_sets_pragmas() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());

    assert_eq!(store.store_dir(), dir.path());
    assert_eq!(store.db_path(), dir.path().join("mail.sqlite"));
    assert_eq!(store.path(), store.db_path());
    assert_eq!(store.blobs().root(), dir.path().join("blobs"));
    assert_eq!(store.blob_store(), store.blobs());
    assert!(store.db_path().is_file());
    assert!(dir.path().join("blobs").is_dir());

    let conn = db::open_read_only(store.db_path()).expect("read-only db");
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    assert_eq!(journal.to_ascii_lowercase(), "wal");
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("foreign keys");
    assert_eq!(foreign_keys, 1);
    let busy_timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("busy timeout");
    assert_eq!(busy_timeout, 5000);

    let migrations: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
            .expect("prepare migrations");
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query migrations");
        rows.map(|row| row.expect("migration row")).collect()
    };
    assert_eq!(migrations, vec![(1, "mail_store_schema".to_owned())]);
    schema::validate_schema(&conn).expect("validate schema");
    assert!(conn
        .execute(
            "INSERT INTO mail_sources
                (name, kind, path, created_at, updated_at)
             VALUES ('x', 'mbox', '/synthetic/x', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .is_err());
    drop(conn);

    let tables = sqlite_object_names(store.db_path(), "table");
    for table in REQUIRED_TABLES {
        assert!(tables.iter().any(|name| name == table), "missing {table}");
    }
    let indexes = sqlite_object_names(store.db_path(), "index");
    for index in REQUIRED_INDEXES {
        assert!(indexes.iter().any(|name| name == index), "missing {index}");
    }

    // Reopening is idempotent and keeps a single migration row.
    let reopened = open_store(dir.path());
    let report = reopened.storage_report().expect("report");
    assert_eq!(report.sources, 0);
    let conn = reopened.connect_read_only().expect("store read-only");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .expect("migration count");
    assert_eq!(count, 1);
    drop(conn);
    drop(reopened);

    assert!(matches!(
        CentralMailStore::open(""),
        Err(MailStoreError::EmptyStoreDir)
    ));
    let not_dir = dir.path().join("not-a-dir");
    fs::write(&not_dir, b"file").expect("write file");
    assert!(matches!(
        CentralMailStore::open(&not_dir),
        Err(MailStoreError::NotDirectory { .. })
    ));

    #[cfg(unix)]
    {
        let link = dir.path().join("store-link");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).expect("symlink");
        assert!(matches!(
            CentralMailStore::open(&link),
            Err(MailStoreError::SymlinkPath { .. })
        ));
    }
}

#[test]
fn schema_validation_rejects_incomplete_or_missing_database() {
    let dir = tempdir().expect("tempdir");
    let missing = dir.path().join("missing.sqlite");
    assert!(matches!(
        schema::connect_read_only(&missing),
        Err(SchemaError::MissingDatabase { .. })
    ));

    let empty = dir.path().join("empty.sqlite");
    let mut conn = db::open(&empty).expect("open raw db");
    assert!(matches!(
        schema::validate_schema(&conn),
        Err(SchemaError::MissingObject { kind: "table", .. })
    ));
    schema::apply_migrations(&mut conn).expect("apply migrations");
    schema::validate_schema(&conn).expect("valid after migrate");
    conn.execute_batch("DROP INDEX idx_mail_messages_message_id;")
        .expect("drop index");
    assert!(matches!(
        schema::validate_schema(&conn),
        Err(SchemaError::MissingObject { kind: "index", .. })
    ));
}

#[test]
fn blobs_store_message_dedups_and_verifies() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("blobs");
    let blobs = MailBlobStore::new(&root);
    let raw = b"From: a@test.invalid\r\nSubject: Raw\r\n\r\nraw body\r\n";
    let body = "raw body";

    let stored = blobs
        .store_message_blobs(raw, Some(body))
        .expect("store blobs");
    assert_eq!(stored.raw_sha256, sha256_hex(raw));
    assert_eq!(
        stored.body_sha256.as_deref(),
        Some(sha256_hex(body.as_bytes()).as_str())
    );
    assert!(blobs.has(&stored.raw_sha256).expect("has raw"));
    assert_eq!(blobs.read(&stored.raw_sha256).expect("read raw"), raw);
    let body_hash = stored.body_sha256.clone().expect("body hash");
    assert_eq!(blobs.read(&body_hash).expect("read body"), body.as_bytes());
    assert_eq!(
        blobs.size(&stored.raw_sha256).expect("size"),
        Some(raw.len() as u64)
    );
    let raw_path = blobs.path_for(&stored.raw_sha256).expect("path");
    assert!(raw_path.starts_with(&root));
    assert_eq!(
        blobs.check(&stored.raw_sha256).expect("check"),
        BlobStatus::Present {
            size: raw.len() as u64
        }
    );
    assert_eq!(
        blobs.verify(&stored.raw_sha256).expect("verify"),
        raw.len() as u64
    );

    // Identical content dedups to the same blob.
    let again = blobs.store_raw_bytes(raw).expect("dedup raw");
    assert!(!again.created);
    assert_eq!(again.hash, stored.raw_sha256);
    let body_again = blobs.store_body_text(body).expect("dedup body");
    assert!(!body_again.created);
    assert_eq!(body_again.hash, body_hash);

    // Raw and body with identical bytes share one content-addressed blob.
    let same = blobs
        .store_message_blobs(b"same", Some("same"))
        .expect("same content");
    assert_eq!(same.body_sha256.as_deref(), Some(same.raw_sha256.as_str()));

    // Missing blob detection.
    let missing_hash = sha256_hex(b"absent");
    assert_eq!(
        blobs.check(&missing_hash).expect("check missing"),
        BlobStatus::Missing
    );
    assert!(matches!(
        blobs.verify(&missing_hash),
        Err(MailBlobError::Blob(BlobError::MissingBlob { .. }))
    ));
    assert!(!blobs.has(&missing_hash).expect("has missing"));

    // Corruption detection and verified reads.
    fs::write(&raw_path, b"corrupted").expect("corrupt blob");
    assert_eq!(
        blobs.check(&stored.raw_sha256).expect("check corrupt"),
        BlobStatus::Corrupt { size: 9 }
    );
    assert!(matches!(
        blobs.read(&stored.raw_sha256),
        Err(MailBlobError::Blob(BlobError::CorruptBlob { .. }))
    ));
    assert!(matches!(
        blobs.verify(&stored.raw_sha256),
        Err(MailBlobError::Blob(BlobError::CorruptBlob { .. }))
    ));
    assert!(!BlobStatus::Corrupt { size: 9 }.is_present());

    // Restore and check disk usage (raw, body, "same" => 3 files).
    fs::write(&raw_path, raw).expect("restore blob");
    let usage = blobs.disk_usage().expect("disk usage");
    assert_eq!(usage.files, 3);
    assert_eq!(
        usage.bytes,
        raw.len() as u64 + body.len() as u64 + "same".len() as u64
    );

    // Empty raw is rejected; absent body yields no body hash.
    assert!(matches!(
        blobs.store_message_blobs(b"", Some(body)),
        Err(MailBlobError::EmptyRawMessage)
    ));
    let no_body = blobs
        .store_message_blobs(b"another raw", None)
        .expect("no body");
    assert!(no_body.body_sha256.is_none());

    // Path containment rejects invalid digests.
    assert!(matches!(
        blobs.path_for("../escape"),
        Err(MailBlobError::Blob(BlobError::InvalidHash { .. }))
    ));
    assert!(matches!(
        blobs.read("ABCDEF"),
        Err(MailBlobError::Blob(BlobError::InvalidHash { .. }))
    ));
}

#[test]
fn insert_message_with_tags_and_queries() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let raw = raw_message(
        "id-1@test.invalid",
        "[SA3#900] [SA3#901] [SA3#902] Weekly",
        "Body one.",
    );
    let raw_sha = sha256_hex(&raw);
    let body_sha = sha256_hex(b"Body text.\n");
    let mut msg = message(
        &raw,
        "id-1@test.invalid",
        "[SA3#900] [SA3#901] [SA3#902] Weekly",
        "source-a",
        "inbox.mbox",
        Some("inbox.mbox@0"),
    );
    msg.parse_status = "recovered".to_owned();

    let stored = store.insert_message(msg.clone()).expect("insert");
    assert!(stored.created);
    assert_eq!(stored.seq, 1);
    assert_eq!(stored.raw_sha256, raw_sha);
    assert_eq!(stored.occurrence_seq, 1);
    assert_eq!(stored.tags_count, 3);

    // Blobs are present and contain the raw/body bytes; DB only holds hashes.
    assert_eq!(store.blobs().read(&raw_sha).expect("raw blob"), raw);
    assert_eq!(
        store.blobs().read(&body_sha).expect("body blob"),
        b"Body text.\n"
    );

    let by_raw = store
        .get_message_by_raw_sha256(&raw_sha)
        .expect("by raw")
        .expect("message");
    assert_eq!(by_raw.seq, stored.seq);
    assert_eq!(by_raw.raw_sha256, raw_sha);
    assert_eq!(by_raw.body_sha256.as_deref(), Some(body_sha.as_str()));
    assert_eq!(by_raw.message_id.as_deref(), Some("id-1@test.invalid"));
    assert_eq!(
        by_raw.subject.as_deref(),
        Some("[SA3#900] [SA3#901] [SA3#902] Weekly")
    );
    assert_eq!(
        by_raw.normalized_subject.as_deref(),
        Some("[sa3#900] [sa3#901] [sa3#902] weekly")
    );
    assert_eq!(
        by_raw.from_addr.as_deref(),
        Some("Alice Example <alice@test.invalid>")
    );
    assert_eq!(
        by_raw.to_addrs.as_deref(),
        Some("SA3 Delegates <delegates@example.invalid>")
    );
    assert_eq!(
        by_raw.cc_addrs.as_deref(),
        Some("Bob <bob@example.invalid>")
    );
    assert_eq!(
        by_raw.date_utc.as_deref(),
        Some("2026-10-12T09:00:00.000000Z")
    );
    assert_eq!(
        by_raw.references,
        vec!["root@test.invalid", "parent@test.invalid"]
    );
    assert_eq!(by_raw.in_reply_to.as_deref(), Some("parent@test.invalid"));
    assert_eq!(by_raw.parse_status, "recovered");
    assert_eq!(by_raw.size_bytes, raw.len() as u64);
    assert_eq!(by_raw.ingested_at, "2026-10-12T10:00:01Z");

    assert_eq!(
        store.get_message_by_seq(1).expect("by seq").expect("seq"),
        by_raw
    );
    assert_eq!(store.get_message_by_seq(999).expect("missing seq"), None);
    assert_eq!(
        store
            .get_message_by_message_id("id-1@test.invalid")
            .expect("by message id")
            .expect("message id"),
        by_raw
    );
    assert_eq!(
        store
            .get_message_by_message_id("unknown@test.invalid")
            .expect("missing message id"),
        None
    );

    let tags = store.list_tags(&raw_sha).expect("tags");
    assert_eq!(tags.len(), 3);
    assert_eq!(tags[0].ordinal, 0);
    assert!(tags[0].is_first);
    assert_eq!(tags[0].tag_raw, "[SA3#900]");
    assert_eq!(tags[0].tag_norm, "SA3#900");
    assert_eq!(tags[1].ordinal, 1);
    assert!(!tags[1].is_first);
    assert_eq!(tags[1].tag_norm, "SA3#901");
    assert_eq!(tags[2].ordinal, 2);
    assert!(!tags[2].is_first);
    assert_eq!(tags[2].tag_norm, "SA3#902");
    assert_eq!(
        store.list_tags_for_seq(1).expect("tags seq"),
        Some(tags.clone())
    );
    assert_eq!(store.list_tags_for_seq(999).expect("missing tags"), None);

    let occurrences = store
        .list_occurrences_for_message(&raw_sha)
        .expect("occurrences");
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].seq, stored.occurrence_seq);
    assert_eq!(occurrences[0].source_name, "source-a");
    assert_eq!(occurrences[0].file_key, "inbox.mbox");
    assert_eq!(occurrences[0].message_key.as_deref(), Some("inbox.mbox@0"));
    assert_eq!(occurrences[0].discovered_at, "2026-10-12T10:00:00Z");

    // Second distinct message for pagination/filter tests.
    let raw2 = raw_message("id-2@test.invalid", "[SA4#1] Other", "Body two.");
    let mut msg2 = message(
        &raw2,
        "id-2@test.invalid",
        "[SA4#1] Other",
        "source-b",
        "b.eml",
        None,
    );
    msg2.tags = vec![NewMailTag::new("[SA4#1]", "SA4#1", 0, true)];
    msg2.body_text = None;
    msg2.parse_status = "ok".to_owned();
    let stored2 = store.insert_message(msg2).expect("insert second");
    assert!(stored2.created);
    assert_eq!(stored2.seq, 2);
    assert_eq!(stored2.tags_count, 1);

    let all = store.list_messages(&MessageQuery::new()).expect("list all");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].seq, 1);
    assert_eq!(all[1].seq, 2);
    assert_eq!(all[1].body_sha256, None);

    let page = store
        .list_messages(&MessageQuery::new().after_seq(0).limit(1))
        .expect("page 1");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].seq, 1);
    let page2 = store
        .list_messages(&MessageQuery::new().after_seq(1).limit(1))
        .expect("page 2");
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].seq, 2);

    assert_eq!(
        store
            .list_messages(&MessageQuery::new().source_name("source-b"))
            .expect("source filter")
            .len(),
        1
    );
    assert_eq!(
        store
            .list_messages(&MessageQuery::new().source_name("source-a"))
            .expect("source a filter")[0]
            .seq,
        1
    );
    assert!(store
        .list_messages(&MessageQuery::new().source_name("missing"))
        .expect("missing source")
        .is_empty());
    assert_eq!(
        store
            .list_messages(&MessageQuery::new().tag_norm("SA3#901"))
            .expect("tag filter")
            .len(),
        1
    );
    assert!(store
        .list_messages(&MessageQuery::new().tag_norm("SA3#999"))
        .expect("unknown tag")
        .is_empty());
    assert_eq!(
        store
            .list_messages(&MessageQuery::new().parse_status("recovered"))
            .expect("status filter")[0]
            .seq,
        1
    );
    assert_eq!(
        store
            .list_messages(&MessageQuery::new().parse_status("ok"))
            .expect("ok status")[0]
            .seq,
        2
    );
    assert_eq!(
        store
            .list_messages(&MessageQuery::new().message_id("id-2@test.invalid"))
            .expect("message id filter")[0]
            .seq,
        2
    );
    assert_eq!(
        store
            .list_messages_by_message_id("id-1@test.invalid", 10)
            .expect("list by message id")
            .len(),
        1
    );
    assert!(matches!(
        store.list_messages(&MessageQuery::new().limit(0)),
        Err(MailStoreError::InvalidLimit { .. })
    ));
    assert!(matches!(
        store.list_messages(&MessageQuery::new().limit(MAX_QUERY_LIMIT + 1)),
        Err(MailStoreError::InvalidLimit { .. })
    ));

    // Tag + occurrence cursor queries.
    let any_tag = store
        .list_messages_by_tag_after_occurrence("SA3#901", 0, 10)
        .expect("any tag");
    assert_eq!(any_tag.len(), 1);
    assert_eq!(any_tag[0].message.seq, 1);
    assert_eq!(any_tag[0].occurrence.source_name, "source-a");
    assert!(store
        .list_messages_by_tag_after_occurrence("SA3#901", stored.occurrence_seq, 10)
        .expect("after cursor")
        .is_empty());
    assert!(store
        .list_messages_by_first_tag_after_occurrence("SA3#901", 0, 10)
        .expect("not first")
        .is_empty());
    let first_tag = store
        .list_messages_by_first_tag_after_occurrence("SA3#900", 0, 10)
        .expect("first tag");
    assert_eq!(first_tag.len(), 1);
    assert_eq!(first_tag[0].message.seq, 1);
    let other_tag = store
        .list_messages_by_tag_after_occurrence("SA4#1", 0, 10)
        .expect("second tag");
    assert_eq!(other_tag.len(), 1);
    assert_eq!(other_tag[0].message.seq, 2);
}

#[test]
fn dedup_same_raw_across_sources_adds_occurrence_not_message() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let raw = raw_message("dedup@test.invalid", "[SA3#900] Dedup", "Shared body.");
    let raw_sha = sha256_hex(&raw);

    let first = store
        .insert_message(message(
            &raw,
            "dedup@test.invalid",
            "[SA3#900] Dedup",
            "source-a",
            "a.mbox",
            Some("a.mbox@0"),
        ))
        .expect("first");
    assert!(first.created);
    assert_eq!(first.seq, 1);
    assert_eq!(first.occurrence_seq, 1);
    assert_eq!(first.tags_count, 3);

    let mut second = message(
        &raw,
        "dedup@test.invalid",
        "[SA3#900] Dedup",
        "source-b",
        "b.eml",
        Some("b.eml"),
    );
    second.discovered_at = "2026-10-12T11:00:00Z".to_owned();
    let second = store.insert_message(second).expect("second occurrence");
    assert!(!second.created);
    assert_eq!(second.seq, first.seq);
    assert_eq!(second.raw_sha256, raw_sha);
    assert_eq!(second.tags_count, 3);
    assert!(second.occurrence_seq > first.occurrence_seq);

    // Re-ingesting the identical occurrence is idempotent.
    let reingest = store
        .insert_message(message(
            &raw,
            "dedup@test.invalid",
            "[SA3#900] Dedup",
            "source-a",
            "a.mbox",
            Some("a.mbox@0"),
        ))
        .expect("reingest");
    assert!(!reingest.created);
    assert_eq!(reingest.seq, first.seq);
    assert_eq!(reingest.occurrence_seq, first.occurrence_seq);
    assert_eq!(reingest.tags_count, 3);

    // Same raw at a different message key in the same file is a new
    // occurrence; a None message key dedups on raw within source/file.
    let same_file_other_offset = store
        .insert_message(message(
            &raw,
            "dedup@test.invalid",
            "[SA3#900] Dedup",
            "source-a",
            "a.mbox",
            Some("a.mbox@4096"),
        ))
        .expect("other offset");
    assert!(!same_file_other_offset.created);
    assert!(same_file_other_offset.occurrence_seq > second.occurrence_seq);

    let no_key_first = store
        .insert_message(message(
            &raw,
            "dedup@test.invalid",
            "[SA3#900] Dedup",
            "source-c",
            "tree.eml",
            None,
        ))
        .expect("none key");
    let no_key_again = store
        .insert_message(message(
            &raw,
            "dedup@test.invalid",
            "[SA3#900] Dedup",
            "source-c",
            "tree.eml",
            None,
        ))
        .expect("none key again");
    assert_eq!(no_key_first.occurrence_seq, no_key_again.occurrence_seq);

    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 1);
    assert_eq!(report.tags, 3, "dedup must not duplicate tags");
    assert_eq!(report.occurrences, 4);
    assert_eq!(report.raw_blobs, 1);
    assert_eq!(report.body_blobs, 1);

    let occurrences = store
        .list_occurrences_for_message(&raw_sha)
        .expect("occurrences");
    assert_eq!(occurrences.len(), 4);
    assert_eq!(occurrences[0].source_name, "source-a");
    assert_eq!(occurrences[1].source_name, "source-b");
    assert_eq!(occurrences[2].message_key.as_deref(), Some("a.mbox@4096"));
    assert_eq!(occurrences[3].source_name, "source-c");
    assert_eq!(occurrences[3].message_key, None);

    let after_first = store
        .list_occurrences_after(None, first.occurrence_seq, 10)
        .expect("after first");
    assert_eq!(after_first.len(), 3);
    assert_eq!(after_first[0].seq, second.occurrence_seq);

    let source_b = store
        .list_occurrences_after(Some("source-b"), 0, 10)
        .expect("source b");
    assert_eq!(source_b.len(), 1);
    assert_eq!(source_b[0].seq, second.occurrence_seq);

    let limited = store.list_occurrences_after(None, 0, 2).expect("limited");
    assert_eq!(limited.len(), 2);

    // Tag pulls are occurrence-based and return every matching occurrence.
    let tagged = store
        .list_messages_by_first_tag_after_occurrence("SA3#900", 0, 10)
        .expect("tagged");
    assert_eq!(tagged.len(), 4);
    assert!(tagged.iter().all(|row| row.message.seq == first.seq));
    let after_cursor = store
        .list_messages_by_first_tag_after_occurrence("SA3#900", second.occurrence_seq, 10)
        .expect("after cursor");
    assert_eq!(after_cursor.len(), 2);
    assert_eq!(
        after_cursor[0].occurrence.seq,
        same_file_other_offset.occurrence_seq
    );
}

#[test]
fn validation_rejects_bad_input_without_writing_rows_or_blobs() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let raw = raw_message("bad@test.invalid", "[SA3#900] Bad", "Body.");
    let raw_sha = sha256_hex(&raw);
    let body_sha = sha256_hex(b"Body text.\n");

    // Raw hash mismatch.
    let mut bad_raw_hash = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    bad_raw_hash.raw_sha256 = sha256_hex(b"different");
    assert!(matches!(
        store.insert_message(bad_raw_hash),
        Err(MailStoreError::RawHashMismatch { .. })
    ));

    // Invalid raw hash format.
    let mut bad_raw_format = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    bad_raw_format.raw_sha256 = "not-a-digest".to_owned();
    assert!(matches!(
        store.insert_message(bad_raw_format),
        Err(MailStoreError::Validation {
            field: "raw_sha256",
            ..
        })
    ));

    // Body hash mismatch.
    let mut bad_body_hash = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    bad_body_hash.body_sha256 = Some(sha256_hex(b"different body"));
    assert!(matches!(
        store.insert_message(bad_body_hash),
        Err(MailStoreError::BodyHashMismatch { .. })
    ));

    // Body hash without body text.
    let mut hash_without_body = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    hash_without_body.body_text = None;
    hash_without_body.body_sha256 = Some(body_sha.clone());
    assert!(matches!(
        store.insert_message(hash_without_body),
        Err(MailStoreError::Validation {
            field: "body_sha256",
            ..
        })
    ));

    // Empty raw bytes even with matching digest.
    let mut empty_raw = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    empty_raw.raw_bytes = Vec::new();
    empty_raw.raw_sha256 = sha256_hex(b"");
    assert!(matches!(
        store.insert_message(empty_raw),
        Err(MailStoreError::Validation {
            field: "raw_bytes",
            ..
        })
    ));

    // Tag ordinal gap/order and first-flag rules.
    let mut bad_ordinal = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    bad_ordinal.tags = vec![NewMailTag::new("[SA3#900]", "SA3#900", 1, true)];
    assert!(matches!(
        store.insert_message(bad_ordinal),
        Err(MailStoreError::TagOrdinalMismatch {
            expected: 0,
            actual: 1
        })
    ));

    let mut missing_first = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    missing_first.tags = vec![NewMailTag::new("[SA3#900]", "SA3#900", 0, false)];
    assert!(matches!(
        store.insert_message(missing_first),
        Err(MailStoreError::TagFirstFlag { ordinal: 0 })
    ));

    let mut second_first = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    second_first.tags = vec![
        NewMailTag::new("[SA3#900]", "SA3#900", 0, true),
        NewMailTag::new("[SA3#901]", "SA3#901", 1, true),
    ];
    assert!(matches!(
        store.insert_message(second_first),
        Err(MailStoreError::TagFirstFlag { ordinal: 1 })
    ));

    let mut empty_tag = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    empty_tag.tags = vec![NewMailTag::new("", "SA3#900", 0, true)];
    assert!(matches!(
        store.insert_message(empty_tag),
        Err(MailStoreError::Validation {
            field: "tag_raw",
            ..
        })
    ));

    // Required text/timestamp/status fields.
    let mut bad_source = message(&raw, "bad@test.invalid", "Bad", " ", "f", None);
    assert!(matches!(
        store.insert_message(bad_source.clone()),
        Err(MailStoreError::Validation {
            field: "source_name",
            ..
        })
    ));
    bad_source.source_name = "src".to_owned();
    bad_source.file_key = String::new();
    assert!(matches!(
        store.insert_message(bad_source),
        Err(MailStoreError::Validation {
            field: "file_key",
            ..
        })
    ));

    let mut bad_time = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    bad_time.ingested_at = "yesterday".to_owned();
    assert!(matches!(
        store.insert_message(bad_time),
        Err(MailStoreError::Validation {
            field: "ingested_at",
            ..
        })
    ));

    let mut bad_date = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    bad_date.date_utc = Some("not-a-date".to_owned());
    assert!(matches!(
        store.insert_message(bad_date),
        Err(MailStoreError::Validation {
            field: "date_utc",
            ..
        })
    ));

    let mut bad_status = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    bad_status.parse_status = "  ".to_owned();
    assert!(matches!(
        store.insert_message(bad_status),
        Err(MailStoreError::Validation {
            field: "parse_status",
            ..
        })
    ));

    let bad_key = message(&raw, "bad@test.invalid", "Bad", "src", "f", Some(""));
    assert!(matches!(
        store.insert_message(bad_key),
        Err(MailStoreError::Validation {
            field: "message_key",
            ..
        })
    ));

    // None of the rejected inputs wrote rows or blobs.
    assert!(store.storage_report().expect("report").messages == 0);
    assert!(store.blobs().list_hashes().expect("hashes").is_empty());

    // Valid body hash is accepted.
    let mut valid = message(&raw, "bad@test.invalid", "Bad", "src", "f", None);
    valid.body_sha256 = Some(body_sha);
    let stored = store.insert_message(valid).expect("valid after failures");
    assert!(stored.created);
    assert_eq!(stored.raw_sha256, raw_sha);
    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 1);
    assert_eq!(report.tags, 3);
    assert_eq!(report.occurrences, 1);
}

#[test]
fn transaction_rolls_back_on_db_failure_and_blob_failure() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let raw = raw_message(
        "rollback@test.invalid",
        "[SA3#900] Rollback",
        "Rollback body.",
    );
    let raw_sha = sha256_hex(&raw);

    // Deterministic constraint failure after the message row is inserted:
    // the immediate transaction must roll back the message row too.
    {
        let conn = store.connect_writable().expect("writable");
        conn.execute_batch(
            "CREATE TRIGGER fail_tags BEFORE INSERT ON mail_message_tags
             BEGIN
                 SELECT RAISE(ABORT, 'forced tag failure');
             END;",
        )
        .expect("create trigger");
    }
    let result = store.insert_message(message(
        &raw,
        "rollback@test.invalid",
        "[SA3#900] Rollback",
        "source-a",
        "a.mbox",
        Some("a.mbox@0"),
    ));
    assert!(matches!(result, Err(MailStoreError::Sqlite(_))));
    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 0);
    assert_eq!(report.tags, 0);
    assert_eq!(report.occurrences, 0);
    // Blobs are published before the DB transaction, so the valid raw/body
    // blobs remain as unreferenced content (never invalid data).
    let audit = store.verify_blobs().expect("audit");
    assert!(audit.is_healthy());
    assert_eq!(audit.referenced_raw, 0);
    assert_eq!(audit.unreferenced.len(), 2);
    assert!(audit.unreferenced.contains(&raw_sha));

    // Remove the trigger and insert succeeds; the orphan blobs become
    // referenced and the audit reports them.
    {
        let conn = store.connect_writable().expect("writable");
        conn.execute_batch("DROP TRIGGER fail_tags;")
            .expect("drop trigger");
    }
    let stored = store
        .insert_message(message(
            &raw,
            "rollback@test.invalid",
            "[SA3#900] Rollback",
            "source-a",
            "a.mbox",
            Some("a.mbox@0"),
        ))
        .expect("insert after rollback");
    assert!(stored.created);
    let audit = store.verify_blobs().expect("audit after");
    assert!(audit.is_healthy());
    assert!(audit.unreferenced.is_empty());
    assert_eq!(audit.referenced_raw, 1);
    assert_eq!(audit.referenced_body, 1);

    // Corrupting the already-published blob makes ingestion fail during blob
    // verification before the DB transaction starts.
    let raw_fail = raw_message(
        "blobfail@test.invalid",
        "[SA3#904] Blob fail",
        "Other body.",
    );
    let fail_sha = sha256_hex(&raw_fail);
    store
        .blobs()
        .store_raw_bytes(&raw_fail)
        .expect("prestore raw");
    let fail_path = store.blobs().path_for(&fail_sha).expect("blob path");
    fs::write(&fail_path, b"corrupt").expect("corrupt blob");
    let result = store.insert_message(message(
        &raw_fail,
        "blobfail@test.invalid",
        "[SA3#904] Blob fail",
        "source-b",
        "b.eml",
        None,
    ));
    assert!(matches!(
        result,
        Err(MailStoreError::Blob(MailBlobError::Blob(
            BlobError::CorruptBlob { .. }
        )))
    ));
    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 1);
    assert_eq!(report.occurrences, 1);
}

#[test]
fn foreign_keys_checks_and_cascade_are_enforced() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let raw = raw_message("fk@test.invalid", "[SA3#900] FK", "FK body.");
    let raw_sha = sha256_hex(&raw);
    let stored = store
        .insert_message(message(
            &raw,
            "fk@test.invalid",
            "[SA3#900] FK",
            "source-a",
            "a.mbox",
            Some("a.mbox@0"),
        ))
        .expect("insert");
    assert_eq!(stored.tags_count, 3);

    let conn = store.connect_writable().expect("writable");
    // Tag FK to missing message.
    assert!(conn
        .execute(
            "INSERT INTO mail_message_tags (raw_sha256, tag_raw, tag_norm, ordinal, is_first)
             VALUES (?1, 'x', 'X', 0, 1)",
            params!["0000000000000000000000000000000000000000000000000000000000000000"],
        )
        .is_err());
    // Occurrence FK to missing message.
    assert!(conn
        .execute(
            "INSERT INTO mail_occurrences (raw_sha256, source_name, file_key, discovered_at)
             VALUES (?1, 'src', 'f', '2026-10-12T10:00:00Z')",
            params!["0000000000000000000000000000000000000000000000000000000000000000"],
        )
        .is_err());
    // Duplicate raw message row is rejected.
    assert!(conn
        .execute(
            "INSERT INTO mail_messages (raw_sha256, parse_status, size_bytes, ingested_at)
             VALUES (?1, 'ok', 1, '2026-10-12T10:00:00Z')",
            params![raw_sha],
        )
        .is_err());
    // CHECK constraints on is_first.
    assert!(conn
        .execute(
            "INSERT INTO mail_message_tags (raw_sha256, tag_raw, tag_norm, ordinal, is_first)
             VALUES (?1, 'x', 'X', 10, 2)",
            params![raw_sha],
        )
        .is_err());
    // Partial unique index: at most one first tag per message.
    assert!(conn
        .execute(
            "INSERT INTO mail_message_tags (raw_sha256, tag_raw, tag_norm, ordinal, is_first)
             VALUES (?1, 'x', 'X', 11, 1)",
            params![raw_sha],
        )
        .is_err());

    // Explicit message deletion cascades tags and occurrences.
    conn.execute(
        "DELETE FROM mail_messages WHERE raw_sha256 = ?1",
        params![raw_sha],
    )
    .expect("delete message");
    drop(conn);
    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 0);
    assert_eq!(report.tags, 0);
    assert_eq!(report.occurrences, 0);
}

#[test]
fn source_file_state_and_source_rows_roundtrip() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());

    {
        let conn = store.connect_writable().expect("writable");
        conn.execute(
            "INSERT INTO mail_sources
                (name, kind, path, enabled, created_at, updated_at, last_scan_at,
                 last_success_at, last_error, config_revision)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, 2)",
            params![
                "source-a",
                "mbox",
                "/synthetic/mail/a.mbox",
                "2026-10-12T08:00:00Z",
                "2026-10-12T09:30:00Z",
                "2026-10-12T09:29:00Z",
                "2026-10-12T09:00:00Z",
                "synthetic read error",
            ],
        )
        .expect("insert source");
    }

    let state = SourceFileState {
        source_name: "source-a".to_owned(),
        file_key: "a.mbox".to_owned(),
        inode: Some(12345),
        size_bytes: Some(4096),
        mtime_ns: Some(1_760_000_000_000_000_000),
        prefix_sha256: Some(sha256_hex(b"From a@test\n")),
        last_complete_offset: 1024,
        status: "error".to_owned(),
        error: Some("synthetic read error".to_owned()),
        updated_at: "2026-10-12T09:30:00Z".to_owned(),
    };
    store.upsert_source_file(&state).expect("upsert");
    assert_eq!(
        store.get_source_file("source-a", "a.mbox").expect("get"),
        Some(state.clone())
    );
    assert_eq!(
        store
            .get_source_file("source-a", "missing.mbox")
            .expect("get missing"),
        None
    );

    let updated = SourceFileState {
        last_complete_offset: 2048,
        status: "ok".to_owned(),
        error: None,
        updated_at: "2026-10-12T09:31:00Z".to_owned(),
        ..state.clone()
    };
    store.upsert_source_file(&updated).expect("update");
    let files = store.list_source_files("source-a").expect("list");
    assert_eq!(files, vec![updated.clone()]);
    assert!(store
        .list_source_files("source-b")
        .expect("empty")
        .is_empty());

    assert!(matches!(
        store.upsert_source_file(&SourceFileState {
            source_name: "source-a".to_owned(),
            file_key: " ".to_owned(),
            ..state.clone()
        }),
        Err(MailStoreError::Validation {
            field: "file_key",
            ..
        })
    ));
    assert!(matches!(
        store.upsert_source_file(&SourceFileState {
            updated_at: "bad".to_owned(),
            ..state
        }),
        Err(MailStoreError::Validation {
            field: "updated_at",
            ..
        })
    ));

    let report = store.storage_report().expect("report");
    assert_eq!(report.sources, 1);
    assert_eq!(report.source_files, 1);
}

#[test]
fn storage_accounting_and_blob_verification() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());

    {
        let conn = store.connect_writable().expect("writable");
        conn.execute(
            "INSERT INTO mail_sources
                (name, kind, path, created_at, updated_at)
             VALUES ('source-a', 'mbox', '/synthetic/a', '2026-10-12T08:00:00Z',
                     '2026-10-12T08:00:00Z')",
            [],
        )
        .expect("insert source");
    }
    store
        .upsert_source_file(&SourceFileState {
            source_name: "source-a".to_owned(),
            file_key: "a.mbox".to_owned(),
            inode: None,
            size_bytes: None,
            mtime_ns: None,
            prefix_sha256: None,
            last_complete_offset: 0,
            status: "ok".to_owned(),
            error: None,
            updated_at: "2026-10-12T10:00:00Z".to_owned(),
        })
        .expect("source file");

    let raw1 = raw_message("acc1@test.invalid", "[SA3#900] One", "First.");
    let raw2 = raw_message("acc2@test.invalid", "[SA3#901] Two", "Second.");
    let hash1 = sha256_hex(&raw1);
    let hash2 = sha256_hex(&raw2);
    let shared_body = "Body text.\n";
    let body_hash = sha256_hex(shared_body.as_bytes());

    let mut msg1 = message(
        &raw1,
        "acc1@test.invalid",
        "[SA3#900] One",
        "source-a",
        "a.mbox",
        Some("a.mbox@0"),
    );
    msg1.body_text = Some(shared_body.to_owned());
    let mut msg2 = message(
        &raw2,
        "acc2@test.invalid",
        "[SA3#901] Two",
        "source-a",
        "a.mbox",
        Some("a.mbox@100"),
    );
    msg2.body_text = Some(shared_body.to_owned());
    msg2.tags = vec![
        NewMailTag::new("[SA3#901]", "SA3#901", 0, true),
        NewMailTag::new("[SA3#902]", "SA3#902", 1, false),
    ];
    store.insert_message(msg1).expect("msg1");
    store.insert_message(msg2).expect("msg2");

    let expected_raw_bytes = raw1.len() as u64 + raw2.len() as u64;
    let expected_body_bytes = shared_body.len() as u64;
    let report = store.storage_report().expect("report");
    assert_eq!(
        report,
        StorageReport {
            messages: 2,
            tags: 5,
            occurrences: 2,
            raw_blobs: 2,
            body_blobs: 1,
            raw_bytes: expected_raw_bytes,
            body_bytes: expected_body_bytes,
            total_blob_bytes: expected_raw_bytes + expected_body_bytes,
            sources: 1,
            source_files: 1,
        }
    );

    // An unreferenced blob counts in total_blob_bytes and is reported by the
    // audit without touching message counts or referenced byte totals.
    let orphan = store
        .blobs()
        .store_raw_bytes(b"unreferenced blob")
        .expect("orphan");
    let orphan_sha = orphan.hash.clone();
    let report_with_orphan = store.storage_report().expect("report orphan");
    assert_eq!(report_with_orphan.raw_bytes, expected_raw_bytes);
    assert_eq!(report_with_orphan.body_bytes, expected_body_bytes);
    assert_eq!(
        report_with_orphan.total_blob_bytes,
        expected_raw_bytes + expected_body_bytes + "unreferenced blob".len() as u64
    );

    let audit = store.verify_blobs().expect("audit");
    assert!(audit.is_healthy());
    assert_eq!(audit.referenced_raw, 2);
    assert_eq!(audit.referenced_body, 1);
    assert_eq!(audit.missing, Vec::<String>::new());
    assert_eq!(audit.corrupt, Vec::<String>::new());
    assert_eq!(audit.unreferenced, vec![orphan_sha]);
    assert_eq!(audit.stored_files, 4);
    assert_eq!(
        audit.stored_bytes,
        expected_raw_bytes + expected_body_bytes + "unreferenced blob".len() as u64
    );

    // Missing referenced raw blob is reported and contributes zero bytes.
    fs::remove_file(store.blobs().path_for(&hash1).expect("path")).expect("remove raw1");
    let report_missing = store.storage_report().expect("report missing");
    assert_eq!(report_missing.messages, 2);
    assert_eq!(report_missing.raw_blobs, 2);
    assert_eq!(report_missing.raw_bytes, raw2.len() as u64);
    assert_eq!(
        report_missing.total_blob_bytes,
        raw2.len() as u64 + expected_body_bytes + "unreferenced blob".len() as u64
    );
    let audit = store.verify_blobs().expect("audit missing");
    assert!(!audit.is_healthy());
    assert_eq!(audit.missing, vec![hash1.clone()]);
    assert!(audit.corrupt.is_empty());

    // Corrupt body blob is reported separately and its on-disk size is
    // accounted while raw2 remains healthy.
    let body_path = store.blobs().path_for(&body_hash).expect("body path");
    fs::write(&body_path, b"bad").expect("corrupt body");
    let audit = store.verify_blobs().expect("audit corrupt");
    assert!(!audit.is_healthy());
    assert_eq!(audit.missing, vec![hash1.clone()]);
    assert_eq!(audit.corrupt, vec![body_hash.clone()]);
    let report_corrupt = store.storage_report().expect("report corrupt");
    assert_eq!(report_corrupt.body_bytes, 3);
    assert_eq!(report_corrupt.raw_bytes, raw2.len() as u64);

    // Corrupt raw blob also detected.
    fs::write(store.blobs().path_for(&hash2).expect("path2"), b"xx").expect("corrupt raw2");
    let audit = store.verify_blobs().expect("audit raw2 corrupt");
    assert_eq!(audit.missing, vec![hash1.clone()]);
    assert!(audit.corrupt.contains(&hash2));
    assert!(audit.corrupt.contains(&body_hash));
}

#[test]
fn from_parsed_serde_and_retention_are_deterministic() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let raw = raw_message(
        "parsed@test.invalid",
        "[SA3#900] Parsed subject",
        "Parsed body.",
    );
    let parsed = RawMailMessage::new(
        MailSourceKind::Eml,
        "synthetic-source",
        "parsed.eml",
        None,
        raw,
    )
    .into_parsed(&MailParseOptions::default());
    assert!(parsed.parse_errors.is_empty());

    let subject_tag = SubjectMeetingTag {
        raw: "[SA3#900]".to_owned(),
        canonical: "SA3#900".to_owned(),
        ordinal: 0,
        start: 0,
        end: 9,
        first: true,
    };
    let tags = tags_from_subject(&[subject_tag]);
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].norm, "SA3#900");
    assert!(tags[0].is_first);

    let new = NewCentralMessage::from_parsed(
        &parsed,
        tags,
        "source-parsed",
        "parsed.eml",
        Some("parsed.eml".to_owned()),
        "2026-10-12T10:00:00Z",
        "2026-10-12T10:00:01Z",
    );
    let stored = store.insert_message(new).expect("insert parsed");
    assert!(stored.created);
    assert_eq!(stored.tags_count, 1);

    let message = store
        .get_message_by_raw_sha256(&stored.raw_sha256)
        .expect("get")
        .expect("message");
    assert_eq!(message.message_id, parsed.message_id);
    assert_eq!(message.subject.as_deref(), Some(parsed.subject.as_str()));
    assert_eq!(
        message.normalized_subject.as_deref(),
        Some(glue_meetings::ingest::mail_subject::normalize_subject(&parsed.subject).as_str())
    );
    assert_eq!(message.from_addr.as_deref(), Some(parsed.from.as_str()));
    assert_eq!(message.to_addrs.as_deref(), Some(parsed.to.as_str()));
    assert_eq!(message.cc_addrs.as_deref(), Some(parsed.cc.as_str()));
    assert_eq!(message.date_utc, parsed.date_utc);
    assert_eq!(message.references, parsed.references);
    assert_eq!(message.in_reply_to, parsed.in_reply_to);
    assert_eq!(message.parse_status, "ok");
    assert_eq!(message.size_bytes, parsed.raw.len() as u64);
    assert_eq!(message.ingested_at, "2026-10-12T10:00:01Z");
    let body_hash = message.body_sha256.clone().expect("body hash");
    assert_eq!(
        store.blobs().read(&body_hash).expect("body blob"),
        parsed.body.as_bytes()
    );

    // DB stores metadata/hashes only, never raw MIME or body bytes.
    let conn = store.connect_read_only().expect("read-only");
    let mut stmt = conn
        .prepare("PRAGMA table_info(mail_messages)")
        .expect("table info");
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .expect("columns")
        .map(|row| row.expect("column"))
        .collect();
    assert!(!columns.iter().any(|column| column == "raw_bytes"));
    assert!(!columns.iter().any(|column| column == "body_text"));
    assert!(columns.iter().any(|column| column == "raw_sha256"));
    assert!(columns.iter().any(|column| column == "body_sha256"));

    // Deterministic serde roundtrip and stable field ordering.
    let message_json: serde_json::Value = serde_json::to_value(&message).expect("message serde");
    assert_eq!(
        message_json["references"],
        json!(["root@test.invalid", "parent@test.invalid"])
    );
    assert!(!message_json.to_string().contains("Parsed body."));
    assert_eq!(
        serde_json::from_value::<glue_meetings::mail::store::CentralMessage>(message_json)
            .expect("message roundtrip"),
        message
    );

    let report = store.storage_report().expect("report");
    let expected_raw_bytes = parsed.raw.len() as u64;
    let expected_body_bytes = parsed.body.len() as u64;
    let expected_report_json = format!(
        "{{\"messages\":1,\"tags\":1,\"occurrences\":1,\"raw_blobs\":1,\"body_blobs\":1,\
         \"raw_bytes\":{expected_raw_bytes},\"body_bytes\":{expected_body_bytes},\
         \"total_blob_bytes\":{},\"sources\":0,\"source_files\":0}}",
        expected_raw_bytes + expected_body_bytes
    );
    let report_json = serde_json::to_string(&report).expect("report serde");
    assert_eq!(report_json, expected_report_json);
    assert_eq!(
        serde_json::from_str::<StorageReport>(&report_json).expect("report roundtrip"),
        report
    );

    let stored_json = serde_json::to_string(&stored).expect("stored serde");
    assert_eq!(
        serde_json::from_str::<glue_meetings::mail::store::StoredMessage>(&stored_json)
            .expect("stored roundtrip"),
        stored
    );

    // Reopen/re-migrate/duplicate occurrence retains all rows.
    drop(store);
    let reopened = open_store(dir.path());
    {
        let conn = schema::open_writable(reopened.db_path()).expect("re-migrate");
        schema::validate_schema(&conn).expect("validated");
        conn.execute_batch("SELECT 1;").expect("noop");
    }
    let dup = reopened
        .insert_message(message_for_retention(&parsed))
        .expect("duplicate occurrence");
    assert!(!dup.created);
    assert_eq!(dup.seq, stored.seq);
    assert_eq!(dup.tags_count, 1);
    let report = reopened.storage_report().expect("report after reopen");
    assert_eq!(report.messages, 1);
    assert_eq!(report.tags, 1);
    assert_eq!(report.occurrences, 2);
    assert_eq!(report.raw_blobs, 1);
    assert_eq!(report.body_blobs, 1);
    assert!(reopened.verify_blobs().expect("audit").is_healthy());
}

fn message_for_retention(
    parsed: &glue_meetings::mail::source::ParsedMailMessage,
) -> NewCentralMessage {
    let tag = SubjectMeetingTag {
        raw: "[SA3#900]".to_owned(),
        canonical: "SA3#900".to_owned(),
        ordinal: 0,
        start: 0,
        end: 9,
        first: true,
    };
    NewCentralMessage::from_parsed(
        parsed,
        tags_from_subject(&[tag]),
        "source-parsed",
        "parsed.eml",
        Some("other-key".to_owned()),
        "2026-10-12T12:00:00Z",
        "2026-10-12T12:00:01Z",
    )
}
