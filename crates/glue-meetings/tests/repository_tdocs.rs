//! Offline tests for Mirko repository read models (S6-20).
//!
//! Uses a synthetic v7 `mirko.sqlite` built through the real embedded
//! migrations and local temporary blob stores; no real mail, meeting data or
//! network is used.

mod support;

use glue_meetings::blobs::BlobStore;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::repository::tdocs::{
    find_draft, find_mail, find_tdoc, get_draft, get_mail, get_mail_in_folder, get_mail_record,
    get_mail_thread, get_tdoc, list_mail, list_mail_mentions, list_tdocs, read_mail_body_blob,
    read_mail_raw_blob, search_mail, timeline, MailListQuery, TdocListQuery, TdocReadError,
    DEFAULT_MAIL_LIMIT, MAX_MAIL_LIMIT,
};
use rusqlite::params;
use serde_json::{json, Value};
use support::SyntheticMeetingDb;

const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn write(meeting: &SyntheticMeetingDb, sql: &str) {
    let conn = meeting.connect_writable();
    conn.execute_batch(sql).expect("seed synthetic rows");
}

fn try_get<T>(result: Result<T, TdocReadError>) -> TdocReadError {
    match result {
        Ok(_) => panic!("expected a typed not-found error"),
        Err(error) => error,
    }
}

#[test]
fn list_tdocs_filters_orders_and_shapes_summary_rows() {
    let meeting = SyntheticMeetingDb::empty();
    write(
        &meeting,
        r#"
        INSERT INTO tdoc(
            tdoc_number, agenda_item, topic, title, source, type, for_action,
            release, wi_code, avail, treated, treated_note, decision,
            state_source, first_seen_at, last_seen_at, is_tracked,
            is_provisional, raw_meta
        ) VALUES
            ('S3-269003', NULL, 'Null agenda', 'Tracked null agenda', 'Firma A',
             'CR', 'Approval', 'Rel-20', 'WI-1', 1, 0, 'Check LS', 'agreed',
             'agenda', '2026-10-16T10:00:00.000Z', '2026-10-16T10:05:00.000Z',
             1, 0, NULL),
            ('S3-269001', '5.1', 'Topic', 'Tracked agenda 5.1', 'Firma A', 'CR',
             'Approval', 'Rel-20', 'WI-1', 1, 1, NULL, 'revised', 'agenda',
             '2026-10-16T09:00:00.000Z', '2026-10-16T09:05:00.000Z', 1, 0, NULL),
            ('S3-269010', '5.1', 'Topic', 'Untracked 5.1', 'Firma B', 'TDoc',
             'Decision', 'Rel-19', 'WI-2', 0, NULL, NULL, 'agreed', 'excel',
             '2026-10-16T09:10:00.000Z', '2026-10-16T09:15:00.000Z', 0, 0, NULL),
            ('S3-269011', '5.2', 'Topic', 'Provisional email TDoc', NULL, NULL,
             NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'email',
             '2026-10-16T09:20:00.000Z', '2026-10-16T09:20:00.000Z', 0, 1,
             '{"discovered_by":"email"}'),
            ('S3-269012', '5.1', 'Topic', 'Tracked 5.1 second', 'Firma C', 'CR',
             'Note', 'Rel-20', 'WI-3', 1, 1, NULL, 'noted', 'workbook',
             '2026-10-16T09:30:00.000Z', '2026-10-16T09:35:00.000Z', 1, 1, NULL);

        INSERT INTO blob(hash, size) VALUES
            ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 10),
            ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 20);

        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, blob_hash,
            remote_size, remote_mtime, first_seen_at, last_seen_at,
            source_kind, status, is_ephemeral
        ) VALUES
            (1, 'inbox_document', 'Inbox/a.docx', 'a.docx', 'S3-269001',
             'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
             10, '2026-10-16T08:00:00.000Z', '2026-10-16T08:01:00.000Z',
             '2026-10-16T08:02:00.000Z', 'ftp', 'present', 0),
            (2, 'working_draft', 'Inbox/Drafts/b.docx', 'b.docx',
             'S3-269001',
             'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
             20, '2026-10-16T08:03:00.000Z', '2026-10-16T08:04:00.000Z',
             '2026-10-16T08:05:00.000Z', 'ftp', 'remote', 1),
            (3, 'inbox_document', 'Inbox/c.docx', 'c.docx', 'S3-269010',
             NULL, 30, '2026-10-16T08:06:00.000Z', '2026-10-16T08:07:00.000Z',
             '2026-10-16T08:08:00.000Z', 'ftp', 'present', 0);

        INSERT INTO note(
            id, target_kind, target_ref, body, author, source, created_at,
            updated_at
        ) VALUES
            (1, 'tdoc', 'S3-269001', 'First note', 'ben', 'user',
             '2026-10-16T10:01:00.000Z', '2026-10-16T10:01:00.000Z'),
            (2, 'tdoc', 'S3-269001', 'Second note', 'ben', 'user',
             '2026-10-16T10:02:00.000Z', '2026-10-16T10:02:00.000Z');

        INSERT INTO thread(id, root_message_id, normalized_subject)
            VALUES (1, 'm1@example.test', 'synthetic thread');
        INSERT INTO email(
            id, message_id, thread_id, subject, from_addr, to_addrs,
            date_utc, agenda_item, meeting_id, ingested_at
        ) VALUES
            (1, 'm1@example.test', 1, 'First', 'a@example.test',
             'b@example.test', '2026-10-16T10:00:00.000Z', '5.1', 'SA3#900',
             '2026-10-16T10:10:00.000Z'),
            (2, 'm2@example.test', 1, 'Second', 'a@example.test',
             'b@example.test', '2026-10-16T11:00:00.000Z', '5.1', 'SA3#900',
             '2026-10-16T11:10:00.000Z');
        INSERT INTO email_mention(email_id, tdoc_number, scope, confidence)
            VALUES
                (1, 'S3-269001', 'subject', 0.9),
                (2, 'S3-269001', 'body', 0.5);

        INSERT INTO conflict(id, predicate, subject_ref, assertion_ids, status)
            VALUES
                (1, 'decision', 'S3-269001', '[]', 'open'),
                (2, 'decision', 'S3-269010', '[]', 'open'),
                (3, 'decision', 'S3-269012', '[]', 'resolved');
        "#,
    );

    let conn = meeting.connect_read_only();
    let all = list_tdocs(&conn, &TdocListQuery::default()).expect("list tdocs");
    assert_eq!(
        all.iter()
            .map(|row| row.tdoc_number.as_str())
            .collect::<Vec<_>>(),
        vec![
            "S3-269003",
            "S3-269001",
            "S3-269012",
            "S3-269010",
            "S3-269011"
        ]
    );

    let row = all
        .iter()
        .find(|item| item.tdoc_number == "S3-269003")
        .expect("tracked null-agenda TDoc");
    assert_eq!(row.agenda_item, None);
    assert_eq!(row.avail, Some(true));
    assert_eq!(row.treated, Some(false));
    assert_eq!(row.treated_note.as_deref(), Some("Check LS"));
    assert_eq!(row.first_seen_at, "2026-10-16T10:00:00.000Z");
    assert_eq!(row.last_seen_at, "2026-10-16T10:05:00.000Z");
    assert!(row.is_tracked);
    assert!(!row.is_provisional);
    assert_eq!(row.notes_count, 0);
    assert_eq!(row.artifact_count, 0);
    assert_eq!(row.mention_count, 0);
    assert!(!row.has_conflict);

    let target = all
        .iter()
        .find(|item| item.tdoc_number == "S3-269001")
        .expect("S3-269001 summary");
    assert_eq!(
        serde_json::to_value(target).expect("serialize summary"),
        json!({
            "tdoc_number": "S3-269001",
            "agenda_item": "5.1",
            "topic": "Topic",
            "title": "Tracked agenda 5.1",
            "source": "Firma A",
            "type": "CR",
            "for_action": "Approval",
            "release": "Rel-20",
            "wi_code": "WI-1",
            "avail": true,
            "treated": true,
            "treated_note": null,
            "decision": "revised",
            "state_source": "agenda",
            "first_seen_at": "2026-10-16T09:00:00.000Z",
            "last_seen_at": "2026-10-16T09:05:00.000Z",
            "is_tracked": true,
            "is_provisional": false,
            "notes_count": 2,
            "artifact_count": 2,
            "mention_count": 2,
            "has_conflict": true
        })
    );

    let provisional = all
        .iter()
        .find(|item| item.tdoc_number == "S3-269011")
        .expect("provisional row");
    assert!(provisional.is_provisional);
    assert_eq!(provisional.source, None);
    assert_eq!(provisional.avail, None);

    let untracked_row = all
        .iter()
        .find(|item| item.tdoc_number == "S3-269010")
        .expect("untracked row");
    assert_eq!(untracked_row.avail, Some(false));
    assert_eq!(untracked_row.treated, None);
    assert_eq!(untracked_row.artifact_count, 1);
    assert!(untracked_row.has_conflict);

    let filtered = |query: TdocListQuery| -> Vec<String> {
        list_tdocs(&conn, &query)
            .expect("filtered tdocs")
            .into_iter()
            .map(|item| item.tdoc_number)
            .collect()
    };

    assert_eq!(
        filtered(TdocListQuery {
            agenda: Some("5.1".to_owned()),
            ..TdocListQuery::default()
        }),
        vec!["S3-269001", "S3-269012", "S3-269010"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            tdoc_type: Some("CR".to_owned()),
            ..TdocListQuery::default()
        }),
        vec!["S3-269003", "S3-269001", "S3-269012"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            release: Some("Rel-20".to_owned()),
            ..TdocListQuery::default()
        }),
        vec!["S3-269003", "S3-269001", "S3-269012"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            wi: Some("WI-2".to_owned()),
            ..TdocListQuery::default()
        }),
        vec!["S3-269010"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            source: Some("Firma B".to_owned()),
            ..TdocListQuery::default()
        }),
        vec!["S3-269010"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            state: Some("agreed".to_owned()),
            ..TdocListQuery::default()
        }),
        vec!["S3-269003", "S3-269010"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            tracked: Some(true),
            ..TdocListQuery::default()
        }),
        vec!["S3-269003", "S3-269001", "S3-269012"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            tracked: Some(false),
            ..TdocListQuery::default()
        }),
        vec!["S3-269010", "S3-269011"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            agenda: Some("5.1".to_owned()),
            state: Some("agreed".to_owned()),
            ..TdocListQuery::default()
        }),
        vec!["S3-269010"]
    );
    assert_eq!(
        filtered(TdocListQuery {
            agenda: Some("5.1".to_owned()),
            tracked: Some(true),
            ..TdocListQuery::default()
        }),
        vec!["S3-269001", "S3-269012"]
    );
    assert!(filtered(TdocListQuery {
        source: Some("missing".to_owned()),
        ..TdocListQuery::default()
    })
    .is_empty());

    // Query structs deserialize the legacy API query names deterministically.
    let query: TdocListQuery =
        serde_json::from_value(json!({"type": "CR", "tracked": true})).expect("query serde");
    assert_eq!(query.tdoc_type.as_deref(), Some("CR"));
    assert_eq!(query.tracked, Some(true));
}

