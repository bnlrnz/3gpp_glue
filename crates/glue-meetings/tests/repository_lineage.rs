//! Offline tests for the Mirko lineage projection/read model (S6-21).
//!
//! Every fixture row is synthetic and built through the real embedded v7
//! migrations in a temporary folder; no real meeting data, mail or network is
//! used.

mod support;

use glue_meetings::repository::lineage::{
    lineage, lineage_in_db, LineageEdge, LineageError, LineageNode, LineageQuery, LineageResponse,
};
use serde_json::{json, Value};
use support::SyntheticMeetingDb;

const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const FIXTURE_SQL: &str = r#"
INSERT INTO tdoc(
    tdoc_number, agenda_item, topic, title, source, type, for_action, release,
    wi_code, avail, treated, treated_note, decision, state_source,
    first_seen_at, last_seen_at, is_tracked, is_provisional, raw_meta
) VALUES
    ('S3-100001', '1.1', 'Topic A', 'Original CR', 'Alpha, Beta', 'CR',
     'Approval', 'Rel-20', 'WI-1', 1, 0, NULL, 'revised', 'html',
     '2026-10-16T08:00:00.000Z', '2026-10-16T08:01:00.000Z', 1, 0, NULL),
    ('S3-100002', '1.1', 'Topic A', 'Revised CR', 'Alpha', 'CR',
     'Approval', 'Rel-20', 'WI-1', 1, 1, NULL, 'agreed', 'html',
     '2026-10-16T08:05:00.000Z', '2026-10-16T08:06:00.000Z', 1, 0, NULL),
    ('S3-100003', '1.2', 'Topic B', 'Constituent One', 'Gamma', 'CR',
     'Decision', 'Rel-19', 'WI-2', 0, NULL, NULL, 'noted', 'html',
     '2026-10-16T08:10:00.000Z', '2026-10-16T08:11:00.000Z', 1, 0, NULL),
    ('S3-100004', '1.2', 'Topic B', 'Constituent Two', 'Delta', 'CR',
     'Decision', 'Rel-19', 'WI-2', 1, 0, NULL, 'noted', 'html',
     '2026-10-16T08:15:00.000Z', '2026-10-16T08:16:00.000Z', 0, 0, NULL),
    ('S3-100005', NULL, 'No agenda', 'Untracked isolated', 'Epsilon', 'TDoc',
     NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'excel',
     '2026-10-16T08:20:00.000Z', '2026-10-16T08:21:00.000Z', 0, 0, NULL),
    ('S3-100006', '2.1', 'Topic C', 'Provisional Ghost', NULL, NULL,
     NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'email',
     '2026-10-16T08:25:00.000Z', '2026-10-16T08:26:00.000Z', 1, 1,
     '{"discovered_by":"email"}'),
    ('S3-100007', '2.1', 'Topic C', 'Based source', 'Zeta', 'CR',
     NULL, NULL, NULL, NULL, NULL, NULL, 'noted', 'html',
     '2026-10-16T08:30:00.000Z', '2026-10-16T08:31:00.000Z', 0, 0, NULL),
    ('S3-100008', '2.2', 'Topic D', 'Priority target', 'Eta', 'CR',
     NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'html',
     '2026-10-16T08:35:00.000Z', '2026-10-16T08:36:00.000Z', 0, 0, NULL),
    ('S3-100009', '2.3', 'Topic E', 'Revision target', 'Theta', 'CR',
     NULL, NULL, NULL, NULL, NULL, NULL, 'agreed', 'html',
     '2026-10-16T08:40:00.000Z', '2026-10-16T08:41:00.000Z', 0, 0, NULL),
    ('S3-100010', '3.1', 'Topic F', 'Based target', 'Iota', 'CR',
     NULL, NULL, NULL, NULL, NULL, NULL, 'noted', 'html',
     '2026-10-16T08:45:00.000Z', '2026-10-16T08:46:00.000Z', 0, 0, NULL);

INSERT INTO blob(hash, size) VALUES
    ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 123),
    ('cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', 456);

INSERT INTO artifact(
    id, kind, logical_path, filename, tdoc_number, blob_hash, remote_size,
    remote_mtime, first_seen_at, last_seen_at, source_kind, endpoint_id,
    is_ephemeral, status, raw_meta
) VALUES
    (1, 'working_draft', 'Inbox/Drafts/S3-100001-r1.docx',
     'S3-100001-r1.docx', 'S3-100001', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
     123, '2026-10-16T07:00:00.000Z', '2026-10-16T07:30:00.000Z',
     '2026-10-16T07:31:00.000Z', 'ftp', NULL, 1, 'remote', NULL),
    (2, 'working_draft', 'Inbox/Drafts/S3-100001-r2.docx', '',
     'S3-100001', NULL, NULL, NULL, '2026-10-16T07:10:00.000Z',
     '2026-10-16T07:11:00.000Z', 'ftp', NULL, 0, 'present', NULL),
    (3, 'inbox_document', 'Inbox/regular.docx', 'regular.docx',
     'S3-100001', NULL, 10, NULL, '2026-10-16T07:20:00.000Z',
     '2026-10-16T07:21:00.000Z', 'ftp', NULL, 0, 'present', NULL),
    (4, 'working_draft', 'Inbox/Drafts/S3-100005-r1.docx',
     'S3-100005-r1.docx', 'S3-100005', NULL, 44,
     '2026-10-16T06:55:00.000Z', '2026-10-16T07:00:00.000Z',
     '2026-10-16T07:01:00.000Z', 'ftp', NULL, 0, 'present', NULL),
    (6, 'working_draft', 'Inbox/Drafts/orphan.docx', 'orphan.docx',
     NULL, NULL, NULL, NULL, '2026-10-16T07:05:00.000Z',
     '2026-10-16T07:06:00.000Z', 'ftp', NULL, 0, 'present', NULL);

