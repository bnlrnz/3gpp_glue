//! Offline tests for Mirko collaboration read models (S6-22): discovery,
//! notifications, user actions / legacy log and sync status. All data is
//! synthetic; no network or real meeting data is used.

mod support;

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use glue_meetings::db::MirkoDb;
use glue_meetings::repository::collab::{
    discovery, log, notifications, sync_status, user_actions, CollabError, DiscoveryAction,
    DiscoveryKind, DiscoveryQuery, NotificationAction, NotificationKind, NotificationQuery,
    SyncArtifactCounts, SyncCounts, SyncMailSummary, SyncRefreshStatus, SyncRemoteEntryCounts,
    SyncStateRow, SyncStatusQuery, UserAction, UserActionOrder, UserActionQuery,
};
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use support::SyntheticMeetingDb;

fn at(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn assert_deterministic_serde<T>(items: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let first = serde_json::to_string(items).expect("serialize");
    let second = serde_json::to_string(items).expect("serialize again");
    assert_eq!(first, second, "serde output must be deterministic");
    let round_trip: T = serde_json::from_str(&first).expect("deserialize");
    assert_eq!(&round_trip, items, "serde round trip must preserve data");
}

// ---------------------------------------------------------------------------
// Empty database
// ---------------------------------------------------------------------------

#[test]
fn empty_database_returns_empty_views_and_unknown_sync_status() {
    let meeting = SyntheticMeetingDb::empty();
    let db = meeting.db();

    assert!(discovery(&db, &DiscoveryQuery::legacy())
        .expect("discovery")
        .is_empty());
    assert!(notifications(&db, &NotificationQuery::legacy())
        .expect("notifications")
        .is_empty());
    assert!(user_actions(&db, &UserActionQuery::legacy())
        .expect("user actions")
        .is_empty());
    assert!(log(&db, &UserActionQuery::legacy())
        .expect("log")
        .is_empty());

    let now = at("2026-10-16T13:00:00Z");
    let status = sync_status(
        &db,
        &SyncStatusQuery::new("endpoint-a", 45, "meeting").with_now(now),
    )
    .expect("sync status");
    assert_eq!(status.source_kind, None);
    assert_eq!(status.endpoint, "endpoint-a");
    assert_eq!(status.endpoint_id, "endpoint-a");
    assert_eq!(status.health, "unknown");
    assert_eq!(status.last_attempt_at, None);
    assert_eq!(status.last_success_at, None);
    assert_eq!(status.last_error, None);
    assert_eq!(status.next_due_at, None);
    assert_eq!(status.interval_s, 45);
    assert_eq!(status.mode, "meeting");
    assert!(status.stale);
    assert_eq!(status.refresh, SyncRefreshStatus::default());
    assert_eq!(status.counts, SyncCounts::default());
    assert_eq!(status.artifacts, SyncArtifactCounts::default());
    assert_eq!(status.remote_entries, SyncRemoteEntryCounts::default());
    assert_eq!(status.mail, SyncMailSummary::default());
    assert!(status.states.is_empty());
    assert_eq!(status.server_time, "2026-10-16T13:00:00.000000Z");
    assert_deterministic_serde(&status);
}

#[test]
fn sync_status_with_state_but_no_observations_is_stale() {
    let meeting = SyntheticMeetingDb::empty();
    {
        let conn = meeting.connect_writable();
        conn.execute_batch(
            "INSERT INTO sync_state(\
                 source_kind, endpoint_id, last_attempt_at, last_success_at, \
                 last_error, next_due_at, health\
             ) VALUES (\
                 'ftp', 'endpoint-a', '2026-10-16T12:00:00.000Z', NULL, \
                 'connection refused', NULL, 'degraded'\
             );",
        )
        .expect("seed sync state");
    }
    let now = at("2026-10-16T13:00:00Z");
    let status = sync_status(
        &meeting.db(),
        &SyncStatusQuery::new("endpoint-a", 60, "meeting")
            .with_source_kind("ftp")
            .with_now(now),
    )
    .expect("sync status");
    assert_eq!(status.source_kind.as_deref(), Some("ftp"));
    assert_eq!(status.health, "degraded");
    assert_eq!(
        status.last_attempt_at.as_deref(),
        Some("2026-10-16T12:00:00.000Z")
    );
    assert_eq!(status.last_success_at, None);
    assert_eq!(status.last_error.as_deref(), Some("connection refused"));
    assert_eq!(status.next_due_at, None);
    assert!(status.stale);
    assert_eq!(status.states.len(), 1);
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

fn seed_discovery(conn: &Connection) {
    conn.execute_batch(
        r#"
        INSERT INTO tdoc(
            tdoc_number, title, state_source, first_seen_at, last_seen_at, is_provisional
        ) VALUES
            ('S3-269010', 'Prov 10', 'filename',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 1),
            ('S3-269020', 'Prov 20', 'filename',
             '2026-10-16T11:00:00.000Z', '2026-10-16T11:00:00.000Z', 1),
            ('S3-269030', 'Prov no artifact', 'filename',
             '2026-10-16T12:30:00.000Z', '2026-10-16T12:30:00.000Z', 1),
            ('S3-269000', 'Official', 'agenda',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0);

        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, status, source_kind,
            endpoint_id, first_seen_at, last_seen_at
        ) VALUES
            (1, 'working_draft', 'Inbox/Drafts/draft S3-269010-r2.docx',
             'draft S3-269010-r2.docx', 'S3-269010', 'remote', 'ftp', 'endpoint-a',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z'),
            (2, 'working_draft', 'Inbox/Drafts/draft S3-269010-r1.docx',
             'draft S3-269010-r1.docx', 'S3-269010', 'present', 'ftp', 'endpoint-a',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z'),
            (3, 'working_draft', 'Inbox/Drafts/draft S3-269020-r1.docx',
             'draft S3-269020-r1.docx', 'S3-269020', 'present', 'ftp', 'endpoint-a',
             '2026-10-16T11:00:00.000Z', '2026-10-16T11:00:00.000Z'),
            (4, 'working_draft', 'Inbox/Drafts/draft S3-269000-r1.docx',
             'draft S3-269000-r1.docx', 'S3-269000', 'present', 'ftp', 'endpoint-a',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z');

        INSERT INTO assertion(
            id, subject_kind, subject_ref, predicate, object_kind, object_ref,
            source, source_ref, confidence, verified, active, muted, observed_at, detail
        ) VALUES
            (1, 'tdoc', 'S3-269031', 'based_on', 'tdoc', 'S3-269010',
             'filename', 'Inbox/Drafts/hint-S3-269031.docx', 0.7, 0, 0, 0,
             '2026-10-16T12:05:00.000Z', '{"hint_kind":"source"}'),
            (2, 'tdoc', 'S3-269032', 'based_on', 'tdoc', 'S3-269010',
             'filename', '', 0.3, 0, 0, 0,
             '2026-10-16T12:01:00.000Z', NULL),
            (3, 'tdoc', 'S3-269033', 'based_on', 'tdoc', 'S3-269010',
             'filename', 'Inbox/Drafts/same-time.docx', 0.5, 0, 0, 0,
             '2026-10-16T12:00:00.000Z', 'ghost'),
            (4, 'tdoc', 'S3-269034', 'based_on', 'tdoc', 'S3-269010',
             'filename', 'active.docx', 0.7, 0, 1, 0,
             '2026-10-16T12:50:00.000Z', 'active assertion'),
            (5, 'tdoc', 'S3-269035', 'based_on', 'tdoc', 'S3-269010',
             'agenda', 'agenda.htm', 0.7, 0, 0, 0,
             '2026-10-16T12:50:00.000Z', 'wrong source');

        INSERT INTO email(
            id, message_id, subject, from_addr, date_utc, agenda_item, ingested_at
        ) VALUES
            (1, 'm1@test.invalid', 'Agenda mail one', 'a@example.invalid',
             '2026-10-16T12:04:00.000Z', '5.1', '2026-10-16T12:04:30.000Z'),
            (2, 'm2@test.invalid', 'Subject mentioned', 'b@example.invalid',
             '2026-10-16T12:10:00.000Z', '5.2', '2026-10-16T12:10:30.000Z'),
            (3, 'm3@test.invalid', 'Body mentioned', 'c@example.invalid',
             '2026-10-16T12:02:00.000Z', '5.3', '2026-10-16T12:02:30.000Z'),
            (4, 'm4@test.invalid', 'No agenda', 'd@example.invalid',
             '2026-10-16T12:11:00.000Z', NULL, '2026-10-16T12:11:30.000Z'),
            (5, 'm5@test.invalid', 'No date', 'e@example.invalid',
             NULL, '5.4', '2026-10-16T12:03:00.000Z');

        INSERT INTO email_mention(email_id, tdoc_number, scope, confidence) VALUES
            (2, 'S3-269010', 'subject', 0.9),
            (3, 'S3-269010', 'body', 0.8);
        "#,
    )
    .expect("seed discovery rows");
}

#[test]
fn discovery_matches_legacy_sections_ordering_evidence_and_filters() {
    let meeting = SyntheticMeetingDb::empty();
    seed_discovery(&meeting.connect_writable());
    let db = meeting.db();

    let items = discovery(&db, &DiscoveryQuery::legacy()).expect("discovery");
    let refs: Vec<&str> = items.iter().map(|item| item.reference.as_str()).collect();
    assert_eq!(
        refs,
        vec![
            "Inbox/Drafts/hint-S3-269031.docx",
            "1",
            "5",
            "3",
            "2",
            "S3-269010",
            "Inbox/Drafts/same-time.docx",
            "S3-269020",
        ]
    );
    assert_eq!(
        items
            .iter()
            .map(|item| item.kind)
            .collect::<Vec<DiscoveryKind>>(),
        vec![
            DiscoveryKind::FilenameHint,
            DiscoveryKind::AgendaMail,
            DiscoveryKind::AgendaMail,
            DiscoveryKind::AgendaMail,
            DiscoveryKind::FilenameHint,
            DiscoveryKind::ProvisionalTdoc,
            DiscoveryKind::FilenameHint,
            DiscoveryKind::ProvisionalTdoc,
        ]
    );

    let hint = &items[0];
    assert_eq!(hint.title, "S3-269031 → S3-269010");
    assert_eq!(hint.detail.as_deref(), Some("{\"hint_kind\":\"source\"}"));
    assert_eq!(hint.tdocs, vec!["S3-269031", "S3-269010"]);
    assert_eq!(hint.agenda_item, None);
    assert_eq!(hint.confidence, 0.7);
    assert_eq!(hint.created_at.as_deref(), Some("2026-10-16T12:05:00.000Z"));
    assert_eq!(hint.action, Some(DiscoveryAction::Promote));
    assert_eq!(hint.assertion_id, Some(1));
    assert_eq!(hint.artifact_count, 0);
    assert!(hint.artifacts.is_empty());
    let assertion = hint.assertion.as_ref().expect("assertion evidence");
    assert_eq!(assertion.source, "filename");
    assert!(!assertion.active);
    assert!(!assertion.verified);
    assert!(!assertion.muted);
    assert_eq!(assertion.object_ref.as_deref(), Some("S3-269010"));
    assert!(hint.email.is_none());

    let agenda_mail = &items[1];
    assert_eq!(agenda_mail.kind, DiscoveryKind::AgendaMail);
    assert_eq!(agenda_mail.title, "Agenda mail one");
    assert_eq!(agenda_mail.detail.as_deref(), Some("a@example.invalid"));
    assert!(agenda_mail.tdocs.is_empty());
    assert_eq!(agenda_mail.agenda_item.as_deref(), Some("5.1"));
    assert_eq!(agenda_mail.confidence, 0.4);
    assert_eq!(
        agenda_mail.created_at.as_deref(),
        Some("2026-10-16T12:04:00.000Z")
    );
    assert_eq!(agenda_mail.action, None);
    assert_eq!(agenda_mail.assertion_id, None);
    let email = agenda_mail.email.as_ref().expect("email evidence");
    assert_eq!(email.id, 1);
    assert_eq!(email.message_id, "m1@test.invalid");
    assert_eq!(email.agenda_item.as_deref(), Some("5.1"));

    // A mail with no date_utc falls back to ingested_at for created_at.
    let no_date = &items[2];
    assert_eq!(no_date.reference, "5");
    assert_eq!(
        no_date.created_at.as_deref(),
        Some("2026-10-16T12:03:00.000Z")
    );
    assert_eq!(no_date.detail.as_deref(), Some("e@example.invalid"));
    assert_eq!(
        no_date.email.as_ref().expect("email evidence").date_utc,
        None
    );

    // Empty source_ref falls back to the assertion id.
    let no_source_ref = &items[4];
    assert_eq!(no_source_ref.reference, "2");
    assert_eq!(no_source_ref.title, "S3-269032 → S3-269010");

    // Provisional item includes sorted basenames, count and artifact evidence.
    let provisional = &items[5];
    assert_eq!(provisional.kind, DiscoveryKind::ProvisionalTdoc);
    assert_eq!(provisional.title, "S3-269010 (provisional)");
    assert_eq!(
        provisional.detail.as_deref(),
        Some("draft S3-269010-r1.docx, draft S3-269010-r2.docx")
    );
    assert_eq!(provisional.tdocs, vec!["S3-269010"]);
    assert_eq!(provisional.confidence, 0.7);
    assert_eq!(provisional.action, Some(DiscoveryAction::Track));
    assert_eq!(provisional.assertion_id, None);
    assert_eq!(provisional.artifact_count, 2);
    assert_eq!(provisional.artifacts.len(), 2);
    assert_eq!(
        provisional.artifacts[0].logical_path,
        "Inbox/Drafts/draft S3-269010-r1.docx"
    );
    assert_eq!(provisional.artifacts[0].id, 2);
    assert_eq!(provisional.artifacts[0].status, "present");
    assert_eq!(
        provisional.artifacts[1].logical_path,
        "Inbox/Drafts/draft S3-269010-r2.docx"
    );
    assert_eq!(provisional.artifacts[1].status, "remote");
    assert_eq!(
        provisional.artifacts[1].endpoint_id.as_deref(),
        Some("endpoint-a")
    );
    assert!(provisional.assertion.is_none());
    assert!(provisional.email.is_none());

    // Same created_at: provisional (earlier legacy section) precedes hints.
    assert_eq!(items[6].kind, DiscoveryKind::FilenameHint);
    assert_eq!(
        items[6].created_at.as_deref(),
        Some("2026-10-16T12:00:00.000Z")
    );

    // Filters.
    let provisional_only = discovery(
        &db,
        &DiscoveryQuery {
            kind: Some(DiscoveryKind::ProvisionalTdoc),
            ..DiscoveryQuery::default()
        },
    )
    .expect("provisional filter");
    assert_eq!(
        provisional_only
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-269010", "S3-269020"]
    );

    let hints_only = discovery(
        &db,
        &DiscoveryQuery {
            kind: Some(DiscoveryKind::FilenameHint),
            ..DiscoveryQuery::default()
        },
    )
    .expect("hint filter");
    assert_eq!(
        hints_only
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Inbox/Drafts/hint-S3-269031.docx",
            "2",
            "Inbox/Drafts/same-time.docx"
        ]
    );

    let mail_only = discovery(
        &db,
        &DiscoveryQuery {
            kind: Some(DiscoveryKind::AgendaMail),
            ..DiscoveryQuery::default()
        },
    )
    .expect("mail filter");
    assert_eq!(
        mail_only
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec!["1", "5", "3"]
    );

    let promoted = discovery(
        &db,
        &DiscoveryQuery {
            action: Some(DiscoveryAction::Promote),
            ..DiscoveryQuery::default()
        },
    )
    .expect("action filter");
    assert_eq!(promoted.len(), 3);
    assert!(promoted
        .iter()
        .all(|item| item.kind == DiscoveryKind::FilenameHint));

    let for_tdoc = discovery(
        &db,
        &DiscoveryQuery {
            tdoc: Some("S3-269010".to_owned()),
            ..DiscoveryQuery::default()
        },
    )
    .expect("tdoc filter");
    assert_eq!(
        for_tdoc
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Inbox/Drafts/hint-S3-269031.docx",
            "2",
            "S3-269010",
            "Inbox/Drafts/same-time.docx"
        ]
    );

    let for_agenda = discovery(
        &db,
        &DiscoveryQuery {
            agenda_item: Some("5.3".to_owned()),
            ..DiscoveryQuery::default()
        },
    )
    .expect("agenda filter");
    assert_eq!(for_agenda.len(), 1);
    assert_eq!(for_agenda[0].reference, "3");

    let limited = discovery(
        &db,
        &DiscoveryQuery {
            limit: Some(2),
            ..DiscoveryQuery::default()
        },
    )
    .expect("limit");
    assert_eq!(
        limited
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec!["Inbox/Drafts/hint-S3-269031.docx", "1"]
    );

    let zero_limit = discovery(
        &db,
        &DiscoveryQuery {
            limit: Some(0),
            ..DiscoveryQuery::default()
        },
    )
    .expect("zero limit");
    assert!(zero_limit.is_empty());

    assert_deterministic_serde(&items);
    let json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&items).expect("json")).expect("value");
    assert!(json[0].get("ref").is_some());
    assert!(json[0].get("reference").is_none());
    assert_eq!(json[0]["kind"], "filename_hint");
    assert_eq!(json[5]["kind"], "provisional_tdoc");
    assert_eq!(json[1]["kind"], "agenda_mail");
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

fn seed_notifications(conn: &Connection) {
    conn.execute_batch(
        r#"
        INSERT INTO tdoc(
            tdoc_number, title, agenda_item, first_seen_at, last_seen_at, is_tracked
        ) VALUES
            ('S3-A', 'Tracked A', '1.1',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 1),
            ('S3-B', 'Tracked B', '1.2',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 1),
            ('S3-C', 'Other C', '2.2',
             '2026-10-16T12:30:00.000Z', '2026-10-16T12:30:00.000Z', 0),
            ('S3-D', NULL, '2.3',
             '2026-10-16T12:06:00.000Z', '2026-10-16T12:06:00.000Z', 0),
            ('S3-OLD', 'Old Other', NULL,
             '2026-10-16T11:00:00.000Z', '2026-10-16T11:00:00.000Z', 0);

        INSERT INTO tracked_tdoc(tdoc_number, added_at, added_by, origin) VALUES
            ('S3-A', '2026-10-16T12:00:00.000Z', 'operator', 'manual'),
            ('S3-B', '2026-10-16T12:00:00.000Z', 'operator', 'manual');

        INSERT INTO assertion(
            id, subject_kind, subject_ref, predicate, object_kind, object_ref,
            source, confidence, verified, active, muted, observed_at
        ) VALUES
            (1, 'tdoc', 'S3-C', 'revision_of', 'tdoc', 'S3-A',
             'agenda', 0.8, 1, 1, 0, '2026-10-16T12:10:00.000Z'),
            (2, 'tdoc', 'S3-C', 'revision_of', 'tdoc', 'S3-A',
             'mail', 1.0, 1, 1, 0, '2026-10-16T12:15:00.000Z'),
            (3, 'tdoc', 'S3-OLD', 'based_on', 'tdoc', 'S3-A',
             'agenda', 1.0, 1, 1, 0, '2026-10-16T10:00:00.000Z'),
            (4, 'tdoc', 'S3-C', 'based_on', 'tdoc', 'S3-OLD',
             'agenda', 1.0, 1, 1, 0, '2026-10-16T12:05:00.000Z'),
            (5, 'tdoc', 'S3-A', 'revision_of', 'tdoc', 'S3-B',
             'agenda', 1.0, 1, 1, 0, '2026-10-16T12:05:00.000Z'),
            (6, 'tdoc', 'S3-MISSING', 'merged_into', 'tdoc', 'S3-A',
             'agenda', 1.0, 1, 1, 0, '2026-10-16T12:20:00.000Z'),
            (7, 'tdoc', 'S3-A', 'based_on', 'tdoc', 'S3-D',
             'agenda', 0.5, 1, 1, 0, '2026-10-16T12:05:00.000Z'),
            (10, 'tdoc', 'S3-A', 'decision', NULL, NULL,
             'agenda', 1.0, 1, 1, 0, '2026-10-16T12:20:00.000Z'),
            (11, 'tdoc', 'S3-A', 'decision', NULL, NULL,
             'agenda', 1.0, 1, 0, 0, '2026-10-16T12:25:00.000Z'),
            (12, 'tdoc', 'S3-A', 'decision', NULL, NULL,
             'agenda', 1.0, 1, 1, 1, '2026-10-16T12:25:00.000Z'),
            (13, 'tdoc', 'S3-A', 'decision', NULL, NULL,
             'agenda', 1.0, 1, 1, 0, '2026-10-16T12:25:00.000Z'),
            (14, 'tdoc', 'S3-A', 'decision', NULL, NULL,
             'agenda', 1.0, 1, 1, 0, '2026-10-16T11:00:00.000Z'),
            (15, 'tdoc', 'S3-C', 'decision', NULL, NULL,
             'agenda', 1.0, 1, 1, 0, '2026-10-16T12:55:00.000Z');

        UPDATE assertion SET value = 'agreed' WHERE id = 10;
        UPDATE assertion SET value = 'revised' WHERE id = 11;
        UPDATE assertion SET value = 'muted' WHERE id = 12;
        UPDATE assertion SET value = 'old' WHERE id = 14;
        UPDATE assertion SET value = 'untracked' WHERE id = 15;

        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, remote_mtime,
            remote_size, first_seen_at, last_seen_at, source_kind, status
        ) VALUES
            (1, 'working_draft', 'Inbox/Drafts/new.docx', 'new.docx', 'S3-A',
             '2026-10-16T12:39:00', 123,
             '2026-10-16T12:40:00.000Z', '2026-10-16T12:40:00.000Z', 'ftp', 'present'),
            (2, 'inbox_document', 'Inbox/doc.zip', '', 'S3-A',
             NULL, 456,
             '2026-10-16T12:05:00.000Z', '2026-10-16T12:05:00.000Z', 'ftp', 'present'),
            (3, 'working_draft', 'Inbox/Drafts/old.docx', 'old.docx', 'S3-A',
             NULL, 10,
             '2026-10-16T11:00:00.000Z', '2026-10-16T11:00:00.000Z', 'ftp', 'present'),
            (4, 'working_draft', 'Inbox/Drafts/untracked.docx', 'untracked.docx', 'S3-C',
             NULL, 10,
             '2026-10-16T12:45:00.000Z', '2026-10-16T12:45:00.000Z', 'ftp', 'present'),
            (5, 'agenda', 'Inbox/agenda.htm', 'agenda.htm', 'S3-A',
             NULL, 10,
             '2026-10-16T12:50:00.000Z', '2026-10-16T12:50:00.000Z', 'ftp', 'present');

        INSERT INTO note(id, target_kind, target_ref, body, author, source) VALUES
            (1, 'tdoc', 'S3-A', 'Note for tracked A', 'operator', 'user');
        INSERT INTO conflict(id, predicate, subject_ref, assertion_ids, status) VALUES
            (1, 'decision', 'S3-A', '[]', 'open');
        INSERT INTO thread(id, root_message_id, normalized_subject) VALUES
            (1, 'root@test.invalid', 'tracked subject');
        INSERT INTO email(
            id, message_id, thread_id, subject, from_addr, date_utc, agenda_item, ingested_at
        ) VALUES
            (1, 'root@test.invalid', 1, '[SA3#900][S3-A] subject',
             'a@example.invalid', '2026-10-16T12:00:00.000Z', '1.1',
             '2026-10-16T12:00:00.000Z');

        INSERT INTO notification_seen(ref, seen_at) VALUES
            ('S3-C-S3-A-revision_of', '2026-10-16T12:35:00.000Z'),
            ('Inbox/Drafts/new.docx', '2026-10-16T12:41:00.000Z'),
            ('unrelated:ref', '2026-10-16T12:42:00.000Z');
        "#,
    )
    .expect("seed notification rows");
}

