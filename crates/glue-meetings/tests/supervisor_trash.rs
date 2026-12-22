//! Supervisor trash and double-confirmed purge tests (S7-07).

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::config::MeetingsPaths;
use glue_meetings::supervisor::models::{
    CredentialHash, DesiredState, NewSession, SessionRecord, SessionState,
};
use glue_meetings::supervisor::registry::{RegistryError, SupervisorRegistry};
use glue_meetings::supervisor::trash::{
    confirm_purge, format_trash_timestamp, list_trashed, purge_candidates, purge_session,
    sanitize_trash_component, trash_session, PurgeConfirmation, PurgeCounts, PurgeWarning,
    RollbackOutcome, TrashError, TrashStore,
};
use tempfile::tempdir;

const CREDENTIAL_HASH: &str = "argon2id$v=19$m=19456,t=2,p=1$c2FsdA$c2FsdA";

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn setup(dir: &Path) -> (SupervisorRegistry, TrashStore) {
    let registry =
        SupervisorRegistry::open(dir.join("registry.sqlite")).expect("open supervisor registry");
    let store = TrashStore::new(dir.join("sessions"), dir.join("trash")).expect("create store");
    (registry, store)
}

fn create_session(
    registry: &SupervisorRegistry,
    dir: &Path,
    id: &str,
    slug: &str,
) -> SessionRecord {
    let folder = dir.join("sessions").join(id);
    fs::create_dir_all(folder.join("blobs")).expect("create session folder");
    fs::write(folder.join("meeting.json"), b"{\"meeting\":\"test\"}").expect("write meeting.json");
    fs::write(folder.join("blobs").join("blob.bin"), b"blob-bytes").expect("write blob");
    let hash = CredentialHash::new(CREDENTIAL_HASH).expect("valid hash");
    let input = NewSession::new(
        id,
        slug,
        &folder,
        dir.join("run").join(format!("{slug}.sock")),
    )
    .with_credential_hash(hash);
    registry
        .create_session(&input, ts("2026-12-22T09:00:00Z"))
        .expect("create session")
}

fn make_routable(registry: &SupervisorRegistry, id: &str) {
    registry
        .set_desired_state(id, DesiredState::Running, ts("2026-12-22T09:00:01Z"))
        .expect("desired running");
    registry
        .mark_starting(id, 4321, Some("start-id"), ts("2026-12-22T09:00:02Z"))
        .expect("mark starting");
    registry
        .mark_running(id, ts("2026-12-22T09:00:03Z"))
        .expect("mark running");
}