#[test]
fn get_tdoc_returns_full_detail_lineage_sources_and_typed_not_found() {
    let meeting = SyntheticMeetingDb::empty();
    write(
        &meeting,
        r#"
        INSERT INTO tdoc(
            tdoc_number, agenda_item, topic, title, source, type, for_action,
            release, wi_code, avail, treated, treated_note, decision,
            state_source, first_seen_at, last_seen_at, is_tracked,
            is_provisional, raw_meta
        ) VALUES
            ('S3-269010', '6.1', 'Target topic', 'Target CR', 'Firma B', 'CR',
             'Approval', 'Rel-20', 'WI-9', 0, NULL, NULL, 'revised', 'agenda',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:05:00.000Z', 1, 0,
             '{"agenda":"6.1","nested":[1,2]}'),
            ('S3-269001', '6.1', 'Source topic', 'Source One', 'Firma A', 'CR',
             NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'agenda',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z', 1, 0,
             'not-json'),
            ('S3-269002', '6.1', 'Source topic', 'Source Two', 'Firma A', 'CR',
             NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'agenda',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z', 1, 0,
             NULL),
            ('S3-269003', '6.1', 'Source topic', 'Muted Source', 'Firma A', 'CR',
             NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'agenda',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z', 1, 0,
             NULL),
            ('S3-269004', '6.1', 'Source topic', 'Inactive Source', 'Firma A',
             'CR', NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'agenda',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z', 1, 0,
             NULL),
            ('S3-269005', '6.1', 'Source topic', NULL, 'Firma A', 'CR', NULL,
             NULL, NULL, NULL, NULL, NULL, 'agreed', 'agenda',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z', 1, 0,
             NULL),
            ('S3-269006', '6.1', 'Source topic', 'Based On Source', 'Firma A',
             'CR', NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'agenda',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z', 1, 0,
             NULL),
            ('S3-269020', '6.2', 'Other topic', 'Only Revision Incoming',
             'Firma C', 'CR', NULL, NULL, NULL, NULL, NULL, NULL, 'noted',
             'agenda', '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z',
             0, 0, 'null'),
            ('S3-269030', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
             NULL, NULL, NULL, NULL, 'email', '2026-10-16T12:00:00.000Z',
             '2026-10-16T12:00:00.000Z', 0, 1, '{"discovered_by":"email"}');

        INSERT INTO blob(hash, size) VALUES
            ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 10),
            ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 20);

        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, blob_hash,
            remote_size, remote_mtime, first_seen_at, last_seen_at,
            source_kind, status, is_ephemeral
        ) VALUES
            (10, 'working_draft', 'Inbox/z.docx', 'z.docx', 'S3-269010',
             'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
             20, '2026-10-16T08:03:00.000Z', '2026-10-16T08:04:00.000Z',
             '2026-10-16T08:05:00.000Z', 'ftp', 'remote', 1),
            (11, 'inbox_document', 'Inbox/a.docx', 'a.docx', 'S3-269010',
             'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
             10, '2026-10-16T08:00:00.000Z', '2026-10-16T08:01:00.000Z',
             '2026-10-16T08:02:00.000Z', 'ftp', 'present', 0);

        INSERT INTO note(
            id, target_kind, target_ref, body, author, source, created_at,
            updated_at
        ) VALUES
            (20, 'tdoc', 'S3-269010', 'Later first id', 'ben', 'user',
             '2026-10-16T12:05:00.000Z', '2026-10-16T12:05:00.000Z'),
            (21, 'tdoc', 'S3-269010', 'Earlier', 'ana', 'html',
             '2026-10-16T12:04:00.000Z', '2026-10-16T12:04:00.000Z'),
            (22, 'tdoc', 'S3-269010', 'Later second id', NULL, 'user',
             '2026-10-16T12:05:00.000Z', '2026-10-16T12:05:00.000Z'),
            (23, 'tdoc', 'S3-269001', 'Other TDoc note', 'ben', 'user',
             '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z');

        INSERT INTO node_status(target_kind, target_ref, status, updated_at)
            VALUES ('tdoc', 'S3-269010', 'Clarify', '2026-10-16T12:06:00.000Z');
        INSERT INTO hidden_node(target_kind, target_ref, hidden_at)
            VALUES ('tdoc', 'S3-269010', '2026-10-16T12:07:00.000Z');

        INSERT INTO thread(id, root_message_id, normalized_subject)
            VALUES (1, 'm1@example.test', 'target thread');
        INSERT INTO email(
            id, message_id, thread_id, subject, from_addr, to_addrs, cc_addrs,
            date_utc, agenda_item, meeting_id, ingested_at, inference
        ) VALUES
            (1, 'm1@example.test', 1, 'Earlier', 'a@example.test',
             'b@example.test', NULL, '2026-10-16T09:00:00.000Z', '6.1',
             'SA3#900', '2026-10-16T12:00:00.000Z', '{"n":1}'),
            (2, 'm2@example.test', 1, 'Later', 'c@example.test',
             'd@example.test', 'e@example.test', '2026-10-16T10:00:00.000Z',
             '6.1', 'SA3#900', '2026-10-16T12:01:00.000Z', 'not-json'),
            (3, 'm3@example.test', 1, 'No date', 'f@example.test', NULL, NULL,
             NULL, NULL, 'SA3#900', '2026-10-16T11:00:00.000Z', NULL),
            (4, 'm4@example.test', 1, 'Unrelated', 'g@example.test', NULL, NULL,
             '2026-10-16T12:00:00.000Z', NULL, 'SA3#900',
             '2026-10-16T12:02:00.000Z', NULL);
        INSERT INTO email_mention(email_id, tdoc_number, scope, confidence)
            VALUES
                (1, 'S3-269010', 'subject', 0.9),
                (2, 'S3-269010', 'body', 0.5),
                (3, 'S3-269010', 'subject', 0.9),
                (4, 'S3-269001', 'subject', 0.9);

        INSERT INTO assertion(
            id, subject_kind, subject_ref, predicate, object_kind, object_ref,
            value, source, source_ref, confidence, verified, active, muted,
            superseded_by, observed_at, detail
        ) VALUES
            (1, 'tdoc', 'S3-269001', 'revision_of', 'tdoc', 'S3-269010', NULL,
             'agenda', 'agenda.htm', 1.0, 1, 1, 0, NULL,
             '2026-10-16T08:10:00.000Z', 'baseline'),
            (2, 'tdoc', 'S3-269002', 'merged_into', 'tdoc', 'S3-269010', NULL,
             'agenda', 'agenda.htm', 1.0, 1, 1, 0, NULL,
             '2026-10-16T08:11:00.000Z', 'contribution'),
            (3, 'tdoc', 'S3-269003', 'merged_into', 'tdoc', 'S3-269010', NULL,
             'agenda', 'agenda.htm', 1.0, 1, 1, 1, NULL,
             '2026-10-16T08:12:00.000Z', 'muted'),
            (4, 'tdoc', 'S3-269004', 'merged_into', 'tdoc', 'S3-269010', NULL,
             'agenda', 'agenda.htm', 1.0, 1, 0, 0, NULL,
             '2026-10-16T08:13:00.000Z', 'inactive'),
            (5, 'tdoc', 'S3-269005', 'merged_into', 'tdoc', 'S3-269010', NULL,
             'user', 'manual', 0.5, 0, 1, 0, NULL,
             '2026-10-16T08:14:00.000Z', 'missing title'),
            (6, 'tdoc', 'S3-269006', 'based_on', 'tdoc', 'S3-269010', NULL,
             'user', 'manual', 0.5, 0, 1, 0, NULL,
             '2026-10-16T08:15:00.000Z', 'based'),
            (7, 'tdoc', 'S3-269010', 'decision', NULL, NULL, 'revised',
             'html', 'agenda.htm', 1.0, 1, 1, 0, NULL,
             '2026-10-16T08:00:30.000Z', '{"reason":"agenda"}'),
            (8, 'tdoc', 'S3-269010', 'revision_of', 'tdoc', 'S3-269001', NULL,
             'agenda', 'agenda.htm', 0.9, 0, 1, 0, 7,
             '2026-10-16T08:01:00.000Z', 'not-json'),
            (9, 'tdoc', 'S3-269010', 'other_meta', NULL, NULL, 'value',
             'user', 'manual', 0.5, 0, 1, 0, NULL,
             '2026-10-16T08:02:00.000Z', NULL),
            (10, 'tdoc', 'S3-269001', 'revision_of', 'tdoc', 'S3-269020', NULL,
             'agenda', 'agenda.htm', 1.0, 1, 1, 0, NULL,
             '2026-10-16T08:03:00.000Z', NULL),
            (11, 'tdoc', 'S3-269001', 'revision_of', 'tdoc', 'S3-269020', NULL,
             'agenda', 'agenda.htm', 1.0, 1, 1, 0, NULL,
             '2026-10-16T08:04:00.000Z', NULL);
        "#,
    );

    let conn = meeting.connect_read_only();
    let detail = get_tdoc(&conn, "S3-269010").expect("target detail");
    assert_eq!(detail.summary.tdoc_number, "S3-269010");
    assert_eq!(detail.summary.avail, Some(false));
    assert_eq!(detail.summary.treated, None);
    assert_eq!(detail.summary.decision.as_deref(), Some("revised"));
    assert_eq!(
        detail.raw_meta,
        Some(json!({"agenda": "6.1", "nested": [1, 2]}))
    );
    assert_eq!(detail.node_status.as_deref(), Some("Clarify"));
    assert!(detail.is_hidden);

    assert_eq!(
        detail
            .artifacts
            .iter()
            .map(|artifact| artifact.logical_path.as_str())
            .collect::<Vec<_>>(),
        vec!["Inbox/a.docx", "Inbox/z.docx"]
    );
    assert_eq!(detail.artifacts[0].id, 11);
    assert!(!detail.artifacts[0].is_ephemeral);
    assert_eq!(detail.artifacts[0].blob_hash.as_deref(), Some(HASH_A));
    assert_eq!(detail.artifacts[0].remote_size, Some(10));
    assert_eq!(detail.artifacts[1].id, 10);
    assert!(detail.artifacts[1].is_ephemeral);
    assert_eq!(detail.artifacts[1].status, "remote");

    assert_eq!(
        detail.notes.iter().map(|note| note.id).collect::<Vec<_>>(),
        vec![21, 20, 22]
    );
    assert_eq!(detail.notes[0].author.as_deref(), Some("ana"));
    assert_eq!(detail.notes[1].body, "Later first id");

    assert_eq!(
        detail.emails.iter().map(|mail| mail.id).collect::<Vec<_>>(),
        vec![2, 1, 3]
    );
    assert_eq!(
        detail.emails[0].inference,
        Some(Value::String("not-json".to_owned()))
    );
    assert_eq!(detail.emails[1].inference, Some(json!({"n": 1})));
    assert_eq!(detail.emails[2].inference, None);
    assert_eq!(
        detail.emails[1].from_addr.as_deref(),
        Some("a@example.test")
    );

    assert_eq!(
        detail
            .assertions
            .iter()
            .map(|assertion| assertion.id)
            .collect::<Vec<_>>(),
        vec![7, 8, 9]
    );
    assert_eq!(detail.assertions[0].predicate, "decision");
    assert_eq!(detail.assertions[0].value.as_deref(), Some("revised"));
    assert_eq!(
        detail.assertions[0].detail,
        Some(json!({"reason": "agenda"}))
    );
    assert_eq!(
        detail.assertions[1].detail,
        Some(Value::String("not-json".to_owned()))
    );
    assert_eq!(detail.assertions[1].superseded_by, Some(7));
    assert_eq!(detail.assertions[2].detail, None);

    assert_eq!(
        detail.merged_from,
        vec![
            glue_meetings::repository::tdocs::MergeSource {
                tdoc_number: "S3-269001".to_owned(),
                title: Some("Source One".to_owned()),
            },
            glue_meetings::repository::tdocs::MergeSource {
                tdoc_number: "S3-269002".to_owned(),
                title: Some("Source Two".to_owned()),
            },
            glue_meetings::repository::tdocs::MergeSource {
                tdoc_number: "S3-269005".to_owned(),
                title: None,
            },
        ]
    );

    // Incoming revision_of alone does not switch on merged_from.
    let revision_only = get_tdoc(&conn, "S3-269020").expect("revision-only detail");
    assert!(revision_only.merged_from.is_empty());
    assert_eq!(revision_only.raw_meta, None);

    // Provisional email TDocs are readable and retain their discovered meta.
    let provisional = get_tdoc(&conn, "S3-269030").expect("provisional detail");
    assert!(provisional.summary.is_provisional);
    assert_eq!(provisional.summary.state_source.as_deref(), Some("email"));
    assert_eq!(
        provisional.raw_meta,
        Some(json!({"discovered_by": "email"}))
    );
    assert!(!provisional.is_hidden);
    assert_eq!(provisional.node_status, None);

    let raw_meta_raw = get_tdoc(&conn, "S3-269001").expect("raw meta string");
    assert_eq!(
        raw_meta_raw.raw_meta,
        Some(Value::String("not-json".to_owned()))
    );

    assert!(find_tdoc(&conn, "S3-999999")
        .expect("find missing tdoc")
        .is_none());
    assert!(matches!(
        try_get(get_tdoc(&conn, "S3-999999")),
        TdocReadError::NotFound { kind: "tdoc", .. }
    ));
}

