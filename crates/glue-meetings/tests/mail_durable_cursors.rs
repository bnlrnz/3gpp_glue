//! Durable per-file central mail cursors for mbox/EML/Thunderbird (S7-16).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use glue_meetings::mail::blobs::sha256_hex;
use glue_meetings::mail::source::{
    apply_cursor_updates, apply_cursor_updates_tx, cursor_updates_from_outcome, load_source_state,
    scan_durable_source, scan_durable_thunderbird, CursorUpdateBatch, DurableCursorError,
    DurableScanOutcome, MailScanOptions, MailSourceKind, MailSourceState, MailboxState, MboxCursor,
    ScanOutcome, CURSOR_STATUS_DEFERRED, CURSOR_STATUS_ERROR, CURSOR_STATUS_OK,
    CURSOR_STATUS_OVERSIZE, MAIL_STATE_SCHEMA_VERSION, MAX_CURSOR_ERROR_BYTES,
};
use glue_meetings::mail::sources::{add_source, get_source, MailSource, MailSourceInput};
use glue_meetings::mail::store::{
    CentralMailStore, MessageQuery, NewCentralMessage, SourceFileState,
};
use rusqlite::TransactionBehavior;
use tempfile::tempdir;

const T1: &str = "2026-10-12T09:00:00Z";
const T2: &str = "2026-10-12T09:01:00Z";
const T3: &str = "2026-10-12T09:02:00Z";
const T4: &str = "2026-10-12T09:03:00Z";
const T5: &str = "2026-10-12T09:04:00Z";
const T6: &str = "2026-10-12T09:05:00Z";
const T7: &str = "2026-10-12T09:06:00Z";
const T8: &str = "2026-10-12T09:07:00Z";
const T9: &str = "2026-10-12T09:08:00Z";

fn open_store(dir: &Path) -> CentralMailStore {
    CentralMailStore::open(dir.join("mail_store")).expect("open central mail store")
}

fn add_source_with(
    store: &CentralMailStore,
    name: &str,
    kind: MailSourceKind,
    path: &Path,
) -> MailSource {
    add_source(
        store,
        &MailSourceInput::new(name, kind, path.to_string_lossy().into_owned()),
        T1,
    )
    .expect("add source");
    get_source(store, name)
        .expect("get source")
        .expect("source row")
}

fn mbox_message(id: &str, subject: &str, body: &str) -> String {
    format!(
        "From sender@test.invalid Mon Oct 12 09:00:00 2026\n\
         From: Sender <sender@test.invalid>\n\
         To: delegates@example.invalid\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
         Message-ID: <{id}>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         {body}\n"
    )
}

fn write_mbox(path: &Path, messages: &[String]) {
    let mut content = String::new();
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(message);
    }
    fs::write(path, content).expect("write mbox");
}

fn ingest_messages(
    store: &CentralMailStore,
    source_name: &str,
    outcome: &ScanOutcome<MailSourceState>,
    now: &str,
) {
    for message in &outcome.messages {
        let central = NewCentralMessage::from_parsed(
            message,
            Vec::new(),
            source_name,
            message.source_file.clone(),
            Some(message.source_key.clone()),
            now,
            now,
        );
        store
            .insert_message(central)
            .expect("insert central message");
    }
}

fn apply_scan(store: &CentralMailStore, source: &MailSource, scan: &DurableScanOutcome, now: &str) {
    ingest_messages(store, &source.name, &scan.outcome, now);
    apply_cursor_updates(store, &source.name, &scan.updates, now).expect("apply cursors");
}

fn sample_state(source_name: &str, file_key: &str) -> SourceFileState {
    SourceFileState {
        source_name: source_name.to_owned(),
        file_key: file_key.to_owned(),
        inode: Some(42),
        size_bytes: Some(100),
        mtime_ns: Some(1_000),
        prefix_sha256: Some(sha256_hex(
            b"From sender@test.invalid Mon Oct 12 09:00:00 2026\n",
        )),
        last_complete_offset: 40,
        status: CURSOR_STATUS_OK.to_owned(),
        error: None,
        updated_at: T1.to_owned(),
    }
}

fn find_upsert<'a>(batch: &'a CursorUpdateBatch, key: &str) -> &'a SourceFileState {
    batch
        .upserts
        .iter()
        .find(|row| row.file_key == key)
        .unwrap_or_else(|| panic!("missing cursor upsert for {key}"))
}

