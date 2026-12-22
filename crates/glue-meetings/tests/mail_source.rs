//! Tests for the local Mirko mailbox reader (S6-18).

mod support;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use glue_meetings::mail::source::{
    clean_message_id, decode_header_value, parse_mail_date, scan_eml_tree, scan_mbox, scan_source,
    scan_thunderbird, EmlTreeState, MailParseOptions, MailScanOptions, MailSourceKind,
    MailSourceState, MailboxState, MboxCursor, ParseStatus, ParsedMailMessage, RawMailMessage,
};
use support::{fixture_path, read_fixture_json, sha256_hex};
use tempfile::tempdir;

const CORPUS_RAW_HASHES: [&str; 13] = [
    "f0cf6f41c438d55874e84fd9d0b8113c29213dd01cf9c2d6df5c0787b54fb947",
    "0582982ac1987f23ee21416e61f4303b8cfacad34f25f6df8109af4584cbc72f",
    "52d5e1d43563a571ae95631e85cb1f650dd96478ed8262e193524a53fc21dca1",
    "7cbfdbb30e92fd532f2329e212dd3687bc56d207d4f07205d93f8b9417fd39a4",
    "cc53f266a1c95a0272e78a99217006ba674959c4d1f068729def689ef09fc8bc",
    "41ea208ccc81d6e0570f07ff0328493553395e4ee21d632b6e2f20cc423b1471",
    "5f3565c0ade87321c7d43a2de946b97e0bdf65b582a665b72295e51d64a8ed3f",
    "58fc7b494bf26e8e03d3e8f317e620efda6aa908c6fe0d27bf120d9baca41e48",
    "b7aedbc1ed286662fe6b79c986a95ad2bee9557379516b54149ec8bca8a752a4",
    "5fcd0c6c5e90ac0e794b3b11885acdea47b0df66a6cab00f0dae9ca533f41ccf",
    "b67105f5493cf045aaac39a7f25523ae71d3dec143a376581c7d2fa55c645930",
    "977c20c7b217b41e6d8ed070170d98576d4cd0eebe2d8705a70eeba7542c6668",
    "65db06191e65c6bc065e32c3e30815a56f9d570a4112c5b5af103d4e4b11b29f",
];

fn parse_bytes(raw: &[u8]) -> ParsedMailMessage {
    RawMailMessage::new(
        MailSourceKind::Eml,
        "memory",
        "message.eml",
        None,
        raw.to_vec(),
    )
    .into_parsed(&MailParseOptions::default())
}

fn parse_str(raw: &str) -> ParsedMailMessage {
    parse_bytes(raw.as_bytes())
}

