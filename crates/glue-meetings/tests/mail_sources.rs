//! Offline tests for named shared central mail sources and legacy mail
//! settings migration (S7-15).

use std::fs;
use std::path::Path;

use glue_meetings::config::{validate_config, MeetingConfig};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::blobs::{sha256_hex, BlobStatus};
use glue_meetings::mail::migration::{
    apply_legacy_migration_to_loaded, derive_legacy_source_name, migrate_legacy_mail,
    migrate_legacy_mail_config, migrate_legacy_mail_folder, migrate_legacy_mail_loaded,
    migrate_legacy_mail_raw_json, persist_migrated_config, LegacyMigrationOutcome, LegacySourceRef,
    MigrationError,
};
use glue_meetings::mail::sources::{
    add_source, edit_source, get_source, get_source_file_state, is_valid_source_name,
    list_enabled_sources, list_source_file_states, list_source_names, list_source_paths,
    list_sources, normalize_source_path, parse_source_kind, record_scan_result, reload_sources,
    remove_source, resolve_session_sources, resolve_session_sources_opt, set_enabled,
    validate_source_name, validate_timestamp, MailSourceError, MailSourceInput, MailSourceKind,
    MailSourceUpdate, ScanResultInput,
};
use glue_meetings::mail::store::{
    CentralMailStore, MessageQuery, NewCentralMessage, NewMailTag, SourceFileState,
};
use serde_json::{json, Value};
use tempfile::tempdir;

const T0: &str = "2026-10-12T08:00:00Z";
const T1: &str = "2026-10-12T09:00:00Z";
const T2: &str = "2026-10-12T10:00:00Z";
const T3: &str = "2026-10-12T11:00:00Z";
const T4: &str = "2026-10-12T12:00:00Z";
const T5: &str = "2026-10-12T13:00:00Z";
const T6: &str = "2026-10-12T14:00:00Z";
const T7: &str = "2026-10-12T15:00:00Z";
const T8: &str = "2026-10-12T16:00:00Z";
const T9: &str = "2026-10-12T17:00:00Z";

fn open_store(dir: &Path) -> CentralMailStore {
    CentralMailStore::open(dir).expect("open central mail store")
}

fn minimal_config() -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#130",
            "title": "SA3#130 Prague",
            "timezone": "Europe/Prague",
            "days": ["2026-10-12", "2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "10.10.10.10",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        }
    })
}

fn raw_message(id: &str, subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: Alice Example <alice@test.invalid>\n\
         To: SA3 Delegates <delegates@example.invalid>\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
         Message-ID: <{id}>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         {body}\n"
    )
    .into_bytes()
}

fn insert_test_message(store: &CentralMailStore, source_name: &str) -> String {
    let raw = raw_message(
        "s715@test.invalid",
        "[SA3#130] Shared mail",
        "Central body.",
    );
    let raw_sha256 = sha256_hex(&raw);
    let message = NewCentralMessage {
        raw_bytes: raw,
        raw_sha256: raw_sha256.clone(),
        body_text: Some("Central body.\n".to_owned()),
        body_sha256: None,
        message_id: Some("s715@test.invalid".to_owned()),
        subject: Some("[SA3#130] Shared mail".to_owned()),
        normalized_subject: Some("sa3#130 shared mail".to_owned()),
        from_addr: Some("Alice Example <alice@test.invalid>".to_owned()),
        to_addrs: Some("SA3 Delegates <delegates@example.invalid>".to_owned()),
        cc_addrs: Some(String::new()),
        date_utc: Some("2026-10-12T09:00:00.000000Z".to_owned()),
        references: Vec::new(),
        in_reply_to: None,
        parse_status: "ok".to_owned(),
        tags: vec![NewMailTag::new("[SA3#130]", "SA3#130", 0, true)],
        source_name: source_name.to_owned(),
        file_key: "mail.mbox".to_owned(),
        message_key: Some("mail.mbox@0".to_owned()),
        discovered_at: T1.to_owned(),
        ingested_at: T1.to_owned(),
    };
    let stored = store.insert_message(message).expect("insert message");
    assert!(stored.created);
    raw_sha256
}

fn source_file_state(source_name: &str, file_key: &str, updated_at: &str) -> SourceFileState {
    SourceFileState {
        source_name: source_name.to_owned(),
        file_key: file_key.to_owned(),
        inode: Some(42),
        size_bytes: Some(128),
        mtime_ns: Some(1_760_000_000_000_000_000),
        prefix_sha256: Some(sha256_hex(b"From x@test\n")),
        last_complete_offset: 128,
        status: "ok".to_owned(),
        error: None,
        updated_at: updated_at.to_owned(),
    }
}

fn assert_validation(result: Result<impl std::fmt::Debug, MailSourceError>, field: &str) {
    match result {
        Err(MailSourceError::Validation { field: actual, .. }) => assert_eq!(actual, field),
        other => panic!("expected validation error on {field}, got {other:?}"),
    }
}