#[test]
fn durable_mbox_incremental_append_partial_truncate_rotate_and_prefix() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let mbox_path = temp.path().join("sa3.mbox");
    let options = MailScanOptions::default();
    let first_msg = mbox_message("msg-1@test.invalid", "[SA3#900] First", "First body.");
    let second_msg = mbox_message("msg-2@test.invalid", "[SA3#900] Second", "Second body.");
    let third_msg = mbox_message("msg-3@test.invalid", "[SA3#900] Third", "Third body.");
    write_mbox(&mbox_path, &[first_msg, second_msg]);
    let source = add_source_with(&store, "mbox-src", MailSourceKind::Mbox, &mbox_path);

    // First durable scan: messages and pending cursor updates, nothing stored yet.
    let first = scan_durable_source(&store, &source, &options, T1).expect("first durable scan");
    assert_eq!(first.outcome.messages.len(), 2);
    assert!(store
        .list_source_files("mbox-src")
        .expect("rows")
        .is_empty());
    assert_eq!(first.updates.upserts.len(), 1);
    assert!(first.updates.deletes.is_empty());
    let file_len = fs::metadata(&mbox_path).expect("metadata").len();
    let row = find_upsert(&first.updates, "sa3.mbox");
    assert_eq!(row.source_name, "mbox-src");
    assert_eq!(row.status, CURSOR_STATUS_OK);
    assert_eq!(row.error, None);
    assert_eq!(row.updated_at, T1);
    assert_eq!(row.last_complete_offset, file_len);
    assert_eq!(row.size_bytes, Some(file_len));
    assert_eq!(
        row.prefix_sha256
            .as_ref()
            .map(String::len)
            .unwrap_or_default(),
        64
    );
    assert!(row.inode.is_some());

    apply_scan(&store, &source, &first, T1);
    assert_eq!(
        store.get_source_file("mbox-src", "sa3.mbox").expect("get"),
        Some(row.clone())
    );
    let loaded = load_source_state(&store, "mbox-src", MailSourceKind::Mbox, &mbox_path)
        .expect("load state");
    assert!(
        loaded.warnings.is_empty(),
        "warnings: {:?}",
        loaded.warnings
    );
    let MailSourceState::Mbox(mailbox) = loaded.state else {
        panic!("expected mbox state");
    };
    let cursor = mailbox.files.get("sa3.mbox").expect("cursor");
    assert!(cursor.reached_eof);
    assert_eq!(cursor.dev, None);
    assert!(cursor.inode.is_some());
    assert_eq!(cursor.last_complete_offset, file_len);

    // Second scan unchanged skips messages but emits deterministic updates.
    let second = scan_durable_source(&store, &source, &options, T2).expect("unchanged scan");
    assert!(second.outcome.messages.is_empty());
    assert_eq!(second.outcome.unchanged_files, 1);
    let unchanged = find_upsert(&second.updates, "sa3.mbox");
    assert_eq!(unchanged.last_complete_offset, file_len);
    assert_eq!(unchanged.status, CURSOR_STATUS_OK);
    assert_eq!(unchanged.error, None);
    assert_eq!(unchanged.updated_at, T2);
    apply_cursor_updates(&store, "mbox-src", &second.updates, T2).expect("apply unchanged");
    assert_eq!(
        store
            .get_source_file("mbox-src", "sa3.mbox")
            .expect("get")
            .expect("row")
            .updated_at,
        T2
    );

    // Append a complete message; only the new one is emitted.
    {
        let mut file = OpenOptions::new().append(true).open(&mbox_path).unwrap();
        write!(file, "\n{third_msg}").unwrap();
    }
    let appended = scan_durable_source(&store, &source, &options, T3).expect("append scan");
    assert_eq!(appended.outcome.messages.len(), 1);
    assert_eq!(
        appended.outcome.messages[0].message_id.as_deref(),
        Some("msg-3@test.invalid")
    );
    apply_scan(&store, &source, &appended, T3);
    let appended_len = fs::metadata(&mbox_path).expect("metadata").len();
    let appended_row = store
        .get_source_file("mbox-src", "sa3.mbox")
        .expect("get")
        .expect("row");
    assert_eq!(appended_row.last_complete_offset, appended_len);
    assert_eq!(appended_row.updated_at, T3);

    // Incomplete trailing message is deferred with reached_eof = false round-trip.
    let partial_header = "\nFrom sender@test.invalid Mon Oct 12 09:00:00 2026\n\
        From: Sender <sender@test.invalid>\n\
        To: delegates@example.invalid\n\
        Subject: [SA3#900] Partial\n\
        Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
        Message-ID: <partial@test.invalid>\n\
        MIME-Version: 1.0\n\
        Content-Type: text/plain; charset=utf-8\n\n\
        Partial body without newline";
    {
        let mut file = OpenOptions::new().append(true).open(&mbox_path).unwrap();
        write!(file, "{partial_header}").unwrap();
    }
    let deferred = scan_durable_source(&store, &source, &options, T4).expect("partial scan");
    assert!(deferred.outcome.messages.is_empty());
    assert_eq!(deferred.outcome.deferred_partial_messages, 1);
    let deferred_row = find_upsert(&deferred.updates, "sa3.mbox");
    assert_eq!(deferred_row.status, CURSOR_STATUS_DEFERRED);
    assert_eq!(deferred_row.error, None);
    assert_eq!(deferred_row.last_complete_offset, appended_len + 1);
    assert!(deferred_row.last_complete_offset < fs::metadata(&mbox_path).unwrap().len());
    apply_cursor_updates(&store, "mbox-src", &deferred.updates, T4).expect("apply deferred");
    let loaded = load_source_state(&store, "mbox-src", MailSourceKind::Mbox, &mbox_path)
        .expect("load deferred state");
    let MailSourceState::Mbox(mailbox) = loaded.state else {
        panic!("expected mbox state");
    };
    assert!(!mailbox.files.get("sa3.mbox").expect("cursor").reached_eof);

    // Still incomplete: re-read from deferred offset and remain deferred.
    let still_deferred =
        scan_durable_source(&store, &source, &options, T5).expect("still partial scan");
    assert!(still_deferred.outcome.messages.is_empty());
    assert_eq!(still_deferred.outcome.deferred_partial_messages, 1);
    assert_eq!(
        find_upsert(&still_deferred.updates, "sa3.mbox").status,
        CURSOR_STATUS_DEFERRED
    );
    apply_cursor_updates(&store, "mbox-src", &still_deferred.updates, T5).expect("apply deferred");

    // Complete the trailing message.
    {
        let mut file = OpenOptions::new().append(true).open(&mbox_path).unwrap();
        writeln!(file, " completed.").unwrap();
    }
    let completed = scan_durable_source(&store, &source, &options, T6).expect("completed scan");
    assert_eq!(completed.outcome.messages.len(), 1);
    assert_eq!(
        completed.outcome.messages[0].message_id.as_deref(),
        Some("partial@test.invalid")
    );
    assert!(completed.outcome.messages[0].body.contains("completed."));
    apply_scan(&store, &source, &completed, T6);
    let completed_row = store
        .get_source_file("mbox-src", "sa3.mbox")
        .expect("get")
        .expect("row");
    assert_eq!(completed_row.status, CURSOR_STATUS_OK);
    assert_eq!(
        completed_row.last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );

    // Truncation of the same inode resets and reprocesses.
    let truncated_msg = mbox_message(
        "msg-truncated@test.invalid",
        "[SA3#900] Truncated",
        "Fresh content.",
    );
    write_mbox(&mbox_path, std::slice::from_ref(&truncated_msg));
    assert!(fs::metadata(&mbox_path).unwrap().len() < completed_row.size_bytes.unwrap());
    let truncated = scan_durable_source(&store, &source, &options, T7).expect("truncated scan");
    assert_eq!(truncated.outcome.messages.len(), 1);
    assert_eq!(
        truncated.outcome.messages[0].message_id.as_deref(),
        Some("msg-truncated@test.invalid")
    );
    assert!(truncated
        .outcome
        .reset_files
        .contains(&"sa3.mbox".to_owned()));
    apply_scan(&store, &source, &truncated, T7);
    let truncated_row = store
        .get_source_file("mbox-src", "sa3.mbox")
        .expect("get")
        .expect("row");
    assert_eq!(
        truncated_row.last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );
    assert_eq!(truncated_row.updated_at, T7);

    // Rotation to a new inode resets and reprocesses.
    let rotated_path = temp.path().join("rotated.tmp");
    let rotated_msg = mbox_message(
        "msg-rotated@test.invalid",
        "[SA3#900] Rotated",
        "Rotated content.",
    );
    write_mbox(&rotated_path, std::slice::from_ref(&rotated_msg));
    fs::rename(&rotated_path, &mbox_path).unwrap();
    let rotated = scan_durable_source(&store, &source, &options, T8).expect("rotated scan");
    assert_eq!(rotated.outcome.messages.len(), 1);
    assert_eq!(
        rotated.outcome.messages[0].message_id.as_deref(),
        Some("msg-rotated@test.invalid")
    );
    assert!(rotated.outcome.reset_files.contains(&"sa3.mbox".to_owned()));
    apply_scan(&store, &source, &rotated, T8);
    let rotated_row = store
        .get_source_file("mbox-src", "sa3.mbox")
        .expect("get")
        .expect("row");
    assert_ne!(rotated_row.inode, truncated_row.inode);

    // Prefix change on the same inode resets and reprocesses.
    let prefix_1 = mbox_message(
        "prefix-1@test.invalid",
        "[SA3#900] Prefix one",
        "Prefix content one.",
    );
    let prefix_2 = mbox_message(
        "prefix-2@test.invalid",
        "[SA3#900] Prefix two",
        "Prefix content two.",
    );
    let old_len = fs::metadata(&mbox_path).unwrap().len() as usize;
    let new_content = format!("{prefix_1}\n{prefix_2}\n");
    assert!(new_content.len() >= old_len);
    fs::write(&mbox_path, new_content).unwrap();
    let prefix_scan = scan_durable_source(&store, &source, &options, T9).expect("prefix scan");
    assert_eq!(prefix_scan.outcome.messages.len(), 2);
    assert!(prefix_scan
        .outcome
        .reset_files
        .contains(&"sa3.mbox".to_owned()));
    assert_eq!(
        prefix_scan
            .outcome
            .messages
            .iter()
            .map(|message| message.message_id.as_deref().unwrap())
            .collect::<Vec<_>>(),
        vec!["prefix-1@test.invalid", "prefix-2@test.invalid"]
    );
    apply_scan(&store, &source, &prefix_scan, T9);
    let prefix_row = store
        .get_source_file("mbox-src", "sa3.mbox")
        .expect("get")
        .expect("row");
    assert_eq!(prefix_row.inode, rotated_row.inode);
    assert_eq!(
        prefix_row.last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );
}