#[test]
fn notifications_cover_lineage_artifacts_decisions_seen_and_filters() {
    let meeting = SyntheticMeetingDb::empty();
    seed_notifications(&meeting.connect_writable());
    let db = meeting.db();

    let items = notifications(&db, &NotificationQuery::legacy()).expect("notifications");
    assert_eq!(items.len(), 5);
    assert_eq!(
        items
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Inbox/Drafts/new.docx",
            "S3-C-S3-A-revision_of",
            "decision-10",
            "S3-A-S3-D-based_on",
            "Inbox/doc.zip"
        ]
    );
    assert_eq!(
        items
            .iter()
            .map(|item| item.kind)
            .collect::<Vec<NotificationKind>>(),
        vec![
            NotificationKind::Artifact,
            NotificationKind::Lineage,
            NotificationKind::Decision,
            NotificationKind::Lineage,
            NotificationKind::Artifact,
        ]
    );

    let artifact = &items[0];
    assert_eq!(artifact.title, "New file for S3-A");
    assert_eq!(
        artifact.detail.as_deref(),
        Some("new.docx · FTP 2026-10-16T12:39:00")
    );
    assert_eq!(artifact.tdocs, vec!["S3-A"]);
    assert_eq!(
        artifact.tdoc_titles.get("S3-A").map(String::as_str),
        Some("new.docx")
    );
    assert_eq!(artifact.agenda_item.as_deref(), Some("1.1"));
    assert_eq!(
        artifact.created_at.as_deref(),
        Some("2026-10-16T12:40:00.000Z")
    );
    assert_eq!(artifact.action, None);
    assert_eq!(artifact.action_ref, None);
    assert!(artifact.seen);

    // Duplicate lineage assertions collapse to the newest edge; both tracked
    // sides are excluded; missing untracked TDocs are excluded; edges before
    // tracked_tdoc.added_at are excluded.
    let lineage = &items[1];
    assert_eq!(lineage.title, "New link to S3-C");
    assert_eq!(
        lineage.detail.as_deref(),
        Some("revision_of with tracked S3-A (100%)")
    );
    assert_eq!(lineage.tdocs, vec!["S3-A", "S3-C"]);
    assert_eq!(
        lineage.tdoc_titles.get("S3-A").map(String::as_str),
        Some("Tracked A")
    );
    assert_eq!(
        lineage.tdoc_titles.get("S3-C").map(String::as_str),
        Some("Other C")
    );
    assert_eq!(lineage.agenda_item.as_deref(), Some("2.2"));
    // max(edge.observed_at 12:15, other.first_seen_at 12:30) = 12:30.
    assert_eq!(
        lineage.created_at.as_deref(),
        Some("2026-10-16T12:30:00.000Z")
    );
    assert_eq!(lineage.action, Some(NotificationAction::Track));
    assert_eq!(lineage.action_ref.as_deref(), Some("S3-C"));
    assert!(lineage.seen);

    let decision = &items[2];
    assert_eq!(decision.title, "S3-A is now agreed");
    assert_eq!(decision.detail.as_deref(), Some("via agenda"));
    assert_eq!(decision.tdocs, vec!["S3-A"]);
    assert_eq!(
        decision.tdoc_titles.get("S3-A").map(String::as_str),
        Some("Tracked A")
    );
    assert_eq!(decision.agenda_item.as_deref(), Some("1.1"));
    assert_eq!(
        decision.created_at.as_deref(),
        Some("2026-10-16T12:20:00.000Z")
    );
    assert_eq!(decision.action, None);
    assert_eq!(decision.action_ref, None);
    assert!(!decision.seen);

    let reverse_lineage = &items[3];
    assert_eq!(reverse_lineage.title, "New link to S3-D");
    assert_eq!(
        reverse_lineage.detail.as_deref(),
        Some("based_on with tracked S3-A (50%)")
    );
    assert_eq!(reverse_lineage.tdocs, vec!["S3-A", "S3-D"]);
    assert_eq!(reverse_lineage.tdoc_titles.len(), 1);
    assert_eq!(
        reverse_lineage.tdoc_titles.get("S3-A").map(String::as_str),
        Some("Tracked A")
    );
    assert_eq!(reverse_lineage.agenda_item.as_deref(), Some("2.3"));
    assert_eq!(reverse_lineage.action_ref.as_deref(), Some("S3-D"));
    assert_eq!(
        reverse_lineage.created_at.as_deref(),
        Some("2026-10-16T12:06:00.000Z")
    );
    assert!(!reverse_lineage.seen);

    let fallback_artifact = &items[4];
    assert_eq!(fallback_artifact.detail.as_deref(), Some("Inbox/doc.zip"));
    assert_eq!(
        fallback_artifact
            .tdoc_titles
            .get("S3-A")
            .map(String::as_str),
        Some("Inbox/doc.zip")
    );
    assert!(!fallback_artifact.seen);

    // Limit truncates after ordering.
    let limited = notifications(
        &db,
        &NotificationQuery {
            limit: 2,
            only_unseen: false,
        },
    )
    .expect("limited notifications");
    assert_eq!(
        limited
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec!["Inbox/Drafts/new.docx", "S3-C-S3-A-revision_of"]
    );

    // Only unseen filters before applying the limit.
    let unseen = notifications(
        &db,
        &NotificationQuery {
            limit: 100,
            only_unseen: true,
        },
    )
    .expect("unseen notifications");
    assert_eq!(
        unseen
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec!["decision-10", "S3-A-S3-D-based_on", "Inbox/doc.zip"]
    );
    assert!(unseen.iter().all(|item| !item.seen));

    let unseen_limited = notifications(
        &db,
        &NotificationQuery {
            limit: 2,
            only_unseen: true,
        },
    )
    .expect("limited unseen notifications");
    assert_eq!(
        unseen_limited
            .iter()
            .map(|item| item.reference.as_str())
            .collect::<Vec<_>>(),
        vec!["decision-10", "S3-A-S3-D-based_on"]
    );

    assert_deterministic_serde(&items);
    let json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&items).expect("json")).expect("value");
    assert!(json[0].get("ref").is_some());
    assert!(json[0].get("reference").is_none());
    assert_eq!(json[0]["kind"], "artifact");
    assert_eq!(json[1]["kind"], "lineage");
    assert_eq!(json[2]["kind"], "decision");

    // Reading notifications never writes notification_seen rows.
    let connection = meeting.connect_read_only();
    let seen_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM notification_seen", [], |row| {
            row.get(0)
        })
        .expect("seen count");
    assert_eq!(seen_count, 3);
}