INSERT INTO note(
    id, target_kind, target_ref, body, author, source, created_at, updated_at
) VALUES
    (1, 'tdoc', 'S3-100001', 'First note', 'ben', 'user',
     '2026-10-16T09:10:00.000Z', '2026-10-16T09:10:00.000Z'),
    (2, 'tdoc', 'S3-100001', 'Second note', 'ben', 'user',
     '2026-10-16T09:11:00.000Z', '2026-10-16T09:11:00.000Z'),
    (3, 'draft', '1', 'Draft note', 'ben', 'user',
     '2026-10-16T09:12:00.000Z', '2026-10-16T09:12:00.000Z');

INSERT INTO node_status(target_kind, target_ref, status, updated_at) VALUES
    ('tdoc', 'S3-100001', 'Support', '2026-10-16T09:20:00.000Z'),
    ('tdoc', 'S3-100002', 'Object', '2026-10-16T09:21:00.000Z'),
    ('draft', '1', 'Clarify', '2026-10-16T09:22:00.000Z');

INSERT INTO hidden_node(target_kind, target_ref, hidden_at) VALUES
    ('tdoc', 'S3-100004', '2026-10-16T09:30:00.000Z'),
    ('draft', '2', '2026-10-16T09:31:00.000Z');

INSERT INTO assertion(
    id, subject_kind, subject_ref, predicate, object_kind, object_ref, value,
    source, source_ref, confidence, verified, active, muted, observed_at,
    detail
) VALUES
    (1, 'tdoc', 'S3-100001', 'revision_of', 'tdoc', 'S3-100002', NULL,
     'html', 'agenda:1', 0.9, 1, 1, 0, '2026-10-16T09:00:00.000Z',
     '{"agenda":"1.1"}'),
    (2, 'tdoc', 'S3-100003', 'merged_into', 'tdoc', 'S3-100002', NULL,
     'html', 'agenda:2', 0.8, 1, 1, 0, '2026-10-16T09:01:00.000Z',
     'not-json'),
    (3, 'tdoc', 'S3-100004', 'merged_into', 'tdoc', 'S3-100002', NULL,
     'excel', NULL, 0.7, 0, 1, 0, '2026-10-16T09:02:00.000Z', NULL),
    (4, 'tdoc', 'S3-100007', 'based_on', 'tdoc', 'S3-100003', NULL,
     'filename', 'hint:1', 0.5, 0, 1, 0, '2026-10-16T09:03:00.000Z',
     NULL),
    (5, 'tdoc', 'S3-100001', 'revision_of', 'tdoc', 'S3-100006', NULL,
     'user', NULL, 0.4, 0, 0, 0, '2026-10-16T09:04:00.000Z',
     '{"inactive":true}'),
    (6, 'tdoc', 'S3-100004', 'merged_into', 'tdoc', 'S3-100006', NULL,
     'user', NULL, 0.3, 0, 1, 1, '2026-10-16T09:05:00.000Z', NULL),
    (7, 'tdoc', 'S3-100004', 'based_on', 'tdoc', 'S3-100006', NULL,
     'user', NULL, 0.2, 0, 0, 1, '2026-10-16T09:06:00.000Z', NULL),
    (8, 'tdoc', 'S3-100001', 'revision_of', 'tdoc', 'S3-999999', NULL,
     'user', NULL, 0.6, 0, 1, 0, '2026-10-16T09:07:00.000Z', NULL),
    (9, 'tdoc', 'S3-100007', 'based_on', 'tdoc', 'S3-100002', NULL,
     'filename', NULL, 0.6, 1, 1, 0, '2026-10-16T09:08:00.000Z',
     '{"x":1}'),
    (10, 'tdoc', 'S3-100005', 'merged_into', 'tdoc', 'S3-100008', NULL,
     'html', NULL, 0.7, 1, 1, 0, '2026-10-16T09:09:00.000Z', NULL),
    (11, 'tdoc', 'S3-100007', 'based_on', 'tdoc', 'S3-100008', NULL,
     'filename', NULL, 0.4, 1, 1, 0, '2026-10-16T09:10:00.000Z', NULL),
    (12, 'tdoc', 'S3-100007', 'merged_into', 'tdoc', 'S3-100008', NULL,
     'html', NULL, 0.5, 1, 1, 0, '2026-10-16T09:11:00.000Z', NULL),
    (13, 'tdoc', 'S3-100007', 'based_on', 'tdoc', 'S3-100010', NULL,
     'filename', NULL, 0.8, 1, 1, 0, '2026-10-16T09:12:00.000Z', NULL),
    (14, 'tdoc', 'S3-100008', 'revision_of', 'tdoc', 'S3-100009', NULL,
     'html', NULL, 0.9, 1, 1, 0, '2026-10-16T09:13:00.000Z', NULL),
    (15, 'tdoc', 'S3-100001', 'revision_of', 'tdoc', NULL, NULL,
     'html', NULL, 0.5, 0, 1, 0, '2026-10-16T09:14:00.000Z', NULL);