#[test]
fn durable_eml_tree_new_changed_deleted_and_oversize_roundtrip() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let root = temp.path().join("eml");
    fs::create_dir_all(root.join("nested")).unwrap();
    let root_eml = root.join("root.eml");
    let nested_eml = root.join("nested").join("one.eml");
    fs::write(
        &root_eml,
        "From: a@test.invalid\nSubject: Root one\nMessage-ID: <root-1@test.invalid>\n\nBody one.\n",
    )
    .unwrap();
    fs::write(
        &nested_eml,
        "From: b@test.invalid\nSubject: Nested one\nMessage-ID: <nested-1@test.invalid>\n\nNested body.\n",
    )
    .unwrap();
    fs::write(root.join("notes.txt"), "not mail").unwrap();
    fs::write(root.join("ignore.msf"), "not eml").unwrap();
    let source = add_source_with(&store, "eml-src", MailSourceKind::Eml, &root);
    let options = MailScanOptions::default();

    let first = scan_durable_source(&store, &source, &options, T1).expect("first eml scan");
    assert_eq!(first.outcome.messages.len(), 2);
    assert_eq!(
        first
            .outcome
            .messages
            .iter()
            .map(|message| message.source_file.as_str())
            .collect::<Vec<_>>(),
        vec!["nested/one.eml", "root.eml"]
    );
    assert_eq!(first.updates.upserts.len(), 2);
    assert!(first.updates.deletes.is_empty());
    for row in &first.updates.upserts {
        assert_eq!(row.status, CURSOR_STATUS_OK);
        assert_eq!(row.error, None);
        assert_eq!(row.inode, None);
        assert_eq!(row.last_complete_offset, 0);
        assert_eq!(row.updated_at, T1);
        let bytes = fs::read(root.join(&row.file_key)).unwrap();
        assert_eq!(
            row.prefix_sha256.as_deref(),
            Some(sha256_hex(&bytes).as_str())
        );
        assert_eq!(row.size_bytes, Some(bytes.len() as u64));
    }
    assert!(!first
        .updates
        .upserts
        .iter()
        .any(|row| row.file_key.ends_with(".msf") || row.file_key == "notes.txt"));
    apply_scan(&store, &source, &first, T1);
    assert_eq!(store.list_source_files("eml-src").unwrap().len(), 2);

    let second = scan_durable_source(&store, &source, &options, T2).expect("unchanged eml scan");
    assert!(second.outcome.messages.is_empty());
    assert_eq!(second.outcome.unchanged_files, 2);
    assert_eq!(second.updates.upserts.len(), 2);
    assert_eq!(second.updates.upserts[0].updated_at, T2);
    apply_cursor_updates(&store, "eml-src", &second.updates, T2).expect("apply unchanged");

    // New nested file.
    fs::create_dir_all(root.join("nested").join("deeper")).unwrap();
    let deep_eml = root.join("nested").join("deeper").join("two.eml");
    fs::write(
        &deep_eml,
        "From: c@test.invalid\nSubject: Deep\nMessage-ID: <deep-1@test.invalid>\n\nDeep body.\n",
    )
    .unwrap();
    let third = scan_durable_source(&store, &source, &options, T3).expect("new eml scan");
    assert_eq!(third.outcome.messages.len(), 1);
    assert_eq!(
        third.outcome.messages[0].source_file,
        "nested/deeper/two.eml"
    );
    apply_scan(&store, &source, &third, T3);
    assert_eq!(store.list_source_files("eml-src").unwrap().len(), 3);

    // Changed existing file.
    fs::write(
        &root_eml,
        "From: a@test.invalid\nSubject: Root changed considerably\n\
         Message-ID: <root-2@test.invalid>\n\nChanged body with different length.\n",
    )
    .unwrap();
    let fourth = scan_durable_source(&store, &source, &options, T4).expect("changed eml scan");
    assert_eq!(fourth.outcome.messages.len(), 1);
    assert_eq!(fourth.outcome.messages[0].source_file, "root.eml");
    let changed_row = find_upsert(&fourth.updates, "root.eml");
    assert_eq!(
        changed_row.prefix_sha256.as_deref(),
        Some(sha256_hex(&fs::read(&root_eml).unwrap()).as_str())
    );
    apply_scan(&store, &source, &fourth, T4);

    // Deleted file: stale cursor row cleanup only.
    fs::remove_file(&nested_eml).unwrap();
    let fifth = scan_durable_source(&store, &source, &options, T5).expect("deleted eml scan");
    assert!(fifth.outcome.messages.is_empty());
    assert_eq!(fifth.updates.deletes, vec!["nested/one.eml".to_owned()]);
    apply_scan(&store, &source, &fifth, T5);
    let keys: Vec<String> = store
        .list_source_files("eml-src")
        .unwrap()
        .into_iter()
        .map(|row| row.file_key)
        .collect();
    assert_eq!(keys, vec!["nested/deeper/two.eml", "root.eml"]);

    // Oversize EML file is skipped and state round-trips as oversize.
    let mut small_options = MailScanOptions::default();
    small_options.parse.max_message_bytes = 300;
    let big_path = root.join("big.eml");
    fs::write(&big_path, format!("Subject: Big\n\n{}", "x".repeat(600))).unwrap();
    let sixth =
        scan_durable_source(&store, &source, &small_options, T6).expect("oversize eml scan");
    assert!(sixth.outcome.messages.is_empty());
    assert!(sixth
        .outcome
        .errors
        .iter()
        .any(|error| error.contains("max_message_bytes")));
    let big_row = find_upsert(&sixth.updates, "big.eml");
    assert_eq!(big_row.status, CURSOR_STATUS_OVERSIZE);
    assert_eq!(big_row.prefix_sha256, None);
    assert_eq!(big_row.last_complete_offset, 0);
    assert!(big_row
        .error
        .as_deref()
        .is_some_and(|error| error.contains("max_message_bytes")));
    let big_error = big_row.error.clone();
    apply_scan(&store, &source, &sixth, T6);

    let loaded =
        load_source_state(&store, "eml-src", MailSourceKind::Eml, &root).expect("load eml state");
    let MailSourceState::Eml(tree) = loaded.state else {
        panic!("expected eml state");
    };
    let cursor = tree.files.get("big.eml").expect("big cursor");
    assert!(cursor.oversize);
    assert_eq!(cursor.sha256, "");
    assert_eq!(cursor.size, fs::metadata(&big_path).unwrap().len());

    let seventh =
        scan_durable_source(&store, &source, &small_options, T7).expect("oversize rescan");
    assert!(seventh.outcome.messages.is_empty());
    assert!(seventh.outcome.unchanged_files >= 1);
    let rescan_big = find_upsert(&seventh.updates, "big.eml");
    assert_eq!(rescan_big.status, CURSOR_STATUS_OVERSIZE);
    assert_eq!(rescan_big.error, big_error);
    apply_scan(&store, &source, &seventh, T7);

    // Shrinking below the limit processes the file normally.
    fs::write(
        &big_path,
        "Subject: Small\nMessage-ID: <big-1@test.invalid>\n\nSmall.\n",
    )
    .unwrap();
    let eighth = scan_durable_source(&store, &source, &small_options, T8).expect("shrunk eml scan");
    assert_eq!(eighth.outcome.messages.len(), 1);
    assert_eq!(eighth.outcome.messages[0].source_file, "big.eml");
    let shrunk = find_upsert(&eighth.updates, "big.eml");
    assert_eq!(shrunk.status, CURSOR_STATUS_OK);
    assert_eq!(shrunk.error, None);
    assert_eq!(
        shrunk.prefix_sha256.as_deref(),
        Some(sha256_hex(&fs::read(&big_path).unwrap()).as_str())
    );
    apply_scan(&store, &source, &eighth, T8);
}

