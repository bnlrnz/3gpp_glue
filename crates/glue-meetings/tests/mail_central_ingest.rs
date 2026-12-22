//! Offline tests for central shared mail ingestion (S7-17).
//!
//! All fixtures are synthetic, local, temporary mailboxes; no network or real
//! data is used.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use glue_meetings::mail::blobs::sha256_hex;
use glue_meetings::mail::ingest::{
    CentralIngestError, CentralMailIngestor, MAX_RESULT_DIAGNOSTICS,
};
use glue_meetings::mail::source::{MailScanOptions, MailSourceKind};
use glue_meetings::mail::sources::{
    add_source, get_source, list_enabled_sources, MailSource, MailSourceInput,
};
use glue_meetings::mail::store::{CentralMailStore, CentralMessage, MessageQuery, SourceFileState};
use tempfile::tempdir;

const T0: &str = "2026-10-12T08:00:00Z";
const T1: &str = "2026-10-12T09:00:00Z";
const T2: &str = "2026-10-12T10:00:00Z";
const T3: &str = "2026-10-12T11:00:00Z";
const T4: &str = "2026-10-12T12:00:00Z";
const T5: &str = "2026-10-12T13:00:00Z";
const T6: &str = "2026-10-12T14:00:00Z";

fn open_store(dir: &Path) -> CentralMailStore {
    CentralMailStore::open(dir.join("mail_store")).expect("open central mail store")
}

fn add_named(
    store: &CentralMailStore,
    name: &str,
    kind: MailSourceKind,
    path: &Path,
) -> MailSource {
    add_source(
        store,
        &MailSourceInput::new(name, kind, path.to_string_lossy().into_owned()),
        T0,
    )
    .expect("add source");
    get_source(store, name)
        .expect("get source")
        .expect("source row")
}

fn raw_mail_extra(id: &str, subject: &str, body: &str, extra_headers: &[(&str, &str)]) -> String {
    let mut raw = String::new();
    raw.push_str("From: Alice Example <alice@test.invalid>\n");
    raw.push_str("To: Delegates <delegates@example.invalid>\n");
    raw.push_str("Cc: Observer <observer@example.invalid>\n");
    raw.push_str(&format!("Subject: {subject}\n"));
    raw.push_str("Date: Mon, 12 Oct 2026 09:00:00 +0000\n");
    raw.push_str(&format!("Message-ID: <{id}>\n"));
    for (name, value) in extra_headers {
        raw.push_str(&format!("{name}: {value}\n"));
    }
    raw.push_str("MIME-Version: 1.0\n");
    raw.push_str("Content-Type: text/plain; charset=utf-8\n\n");
    raw.push_str(body);
    if !body.ends_with('\n') {
        raw.push('\n');
    }
    raw
}

fn raw_mail(id: &str, subject: &str, body: &str) -> String {
    raw_mail_extra(id, subject, body, &[])
}

fn mbox_entry(raw: &str) -> String {
    format!("From alice@test.invalid Mon Oct 12 09:00:00 2026\n{raw}")
}

fn write_mbox(path: &Path, raws: &[String]) {
    let mut content = String::new();
    for (index, raw) in raws.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(&mbox_entry(raw));
    }
    fs::write(path, content).expect("write mbox");
}

fn append_mbox(path: &Path, raw: &str) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open mbox for append");
    file.write_all(b"\n").expect("write separator");
    file.write_all(mbox_entry(raw).as_bytes())
        .expect("append mbox entry");
}

fn all_messages(store: &CentralMailStore) -> Vec<CentralMessage> {
    store
        .list_messages(&MessageQuery::new().limit(1000))
        .expect("list messages")
}

fn message_by_id<'a>(messages: &'a [CentralMessage], id: &str) -> &'a CentralMessage {
    messages
        .iter()
        .find(|message| message.message_id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("missing message {id}"))
}

fn exec_sql(store: &CentralMailStore, sql: &str) {
    let conn = store.connect_writable().expect("writable connection");
    conn.execute_batch(sql).expect("execute SQL");
}