#[test]
fn get_draft_returns_joined_detail_status_hidden_and_notes() {
    let meeting = SyntheticMeetingDb::empty();
    write(
        &meeting,
        r#"
        INSERT INTO tdoc(
            tdoc_number, agenda_item, topic, title, first_seen_at,
            last_seen_at
        ) VALUES
            ('S3-269010', '5.3.1.3', 'Topic', 'Original CR',
             '2026-10-16T10:00:00.000Z', '2026-10-16T10:00:00.000Z');
        INSERT INTO blob(hash, size) VALUES
            ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 12);
        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, blob_hash,
            remote_size, remote_mtime, first_seen_at, last_seen_at,
            source_kind, status, is_ephemeral
        ) VALUES
            (1, 'working_draft', 'Inbox/Drafts/draft.docx', 'draft.docx',
             'S3-269010',
             'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
             12, '2026-10-16T09:55:00.000Z', '2026-10-16T10:00:00.000Z',
             '2026-10-16T10:01:00.000Z', 'ftp', 'remote', 1),
            (2, 'working_draft', 'Inbox/Drafts/empty-name.docx', '',
             'S3-269010', NULL, 0, NULL, '2026-10-16T10:02:00.000Z',
             '2026-10-16T10:02:00.000Z', 'ftp', 'present', 1),
            (3, 'inbox_document', 'Inbox/inbox.docx', 'inbox.docx',
             'S3-269010', NULL, 5, NULL, '2026-10-16T10:03:00.000Z',
             '2026-10-16T10:03:00.000Z', 'ftp', 'present', 0),
            (4, 'working_draft', 'Inbox/Drafts/unattached.docx',
             'unattached.docx', NULL, NULL, 5, NULL,
             '2026-10-16T10:04:00.000Z', '2026-10-16T10:04:00.000Z', 'ftp',
             'present', 1);
        INSERT INTO node_status(target_kind, target_ref, status, updated_at)
            VALUES ('draft', '1', 'Object', '2026-10-16T10:10:00.000Z');
        INSERT INTO hidden_node(target_kind, target_ref, hidden_at)
            VALUES ('draft', '1', '2026-10-16T10:11:00.000Z');
        INSERT INTO note(
            id, target_kind, target_ref, body, author, source, created_at,
            updated_at
        ) VALUES
            (2, 'draft', '1', 'Second draft note', 'ben', 'user',
             '2026-10-16T10:20:00.000Z', '2026-10-16T10:20:00.000Z'),
            (1, 'draft', '1', 'First draft note', 'ana', 'user',
             '2026-10-16T10:15:00.000Z', '2026-10-16T10:16:00.000Z'),
            (3, 'draft', '2', 'Other draft note', NULL, 'user',
             '2026-10-16T10:17:00.000Z', '2026-10-16T10:17:00.000Z');
        "#,
    );

    let conn = meeting.connect_read_only();
    let draft = get_draft(&conn, 1).expect("draft detail");
    assert_eq!(
        serde_json::to_value(&draft).expect("serialize draft"),
        json!({
            "id": 1,
            "kind": "working_draft",
            "logical_path": "Inbox/Drafts/draft.docx",
            "filename": "draft.docx",
            "status": "remote",
            "is_ephemeral": true,
            "blob_hash": HASH_A,
            "remote_size": 12,
            "remote_mtime": "2026-10-16T09:55:00.000Z",
            "first_seen_at": "2026-10-16T10:00:00.000Z",
            "last_seen_at": "2026-10-16T10:01:00.000Z",
            "tdoc_number": "S3-269010",
            "title": "draft.docx",
            "parent_title": "Original CR",
            "agenda_item": "5.3.1.3",
            "node_status": "Object",
            "is_hidden": true,
            "notes": [
                {
                    "id": 1,
                    "target_kind": "draft",
                    "target_ref": "1",
                    "body": "First draft note",
                    "author": "ana",
                    "source": "user",
                    "created_at": "2026-10-16T10:15:00.000Z",
                    "updated_at": "2026-10-16T10:16:00.000Z"
                },
                {
                    "id": 2,
                    "target_kind": "draft",
                    "target_ref": "1",
                    "body": "Second draft note",
                    "author": "ben",
                    "source": "user",
                    "created_at": "2026-10-16T10:20:00.000Z",
                    "updated_at": "2026-10-16T10:20:00.000Z"
                }
            ]
        })
    );

    let fallback_title = get_draft(&conn, 2).expect("empty filename draft");
    assert_eq!(fallback_title.title, "Inbox/Drafts/empty-name.docx");
    assert_eq!(fallback_title.node_status, None);
    assert!(!fallback_title.is_hidden);
    assert_eq!(fallback_title.notes.len(), 1);
    assert_eq!(fallback_title.notes[0].body, "Other draft note");

    assert!(find_draft(&conn, 3).expect("non-draft find").is_none());
    assert!(find_draft(&conn, 4)
        .expect("unattached draft find")
        .is_none());
    assert!(matches!(
        try_get(get_draft(&conn, 3)),
        TdocReadError::NotFound { kind: "draft", .. }
    ));
    assert!(matches!(
        try_get(get_draft(&conn, 4)),
        TdocReadError::NotFound { kind: "draft", .. }
    ));
    assert!(matches!(
        try_get(get_draft(&conn, 999)),
        TdocReadError::NotFound { kind: "draft", .. }
    ));
}