#[test]
fn durable_thunderbird_sbd_tree_append_and_delete() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let root = temp.path().join("tb");
    fs::create_dir_all(root.join("Inbox.sbd")).unwrap();
    let inbox = root.join("Inbox");
    let sub = root.join("Inbox.sbd").join("Sub");
    write_mbox(
        &inbox,
        &[
            mbox_message(
                "tb-1@test.invalid",
                "[SA3#900] Inbox one",
                "Inbox body one.",
            ),
            mbox_message(
                "tb-2@test.invalid",
                "[SA3#900] Inbox two",
                "Inbox body two.",
            ),
        ],
    );
    write_mbox(
        &sub,
        &[mbox_message(
            "tb-sub-1@test.invalid",
            "[SA3#900] Sub one",
            "Sub body one.",
        )],
    );
    fs::write(root.join("Inbox.msf"), "ignored index").unwrap();
    fs::write(
        root.join("Inbox.sbd").join("Sub.msf"),
        "From ghost@test.invalid Mon Oct 12 09:00:00 2026\nSubject: ghost\n\nghost\n",
    )
    .unwrap();
    let source = add_source_with(&store, "tb-src", MailSourceKind::Thunderbird, &inbox);
    let options = MailScanOptions::default();

    let first =
        scan_durable_thunderbird(&store, &source, &options, T1).expect("first thunderbird scan");
    assert_eq!(first.outcome.source_kind, MailSourceKind::Thunderbird);
    assert_eq!(first.outcome.messages.len(), 3);
    assert_eq!(
        first
            .outcome
            .messages
            .iter()
            .map(|message| message.source_file.as_str())
            .collect::<Vec<_>>(),
        vec!["Inbox", "Inbox", "Inbox.sbd/Sub"]
    );
    let mut keys: Vec<&str> = first
        .updates
        .upserts
        .iter()
        .map(|row| row.file_key.as_str())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["Inbox", "Inbox.sbd/Sub"]);
    assert!(!first
        .updates
        .upserts
        .iter()
        .any(|row| row.file_key.ends_with(".msf")));
    apply_scan(&store, &source, &first, T1);
    let sub_before = store
        .get_source_file("tb-src", "Inbox.sbd/Sub")
        .expect("get")
        .expect("sub row");

    let second =
        scan_durable_source(&store, &source, &options, T2).expect("unchanged thunderbird scan");
    assert!(second.outcome.messages.is_empty());
    assert_eq!(second.outcome.unchanged_files, 2);
    apply_cursor_updates(&store, "tb-src", &second.updates, T2).expect("apply unchanged");

    // Append to a `.sbd` child; only the new message is emitted.
    {
        let mut file = OpenOptions::new().append(true).open(&sub).unwrap();
        write!(
            file,
            "\n{}",
            mbox_message(
                "tb-sub-2@test.invalid",
                "[SA3#900] Sub two",
                "Sub body two."
            )
        )
        .unwrap();
    }
    let third = scan_durable_source(&store, &source, &options, T3).expect("append thunderbird");
    assert_eq!(third.outcome.messages.len(), 1);
    assert_eq!(third.outcome.messages[0].source_file, "Inbox.sbd/Sub");
    assert_eq!(
        third.outcome.messages[0].message_id.as_deref(),
        Some("tb-sub-2@test.invalid")
    );
    apply_scan(&store, &source, &third, T3);
    let sub_after = store
        .get_source_file("tb-src", "Inbox.sbd/Sub")
        .expect("get")
        .expect("sub row");
    assert_eq!(
        sub_after.last_complete_offset,
        fs::metadata(&sub).unwrap().len()
    );
    assert!(sub_after.last_complete_offset > sub_before.last_complete_offset);
    assert_eq!(
        store
            .get_source_file("tb-src", "Inbox")
            .expect("get")
            .expect("inbox row")
            .last_complete_offset,
        fs::metadata(&inbox).unwrap().len()
    );

    // Remove the child file: only its cursor row is removed.
    fs::remove_file(&sub).unwrap();
    let fourth = scan_durable_source(&store, &source, &options, T4).expect("deleted thunderbird");
    assert!(fourth.outcome.messages.is_empty());
    assert_eq!(fourth.updates.deletes, vec!["Inbox.sbd/Sub".to_owned()]);
    apply_scan(&store, &source, &fourth, T4);
    let rows = store.list_source_files("tb-src").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file_key, "Inbox");
}