#[test]
fn ingests_all_messages_tags_metadata_threading_blobs_and_health() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let mbox_path = temp.path().join("shared.mbox");

    let multi = raw_mail_extra(
        "multi@test.invalid",
        "[SA3#130] [SA2#5] Re: Draft agenda",
        "Multi body.",
        &[
            ("References", "<root@test.invalid> <parent@test.invalid>"),
            ("In-Reply-To", "<parent@test.invalid>"),
        ],
    );
    let untagged = raw_mail("untagged@test.invalid", "Lunch plans", "No tag here.");
    let foreign = raw_mail(
        "foreign@test.invalid",
        "[SA1#7] Other group",
        "Foreign tag body.",
    );
    let recovered = "From: Bob <bob@test.invalid>\n\
        BadHeaderWithoutColon\n\
        Subject: [SA3#130] Recovered\n\
        Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
        Message-ID: <recovered@test.invalid>\n\
        \n\
        Recovered body.\n"
        .to_owned();
    write_mbox(
        &mbox_path,
        &[
            multi.clone(),
            untagged.clone(),
            foreign.clone(),
            recovered.clone(),
        ],
    );
    let source = add_named(&store, "shared-mbox", MailSourceKind::Mbox, &mbox_path);

    let ingestor = CentralMailIngestor::new(&store).with_clock(|| T1.to_owned());
    let result = ingestor.ingest_source(&source).expect("ingest shared mbox");
    assert!(result.success);
    assert!(result.cursor_updated);
    assert_eq!(result.source_name, "shared-mbox");
    assert_eq!(result.kind, MailSourceKind::Mbox);
    assert_eq!(result.path, source.path);
    assert_eq!(result.config_revision, 1);
    assert_eq!(result.examined, 4);
    assert_eq!(result.messages_seen, 4);
    assert_eq!(result.new_messages, 4);
    assert_eq!(result.deduplicated_messages, 0);
    assert_eq!(result.occurrences_added, 4);
    assert_eq!(result.tags_indexed, 4);
    assert_eq!(result.recovered_messages, 1);
    assert_eq!(result.skipped_messages, 0);
    assert_eq!(result.error_count, 0);
    assert_eq!(result.warning_count, 0);
    assert!(result.errors.is_empty());
    assert!(result.warnings.is_empty());

    // Result types are serde-friendly.
    let encoded = serde_json::to_string(&result).expect("serialize result");
    let decoded: glue_meetings::mail::ingest::CentralIngestResult =
        serde_json::from_str(&encoded).expect("deserialize result");
    assert_eq!(decoded, result);

    let report = store.storage_report().expect("storage report");
    assert_eq!(report.messages, 4);
    assert_eq!(report.tags, 4);
    assert_eq!(report.occurrences, 4);
    assert_eq!(report.raw_blobs, 4);
    assert_eq!(report.body_blobs, 4);
    assert_eq!(report.sources, 1);
    assert_eq!(report.source_files, 1);

    let messages = all_messages(&store);
    assert_eq!(messages.len(), 4);
    let multi_msg = message_by_id(&messages, "multi@test.invalid");
    assert_eq!(
        multi_msg.subject.as_deref(),
        Some("[SA3#130] [SA2#5] Re: Draft agenda")
    );
    assert_eq!(
        multi_msg.normalized_subject.as_deref(),
        Some("[sa3#130] [sa2#5] re: draft agenda")
    );
    assert_eq!(
        multi_msg.from_addr.as_deref(),
        Some("Alice Example <alice@test.invalid>")
    );
    assert_eq!(
        multi_msg.to_addrs.as_deref(),
        Some("Delegates <delegates@example.invalid>")
    );
    assert_eq!(
        multi_msg.cc_addrs.as_deref(),
        Some("Observer <observer@example.invalid>")
    );
    assert_eq!(
        multi_msg.date_utc.as_deref(),
        Some("2026-10-12T09:00:00.000000Z")
    );
    assert_eq!(
        multi_msg.references,
        vec!["root@test.invalid", "parent@test.invalid"]
    );
    assert_eq!(
        multi_msg.in_reply_to.as_deref(),
        Some("parent@test.invalid")
    );
    assert_eq!(multi_msg.parse_status, "ok");
    assert_eq!(multi_msg.size_bytes, multi.len() as u64);
    assert_eq!(multi_msg.ingested_at, T1);

    // Raw and body blobs are content-addressed and verified.
    let raw_blob = store
        .blobs()
        .read(&multi_msg.raw_sha256)
        .expect("read raw blob");
    assert_eq!(raw_blob, multi.as_bytes());
    let body_hash = multi_msg.body_sha256.as_deref().expect("body hash");
    let body_blob = store.blobs().read(body_hash).expect("read body blob");
    let body_text = String::from_utf8(body_blob).expect("body utf8");
    assert!(body_text.contains("Multi body."));

    // Every detected tag is stored in ordinal order, first flag only on 0.
    let tags = store
        .list_tags(&multi_msg.raw_sha256)
        .expect("list multi tags");
    assert_eq!(tags.len(), 2);
    assert_eq!(tags[0].tag_raw, "SA3#130");
    assert_eq!(tags[0].tag_norm, "SA3#130");
    assert_eq!(tags[0].ordinal, 0);
    assert!(tags[0].is_first);
    assert_eq!(tags[1].tag_raw, "SA2#5");
    assert_eq!(tags[1].tag_norm, "SA2#5");
    assert_eq!(tags[1].ordinal, 1);
    assert!(!tags[1].is_first);

    let untagged_msg = message_by_id(&messages, "untagged@test.invalid");
    assert!(store
        .list_tags(&untagged_msg.raw_sha256)
        .expect("untagged tags")
        .is_empty());
    assert_eq!(untagged_msg.parse_status, "ok");

    let foreign_msg = message_by_id(&messages, "foreign@test.invalid");
    let foreign_tags = store
        .list_tags(&foreign_msg.raw_sha256)
        .expect("foreign tags");
    assert_eq!(foreign_tags.len(), 1);
    assert_eq!(foreign_tags[0].tag_norm, "SA1#7");
    assert!(foreign_tags[0].is_first);

    let recovered_msg = message_by_id(&messages, "recovered@test.invalid");
    assert_eq!(recovered_msg.parse_status, "recovered");
    let recovered_tags = store
        .list_tags(&recovered_msg.raw_sha256)
        .expect("recovered tags");
    assert_eq!(recovered_tags.len(), 1);
    assert_eq!(recovered_tags[0].tag_norm, "SA3#130");
    let recovered_body = store
        .blobs()
        .read(recovered_msg.body_sha256.as_deref().expect("body hash"))
        .expect("read recovered body");
    assert!(String::from_utf8_lossy(&recovered_body).contains("Recovered body."));

    // Occurrences carry source/file/message keys and the batch timestamp.
    let occurrences = store
        .list_occurrences_after(None, 0, 100)
        .expect("list occurrences");
    assert_eq!(occurrences.len(), 4);
    for occurrence in &occurrences {
        assert_eq!(occurrence.source_name, "shared-mbox");
        assert_eq!(occurrence.file_key, "shared.mbox");
        assert!(occurrence
            .message_key
            .as_deref()
            .is_some_and(|key| key.starts_with("shared.mbox@")));
        assert_eq!(occurrence.discovered_at, T1);
    }

    // Durable cursor and source health both use the batch timestamp.
    let cursor = store
        .get_source_file("shared-mbox", "shared.mbox")
        .expect("get cursor")
        .expect("cursor row");
    assert_eq!(cursor.updated_at, T1);
    assert_eq!(
        cursor.last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );
    assert_eq!(cursor.status, "ok");
    assert_eq!(cursor.error, None);

    let health = get_source(&store, "shared-mbox")
        .expect("get source")
        .expect("source row");
    assert_eq!(health.last_scan_at.as_deref(), Some(T1));
    assert_eq!(health.last_success_at.as_deref(), Some(T1));
    assert_eq!(health.last_error, None);
}