#[test]
fn notifications_include_new_mail_after_baseline_without_tracked_tdocs() {
    let meeting = SyntheticMeetingDb::empty();
    {
        let conn = meeting.connect_writable();
        conn.execute_batch(
            r#"
            INSERT INTO email(
                id, message_id, subject, from_addr, date_utc, agenda_item, ingested_at
            ) VALUES
                (1, 'old@test.invalid', '[SA3#900] old', 'old@example.invalid',
                 '2026-10-16T11:00:00.000Z', '1.1', '2026-10-16T11:00:00.000Z'),
                (2, 'new@test.invalid', '[SA3#900] New matching mail', 'Alice <alice@example.invalid>',
                 '2026-10-16T12:00:00.000Z', '2.1', '2026-10-16T12:01:00.000Z');
            INSERT INTO meeting_meta(key, value) VALUES ('mail.notification.baseline', '1');
            "#,
        )
        .expect("seed new mail");
    }
    let db = meeting.db();
    let items = notifications(&db, &NotificationQuery::legacy()).expect("notifications");
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.kind, NotificationKind::Mail);
    assert_eq!(item.reference, "mail-2");
    assert_eq!(item.title, "New mail: [SA3#900] New matching mail");
    assert_eq!(
        item.detail.as_deref(),
        Some("Alice <alice@example.invalid> · 2026-10-16T12:00:00.000Z")
    );
    assert_eq!(item.agenda_item.as_deref(), Some("2.1"));
    assert_eq!(item.created_at.as_deref(), Some("2026-10-16T12:01:00.000Z"));
    assert!(!item.seen);
    assert!(item.tdocs.is_empty());

    // Marking the mail notification seen hides it from the unseen query.
    {
        let conn = meeting.connect_writable();
        conn.execute(
            "INSERT INTO notification_seen(ref, seen_at) VALUES ('mail-2', '2026-10-16T12:02:00.000Z')",
            [],
        )
        .expect("mark seen");
    }
    let unseen = notifications(
        &db,
        &NotificationQuery {
            limit: 100,
            only_unseen: true,
        },
    )
    .expect("unseen notifications");
    assert!(unseen.is_empty());

    // Without a baseline, historical/migrated mail is not surfaced.
    {
        let conn = meeting.connect_writable();
        conn.execute(
            "DELETE FROM meeting_meta WHERE key = 'mail.notification.baseline'",
            [],
        )
        .expect("clear baseline");
    }
    assert!(notifications(&db, &NotificationQuery::legacy())
        .expect("notifications")
        .is_empty());
}