#[test]
fn cursor_row_load_save_status_and_incompatible_warnings() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let mailbox_path = temp.path().join("mailbox");
    fs::create_dir_all(&mailbox_path).unwrap();

    let empty = load_source_state(&store, "absent", MailSourceKind::Mbox, &mailbox_path)
        .expect("empty load");
    assert!(empty.rows.is_empty());
    assert!(empty.warnings.is_empty());
    let MailSourceState::Mbox(state) = empty.state else {
        panic!("expected empty mbox state");
    };
    assert!(state.files.is_empty());

    let prefix = sha256_hex(b"From sender@test.invalid Mon Oct 12 09:00:00 2026\n");
    let ok_row = SourceFileState {
        source_name: "load-mbox".to_owned(),
        file_key: "ok.mbox".to_owned(),
        inode: Some(42),
        size_bytes: Some(10),
        mtime_ns: Some(123),
        prefix_sha256: Some(prefix.clone()),
        last_complete_offset: 5,
        status: CURSOR_STATUS_OK.to_owned(),
        error: None,
        updated_at: T1.to_owned(),
    };
    let deferred_row = SourceFileState {
        file_key: "deferred.mbox".to_owned(),
        last_complete_offset: 3,
        status: CURSOR_STATUS_DEFERRED.to_owned(),
        ..ok_row.clone()
    };
    let error_row = SourceFileState {
        file_key: "error.mbox".to_owned(),
        status: CURSOR_STATUS_ERROR.to_owned(),
        error: Some("synthetic read error".to_owned()),
        ..ok_row.clone()
    };
    let incompatible_status = SourceFileState {
        file_key: "wrong-status.mbox".to_owned(),
        status: CURSOR_STATUS_OVERSIZE.to_owned(),
        ..ok_row.clone()
    };
    let missing_prefix = SourceFileState {
        file_key: "no-prefix.mbox".to_owned(),
        prefix_sha256: None,
        ..ok_row.clone()
    };
    for row in [
        &ok_row,
        &deferred_row,
        &error_row,
        &incompatible_status,
        &missing_prefix,
    ] {
        store.upsert_source_file(row).expect("upsert mbox row");
    }
    let loaded = load_source_state(&store, "load-mbox", MailSourceKind::Mbox, &mailbox_path)
        .expect("load mbox state");
    assert_eq!(loaded.rows.len(), 5);
    assert_eq!(loaded.warnings.len(), 2, "warnings: {:?}", loaded.warnings);
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("wrong-status.mbox")));
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("no-prefix.mbox")));
    let MailSourceState::Mbox(state) = loaded.state else {
        panic!("expected mbox state");
    };
    assert_eq!(
        state.root,
        fs::canonicalize(&mailbox_path)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    );
    assert_eq!(state.files.len(), 3);
    let ok_cursor = state.files.get("ok.mbox").expect("ok cursor");
    assert_eq!(ok_cursor.inode, Some(42));
    assert_eq!(ok_cursor.dev, None);
    assert_eq!(ok_cursor.size, 10);
    assert_eq!(ok_cursor.prefix_len, 10);
    assert_eq!(ok_cursor.prefix_hash, prefix);
    assert_eq!(ok_cursor.last_complete_offset, 5);
    assert!(ok_cursor.reached_eof);
    assert!(
        !state
            .files
            .get("deferred.mbox")
            .expect("deferred cursor")
            .reached_eof
    );
    assert!(
        state
            .files
            .get("error.mbox")
            .expect("error cursor")
            .reached_eof
    );

    let eml_root = temp.path().join("eml-load");
    fs::create_dir_all(&eml_root).unwrap();
    let eml_ok = SourceFileState {
        source_name: "load-eml".to_owned(),
        file_key: "good.eml".to_owned(),
        inode: None,
        size_bytes: Some(12),
        mtime_ns: Some(456),
        prefix_sha256: Some(sha256_hex(b"Subject: ok\n")),
        last_complete_offset: 0,
        status: CURSOR_STATUS_OK.to_owned(),
        error: None,
        updated_at: T1.to_owned(),
    };
    let eml_big = SourceFileState {
        file_key: "big.eml".to_owned(),
        size_bytes: Some(900),
        mtime_ns: Some(789),
        prefix_sha256: None,
        status: CURSOR_STATUS_OVERSIZE.to_owned(),
        error: Some("big.eml: file exceeds max_message_bytes".to_owned()),
        ..eml_ok.clone()
    };
    let eml_bad_offset = SourceFileState {
        file_key: "offset.eml".to_owned(),
        last_complete_offset: 4,
        ..eml_ok.clone()
    };
    let eml_deferred = SourceFileState {
        file_key: "deferred.eml".to_owned(),
        status: CURSOR_STATUS_DEFERRED.to_owned(),
        ..eml_ok.clone()
    };
    let eml_with_inode = SourceFileState {
        file_key: "inode.eml".to_owned(),
        inode: Some(7),
        ..eml_ok.clone()
    };
    for row in [
        &eml_ok,
        &eml_big,
        &eml_bad_offset,
        &eml_deferred,
        &eml_with_inode,
    ] {
        store.upsert_source_file(row).expect("upsert eml row");
    }
    let loaded = load_source_state(&store, "load-eml", MailSourceKind::Eml, &eml_root)
        .expect("load eml state");
    assert_eq!(loaded.rows.len(), 5);
    assert_eq!(loaded.warnings.len(), 3, "warnings: {:?}", loaded.warnings);
    let MailSourceState::Eml(tree) = loaded.state else {
        panic!("expected eml state");
    };
    assert_eq!(
        tree.root,
        fs::canonicalize(&eml_root)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    );
    assert_eq!(tree.files.len(), 2);
    let good = tree.files.get("good.eml").expect("good eml cursor");
    assert!(!good.oversize);
    assert_eq!(good.size, 12);
    assert_eq!(good.mtime_unix_nanos, Some(456));
    assert_eq!(good.sha256, sha256_hex(b"Subject: ok\n"));
    let big = tree.files.get("big.eml").expect("big eml cursor");
    assert!(big.oversize);
    assert_eq!(big.sha256, "");
    assert_eq!(big.size, 900);
}