#[test]
fn deduplicates_raw_and_body_across_files_sources_and_replays_idempotently() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());

    let raw_one = raw_mail("shared@test.invalid", "[SA3#130] Shared", "Shared body.");
    let raw_two = raw_mail(
        "shared-two@test.invalid",
        "[SA2#5] Different raw same body",
        "Shared body.",
    );

    let eml_root = temp.path().join("eml");
    fs::create_dir_all(eml_root.join("sub")).expect("create eml tree");
    fs::write(eml_root.join("one.eml"), raw_one.as_bytes()).expect("write one.eml");
    fs::write(eml_root.join("sub").join("two.eml"), raw_one.as_bytes()).expect("write nested eml");
    fs::write(eml_root.join("three.eml"), raw_two.as_bytes()).expect("write three.eml");

    let mbox_path = temp.path().join("shared.mbox");
    write_mbox(&mbox_path, std::slice::from_ref(&raw_one));

    add_named(&store, "eml-src", MailSourceKind::Eml, &eml_root);
    add_named(&store, "mbox-src", MailSourceKind::Mbox, &mbox_path);

    let ingestor = CentralMailIngestor::new(&store).with_clock(|| T1.to_owned());
    let batch = ingestor.ingest_all_enabled().expect("ingest all enabled");
    assert!(batch.all_succeeded);
    assert_eq!(batch.sources_processed, 2);
    assert_eq!(batch.sources_succeeded, 2);
    assert_eq!(batch.sources_failed, 0);
    assert_eq!(
        batch
            .results
            .iter()
            .map(|result| result.source_name.as_str())
            .collect::<Vec<_>>(),
        vec!["eml-src", "mbox-src"]
    );

    let eml_result = &batch.results[0];
    assert_eq!(eml_result.examined, 3);
    assert_eq!(eml_result.new_messages, 2);
    assert_eq!(eml_result.deduplicated_messages, 1);
    assert_eq!(eml_result.occurrences_added, 3);
    assert_eq!(eml_result.tags_indexed, 2);

    let mbox_result = &batch.results[1];
    assert_eq!(mbox_result.examined, 1);
    assert_eq!(mbox_result.new_messages, 0);
    assert_eq!(mbox_result.deduplicated_messages, 1);
    assert_eq!(mbox_result.occurrences_added, 1);
    assert_eq!(mbox_result.tags_indexed, 0);

    assert_eq!(batch.new_messages, 2);
    assert_eq!(batch.deduplicated_messages, 2);
    assert_eq!(batch.occurrences_added, 4);
    assert_eq!(batch.tags_indexed, 2);

    let report = store.storage_report().expect("storage report");
    assert_eq!(report.messages, 2);
    assert_eq!(report.tags, 2);
    assert_eq!(report.occurrences, 4);
    // Two distinct raw MIME blobs, but both messages share one body blob.
    assert_eq!(report.raw_blobs, 2);
    assert_eq!(report.body_blobs, 1);
    let audit = store.verify_blobs().expect("blob audit");
    assert!(audit.is_healthy());
    assert!(audit.unreferenced.is_empty());

    let messages = all_messages(&store);
    let shared = message_by_id(&messages, "shared@test.invalid");
    assert_eq!(shared.ingested_at, T1);
    let shared_occurrences = store
        .list_occurrences_for_message(&shared.raw_sha256)
        .expect("occurrences for shared");
    let mut pairs: Vec<(String, String)> = shared_occurrences
        .iter()
        .map(|occurrence| (occurrence.source_name.clone(), occurrence.file_key.clone()))
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("eml-src".to_owned(), "one.eml".to_owned()),
            ("eml-src".to_owned(), "sub/two.eml".to_owned()),
            ("mbox-src".to_owned(), "shared.mbox".to_owned()),
        ]
    );

    // Unchanged incremental rescan emits nothing and updates health/cursors.
    let second = CentralMailIngestor::new(&store).with_clock(|| T2.to_owned());
    let unchanged = second
        .ingest_named("mbox-src")
        .expect("unchanged mbox rescan");
    assert!(unchanged.success);
    assert_eq!(unchanged.examined, 0);
    assert_eq!(unchanged.new_messages, 0);
    assert_eq!(unchanged.deduplicated_messages, 0);
    assert_eq!(unchanged.occurrences_added, 0);
    assert_eq!(unchanged.unchanged_files, 1);
    assert_eq!(
        get_source(&store, "mbox-src")
            .expect("get source")
            .expect("row")
            .last_success_at
            .as_deref(),
        Some(T2)
    );

    // Replaying the same source/file/message occurrences is idempotent: force
    // a replay by dropping the EML cursor rows (as after an interrupted commit
    // before cursor persistence).
    exec_sql(
        &store,
        "DELETE FROM mail_source_files WHERE source_name = 'eml-src';",
    );
    let replay = second.ingest_named("eml-src").expect("replayed eml ingest");
    assert_eq!(replay.examined, 3);
    assert_eq!(replay.new_messages, 0);
    assert_eq!(replay.deduplicated_messages, 3);
    assert_eq!(replay.occurrences_added, 0);
    assert_eq!(replay.tags_indexed, 0);
    let after_replay = store.storage_report().expect("storage report");
    assert_eq!(after_replay.messages, 2);
    assert_eq!(after_replay.tags, 2);
    assert_eq!(after_replay.occurrences, 4);
    assert_eq!(
        store
            .list_tags(&shared.raw_sha256)
            .expect("tags after replay")
            .len(),
        1
    );
}