fn event_kinds(registry: &SupervisorRegistry) -> Vec<String> {
    registry
        .list_events_after(0, 1_000)
        .expect("list events")
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

fn create_shared_mail_and_sources(dir: &Path) -> (PathBuf, PathBuf) {
    let mail = dir.join("mail").join("store").join("message.eml");
    let source = dir.join("sources").join("inbox").join("mbox");
    fs::create_dir_all(mail.parent().unwrap()).expect("create mail dir");
    fs::create_dir_all(source.parent().unwrap()).expect("create source dir");
    fs::write(&mail, b"Subject: shared mail\r\n\r\nbody").expect("write mail");
    fs::write(
        &source,
        b"From sender@example.test Thu Jan 01 00:00:00 2026\n",
    )
    .expect("write source");
    (mail, source)
}

#[test]
fn trash_moves_folder_records_state_and_emits_event() {
    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    let created = create_session(&registry, dir.path(), "sess-1", "meeting-one");
    make_routable(&registry, "sess-1");
    let (mail, source) = create_shared_mail_and_sources(dir.path());
    let now = ts("2026-12-22T10:00:00Z");
    let expected_trash = dir.path().join("trash").join("sess-1-20261222T100000Z");
    let layout = store.layout(&created, now);
    assert_eq!(layout.sessions_root, dir.path().join("sessions"));
    assert_eq!(layout.trash_root, dir.path().join("trash"));
    assert_eq!(layout.original_path, created.folder_path);
    assert_eq!(layout.trash_path, expected_trash);

    assert!(registry
        .get_routable_session_by_slug("meeting-one")
        .expect("routable query")
        .is_some());
    assert_eq!(registry.list_routable_sessions().unwrap().len(), 1);

    let mut hook_called = false;
    let folder = created.folder_path.clone();
    let trash_root = store.trash_root().to_path_buf();
    let mut stop_hook = |record: &SessionRecord| -> Result<(), TrashError> {
        hook_called = true;
        assert_eq!(record.id, "sess-1");
        assert_eq!(record.state, SessionState::Running);
        assert!(folder.join("meeting.json").is_file());
        assert!(!trash_root.join("sess-1-20261222T100000Z").exists());
        Ok(())
    };

    let result = trash_session(&registry, &store, "sess-1", now, Some(&mut stop_hook))
        .expect("trash session");
    assert!(hook_called);
    assert!(result.stop_hook_called);
    assert_eq!(result.original_path, created.folder_path);
    assert_eq!(result.trash_path, expected_trash);
    assert_eq!(result.record.id, "sess-1");
    assert_eq!(result.record.state, SessionState::Trashed);
    assert_eq!(result.record.desired_state, DesiredState::Stopped);
    assert_eq!(result.record.pid, None);
    assert_eq!(result.record.process_start_id, None);
    assert_eq!(result.record.next_restart_at, None);
    assert_eq!(result.record.trashed_at, Some(now));
    assert_eq!(
        result.record.trash_path.as_deref(),
        Some(expected_trash.as_path())
    );
    assert_eq!(result.record.updated_at, now);

    assert!(!created.folder_path.exists());
    assert!(expected_trash.is_dir());
    assert_eq!(
        fs::read(expected_trash.join("meeting.json")).unwrap(),
        b"{\"meeting\":\"test\"}"
    );
    assert_eq!(
        fs::read(expected_trash.join("blobs").join("blob.bin")).unwrap(),
        b"blob-bytes"
    );

    let stored = registry.get_session("sess-1").unwrap().unwrap();
    assert_eq!(stored, result.record);
    assert!(stored.is_trashed());
    assert!(!stored.is_routable());
    assert!(registry
        .get_routable_session_by_slug("meeting-one")
        .unwrap()
        .is_none());
    assert!(registry.list_routable_sessions().unwrap().is_empty());
    assert!(registry.list_sessions(false).unwrap().is_empty());
    assert_eq!(registry.list_sessions(true).unwrap().len(), 1);
    assert_eq!(list_trashed(&registry).unwrap(), vec![stored.clone()]);
    assert_eq!(purge_candidates(&registry).unwrap(), vec![stored]);

    let events = registry.list_events_after(0, 1_000).unwrap();
    let trashed = events
        .iter()
        .find(|event| event.kind == "session.trashed")
        .expect("session.trashed event");
    assert_eq!(trashed.key.as_deref(), Some("sess-1"));
    assert_eq!(trashed.payload["session_id"], "sess-1");
    assert_eq!(trashed.payload["slug"], "meeting-one");

    // Trash keeps the credential until purge and never touches shared mail.
    assert!(registry.get_credential_hash("sess-1").unwrap().is_some());
    assert!(mail.is_file());
    assert!(source.is_file());
    assert_eq!(
        fs::read(&mail).unwrap(),
        b"Subject: shared mail\r\n\r\nbody"
    );
}

#[test]
fn trash_missing_and_non_directory_folders_leave_session_active() {
    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());

    // Missing folder.
    let missing_folder = dir.path().join("sessions").join("missing");
    registry
        .create_session(
            &NewSession::new(
                "missing",
                "meeting-missing",
                &missing_folder,
                dir.path().join("run").join("missing.sock"),
            ),
            ts("2026-12-22T09:00:00Z"),
        )
        .unwrap();
    let mut hook_called = false;
    let mut stop_hook = |_record: &SessionRecord| -> Result<(), TrashError> {
        hook_called = true;
        Ok(())
    };
    let error = trash_session(
        &registry,
        &store,
        "missing",
        ts("2026-12-22T10:00:00Z"),
        Some(&mut stop_hook),
    )
    .expect_err("missing folder rejected");
    assert!(matches!(error, TrashError::FolderMissing { .. }));
    assert!(!hook_called);
    let row = registry.get_session("missing").unwrap().unwrap();
    assert_eq!(row.state, SessionState::Stopped);
    assert!(row.trash_path.is_none());
    assert!(row.trashed_at.is_none());
    assert!(!event_kinds(&registry).contains(&"session.trashed".to_owned()));
    assert!(!dir.path().join("trash").exists());

    // Regular file at the folder path.
    fs::create_dir_all(dir.path().join("sessions")).unwrap();
    let file_folder = dir.path().join("sessions").join("not-a-dir");
    fs::write(&file_folder, b"file").unwrap();
    registry
        .create_session(
            &NewSession::new(
                "not-a-dir",
                "meeting-file",
                &file_folder,
                dir.path().join("run").join("file.sock"),
            ),
            ts("2026-12-22T09:00:00Z"),
        )
        .unwrap();
    let error = trash_session(
        &registry,
        &store,
        "not-a-dir",
        ts("2026-12-22T10:00:00Z"),
        None,
    )
    .expect_err("non-directory rejected");
    assert!(matches!(error, TrashError::FolderNotDirectory { .. }));
    assert_eq!(
        registry.get_session("not-a-dir").unwrap().unwrap().state,
        SessionState::Stopped
    );
    assert!(file_folder.is_file());
}