#[test]
fn cursor_updates_preserve_errors_bound_messages_and_skip_limited_deletes() {
    let prefix = sha256_hex(b"From sender@test.invalid Mon Oct 12 09:00:00 2026\n");
    let previous_ok = SourceFileState {
        source_name: "conv".to_owned(),
        file_key: "gone.mbox".to_owned(),
        inode: Some(7),
        size_bytes: Some(100),
        mtime_ns: Some(55),
        prefix_sha256: Some(prefix.clone()),
        last_complete_offset: 40,
        status: CURSOR_STATUS_OK.to_owned(),
        error: None,
        updated_at: T1.to_owned(),
    };
    let previous_deferred = SourceFileState {
        file_key: "held.mbox".to_owned(),
        last_complete_offset: 30,
        status: CURSOR_STATUS_DEFERRED.to_owned(),
        ..previous_ok.clone()
    };
    let previous_deleted = SourceFileState {
        file_key: "removed.mbox".to_owned(),
        last_complete_offset: 10,
        ..previous_ok.clone()
    };
    let long_error = format!("gone.mbox: {}", "x".repeat(5_000));
    let outcome = ScanOutcome {
        source_kind: MailSourceKind::Mbox,
        source_path: "/synthetic/mailbox".to_owned(),
        messages: Vec::new(),
        new_state: MailSourceState::Mbox(MailboxState {
            schema_version: MAIL_STATE_SCHEMA_VERSION,
            root: "/synthetic/mailbox".to_owned(),
            files: BTreeMap::new(),
        }),
        warnings: Vec::new(),
        errors: vec![long_error, "held.mbox: permission denied".to_owned()],
        reset_files: Vec::new(),
        unchanged_files: 0,
        deferred_partial_messages: 0,
        skipped_oversize_messages: 0,
    };
    let batch = cursor_updates_from_outcome(
        "conv",
        &[
            previous_ok.clone(),
            previous_deferred.clone(),
            previous_deleted.clone(),
        ],
        &outcome,
        T2,
    );
    assert_eq!(batch.upserts.len(), 2);
    assert_eq!(batch.deletes, vec!["removed.mbox".to_owned()]);
    let gone = find_upsert(&batch, "gone.mbox");
    assert_eq!(gone.status, CURSOR_STATUS_ERROR);
    assert_eq!(gone.last_complete_offset, 40);
    assert_eq!(gone.size_bytes, Some(100));
    assert_eq!(gone.inode, Some(7));
    assert_eq!(gone.mtime_ns, Some(55));
    assert_eq!(gone.prefix_sha256.as_deref(), Some(prefix.as_str()));
    assert_eq!(gone.updated_at, T2);
    assert_eq!(gone.source_name, "conv");
    let error_text = gone.error.as_deref().expect("bounded error");
    assert_eq!(error_text.len(), MAX_CURSOR_ERROR_BYTES);
    assert!(error_text.starts_with("gone.mbox: xxxx"));
    let held = find_upsert(&batch, "held.mbox");
    assert_eq!(held.status, CURSOR_STATUS_DEFERRED);
    assert_eq!(held.last_complete_offset, 30);
    assert_eq!(held.error.as_deref(), Some("held.mbox: permission denied"));

    // Limit warnings suppress stale-row deletions.
    let limited_outcome = ScanOutcome {
        warnings: vec!["file traversal limit reached (max_files = 1)".to_owned()],
        errors: Vec::new(),
        ..outcome.clone()
    };
    let limited = cursor_updates_from_outcome(
        "conv",
        &[previous_ok.clone(), previous_deleted.clone()],
        &limited_outcome,
        T2,
    );
    assert!(limited.upserts.is_empty());
    assert!(limited.deletes.is_empty());

    // Per-message oversize errors keep the advanced cursor and set status error.
    let mut files = BTreeMap::new();
    files.insert(
        "live.mbox".to_owned(),
        MboxCursor {
            file_id: "1:2".to_owned(),
            dev: Some(1),
            inode: Some(2),
            size: 120,
            mtime_unix_nanos: Some(77),
            prefix_hash: prefix.clone(),
            prefix_len: 120,
            last_complete_offset: 120,
            reached_eof: true,
        },
    );
    let oversize_outcome = ScanOutcome {
        source_kind: MailSourceKind::Mbox,
        source_path: "/synthetic/mailbox".to_owned(),
        messages: Vec::new(),
        new_state: MailSourceState::Mbox(MailboxState {
            schema_version: MAIL_STATE_SCHEMA_VERSION,
            root: "/synthetic/mailbox".to_owned(),
            files,
        }),
        warnings: Vec::new(),
        errors: vec!["live.mbox@50: message exceeds max_message_bytes (300 bytes)".to_owned()],
        reset_files: Vec::new(),
        unchanged_files: 0,
        deferred_partial_messages: 0,
        skipped_oversize_messages: 1,
    };
    let live_batch = cursor_updates_from_outcome("conv", &[], &oversize_outcome, T2);
    assert_eq!(live_batch.upserts.len(), 1);
    let live = find_upsert(&live_batch, "live.mbox");
    assert_eq!(live.status, CURSOR_STATUS_ERROR);
    assert_eq!(live.last_complete_offset, 120);
    assert!(live
        .error
        .as_deref()
        .is_some_and(|error| error.contains("max_message_bytes")));
}