#[test]
fn incremental_mbox_append_truncate_rotate_and_missing_path_health() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let mbox_path = temp.path().join("mail.mbox");
    let raw1 = raw_mail("one@test.invalid", "[SA3#130] One", "Body one.");
    let raw2 = raw_mail("two@test.invalid", "[SA3#130] Two", "Body two.");
    let raw3 = raw_mail("three@test.invalid", "[SA3#130] Three", "Body three.");
    let raw4 = raw_mail("four@test.invalid", "[SA3#130] Four", "Body four.");
    write_mbox(&mbox_path, &[raw1.clone(), raw2.clone()]);
    let source = add_named(&store, "incremental", MailSourceKind::Mbox, &mbox_path);

    let ingestor = CentralMailIngestor::new(&store).with_clock(|| T1.to_owned());
    let first = ingestor.ingest_source(&source).expect("first ingest");
    assert_eq!(first.examined, 2);
    assert_eq!(first.new_messages, 2);
    assert_eq!(first.occurrences_added, 2);
    let cursor_after_first = store
        .get_source_file("incremental", "mail.mbox")
        .expect("get cursor")
        .expect("cursor");
    assert_eq!(cursor_after_first.updated_at, T1);

    // Append: only the new message is processed.
    append_mbox(&mbox_path, &raw3);
    let appended = CentralMailIngestor::new(&store)
        .with_clock(|| T2.to_owned())
        .ingest_source(&source)
        .expect("append ingest");
    assert_eq!(appended.examined, 1);
    assert_eq!(appended.new_messages, 1);
    assert_eq!(appended.deduplicated_messages, 0);
    assert_eq!(appended.occurrences_added, 1);
    assert_eq!(appended.messages_seen, 1);
    let cursor_after_append = store
        .get_source_file("incremental", "mail.mbox")
        .expect("get cursor")
        .expect("cursor");
    assert_eq!(cursor_after_append.updated_at, T2);
    assert!(cursor_after_append.last_complete_offset > cursor_after_first.last_complete_offset);
    assert_eq!(store.storage_report().expect("report").messages, 3);

    // Truncation of the same inode resets and reprocesses raw1, deduplicating.
    write_mbox(&mbox_path, std::slice::from_ref(&raw1));
    let truncated = CentralMailIngestor::new(&store)
        .with_clock(|| T3.to_owned())
        .ingest_source(&source)
        .expect("truncated ingest");
    assert_eq!(truncated.reset_file_count, 1);
    assert_eq!(truncated.reset_files, vec!["mail.mbox".to_owned()]);
    assert_eq!(truncated.examined, 1);
    assert_eq!(truncated.new_messages, 0);
    assert_eq!(truncated.deduplicated_messages, 1);
    assert_eq!(truncated.occurrences_added, 0);
    let report_after_truncate = store.storage_report().expect("report");
    assert_eq!(report_after_truncate.messages, 3);
    assert_eq!(report_after_truncate.occurrences, 3);

    // Rotation to a new inode resets and stores the new raw message.
    let rotated_tmp = temp.path().join("rotated.tmp");
    write_mbox(&rotated_tmp, std::slice::from_ref(&raw4));
    fs::rename(&rotated_tmp, &mbox_path).expect("rotate mbox");
    let rotated = CentralMailIngestor::new(&store)
        .with_clock(|| T4.to_owned())
        .ingest_source(&source)
        .expect("rotated ingest");
    assert_eq!(rotated.reset_file_count, 1);
    assert_eq!(rotated.reset_files, vec!["mail.mbox".to_owned()]);
    assert_eq!(rotated.examined, 1);
    assert_eq!(rotated.new_messages, 1);
    assert_eq!(rotated.occurrences_added, 1);
    let report_after_rotate = store.storage_report().expect("report");
    assert_eq!(report_after_rotate.messages, 4);
    assert_eq!(report_after_rotate.occurrences, 4);
    let cursor_before_missing = store
        .get_source_file("incremental", "mail.mbox")
        .expect("get cursor")
        .expect("cursor");
    assert_eq!(cursor_before_missing.updated_at, T4);

    // Missing source path: health error recorded, cursors and rows unchanged.
    fs::remove_file(&mbox_path).expect("remove mbox");
    let ingestor_t5 = CentralMailIngestor::new(&store).with_clock(|| T5.to_owned());
    let error = ingestor_t5
        .ingest_source(&source)
        .expect_err("missing path must fail");
    assert!(
        matches!(error, CentralIngestError::Source(_)),
        "error: {error}"
    );
    let health = get_source(&store, "incremental")
        .expect("get source")
        .expect("source row");
    assert_eq!(health.last_scan_at.as_deref(), Some(T5));
    assert_eq!(health.last_success_at.as_deref(), Some(T4));
    assert!(health
        .last_error
        .as_deref()
        .is_some_and(|message| message.contains("not found")));
    let cursor_after_missing = store
        .get_source_file("incremental", "mail.mbox")
        .expect("get cursor")
        .expect("cursor");
    assert_eq!(cursor_after_missing, cursor_before_missing);
    let report_after_missing = store.storage_report().expect("report");
    assert_eq!(report_after_missing.messages, 4);
    assert_eq!(report_after_missing.occurrences, 4);
}