#[cfg(unix)]
#[test]
fn trash_rejects_symlink_folder_and_intermediate_symlink_escape() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    fs::create_dir_all(dir.path().join("sessions")).unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("secret.txt");
    fs::write(&secret, b"do-not-touch").unwrap();

    let linked_folder = dir.path().join("sessions").join("linked");
    symlink(&outside, &linked_folder).unwrap();
    registry
        .create_session(
            &NewSession::new(
                "linked",
                "meeting-linked",
                &linked_folder,
                dir.path().join("run").join("linked.sock"),
            ),
            ts("2026-12-22T09:00:00Z"),
        )
        .unwrap();
    let error = trash_session(
        &registry,
        &store,
        "linked",
        ts("2026-12-22T10:00:00Z"),
        None,
    )
    .expect_err("symlink folder rejected");
    assert!(matches!(error, TrashError::SymlinkPath { .. }));
    assert_eq!(fs::read(&secret).unwrap(), b"do-not-touch");
    let row = registry.get_session("linked").unwrap().unwrap();
    assert_eq!(row.state, SessionState::Stopped);
    assert!(row.trash_path.is_none());
    assert!(!event_kinds(&registry).contains(&"session.trashed".to_owned()));

    let linked_parent = dir.path().join("sessions").join("team");
    symlink(&outside, &linked_parent).unwrap();
    let nested_folder = linked_parent.join("nested");
    registry
        .create_session(
            &NewSession::new(
                "nested",
                "meeting-nested",
                &nested_folder,
                dir.path().join("run").join("nested.sock"),
            ),
            ts("2026-12-22T09:00:00Z"),
        )
        .unwrap();
    let error = trash_session(
        &registry,
        &store,
        "nested",
        ts("2026-12-22T10:00:00Z"),
        None,
    )
    .expect_err("intermediate symlink rejected");
    assert!(matches!(error, TrashError::SymlinkPath { .. }));
    assert_eq!(fs::read(&secret).unwrap(), b"do-not-touch");
    assert_eq!(
        registry.get_session("nested").unwrap().unwrap().state,
        SessionState::Stopped
    );
    assert!(!dir.path().join("trash").exists());
}