#[test]
fn notifications_require_tracked_tdoc_and_default_limit() {
    let meeting = SyntheticMeetingDb::empty();
    {
        let conn = meeting.connect_writable();
        conn.execute_batch(
            "INSERT INTO tdoc(tdoc_number, title, first_seen_at, last_seen_at, is_tracked) \
                 VALUES ('S3-A', 'Tracked', '2026-10-16T12:00:00.000Z', \
                         '2026-10-16T12:00:00.000Z', 1);",
        )
        .expect("seed tracked flag only");
    }
    // is_tracked without tracked_tdoc membership produces no notifications.
    assert!(notifications(&meeting.db(), &NotificationQuery::legacy())
        .expect("notifications")
        .is_empty());
    // Default limit is the legacy 100.
    assert_eq!(NotificationQuery::default().limit, 100);
    assert_eq!(UserActionQuery::default().limit, 100);
}

// ---------------------------------------------------------------------------
// User actions / legacy log
// ---------------------------------------------------------------------------

fn seed_user_actions(conn: &Connection) {
    conn.execute_batch(
        r#"
        INSERT INTO user_action(id, action, target_kind, target_ref, detail, created_at) VALUES
            (1, 'note_created', 'tdoc', 'S3-A', 'first', '2026-10-16T12:00:00.000Z'),
            (2, 'track', 'tdoc', 'S3-A', NULL, '2026-10-16T12:05:00.000Z'),
            (3, 'note_created', 'draft', '1', 'draft note', '2026-10-16T12:05:00.000Z'),
            (4, 'node_hidden', 'tdoc', 'S3-B', NULL, '2026-10-16T12:10:00.000Z');
        "#,
    )
    .expect("seed user actions");
}