#[test]
fn eml_deleted_file_cursor_cleanup_and_missing_root_health() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let eml_root = temp.path().join("eml");
    fs::create_dir_all(eml_root.join("nested")).expect("create eml root");
    let raw1 = raw_mail("eml-one@test.invalid", "[SA3#130] One", "Eml one.");
    let raw2 = raw_mail("eml-two@test.invalid", "[SA3#130] Two", "Eml two.");
    fs::write(eml_root.join("one.eml"), raw1.as_bytes()).expect("write one");
    fs::write(eml_root.join("nested").join("two.eml"), raw2.as_bytes()).expect("write two");
    let source = add_named(&store, "eml-tree", MailSourceKind::Eml, &eml_root);

    let first = CentralMailIngestor::new(&store)
        .with_clock(|| T1.to_owned())
        .ingest_source(&source)
        .expect("first eml ingest");
    assert_eq!(first.examined, 2);
    assert_eq!(first.new_messages, 2);
    assert_eq!(store.list_source_files("eml-tree").expect("rows").len(), 2);

    // Deleting a file removes only its cursor row; central mail is retained.
    fs::remove_file(eml_root.join("nested").join("two.eml")).expect("delete nested eml");
    let second = CentralMailIngestor::new(&store)
        .with_clock(|| T2.to_owned())
        .ingest_source(&source)
        .expect("deleted eml ingest");
    assert_eq!(second.examined, 0);
    assert_eq!(second.unchanged_files, 1);
    let keys: Vec<String> = store
        .list_source_files("eml-tree")
        .expect("rows")
        .into_iter()
        .map(|row| row.file_key)
        .collect();
    assert_eq!(keys, vec!["one.eml".to_owned()]);
    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 2);
    assert_eq!(report.occurrences, 2);

    // Missing EML root records health error and preserves existing cursors.
    let cursor_before = store
        .list_source_files("eml-tree")
        .expect("rows")
        .into_iter()
        .next()
        .expect("cursor row");
    fs::remove_dir_all(&eml_root).expect("remove eml root");
    let error = CentralMailIngestor::new(&store)
        .with_clock(|| T3.to_owned())
        .ingest_source(&source)
        .expect_err("missing eml root must fail");
    assert!(
        matches!(error, CentralIngestError::Source(_)),
        "error: {error}"
    );
    let health = get_source(&store, "eml-tree")
        .expect("get source")
        .expect("source row");
    assert_eq!(health.last_scan_at.as_deref(), Some(T3));
    assert_eq!(health.last_success_at.as_deref(), Some(T2));
    assert!(health.last_error.is_some());
    let cursor_after = store
        .list_source_files("eml-tree")
        .expect("rows")
        .into_iter()
        .next()
        .expect("cursor row");
    assert_eq!(cursor_after, cursor_before);
}