#[test]
fn timeline_aggregates_sorts_and_sequences_legacy_events() {
    let meeting = SyntheticMeetingDb::empty();
    write(
        &meeting,
        r#"
        INSERT INTO tdoc(
            tdoc_number, first_seen_at, decision, state_source
        ) VALUES
            ('S3-269010', '2026-10-16T08:00:00.000Z', 'revised', 'agenda');

        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, status,
            is_ephemeral, first_seen_at, last_seen_at, source_kind
        ) VALUES
            (1, 'agenda_html', 'Inbox/agenda.htm', '', 'S3-269010',
             'present', 0, '2026-10-16T08:30:00.000Z',
             '2026-10-16T08:30:00.000Z', 'ftp'),
            (2, 'working_draft', 'Inbox/Drafts/draft.docx', 'draft.docx',
             'S3-269010', 'remote', 1, '2026-10-16T08:40:00.000Z',
             '2026-10-16T08:40:00.000Z', 'ftp');

        INSERT INTO artifact_observation(
            id, artifact_id, observed_at, change_kind
        ) VALUES
            (1, 2, '2026-10-16T09:30:00.000Z', 'changed'),
            (2, 2, '2026-10-16T09:00:00.000Z', 'created'),
            (3, 2, '2026-10-16T09:00:00.000Z', 'metadata_changed');

        INSERT INTO thread(id, root_message_id, normalized_subject)
            VALUES (1, 'm1@example.test', 'timeline thread');
        INSERT INTO email(
            id, message_id, thread_id, subject, from_addr, date_utc,
            ingested_at
        ) VALUES
            (10, 'm10@example.test', 1, 'Subject one', 'Alice <a@example.test>',
             '2026-10-16T09:10:00.000Z', '2026-10-16T12:00:00.000Z'),
            (11, 'm11@example.test', 1, NULL, NULL, NULL,
             '2026-10-16T09:05:00.000Z');
        INSERT INTO email_mention(email_id, tdoc_number, scope, confidence)
            VALUES
                (10, 'S3-269010', 'subject', 1.0),
                (11, 'S3-269010', 'body', 0.5);

        INSERT INTO note(
            id, target_kind, target_ref, body, author, source, created_at,
            updated_at
        ) VALUES
            (1, 'tdoc', 'S3-269010', 'early note', 'ben', 'user',
             '2026-10-16T09:40:00.000Z', '2026-10-16T09:40:00.000Z'),
            (2, 'tdoc', 'S3-269010', 'before edge', 'ana', 'html',
             '2026-10-16T08:50:00.000Z', '2026-10-16T08:50:00.000Z');

        INSERT INTO assertion(
            id, subject_kind, subject_ref, predicate, object_kind, object_ref,
            value, source, confidence, verified, active, muted, observed_at,
            detail
        ) VALUES
            (1, 'tdoc', 'S3-269010', 'decision', NULL, NULL, 'revised',
             'html', 1.0, 1, 1, 0, '2026-10-16T08:00:00.000Z', NULL),
            (2, 'tdoc', 'S3-269010', 'revision_of', 'tdoc', 'S3-269001',
             NULL, 'agenda', 1.0, 0, 1, 0,
             '2026-10-16T09:20:00.000Z', 'baseline'),
            (3, 'tdoc', 'S3-269010', 'merged_into', 'tdoc', 'S3-269002',
             NULL, 'user', 0.5, 1, 0, 1,
             '2026-10-16T09:25:00.000Z', 'inactive muted'),
            (4, 'tdoc', 'S3-269010', 'based_on', 'tdoc', NULL, NULL,
             'user', 0.5, 1, 1, 0, '2026-10-16T09:26:00.000Z', NULL),
            (5, 'tdoc', 'S3-269010', 'other_meta', NULL, NULL, 'value',
             'user', 0.5, 0, 1, 0, '2026-10-16T09:27:00.000Z', NULL),
            (6, 'tdoc', 'S3-269001', 'decision', NULL, NULL, 'agreed',
             'html', 1.0, 1, 1, 0, '2026-10-16T09:28:00.000Z', NULL);
        "#,
    );

    let conn = meeting.connect_read_only();
    let events = timeline(&conn, "S3-269010").expect("timeline");
    assert_eq!(
        events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (0..events.len()).collect::<Vec<_>>()
    );
    assert_eq!(
        events
            .iter()
            .map(|event| (event.kind.as_str(), event.title.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("discovered", Some("S3-269010 first seen")),
            ("state", Some("revised")),
            ("artifact", Some("Inbox/agenda.htm")),
            ("note", Some("Note")),
            ("artifact", Some("draft.docx")),
            ("artifact", Some("draft.docx")),
            ("email", None),
            ("email", Some("Subject one")),
            ("lineage", Some("revision_of S3-269001")),
            ("lineage", Some("merged_into S3-269002")),
            ("lineage", Some("based_on None")),
            ("artifact", Some("draft.docx")),
            ("note", Some("Note")),
        ]
    );

    assert_eq!(
        events[0].occurred_at.as_deref(),
        Some("2026-10-16T08:00:00.000Z")
    );
    assert_eq!(events[0].source.as_deref(), Some("agenda"));
    assert_eq!(events[0].detail, None);
    assert!(!events[0].ephemeral);

    assert_eq!(
        events[1].detail.as_deref(),
        Some("source=html verified=True active=True")
    );
    assert_eq!(
        events[1].occurred_at.as_deref(),
        Some("2026-10-16T08:00:00.000Z")
    );

    // Artifact without observations uses first_seen_at and status.
    assert_eq!(
        events[2].occurred_at.as_deref(),
        Some("2026-10-16T08:30:00.000Z")
    );
    assert_eq!(events[2].detail.as_deref(), Some("present"));
    assert_eq!(events[2].source.as_deref(), Some("agenda_html"));
    assert_eq!(events[2].artifact_id, Some(1));
    assert!(!events[2].ephemeral);

    assert_eq!(
        events[3].occurred_at.as_deref(),
        Some("2026-10-16T08:50:00.000Z")
    );
    assert_eq!(events[3].detail.as_deref(), Some("before edge"));
    assert_eq!(events[3].source.as_deref(), Some("html"));

    // Same observation timestamp keeps ORDER BY observed_at, id order.
    assert_eq!(events[4].detail.as_deref(), Some("created"));
    assert_eq!(events[5].detail.as_deref(), Some("metadata_changed"));
    assert_eq!(events[4].artifact_id, Some(2));
    assert!(events[4].ephemeral);
    assert!(events[5].ephemeral);

    assert_eq!(
        events[6].occurred_at.as_deref(),
        Some("2026-10-16T09:05:00.000Z")
    );
    assert_eq!(events[6].email_id, Some(11));
    assert_eq!(
        events[6].detail.as_deref(),
        Some("None (scope=body, confidence=0.5)")
    );
    assert_eq!(
        events[7].occurred_at.as_deref(),
        Some("2026-10-16T09:10:00.000Z")
    );
    assert_eq!(events[7].email_id, Some(10));
    assert_eq!(
        events[7].detail.as_deref(),
        Some("Alice <a@example.test> (scope=subject, confidence=1.0)")
    );

    assert_eq!(
        events[8].detail.as_deref(),
        Some("source=agenda verified=False active=True")
    );
    assert_eq!(
        events[9].detail.as_deref(),
        Some("source=user verified=True active=False")
    );
    assert_eq!(
        events[10].occurred_at.as_deref(),
        Some("2026-10-16T09:26:00.000Z")
    );
    assert_eq!(events[11].detail.as_deref(), Some("changed"));
    assert_eq!(
        events[12].occurred_at.as_deref(),
        Some("2026-10-16T09:40:00.000Z")
    );
    assert_eq!(events[12].detail.as_deref(), Some("early note"));

    assert!(matches!(
        try_get(timeline(&conn, "S3-999999")),
        TdocReadError::NotFound { kind: "tdoc", .. }
    ));
}