#[test]
fn user_actions_and_log_filter_order_limit_and_serialize() {
    let meeting = SyntheticMeetingDb::empty();
    seed_user_actions(&meeting.connect_writable());
    let db = meeting.db();

    let newest = user_actions(&db, &UserActionQuery::legacy()).expect("user actions");
    assert_eq!(
        newest.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![4, 3, 2, 1]
    );
    assert_eq!(
        newest[0],
        UserAction {
            id: 4,
            action: "node_hidden".to_owned(),
            target_kind: Some("tdoc".to_owned()),
            target_ref: Some("S3-B".to_owned()),
            detail: None,
            created_at: Some("2026-10-16T12:10:00.000Z".to_owned()),
        }
    );
    assert_eq!(
        newest[1].created_at.as_deref(),
        Some("2026-10-16T12:05:00.000Z")
    );

    let oldest = user_actions(
        &db,
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("oldest user actions");
    assert_eq!(
        oldest.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );

    let by_action = user_actions(
        &db,
        &UserActionQuery {
            action: Some("note_created".to_owned()),
            ..UserActionQuery::default()
        },
    )
    .expect("action filter");
    assert_eq!(
        by_action.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![3, 1]
    );

    let by_target_kind = user_actions(
        &db,
        &UserActionQuery {
            target_kind: Some("tdoc".to_owned()),
            ..UserActionQuery::default()
        },
    )
    .expect("target kind filter");
    assert_eq!(
        by_target_kind.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![4, 2, 1]
    );

    let by_target_ref = user_actions(
        &db,
        &UserActionQuery {
            target_ref: Some("S3-A".to_owned()),
            ..UserActionQuery::default()
        },
    )
    .expect("target ref filter");
    assert_eq!(
        by_target_ref.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![2, 1]
    );

    let combined = user_actions(
        &db,
        &UserActionQuery {
            action: Some("note_created".to_owned()),
            target_kind: Some("tdoc".to_owned()),
            target_ref: Some("S3-A".to_owned()),
            ..UserActionQuery::default()
        },
    )
    .expect("combined filter");
    assert_eq!(
        combined.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![1]
    );

    let limited = user_actions(
        &db,
        &UserActionQuery {
            limit: 2,
            ..UserActionQuery::default()
        },
    )
    .expect("limit");
    assert_eq!(
        limited.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![4, 3]
    );

    let zero_limit = user_actions(
        &db,
        &UserActionQuery {
            limit: 0,
            ..UserActionQuery::default()
        },
    )
    .expect("zero limit");
    assert!(zero_limit.is_empty());

    // Legacy /api/log is exactly the user_action view.
    let legacy_log = log(&db, &UserActionQuery::legacy()).expect("legacy log");
    assert_eq!(legacy_log, newest);
    let filtered_log = log(
        &db,
        &UserActionQuery {
            action: Some("track".to_owned()),
            ..UserActionQuery::default()
        },
    )
    .expect("filtered log");
    assert_eq!(
        filtered_log.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![2]
    );

    assert_deterministic_serde(&newest);
    let json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&newest).expect("json")).expect("value");
    assert_eq!(json[0]["id"], 4);
    assert_eq!(json[0]["action"], "node_hidden");
    assert!(json[0]["detail"].is_null());
}