#[test]
fn oversize_messages_are_skipped_and_recorded_without_aborting_source() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let mbox_path = temp.path().join("oversize.mbox");
    let small = raw_mail("small@test.invalid", "[SA3#130] Small", "ok");
    let huge = raw_mail("huge@test.invalid", "[SA3#130] Huge", &"x".repeat(600));
    assert!(small.len() < 450);
    assert!(huge.len() > 450);
    write_mbox(&mbox_path, &[small, huge]);
    let source = add_named(&store, "oversize", MailSourceKind::Mbox, &mbox_path);
    let mut options = MailScanOptions::default();
    options.parse.max_message_bytes = 450;

    let result = CentralMailIngestor::new(&store)
        .with_options(options)
        .with_clock(|| T1.to_owned())
        .ingest_source(&source)
        .expect("oversize scan still ingests small message");
    assert!(result.success);
    assert!(result.cursor_updated);
    assert_eq!(result.examined, 1);
    assert_eq!(result.new_messages, 1);
    assert_eq!(result.skipped_messages, 1);
    assert_eq!(result.error_count, 1);
    assert_eq!(result.errors.len(), 1);
    assert!(result.errors[0].contains("max_message_bytes"));
    assert_eq!(store.storage_report().expect("report").messages, 1);

    // The cursor advanced past the skipped message and records its diagnostic.
    let cursor = store
        .get_source_file("oversize", "oversize.mbox")
        .expect("get cursor")
        .expect("cursor row");
    assert_eq!(
        cursor.last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );
    assert_eq!(cursor.status, "error");
    assert!(cursor
        .error
        .as_deref()
        .is_some_and(|error| error.contains("max_message_bytes")));
    let health = get_source(&store, "oversize")
        .expect("get source")
        .expect("source row");
    assert_eq!(health.last_scan_at.as_deref(), Some(T1));
    assert_eq!(health.last_success_at.as_deref(), Some(T1));
    assert_eq!(health.last_error, None);
}

#[test]
fn diagnostic_lists_are_bounded_and_counted() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let mbox_path = temp.path().join("many-oversize.mbox");
    let mut raws = Vec::new();
    for index in 0..(MAX_RESULT_DIAGNOSTICS + 6) {
        raws.push(raw_mail(
            &format!("huge-{index}@test.invalid"),
            "[SA3#130] Huge",
            &"y".repeat(500),
        ));
    }
    write_mbox(&mbox_path, &raws);
    let source = add_named(&store, "bounded", MailSourceKind::Mbox, &mbox_path);
    let mut options = MailScanOptions::default();
    options.parse.max_message_bytes = 300;

    let result = CentralMailIngestor::new(&store)
        .with_options(options)
        .with_clock(|| T1.to_owned())
        .ingest_source(&source)
        .expect("bounded diagnostics scan");
    assert_eq!(result.examined, 0);
    assert_eq!(result.skipped_messages, MAX_RESULT_DIAGNOSTICS + 6);
    assert_eq!(result.error_count, MAX_RESULT_DIAGNOSTICS + 6);
    assert_eq!(result.errors.len(), MAX_RESULT_DIAGNOSTICS);
    assert_eq!(
        result.warnings.len(),
        result.warning_count.min(MAX_RESULT_DIAGNOSTICS)
    );
    assert_eq!(store.storage_report().expect("report").messages, 0);
}