#[test]
fn crud_add_get_list_edit_enable_remove_and_validation() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());

    let zeta = add_source(
        &store,
        &MailSourceInput::new("zeta", MailSourceKind::Mbox, "/synthetic/mail/./z.mbox"),
        T1,
    )
    .expect("add zeta");
    assert_eq!(zeta.name, "zeta");
    assert_eq!(zeta.kind, MailSourceKind::Mbox);
    assert_eq!(zeta.kind_str(), "mbox");
    assert_eq!(zeta.path, "/synthetic/mail/z.mbox");
    assert!(zeta.enabled);
    assert_eq!(zeta.created_at, T1);
    assert_eq!(zeta.updated_at, T1);
    assert_eq!(zeta.config_revision, 1);
    assert_eq!(zeta.last_scan_at, None);
    assert_eq!(zeta.last_success_at, None);
    assert_eq!(zeta.last_error, None);
    assert!(zeta.is_healthy());
    assert_eq!(zeta.path_buf(), Path::new("/synthetic/mail/z.mbox"));

    let alpha = add_source(
        &store,
        &MailSourceInput::new(
            "alpha",
            MailSourceKind::Eml,
            "/synthetic/mail/tree//eml/../eml",
        )
        .with_enabled(false),
        T2,
    )
    .expect("add alpha");
    assert_eq!(alpha.path, "/synthetic/mail/tree/eml");
    assert!(!alpha.enabled);

    add_source(
        &store,
        &MailSourceInput::new("mid", MailSourceKind::Thunderbird, "/synthetic/tb"),
        T3,
    )
    .expect("add mid");

    assert_eq!(
        get_source(&store, "alpha").expect("get"),
        Some(alpha.clone())
    );
    assert_eq!(get_source(&store, "missing").expect("get"), None);

    let listed = list_sources(&store).expect("list");
    assert_eq!(
        listed
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "mid", "zeta"]
    );
    assert_eq!(
        list_source_names(&store).expect("names"),
        vec!["alpha".to_owned(), "mid".to_owned(), "zeta".to_owned()]
    );
    assert_eq!(
        list_enabled_sources(&store)
            .expect("enabled")
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["mid", "zeta"]
    );
    assert_eq!(
        list_source_paths(&store).expect("paths"),
        vec![
            (
                "alpha".to_owned(),
                Path::new("/synthetic/mail/tree/eml").to_path_buf()
            ),
            ("mid".to_owned(), Path::new("/synthetic/tb").to_path_buf()),
            (
                "zeta".to_owned(),
                Path::new("/synthetic/mail/z.mbox").to_path_buf()
            ),
        ]
    );

    // Duplicate names and duplicate normalized paths are rejected atomically.
    match add_source(
        &store,
        &MailSourceInput::new("zeta", MailSourceKind::Mbox, "/synthetic/other.mbox"),
        T4,
    ) {
        Err(MailSourceError::DuplicateName { name }) => assert_eq!(name, "zeta"),
        other => panic!("expected duplicate name, got {other:?}"),
    }
    match add_source(
        &store,
        &MailSourceInput::new("other", MailSourceKind::Mbox, "/synthetic/mail/z.mbox"),
        T4,
    ) {
        Err(MailSourceError::DuplicatePath { existing, path }) => {
            assert_eq!(existing, "zeta");
            assert_eq!(path, "/synthetic/mail/z.mbox");
        }
        other => panic!("expected duplicate path, got {other:?}"),
    }
    match add_source(
        &store,
        &MailSourceInput::new("other2", MailSourceKind::Mbox, "/synthetic/mail/./z.mbox"),
        T4,
    ) {
        Err(MailSourceError::DuplicatePath { existing, .. }) => assert_eq!(existing, "zeta"),
        other => panic!("expected normalized duplicate path, got {other:?}"),
    }
    assert_eq!(list_sources(&store).expect("list").len(), 3);

    // Name validation.
    assert!(is_valid_source_name("Mail_Box-1.2"));
    assert!(is_valid_source_name(&"a".repeat(64)));
    assert!(!is_valid_source_name(&"a".repeat(65)));
    assert!(validate_source_name("Mail_Box-1.2").is_ok());
    for invalid in [
        "",
        " ",
        "bad name",
        "all",
        "ALL",
        ".",
        "..",
        "a/b",
        "a#b",
        "trailing\n",
    ] {
        assert_validation(validate_source_name(invalid), "name");
        assert_validation(
            add_source(
                &store,
                &MailSourceInput::new(invalid, MailSourceKind::Mbox, "/synthetic/invalid.mbox"),
                T4,
            ),
            "name",
        );
    }
    assert_validation(
        add_source(
            &store,
            &MailSourceInput::new(
                "a".repeat(65),
                MailSourceKind::Mbox,
                "/synthetic/invalid.mbox",
            ),
            T4,
        ),
        "name",
    );

    // Path validation and normalization.
    assert_eq!(
        normalize_source_path("/a//b/./c/../d/").expect("normalize"),
        "/a/b/d"
    );
    assert_eq!(normalize_source_path("/").expect("root"), "/");
    for invalid_path in [
        "",
        " ",
        "relative/path",
        "/bad\npath",
        "/bad\u{7f}path",
        "/../etc",
        "/a/../../etc",
    ] {
        assert_validation(normalize_source_path(invalid_path), "path");
        assert_validation(
            add_source(
                &store,
                &MailSourceInput::new("badpath", MailSourceKind::Mbox, invalid_path),
                T4,
            ),
            "path",
        );
    }
    let long_path = format!("/{}", "a".repeat(5000));
    assert_validation(normalize_source_path(&long_path), "path");
    assert_eq!(list_sources(&store).expect("list").len(), 3);

    // Kind parsing/aliases and Display.
    assert_eq!(parse_source_kind("mbox").unwrap(), MailSourceKind::Mbox);
    assert_eq!(parse_source_kind("EML").unwrap(), MailSourceKind::Eml);
    assert_eq!(parse_source_kind("eml_dir").unwrap(), MailSourceKind::Eml);
    assert_eq!(parse_source_kind("eml-tree").unwrap(), MailSourceKind::Eml);
    assert_eq!(
        parse_source_kind("thunderbird").unwrap(),
        MailSourceKind::Thunderbird
    );
    assert!(matches!(
        parse_source_kind("carrier-pigeon"),
        Err(MailSourceError::InvalidKind { .. })
    ));
    assert_eq!(MailSourceKind::Eml.to_string(), "eml");

    // Timestamp validation.
    assert!(matches!(
        validate_timestamp("created_at", "not-a-time"),
        Err(MailSourceError::InvalidTimestamp {
            field: "created_at"
        })
    ));
    assert!(matches!(
        add_source(
            &store,
            &MailSourceInput::new("badtime", MailSourceKind::Mbox, "/synthetic/badtime.mbox"),
            "not-a-time"
        ),
        Err(MailSourceError::InvalidTimestamp {
            field: "created_at"
        })
    ));
    assert_eq!(list_sources(&store).expect("list").len(), 3);

    // Edit path/kind/enabled bumps revision and updated_at.
    let edited = edit_source(
        &store,
        "zeta",
        &MailSourceUpdate::default()
            .path("/synthetic/mail/z2.mbox")
            .enabled(false),
        T4,
    )
    .expect("edit zeta");
    assert_eq!(edited.path, "/synthetic/mail/z2.mbox");
    assert!(!edited.enabled);
    assert_eq!(edited.created_at, T1);
    assert_eq!(edited.updated_at, T4);
    assert_eq!(edited.config_revision, 2);

    // No-op edit leaves timestamps/revision untouched.
    let noop = edit_source(
        &store,
        "zeta",
        &MailSourceUpdate::default()
            .path("/synthetic/mail/./z2.mbox")
            .enabled(false),
        T5,
    )
    .expect("noop edit");
    assert_eq!(noop, edited);

    // Kind change bumps revision.
    let kind_changed = edit_source(
        &store,
        "zeta",
        &MailSourceUpdate::default().kind(MailSourceKind::Eml),
        T6,
    )
    .expect("kind edit");
    assert_eq!(kind_changed.kind, MailSourceKind::Eml);
    assert_eq!(kind_changed.config_revision, 3);
    assert_eq!(kind_changed.updated_at, T6);

    // Duplicate path on edit is rejected without changing the source.
    match edit_source(
        &store,
        "zeta",
        &MailSourceUpdate::default().path("/synthetic/tb"),
        T7,
    ) {
        Err(MailSourceError::DuplicatePath { existing, path }) => {
            assert_eq!(existing, "mid");
            assert_eq!(path, "/synthetic/tb");
        }
        other => panic!("expected duplicate path edit error, got {other:?}"),
    }
    assert_eq!(
        get_source(&store, "zeta").expect("get").unwrap().path,
        "/synthetic/mail/z2.mbox"
    );
    assert!(matches!(
        edit_source(&store, "missing", &MailSourceUpdate::default(), T7),
        Err(MailSourceError::NotFound { .. })
    ));

    // set_enabled toggles and is a no-op when already in that state.
    let mid_disabled = set_enabled(&store, "mid", false, T7).expect("disable mid");
    assert!(!mid_disabled.enabled);
    assert_eq!(mid_disabled.config_revision, 2);
    assert_eq!(mid_disabled.updated_at, T7);
    let mid_noop = set_enabled(&store, "mid", false, T8).expect("noop disable");
    assert_eq!(mid_noop, mid_disabled);
    let mid_enabled = set_enabled(&store, "mid", true, T9).expect("enable mid");
    assert!(mid_enabled.enabled);
    assert_eq!(mid_enabled.config_revision, 3);
    assert_eq!(mid_enabled.updated_at, T9);

    // Remove returns the removed row; a second remove is NotFound.
    let removed = remove_source(&store, "alpha").expect("remove alpha");
    assert_eq!(removed.name, "alpha");
    assert_eq!(get_source(&store, "alpha").expect("get"), None);
    assert!(matches!(
        remove_source(&store, "alpha"),
        Err(MailSourceError::NotFound { .. })
    ));
    assert_eq!(
        list_source_names(&store).expect("names"),
        vec!["mid".to_owned(), "zeta".to_owned()]
    );

    // A removed name/path may be added again as a fresh source.
    let re_added = add_source(
        &store,
        &MailSourceInput::new("alpha", MailSourceKind::Eml, "/synthetic/mail/tree/eml"),
        T9,
    )
    .expect("re-add alpha");
    assert_eq!(re_added.config_revision, 1);
    assert_eq!(re_added.created_at, T9);
}