INSERT INTO email(
    id, message_id, thread_id, subject, from_addr, to_addrs, cc_addrs,
    date_utc, agenda_item, meeting_id, ingested_at, inference
) VALUES
    (1, 'e1@example.test', NULL, 'Both endpoints revision',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:00:00.000Z', '1.1', 'SA3#900',
     '2026-10-16T12:00:00.000Z', '{"tag":"x"}'),
    (2, 'e2@example.test', NULL, 'Target only higher priority tie',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:01:00.000Z', '1.1', 'SA3#900',
     '2026-10-16T12:01:00.000Z', 'not-json'),
    (3, 'e3@example.test', NULL, 'Source only',
     'alice@example.test', 'bob@example.test', NULL,
     NULL, '1.1', 'SA3#900', '2026-10-16T09:59:00.000Z', NULL),
    (4, 'e4@example.test', NULL, 'Both endpoints merged',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:02:00.000Z', '1.1', 'SA3#900',
     '2026-10-16T12:02:00.000Z', NULL),
    (5, 'e5@example.test', NULL, 'Empty date fallback',
     'alice@example.test', 'bob@example.test', NULL,
     '', '1.1', 'SA3#900', '2026-10-16T10:00:30.000Z', NULL),
    (6, 'e6@example.test', NULL, 'Priority merged over based_on',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:03:00.000Z', '2.2', 'SA3#900',
     '2026-10-16T12:03:00.000Z', NULL),
    (7, 'e7@example.test', NULL, 'Unmentioned mail',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:30:00.000Z', '1.1', 'SA3#900',
     '2026-10-16T12:30:00.000Z', NULL),
    (8, 'e8@example.test', NULL, 'Both endpoints priority merge',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:04:00.000Z', '2.2', 'SA3#900',
     '2026-10-16T12:04:00.000Z', NULL),
    (9, 'e9@example.test', NULL, 'Score three based_on beats score two revision',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:06:00.000Z', '3.1', 'SA3#900',
     '2026-10-16T12:06:00.000Z', NULL),
    (10, 'e10@example.test', NULL, 'Tracked isolated mail',
     'alice@example.test', 'bob@example.test', NULL,
     '2026-10-16T10:07:00.000Z', '2.1', 'SA3#900',
     '2026-10-16T12:07:00.000Z', NULL);

INSERT INTO email_mention(email_id, tdoc_number, scope, confidence) VALUES
    (1, 'S3-100001', 'subject', 0.9),
    (1, 'S3-100002', 'subject', 0.9),
    (2, 'S3-100002', 'subject', 0.9),
    (3, 'S3-100001', 'body', 0.5),
    (4, 'S3-100002', 'subject', 0.9),
    (4, 'S3-100002', 'body', 0.5),
    (4, 'S3-100003', 'subject', 0.9),
    (5, 'S3-100001', 'body', 0.5),
    (5, 'S3-100002', 'body', 0.5),
    (6, 'S3-100008', 'subject', 0.9),
    (8, 'S3-100005', 'subject', 0.9),
    (8, 'S3-100008', 'subject', 0.9),
    (9, 'S3-100007', 'subject', 0.9),
    (9, 'S3-100010', 'subject', 0.9),
    (9, 'S3-100009', 'subject', 0.9),
    (10, 'S3-100006', 'subject', 0.9);
"#;

fn write(meeting: &SyntheticMeetingDb, sql: &str) {
    let conn = meeting.connect_writable();
    conn.execute_batch(sql).expect("seed synthetic rows");
}

fn seeded() -> SyntheticMeetingDb {
    let meeting = SyntheticMeetingDb::empty();
    write(&meeting, FIXTURE_SQL);
    meeting
}

fn run(meeting: &SyntheticMeetingDb, query: &LineageQuery) -> LineageResponse {
    let conn = meeting.connect_read_only();
    lineage(&conn, query).expect("lineage query")
}

fn node<'a>(response: &'a LineageResponse, tdoc_number: &str) -> &'a LineageNode {
    response
        .nodes
        .iter()
        .find(|node| node.tdoc_number == tdoc_number)
        .unwrap_or_else(|| panic!("missing node {tdoc_number}"))
}