// ---------------------------------------------------------------------------
// Sync status
// ---------------------------------------------------------------------------

fn seed_sync_status(conn: &Connection) {
    conn.execute_batch(
        r#"
        INSERT INTO sync_state(
            source_kind, endpoint_id, last_attempt_at, last_success_at,
            last_error, next_due_at, health
        ) VALUES
            ('ftp', 'endpoint-a', '2026-10-16T12:30:00.000Z',
             '2026-10-16T12:00:05.000Z', 'timeout',
             '2026-10-16T12:45:00.000Z', 'degraded'),
            ('https', 'endpoint-b', NULL,
             '2026-10-16T12:01:00.000Z', NULL, NULL, 'ok');

        INSERT INTO tdoc(
            tdoc_number, title, agenda_item, first_seen_at, last_seen_at, is_tracked
        ) VALUES
            ('S3-A', 'Tracked A', '1.1',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 1),
            ('S3-B', 'Other B', '1.2',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0);
        INSERT INTO tracked_tdoc(tdoc_number, added_at) VALUES
            ('S3-A', '2026-10-16T12:00:00.000Z');

        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, status, source_kind
        ) VALUES
            (1, 'working_draft', 'Drafts/a.docx', 'a.docx', 'S3-A', 'present', 'ftp'),
            (2, 'inbox_document', 'Inbox/b.docx', 'b.docx', 'S3-A', 'remote', 'ftp'),
            (3, 'working_draft', 'Drafts/c.docx', 'c.docx', 'S3-A', 'failed', 'ftp'),
            (4, 'inbox_document', 'Inbox/d.docx', 'd.docx', 'S3-A', 'missing', 'ftp'),
            (5, 'working_draft', 'Drafts/e.docx', 'e.docx', NULL, 'present', 'ftp'),
            (6, 'working_draft', 'Drafts/f.docx', 'f.docx', NULL, 'pending', 'ftp'),
            (7, 'remote_file', 'Inbox/g.bin', 'g.bin', NULL, 'quarantined', 'ftp');

        INSERT INTO artifact_observation(
            id, artifact_id, observed_at, remote_size, change_kind
        ) VALUES
            (1, 1, '2026-10-16T12:40:00.000Z', 10, 'added'),
            (2, 2, '2026-10-16T12:35:00.000Z', 20, 'added'),
            (3, 3, '2026-10-16T12:50:00.000Z', 30, 'added');

        INSERT INTO ingest_run(
            id, kind, endpoint_id, path, fetched_at, content_hash, row_count, status
        ) VALUES
            (1, 'agenda_html', 'endpoint-a', '/Inbox/agenda.htm',
             '2026-10-16T12:45:00.000Z', 'hash-1', 5, 'ok'),
            (2, 'agenda_html', 'endpoint-a', '/Inbox/agenda-old.htm',
             '2026-10-16T12:20:00.000Z', 'hash-2', 4, 'ok'),
            (3, 'excel', 'endpoint-a', '/Inbox/list.xlsx',
             '2026-10-16T13:00:00.000Z', 'hash-3', 2, 'ok');

        INSERT INTO thread(id, root_message_id, normalized_subject) VALUES
            (1, 'root@test.invalid', 'sync status subject');
        INSERT INTO email(
            id, message_id, thread_id, subject, from_addr, date_utc,
            agenda_item, ingested_at
        ) VALUES
            (1, 'm1@test.invalid', 1, 'Mail one', 'a@example.invalid',
             '2026-10-15T09:00:00.000Z', '5.1', '2026-10-16T12:25:00.000Z'),
            (2, 'm2@test.invalid', NULL, 'Mail two', 'b@example.invalid',
             NULL, NULL, '2026-10-16T12:30:00.000Z');
        INSERT INTO email_mention(email_id, tdoc_number, scope, confidence) VALUES
            (1, 'S3-A', 'body', 0.9),
            (2, 'S3-A', 'body', 0.8);

        INSERT INTO conflict(id, predicate, subject_ref, assertion_ids, status) VALUES
            (1, 'decision', 'S3-A', '[]', 'open'),
            (2, 'decision', 'S3-B', '[]', 'resolved');

        INSERT INTO note(id, target_kind, target_ref, body, source) VALUES
            (1, 'tdoc', 'S3-A', 'note one', 'user'),
            (2, 'tdoc', 'S3-B', 'note two', 'user');

        INSERT INTO remote_entry(
            endpoint_id, path, name, size, mtime, fetch_state, missing_since
        ) VALUES
            ('endpoint-a', '/Inbox/', 'a.docx', 10,
             '2026-10-16T12:00:00', 'cached', NULL),
            ('endpoint-a', '/Inbox/', 'b.docx', 20,
             '2026-10-16T12:00:00', 'pending', NULL),
            ('endpoint-a', '/Inbox/', 'c.docx', 30,
             '2026-10-16T12:00:00', 'cached', '2026-10-16T12:10:00.000Z'),
            ('endpoint-b', '/Inbox/', 'd.docx', 40,
             '2026-10-16T12:00:00', 'pending', NULL);
        "#,
    )
    .expect("seed sync rows");
}