#[test]
fn scan_results_update_health_without_touching_config_revision() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    add_source(
        &store,
        &MailSourceInput::new("scanme", MailSourceKind::Mbox, "/synthetic/scan.mbox"),
        T1,
    )
    .expect("add");

    let failed = record_scan_result(
        &store,
        "scanme",
        &ScanResultInput::failure("  permission denied  "),
        T2,
    )
    .expect("failure");
    assert_eq!(failed.last_scan_at.as_deref(), Some(T2));
    assert_eq!(failed.last_success_at, None);
    assert_eq!(failed.last_error.as_deref(), Some("permission denied"));
    assert!(!failed.is_healthy());
    assert_eq!(failed.config_revision, 1);
    assert_eq!(failed.updated_at, T1);

    let succeeded =
        record_scan_result(&store, "scanme", &ScanResultInput::success(), T3).expect("success");
    assert_eq!(succeeded.last_scan_at.as_deref(), Some(T3));
    assert_eq!(succeeded.last_success_at.as_deref(), Some(T3));
    assert_eq!(succeeded.last_error, None);
    assert!(succeeded.is_healthy());
    assert_eq!(succeeded.config_revision, 1);
    assert_eq!(succeeded.updated_at, T1);

    // A later failure keeps the last successful timestamp.
    let failed_again = record_scan_result(
        &store,
        "scanme",
        &ScanResultInput::failure("partial read"),
        T4,
    )
    .expect("failure again");
    assert_eq!(failed_again.last_scan_at.as_deref(), Some(T4));
    assert_eq!(failed_again.last_success_at.as_deref(), Some(T3));
    assert_eq!(failed_again.last_error.as_deref(), Some("partial read"));
    assert!(!failed_again.is_healthy());
    assert_eq!(failed_again.config_revision, 1);

    // Success clears stale errors even if the input carries an error text.
    let cleared = record_scan_result(
        &store,
        "scanme",
        &ScanResultInput {
            success: true,
            error: Some("stale".to_owned()),
        },
        T5,
    )
    .expect("clear");
    assert_eq!(cleared.last_success_at.as_deref(), Some(T5));
    assert_eq!(cleared.last_error, None);
    assert!(cleared.is_healthy());

    // Invalid scan results leave the stored row unchanged.
    assert_validation(
        record_scan_result(
            &store,
            "scanme",
            &ScanResultInput {
                success: false,
                error: None,
            },
            T6,
        ),
        "last_error",
    );
    assert_validation(
        record_scan_result(&store, "scanme", &ScanResultInput::failure("   "), T6),
        "last_error",
    );
    assert_validation(
        record_scan_result(
            &store,
            "scanme",
            &ScanResultInput::failure("bad\0error"),
            T6,
        ),
        "last_error",
    );
    assert_validation(
        record_scan_result(
            &store,
            "scanme",
            &ScanResultInput::failure("x".repeat(4097)),
            T6,
        ),
        "last_error",
    );
    assert!(matches!(
        record_scan_result(&store, "scanme", &ScanResultInput::success(), "bad-time"),
        Err(MailSourceError::InvalidTimestamp {
            field: "last_scan_at"
        })
    ));
    assert!(matches!(
        record_scan_result(&store, "missing", &ScanResultInput::success(), T6),
        Err(MailSourceError::NotFound { .. })
    ));
    let unchanged = get_source(&store, "scanme").expect("get").unwrap();
    assert_eq!(unchanged.last_scan_at.as_deref(), Some(T5));
    assert_eq!(unchanged.last_error, None);

    // The maximum bounded error length is accepted.
    let max_error = "e".repeat(4096);
    let failed_max = record_scan_result(
        &store,
        "scanme",
        &ScanResultInput::failure(max_error.clone()),
        T7,
    )
    .expect("max error");
    assert_eq!(failed_max.last_error.as_deref(), Some(max_error.as_str()));
}