#[test]
fn trash_stop_hook_failure_aborts_without_move_or_registry_change() {
    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    let created = create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let mut called = false;
    let mut stop_hook = |record: &SessionRecord| -> Result<(), TrashError> {
        called = true;
        Err(TrashError::StopHookFailed {
            session_id: record.id.clone(),
            message: "process did not stop".to_owned(),
        })
    };
    let error = trash_session(
        &registry,
        &store,
        "sess-1",
        ts("2026-12-22T10:00:00Z"),
        Some(&mut stop_hook),
    )
    .expect_err("hook failure aborts");
    assert!(called);
    assert!(matches!(
        error,
        TrashError::StopHookFailed { ref session_id, .. } if session_id == "sess-1"
    ));
    assert!(created.folder_path.join("meeting.json").is_file());
    assert!(!dir
        .path()
        .join("trash")
        .join("sess-1-20261222T100000Z")
        .exists());
    let row = registry.get_session("sess-1").unwrap().unwrap();
    assert_eq!(row.state, SessionState::Stopped);
    assert_eq!(row.desired_state, DesiredState::Running);
    assert!(row.trashed_at.is_none());
    assert!(row.trash_path.is_none());
    assert!(!event_kinds(&registry).contains(&"session.trashed".to_owned()));
}

#[test]
fn trash_collision_suffix_and_repeated_trash_errors() {
    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    let created = create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let now = ts("2026-12-22T10:00:00Z");
    let base = dir.path().join("trash").join("sess-1-20261222T100000Z");
    fs::create_dir_all(&base).unwrap();
    fs::write(base.join("existing.txt"), b"existing").unwrap();

    let result = trash_session(&registry, &store, "sess-1", now, None).expect("trash");
    let suffixed = dir.path().join("trash").join("sess-1-20261222T100000Z-1");
    assert_eq!(result.trash_path, suffixed);
    assert!(base.join("existing.txt").is_file());
    assert_eq!(
        fs::read(suffixed.join("meeting.json")).unwrap(),
        b"{\"meeting\":\"test\"}"
    );
    assert!(!created.folder_path.exists());

    let mut called = false;
    let mut stop_hook = |_record: &SessionRecord| -> Result<(), TrashError> {
        called = true;
        Ok(())
    };
    let error = trash_session(
        &registry,
        &store,
        "sess-1",
        ts("2026-12-22T11:00:00Z"),
        Some(&mut stop_hook),
    )
    .expect_err("already trashed");
    assert!(matches!(error, TrashError::AlreadyTrashed { ref id } if id == "sess-1"));
    assert!(!called);
    assert_eq!(
        registry.get_session("sess-1").unwrap().unwrap().trash_path,
        Some(suffixed)
    );

    let missing =
        trash_session(&registry, &store, "does-not-exist", now, None).expect_err("missing session");
    assert!(matches!(missing, TrashError::SessionNotFound(ref id) if id == "does-not-exist"));
}