#[test]
fn atomic_rollback_on_message_and_cursor_failure_and_orphan_blob_audit() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let mbox_path = temp.path().join("atomic.mbox");
    let raw1 = raw_mail("msg-1@test.invalid", "[SA3#130] First", "First body.");
    let raw2 = raw_mail("msg-2@test.invalid", "[SA3#130] Second", "Second body.");
    write_mbox(&mbox_path, &[raw1.clone(), raw2.clone()]);
    let source = add_named(&store, "atomic", MailSourceKind::Mbox, &mbox_path);

    // Force failure on the second message insert after the first row and tags
    // were inserted in the transaction.
    exec_sql(
        &store,
        "CREATE TRIGGER fail_second_message
         BEFORE INSERT ON mail_messages
         WHEN NEW.message_id = 'msg-2@test.invalid'
         BEGIN
             SELECT RAISE(ABORT, 'forced message failure');
         END;",
    );
    let ingestor_t1 = CentralMailIngestor::new(&store).with_clock(|| T1.to_owned());
    let error = ingestor_t1
        .ingest_source(&source)
        .expect_err("forced message failure must abort");
    assert!(
        matches!(
            error,
            CentralIngestError::Sqlite(_) | CentralIngestError::Store(_)
        ),
        "error: {error}"
    );
    assert!(error.to_string().contains("forced message failure"));

    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 0);
    assert_eq!(report.tags, 0);
    assert_eq!(report.occurrences, 0);
    assert_eq!(report.source_files, 0);
    assert!(store.list_source_files("atomic").expect("rows").is_empty());

    // Blobs were published before the transaction and remain valid but
    // unreferenced; the audit reports them.
    let audit = store.verify_blobs().expect("blob audit");
    assert!(audit.is_healthy());
    assert_eq!(audit.referenced_raw, 0);
    assert_eq!(audit.referenced_body, 0);
    assert_eq!(audit.unreferenced.len(), 4);
    assert!(audit.unreferenced.contains(&sha256_hex(raw1.as_bytes())));
    assert!(audit.unreferenced.contains(&sha256_hex(raw2.as_bytes())));

    let health = get_source(&store, "atomic")
        .expect("get source")
        .expect("source row");
    assert_eq!(health.last_scan_at.as_deref(), Some(T1));
    assert_eq!(health.last_success_at, None);
    assert!(health
        .last_error
        .as_deref()
        .is_some_and(|message| message.contains("forced message failure")));

    // Dropping the trigger allows the replay to store everything and make the
    // orphan blobs referenced.
    exec_sql(&store, "DROP TRIGGER fail_second_message;");
    let recovered = CentralMailIngestor::new(&store)
        .with_clock(|| T2.to_owned())
        .ingest_source(&source)
        .expect("replay after rollback");
    assert_eq!(recovered.examined, 2);
    assert_eq!(recovered.new_messages, 2);
    assert_eq!(recovered.occurrences_added, 2);
    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 2);
    assert_eq!(report.tags, 2);
    assert_eq!(report.occurrences, 2);
    let audit = store.verify_blobs().expect("blob audit");
    assert!(audit.is_healthy());
    assert!(audit.unreferenced.is_empty());

    // Force cursor update failure on a fresh source: messages/tags/occurrences
    // must roll back with the cursor.
    let raw3 = raw_mail("msg-3@test.invalid", "[SA3#130] Third", "Third body.");
    let cursor_path = temp.path().join("cursor-fail.mbox");
    write_mbox(&cursor_path, std::slice::from_ref(&raw3));
    add_named(&store, "cursor-fail", MailSourceKind::Mbox, &cursor_path);
    exec_sql(
        &store,
        "CREATE TRIGGER fail_cursor
         BEFORE INSERT ON mail_source_files
         BEGIN
             SELECT RAISE(ABORT, 'forced cursor failure');
         END;",
    );
    let error = CentralMailIngestor::new(&store)
        .with_clock(|| T3.to_owned())
        .ingest_named("cursor-fail")
        .expect_err("forced cursor failure must abort");
    assert!(error.to_string().contains("forced cursor failure"));

    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 2);
    assert_eq!(report.tags, 2);
    assert_eq!(report.occurrences, 2);
    assert!(store
        .list_source_files("cursor-fail")
        .expect("rows")
        .is_empty());
    let audit = store.verify_blobs().expect("blob audit");
    assert!(audit.is_healthy());
    assert_eq!(audit.unreferenced.len(), 2);
    assert!(audit.unreferenced.contains(&sha256_hex(raw3.as_bytes())));
    let health = get_source(&store, "cursor-fail")
        .expect("get source")
        .expect("source row");
    assert_eq!(health.last_scan_at.as_deref(), Some(T3));
    assert_eq!(health.last_success_at, None);
    assert!(health
        .last_error
        .as_deref()
        .is_some_and(|message| message.contains("forced cursor failure")));

    exec_sql(&store, "DROP TRIGGER fail_cursor;");
    let recovered = CentralMailIngestor::new(&store)
        .with_clock(|| T4.to_owned())
        .ingest_named("cursor-fail")
        .expect("cursor failure replay");
    assert_eq!(recovered.new_messages, 1);
    assert_eq!(recovered.occurrences_added, 1);
    let report = store.storage_report().expect("report");
    assert_eq!(report.messages, 3);
    assert_eq!(report.occurrences, 3);
    assert!(store
        .verify_blobs()
        .expect("blob audit")
        .unreferenced
        .is_empty());
}