#[test]
fn removing_or_editing_sources_retains_central_mail_and_documents_cursor_policy() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());

    // A synthetic read-only mailbox file must never be modified by config CRUD.
    let mailbox_path = dir.path().join("mailbox.mbox");
    let mailbox_bytes = b"From sender@test.invalid Mon Oct 12 09:00:00 2026\nSubject: x\n\nbody\n";
    fs::write(&mailbox_path, mailbox_bytes).expect("write mailbox");
    let mailbox = mailbox_path.to_str().unwrap().to_owned();

    add_source(
        &store,
        &MailSourceInput::new("retain", MailSourceKind::Mbox, &mailbox),
        T1,
    )
    .expect("add retain");
    add_source(
        &store,
        &MailSourceInput::new("cursor", MailSourceKind::Mbox, &mailbox),
        T1,
    )
    .expect_err("same path duplicate");
    let other_path = dir.path().join("other.mbox");
    add_source(
        &store,
        &MailSourceInput::new("cursor", MailSourceKind::Mbox, other_path.to_str().unwrap()),
        T1,
    )
    .expect("add cursor");

    let raw_sha256 = insert_test_message(&store, "retain");
    store
        .upsert_source_file(&source_file_state("retain", "mail.mbox", T1))
        .expect("upsert retain state");
    store
        .upsert_source_file(&source_file_state("cursor", "other.mbox", T1))
        .expect("upsert cursor state");

    assert_eq!(
        get_source_file_state(&store, "retain", "mail.mbox")
            .expect("state")
            .map(|state| state.file_key),
        Some("mail.mbox".to_owned())
    );
    assert_eq!(
        list_source_file_states(&store, "retain")
            .expect("states")
            .len(),
        1
    );

    let before = store.storage_report().expect("report");
    assert_eq!(before.sources, 2);
    assert_eq!(before.source_files, 2);
    assert_eq!(before.messages, 1);
    assert_eq!(before.tags, 1);
    assert_eq!(before.occurrences, 1);
    assert!(store.verify_blobs().expect("verify").is_healthy());

    // Editing enabled state keeps cursor state.
    set_enabled(&store, "cursor", false, T2).expect("disable cursor");
    assert_eq!(
        list_source_file_states(&store, "cursor")
            .expect("states")
            .len(),
        1
    );
    // Editing the path clears old-location cursor state but retains mail.
    edit_source(
        &store,
        "cursor",
        &MailSourceUpdate::default().path(dir.path().join("moved.mbox").to_str().unwrap()),
        T3,
    )
    .expect("move cursor");
    assert!(list_source_file_states(&store, "cursor")
        .expect("states")
        .is_empty());
    assert_eq!(
        store.storage_report().expect("report").messages,
        1,
        "central messages are never deleted by source edits"
    );

    // Removing the source config retains central messages, tags, occurrences,
    // blobs and cursor audit rows.
    let removed = remove_source(&store, "retain").expect("remove retain");
    assert_eq!(removed.name, "retain");
    let after = store.storage_report().expect("report");
    assert_eq!(after.sources, 1);
    assert_eq!(after.source_files, 1);
    assert_eq!(after.messages, 1);
    assert_eq!(after.tags, 1);
    assert_eq!(after.occurrences, 1);
    assert!(list_source_file_states(&store, "cursor")
        .expect("states")
        .is_empty());

    assert!(store
        .get_message_by_raw_sha256(&raw_sha256)
        .expect("message")
        .is_some());
    assert_eq!(store.list_tags(&raw_sha256).expect("tags").len(), 1);
    assert_eq!(
        store
            .list_occurrences_for_message(&raw_sha256)
            .expect("occurrences")
            .len(),
        1
    );
    assert!(store
        .blobs()
        .check(&raw_sha256)
        .expect("check")
        .is_present());
    assert!(store.verify_blobs().expect("verify").is_healthy());
    assert_eq!(
        get_source_file_state(&store, "retain", "mail.mbox")
            .expect("state")
            .map(|state| state.file_key),
        Some("mail.mbox".to_owned())
    );
    let messages = store
        .list_messages(&MessageQuery::new().source_name("retain"))
        .expect("query");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].raw_sha256, raw_sha256);

    assert_eq!(
        fs::read(&mailbox_path).expect("read mailbox"),
        mailbox_bytes
    );
    assert!(store.blobs().check(&raw_sha256).expect("check") != BlobStatus::Missing);
}

#[test]
fn session_selection_resolution_and_reload_revision() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());

    add_source(
        &store,
        &MailSourceInput::new("alpha", MailSourceKind::Mbox, "/synthetic/a.mbox"),
        T1,
    )
    .expect("alpha");
    add_source(
        &store,
        &MailSourceInput::new("beta", MailSourceKind::Eml, "/synthetic/b.eml"),
        T1,
    )
    .expect("beta");
    add_source(
        &store,
        &MailSourceInput::new("gamma", MailSourceKind::Thunderbird, "/synthetic/g")
            .with_enabled(false),
        T1,
    )
    .expect("gamma");

    let all = resolve_session_sources(&store, &[]).expect("all");
    assert_eq!(
        all.iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    assert_eq!(
        resolve_session_sources_opt(&store, None)
            .expect("none")
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    let explicit = resolve_session_sources(&store, &["beta".to_owned(), "alpha".to_owned()])
        .expect("explicit");
    assert_eq!(
        explicit
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["beta", "alpha"]
    );
    assert_eq!(
        resolve_session_sources_opt(&store, Some(&["alpha".to_owned()]))
            .expect("some")
            .len(),
        1
    );

    assert!(matches!(
        resolve_session_sources(&store, &["missing".to_owned()]),
        Err(MailSourceError::UnknownSource { .. })
    ));
    assert!(matches!(
        resolve_session_sources(&store, &["gamma".to_owned()]),
        Err(MailSourceError::Disabled { .. })
    ));
    assert!(matches!(
        resolve_session_sources(&store, &["alpha".to_owned(), "alpha".to_owned()]),
        Err(MailSourceError::DuplicateSelection { .. })
    ));
    assert_validation(
        resolve_session_sources(&store, &["bad name".to_owned()]),
        "name",
    );

    // Newly added enabled sources join the default "all" selection.
    add_source(
        &store,
        &MailSourceInput::new("delta", MailSourceKind::Mbox, "/synthetic/d.mbox"),
        T2,
    )
    .expect("delta");
    assert_eq!(
        resolve_session_sources(&store, &[])
            .expect("all with delta")
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta", "delta"]
    );
    assert_eq!(
        resolve_session_sources(&store, &["alpha".to_owned()])
            .expect("explicit unaffected")
            .len(),
        1
    );

    // Reload fingerprint changes on config changes, not scan results.
    let r1 = reload_sources(&store).expect("reload");
    assert_eq!(r1.sources.len(), 4);
    assert_eq!(r1.config_revision.len(), 64);
    record_scan_result(&store, "alpha", &ScanResultInput::success(), T3).expect("scan");
    let r2 = reload_sources(&store).expect("reload");
    assert_eq!(r2.config_revision, r1.config_revision);
    assert_eq!(r2.sources[0].last_scan_at.as_deref(), Some(T3));

    set_enabled(&store, "gamma", true, T4).expect("enable gamma");
    let r3 = reload_sources(&store).expect("reload");
    assert_ne!(r3.config_revision, r1.config_revision);
    assert_eq!(
        resolve_session_sources(&store, &[])
            .expect("all with gamma")
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta", "delta", "gamma"]
    );

    edit_source(
        &store,
        "delta",
        &MailSourceUpdate::default().path("/synthetic/d2.mbox"),
        T5,
    )
    .expect("edit delta");
    let r4 = reload_sources(&store).expect("reload");
    assert_ne!(r4.config_revision, r3.config_revision);

    remove_source(&store, "beta").expect("remove beta");
    let r5 = reload_sources(&store).expect("reload");
    assert_ne!(r5.config_revision, r4.config_revision);
    assert_eq!(
        r5.sources
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "delta", "gamma"]
    );

    // Fingerprint is stable across reopening the store.
    drop(store);
    let reopened = open_store(dir.path());
    assert_eq!(
        reload_sources(&reopened)
            .expect("reload reopened")
            .config_revision,
        r5.config_revision
    );
}