#[test]
fn atomic_apply_rollback_replay_and_central_retention() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());
    let root = temp.path().join("mailbox");
    fs::create_dir_all(&root).unwrap();
    let a_path = root.join("a.mbox");
    let b_path = root.join("b.mbox");
    write_mbox(
        &a_path,
        &[
            mbox_message("a-1@test.invalid", "[SA3#900] A one", "A body one."),
            mbox_message("a-2@test.invalid", "[SA3#900] A two", "A body two."),
        ],
    );
    write_mbox(
        &b_path,
        &[mbox_message(
            "b-1@test.invalid",
            "[SA3#900] B one",
            "B body one.",
        )],
    );
    let source = add_source_with(&store, "atomic-src", MailSourceKind::Mbox, &root);
    let options = MailScanOptions::default();

    let scan = scan_durable_source(&store, &source, &options, T1).expect("initial scan");
    assert_eq!(scan.outcome.messages.len(), 3);
    assert_eq!(scan.updates.upserts.len(), 2);
    assert!(store.list_source_files("atomic-src").unwrap().is_empty());

    // Caller stores messages first; cursors are still uncommitted.
    ingest_messages(&store, "atomic-src", &scan.outcome, T1);
    assert_eq!(store.list_messages(&MessageQuery::new()).unwrap().len(), 3);
    assert_eq!(store.storage_report().unwrap().occurrences, 3);

    // Crash after storing mail but before cursor commit replays the same scan.
    let replay = scan_durable_source(&store, &source, &options, T1).expect("replay scan");
    assert_eq!(replay.outcome.messages.len(), 3);
    assert_eq!(
        replay
            .outcome
            .messages
            .iter()
            .map(|message| message.raw_sha256.as_str())
            .collect::<Vec<_>>(),
        scan.outcome
            .messages
            .iter()
            .map(|message| message.raw_sha256.as_str())
            .collect::<Vec<_>>()
    );
    assert!(store.list_source_files("atomic-src").unwrap().is_empty());

    // apply_cursor_updates_tx runs inside a caller transaction and rolls back.
    {
        let mut conn = store.connect_writable().expect("writable");
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("begin");
        apply_cursor_updates_tx(&tx, "atomic-src", &scan.updates, T1).expect("apply in tx");
        tx.rollback().expect("rollback");
    }
    assert!(store.list_source_files("atomic-src").unwrap().is_empty());

    // Applying on a caller transaction commits both statements cleanly.
    {
        let mut conn = store.connect_writable().expect("writable");
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("begin");
        apply_cursor_updates_tx(&tx, "atomic-src", &scan.updates, T1).expect("apply in tx");
        tx.commit().expect("commit");
    }
    let rows = store.list_source_files("atomic-src").unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.updated_at == T1));

    // Unchanged rescan with deterministic new timestamp.
    let unchanged = scan_durable_source(&store, &source, &options, T2).expect("unchanged scan");
    assert!(unchanged.outcome.messages.is_empty());
    assert_eq!(unchanged.outcome.unchanged_files, 2);
    apply_cursor_updates(&store, "atomic-src", &unchanged.updates, T2).expect("apply unchanged");
    let rows = store.list_source_files("atomic-src").unwrap();
    assert!(rows.iter().all(|row| row.updated_at == T2));

    // Delete one mbox file: its cursor row is removed, central mail retained.
    fs::remove_file(&b_path).unwrap();
    let deleted = scan_durable_source(&store, &source, &options, T3).expect("deleted scan");
    assert!(deleted.outcome.messages.is_empty());
    assert_eq!(deleted.updates.deletes, vec!["b.mbox".to_owned()]);
    assert_eq!(deleted.updates.upserts.len(), 1);
    assert_eq!(find_upsert(&deleted.updates, "a.mbox").updated_at, T3);
    apply_cursor_updates(&store, "atomic-src", &deleted.updates, T3).expect("apply deleted");
    let rows = store.list_source_files("atomic-src").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file_key, "a.mbox");
    assert_eq!(rows[0].updated_at, T3);

    let report = store.storage_report().expect("report");
    assert_eq!(report.source_files, 1);
    assert_eq!(report.messages, 3, "central messages are never deleted");
    assert_eq!(report.occurrences, 3, "occurrences are never deleted");
    assert_eq!(store.list_messages(&MessageQuery::new()).unwrap().len(), 3);
    assert!(store.verify_blobs().expect("verify").is_healthy());
}