#[test]
fn sync_status_reports_legacy_fields_extensions_and_state_rows() {
    let meeting = SyntheticMeetingDb::empty();
    seed_sync_status(&meeting.connect_writable());
    let db = meeting.db();
    let now = at("2026-10-16T13:00:00Z");

    let status = sync_status(
        &db,
        &SyncStatusQuery::new("endpoint-a", 60, "meeting")
            .with_source_kind("ftp")
            .with_now(now),
    )
    .expect("sync status");

    assert_eq!(status.source_kind.as_deref(), Some("ftp"));
    assert_eq!(status.endpoint, "endpoint-a");
    assert_eq!(status.endpoint_id, "endpoint-a");
    assert_eq!(status.health, "degraded");
    assert_eq!(
        status.last_attempt_at.as_deref(),
        Some("2026-10-16T12:30:00.000Z")
    );
    assert_eq!(
        status.last_success_at.as_deref(),
        Some("2026-10-16T12:00:05.000Z")
    );
    assert_eq!(status.last_error.as_deref(), Some("timeout"));
    // Stored next_due_at overrides the computed value.
    assert_eq!(
        status.next_due_at.as_deref(),
        Some("2026-10-16T12:45:00.000Z")
    );
    assert_eq!(status.interval_s, 60);
    assert_eq!(status.mode, "meeting");
    assert!(!status.stale);
    assert_eq!(
        status.refresh,
        SyncRefreshStatus {
            drafts: Some("2026-10-16T12:50:00.000Z".to_owned()),
            inbox: Some("2026-10-16T12:35:00.000Z".to_owned()),
            agenda: Some("2026-10-16T12:45:00.000Z".to_owned()),
            mail: Some("2026-10-16T12:30:00.000Z".to_owned()),
        }
    );
    assert_eq!(
        status.counts,
        SyncCounts {
            tdocs: 2,
            artifacts: 7,
            emails: 2,
            open_conflicts: 1,
        }
    );
    assert_eq!(
        status.artifacts,
        SyncArtifactCounts {
            total: 7,
            present: 2,
            pending: 2,
            failed: 1,
            missing: 1,
            other: 1,
        }
    );
    assert_eq!(
        status.remote_entries,
        SyncRemoteEntryCounts {
            total: 4,
            cached: 2,
            pending: 2,
            other: 0,
            missing: 1,
        }
    );
    assert_eq!(
        status.mail,
        SyncMailSummary {
            emails: 2,
            threads: 1,
            mentions: 2,
            with_agenda_item: 1,
            last_ingested_at: Some("2026-10-16T12:30:00.000Z".to_owned()),
            latest_email_date: Some("2026-10-15T09:00:00.000Z".to_owned()),
        }
    );
    assert_eq!(
        status.states,
        vec![
            SyncStateRow {
                source_kind: "ftp".to_owned(),
                endpoint_id: "endpoint-a".to_owned(),
                health: "degraded".to_owned(),
                last_attempt_at: Some("2026-10-16T12:30:00.000Z".to_owned()),
                last_success_at: Some("2026-10-16T12:00:05.000Z".to_owned()),
                last_error: Some("timeout".to_owned()),
                next_due_at: Some("2026-10-16T12:45:00.000Z".to_owned()),
            },
            SyncStateRow {
                source_kind: "https".to_owned(),
                endpoint_id: "endpoint-b".to_owned(),
                health: "ok".to_owned(),
                last_attempt_at: None,
                last_success_at: Some("2026-10-16T12:01:00.000Z".to_owned()),
                last_error: None,
                next_due_at: None,
            },
        ]
    );
    assert_eq!(status.server_time, "2026-10-16T13:00:00.000000Z");
    assert_deterministic_serde(&status);

    // Source kind omitted: deterministic first matching state row.
    let no_source_kind = sync_status(
        &db,
        &SyncStatusQuery::new("endpoint-a", 60, "meeting").with_now(now),
    )
    .expect("sync status without source kind");
    assert_eq!(no_source_kind.source_kind.as_deref(), Some("ftp"));
    assert_eq!(no_source_kind.health, "degraded");

    // Existing state row with no stored next_due_at derives next_due from the
    // latest observation plus the poll interval.
    let endpoint_b = sync_status(
        &db,
        &SyncStatusQuery::new("endpoint-b", 30, "idle")
            .with_source_kind("https")
            .with_now(now),
    )
    .expect("endpoint-b status");
    assert_eq!(endpoint_b.source_kind.as_deref(), Some("https"));
    assert_eq!(endpoint_b.health, "ok");
    assert_eq!(endpoint_b.last_attempt_at, None);
    assert_eq!(
        endpoint_b.last_success_at.as_deref(),
        Some("2026-10-16T12:01:00.000Z")
    );
    assert_eq!(
        endpoint_b.next_due_at.as_deref(),
        Some("2026-10-16T12:50:30.000000Z")
    );
    assert_eq!(endpoint_b.mode, "idle");
    assert!(!endpoint_b.stale);

    // Absent state row falls back to legacy synthesis from observations.
    let missing = sync_status(
        &db,
        &SyncStatusQuery::new("endpoint-missing", 45, "meeting")
            .with_source_kind("ftp")
            .with_now(now),
    )
    .expect("missing endpoint status");
    assert_eq!(missing.source_kind.as_deref(), Some("ftp"));
    assert_eq!(missing.health, "ok");
    assert_eq!(missing.last_attempt_at, None);
    assert_eq!(
        missing.last_success_at.as_deref(),
        Some("2026-10-16T12:50:00.000Z")
    );
    assert_eq!(missing.last_error, None);
    assert_eq!(
        missing.next_due_at.as_deref(),
        Some("2026-10-16T12:50:45.000000Z")
    );
    assert!(!missing.stale);
    assert_eq!(missing.states.len(), 2);
}