#[test]
fn legacy_migration_is_deterministic_idempotent_and_reuses_sources() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let missing_mbox = dir.path().join("missing.mbox");
    let missing_mbox_text = missing_mbox.to_str().unwrap().to_owned();
    let missing_eml = dir.path().join("missing-eml-tree");
    let missing_eml_text = missing_eml.to_str().unwrap().to_owned();

    let mut data = minimal_config();
    data["mail"] = json!({"kind": "mbox", "path": missing_mbox_text});
    data["unknown_root"] = json!({"keep": true});
    data["mail"]["unknown_mail"] = json!(1);
    let loaded = MeetingConfig::from_json_value(&data).expect("legacy config");
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("unknown_root: unknown key ignored")));

    let expected_name =
        derive_legacy_source_name("SA3#130", MailSourceKind::Mbox, &missing_mbox_text);
    assert!(expected_name.starts_with("legacy-sa3-130-"));
    assert!(is_valid_source_name(&expected_name));
    assert!(expected_name.len() <= 64);

    let first =
        migrate_legacy_mail_loaded(&store, &loaded, "SA3#130", None, T1).expect("migrate mbox");
    assert!(first.legacy_present);
    assert!(!first.reused);
    assert_eq!(first.sources.len(), 1);
    assert_eq!(first.sources[0].name, expected_name);
    assert_eq!(first.sources[0].kind, MailSourceKind::Mbox);
    assert_eq!(first.sources[0].path, missing_mbox_text);
    assert!(first
        .warnings
        .iter()
        .any(|warning| warning.contains("does not exist on host")));
    assert_eq!(first.primary_source_name(), Some(expected_name.as_str()));
    assert_eq!(first.source_names(), vec![expected_name.clone()]);

    let stored = get_source(&store, &expected_name)
        .expect("get")
        .expect("stored source");
    assert_eq!(stored.kind, MailSourceKind::Mbox);
    assert_eq!(stored.path, missing_mbox_text);
    assert!(stored.enabled);
    assert_eq!(stored.created_at, T1);
    assert_eq!(stored.config_revision, 1);

    // Repeat migration is idempotent and reuses the source.
    let second = migrate_legacy_mail(&store, &loaded, "SA3#130", T2).expect("repeat");
    assert!(second.legacy_present);
    assert!(second.reused);
    assert_eq!(second.sources[0].name, expected_name);
    assert_eq!(list_sources(&store).expect("list").len(), 1);
    assert_eq!(
        get_source(&store, &expected_name)
            .expect("get")
            .unwrap()
            .created_at,
        T1
    );

    // EML legacy block uses eml_dir and ignores legacy path with a warning.
    let mut eml_data = minimal_config();
    eml_data["mail"] = json!({
        "kind": "eml",
        "path": "/ignored/path",
        "eml_dir": missing_eml_text
    });
    let eml_loaded = MeetingConfig::from_json_value(&eml_data).expect("eml config");
    let eml = migrate_legacy_mail_config(&store, &eml_loaded.config, "SA3#130", None, T3)
        .expect("migrate eml");
    assert!(eml.legacy_present);
    assert!(!eml.reused);
    let eml_name = derive_legacy_source_name("SA3#130", MailSourceKind::Eml, &missing_eml_text);
    assert_eq!(eml.sources[0].name, eml_name);
    assert_eq!(eml.sources[0].kind, MailSourceKind::Eml);
    assert_eq!(eml.sources[0].path, missing_eml_text);
    assert!(eml
        .warnings
        .iter()
        .any(|warning| warning.contains("legacy mail.path ignored")));
    assert!(eml
        .warnings
        .iter()
        .any(|warning| warning.contains("does not exist on host")));
    assert_eq!(list_sources(&store).expect("list").len(), 2);

    // No legacy mail block: no source, no error (even with an unused bad now).
    let no_mail = MeetingConfig::from_json_value(&minimal_config()).expect("minimal");
    let none = migrate_legacy_mail_loaded(&store, &no_mail, "SA3#130", None, "not-a-time")
        .expect("no mail block");
    assert!(!none.legacy_present);
    assert!(!none.reused);
    assert!(none.sources.is_empty());
    assert!(none.warnings.is_empty());
    assert_eq!(list_sources(&store).expect("list").len(), 2);

    // Reuse existing manually named source with same kind+normalized path.
    let shared_path = dir.path().join("shared.mbox");
    let shared_text = shared_path.to_str().unwrap().to_owned();
    add_source(
        &store,
        &MailSourceInput::new("ops-mail", MailSourceKind::Mbox, &shared_text),
        T0,
    )
    .expect("manual source");
    let mut shared_data = minimal_config();
    shared_data["mail"] = json!({"kind": "mbox", "path": shared_text});
    let shared_loaded = MeetingConfig::from_json_value(&shared_data).expect("shared config");
    let reused = migrate_legacy_mail_loaded(&store, &shared_loaded, "other-session", None, T4)
        .expect("reuse manual");
    assert!(reused.legacy_present);
    assert!(reused.reused);
    assert_eq!(reused.sources[0].name, "ops-mail");
    assert_eq!(list_sources(&store).expect("list").len(), 3);

    // Disabled reused source stays disabled and yields a warning.
    set_enabled(&store, "ops-mail", false, T4).expect("disable ops-mail");
    let reused_disabled =
        migrate_legacy_mail_loaded(&store, &shared_loaded, "other-session", None, T5)
            .expect("reuse disabled");
    assert!(reused_disabled.reused);
    assert_eq!(reused_disabled.sources[0].name, "ops-mail");
    assert!(reused_disabled
        .warnings
        .iter()
        .any(|warning| warning.contains("disabled")));
    assert!(
        !get_source(&store, "ops-mail")
            .expect("get")
            .unwrap()
            .enabled
    );
}