#[test]
fn apply_validation_source_scoping_and_scan_error_no_advance() {
    let temp = tempdir().expect("tempdir");
    let store = open_store(temp.path());

    // Same file_key under two sources: deletes are scoped to one source.
    store
        .upsert_source_file(&sample_state("source-a", "shared.mbox"))
        .expect("upsert a");
    store
        .upsert_source_file(&sample_state("source-b", "shared.mbox"))
        .expect("upsert b");
    let delete_batch = CursorUpdateBatch {
        upserts: Vec::new(),
        deletes: vec!["shared.mbox".to_owned()],
    };
    apply_cursor_updates(&store, "source-a", &delete_batch, T2).expect("delete a");
    assert!(store.list_source_files("source-a").unwrap().is_empty());
    assert_eq!(
        store
            .get_source_file("source-b", "shared.mbox")
            .unwrap()
            .expect("source-b row")
            .updated_at,
        T1
    );

    // Upsert source mismatch is rejected.
    let mismatched = CursorUpdateBatch {
        upserts: vec![sample_state("other", "x.mbox")],
        deletes: Vec::new(),
    };
    assert!(matches!(
        apply_cursor_updates(&store, "source-a", &mismatched, T2),
        Err(DurableCursorError::SourceMismatch { .. })
    ));

    // Error strings are bounded by validation on direct apply.
    let mut overlong = sample_state("source-b", "long.mbox");
    overlong.error = Some("x".repeat(MAX_CURSOR_ERROR_BYTES + 1));
    let overlong_batch = CursorUpdateBatch {
        upserts: vec![overlong],
        deletes: Vec::new(),
    };
    assert!(matches!(
        apply_cursor_updates(&store, "source-b", &overlong_batch, T2),
        Err(DurableCursorError::Validation { field: "error", .. })
    ));

    // Overlapping upsert/delete is rejected.
    let overlap = CursorUpdateBatch {
        upserts: vec![sample_state("source-b", "overlap.mbox")],
        deletes: vec!["overlap.mbox".to_owned()],
    };
    assert!(matches!(
        apply_cursor_updates(&store, "source-b", &overlap, T2),
        Err(DurableCursorError::Validation {
            field: "deletes",
            ..
        })
    ));

    // Invalid timestamps are rejected.
    assert!(matches!(
        apply_cursor_updates(&store, "source-b", &CursorUpdateBatch::default(), "bad"),
        Err(DurableCursorError::InvalidTimestamp { .. })
    ));

    // A scan/read error leaves previously stored cursors untouched.
    let missing_path = temp.path().join("missing.mbox");
    let source = add_source_with(&store, "broken-src", MailSourceKind::Mbox, &missing_path);
    let previous = SourceFileState {
        source_name: "broken-src".to_owned(),
        file_key: "missing.mbox".to_owned(),
        last_complete_offset: 5,
        status: CURSOR_STATUS_DEFERRED.to_owned(),
        ..sample_state("broken-src", "missing.mbox")
    };
    store.upsert_source_file(&previous).expect("upsert broken");
    let err = scan_durable_source(&store, &source, &MailScanOptions::default(), T2)
        .expect_err("missing source path must fail");
    assert!(matches!(err, DurableCursorError::Source(_)));
    assert_eq!(
        store.list_source_files("broken-src").unwrap(),
        vec![previous]
    );
    let err = scan_durable_source(&store, &source, &MailScanOptions::default(), "not-a-date")
        .expect_err("invalid timestamp must fail before scanning");
    assert!(matches!(err, DurableCursorError::InvalidTimestamp { .. }));
}