#[test]
fn list_mail_filters_orders_limits_and_get_mail_reads_portable_blobs() {
    let meeting = SyntheticMeetingDb::empty();
    let blobs = BlobStore::new(meeting.folder().join("cache/blobs"));
    let body1 = b"Please review.\n".to_vec();
    let raw1 = b"From: a@example.test\r\nSubject: First QUIC CR\r\n\r\nPlease review.\r\n".to_vec();
    let body2 = b"No QUIC token here.\n".to_vec();
    let invalid_body = vec![0xff, 0xfe, 0xfd];
    let body1_info = blobs.add_bytes(&body1).expect("store body1");
    let raw1_info = blobs.add_bytes(&raw1).expect("store raw1");
    let body2_info = blobs.add_bytes(&body2).expect("store body2");
    let invalid_info = blobs.add_bytes(&invalid_body).expect("store invalid body");

    {
        let conn = meeting.connect_writable();
        for (info, size) in [
            (&body1_info, body1.len() as i64),
            (&raw1_info, raw1.len() as i64),
            (&body2_info, body2.len() as i64),
            (&invalid_info, invalid_body.len() as i64),
        ] {
            conn.execute(
                "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
                params![info.hash.as_str(), size],
            )
            .expect("insert blob metadata");
        }
        conn.execute_batch(
            r#"
            INSERT INTO tdoc(
                tdoc_number, title, first_seen_at, last_seen_at
            ) VALUES
                ('S3-269001', 'Mail target one',
                 '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z'),
                ('S3-269002', 'Mail target two',
                 '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z');
            INSERT INTO thread(id, root_message_id, normalized_subject)
                VALUES
                    (1, 'm1@example.test', 'thread one'),
                    (2, 'm3@example.test', 'thread two');
            "#,
        )
        .expect("seed threads");
        struct SeedMail<'a> {
            id: i64,
            message_id: &'a str,
            thread_id: i64,
            subject: &'a str,
            from_addr: &'a str,
            to_addrs: &'a str,
            cc_addrs: &'a str,
            date_utc: Option<&'a str>,
            agenda_item: Option<&'a str>,
            meeting_id: &'a str,
            body_hash: Option<&'a str>,
            raw_hash: Option<&'a str>,
            ingested_at: &'a str,
            inference: Option<&'a str>,
        }
        let emails = [
            SeedMail {
                id: 1,
                message_id: "m1@example.test",
                thread_id: 1,
                subject: "First QUIC CR",
                from_addr: "a@example.test",
                to_addrs: "b@example.test",
                cc_addrs: "c@example.test",
                date_utc: Some("2026-10-12T09:00:00.000000Z"),
                agenda_item: Some("5.3.1.3"),
                meeting_id: "SA3#900",
                body_hash: Some(body1_info.hash.as_str()),
                raw_hash: Some(raw1_info.hash.as_str()),
                ingested_at: "2026-10-16T12:00:00.000Z",
                inference: Some(
                    r#"{"meeting_id":"SA3#900","agenda_items":["5.3.1.3"],"tdocs":["S3-269001"],"meeting_tags":["SA3#900"]}"#,
                ),
            },
            SeedMail {
                id: 2,
                message_id: "m2@example.test",
                thread_id: 1,
                subject: "Second mail",
                from_addr: "d@example.test",
                to_addrs: "e@example.test",
                cc_addrs: "",
                date_utc: Some("2026-10-12T10:00:00.000000Z"),
                agenda_item: Some("6.1"),
                meeting_id: "SA3#900",
                body_hash: Some(body2_info.hash.as_str()),
                raw_hash: None,
                ingested_at: "2026-10-16T12:01:00.000Z",
                inference: Some(r#"{"meeting_id":"SA3#900"}"#),
            },
            SeedMail {
                id: 3,
                message_id: "m3@example.test",
                thread_id: 2,
                subject: "Third mail",
                from_addr: "f@example.test",
                to_addrs: "g@example.test",
                cc_addrs: "",
                date_utc: Some("2026-10-12T10:00:00.000000Z"),
                agenda_item: Some("6.1"),
                meeting_id: "SA3#900",
                body_hash: Some(body2_info.hash.as_str()),
                raw_hash: None,
                ingested_at: "2026-10-16T12:02:00.000Z",
                inference: Some("null"),
            },
            SeedMail {
                id: 4,
                message_id: "m4@example.test",
                thread_id: 2,
                subject: "No date invalid UTF8",
                from_addr: "h@example.test",
                to_addrs: "i@example.test",
                cc_addrs: "",
                date_utc: None,
                agenda_item: None,
                meeting_id: "SA3#900",
                body_hash: Some(invalid_info.hash.as_str()),
                raw_hash: None,
                ingested_at: "2026-10-16T13:00:00.000Z",
                inference: Some("not-json"),
            },
            SeedMail {
                id: 5,
                message_id: "m5@example.test",
                thread_id: 2,
                subject: "Latest",
                from_addr: "j@example.test",
                to_addrs: "k@example.test",
                cc_addrs: "",
                date_utc: Some("2026-10-12T11:00:00.000000Z"),
                agenda_item: Some("5.3.1.3"),
                meeting_id: "SA3#900",
                body_hash: None,
                raw_hash: None,
                ingested_at: "2026-10-16T13:05:00.000Z",
                inference: Some(r#"{"meeting_id":"SA3#900"}"#),
            },
        ];
        for email in emails {
            conn.execute(
                "INSERT INTO email(\
                    id, message_id, thread_id, subject, from_addr, to_addrs, \
                    cc_addrs, date_utc, agenda_item, meeting_id, body_blob_hash, \
                    raw_blob_hash, ingested_at, inference\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    email.id,
                    email.message_id,
                    email.thread_id,
                    email.subject,
                    email.from_addr,
                    email.to_addrs,
                    email.cc_addrs,
                    email.date_utc,
                    email.agenda_item,
                    email.meeting_id,
                    email.body_hash,
                    email.raw_hash,
                    email.ingested_at,
                    email.inference
                ],
            )
            .expect("insert email");
        }
        conn.execute_batch(
            r#"
            INSERT INTO email_mention(email_id, tdoc_number, scope, confidence)
                VALUES
                    (1, 'S3-269001', 'subject', 0.9),
                    (1, 'S3-269002', 'body', 0.5),
                    (2, 'S3-269001', 'subject', 0.9),
                    (3, 'S3-269002', 'body', 0.5),
                    (4, 'S3-269001', 'body', 0.5);
            "#,
        )
        .expect("seed mentions");
    }

    let conn = meeting.connect_read_only();
    assert_eq!(DEFAULT_MAIL_LIMIT, 100);
    assert_eq!(MAX_MAIL_LIMIT, 1000);

    let default_list = list_mail(&conn, &MailListQuery::default()).expect("default mail list");
    assert_eq!(
        default_list.iter().map(|mail| mail.id).collect::<Vec<_>>(),
        vec![5, 3, 2, 1, 4]
    );
    let first = default_list
        .iter()
        .find(|mail| mail.id == 1)
        .expect("mail 1 summary");
    assert_eq!(
        serde_json::to_value(first).expect("serialize mail summary"),
        json!({
            "id": 1,
            "message_id": "m1@example.test",
            "thread_id": 1,
            "subject": "First QUIC CR",
            "from_addr": "a@example.test",
            "to_addrs": "b@example.test",
            "cc_addrs": "c@example.test",
            "date_utc": "2026-10-12T09:00:00.000000Z",
            "agenda_item": "5.3.1.3",
            "meeting_id": "SA3#900",
            "ingested_at": "2026-10-16T12:00:00.000Z",
            "inference": {
                "meeting_id": "SA3#900",
                "agenda_items": ["5.3.1.3"],
                "tdocs": ["S3-269001"],
                "meeting_tags": ["SA3#900"]
            }
        })
    );

    let ids = |query: MailListQuery| -> Vec<i64> {
        list_mail(&conn, &query)
            .expect("filtered mail list")
            .into_iter()
            .map(|mail| mail.id)
            .collect()
    };
    assert_eq!(
        ids(MailListQuery {
            tdoc: Some("S3-269001".to_owned()),
            ..MailListQuery::default()
        }),
        vec![2, 1, 4]
    );
    assert_eq!(
        ids(MailListQuery {
            agenda: Some("6.1".to_owned()),
            ..MailListQuery::default()
        }),
        vec![3, 2]
    );
    assert_eq!(
        ids(MailListQuery {
            tdoc: Some("S3-269001".to_owned()),
            agenda: Some("5.3.1.3".to_owned()),
            ..MailListQuery::default()
        }),
        vec![1]
    );
    assert_eq!(
        ids(MailListQuery {
            limit: 2,
            ..MailListQuery::default()
        }),
        vec![5, 3]
    );
    assert!(ids(MailListQuery {
        limit: 0,
        ..MailListQuery::default()
    })
    .is_empty());
    assert!(ids(MailListQuery {
        tdoc: Some("S3-999999".to_owned()),
        ..MailListQuery::default()
    })
    .is_empty());
    assert!(ids(MailListQuery {
        agenda: Some("missing".to_owned()),
        ..MailListQuery::default()
    })
    .is_empty());

    let detail = get_mail(&conn, 1, Some(&blobs)).expect("mail detail");
    assert_eq!(detail.body, "Please review.\n");
    assert_eq!(
        serde_json::to_value(&detail).expect("serialize mail detail"),
        json!({
            "id": 1,
            "message_id": "m1@example.test",
            "thread_id": 1,
            "subject": "First QUIC CR",
            "from_addr": "a@example.test",
            "to_addrs": "b@example.test",
            "cc_addrs": "c@example.test",
            "date_utc": "2026-10-12T09:00:00.000000Z",
            "agenda_item": "5.3.1.3",
            "meeting_id": "SA3#900",
            "ingested_at": "2026-10-16T12:00:00.000Z",
            "inference": {
                "meeting_id": "SA3#900",
                "agenda_items": ["5.3.1.3"],
                "tdocs": ["S3-269001"],
                "meeting_tags": ["SA3#900"]
            },
            "body": "Please review.\n"
        })
    );

    // Detail without a blob store keeps the body empty but still returns summary.
    let no_blobs = get_mail(&conn, 1, None).expect("mail detail without blobs");
    assert_eq!(no_blobs.body, "");
    assert_eq!(no_blobs.summary.message_id, "m1@example.test");

    let record = get_mail_record(&conn, 1)
        .expect("mail record")
        .expect("mail record exists");
    assert_eq!(
        record.body_blob_hash.as_deref(),
        Some(body1_info.hash.as_str())
    );
    assert_eq!(
        record.raw_blob_hash.as_deref(),
        Some(raw1_info.hash.as_str())
    );
    assert_eq!(record.body_text(&blobs), "Please review.\n");
    assert_eq!(
        record.read_raw(&blobs).expect("read raw mail"),
        Some(raw1.clone())
    );
    assert_eq!(
        record.clone().into_detail(Some(&blobs)).body,
        "Please review.\n"
    );
    assert_eq!(record.into_detail(None).body, "");

    // Missing hashes and invalid UTF-8 decode softly to an empty body.
    let invalid = get_mail(&conn, 4, Some(&blobs)).expect("invalid UTF-8 mail");
    assert_eq!(invalid.body, "");
    assert_eq!(
        invalid.summary.inference,
        Some(Value::String("not-json".to_owned()))
    );
    let no_body = get_mail(&conn, 5, Some(&blobs)).expect("mail without body");
    assert_eq!(no_body.body, "");
    let null_inference = get_mail(&conn, 3, Some(&blobs)).expect("null inference mail");
    assert_eq!(null_inference.summary.inference, None);
    let missing_blob = read_mail_body_blob(&blobs, Some(HASH_C));
    assert_eq!(missing_blob, "");
    assert!(read_mail_body_blob(&blobs, None).is_empty());
    assert_eq!(
        read_mail_raw_blob(&blobs, None).expect("no raw digest"),
        None
    );

    assert!(find_mail(&conn, 999, Some(&blobs))
        .expect("find missing mail")
        .is_none());
    assert!(get_mail_record(&conn, 999)
        .expect("record missing mail")
        .is_none());
    assert!(matches!(
        try_get(get_mail(&conn, 999, Some(&blobs))),
        TdocReadError::NotFound { kind: "mail", .. }
    ));

    let mentions = list_mail_mentions(&conn, 1).expect("mail mentions");
    assert_eq!(
        mentions,
        vec![
            glue_meetings::repository::tdocs::MailMention {
                email_id: 1,
                tdoc_number: "S3-269001".to_owned(),
                scope: "subject".to_owned(),
                confidence: 0.9,
            },
            glue_meetings::repository::tdocs::MailMention {
                email_id: 1,
                tdoc_number: "S3-269002".to_owned(),
                scope: "body".to_owned(),
                confidence: 0.5,
            },
        ]
    );
    assert!(list_mail_mentions(&conn, 5)
        .expect("empty mentions")
        .is_empty());

    let thread = get_mail_thread(&conn, 1)
        .expect("thread query")
        .expect("thread 1 exists");
    assert_eq!(thread.normalized_subject, "thread one");
    assert_eq!(thread.root_message_id.as_deref(), Some("m1@example.test"));
    assert!(get_mail_thread(&conn, 999)
        .expect("missing thread")
        .is_none());

    // Deserialization accepts the legacy query names.
    let query: MailListQuery = serde_json::from_value(json!({
        "tdoc": "S3-269001",
        "q": "QUIC",
        "limit": 5
    }))
    .expect("mail query serde");
    assert_eq!(query.limit, 5);
    let alias_query: MailListQuery =
        serde_json::from_value(json!({"query": "QUIC"})).expect("query alias serde");
    assert_eq!(alias_query.q.as_deref(), Some("QUIC"));
}