#[test]
fn legacy_migration_raw_json_edge_cases_collisions_and_atomic_failures() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());

    // Missing/null/empty raw mail blocks are no-ops.
    for raw in [
        json!({}),
        json!({"mail": null}),
        json!({"mail": {}}),
        json!({"mail": {"kind": "", "path": "", "eml_dir": null}}),
    ] {
        let outcome =
            migrate_legacy_mail_raw_json(&store, &raw, "slug", None, T1).expect("empty mail");
        assert!(!outcome.legacy_present, "{raw}");
        assert!(outcome.sources.is_empty(), "{raw}");
        assert!(outcome.warnings.is_empty(), "{raw}: {:?}", outcome.warnings);
    }
    assert!(list_sources(&store).expect("list").is_empty());

    // Malformed/unsupported blocks warn and skip without error.
    let bad_kind = migrate_legacy_mail_raw_json(
        &store,
        &json!({"mail": {"kind": "thunderbird", "path": "/synthetic/x"}}),
        "slug",
        None,
        T1,
    )
    .expect("unsupported kind");
    assert!(bad_kind.legacy_present);
    assert!(bad_kind.sources.is_empty());
    assert!(bad_kind
        .warnings
        .iter()
        .any(|warning| warning.contains("unsupported legacy mail.kind")));

    let missing_path =
        migrate_legacy_mail_raw_json(&store, &json!({"mail": {"kind": "mbox"}}), "slug", None, T1)
            .expect("missing path");
    assert!(missing_path.legacy_present);
    assert!(missing_path.sources.is_empty());
    assert!(missing_path
        .warnings
        .iter()
        .any(|warning| warning.contains("no path")));

    let not_object =
        migrate_legacy_mail_raw_json(&store, &json!({"mail": "oops"}), "slug", None, T1)
            .expect("not object");
    assert!(not_object.legacy_present);
    assert!(not_object.sources.is_empty());
    assert!(not_object
        .warnings
        .iter()
        .any(|warning| warning.contains("not an object")));

    // Relative legacy paths resolve against the supplied folder path.
    let folder = dir.path().join("session-folder");
    let relative_raw = json!({"mail": {"kind": "mbox", "path": "mail/box.mbox"}});
    let without_folder =
        migrate_legacy_mail_raw_json(&store, &relative_raw, "slug", None, T1).expect("relative");
    assert!(without_folder.sources.is_empty());
    assert!(without_folder
        .warnings
        .iter()
        .any(|warning| warning.contains("relative")));
    assert!(list_sources(&store).expect("list").is_empty());

    let with_folder =
        migrate_legacy_mail_raw_json(&store, &relative_raw, "slug", Some(&folder), T1)
            .expect("relative with folder");
    let expected_relative =
        normalize_source_path(folder.join("mail/box.mbox").to_str().unwrap()).expect("normalize");
    assert_eq!(with_folder.sources[0].path, expected_relative);
    assert_eq!(list_sources(&store).expect("list").len(), 1);

    // Deterministic name collision gets a numeric suffix.
    let collision_store_dir = dir.path().join("collision-store");
    let collision_store = open_store(&collision_store_dir);
    let p1 = dir.path().join("p1.mbox");
    let p2 = dir.path().join("p2.mbox");
    let p1_text = p1.to_str().unwrap().to_owned();
    let p2_text = p2.to_str().unwrap().to_owned();
    let base = derive_legacy_source_name("SA3#130", MailSourceKind::Mbox, &p1_text);
    add_source(
        &collision_store,
        &MailSourceInput::new(&base, MailSourceKind::Mbox, &p2_text),
        T0,
    )
    .expect("collision source");
    let migrated = migrate_legacy_mail_raw_json(
        &collision_store,
        &json!({"mail": {"kind": "mbox", "path": p1_text}}),
        "SA3#130",
        None,
        T1,
    )
    .expect("collision migrate");
    assert_eq!(migrated.sources[0].name, format!("{base}-2"));
    assert_eq!(list_sources(&collision_store).expect("list").len(), 2);
    let repeat = migrate_legacy_mail_raw_json(
        &collision_store,
        &json!({"mail": {"kind": "mbox", "path": p1_text}}),
        "SA3#130",
        None,
        T2,
    )
    .expect("collision repeat");
    assert!(repeat.reused);
    assert_eq!(repeat.sources[0].name, format!("{base}-2"));
    assert_eq!(list_sources(&collision_store).expect("list").len(), 2);

    // Same path with a different kind is a path conflict; store unchanged.
    let conflict_dir = dir.path().join("conflict-store");
    let conflict_store = open_store(&conflict_dir);
    let conflict_path = dir.path().join("conflict.box");
    let conflict_text = conflict_path.to_str().unwrap().to_owned();
    add_source(
        &conflict_store,
        &MailSourceInput::new("existing-eml", MailSourceKind::Eml, &conflict_text),
        T0,
    )
    .expect("existing eml");
    let error = migrate_legacy_mail_raw_json(
        &conflict_store,
        &json!({"mail": {"kind": "mbox", "path": conflict_text}}),
        "slug",
        None,
        T1,
    )
    .expect_err("path conflict");
    assert!(matches!(
        error,
        MigrationError::Source(MailSourceError::DuplicatePath { .. })
    ));
    let remaining = list_sources(&conflict_store).expect("list");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "existing-eml");

    // Invalid legacy path characters fail validation atomically.
    let invalid = migrate_legacy_mail_raw_json(
        &conflict_store,
        &json!({"mail": {"kind": "mbox", "path": "/bad\npath"}}),
        "slug",
        None,
        T1,
    )
    .expect_err("invalid path");
    assert!(matches!(
        invalid,
        MigrationError::Source(MailSourceError::Validation { field: "path", .. })
    ));
    assert_eq!(list_sources(&conflict_store).expect("list").len(), 1);
}