// ---------------------------------------------------------------------------
// Read-only behavior
// ---------------------------------------------------------------------------

fn snapshot(db: &MirkoDb) -> BTreeMap<String, Vec<String>> {
    let connection = db.connect_read_only().expect("read-only connection");
    let tables = [
        "tdoc",
        "tracked_tdoc",
        "artifact",
        "artifact_observation",
        "ingest_run",
        "assertion",
        "conflict",
        "note",
        "thread",
        "email",
        "email_mention",
        "user_action",
        "sync_state",
        "remote_entry",
        "notification_seen",
        "node_status",
        "hidden_node",
    ];
    let mut result = BTreeMap::new();
    for table in tables {
        let mut statement = connection
            .prepare(&format!("SELECT * FROM \"{table}\" ORDER BY rowid"))
            .expect("prepare snapshot query");
        let column_count = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                let mut values = Vec::with_capacity(column_count);
                for index in 0..column_count {
                    let value = match row.get_ref(index)? {
                        ValueRef::Null => "NULL".to_owned(),
                        ValueRef::Integer(value) => value.to_string(),
                        ValueRef::Real(value) => value.to_string(),
                        ValueRef::Text(value) => String::from_utf8_lossy(value).into_owned(),
                        ValueRef::Blob(value) => format!("blob:{}", value.len()),
                    };
                    values.push(value);
                }
                Ok(values.join("|"))
            })
            .expect("query snapshot rows");
        let mut rows_out = Vec::new();
        for row in rows {
            rows_out.push(row.expect("snapshot row"));
        }
        result.insert(table.to_owned(), rows_out);
    }
    result
}

#[test]
fn all_read_models_leave_the_database_unchanged() {
    let meeting = SyntheticMeetingDb::empty();
    {
        let conn = meeting.connect_writable();
        conn.execute_batch(
            r#"
            INSERT INTO tdoc(tdoc_number, title, first_seen_at, last_seen_at, is_tracked, is_provisional)
                VALUES ('S3-P', 'Provisional', '2026-10-16T12:00:00.000Z',
                        '2026-10-16T12:00:00.000Z', 0, 1),
                       ('S3-T', 'Tracked', '2026-10-16T12:00:00.000Z',
                        '2026-10-16T12:00:00.000Z', 1, 0);
            INSERT INTO tracked_tdoc(tdoc_number, added_at)
                VALUES ('S3-T', '2026-10-16T12:00:00.000Z');
            INSERT INTO artifact(id, kind, logical_path, filename, tdoc_number, status, source_kind, first_seen_at, last_seen_at)
                VALUES (1, 'working_draft', 'Inbox/Drafts/p.docx', 'p.docx', 'S3-P',
                        'present', 'ftp', '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z'),
                       (2, 'working_draft', 'Inbox/Drafts/t.docx', 't.docx', 'S3-T',
                        'present', 'ftp', '2026-10-16T12:01:00.000Z', '2026-10-16T12:01:00.000Z');
            INSERT INTO artifact_observation(artifact_id, observed_at, change_kind)
                VALUES (2, '2026-10-16T12:01:00.000Z', 'added');
            INSERT INTO assertion(id, subject_kind, subject_ref, predicate, object_kind, object_ref,
                                  source, confidence, verified, active, muted, observed_at)
                VALUES (1, 'tdoc', 'S3-X', 'based_on', 'tdoc', 'S3-P', 'filename', 0.7, 0, 0, 0,
                        '2026-10-16T12:02:00.000Z'),
                       (2, 'tdoc', 'S3-X', 'revision_of', 'tdoc', 'S3-T', 'agenda', 1.0, 1, 1, 0,
                        '2026-10-16T12:03:00.000Z'),
                       (3, 'tdoc', 'S3-T', 'decision', NULL, NULL, 'agenda', 1.0, 1, 1, 0,
                        '2026-10-16T12:04:00.000Z');
            UPDATE assertion SET value = 'agreed' WHERE id = 3;
            INSERT INTO tdoc(tdoc_number, title, first_seen_at, last_seen_at)
                VALUES ('S3-X', 'Other', '2026-10-16T12:02:00.000Z', '2026-10-16T12:02:00.000Z');
            INSERT INTO email(id, message_id, subject, from_addr, agenda_item, ingested_at)
                VALUES (1, 'm@test.invalid', 'Agenda', 'a@example.invalid', '5.1',
                        '2026-10-16T12:05:00.000Z');
            INSERT INTO user_action(id, action, target_kind, target_ref, created_at)
                VALUES (1, 'track', 'tdoc', 'S3-T', '2026-10-16T12:06:00.000Z');
            INSERT INTO sync_state(source_kind, endpoint_id, health)
                VALUES ('ftp', 'endpoint-a', 'ok');
            INSERT INTO remote_entry(endpoint_id, path, name, fetch_state)
                VALUES ('endpoint-a', '/Inbox/', 'a.docx', 'cached');
            INSERT INTO notification_seen(ref) VALUES ('decision-3');
            "#,
        )
        .expect("seed read-only fixture");
    }
    let db = meeting.db();
    let before = snapshot(&db);

    let discovery_items = discovery(&db, &DiscoveryQuery::legacy()).expect("discovery");
    assert!(!discovery_items.is_empty());
    let notification_items =
        notifications(&db, &NotificationQuery::legacy()).expect("notifications");
    assert!(!notification_items.is_empty());
    assert!(!user_actions(&db, &UserActionQuery::legacy())
        .expect("user actions")
        .is_empty());
    assert!(!log(&db, &UserActionQuery::legacy())
        .expect("log")
        .is_empty());
    assert_eq!(
        sync_status(
            &db,
            &SyncStatusQuery::new("endpoint-a", 60, "meeting").with_now(at("2026-10-16T13:00:00Z"))
        )
        .expect("sync status")
        .health,
        "ok"
    );

    let after = snapshot(&db);
    assert_eq!(before, after, "read models must not mutate any table");

    // Errors are typed and a missing database does not panic.
    let missing = MirkoDb::new(meeting.folder().join("missing.sqlite"));
    let error = discovery(&missing, &DiscoveryQuery::legacy()).expect_err("missing db error");
    assert!(matches!(error, CollabError::Db(_)));
}