#[test]
fn get_mail_in_folder_reads_portable_folder_blob_store() {
    let meeting = SyntheticMeetingDb::empty();
    let folder = MeetingFolder::create(
        meeting.folder().join("portable"),
        json!({
            "schema_version": 1,
            "meeting": {
                "id": "SA3#900",
                "title": "Synthetic Fictional Meeting",
                "timezone": "Europe/Prague",
                "days": ["2026-10-12", "2026-10-16"],
                "tdoc_series_prefix": "S3-26"
            },
            "source": {
                "kind": "local",
                "protocol": "ftp",
                "host": "ftp.example.invalid",
                "port": 21,
                "base_path": "/Meetings_3GPP_SYNC/SA3",
                "username": "anonymous"
            }
        }),
    )
    .expect("create portable folder");
    let blobs = BlobStore::new(folder.blobs_dir());
    let body = b"Portable folder body.\n".to_vec();
    let info = blobs.add_bytes(&body).expect("store portable body");
    let conn = folder
        .open_db()
        .expect("open db")
        .connect()
        .expect("writable");
    conn.execute(
        "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
        params![info.hash.as_str(), body.len() as i64],
    )
    .expect("insert blob");
    conn.execute(
        "INSERT INTO email(id, message_id, subject, body_blob_hash, ingested_at) \
         VALUES (1, 'portable@example.test', 'Portable', ?1, '2026-10-16T12:00:00.000Z')",
        params![info.hash.as_str()],
    )
    .expect("insert email");

    let detail = get_mail_in_folder(&folder, 1).expect("folder mail detail");
    assert_eq!(detail.body, "Portable folder body.\n");
    assert_eq!(detail.summary.subject.as_deref(), Some("Portable"));
    assert!(matches!(
        try_get(get_mail_in_folder(&folder, 999)),
        TdocReadError::NotFound { kind: "mail", .. }
    ));
}