#[test]
fn legacy_config_update_preserves_unknown_fields_and_redacts_secrets() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let missing = dir.path().join("legacy.mbox");
    let missing_text = missing.to_str().unwrap().to_owned();

    let mut data = minimal_config();
    data["source"]["password"] = json!("s3cret");
    data["mail"] = json!({"kind": "mbox", "path": missing_text});
    data["mail"]["unknown_mail"] = json!({"keep": "yes"});
    data["unknown_root"] = json!({"nested": [1, 2, 3]});
    let loaded = MeetingConfig::from_json_value(&data).expect("legacy config");
    assert!(loaded.config.mail_sources.is_empty());
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("mail.unknown_mail: unknown key ignored")));
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("unknown_root: unknown key ignored")));

    let outcome =
        migrate_legacy_mail_loaded(&store, &loaded, "SA3#130", None, T1).expect("migrate");
    let name = outcome.sources[0].name.clone();
    let updated = apply_legacy_migration_to_loaded(&loaded, &outcome).expect("apply");
    assert_eq!(updated.config.mail_sources, vec![name.clone()]);
    assert_eq!(updated.config.mail, loaded.config.mail);
    assert_eq!(
        updated.raw_value["unknown_root"],
        json!({"nested": [1, 2, 3]})
    );
    assert_eq!(
        updated.raw_value["mail"]["unknown_mail"],
        json!({"keep": "yes"})
    );
    assert_eq!(updated.raw_value["mail"]["kind"], json!("mbox"));
    assert_eq!(updated.raw_value["mail"]["path"], json!(missing_text));
    assert_eq!(updated.raw_value["mail_sources"], json!([name]));
    assert_eq!(updated.raw_value["source"]["password"], json!("s3cret"));
    assert_eq!(updated.config.meeting, loaded.config.meeting);
    assert_eq!(updated.config.source, loaded.config.source);
    assert_eq!(updated.config.ui, loaded.config.ui);
    assert!(updated
        .warnings
        .iter()
        .any(|warning| warning.contains("unknown_root: unknown key ignored")));
    assert!(updated
        .warnings
        .iter()
        .any(|warning| warning.contains("mail.unknown_mail: unknown key ignored")));

    // Applying again is idempotent and preserves raw value.
    let again = apply_legacy_migration_to_loaded(&updated, &outcome).expect("apply again");
    assert_eq!(again.raw_value, updated.raw_value);
    assert_eq!(again.config.mail_sources, updated.config.mail_sources);

    // Persisted JSON keeps secrets; public/redacted views never expose them.
    let persisted = updated.persisted_json();
    assert_eq!(persisted["source"]["password"], json!("s3cret"));
    assert_eq!(persisted["mail_sources"], json!([name]));
    assert_eq!(persisted["unknown_root"], json!({"nested": [1, 2, 3]}));
    for public in [updated.public_json(), updated.redacted_json()] {
        assert!(public["source"].get("password").is_none());
        assert!(public["source"].get("password_env").is_none());
        assert_eq!(public["mail_sources"], json!([name]));
        assert!(!public.to_string().contains("s3cret"));
    }
    assert!(!format!("{updated:?}").contains("s3cret"));
    assert!(!updated
        .public_json_string()
        .expect("public string")
        .contains("s3cret"));

    // Updated document validates and round-trips.
    let reloaded = MeetingConfig::from_json_value(&updated.raw_value).expect("valid updated");
    assert_eq!(reloaded.config.mail_sources, vec![name.clone()]);
    assert_eq!(reloaded.config.mail, loaded.config.mail);
}

#[test]
fn mail_sources_config_field_validation_and_legacy_compatibility() {
    // Legacy config without mail_sources stays valid and omits the key.
    let legacy = MeetingConfig::from_json_value(&minimal_config()).expect("legacy");
    assert!(legacy.config.mail_sources.is_empty());
    assert!(legacy.to_json_value().get("mail_sources").is_none());

    // Explicit selection validates and serializes.
    let mut data = minimal_config();
    data["mail_sources"] = json!(["alpha", "Mail_Box-1.2"]);
    let loaded = MeetingConfig::from_json_value(&data).expect("selection");
    assert_eq!(
        loaded.config.mail_sources,
        vec!["alpha".to_owned(), "Mail_Box-1.2".to_owned()]
    );
    assert_eq!(
        loaded.to_json_value()["mail_sources"],
        json!(["alpha", "Mail_Box-1.2"])
    );

    // Explicit empty array stays an empty array; null becomes empty/absent.
    let mut empty_data = minimal_config();
    empty_data["mail_sources"] = json!([]);
    let empty = MeetingConfig::from_json_value(&empty_data).expect("empty selection");
    assert!(empty.config.mail_sources.is_empty());
    assert_eq!(empty.to_json_value()["mail_sources"], json!([]));
    let mut null_data = minimal_config();
    null_data["mail_sources"] = Value::Null;
    let null_loaded = MeetingConfig::from_json_value(&null_data).expect("null selection");
    assert!(null_loaded.config.mail_sources.is_empty());
    assert_eq!(null_loaded.to_json_value()["mail_sources"], json!([]));

    // Invalid names, duplicates and wrong shapes fail validation.
    for (value, expected) in [
        (json!("alpha"), "mail_sources: must be an array of strings"),
        (json!(["alpha", ""]), "mail_sources[1]"),
        (json!(["bad name"]), "mail_sources[0]"),
        (json!(["all"]), "mail_sources[0]"),
        (json!(["alpha", "alpha"]), "duplicate mail source name"),
    ] {
        let mut bad = minimal_config();
        bad["mail_sources"] = value;
        let error = validate_config(&bad).expect_err("invalid selection");
        let text = error.messages().join("\n");
        assert!(text.contains(expected), "expected {expected:?} in:\n{text}");
    }

    // Unknown keys are still preserved and warned alongside the new field.
    let mut with_unknown = minimal_config();
    with_unknown["mail_sources"] = json!(["alpha"]);
    with_unknown["x_unknown"] = json!(true);
    let loaded = MeetingConfig::from_json_value(&with_unknown).expect("unknown");
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.contains("x_unknown: unknown key ignored")));
    assert_eq!(loaded.to_json_value()["x_unknown"], json!(true));
}