fn edge(response: &LineageResponse, assertion_id: i64) -> &LineageEdge {
    response
        .edges
        .iter()
        .find(|edge| edge.assertion_id == Some(assertion_id))
        .unwrap_or_else(|| panic!("missing edge {assertion_id}"))
}

fn edge_ids(response: &LineageResponse) -> Vec<i64> {
    response
        .edges
        .iter()
        .map(|edge| edge.assertion_id.unwrap_or(-1))
        .collect()
}

fn assert_deterministic_serde<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let first = serde_json::to_string(value).expect("serialize");
    let second = serde_json::to_string(value).expect("serialize again");
    assert_eq!(first, second, "serde output must be deterministic");
    let round_trip: T = serde_json::from_str(&first).expect("deserialize");
    assert_eq!(&round_trip, value, "serde round trip must preserve data");
}

#[test]
fn empty_database_returns_empty_graph_for_all_options() {
    let meeting = SyntheticMeetingDb::empty();
    let combos = [
        LineageQuery::default(),
        LineageQuery {
            tracked_only: true,
            ..LineageQuery::default()
        },
        LineageQuery {
            include_inactive: true,
            ..LineageQuery::default()
        },
        LineageQuery {
            include_drafts: true,
            ..LineageQuery::default()
        },
        LineageQuery {
            tracked_only: true,
            include_inactive: true,
            include_drafts: true,
        },
    ];
    for query in combos {
        let response = run(&meeting, &query);
        assert_eq!(response, LineageResponse::default());
        assert_eq!(
            serde_json::to_value(&response).expect("serialize empty"),
            json!({"nodes": [], "edges": []})
        );
        assert_deterministic_serde(&response);
    }
}