#[test]
fn trash_registry_failure_restores_folder() {
    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    let created = create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let now = ts("2026-12-22T10:00:00Z");
    let db_path = registry.path().to_path_buf();
    let backup = dir.path().join("registry.sqlite.backup");
    let backup_wal = dir.path().join("registry.sqlite-wal.backup");
    let backup_shm = dir.path().join("registry.sqlite-shm.backup");

    // Hide the registry database during the move so the registry transition
    // fails after the folder has been renamed into trash.
    let mut stop_hook = |_record: &SessionRecord| -> Result<(), TrashError> {
        fs::rename(&db_path, &backup).expect("hide registry db");
        for (from, to) in [
            (
                PathBuf::from(format!("{}-wal", db_path.display())),
                backup_wal.clone(),
            ),
            (
                PathBuf::from(format!("{}-shm", db_path.display())),
                backup_shm.clone(),
            ),
        ] {
            if from.exists() {
                fs::rename(from, to).expect("hide sqlite sidecar");
            }
        }
        Ok(())
    };

    let error = trash_session(&registry, &store, "sess-1", now, Some(&mut stop_hook))
        .expect_err("registry failure");
    let trash_path = dir.path().join("trash").join("sess-1-20261222T100000Z");
    match error {
        TrashError::RegistryUpdateFailed {
            original_path,
            trash_path: failed_trash_path,
            rollback,
            ..
        } => {
            assert_eq!(original_path, created.folder_path);
            assert_eq!(failed_trash_path, trash_path);
            assert_eq!(rollback, RollbackOutcome::Restored);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(created.folder_path.join("meeting.json").is_file());
    assert!(!trash_path.exists());

    // Restore the original registry database and verify the row stayed active
    // with no trashed event.
    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(format!("{}-wal", db_path.display()));
    let _ = fs::remove_file(format!("{}-shm", db_path.display()));
    fs::rename(&backup, &db_path).expect("restore registry db");
    if backup_wal.exists() {
        fs::rename(&backup_wal, format!("{}-wal", db_path.display())).unwrap();
    }
    if backup_shm.exists() {
        fs::rename(&backup_shm, format!("{}-shm", db_path.display())).unwrap();
    }
    let reopened = SupervisorRegistry::open(&db_path).expect("reopen registry");
    let row = reopened.get_session("sess-1").unwrap().unwrap();
    assert_eq!(row.state, SessionState::Stopped);
    assert!(row.trash_path.is_none());
    assert!(!event_kinds(&reopened).contains(&"session.trashed".to_owned()));
}

#[test]
fn purge_requires_trashed_state_and_exact_slug_confirmation() {
    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    let created = create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let (mail, source) = create_shared_mail_and_sources(dir.path());
    let exact = PurgeConfirmation::new("meeting-one");

    assert!(confirm_purge(&created, &exact).is_ok());
    assert!(matches!(
        confirm_purge(&created, &PurgeConfirmation::new("wrong")),
        Err(TrashError::ConfirmationMismatch { ref expected_slug })
            if expected_slug == "meeting-one"
    ));
    assert_eq!(PurgeConfirmation::for_session(&created), exact);
    assert_eq!(exact.as_str(), "meeting-one");
    assert_eq!(exact.to_string(), "meeting-one");

    let active_error = purge_session(
        &registry,
        &store,
        "sess-1",
        &exact,
        ts("2026-12-22T10:00:00Z"),
    )
    .expect_err("active session rejected");
    assert!(matches!(
        active_error,
        TrashError::NotTrashed {
            ref id,
            state: SessionState::Stopped
        } if id == "sess-1"
    ));
    assert!(created.folder_path.join("meeting.json").is_file());
    assert!(registry.get_session("sess-1").unwrap().is_some());
    assert!(registry.get_credential_hash("sess-1").unwrap().is_some());
    assert!(!event_kinds(&registry).contains(&"session.purged".to_owned()));

    let trashed = trash_session(
        &registry,
        &store,
        "sess-1",
        ts("2026-12-22T10:05:00Z"),
        None,
    )
    .expect("trash before purge");
    let trash_path = trashed.trash_path.clone();

    for wrong in [
        "",
        "meeting-one ",
        " meeting-one",
        "Meeting-One",
        "sess-1",
        "meeting",
        "meeting-one-extra",
    ] {
        let error = purge_session(
            &registry,
            &store,
            "sess-1",
            &PurgeConfirmation::new(wrong),
            ts("2026-12-22T10:10:00Z"),
        )
        .expect_err("wrong confirmation rejected");
        assert!(
            matches!(
                error,
                TrashError::ConfirmationMismatch { ref expected_slug }
                    if expected_slug == "meeting-one"
            ),
            "unexpected error for {wrong:?}: {error:?}"
        );
        assert!(trash_path.join("meeting.json").is_file());
        let row = registry.get_session("sess-1").unwrap().unwrap();
        assert!(row.is_trashed());
        assert!(registry.get_credential_hash("sess-1").unwrap().is_some());
        assert!(!event_kinds(&registry).contains(&"session.purged".to_owned()));
    }

    let now = ts("2026-12-22T10:30:00Z");
    let purged = purge_session(&registry, &store, "sess-1", &exact, now).expect("purge");
    assert_eq!(purged.record.id, "sess-1");
    assert_eq!(purged.record.slug, "meeting-one");
    assert_eq!(purged.record.state, SessionState::Trashed);
    assert_eq!(purged.purged_at, now);
    assert_eq!(purged.trash_path, trash_path);
    assert!(purged.folder_removed);
    assert_eq!(
        purged.counts,
        PurgeCounts {
            files: 2,
            directories: 2,
            symlinks: 0,
        }
    );
    assert!(purged.warnings.is_empty());

    assert!(!trash_path.exists());
    assert!(registry.get_session("sess-1").unwrap().is_none());
    assert!(registry.list_sessions(true).unwrap().is_empty());
    assert!(list_trashed(&registry).unwrap().is_empty());
    assert!(matches!(
        registry.get_credential_hash("sess-1"),
        Err(RegistryError::NotFound(ref id)) if id == "sess-1"
    ));
    let events = registry.list_events_after(0, 1_000).unwrap();
    let event = events
        .iter()
        .find(|event| event.kind == "session.purged")
        .expect("session.purged event");
    assert_eq!(event.key.as_deref(), Some("sess-1"));
    assert_eq!(event.payload["session_id"], "sess-1");
    assert_eq!(event.payload["slug"], "meeting-one");

    assert!(mail.is_file());
    assert!(source.is_file());
    assert_eq!(
        fs::read(&mail).unwrap(),
        b"Subject: shared mail\r\n\r\nbody"
    );
    assert_eq!(
        fs::read(&source).unwrap(),
        b"From sender@example.test Thu Jan 01 00:00:00 2026\n"
    );

    let again =
        purge_session(&registry, &store, "sess-1", &exact, now).expect_err("purged session gone");
    assert!(matches!(again, TrashError::SessionNotFound(ref id) if id == "sess-1"));
}

#[test]
fn purge_missing_trash_folder_succeeds_with_warning() {
    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let now = ts("2026-12-22T10:00:00Z");
    let trashed = trash_session(&registry, &store, "sess-1", now, None).expect("trash");
    fs::remove_dir_all(&trashed.trash_path).expect("remove trash folder manually");

    let purged = purge_session(
        &registry,
        &store,
        "sess-1",
        &PurgeConfirmation::new("meeting-one"),
        ts("2026-12-22T10:05:00Z"),
    )
    .expect("purge missing folder");
    assert!(!purged.folder_removed);
    assert_eq!(purged.counts, PurgeCounts::default());
    assert_eq!(
        purged.warnings,
        vec![PurgeWarning::TrashFolderMissing {
            path: trashed.trash_path
        }]
    );
    assert!(registry.get_session("sess-1").unwrap().is_none());
    assert!(event_kinds(&registry).contains(&"session.purged".to_owned()));

    // Missing trash root entirely is also a successful warning purge.
    create_session(&registry, dir.path(), "sess-2", "meeting-two");
    let trashed = trash_session(
        &registry,
        &store,
        "sess-2",
        ts("2026-12-22T10:10:00Z"),
        None,
    )
    .expect("trash second session");
    fs::remove_dir_all(store.trash_root()).expect("remove trash root");
    let purged = purge_session(
        &registry,
        &store,
        "sess-2",
        &PurgeConfirmation::new("meeting-two"),
        ts("2026-12-22T10:15:00Z"),
    )
    .expect("purge missing trash root");
    assert!(!purged.folder_removed);
    assert_eq!(
        purged.warnings,
        vec![PurgeWarning::TrashFolderMissing {
            path: trashed.trash_path
        }]
    );
    assert!(registry.get_session("sess-2").unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn purge_rejects_symlink_escape_and_outside_paths_without_touching_data() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    let now = ts("2026-12-22T10:00:00Z");

    // A recorded trash path that is a symlink to an outside directory is
    // rejected and the outside target stays intact.
    create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let trashed = trash_session(&registry, &store, "sess-1", now, None).expect("trash");
    fs::remove_dir_all(&trashed.trash_path).expect("remove real trash folder");
    let outside = dir.path().join("outside-symlink-target");
    fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("secret.txt");
    fs::write(&secret, b"outside-secret").unwrap();
    symlink(&outside, &trashed.trash_path).unwrap();

    let error = purge_session(
        &registry,
        &store,
        "sess-1",
        &PurgeConfirmation::new("meeting-one"),
        now,
    )
    .expect_err("symlink trash path rejected");
    assert!(matches!(error, TrashError::SymlinkPath { .. }));
    assert_eq!(fs::read(&secret).unwrap(), b"outside-secret");
    assert!(registry
        .get_session("sess-1")
        .unwrap()
        .unwrap()
        .is_trashed());
    assert!(registry.get_credential_hash("sess-1").unwrap().is_some());
    assert!(!event_kinds(&registry).contains(&"session.purged".to_owned()));

    // A trashed row whose recorded trash path is outside the trash root is
    // rejected before any deletion.
    create_session(&registry, dir.path(), "sess-2", "meeting-two");
    let outside_dir = dir.path().join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = outside_dir.join("keep.txt");
    fs::write(&outside_file, b"keep").unwrap();
    registry
        .trash_session("sess-2", &outside_dir, now)
        .expect("mark trashed with outside path");
    let error = purge_session(
        &registry,
        &store,
        "sess-2",
        &PurgeConfirmation::new("meeting-two"),
        now,
    )
    .expect_err("outside trash path rejected");
    assert!(matches!(
        error,
        TrashError::InvalidPath {
            field: "trash_path",
            ..
        }
    ));
    assert_eq!(fs::read(&outside_file).unwrap(), b"keep");
    assert!(registry
        .get_session("sess-2")
        .unwrap()
        .unwrap()
        .is_trashed());
}

#[cfg(unix)]
#[test]
fn purge_unlinks_internal_symlinks_without_following_them() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let trashed = trash_session(
        &registry,
        &store,
        "sess-1",
        ts("2026-12-22T10:00:00Z"),
        None,
    )
    .expect("trash");
    let outside = dir.path().join("outside-file.txt");
    fs::write(&outside, b"must-survive").unwrap();
    symlink(&outside, trashed.trash_path.join("escape-link")).unwrap();

    let purged = purge_session(
        &registry,
        &store,
        "sess-1",
        &PurgeConfirmation::new("meeting-one"),
        ts("2026-12-22T10:05:00Z"),
    )
    .expect("purge with internal symlink");
    assert!(purged.folder_removed);
    assert_eq!(purged.counts.symlinks, 1);
    assert_eq!(purged.counts.files, 2);
    assert_eq!(purged.counts.directories, 2);
    assert_eq!(fs::read(&outside).unwrap(), b"must-survive");
    assert!(!trashed.trash_path.exists());
    assert!(registry.get_session("sess-1").unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn purge_rejects_special_files_and_allows_retry() {
    use std::os::unix::net::UnixListener;

    let dir = tempdir().unwrap();
    let (registry, store) = setup(dir.path());
    create_session(&registry, dir.path(), "sess-1", "meeting-one");
    let trashed = trash_session(
        &registry,
        &store,
        "sess-1",
        ts("2026-12-22T10:00:00Z"),
        None,
    )
    .expect("trash");
    let socket_path = trashed.trash_path.join("special.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind unix socket");

    let error = purge_session(
        &registry,
        &store,
        "sess-1",
        &PurgeConfirmation::new("meeting-one"),
        ts("2026-12-22T10:05:00Z"),
    )
    .expect_err("special file rejected");
    assert!(matches!(
        error,
        TrashError::SpecialFile { ref path } if path == &socket_path
    ));
    assert!(socket_path.exists());
    assert!(registry
        .get_session("sess-1")
        .unwrap()
        .unwrap()
        .is_trashed());
    assert!(registry.get_credential_hash("sess-1").unwrap().is_some());
    assert!(!event_kinds(&registry).contains(&"session.purged".to_owned()));

    drop(listener);
    fs::remove_file(&socket_path).expect("remove socket");
    let purged = purge_session(
        &registry,
        &store,
        "sess-1",
        &PurgeConfirmation::new("meeting-one"),
        ts("2026-12-22T10:10:00Z"),
    )
    .expect("retry purge");
    assert!(purged.folder_removed);
    assert!(!trashed.trash_path.exists());
    assert!(registry.get_session("sess-1").unwrap().is_none());
}

#[test]
fn store_validates_roots_and_formats_names() {
    let dir = tempdir().unwrap();
    let now = ts("2026-12-22T10:00:00Z");
    assert_eq!(format_trash_timestamp(now), "20261222T100000Z");

    let store = TrashStore::new(dir.path().join("sessions"), dir.path().join("trash")).unwrap();
    assert_eq!(store.sessions_root(), dir.path().join("sessions"));
    assert_eq!(store.trash_root(), dir.path().join("trash"));
    assert_eq!(
        store.trash_path_for("sess-1", now),
        dir.path().join("trash").join("sess-1-20261222T100000Z")
    );
    assert!(!store.trash_root().exists());
    store.ensure_trash_root().unwrap();
    assert!(store.trash_root().is_dir());
    store.ensure_trash_root().unwrap();

    let paths = MeetingsPaths::from_state_dir(dir.path());
    let from_paths = TrashStore::from_paths(&paths).unwrap();
    assert_eq!(from_paths.sessions_root(), paths.sessions_dir);
    assert_eq!(from_paths.trash_root(), paths.trash_dir);

    let same = dir.path().join("same");
    assert!(matches!(
        TrashStore::new(&same, &same),
        Err(TrashError::InvalidPath { .. })
    ));
    assert!(matches!(
        TrashStore::new(&same, same.join("trash")),
        Err(TrashError::InvalidPath { .. })
    ));
    assert!(matches!(
        TrashStore::new(same.join("sessions"), &same),
        Err(TrashError::InvalidPath { .. })
    ));
    assert!(matches!(
        TrashStore::new("relative/sessions", "relative/trash"),
        Err(TrashError::InvalidPath { .. })
    ));
    assert!(matches!(
        TrashStore::new(
            dir.path().join("sessions").join("..").join("x"),
            dir.path().join("trash")
        ),
        Err(TrashError::InvalidPath { .. })
    ));

    assert_eq!(sanitize_trash_component("sess-1_A"), "sess-1_A");
    assert_eq!(sanitize_trash_component("../evil"), "evil");
    assert_eq!(sanitize_trash_component("a/b c"), "a_b_c");
    assert_eq!(sanitize_trash_component("..."), "session");
    assert_eq!(sanitize_trash_component(""), "session");
    assert!(sanitize_trash_component(&"x".repeat(200)).len() <= 64);
}

#[cfg(unix)]
#[test]
fn store_rejects_symlink_or_file_trash_root() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let target = dir.path().join("target");
    fs::create_dir_all(&target).unwrap();
    let link = dir.path().join("trash-link");
    symlink(&target, &link).unwrap();
    let store = TrashStore::new(dir.path().join("sessions"), &link).unwrap();
    assert!(matches!(
        store.ensure_trash_root(),
        Err(TrashError::RootSymlink {
            field: "trash_root",
            ..
        })
    ));

    let file_root = dir.path().join("trash-file");
    fs::write(&file_root, b"not a directory").unwrap();
    let store = TrashStore::new(dir.path().join("sessions"), &file_root).unwrap();
    assert!(matches!(
        store.ensure_trash_root(),
        Err(TrashError::RootNotDirectory {
            field: "trash_root",
            ..
        })
    ));
}