#[test]
fn ingest_all_enabled_continues_past_failures_and_named_selection_work() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());

    let good_path = temp.path().join("zeta.mbox");
    let raw = raw_mail("good@test.invalid", "[SA3#130] Good", "Good body.");
    write_mbox(&good_path, std::slice::from_ref(&raw));
    let missing_path = temp.path().join("does-not-exist.mbox");
    let disabled_path = temp.path().join("disabled.mbox");

    // Add in non-sorted order; results must be sorted by source name.
    add_named(&store, "zeta-good", MailSourceKind::Mbox, &good_path);
    add_named(&store, "alpha-missing", MailSourceKind::Mbox, &missing_path);
    add_source(
        &store,
        &MailSourceInput::new(
            "beta-disabled",
            MailSourceKind::Mbox,
            disabled_path.to_string_lossy().into_owned(),
        )
        .with_enabled(false),
        T0,
    )
    .expect("add disabled source");

    let ingestor = CentralMailIngestor::new(&store).with_clock(|| T6.to_owned());
    let batch = ingestor
        .ingest_all_enabled()
        .expect("ingest all enabled batch");
    assert!(!batch.all_succeeded);
    assert_eq!(batch.sources_processed, 2);
    assert_eq!(batch.sources_succeeded, 1);
    assert_eq!(batch.sources_failed, 1);
    assert_eq!(batch.new_messages, 1);
    assert_eq!(batch.occurrences_added, 1);
    assert_eq!(batch.error_count, 1);
    assert_eq!(batch.errors.len(), 1);
    assert!(batch.errors[0].contains("alpha-missing"));
    assert_eq!(
        batch
            .results
            .iter()
            .map(|result| result.source_name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha-missing", "zeta-good"]
    );
    let failed = &batch.results[0];
    assert!(!failed.success);
    assert!(!failed.cursor_updated);
    assert_eq!(failed.errors.len(), 1);
    assert!(failed.errors[0].contains("not found"));
    let succeeded = &batch.results[1];
    assert!(succeeded.success);
    assert!(succeeded.cursor_updated);
    assert_eq!(succeeded.new_messages, 1);
    assert_eq!(succeeded.config_revision, 1);

    // Disabled sources are excluded from automatic ingestion.
    assert_eq!(
        list_enabled_sources(&store)
            .expect("enabled sources")
            .into_iter()
            .map(|source| source.name)
            .collect::<Vec<_>>(),
        vec!["alpha-missing".to_owned(), "zeta-good".to_owned()]
    );

    // Failure and success health are recorded independently.
    let missing_health = get_source(&store, "alpha-missing")
        .expect("get source")
        .expect("row");
    assert_eq!(missing_health.last_scan_at.as_deref(), Some(T6));
    assert_eq!(missing_health.last_success_at, None);
    assert!(missing_health.last_error.is_some());
    let good_health = get_source(&store, "zeta-good")
        .expect("get source")
        .expect("row");
    assert_eq!(good_health.last_scan_at.as_deref(), Some(T6));
    assert_eq!(good_health.last_success_at.as_deref(), Some(T6));
    assert_eq!(good_health.last_error, None);

    // Specific named source and resolved selections.
    let named = ingestor
        .ingest_named("zeta-good")
        .expect("named unchanged source");
    assert!(named.success);
    assert_eq!(named.examined, 0);
    assert_eq!(named.unchanged_files, 1);
    let error = ingestor
        .ingest_named("unknown-source")
        .expect_err("unknown source");
    assert!(matches!(error, CentralIngestError::UnknownSource { .. }));

    let selected = ingestor
        .ingest_selection(&["zeta-good".to_owned()])
        .expect("explicit selection");
    assert_eq!(selected.results.len(), 1);
    assert_eq!(selected.results[0].source_name, "zeta-good");

    let all_selected = ingestor.ingest_selection(&[]).expect("empty selection");
    assert_eq!(all_selected.results.len(), 2);
    assert_eq!(all_selected.results[0].source_name, "alpha-missing");
    assert_eq!(all_selected.results[1].source_name, "zeta-good");

    let disabled_error = ingestor
        .ingest_selection(&["beta-disabled".to_owned()])
        .expect_err("disabled selection must fail");
    assert!(matches!(
        disabled_error,
        CentralIngestError::SourceConfig(_)
    ));

    // Invalid injected timestamps fail before touching store state.
    let source = get_source(&store, "zeta-good")
        .expect("get source")
        .expect("row");
    let before = source.last_scan_at.clone();
    let error = ingestor
        .ingest_source_at(&source, "not-a-timestamp")
        .expect_err("invalid timestamp");
    assert!(matches!(
        error,
        CentralIngestError::InvalidTimestamp { field: "now", .. }
    ));
    let after = get_source(&store, "zeta-good")
        .expect("get source")
        .expect("row");
    assert_eq!(after.last_scan_at, before);

    // Source health rows do not carry raw message bytes.
    let health = get_source(&store, "alpha-missing")
        .expect("get source")
        .expect("row");
    let last_error = health.last_error.expect("error text");
    assert!(!last_error.contains("Good body."));
    assert!(last_error.len() <= 4096);
}

#[test]
fn cursor_rows_keep_per_file_error_diagnostics_bounded() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let eml_root = temp.path().join("eml-errors");
    fs::create_dir_all(&eml_root).expect("create root");
    let huge = raw_mail("huge@test.invalid", "[SA3#130] Huge", &"z".repeat(600));
    fs::write(eml_root.join("huge.eml"), huge.as_bytes()).expect("write huge eml");
    let source = add_named(&store, "eml-errors", MailSourceKind::Eml, &eml_root);
    let mut options = MailScanOptions::default();
    options.parse.max_message_bytes = 300;

    let result = CentralMailIngestor::new(&store)
        .with_options(options)
        .with_clock(|| T1.to_owned())
        .ingest_source(&source)
        .expect("eml oversize scan");
    assert_eq!(result.examined, 0);
    assert_eq!(result.error_count, 1);
    let cursor: SourceFileState = store
        .get_source_file("eml-errors", "huge.eml")
        .expect("get cursor")
        .expect("cursor row");
    assert_eq!(cursor.status, "oversize");
    assert!(cursor
        .error
        .as_deref()
        .is_some_and(|error| error.contains("max_message_bytes")));
}