#[test]
fn search_mail_and_list_mail_query_use_sanitized_fts_and_fall_back_gracefully() {
    let meeting = SyntheticMeetingDb::empty();
    write(
        &meeting,
        r#"
        INSERT INTO tdoc(
            tdoc_number, title, first_seen_at, last_seen_at
        ) VALUES
            ('S3-269001', 'Search target one',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z'),
            ('S3-269002', 'Search target two',
             '2026-10-16T08:00:00.000Z', '2026-10-16T08:00:00.000Z');
        INSERT INTO thread(id, root_message_id, normalized_subject)
            VALUES (1, 'alpha@example.test', 'draft cr');
        INSERT INTO email(
            id, message_id, thread_id, subject, from_addr, date_utc,
            agenda_item, meeting_id, ingested_at
        ) VALUES
            (1, 'alpha@example.test', 1, 'Draft CR on QUIC', 'a@example.test',
             '2026-10-12T10:00:00.000Z', '5.1', 'SA3#900',
             '2026-10-16T12:00:00.000Z'),
            (2, 'beta@example.test', 1, 'Draft CR on security',
             'b@example.test', '2026-10-12T11:00:00.000Z', '6.1',
             'SA3#900', '2026-10-16T12:01:00.000Z'),
            (3, 'gamma@example.test', 1, 'No match', 'c@example.test',
             '2026-10-12T09:00:00.000Z', '5.1', 'SA3#900',
             '2026-10-16T12:02:00.000Z');
        INSERT INTO email_mention(email_id, tdoc_number, scope, confidence)
            VALUES
                (1, 'S3-269001', 'subject', 0.9),
                (2, 'S3-269002', 'subject', 0.9);
        INSERT INTO email_fts(message_id, body) VALUES
            ('alpha@example.test',
             'Draft CR on QUIC
Please review draft CR quickly'),
            ('beta@example.test',
             'Draft CR on security
No tdoc token in subject'),
            ('gamma@example.test',
             'No match
Body only tokens zebra');
        "#,
    );

    let conn = meeting.connect_read_only();
    let ids = |query: &str, limit: i64| -> Vec<i64> {
        search_mail(&conn, query, limit)
            .expect("search mail")
            .into_iter()
            .map(|mail| mail.id)
            .collect()
    };
    assert_eq!(ids("QUIC", 100), vec![1]);
    assert_eq!(ids("quic", 100), vec![1]);
    assert_eq!(ids("draft cr", 100), vec![2, 1]);
    assert_eq!(ids("draft quickly", 100), Vec::<i64>::new());
    assert_eq!(ids("zebra", 100), vec![3]);
    assert_eq!(ids("QUIC", 1), vec![1]);
    assert_eq!(ids("QUIC", 0), Vec::<i64>::new());
    assert_eq!(ids("", 100), Vec::<i64>::new());
    assert_eq!(ids("   ", 100), Vec::<i64>::new());
    assert_eq!(ids("\"QUIC\"", 100), vec![1]);
    assert_eq!(ids("(", 100), Vec::<i64>::new());
    assert_eq!(ids("*", 100), Vec::<i64>::new());

    // A NUL byte makes the raw FTS5 phrase malformed; the read model must not
    // fail and must use the deterministic LIKE fallback instead.
    let malformed = search_mail(&conn, "QUIC\0broken", 100).expect("malformed FTS is graceful");
    assert!(malformed.is_empty());

    // Duplicate FTS rows for one message are deduplicated by the email join.
    let conn_w = meeting.connect_writable();
    conn_w
        .execute(
            "INSERT INTO email_fts(message_id, body) VALUES ('alpha@example.test', 'Draft CR on QUIC')",
            [],
        )
        .expect("insert duplicate FTS row");
    let duplicate = search_mail(&conn, "QUIC", 100).expect("deduplicated search");
    assert_eq!(duplicate.len(), 1);
    assert_eq!(duplicate[0].id, 1);

    let list_ids = |query: MailListQuery| -> Vec<i64> {
        list_mail(&conn, &query)
            .expect("list mail")
            .into_iter()
            .map(|mail| mail.id)
            .collect()
    };
    assert_eq!(
        list_ids(MailListQuery {
            q: Some("QUIC".to_owned()),
            ..MailListQuery::default()
        }),
        vec![1]
    );
    assert_eq!(
        list_ids(MailListQuery {
            q: Some(String::new()),
            ..MailListQuery::default()
        }),
        vec![2, 1, 3]
    );
    assert_eq!(
        list_ids(MailListQuery {
            q: Some("   ".to_owned()),
            ..MailListQuery::default()
        }),
        Vec::<i64>::new()
    );
    assert_eq!(
        list_ids(MailListQuery {
            q: Some("draft cr".to_owned()),
            tdoc: Some("S3-269001".to_owned()),
            ..MailListQuery::default()
        }),
        vec![1]
    );
    assert_eq!(
        list_ids(MailListQuery {
            q: Some("draft cr".to_owned()),
            agenda: Some("6.1".to_owned()),
            ..MailListQuery::default()
        }),
        vec![2]
    );
    assert_eq!(
        list_ids(MailListQuery {
            q: Some("QUIC\0broken".to_owned()),
            ..MailListQuery::default()
        }),
        Vec::<i64>::new()
    );
    assert!(list_ids(MailListQuery {
        q: Some("no-such-token".to_owned()),
        ..MailListQuery::default()
    })
    .is_empty());
}

#[test]
fn empty_database_yields_empty_lists_and_typed_not_found_errors() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_read_only();

    assert!(list_tdocs(&conn, &TdocListQuery::default())
        .expect("empty tdoc list")
        .is_empty());
    assert!(find_tdoc(&conn, "S3-269001")
        .expect("empty find tdoc")
        .is_none());
    assert!(matches!(
        try_get(get_tdoc(&conn, "S3-269001")),
        TdocReadError::NotFound { kind: "tdoc", .. }
    ));
    assert!(find_draft(&conn, 1).expect("empty find draft").is_none());
    assert!(matches!(
        try_get(get_draft(&conn, 1)),
        TdocReadError::NotFound { kind: "draft", .. }
    ));
    assert!(matches!(
        try_get(timeline(&conn, "S3-269001")),
        TdocReadError::NotFound { kind: "tdoc", .. }
    ));
    assert!(list_mail(&conn, &MailListQuery::default())
        .expect("empty mail list")
        .is_empty());
    assert!(search_mail(&conn, "QUIC", 100)
        .expect("empty mail search")
        .is_empty());
    assert!(search_mail(&conn, "QUIC\0bad", 100)
        .expect("empty malformed search")
        .is_empty());
    assert!(find_mail(&conn, 1, None)
        .expect("empty find mail")
        .is_none());
    assert!(get_mail_record(&conn, 1)
        .expect("empty get mail record")
        .is_none());
    assert!(matches!(
        try_get(get_mail(&conn, 1, None)),
        TdocReadError::NotFound { kind: "mail", .. }
    ));
    assert!(list_mail_mentions(&conn, 1)
        .expect("empty mentions")
        .is_empty());
    assert!(get_mail_thread(&conn, 1)
        .expect("empty thread lookup")
        .is_none());
}