#[test]
fn active_projection_nodes_edges_flags_and_merge_sources() {
    let meeting = seeded();
    let response = run(&meeting, &LineageQuery::default());

    let node_numbers: Vec<&str> = response
        .nodes
        .iter()
        .map(|node| node.tdoc_number.as_str())
        .collect();
    assert_eq!(
        node_numbers,
        vec![
            "S3-100005",
            "S3-100001",
            "S3-100002",
            "S3-100003",
            "S3-100004",
            "S3-100006",
            "S3-100007",
            "S3-100008",
            "S3-100009",
            "S3-100010",
        ]
    );

    let original = node(&response, "S3-100001");
    assert_eq!(original.title.as_deref(), Some("Original CR"));
    assert_eq!(original.decision.as_deref(), Some("revised"));
    assert_eq!(original.state_source.as_deref(), Some("html"));
    assert_eq!(original.agenda_item.as_deref(), Some("1.1"));
    assert_eq!(original.topic.as_deref(), Some("Topic A"));
    assert_eq!(original.tdoc_type.as_deref(), Some("CR"));
    assert_eq!(original.source.as_deref(), Some("Alpha, Beta"));
    assert!(original.is_tracked);
    assert!(!original.is_provisional);
    assert_eq!(
        original.first_seen_at.as_deref(),
        Some("2026-10-16T08:00:00.000Z")
    );
    assert_eq!(original.notes_count, 2);
    assert_eq!(original.node_status.as_deref(), Some("Support"));
    assert!(!original.is_hidden);
    assert_eq!(original.node_kind, "tdoc");
    assert!(!original.is_draft());
    assert_eq!(original.attached_to, None);
    assert_eq!(original.artifact_id, None);
    assert_eq!(original.logical_path, None);
    assert_eq!(original.status, None);
    assert_eq!(original.remote_mtime, None);
    assert!(original.merged_from.is_empty());
    assert_eq!(original.filename, None);
    assert_eq!(original.kind, None);
    assert_eq!(original.blob_hash, None);
    assert_eq!(original.remote_size, None);
    assert_eq!(original.is_ephemeral, None);

    // Additive fields are skipped on ordinary TDoc nodes.
    let original_json = serde_json::to_value(original).expect("node json");
    assert_eq!(
        original_json,
        json!({
            "tdoc_number": "S3-100001",
            "title": "Original CR",
            "decision": "revised",
            "state_source": "html",
            "agenda_item": "1.1",
            "topic": "Topic A",
            "type": "CR",
            "source": "Alpha, Beta",
            "is_tracked": true,
            "is_provisional": false,
            "first_seen_at": "2026-10-16T08:00:00.000Z",
            "notes_count": 2,
            "node_status": "Support",
            "is_hidden": false,
            "node_kind": "tdoc",
            "attached_to": null,
            "artifact_id": null,
            "logical_path": null,
            "status": null,
            "remote_mtime": null
        })
    );

    let revised = node(&response, "S3-100002");
    assert_eq!(revised.node_status.as_deref(), Some("Object"));
    assert_eq!(
        revised
            .merged_from
            .iter()
            .map(|source| (source.tdoc_number.as_str(), source.title.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("S3-100001", Some("Original CR")),
            ("S3-100003", Some("Constituent One")),
            ("S3-100004", Some("Constituent Two")),
        ]
    );
    assert!(node(&response, "S3-100004").is_hidden);
    assert_eq!(node(&response, "S3-100005").agenda_item, None);
    let provisional = node(&response, "S3-100006");
    assert!(provisional.is_provisional);
    assert!(provisional.is_tracked);
    assert_eq!(provisional.source, None);
    assert_eq!(provisional.decision, None);
    assert_eq!(
        node(&response, "S3-100008")
            .merged_from
            .iter()
            .map(|source| source.tdoc_number.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-100005", "S3-100007"]
    );
    // based_on-only incoming edge does not switch on merged_from.
    assert!(node(&response, "S3-100003").merged_from.is_empty());
    assert!(node(&response, "S3-100010").merged_from.is_empty());

    assert!(response.edges.iter().all(|edge| edge.kind != "has_draft"));

    // Active edges (edge_current only), ordered by target, source, kind.
    assert_eq!(edge_ids(&response), vec![1, 2, 3, 9, 4, 10, 11, 12, 14, 13]);
    // Edge to missing TDoc 999999 and null-target assertion 15 are dropped.
    assert!(response
        .edges
        .iter()
        .all(|edge| edge.target != "S3-999999" && edge.source != "S3-999999"));

    let revision = edge(&response, 1);
    assert_eq!(
        (
            revision.source.as_str(),
            revision.target.as_str(),
            revision.kind.as_str()
        ),
        ("S3-100001", "S3-100002", "revision_of")
    );
    assert_eq!(revision.confidence, 0.9);
    assert!(revision.verified);
    assert!(revision.active);
    assert!(!revision.muted);
    assert!(revision.is_active_branch());
    assert!(!revision.is_inactive());
    assert_eq!(revision.source_ref.as_deref(), Some("agenda:1"));
    assert_eq!(revision.assertion_id, Some(1));
    assert_eq!(revision.assertion_source.as_deref(), Some("html"));
    assert_eq!(
        revision.observed_at.as_deref(),
        Some("2026-10-16T09:00:00.000Z")
    );
    assert_eq!(revision.detail, Some(json!({"agenda": "1.1"})));

    let merged = edge(&response, 2);
    assert_eq!(merged.detail, Some(Value::String("not-json".to_owned())));
    assert!(merged.verified);
    let excel_merge = edge(&response, 3);
    assert!(!excel_merge.verified);
    assert_eq!(excel_merge.detail, None);
    assert_eq!(excel_merge.assertion_source.as_deref(), Some("excel"));
    assert_eq!(excel_merge.source_ref, None);

    assert_deterministic_serde(&response);
}

#[test]
fn edge_emails_follow_score_priority_dedup_and_date_order() {
    let meeting = seeded();
    let response = run(&meeting, &LineageQuery::default());

    // Source-only (id 3, no date -> ingested_at), both endpoints (ids 1, 5),
    // target-only tie (id 2) all pick revision_of over lower priorities.
    let revision_mails = &edge(&response, 1).emails;
    assert_eq!(
        revision_mails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![3, 1, 5, 2]
    );
    assert_eq!(
        revision_mails
            .iter()
            .map(|mail| mail.subject.as_deref().unwrap_or(""))
            .collect::<Vec<_>>(),
        vec![
            "Source only",
            "Both endpoints revision",
            "Empty date fallback",
            "Target only higher priority tie",
        ]
    );
    let first_mail = &revision_mails[0];
    assert_eq!(first_mail.message_id, "e3@example.test");
    assert_eq!(first_mail.from_addr.as_deref(), Some("alice@example.test"));
    assert_eq!(first_mail.to_addrs.as_deref(), Some("bob@example.test"));
    assert_eq!(first_mail.date_utc, None);
    assert_eq!(first_mail.ingested_at, "2026-10-16T09:59:00.000Z");
    assert_eq!(first_mail.inference, None);
    assert_eq!(revision_mails[1].inference, Some(json!({"tag": "x"})));
    assert_eq!(
        revision_mails[3].inference,
        Some(Value::String("not-json".to_owned()))
    );

    // E4 mentions S3-100002 twice (two scopes) and S3-100003 once; one email
    // attaches to the both-endpoints merged_into edge.
    let merged_mails = &edge(&response, 2).emails;
    assert_eq!(
        merged_mails.iter().map(|mail| mail.id).collect::<Vec<_>>(),
        vec![4]
    );
    assert_eq!(merged_mails.len(), 1);

    // E6 mentions only target S3-100008: score 2 ties on three edges;
    // merged_into beats based_on and the earlier edge (source S3-100005)
    // keeps the same-priority tie. E8 mentions both endpoints (score 3).
    let priority_mails = &edge(&response, 10).emails;
    assert_eq!(
        priority_mails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![6, 8]
    );
    // The lower-priority edges gain nothing.
    assert!(edge(&response, 11).emails.is_empty());
    assert!(edge(&response, 12).emails.is_empty());

    // E9 mentions both endpoints of based_on edge 13 (score 3), which beats
    // the score-2 target match on higher-priority revision_of edge 14.
    assert_eq!(
        edge(&response, 13)
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![9]
    );
    assert!(edge(&response, 14).emails.is_empty());

    // E10 mentions an isolated TDoc with no active edge endpoint; E7 has no
    // mentions at all. Neither appears anywhere in the active graph.
    let all_ids: Vec<i64> = response
        .edges
        .iter()
        .flat_map(|edge| edge.emails.iter().map(|mail| mail.id))
        .collect();
    assert_eq!(all_ids.len(), 8);
    for expected in [1, 2, 3, 4, 5, 6, 8, 9] {
        assert_eq!(
            all_ids.iter().filter(|id| **id == expected).count(),
            1,
            "email {expected} must attach to exactly one edge"
        );
    }
    assert!(!all_ids.contains(&7));
    assert!(!all_ids.contains(&10));

    // Inactive projection expands linkable edges, so E10 (target S3-100006)
    // attaches to the highest-priority incoming edge (id 5 revision_of).
    let inactive = run(
        &meeting,
        &LineageQuery {
            include_inactive: true,
            ..LineageQuery::default()
        },
    );
    assert_eq!(
        edge(&inactive, 5)
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![10]
    );
    assert!(edge(&inactive, 6).emails.is_empty());
    assert!(edge(&inactive, 7).emails.is_empty());
    assert_eq!(
        edge(&inactive, 1)
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![3, 1, 5, 2]
    );
}

#[test]
fn include_inactive_returns_all_branches_with_actual_flags() {
    let meeting = seeded();
    let response = run(
        &meeting,
        &LineageQuery {
            include_inactive: true,
            ..LineageQuery::default()
        },
    );

    // Order by target, source, kind, assertion_id; null-target assertion 15
    // and missing-target assertion 8 are dropped. Note "based_on" sorts
    // before "merged_into" for the same source.
    assert_eq!(
        edge_ids(&response),
        vec![1, 2, 3, 9, 4, 5, 7, 6, 10, 11, 12, 14, 13]
    );

    let inactive_unmuted = edge(&response, 5);
    assert!(!inactive_unmuted.active);
    assert!(!inactive_unmuted.muted);
    assert!(inactive_unmuted.is_inactive());
    assert_eq!(inactive_unmuted.detail, Some(json!({"inactive": true})));

    let muted = edge(&response, 6);
    assert!(muted.active);
    assert!(muted.muted);
    assert!(muted.is_inactive());

    let inactive_muted = edge(&response, 7);
    assert!(!inactive_muted.active);
    assert!(inactive_muted.muted);

    assert!(edge(&response, 1).is_active_branch());
    assert!(!edge(&response, 1).is_inactive());

    // Nodes come from all existing tdocs; status/hidden/merge sources remain
    // derived from active edge_current (inactive-only incoming do not create
    // merged_from for S3-100006).
    assert_eq!(response.nodes.len(), 10);
    assert!(node(&response, "S3-100006").merged_from.is_empty());
    assert_eq!(
        node(&response, "S3-100002")
            .merged_from
            .iter()
            .map(|source| source.tdoc_number.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-100001", "S3-100003", "S3-100004"]
    );

    assert_deterministic_serde(&response);
}

#[test]
fn tracked_only_keeps_tracked_and_connected_nodes_and_empty_without_tracked() {
    let meeting = seeded();
    let response = run(
        &meeting,
        &LineageQuery {
            tracked_only: true,
            ..LineageQuery::default()
        },
    );

    let node_numbers: Vec<&str> = response
        .nodes
        .iter()
        .map(|node| node.tdoc_number.as_str())
        .collect();
    assert_eq!(
        node_numbers,
        vec![
            "S3-100001",
            "S3-100002",
            "S3-100003",
            "S3-100004",
            "S3-100006",
            "S3-100007",
        ]
    );
    assert_eq!(edge_ids(&response), vec![1, 2, 3, 9, 4]);
    // Isolated tracked node remains even without edges.
    assert!(!response
        .edges
        .iter()
        .any(|edge| edge.source == "S3-100006" || edge.target == "S3-100006"));
    assert_eq!(
        edge(&response, 1)
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![3, 1, 5, 2]
    );
    // E9 loses its both-endpoint based_on edge on S3-100010 in the tracked
    // subset and re-attaches to the first remaining source match, edge 9.
    assert_eq!(
        edge(&response, 9)
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![9]
    );
    assert!(edge(&response, 4).emails.is_empty());

    assert_deterministic_serde(&response);

    // With no tracked TDocs the tracked view is entirely empty, even when
    // untracked assertions exist.
    let no_tracked = SyntheticMeetingDb::empty();
    write(
        &no_tracked,
        r#"
        INSERT INTO tdoc(
            tdoc_number, agenda_item, title, is_tracked
        ) VALUES ('S3-200001', '1.1', 'Untracked', 0),
                 ('S3-200002', '1.1', 'Untracked Two', 0);
        INSERT INTO assertion(
            id, subject_kind, subject_ref, predicate, object_kind, object_ref,
            source, confidence, verified, active, muted
        ) VALUES (1, 'tdoc', 'S3-200001', 'revision_of', 'tdoc',
                  'S3-200002', 'html', 1.0, 1, 1, 0);
        "#,
    );
    let empty_tracked = run(
        &no_tracked,
        &LineageQuery {
            tracked_only: true,
            include_inactive: true,
            include_drafts: true,
        },
    );
    assert_eq!(empty_tracked, LineageResponse::default());
}

#[test]
fn include_drafts_adds_nodes_metadata_notes_status_hidden_and_has_draft_edges() {
    let meeting = seeded();
    let response = run(
        &meeting,
        &LineageQuery {
            include_drafts: true,
            ..LineageQuery::default()
        },
    );

    // TDoc nodes keep their order, then working drafts are appended ordered
    // by parent tdoc_number, first_seen_at, artifact id. Non-working and
    // orphan artifacts are ignored.
    let node_numbers: Vec<&str> = response
        .nodes
        .iter()
        .map(|node| node.tdoc_number.as_str())
        .collect();
    assert_eq!(
        node_numbers,
        vec![
            "S3-100005",
            "S3-100001",
            "S3-100002",
            "S3-100003",
            "S3-100004",
            "S3-100006",
            "S3-100007",
            "S3-100008",
            "S3-100009",
            "S3-100010",
            "draft:2",
            "draft:1",
            "draft:4",
        ]
    );
    assert!(response
        .nodes
        .iter()
        .all(|node| node.artifact_id != Some(3) && node.artifact_id != Some(6)));

    let draft_one = node(&response, "draft:1");
    assert!(draft_one.is_draft());
    assert_eq!(draft_one.title.as_deref(), Some("S3-100001-r1.docx"));
    assert_eq!(draft_one.decision.as_deref(), Some("remote"));
    assert_eq!(draft_one.state_source.as_deref(), Some("artifact"));
    assert_eq!(draft_one.agenda_item.as_deref(), Some("1.1"));
    assert_eq!(draft_one.topic.as_deref(), Some("Topic A"));
    assert_eq!(draft_one.tdoc_type.as_deref(), Some("working draft"));
    assert_eq!(draft_one.source, None);
    assert!(draft_one.is_tracked);
    assert!(!draft_one.is_provisional);
    assert_eq!(
        draft_one.first_seen_at.as_deref(),
        Some("2026-10-16T07:30:00.000Z")
    );
    assert_eq!(draft_one.notes_count, 1);
    assert_eq!(draft_one.node_status.as_deref(), Some("Clarify"));
    assert!(!draft_one.is_hidden);
    assert_eq!(draft_one.node_kind, "draft");
    assert_eq!(draft_one.attached_to.as_deref(), Some("S3-100001"));
    assert_eq!(draft_one.artifact_id, Some(1));
    assert_eq!(
        draft_one.logical_path.as_deref(),
        Some("Inbox/Drafts/S3-100001-r1.docx")
    );
    assert_eq!(draft_one.status.as_deref(), Some("remote"));
    assert_eq!(
        draft_one.remote_mtime.as_deref(),
        Some("2026-10-16T07:00:00.000Z")
    );
    assert_eq!(draft_one.filename.as_deref(), Some("S3-100001-r1.docx"));
    assert_eq!(draft_one.kind.as_deref(), Some("working_draft"));
    assert_eq!(draft_one.blob_hash.as_deref(), Some(HASH_A));
    assert_eq!(draft_one.remote_size, Some(123));
    assert_eq!(draft_one.is_ephemeral, Some(true));

    let draft_two = node(&response, "draft:2");
    assert_eq!(
        draft_two.title.as_deref(),
        Some("Inbox/Drafts/S3-100001-r2.docx")
    );
    assert_eq!(draft_two.decision.as_deref(), Some("present"));
    assert_eq!(draft_two.status.as_deref(), Some("present"));
    assert_eq!(draft_two.notes_count, 0);
    assert_eq!(draft_two.node_status, None);
    assert!(draft_two.is_hidden);
    assert_eq!(draft_two.filename.as_deref(), Some(""));
    assert_eq!(draft_two.kind.as_deref(), Some("working_draft"));
    assert_eq!(draft_two.blob_hash, None);
    assert_eq!(draft_two.remote_size, None);
    assert_eq!(draft_two.remote_mtime, None);
    assert_eq!(draft_two.is_ephemeral, Some(false));

    let draft_four = node(&response, "draft:4");
    assert_eq!(draft_four.attached_to.as_deref(), Some("S3-100005"));
    assert!(!draft_four.is_tracked);
    assert_eq!(draft_four.filename.as_deref(), Some("S3-100005-r1.docx"));
    assert_eq!(draft_four.remote_size, Some(44));

    // TDoc edges keep their original order, then has_draft edges in draft
    // order, and has_draft edges serialize with the exact legacy shape.
    assert_eq!(
        edge_ids(&response)[..10],
        [1, 2, 3, 9, 4, 10, 11, 12, 14, 13]
    );
    let draft_edges: Vec<&LineageEdge> = response
        .edges
        .iter()
        .filter(|edge| edge.kind == "has_draft")
        .collect();
    assert_eq!(draft_edges.len(), 3);
    assert_eq!(
        draft_edges
            .iter()
            .map(|edge| (edge.source.as_str(), edge.target.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("S3-100001", "draft:2"),
            ("S3-100001", "draft:1"),
            ("S3-100005", "draft:4"),
        ]
    );
    assert_eq!(
        serde_json::to_value(draft_edges[0]).expect("draft edge json"),
        json!({
            "source": "S3-100001",
            "target": "draft:2",
            "kind": "has_draft",
            "confidence": 1.0,
            "verified": true,
            "source_ref": null,
            "active": true,
            "muted": false,
            "emails": []
        })
    );
    assert!(draft_edges.iter().all(|edge| edge.emails.is_empty()));

    // Draft visibility filters only by parent's presence in the node set.
    let tracked_drafts = run(
        &meeting,
        &LineageQuery {
            tracked_only: true,
            include_drafts: true,
            ..LineageQuery::default()
        },
    );
    let tracked_numbers: Vec<&str> = tracked_drafts
        .nodes
        .iter()
        .map(|node| node.tdoc_number.as_str())
        .collect();
    assert_eq!(
        tracked_numbers,
        vec![
            "S3-100001",
            "S3-100002",
            "S3-100003",
            "S3-100004",
            "S3-100006",
            "S3-100007",
            "draft:2",
            "draft:1",
        ]
    );
    let tracked_draft_edges: Vec<&LineageEdge> = tracked_drafts
        .edges
        .iter()
        .filter(|edge| edge.kind == "has_draft")
        .collect();
    assert_eq!(
        tracked_draft_edges
            .iter()
            .map(|edge| edge.target.as_str())
            .collect::<Vec<_>>(),
        vec!["draft:2", "draft:1"]
    );

    assert_deterministic_serde(&response);
}

#[test]
fn query_options_deserialize_legacy_and_serde_aliases() {
    let defaults: LineageQuery =
        serde_json::from_value(json!({})).expect("default query deserialize");
    assert_eq!(defaults, LineageQuery::default());
    assert_eq!(defaults, LineageQuery::legacy());

    let legacy_params: LineageQuery = serde_json::from_value(json!({
        "tracked": true,
        "include_inactive": true,
        "include_drafts": true
    }))
    .expect("legacy query params deserialize");
    assert_eq!(
        legacy_params,
        LineageQuery {
            tracked_only: true,
            include_inactive: true,
            include_drafts: true,
        }
    );

    let repository_names: LineageQuery = serde_json::from_value(json!({
        "tracked_only": true,
        "include_inactive": false,
        "include_drafts": true
    }))
    .expect("repository query names deserialize");
    assert_eq!(
        repository_names,
        LineageQuery {
            tracked_only: true,
            include_inactive: false,
            include_drafts: true,
        }
    );
    assert_deterministic_serde(&legacy_params);
}

#[test]
fn read_only_queries_and_db_wrapper_do_not_mutate() {
    let meeting = seeded();
    let query = LineageQuery {
        tracked_only: true,
        include_inactive: true,
        include_drafts: true,
    };
    let conn = meeting.connect_read_only();
    let via_conn = lineage(&conn, &query).expect("read-only lineage");
    assert_eq!(conn.total_changes(), 0, "lineage must not mutate rows");
    drop(conn);

    let via_db = lineage_in_db(&meeting.db(), &query).expect("lineage_in_db");
    assert_eq!(via_conn, via_db);
    assert_deterministic_serde(&via_db);

    // The writable connection sees unchanged fixture counts and content.
    let check = meeting.connect_writable();
    let count = |table: &str| -> i64 {
        check
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count rows")
    };
    assert_eq!(count("tdoc"), 10);
    assert_eq!(count("assertion"), 15);
    assert_eq!(count("email"), 10);
    assert_eq!(count("artifact"), 5);
    assert_eq!(count("note"), 3);
    assert_eq!(count("node_status"), 3);
    assert_eq!(count("hidden_node"), 2);
}

#[test]
fn lineage_error_wraps_sqlite_errors_without_panicking() {
    let conn = rusqlite::Connection::open_in_memory().expect("open empty memory db");
    // No Mirko schema: query must return a typed SQLite error, not panic.
    let error = lineage(&conn, &LineageQuery::default()).expect_err("missing schema");
    match error {
        LineageError::Sqlite(_) => {}
        other => panic!("expected sqlite error, got {other:?}"),
    }
}