fn simple_mbox_message(id: &str, subject: &str, body: &str) -> String {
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

#[test]
fn corpus_mbox_replay_matches_inventory_and_legacy_shapes() {
    let inventory = read_fixture_json("mail/inventory.json");
    let mbox_inventory = &inventory["mbox"];
    let path = fixture_path("mail/corpus.mbox");
    let outcome = scan_mbox(&path, &MailboxState::default(), &MailScanOptions::default())
        .expect("scan corpus mbox");

    assert_eq!(outcome.source_kind, MailSourceKind::Mbox);
    assert!(outcome.errors.is_empty(), "errors: {:?}", outcome.errors);
    assert!(
        outcome.warnings.is_empty(),
        "warnings: {:?}",
        outcome.warnings
    );
    assert_eq!(
        outcome.messages.len() as u64,
        mbox_inventory["message_count"].as_u64().unwrap()
    );
    assert_eq!(outcome.messages.len(), 13);

    let file_len = fs::metadata(&path).expect("corpus metadata").len();
    let cursor: &MboxCursor = outcome
        .new_state
        .files
        .get("corpus.mbox")
        .expect("cursor for corpus.mbox");
    assert_eq!(cursor.last_complete_offset, file_len);
    assert_eq!(cursor.size, file_len);
    assert!(cursor.reached_eof);
    assert_eq!(cursor.prefix_len, 4096);
    assert_eq!(cursor.prefix_hash.len(), 64);
    assert!(cursor.dev.is_some());
    assert!(cursor.inode.is_some());

    let mut explicit_ids = Vec::new();
    let mut missing_ids = 0usize;
    for (index, message) in outcome.messages.iter().enumerate() {
        assert_eq!(message.source_kind, MailSourceKind::Mbox);
        assert_eq!(message.source_file, "corpus.mbox");
        assert_eq!(
            message.source_key,
            format!("corpus.mbox@{}", message.offset.unwrap())
        );
        assert_eq!(
            message.raw_sha256, CORPUS_RAW_HASHES[index],
            "raw hash {index}"
        );
        assert_eq!(message.raw_size as usize, message.raw.len());
        assert_eq!(message.raw_sha256, sha256_hex(&message.raw));
        assert!(
            !message.raw.starts_with(b"From "),
            "mbox envelope is excluded from raw MIME"
        );
        if let Some(id) = &message.message_id {
            explicit_ids.push(id.clone());
        } else {
            missing_ids += 1;
            assert_eq!(
                message.effective_message_id(),
                format!("mirko-{}@local", message.raw_sha256)
            );
        }
        assert_eq!(message.content_type == "text/html", index == 11);
        assert!(message.attachments.is_empty());
    }
    assert_eq!(
        explicit_ids.len() as u64,
        mbox_inventory["explicit_message_id_count"]
            .as_u64()
            .unwrap()
    );
    assert_eq!(
        missing_ids as u64,
        mbox_inventory["missing_message_id_count"].as_u64().unwrap()
    );
    let duplicate = mbox_inventory["duplicate_message_id"].as_str().unwrap();
    assert_eq!(explicit_ids.iter().filter(|id| *id == duplicate).count(), 2);
    let distinct: std::collections::BTreeSet<&String> = explicit_ids.iter().collect();
    let inventory_ids: std::collections::BTreeSet<String> = mbox_inventory
        ["distinct_explicit_message_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        distinct
            .into_iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        inventory_ids
    );

    // Subject decoding, including the RFC2047 base64 message and malformed
    // encoded word recovery.
    assert_eq!(
        outcome.messages[0].subject,
        "[SA3#900][S3-269001] Draft CR on fictional API"
    );
    assert_eq!(
        outcome.messages[1].subject,
        "[SA3#900][SA3#901][S3-269003] Shared tag conversation"
    );
    assert_eq!(
        outcome.messages[8].subject,
        "[SA3#900][S3-269009] Café security"
    );
    assert_eq!(outcome.messages[11].subject, "[SA3#900] HTML-only update");
    assert_eq!(
        outcome.messages[12].subject,
        "[SA3#900] Broken encoded =?UTF-8?Q?caf=C3=A9? and S3-269012"
    );

    // Headers, addresses and dates.
    assert_eq!(
        outcome.messages[0].from,
        "Alice Example <alice@test.invalid>"
    );
    assert_eq!(
        outcome.messages[0].to,
        "SA3 Delegates <delegates@example.invalid>"
    );
    assert_eq!(outcome.messages[0].cc, "Bob Example <bob@test.invalid>");
    assert_eq!(
        outcome.messages[0].date_utc.as_deref(),
        Some("2026-10-12T09:00:00.000000Z")
    );
    assert_eq!(
        outcome.messages[0].date_raw,
        "Mon, 12 Oct 2026 09:00:00 +0000"
    );

    // Threading references.
    assert!(outcome.messages[0].references.is_empty());
    assert!(outcome.messages[0].in_reply_to.is_none());
    assert!(outcome.messages[0].thread_references.is_empty());
    assert_eq!(
        outcome.messages[1].references,
        vec!["msg-sa3-900-001@mail.example.invalid"]
    );
    assert_eq!(
        outcome.messages[1].in_reply_to.as_deref(),
        Some("msg-sa3-900-001@mail.example.invalid")
    );
    assert_eq!(
        outcome.messages[1].thread_references,
        vec!["msg-sa3-900-001@mail.example.invalid"]
    );
    assert_eq!(
        outcome.messages[9].references,
        vec![
            "msg-sa3-900-001@mail.example.invalid",
            "msg-sa3-900-002@mail.example.invalid"
        ]
    );
    assert_eq!(
        outcome.messages[9].in_reply_to.as_deref(),
        Some("msg-sa3-900-002@mail.example.invalid")
    );
    assert_eq!(
        outcome.messages[9].thread_references,
        vec![
            "msg-sa3-900-001@mail.example.invalid",
            "msg-sa3-900-002@mail.example.invalid"
        ]
    );

    // Plain body and HTML fallback.
    assert!(outcome.messages[0]
        .body
        .contains("This is a fictional synthetic message."));
    assert!(outcome.messages[0].body.contains("S3-269002"));
    assert_eq!(outcome.messages[11].status, ParseStatus::Ok);
    assert_eq!(
        outcome.messages[11].body,
        "HTML-only fictional update mentions S3-269011 and SA3#900 ."
    );
    assert!(!outcome.messages[11].body.contains('<'));
    assert!(!outcome.messages[11].body.contains("&"));

    // Malformed message: missing Message-ID and invalid Date recovered.
    let broken = &outcome.messages[12];
    assert_eq!(broken.message_id, None);
    assert_eq!(broken.date_raw, "not-a-date");
    assert_eq!(broken.date_utc, None);
    assert_eq!(broken.status, ParseStatus::Recovered);
    assert!(broken
        .parse_errors
        .iter()
        .any(|error| error.contains("invalid Date header")));
    assert!(broken
        .body
        .contains("Malformed-header fictional message still mentions S3-269013"));
    assert_eq!(broken.raw_sha256, CORPUS_RAW_HASHES[12]);

    // Unchanged rescan yields no messages and keeps the state.
    let again = scan_mbox(&path, &outcome.new_state, &MailScanOptions::default())
        .expect("rescan corpus mbox");
    assert!(again.messages.is_empty());
    assert_eq!(again.unchanged_files, 1);
    assert_eq!(again.new_state, outcome.new_state);
}

#[test]
fn eml_tree_replay_and_incremental_state() {
    let inventory = read_fixture_json("mail/inventory.json");
    let eml_inventory = &inventory["eml_tree"];
    let root = fixture_path("mail/eml_tree");
    let options = MailScanOptions::default();
    let outcome = scan_eml_tree(&root, &EmlTreeState::default(), &options).expect("scan eml tree");

    assert_eq!(outcome.source_kind, MailSourceKind::Eml);
    assert!(outcome.errors.is_empty(), "errors: {:?}", outcome.errors);
    assert_eq!(
        outcome.messages.len() as u64,
        eml_inventory["message_count"].as_u64().unwrap()
    );
    let keys: Vec<&str> = outcome
        .messages
        .iter()
        .map(|message| message.source_file.as_str())
        .collect();
    let expected_keys: Vec<String> = eml_inventory["candidate_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        keys,
        expected_keys.iter().map(String::as_str).collect::<Vec<_>>()
    );
    let ids: Vec<&str> = outcome
        .messages
        .iter()
        .map(|message| message.message_id.as_deref().unwrap())
        .collect();
    let expected_ids: Vec<String> = eml_inventory["message_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids,
        expected_ids.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!(outcome.new_state.files.len(), 3);
    assert!(!outcome.new_state.files.contains_key("notes.txt"));
    for message in &outcome.messages {
        assert_eq!(message.source_kind, MailSourceKind::Eml);
        assert_eq!(message.offset, None);
        assert_eq!(message.source_key, message.source_file);
        assert_eq!(message.raw_sha256, sha256_hex(&message.raw));
    }

    let again = scan_eml_tree(&root, &outcome.new_state, &options).expect("rescan eml tree");
    assert!(again.messages.is_empty());
    assert_eq!(again.unchanged_files, 3);
    assert_eq!(again.new_state, outcome.new_state);

    // Single EML file source.
    let single_path = root.join("root.eml");
    let single =
        scan_eml_tree(&single_path, &EmlTreeState::default(), &options).expect("scan single eml");
    assert_eq!(single.messages.len(), 1);
    assert_eq!(single.messages[0].source_file, "root.eml");
    assert_eq!(single.new_state.files.len(), 1);
    let single_again =
        scan_eml_tree(&single_path, &single.new_state, &options).expect("rescan single eml");
    assert!(single_again.messages.is_empty());
    assert_eq!(single_again.unchanged_files, 1);
}

#[test]
fn eml_tree_incremental_new_changed_deleted_and_ignored() {
    let temp = tempdir().expect("temp dir");
    let root = temp.path().join("mail");
    fs::create_dir_all(root.join("nested")).expect("create nested dir");
    let options = MailScanOptions::default();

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
    fs::write(root.join("ignore.msf"), "From x\nSubject: nope\n\nnope\n").unwrap();

    let first = scan_eml_tree(&root, &EmlTreeState::default(), &options).expect("first scan");
    assert_eq!(first.messages.len(), 2);
    assert_eq!(
        first
            .messages
            .iter()
            .map(|message| message.source_file.as_str())
            .collect::<Vec<_>>(),
        vec!["nested/one.eml", "root.eml"]
    );
    assert!(!first.new_state.files.contains_key("notes.txt"));
    assert!(!first.new_state.files.contains_key("ignore.msf"));

    let second = scan_eml_tree(&root, &first.new_state, &options).expect("unchanged scan");
    assert!(second.messages.is_empty());
    assert_eq!(second.unchanged_files, 2);

    // Add a deeper .eml file.
    fs::create_dir_all(root.join("nested").join("deeper")).unwrap();
    let deep_eml = root.join("nested").join("deeper").join("two.eml");
    fs::write(
        &deep_eml,
        "From: c@test.invalid\nSubject: Deep\nMessage-ID: <deep-1@test.invalid>\n\nDeep body.\n",
    )
    .unwrap();
    let third = scan_eml_tree(&root, &second.new_state, &options).expect("new file scan");
    assert_eq!(third.messages.len(), 1);
    assert_eq!(third.messages[0].source_file, "nested/deeper/two.eml");
    assert_eq!(
        third.messages[0].message_id.as_deref(),
        Some("deep-1@test.invalid")
    );

    // Change one existing file.
    fs::write(
        &root_eml,
        "From: a@test.invalid\nSubject: Root changed\nMessage-ID: <root-2@test.invalid>\n\nChanged body.\n",
    )
    .unwrap();
    let fourth = scan_eml_tree(&root, &third.new_state, &options).expect("changed file scan");
    assert_eq!(fourth.messages.len(), 1);
    assert_eq!(fourth.messages[0].source_file, "root.eml");
    assert_eq!(
        fourth.messages[0].message_id.as_deref(),
        Some("root-2@test.invalid")
    );

    // Delete a file: ignored and pruned from state.
    fs::remove_file(&nested_eml).unwrap();
    let fifth = scan_eml_tree(&root, &fourth.new_state, &options).expect("deleted file scan");
    assert!(fifth.messages.is_empty());
    assert!(!fifth.new_state.files.contains_key("nested/one.eml"));
    assert!(fifth.new_state.files.contains_key("root.eml"));
    assert!(fifth.new_state.files.contains_key("nested/deeper/two.eml"));

    // Non-.eml file added after initial scan is still ignored.
    fs::write(root.join("later.msf"), "ignored").unwrap();
    let sixth = scan_eml_tree(&root, &fifth.new_state, &options).expect("ignored scan");
    assert!(sixth.messages.is_empty());
    assert_eq!(sixth.new_state, fifth.new_state);
}

#[test]
fn thunderbird_replay_includes_sbd_and_skips_msf() {
    let inventory = read_fixture_json("mail/inventory.json");
    let tb_inventory = &inventory["thunderbird"];
    let root = fixture_path("mail/thunderbird");
    let options = MailScanOptions::default();
    let outcome =
        scan_thunderbird(&root, &MailboxState::default(), &options).expect("scan thunderbird");

    assert_eq!(outcome.source_kind, MailSourceKind::Thunderbird);
    assert!(outcome.errors.is_empty(), "errors: {:?}", outcome.errors);
    assert_eq!(
        outcome.messages.len() as u64,
        tb_inventory["message_count"].as_u64().unwrap()
    );
    let keys: Vec<&str> = outcome
        .messages
        .iter()
        .map(|message| message.source_file.as_str())
        .collect();
    let expected_candidates: Vec<String> = tb_inventory["mbox_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        keys,
        expected_candidates
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
    let ids: Vec<&str> = outcome
        .messages
        .iter()
        .map(|message| message.message_id.as_deref().unwrap())
        .collect();
    let expected_ids: Vec<String> = tb_inventory["message_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids,
        expected_ids.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!(outcome.new_state.files.len(), 3);
    assert!(!outcome.new_state.files.contains_key("notes.txt"));
    assert!(!outcome
        .new_state
        .files
        .keys()
        .any(|key| key.ends_with(".msf")));
    for message in &outcome.messages {
        assert_eq!(message.source_kind, MailSourceKind::Thunderbird);
        assert!(message.offset.is_some());
    }

    // Root folder file with sibling .sbd discovery.
    let root_file = root.join("Inbox");
    let file_scan =
        scan_thunderbird(&root_file, &MailboxState::default(), &options).expect("scan inbox file");
    assert_eq!(file_scan.messages.len(), 3);
    assert_eq!(
        file_scan
            .messages
            .iter()
            .map(|message| message.source_file.as_str())
            .collect::<Vec<_>>(),
        expected_candidates
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
}

#[test]
fn mbox_incremental_append_partial_truncate_rotate_and_crash_replay() {
    let temp = tempdir().expect("temp dir");
    let mbox_path = temp.path().join("sa3.mbox");
    let options = MailScanOptions::default();
    let first_msg = simple_mbox_message("msg-1@test.invalid", "[SA3#900] First", "First body.");
    let second_msg = simple_mbox_message("msg-2@test.invalid", "[SA3#900] Second", "Second body.");
    let third_msg = simple_mbox_message("msg-3@test.invalid", "[SA3#900] Third", "Third body.");
    write_mbox(&mbox_path, &[first_msg, second_msg]);

    let initial = scan_mbox(&mbox_path, &MailboxState::default(), &options).expect("initial scan");
    assert_eq!(initial.messages.len(), 2);
    assert_eq!(
        initial
            .messages
            .iter()
            .map(|message| message.message_id.as_deref().unwrap())
            .collect::<Vec<_>>(),
        vec!["msg-1@test.invalid", "msg-2@test.invalid"]
    );
    let cursor = initial.new_state.files.get("sa3.mbox").unwrap();
    assert_eq!(
        cursor.last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );
    assert!(cursor.reached_eof);

    let unchanged = scan_mbox(&mbox_path, &initial.new_state, &options).expect("unchanged scan");
    assert!(unchanged.messages.is_empty());
    assert_eq!(unchanged.unchanged_files, 1);
    assert_eq!(unchanged.new_state, initial.new_state);

    // Append a complete message; only the new one is returned.
    {
        let mut file = OpenOptions::new().append(true).open(&mbox_path).unwrap();
        write!(file, "\n{third_msg}").unwrap();
    }
    let appended = scan_mbox(&mbox_path, &initial.new_state, &options).expect("append scan");
    assert_eq!(appended.messages.len(), 1);
    assert_eq!(
        appended.messages[0].message_id.as_deref(),
        Some("msg-3@test.invalid")
    );
    assert_eq!(
        appended
            .new_state
            .files
            .get("sa3.mbox")
            .unwrap()
            .last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );

    // Crash/idempotence: replaying with the pre-append state safely reprocesses
    // the same new message.
    let replay = scan_mbox(&mbox_path, &initial.new_state, &options).expect("crash replay");
    assert_eq!(replay.messages.len(), 1);
    assert_eq!(
        replay.messages[0].raw_sha256,
        appended.messages[0].raw_sha256
    );

    // Append a partial trailing message: deferred until completed.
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
    let deferred = scan_mbox(&mbox_path, &appended.new_state, &options).expect("partial scan");
    assert!(deferred.messages.is_empty());
    assert_eq!(deferred.deferred_partial_messages, 1);
    let partial_from_offset = appended
        .new_state
        .files
        .get("sa3.mbox")
        .unwrap()
        .last_complete_offset
        + 1;
    let deferred_cursor = deferred.new_state.files.get("sa3.mbox").unwrap();
    assert_eq!(deferred_cursor.last_complete_offset, partial_from_offset);
    assert!(deferred_cursor.last_complete_offset < fs::metadata(&mbox_path).unwrap().len());

    // Completing the partial message makes it available.
    {
        let mut file = OpenOptions::new().append(true).open(&mbox_path).unwrap();
        writeln!(file, " completed.").unwrap();
    }
    let completed =
        scan_mbox(&mbox_path, &deferred.new_state, &options).expect("completed partial scan");
    assert_eq!(completed.messages.len(), 1);
    assert_eq!(
        completed.messages[0].message_id.as_deref(),
        Some("partial@test.invalid")
    );
    assert!(completed.messages[0].body.contains("completed."));
    assert_eq!(
        completed
            .new_state
            .files
            .get("sa3.mbox")
            .unwrap()
            .last_complete_offset,
        fs::metadata(&mbox_path).unwrap().len()
    );

    // Truncation (same inode, smaller size) resets and reprocesses.
    let truncated_msg = simple_mbox_message(
        "msg-truncated@test.invalid",
        "[SA3#900] Truncated",
        "Fresh content.",
    );
    write_mbox(&mbox_path, std::slice::from_ref(&truncated_msg));
    let truncated = scan_mbox(&mbox_path, &completed.new_state, &options).expect("truncated scan");
    assert_eq!(truncated.messages.len(), 1);
    assert_eq!(
        truncated.messages[0].message_id.as_deref(),
        Some("msg-truncated@test.invalid")
    );
    assert!(truncated.reset_files.contains(&"sa3.mbox".to_owned()));

    // Rotation to a new inode resets and reprocesses.
    let rotated_path = temp.path().join("rotated.tmp");
    let rotated_msg = simple_mbox_message(
        "msg-rotated@test.invalid",
        "[SA3#900] Rotated",
        "Rotated content.",
    );
    write_mbox(&rotated_path, std::slice::from_ref(&rotated_msg));
    fs::rename(&rotated_path, &mbox_path).unwrap();
    let rotated = scan_mbox(&mbox_path, &truncated.new_state, &options).expect("rotated scan");
    assert_eq!(rotated.messages.len(), 1);
    assert_eq!(
        rotated.messages[0].message_id.as_deref(),
        Some("msg-rotated@test.invalid")
    );
    assert!(rotated.reset_files.contains(&"sa3.mbox".to_owned()));

    // Prefix change on the same inode resets and reprocesses.
    let prefix_msg_1 = simple_mbox_message(
        "prefix-1@test.invalid",
        "[SA3#900] Prefix one",
        "Prefix content one.",
    );
    let prefix_msg_2 = simple_mbox_message(
        "prefix-2@test.invalid",
        "[SA3#900] Prefix two",
        "Prefix content two.",
    );
    let old_len = fs::metadata(&mbox_path).unwrap().len() as usize;
    let new_content = format!("{prefix_msg_1}\n{prefix_msg_2}\n");
    assert!(new_content.len() >= old_len);
    fs::write(&mbox_path, new_content).unwrap();
    let prefix_reset =
        scan_mbox(&mbox_path, &rotated.new_state, &options).expect("prefix reset scan");
    assert_eq!(prefix_reset.messages.len(), 2);
    assert!(prefix_reset.reset_files.contains(&"sa3.mbox".to_owned()));
    assert_eq!(
        prefix_reset
            .messages
            .iter()
            .map(|message| message.message_id.as_deref().unwrap())
            .collect::<Vec<_>>(),
        vec!["prefix-1@test.invalid", "prefix-2@test.invalid"]
    );

    // State survives serde JSON round-trip.
    let json = serde_json::to_string(&prefix_reset.new_state).expect("serialize state");
    let restored: MailboxState = serde_json::from_str(&json).expect("deserialize state");
    let after_restore = scan_mbox(&mbox_path, &restored, &options).expect("restored state scan");
    assert!(after_restore.messages.is_empty());
    assert_eq!(after_restore.unchanged_files, 1);
}

#[test]
fn mbox_limits_defer_messages_and_skip_oversize_without_loss() {
    let temp = tempdir().expect("temp dir");
    let mbox_path = temp.path().join("limits.mbox");
    let first = simple_mbox_message("limit-1@test.invalid", "One", "First body.");
    let second = simple_mbox_message("limit-2@test.invalid", "Two", "Second body.");
    write_mbox(&mbox_path, &[first, second]);

    let limited_options = MailScanOptions {
        max_messages: 1,
        ..MailScanOptions::default()
    };
    let first_scan =
        scan_mbox(&mbox_path, &MailboxState::default(), &limited_options).expect("limited scan");
    assert_eq!(first_scan.messages.len(), 1);
    assert_eq!(
        first_scan.messages[0].message_id.as_deref(),
        Some("limit-1@test.invalid")
    );
    assert!(first_scan
        .warnings
        .iter()
        .any(|warning| warning.contains("max_messages")));
    let cursor = first_scan.new_state.files.get("limits.mbox").unwrap();
    assert!(!cursor.reached_eof);
    assert!(cursor.last_complete_offset < cursor.size);

    // Next scan with a larger budget continues at the deferred message.
    let full_options = MailScanOptions::default();
    let second_scan =
        scan_mbox(&mbox_path, &first_scan.new_state, &full_options).expect("continued scan");
    assert_eq!(second_scan.messages.len(), 1);
    assert_eq!(
        second_scan.messages[0].message_id.as_deref(),
        Some("limit-2@test.invalid")
    );
    assert!(
        second_scan
            .new_state
            .files
            .get("limits.mbox")
            .unwrap()
            .reached_eof
    );

    // Oversize message in the middle is skipped and recorded; surrounding
    // messages are still returned and the cursor advances past it.
    let oversize_path = temp.path().join("oversize.mbox");
    let small_a = simple_mbox_message("small-a@test.invalid", "Small A", "Small A body.");
    let huge_body = "x".repeat(600);
    let huge = simple_mbox_message("huge@test.invalid", "Huge", &huge_body);
    let small_b = simple_mbox_message("small-b@test.invalid", "Small B", "Small B body.");
    write_mbox(&oversize_path, &[small_a, huge, small_b]);
    let mut options = MailScanOptions::default();
    options.parse.max_message_bytes = 300;
    let outcome =
        scan_mbox(&oversize_path, &MailboxState::default(), &options).expect("oversize scan");
    assert_eq!(outcome.messages.len(), 2);
    assert_eq!(
        outcome
            .messages
            .iter()
            .map(|message| message.message_id.as_deref().unwrap())
            .collect::<Vec<_>>(),
        vec!["small-a@test.invalid", "small-b@test.invalid"]
    );
    assert_eq!(outcome.skipped_oversize_messages, 1);
    assert!(outcome
        .errors
        .iter()
        .any(|error| error.contains("max_message_bytes")));
    assert_eq!(
        outcome
            .new_state
            .files
            .get("oversize.mbox")
            .unwrap()
            .last_complete_offset,
        fs::metadata(&oversize_path).unwrap().len()
    );

    // Oversize EML file is skipped with an error and remembered.
    let eml_path = temp.path().join("oversize.eml");
    fs::write(&eml_path, format!("Subject: Huge\n\n{}", "y".repeat(600))).unwrap();
    let eml_outcome =
        scan_eml_tree(&eml_path, &EmlTreeState::default(), &options).expect("oversize eml");
    assert!(eml_outcome.messages.is_empty());
    assert!(eml_outcome
        .errors
        .iter()
        .any(|error| error.contains("max_message_bytes")));
    assert!(
        eml_outcome
            .new_state
            .files
            .get("oversize.eml")
            .unwrap()
            .oversize
    );
    let eml_again =
        scan_eml_tree(&eml_path, &eml_outcome.new_state, &options).expect("oversize eml rescan");
    assert!(eml_again.messages.is_empty());
    assert_eq!(eml_again.unchanged_files, 1);
}

#[test]
fn decoder_tables_rfc2047_folded_headers_and_addresses() {
    assert_eq!(decode_header_value("=?UTF-8?Q?caf=C3=A9?="), "café");
    assert_eq!(decode_header_value("=?UTF-8?B?Q2Fmw6k=?="), "Café");
    assert_eq!(decode_header_value("=?iso-8859-1?Q?Caf=E9?="), "Café");
    assert_eq!(
        decode_header_value("=?utf-8?Q?a?= =?utf-8?Q?b?="),
        "ab",
        "whitespace between adjacent encoded words is ignored"
    );
    assert_eq!(
        decode_header_value("[SA3#900] Broken =?UTF-8?Q?caf=C3=A9? text"),
        "[SA3#900] Broken =?UTF-8?Q?caf=C3=A9? text"
    );

    let raw =
        "From: \"Doe, John\" <john@test.invalid>, =?UTF-8?Q?Caf=C3=A9?= <cafe@test.invalid>\n\
        To: Alice <alice@test.invalid>, bob@test.invalid\n\
        Cc: Carol <carol@test.invalid>\n\
        Subject: =?UTF-8?Q?Caf=C3=A9_?=\n =?UTF-8?B?W1NBMyM5MDBd?=\n\
        Date: Tue, 13 Oct 2026 10:00:00 +0200\n\
        Message-ID:  <msg-address@test.invalid>  \n\
        \n\
        Body.\n";
    let message = parse_str(raw);
    assert_eq!(message.subject, "Café [SA3#900]");
    assert_eq!(
        message.from,
        "\"Doe, John\" <john@test.invalid>, Café <cafe@test.invalid>"
    );
    assert_eq!(message.to, "Alice <alice@test.invalid>, bob@test.invalid");
    assert_eq!(message.cc, "Carol <carol@test.invalid>");
    assert_eq!(
        message.date_utc.as_deref(),
        Some("2026-10-13T08:00:00.000000Z")
    );
    assert_eq!(
        message.message_id.as_deref(),
        Some("msg-address@test.invalid")
    );
    assert_eq!(message.status, ParseStatus::Ok);

    assert_eq!(
        parse_mail_date("Mon, 12 Oct 2026 09:00:00 -0500").as_deref(),
        Some("2026-10-12T14:00:00.000000Z")
    );
    assert_eq!(
        parse_mail_date("12 Oct 26 09:00 EST").as_deref(),
        Some("2026-10-12T14:00:00.000000Z")
    );
    assert_eq!(
        parse_mail_date("Mon, 12 Oct 2026 09:00:00 +0000 (UTC)").as_deref(),
        Some("2026-10-12T09:00:00.000000Z")
    );
    assert_eq!(parse_mail_date("not-a-date"), None);

    assert_eq!(
        clean_message_id("  <abc@test.invalid>  ").as_deref(),
        Some("abc@test.invalid")
    );
    assert_eq!(
        clean_message_id("abc@test.invalid").as_deref(),
        Some("abc@test.invalid")
    );
    assert_eq!(clean_message_id("<>"), None);
    assert_eq!(clean_message_id("   "), None);
}

#[test]
fn decoder_tables_transfer_encodings_charsets_multipart_and_attachments() {
    let quoted_printable = parse_str(
        "From: a@test.invalid\n\
         Subject: QP\n\
         Content-Type: text/plain; charset=utf-8\n\
         Content-Transfer-Encoding: quoted-printable\n\n\
         caf=C3=A9 =\nsoft break =ZZ\n",
    );
    assert_eq!(quoted_printable.body, "café soft break =ZZ");
    assert_eq!(quoted_printable.status, ParseStatus::Ok);

    let base64 = parse_str(
        "From: a@test.invalid\n\
         Subject: Base64\n\
         Content-Type: text/plain; charset=utf-8\n\
         Content-Transfer-Encoding: base64\n\n\
         Qm9keSB0ZXh0\n",
    );
    assert_eq!(base64.body, "Body text");

    let latin1 = parse_bytes(
        b"From: a@test.invalid\nSubject: Latin1\nContent-Type: text/plain; charset=iso-8859-1\n\ncaf\xe9\n",
    );
    assert_eq!(latin1.body, "café");

    let cp1252 = parse_bytes(
        b"From: a@test.invalid\nSubject: CP1252\nContent-Type: text/plain; charset=windows-1252\n\n\x80 \x93quote\x94\n",
    );
    assert_eq!(cp1252.body, "€ “quote”");

    let multipart_plain = parse_str(
        "From: a@test.invalid\n\
         Subject: Alternative\n\
         MIME-Version: 1.0\n\
         Content-Type: multipart/alternative; boundary=\"alt-1\"\n\n\
         --alt-1\n\
         Content-Type: text/html; charset=utf-8\n\n\
         <b>HTML loses</b>\n\
         --alt-1\n\
         Content-Type: text/plain; charset=utf-8\n\n\
         Plain wins &amp; stays.\n\
         --alt-1--\n",
    );
    assert_eq!(multipart_plain.body, "Plain wins &amp; stays.");
    assert_eq!(multipart_plain.status, ParseStatus::Ok);

    let multipart_html = parse_str(
        "From: a@test.invalid\n\
         Subject: HTML fallback\n\
         MIME-Version: 1.0\n\
         Content-Type: multipart/alternative; boundary=alt-2\n\n\
         --alt-2\n\
         Content-Type: text/html; charset=utf-8\n\n\
         <p>HTML &amp; <b>wins</b>&#x2011;here &#39;ok&#39;</p>\n\
         --alt-2--\n",
    );
    assert_eq!(multipart_html.body, "HTML & wins ‑here 'ok'");

    let mixed = parse_str(
        "From: a@test.invalid\n\
         Subject: Mixed\n\
         MIME-Version: 1.0\n\
         Content-Type: multipart/mixed; boundary=\"mix\"\n\n\
         --mix\n\
         Content-Type: text/plain; charset=utf-8\n\n\
         Hello body.\n\
         --mix\n\
         Content-Type: application/pdf; name=\"report.pdf\"\n\
         Content-Disposition: attachment; filename=\"report.pdf\"\n\
         Content-Transfer-Encoding: base64\n\n\
         JVBERi0=\n\
         --mix--\n",
    );
    assert_eq!(mixed.body, "Hello body.");
    assert_eq!(mixed.attachments.len(), 1);
    assert_eq!(mixed.attachments[0].filename.as_deref(), Some("report.pdf"));
    assert_eq!(mixed.attachments[0].content_type, "application/pdf");
    assert_eq!(
        mixed.attachments[0].disposition.as_deref(),
        Some("attachment")
    );
    assert_eq!(mixed.attachments[0].size, 5);
    assert_eq!(mixed.status, ParseStatus::Ok);
}

#[test]
fn decoder_tables_malformed_headers_truncated_mime_references_and_limits() {
    let malformed = parse_str(
        "From: a@test.invalid\n\
         BadHeaderWithoutColon\n\
         Subject: Still works\n\
         \n\
         Recovered body.\n",
    );
    assert_eq!(malformed.subject, "Still works");
    assert_eq!(malformed.body, "Recovered body.");
    assert_eq!(malformed.status, ParseStatus::Recovered);
    assert!(malformed
        .parse_errors
        .iter()
        .any(|error| error.contains("malformed header line")));

    let truncated_mime = parse_str(
        "From: a@test.invalid\n\
         Subject: Truncated\n\
         MIME-Version: 1.0\n\
         Content-Type: multipart/mixed; boundary=cut\n\n\
         --cut\n\
         Content-Type: text/plain; charset=utf-8\n\n\
         Recovered multipart body.\n",
    );
    assert_eq!(truncated_mime.body, "Recovered multipart body.");
    assert_eq!(truncated_mime.status, ParseStatus::Recovered);
    assert!(truncated_mime
        .parse_errors
        .iter()
        .any(|error| error.contains("missing closing boundary")));

    let refs = parse_str(
        "From: a@test.invalid\n\
         Subject: Refs\n\
         Message-ID: <root@test.invalid>\n\
         References: <r1@test.invalid> <r2@test.invalid>\n\
         In-Reply-To: <r2@test.invalid> <r9@test.invalid>\n\
         \n\
         Body.\n",
    );
    assert_eq!(refs.references, vec!["r1@test.invalid", "r2@test.invalid"]);
    assert_eq!(refs.in_reply_to.as_deref(), Some("r2@test.invalid"));
    assert_eq!(
        refs.thread_references,
        vec!["r1@test.invalid", "r2@test.invalid", "r9@test.invalid"]
    );

    let fallback_refs = parse_str(
        "From: a@test.invalid\n\
         Subject: Refs fallback\n\
         References: r1@test.invalid r2@test.invalid <r3@test.invalid>\n\
         \n\
         Body.\n",
    );
    assert_eq!(
        fallback_refs.references,
        vec!["r3@test.invalid"],
        "angle form takes precedence when any angle id is present"
    );

    let fallback_refs_plain = parse_str(
        "From: a@test.invalid\n\
         Subject: Refs plain\n\
         References: r1@test.invalid r2@test.invalid\n\
         \n\
         Body.\n",
    );
    assert_eq!(
        fallback_refs_plain.references,
        vec!["r1@test.invalid", "r2@test.invalid"]
    );

    let body_options = MailParseOptions {
        max_body_bytes: 5,
        ..MailParseOptions::default()
    };
    let limited_body = RawMailMessage::new(
        MailSourceKind::Eml,
        "memory",
        "message.eml",
        None,
        b"Subject: Limit\n\n0123456789".to_vec(),
    )
    .into_parsed(&body_options);
    assert_eq!(limited_body.body, "01234");
    assert!(limited_body.truncated);
    assert_eq!(limited_body.status, ParseStatus::Recovered);
    assert!(limited_body
        .parse_errors
        .iter()
        .any(|error| error.contains("decoded body exceeds")));

    let header_options = MailParseOptions {
        max_header_count: 1,
        ..MailParseOptions::default()
    };
    let limited_headers = RawMailMessage::new(
        MailSourceKind::Eml,
        "memory",
        "message.eml",
        None,
        b"Subject: Kept\nFrom: a@test.invalid\nTo: b@test.invalid\n\nBody.\n".to_vec(),
    )
    .into_parsed(&header_options);
    assert_eq!(limited_headers.subject, "Kept");
    assert!(limited_headers.truncated);
    assert!(limited_headers
        .parse_errors
        .iter()
        .any(|error| error.contains("header count exceeds")));

    let header_bytes_options = MailParseOptions {
        max_header_bytes: 12,
        ..MailParseOptions::default()
    };
    let limited_header_bytes = RawMailMessage::new(
        MailSourceKind::Eml,
        "memory",
        "message.eml",
        None,
        b"Subject: This header is long\n\nBody.\n".to_vec(),
    )
    .into_parsed(&header_bytes_options);
    assert!(limited_header_bytes.truncated);
    assert!(limited_header_bytes
        .parse_errors
        .iter()
        .any(|error| error.contains("header section exceeds")));
}

#[test]
fn generic_scan_source_dispatches_and_serializes_state() {
    let options = MailScanOptions::default();
    let corpus = fixture_path("mail/corpus.mbox");
    let outcome = scan_source(
        MailSourceKind::Mbox,
        &corpus,
        &MailSourceState::default(),
        &options,
    )
    .expect("generic mbox scan");
    assert_eq!(outcome.messages.len(), 13);
    let state = outcome.new_state;
    assert!(matches!(state, MailSourceState::Mbox(_)));
    let json = serde_json::to_string(&state).expect("serialize tagged state");
    let restored: MailSourceState = serde_json::from_str(&json).expect("deserialize state");
    let again = scan_source(MailSourceKind::Mbox, &corpus, &restored, &options)
        .expect("generic unchanged scan");
    assert!(again.messages.is_empty());
    assert_eq!(again.unchanged_files, 1);

    // Kind mismatch resets safely instead of failing.
    let eml_state = MailSourceState::Eml(EmlTreeState::default());
    let mismatch = scan_source(MailSourceKind::Mbox, &corpus, &eml_state, &options)
        .expect("mismatched state resets");
    assert_eq!(mismatch.messages.len(), 13);
    assert!(mismatch
        .warnings
        .iter()
        .any(|warning| warning.contains("state kind mismatch")));

    let eml_root = fixture_path("mail/eml_tree");
    let eml_outcome = scan_source(
        MailSourceKind::Eml,
        &eml_root,
        &MailSourceState::default(),
        &options,
    )
    .expect("generic eml scan");
    assert_eq!(eml_outcome.messages.len(), 3);
    assert!(matches!(eml_outcome.new_state, MailSourceState::Eml(_)));

    let tb_root = fixture_path("mail/thunderbird");
    let tb_outcome = scan_source(
        MailSourceKind::Thunderbird,
        &tb_root,
        &MailSourceState::default(),
        &options,
    )
    .expect("generic thunderbird scan");
    assert_eq!(tb_outcome.messages.len(), 3);
    assert!(matches!(
        tb_outcome.new_state,
        MailSourceState::Thunderbird(_)
    ));
}

#[test]
fn missing_and_unsupported_paths_are_errors() {
    let temp = tempdir().expect("temp dir");
    let missing = temp.path().join("missing.mbox");
    let error = scan_mbox(
        &missing,
        &MailboxState::default(),
        &MailScanOptions::default(),
    )
    .expect_err("missing mbox errors");
    assert!(error.to_string().contains("not found"));

    let empty_dir = temp.path().join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let error = scan_mbox(
        &empty_dir,
        &MailboxState::default(),
        &MailScanOptions::default(),
    )
    .expect_err("no mbox candidates errors");
    assert!(error.to_string().contains("no mbox files"));

    let not_eml = temp.path().join("note.txt");
    fs::write(&not_eml, "not mail").unwrap();
    let error = scan_eml_tree(
        &not_eml,
        &EmlTreeState::default(),
        &MailScanOptions::default(),
    )
    .expect_err("non-eml file errors");
    assert!(error.to_string().contains("not an .eml file"));

    let error = scan_eml_tree(
        &temp.path().join("missing-dir"),
        &EmlTreeState::default(),
        &MailScanOptions::default(),
    )
    .expect_err("missing eml path errors");
    assert!(error.to_string().contains("not found"));

    // An empty EML directory is valid and yields empty state.
    let outcome = scan_eml_tree(
        &empty_dir,
        &EmlTreeState::default(),
        &MailScanOptions::default(),
    )
    .expect("empty eml directory");
    assert!(outcome.messages.is_empty());
    assert!(outcome.new_state.files.is_empty());
}