#[test]
fn folder_migration_persists_selection_atomically_and_keeps_central_mail() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(&dir.path().join("mail-store"));
    let folder_root = dir.path().join("session-folder");
    let missing = dir.path().join("legacy-folder.mbox");
    let missing_text = missing.to_str().unwrap().to_owned();

    let mut data = minimal_config();
    data["source"]["password"] = json!("folder-secret");
    data["mail"] = json!({"kind": "mbox", "path": missing_text});
    data["mail"]["unknown_mail"] = json!(true);
    data["x_unknown"] = json!({"keep": [1, 2]});
    let folder = MeetingFolder::create(&folder_root, &data).expect("create folder");
    let original_disk = fs::read_to_string(folder.config_path()).expect("read config");

    // Non-persisting migration adds the source and returns a candidate config
    // without rewriting meeting.json.
    let dry = migrate_legacy_mail_folder(&store, &folder, "SA3#130", T1, false)
        .expect("dry folder migration");
    assert!(!dry.persisted);
    let source_name = dry.migration.sources[0].name.clone();
    assert_eq!(dry.config.config.mail_sources, vec![source_name.clone()]);
    assert_eq!(list_sources(&store).expect("list").len(), 1);
    assert_eq!(
        fs::read_to_string(folder.config_path()).expect("read config"),
        original_disk
    );

    // Persisting migration reuses the source and writes the selection while
    // preserving unknown keys, the legacy mail block and the password.
    let persisted = migrate_legacy_mail_folder(&store, &folder, "SA3#130", T2, true)
        .expect("persist folder migration");
    assert!(persisted.migration.reused);
    assert!(persisted.persisted);
    assert_eq!(
        persisted.config.config.mail_sources,
        vec![source_name.clone()]
    );
    let on_disk_text = fs::read_to_string(folder.config_path()).expect("read config");
    let on_disk: Value = serde_json::from_str(&on_disk_text).expect("parse config");
    assert_eq!(on_disk["mail_sources"], json!([source_name]));
    assert_eq!(on_disk["x_unknown"], json!({"keep": [1, 2]}));
    assert_eq!(on_disk["mail"]["kind"], json!("mbox"));
    assert_eq!(on_disk["mail"]["path"], json!(missing_text));
    assert_eq!(on_disk["mail"]["unknown_mail"], json!(true));
    assert_eq!(on_disk["source"]["password"], json!("folder-secret"));
    assert_eq!(list_sources(&store).expect("list").len(), 1);

    let reopened = MeetingFolder::open(&folder_root).expect("reopen folder");
    assert_eq!(reopened.config().mail_sources, vec![source_name.clone()]);
    assert_eq!(reopened.config().mail, folder.config().mail);
    assert!(reopened
        .warnings()
        .iter()
        .any(|warning| warning.contains("x_unknown: unknown key ignored")));

    // Repeat persistence is a no-op and does not duplicate the source.
    let repeat = migrate_legacy_mail_folder(&store, &reopened, "SA3#130", T3, true)
        .expect("repeat folder migration");
    assert!(repeat.migration.reused);
    assert!(!repeat.persisted);
    assert_eq!(
        fs::read_to_string(folder.config_path()).expect("read config"),
        on_disk_text
    );
    assert_eq!(list_sources(&store).expect("list").len(), 1);

    // The migrated selection resolves and drives central mail queries.
    let resolved = resolve_session_sources(&store, &reopened.config().mail_sources)
        .expect("resolve selection");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].name, source_name);
    let raw_sha256 = insert_test_message(&store, &source_name);
    let queried = store
        .list_messages(&MessageQuery::new().source_name(&source_name))
        .expect("query");
    assert_eq!(queried.len(), 1);
    assert_eq!(queried[0].raw_sha256, raw_sha256);

    // Deleting the session folder and removing the source config never
    // deletes central mail or blobs.
    drop(reopened);
    drop(folder);
    fs::remove_dir_all(&folder_root).expect("delete session folder");
    remove_source(&store, &source_name).expect("remove source config");
    assert!(store
        .get_message_by_raw_sha256(&raw_sha256)
        .expect("message")
        .is_some());
    assert_eq!(store.list_tags(&raw_sha256).expect("tags").len(), 1);
    assert_eq!(
        store
            .list_occurrences_for_message(&raw_sha256)
            .expect("occurrences")
            .len(),
        1
    );
    assert!(store
        .blobs()
        .check(&raw_sha256)
        .expect("check")
        .is_present());
    assert!(store.verify_blobs().expect("verify").is_healthy());

    // Store failure before config update leaves meeting.json untouched.
    let conflict_store = open_store(&dir.path().join("conflict-store"));
    let conflict_folder_root = dir.path().join("conflict-folder");
    let conflict_mailbox = dir.path().join("conflict.mbox");
    let conflict_mailbox_text = conflict_mailbox.to_str().unwrap().to_owned();
    add_source(
        &conflict_store,
        &MailSourceInput::new("existing", MailSourceKind::Eml, &conflict_mailbox_text),
        T0,
    )
    .expect("existing source");
    let mut conflict_data = minimal_config();
    conflict_data["mail"] = json!({"kind": "mbox", "path": conflict_mailbox_text});
    let conflict_folder =
        MeetingFolder::create(&conflict_folder_root, &conflict_data).expect("conflict folder");
    let conflict_before =
        fs::read_to_string(conflict_folder.config_path()).expect("read conflict config");
    let error = migrate_legacy_mail_folder(&conflict_store, &conflict_folder, "SA3#130", T1, true)
        .expect_err("conflict migration");
    assert!(matches!(
        error,
        MigrationError::Source(MailSourceError::DuplicatePath { .. })
    ));
    assert_eq!(
        fs::read_to_string(conflict_folder.config_path()).expect("read conflict config"),
        conflict_before
    );
    assert_eq!(list_sources(&conflict_store).expect("list").len(), 1);

    // Atomic config write failure leaves the previous meeting.json unchanged.
    let write_fail_root = dir.path().join("write-fail-folder");
    let mut write_data = minimal_config();
    write_data["mail"] = json!({"kind": "mbox", "path": missing_text});
    let write_folder =
        MeetingFolder::create(&write_fail_root, &write_data).expect("write-fail folder");
    let loaded = write_folder.load_config().expect("load config");
    let outcome =
        migrate_legacy_mail_loaded(&store, &loaded, "SA3#130", None, T4).expect("migrate outcome");
    let updated = apply_legacy_migration_to_loaded(&loaded, &outcome).expect("apply outcome");
    let backup_path = write_folder.root().join("meeting.json.bak");
    fs::rename(write_folder.config_path(), &backup_path).expect("move config aside");
    let backup_before = fs::read_to_string(&backup_path).expect("read backup");
    fs::create_dir(write_folder.config_path()).expect("replace config with directory");
    let persist_error = persist_migrated_config(&write_folder, &updated)
        .expect_err("persist should fail with directory at config path");
    assert!(matches!(
        persist_error,
        MigrationError::Config(_) | MigrationError::Folder(_)
    ));
    assert_eq!(
        fs::read_to_string(&backup_path).expect("read backup"),
        backup_before
    );
}

#[test]
fn legacy_migration_outcome_serializes_mapping_shape() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let path = dir.path().join("shape.mbox");
    let text = path.to_str().unwrap().to_owned();
    let outcome = migrate_legacy_mail_raw_json(
        &store,
        &json!({"mail": {"kind": "mbox", "path": text}}),
        "slug",
        None,
        T1,
    )
    .expect("migrate");
    let value = serde_json::to_value(&outcome).expect("serialize outcome");
    assert_eq!(value["legacy_present"], json!(true));
    assert_eq!(value["reused"], json!(false));
    assert_eq!(value["sources"][0]["kind"], json!("mbox"));
    assert_eq!(value["sources"][0]["path"], json!(text));
    assert!(value["warnings"].is_array());

    // Constructed outcome helper methods behave for empty/primary cases.
    let empty = LegacyMigrationOutcome {
        sources: Vec::new(),
        legacy_present: false,
        reused: false,
        warnings: Vec::new(),
    };
    assert!(empty.source_names().is_empty());
    assert_eq!(empty.primary_source_name(), None);
    let one = LegacyMigrationOutcome {
        sources: vec![LegacySourceRef {
            name: "s".to_owned(),
            kind: MailSourceKind::Eml,
            path: "/synthetic/s".to_owned(),
        }],
        legacy_present: true,
        reused: true,
        warnings: Vec::new(),
    };
    assert_eq!(one.primary_source_name(), Some("s"));
    assert_eq!(one.source_names(), vec!["s".to_owned()]);
}
