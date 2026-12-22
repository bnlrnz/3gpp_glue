//! Offline tests for Mirko user mutations (S6-23): tracked component
//! expansion, notes CRUD, node status/hidden flags, notification-seen
//! markers, audit rows, injected timestamps and transaction rollback. All
//! data is synthetic; no network or real meeting data is used.

mod support;

use chrono::{DateTime, Utc};
use glue_meetings::repository::collab::{
    notifications, user_actions, NotificationQuery, UserActionOrder, UserActionQuery,
};
use glue_meetings::repository::mutations::{
    add_note, delete_note, mark_notifications_seen, record_user_action, set_node_hidden,
    set_node_status, set_tracked, update_note, MutationError, NodeStatus, TrackResult,
};
use glue_meetings::repository::tdocs::{get_draft, get_tdoc};
use rusqlite::{params, Connection};
use support::SyntheticMeetingDb;

fn at(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn insert_tdoc(conn: &Connection, number: &str, title: &str) {
    conn.execute(
        "INSERT INTO tdoc(tdoc_number, title, first_seen_at, last_seen_at, \
                          is_tracked, is_provisional) \
         VALUES (?, ?, '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0)",
        params![number, title],
    )
    .expect("insert synthetic tdoc");
}

fn insert_edge(
    conn: &Connection,
    source: &str,
    target: &str,
    predicate: &str,
    active: bool,
    muted: bool,
    observed_at: &str,
) {
    conn.execute(
        "INSERT INTO assertion(subject_kind, subject_ref, predicate, object_kind, \
                               object_ref, source, confidence, verified, active, muted, \
                               observed_at) \
         VALUES ('tdoc', ?, ?, 'tdoc', ?, 'test', 1.0, 1, ?, ?, ?)",
        params![source, predicate, target, active, muted, observed_at],
    )
    .expect("insert synthetic lineage assertion");
}

fn insert_draft(conn: &Connection, artifact_id: i64, tdoc_number: &str) {
    conn.execute(
        "INSERT INTO artifact(id, kind, logical_path, filename, tdoc_number, \
                              source_kind, status) \
         VALUES (?, 'working_draft', ?, ?, ?, 'ftp', 'present')",
        params![
            artifact_id,
            format!("Inbox/Drafts/draft-{artifact_id}.docx"),
            format!("draft-{artifact_id}.docx"),
            tdoc_number
        ],
    )
    .expect("insert synthetic working draft");
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0))
        .expect("count rows")
}

fn action_names(meeting: &SyntheticMeetingDb) -> Vec<String> {
    user_actions(
        &meeting.db(),
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query user actions")
    .into_iter()
    .map(|action| action.action)
    .collect()
}

// ---------------------------------------------------------------------------
// Tracking
// ---------------------------------------------------------------------------

#[test]
fn tracking_expands_active_component_and_preserves_existing_rows() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    for (number, title) in [
        ("S3-A", "Alpha"),
        ("S3-B", "Beta"),
        ("S3-C", "Gamma"),
        ("S3-D", "Delta"),
        ("S3-E", "Muted"),
        ("S3-F", "Inactive"),
        ("S3-G", "Disconnected"),
        ("S3-H", "Muted neighbour"),
    ] {
        insert_tdoc(&conn, number, title);
    }

    // Active, unmuted component A-B-C-D with a cycle D-A and an active edge
    // to a missing TDoc that must be ignored by the tdoc intersection.
    insert_edge(
        &conn,
        "S3-A",
        "S3-B",
        "revision_of",
        true,
        false,
        "2026-10-16T12:00:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-B",
        "S3-C",
        "merged_into",
        true,
        false,
        "2026-10-16T12:01:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-C",
        "S3-D",
        "based_on",
        true,
        false,
        "2026-10-16T12:02:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-D",
        "S3-A",
        "revision_of",
        true,
        false,
        "2026-10-16T12:03:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-D",
        "S3-MISSING",
        "revision_of",
        true,
        false,
        "2026-10-16T12:04:00.000Z",
    );
    // Muted, inactive, non-edge predicate and disconnected edges stay out.
    insert_edge(
        &conn,
        "S3-D",
        "S3-E",
        "revision_of",
        true,
        true,
        "2026-10-16T12:05:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-D",
        "S3-F",
        "revision_of",
        false,
        false,
        "2026-10-16T12:06:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-D",
        "S3-G",
        "custom_link",
        true,
        false,
        "2026-10-16T12:07:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-G",
        "S3-H",
        "based_on",
        true,
        true,
        "2026-10-16T12:08:00.000Z",
    );

    // B is already tracked with legacy/synthetic metadata that must survive.
    conn.execute(
        "UPDATE tdoc SET is_tracked = 1 WHERE tdoc_number = 'S3-B'",
        [],
    )
    .expect("mark B tracked");
    conn.execute(
        "INSERT INTO tracked_tdoc(tdoc_number, added_at, added_by, origin) \
         VALUES ('S3-B', '2026-01-01T00:00:00.000Z', 'seed', 'import')",
        [],
    )
    .expect("seed B tracked row");

    let result = set_tracked(&conn, "S3-A", true, at("2026-10-16T13:00:00.123456Z"))
        .expect("track component");
    assert_eq!(result.tdoc_number, "S3-A");
    assert!(result.is_tracked);
    assert_eq!(result.affected_tdocs, ["S3-A", "S3-B", "S3-C", "S3-D"]);
    assert_eq!(result.changed_tdocs, ["S3-A", "S3-C", "S3-D"]);
    let serialized = serde_json::to_string(&result).expect("serialize result");
    assert_eq!(
        serialized,
        serde_json::to_string(&result).expect("serialize again")
    );
    let round_trip: TrackResult = serde_json::from_str(&serialized).expect("deserialize");
    assert_eq!(round_trip, result);

    let tracked: Vec<(String, i64)> = conn
        .prepare("SELECT tdoc_number, is_tracked FROM tdoc ORDER BY tdoc_number")
        .expect("prepare tracked query")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query tracked")
        .collect::<rusqlite::Result<_>>()
        .expect("collect tracked");
    assert_eq!(
        tracked,
        vec![
            ("S3-A".to_owned(), 1),
            ("S3-B".to_owned(), 1),
            ("S3-C".to_owned(), 1),
            ("S3-D".to_owned(), 1),
            ("S3-E".to_owned(), 0),
            ("S3-F".to_owned(), 0),
            ("S3-G".to_owned(), 0),
            ("S3-H".to_owned(), 0),
        ]
    );

    let rows: Vec<(String, String, Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT tdoc_number, added_at, added_by, origin \
             FROM tracked_tdoc ORDER BY tdoc_number",
        )
        .expect("prepare tracked_tdoc query")
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query tracked_tdoc")
        .collect::<rusqlite::Result<_>>()
        .expect("collect tracked_tdoc");
    assert_eq!(
        rows,
        vec![
            (
                "S3-A".to_owned(),
                "2026-10-16T13:00:00.123Z".to_owned(),
                Some("user".to_owned()),
                Some("manual".to_owned()),
            ),
            (
                "S3-B".to_owned(),
                "2026-01-01T00:00:00.000Z".to_owned(),
                Some("seed".to_owned()),
                Some("import".to_owned()),
            ),
            (
                "S3-C".to_owned(),
                "2026-10-16T13:00:00.123Z".to_owned(),
                Some("user".to_owned()),
                Some("manual".to_owned()),
            ),
            (
                "S3-D".to_owned(),
                "2026-10-16T13:00:00.123Z".to_owned(),
                Some("user".to_owned()),
                Some("manual".to_owned()),
            ),
        ]
    );

    let actions = user_actions(
        &meeting.db(),
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query user actions");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action, "track");
    assert_eq!(actions[0].target_kind.as_deref(), Some("tdoc"));
    assert_eq!(actions[0].target_ref.as_deref(), Some("S3-A"));
    assert_eq!(actions[0].detail, None);
    assert_eq!(
        actions[0].created_at.as_deref(),
        Some("2026-10-16T13:00:00.123Z")
    );

    // Re-tracking is idempotent: no tracked row or timestamp changes, but the
    // legacy action is still recorded.
    let repeated =
        set_tracked(&conn, "S3-A", true, at("2026-10-16T14:00:00Z")).expect("repeat track");
    assert_eq!(repeated.affected_tdocs, ["S3-A", "S3-B", "S3-C", "S3-D"]);
    assert!(repeated.changed_tdocs.is_empty());
    let a_added_at: String = conn
        .query_row(
            "SELECT added_at FROM tracked_tdoc WHERE tdoc_number = 'S3-A'",
            [],
            |row| row.get(0),
        )
        .expect("read A added_at");
    assert_eq!(a_added_at, "2026-10-16T13:00:00.123Z");
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM tracked_tdoc"),
        4,
        "repeated tracking must not duplicate rows"
    );
    assert_eq!(action_names(&meeting), ["track", "track"]);

    // An isolated TDoc expands only to itself.
    let isolated = set_tracked(&conn, "S3-G", true, at("2026-10-16T14:30:00Z"))
        .expect("track disconnected tdoc");
    assert_eq!(isolated.affected_tdocs, ["S3-G"]);
    assert_eq!(isolated.changed_tdocs, ["S3-G"]);
}

#[test]
fn untrack_removes_only_selected_tdoc_and_unknown_tdocs_error() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    for number in ["S3-A", "S3-B", "S3-C"] {
        insert_tdoc(&conn, number, number);
    }
    insert_edge(
        &conn,
        "S3-A",
        "S3-B",
        "revision_of",
        true,
        false,
        "2026-10-16T12:00:00.000Z",
    );
    insert_edge(
        &conn,
        "S3-B",
        "S3-C",
        "based_on",
        true,
        false,
        "2026-10-16T12:01:00.000Z",
    );
    set_tracked(&conn, "S3-A", true, at("2026-10-16T13:00:00Z")).expect("track component");

    let result =
        set_tracked(&conn, "S3-B", false, at("2026-10-16T14:00:00Z")).expect("untrack selected");
    assert_eq!(result.tdoc_number, "S3-B");
    assert!(!result.is_tracked);
    assert_eq!(result.affected_tdocs, ["S3-B"]);
    assert_eq!(result.changed_tdocs, ["S3-B"]);

    // A and C remain tracked; only B was removed.
    let tracked: Vec<(String, i64)> = conn
        .prepare("SELECT tdoc_number, is_tracked FROM tdoc ORDER BY tdoc_number")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("collect");
    assert_eq!(
        tracked,
        vec![
            ("S3-A".to_owned(), 1),
            ("S3-B".to_owned(), 0),
            ("S3-C".to_owned(), 1),
        ]
    );
    let tracked_rows: Vec<String> = conn
        .prepare("SELECT tdoc_number FROM tracked_tdoc ORDER BY tdoc_number")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("collect");
    assert_eq!(tracked_rows, ["S3-A", "S3-C"]);

    // Untracking an already-untracked TDoc is idempotent but still audited.
    let repeated =
        set_tracked(&conn, "S3-B", false, at("2026-10-16T15:00:00Z")).expect("untrack again");
    assert!(!repeated.is_tracked);
    assert_eq!(repeated.affected_tdocs, ["S3-B"]);
    assert!(repeated.changed_tdocs.is_empty());

    let actions = user_actions(
        &meeting.db(),
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query actions");
    assert_eq!(
        actions
            .iter()
            .map(|action| (action.action.as_str(), action.target_ref.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("track", Some("S3-A")),
            ("untrack", Some("S3-B")),
            ("untrack", Some("S3-B")),
        ]
    );
    assert!(actions
        .iter()
        .all(|action| action.target_kind.as_deref() == Some("tdoc") && action.detail.is_none()));

    let unknown = set_tracked(&conn, "S3-NOPE", true, at("2026-10-16T16:00:00Z"))
        .expect_err("tracking missing tdoc must fail");
    assert!(matches!(
        unknown,
        MutationError::NotFound {
            kind: "tdoc",
            ref id
        } if id == "S3-NOPE"
    ));
    let unknown_untrack = set_tracked(&conn, "S3-NOPE", false, at("2026-10-16T16:01:00Z"))
        .expect_err("untracking missing tdoc must fail");
    assert!(matches!(
        unknown_untrack,
        MutationError::NotFound {
            kind: "tdoc",
            ref id
        } if id == "S3-NOPE"
    ));
    assert_eq!(
        action_names(&meeting),
        ["track", "untrack", "untrack"],
        "failed mutations must not record actions"
    );
}

// ---------------------------------------------------------------------------
// Notes
// ---------------------------------------------------------------------------

#[test]
fn notes_add_update_delete_validate_targets_and_audit() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-A", "Alpha");
    insert_draft(&conn, 10, "S3-A");
    // An agenda artifact is not a valid draft target.
    conn.execute(
        "INSERT INTO artifact(id, kind, logical_path, filename, tdoc_number, \
                              source_kind, status) \
         VALUES (11, 'agenda', 'Inbox/agenda.htm', 'agenda.htm', 'S3-A', 'ftp', 'present')",
        [],
    )
    .expect("insert agenda artifact");

    let created = add_note(
        &conn,
        "tdoc",
        "S3-A",
        "Support this CR.",
        Some("alice"),
        "user",
        at("2026-10-16T13:00:00.123456Z"),
    )
    .expect("add tdoc note");
    assert_eq!(created.id, 1);
    assert_eq!(created.target_kind, "tdoc");
    assert_eq!(created.target_ref, "S3-A");
    assert_eq!(created.body, "Support this CR.");
    assert_eq!(created.author.as_deref(), Some("alice"));
    assert_eq!(created.source, "user");
    assert_eq!(created.created_at, "2026-10-16T13:00:00.123Z");
    assert_eq!(created.updated_at, "2026-10-16T13:00:00.123Z");

    let draft_note = add_note(
        &conn,
        "draft",
        "10",
        "Draft note.",
        None,
        "user",
        at("2026-10-16T13:01:00Z"),
    )
    .expect("add draft note");
    assert_eq!(draft_note.id, 2);
    assert_eq!(draft_note.target_kind, "draft");
    assert_eq!(draft_note.target_ref, "10");
    assert_eq!(draft_note.author, None);

    // Persisted rows are visible through the S6-20 read models.
    {
        let reader = meeting.connect_read_only();
        let tdoc = get_tdoc(&reader, "S3-A").expect("read tdoc");
        assert_eq!(tdoc.notes_count, 1);
        assert_eq!(tdoc.notes, vec![created.clone()]);
        let draft = get_draft(&reader, 10).expect("read draft");
        assert_eq!(draft.notes, vec![draft_note.clone()]);
    }

    let base_notes = count(&conn, "SELECT COUNT(*) FROM note");
    let base_actions = count(&conn, "SELECT COUNT(*) FROM user_action");
    assert!(matches!(
        add_note(
            &conn,
            "tdoc",
            "S3-A",
            "   ",
            None,
            "user",
            at("2026-10-16T14:00:00Z")
        ),
        Err(MutationError::EmptyNoteBody)
    ));
    assert!(matches!(
        add_note(
            &conn,
            "tdoc",
            "S3-MISSING",
            "Nope",
            None,
            "user",
            at("2026-10-16T14:00:00Z")
        ),
        Err(MutationError::NotFound {
            kind: "tdoc",
            ref id
        }) if id == "S3-MISSING"
    ));
    assert!(matches!(
        add_note(
            &conn,
            "draft",
            "9999",
            "Nope",
            None,
            "user",
            at("2026-10-16T14:00:00Z")
        ),
        Err(MutationError::NotFound {
            kind: "draft",
            ref id
        }) if id == "9999"
    ));
    assert!(matches!(
        add_note(
            &conn,
            "draft",
            "not-an-id",
            "Nope",
            None,
            "user",
            at("2026-10-16T14:00:00Z")
        ),
        Err(MutationError::InvalidTargetRef {
            ref target_kind,
            ref target_ref,
        }) if target_kind == "draft" && target_ref == "not-an-id"
    ));
    assert!(matches!(
        add_note(
            &conn,
            "draft",
            "11",
            "Nope",
            None,
            "user",
            at("2026-10-16T14:00:00Z")
        ),
        Err(MutationError::NotFound {
            kind: "draft",
            ref id
        }) if id == "11"
    ));
    assert!(matches!(
        add_note(
            &conn,
            "agenda",
            "S3-A",
            "Nope",
            None,
            "user",
            at("2026-10-16T14:00:00Z")
        ),
        Err(MutationError::InvalidTargetKind { ref target_kind }) if target_kind == "agenda"
    ));
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM note"), base_notes);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM user_action"),
        base_actions
    );

    // Update: edited body, microsecond legacy updated_at, millisecond audit.
    let updated = update_note(
        &conn,
        1,
        Some("Edited body."),
        at("2026-10-16T14:00:00.654321Z"),
    )
    .expect("update note");
    assert_eq!(updated.id, 1);
    assert_eq!(updated.body, "Edited body.");
    assert_eq!(updated.created_at, "2026-10-16T13:00:00.123Z");
    assert_eq!(updated.updated_at, "2026-10-16T14:00:00.654321Z");

    // None is the legacy no-op: no timestamp or action change.
    let actions_after_update = count(&conn, "SELECT COUNT(*) FROM user_action");
    let unchanged =
        update_note(&conn, 1, None, at("2026-10-16T14:30:00Z")).expect("no-op note update");
    assert_eq!(unchanged, updated);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM user_action"),
        actions_after_update
    );
    assert!(matches!(
        update_note(&conn, 1, Some("   "), at("2026-10-16T14:31:00Z")),
        Err(MutationError::EmptyNoteBody)
    ));
    assert!(matches!(
        update_note(&conn, 9999, Some("Nope"), at("2026-10-16T14:32:00Z")),
        Err(MutationError::NotFound {
            kind: "note",
            ref id
        }) if id == "9999"
    ));

    // Delete removes the row and logs the old body as detail.
    delete_note(&conn, 2, at("2026-10-16T15:00:00Z")).expect("delete draft note");
    {
        let reader = meeting.connect_read_only();
        let draft = get_draft(&reader, 10).expect("read draft after delete");
        assert!(draft.notes.is_empty());
        let tdoc = get_tdoc(&reader, "S3-A").expect("read tdoc after delete");
        assert_eq!(tdoc.notes[0].body, "Edited body.");
        assert_eq!(tdoc.notes_count, 1);
    }
    let actions_after_delete = count(&conn, "SELECT COUNT(*) FROM user_action");
    assert!(matches!(
        delete_note(&conn, 2, at("2026-10-16T15:01:00Z")),
        Err(MutationError::NotFound {
            kind: "note",
            ref id
        }) if id == "2"
    ));
    assert!(matches!(
        update_note(&conn, 2, Some("Nope"), at("2026-10-16T15:02:00Z")),
        Err(MutationError::NotFound {
            kind: "note",
            ref id
        }) if id == "2"
    ));
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM user_action"),
        actions_after_delete
    );

    // Shared audit helper works standalone and is visible via S6-22.
    let helper_id = record_user_action(
        &conn,
        "manual_check",
        Some("tdoc"),
        Some("S3-A"),
        Some("checked"),
        at("2026-10-16T16:00:00Z"),
    )
    .expect("record user action");
    assert!(helper_id > 0);

    let actions = user_actions(
        &meeting.db(),
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query user actions");
    assert_eq!(
        actions
            .iter()
            .map(|action| {
                (
                    action.action.as_str(),
                    action.target_kind.as_deref(),
                    action.target_ref.as_deref(),
                    action.detail.as_deref(),
                    action.created_at.as_deref(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (
                "note_created",
                Some("tdoc"),
                Some("S3-A"),
                Some("Support this CR."),
                Some("2026-10-16T13:00:00.123Z"),
            ),
            (
                "note_created",
                Some("draft"),
                Some("10"),
                Some("Draft note."),
                Some("2026-10-16T13:01:00.000Z"),
            ),
            (
                "note_updated",
                Some("tdoc"),
                Some("S3-A"),
                Some("Edited body."),
                Some("2026-10-16T14:00:00.654Z"),
            ),
            (
                "note_deleted",
                Some("draft"),
                Some("10"),
                Some("Draft note."),
                Some("2026-10-16T15:00:00.000Z"),
            ),
            (
                "manual_check",
                Some("tdoc"),
                Some("S3-A"),
                Some("checked"),
                Some("2026-10-16T16:00:00.000Z"),
            ),
        ]
    );
}

// ---------------------------------------------------------------------------
// Node status and hidden flags
// ---------------------------------------------------------------------------

#[test]
fn node_status_set_upsert_clear_and_validation() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-A", "Alpha");
    insert_draft(&conn, 10, "S3-A");

    assert_eq!(
        set_node_status(
            &conn,
            "tdoc",
            "S3-A",
            Some(NodeStatus::Support),
            at("2026-10-16T13:00:00.123456Z")
        )
        .expect("set status"),
        Some(NodeStatus::Support)
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM node_status"), 1);
    let (status, updated_at): (String, String) = conn
        .query_row(
            "SELECT status, updated_at FROM node_status \
             WHERE target_kind = 'tdoc' AND target_ref = 'S3-A'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read status row");
    assert_eq!(status, "Support");
    assert_eq!(updated_at, "2026-10-16T13:00:00.123Z");

    let reader = meeting.connect_read_only();
    assert_eq!(
        get_tdoc(&reader, "S3-A")
            .expect("read tdoc")
            .node_status
            .as_deref(),
        Some("Support")
    );
    drop(reader);

    // Upsert replaces status and timestamp without adding a row.
    assert_eq!(
        set_node_status(
            &conn,
            "tdoc",
            "S3-A",
            Some(NodeStatus::Object),
            at("2026-10-16T13:30:00Z")
        )
        .expect("upsert status"),
        Some(NodeStatus::Object)
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM node_status"), 1);
    let (status, updated_at): (String, String) = conn
        .query_row(
            "SELECT status, updated_at FROM node_status \
             WHERE target_kind = 'tdoc' AND target_ref = 'S3-A'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read status row");
    assert_eq!(status, "Object");
    assert_eq!(updated_at, "2026-10-16T13:30:00.000Z");
    let reader = meeting.connect_read_only();
    assert_eq!(
        get_tdoc(&reader, "S3-A")
            .expect("read tdoc")
            .node_status
            .as_deref(),
        Some("Object")
    );
    drop(reader);

    // Draft targets use their artifact id string.
    assert_eq!(
        set_node_status(
            &conn,
            "draft",
            "10",
            Some(NodeStatus::Clarify),
            at("2026-10-16T13:40:00Z")
        )
        .expect("set draft status"),
        Some(NodeStatus::Clarify)
    );
    let reader = meeting.connect_read_only();
    assert_eq!(
        get_draft(&reader, 10)
            .expect("read draft")
            .node_status
            .as_deref(),
        Some("Clarify")
    );
    drop(reader);

    // Clear removes the row; repeating clear is a no-op data-wise and audited.
    assert_eq!(
        set_node_status(&conn, "tdoc", "S3-A", None, at("2026-10-16T14:00:00Z"))
            .expect("clear status"),
        None
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM node_status \
             WHERE target_kind = 'tdoc' AND target_ref = 'S3-A'"
        ),
        0
    );
    assert_eq!(
        set_node_status(&conn, "tdoc", "S3-A", None, at("2026-10-16T14:05:00Z"))
            .expect("clear status again"),
        None
    );

    let actions_before_errors = count(&conn, "SELECT COUNT(*) FROM user_action");
    assert!(matches!(
        set_node_status(
            &conn,
            "tdoc",
            "S3-MISSING",
            Some(NodeStatus::Support),
            at("2026-10-16T14:10:00Z")
        ),
        Err(MutationError::NotFound {
            kind: "tdoc",
            ref id
        }) if id == "S3-MISSING"
    ));
    assert!(matches!(
        set_node_status(
            &conn,
            "draft",
            "missing",
            Some(NodeStatus::Support),
            at("2026-10-16T14:10:00Z")
        ),
        Err(MutationError::InvalidTargetRef { .. })
    ));
    assert!(matches!(
        set_node_status(
            &conn,
            "draft",
            "999",
            Some(NodeStatus::Support),
            at("2026-10-16T14:10:00Z")
        ),
        Err(MutationError::NotFound {
            kind: "draft",
            ref id
        }) if id == "999"
    ));
    assert!(matches!(
        set_node_status(
            &conn,
            "agenda",
            "S3-A",
            Some(NodeStatus::Support),
            at("2026-10-16T14:10:00Z")
        ),
        Err(MutationError::InvalidTargetKind { .. })
    ));
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM user_action"),
        actions_before_errors
    );

    // Status enum parsing/serde matches the legacy spellings exactly.
    for status in NodeStatus::ALL {
        assert_eq!(
            NodeStatus::parse(status.as_str()).expect("parse valid status"),
            status
        );
        assert_eq!(
            status.as_str().parse::<NodeStatus>().expect("FromStr"),
            status
        );
        assert_eq!(
            serde_json::to_string(&status).expect("serialize status"),
            format!("\"{}\"", status.as_str())
        );
        let parsed: NodeStatus =
            serde_json::from_str(&format!("\"{}\"", status.as_str())).expect("deserialize");
        assert_eq!(parsed, status);
        assert_eq!(status.to_string(), status.as_str());
    }
    assert!(matches!(
        NodeStatus::parse("support"),
        Err(MutationError::InvalidStatus { ref status }) if status == "support"
    ));
    assert!(serde_json::from_str::<NodeStatus>("\"Maybe\"").is_err());

    let actions = user_actions(
        &meeting.db(),
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query actions");
    assert_eq!(
        actions
            .iter()
            .map(|action| {
                (
                    action.action.as_str(),
                    action.target_kind.as_deref(),
                    action.target_ref.as_deref(),
                    action.detail.as_deref(),
                    action.created_at.as_deref(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (
                "status_set",
                Some("tdoc"),
                Some("S3-A"),
                Some("Support"),
                Some("2026-10-16T13:00:00.123Z"),
            ),
            (
                "status_set",
                Some("tdoc"),
                Some("S3-A"),
                Some("Object"),
                Some("2026-10-16T13:30:00.000Z"),
            ),
            (
                "status_set",
                Some("draft"),
                Some("10"),
                Some("Clarify"),
                Some("2026-10-16T13:40:00.000Z"),
            ),
            (
                "status_cleared",
                Some("tdoc"),
                Some("S3-A"),
                None,
                Some("2026-10-16T14:00:00.000Z"),
            ),
            (
                "status_cleared",
                Some("tdoc"),
                Some("S3-A"),
                None,
                Some("2026-10-16T14:05:00.000Z"),
            ),
        ]
    );
}

#[test]
fn node_hidden_upserts_deletes_and_validates() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-A", "Alpha");
    insert_draft(&conn, 10, "S3-A");

    assert!(
        set_node_hidden(&conn, "tdoc", "S3-A", true, at("2026-10-16T13:00:00.123Z"))
            .expect("hide tdoc")
    );
    let hidden_at: String = conn
        .query_row(
            "SELECT hidden_at FROM hidden_node \
             WHERE target_kind = 'tdoc' AND target_ref = 'S3-A'",
            [],
            |row| row.get(0),
        )
        .expect("read hidden_at");
    assert_eq!(hidden_at, "2026-10-16T13:00:00.123Z");
    let reader = meeting.connect_read_only();
    assert!(get_tdoc(&reader, "S3-A").expect("read tdoc").is_hidden);
    drop(reader);

    // Hiding again refreshes hidden_at without duplicating the row.
    assert!(
        set_node_hidden(&conn, "tdoc", "S3-A", true, at("2026-10-16T13:15:00Z"))
            .expect("hide tdoc again")
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM hidden_node"), 1);
    let hidden_at: String = conn
        .query_row(
            "SELECT hidden_at FROM hidden_node \
             WHERE target_kind = 'tdoc' AND target_ref = 'S3-A'",
            [],
            |row| row.get(0),
        )
        .expect("read refreshed hidden_at");
    assert_eq!(hidden_at, "2026-10-16T13:15:00.000Z");

    assert!(
        set_node_hidden(&conn, "draft", "10", true, at("2026-10-16T13:20:00Z"))
            .expect("hide draft")
    );
    let reader = meeting.connect_read_only();
    assert!(get_draft(&reader, 10).expect("read draft").is_hidden);
    drop(reader);

    assert!(
        !set_node_hidden(&conn, "tdoc", "S3-A", false, at("2026-10-16T14:00:00Z"))
            .expect("show tdoc")
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM hidden_node \
             WHERE target_kind = 'tdoc' AND target_ref = 'S3-A'"
        ),
        0
    );
    let reader = meeting.connect_read_only();
    assert!(!get_tdoc(&reader, "S3-A").expect("read tdoc").is_hidden);
    drop(reader);

    // Showing an already-shown node is idempotent but still audited.
    assert!(
        !set_node_hidden(&conn, "tdoc", "S3-A", false, at("2026-10-16T14:05:00Z"))
            .expect("show tdoc again")
    );

    let actions_before_errors = count(&conn, "SELECT COUNT(*) FROM user_action");
    assert!(matches!(
        set_node_hidden(
            &conn,
            "tdoc",
            "S3-MISSING",
            true,
            at("2026-10-16T14:10:00Z")
        ),
        Err(MutationError::NotFound {
            kind: "tdoc",
            ref id
        }) if id == "S3-MISSING"
    ));
    assert!(matches!(
        set_node_hidden(
            &conn,
            "draft",
            "not-an-id",
            true,
            at("2026-10-16T14:10:00Z")
        ),
        Err(MutationError::InvalidTargetRef { .. })
    ));
    assert!(matches!(
        set_node_hidden(&conn, "draft", "999", true, at("2026-10-16T14:10:00Z")),
        Err(MutationError::NotFound {
            kind: "draft",
            ref id
        }) if id == "999"
    ));
    assert!(matches!(
        set_node_hidden(&conn, "agenda", "S3-A", true, at("2026-10-16T14:10:00Z")),
        Err(MutationError::InvalidTargetKind { .. })
    ));
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM user_action"),
        actions_before_errors
    );

    let actions = user_actions(
        &meeting.db(),
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query actions");
    assert_eq!(
        actions
            .iter()
            .map(|action| {
                (
                    action.action.as_str(),
                    action.target_kind.as_deref(),
                    action.target_ref.as_deref(),
                    action.detail.as_deref(),
                    action.created_at.as_deref(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (
                "node_hidden",
                Some("tdoc"),
                Some("S3-A"),
                None,
                Some("2026-10-16T13:00:00.123Z"),
            ),
            (
                "node_hidden",
                Some("tdoc"),
                Some("S3-A"),
                None,
                Some("2026-10-16T13:15:00.000Z"),
            ),
            (
                "node_hidden",
                Some("draft"),
                Some("10"),
                None,
                Some("2026-10-16T13:20:00.000Z"),
            ),
            (
                "node_shown",
                Some("tdoc"),
                Some("S3-A"),
                None,
                Some("2026-10-16T14:00:00.000Z"),
            ),
            (
                "node_shown",
                Some("tdoc"),
                Some("S3-A"),
                None,
                Some("2026-10-16T14:05:00.000Z"),
            ),
        ]
    );
}

// ---------------------------------------------------------------------------
// Notification seen
// ---------------------------------------------------------------------------

#[test]
fn notification_seen_is_trimmed_idempotent_and_updates_notification_flags() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    conn.execute_batch(
        "INSERT INTO tdoc(tdoc_number, title, first_seen_at, last_seen_at, is_tracked) \
             VALUES ('S3-T', 'Tracked', '2026-10-16T12:00:00.000Z', \
                     '2026-10-16T12:00:00.000Z', 1), \
                    ('S3-O', 'Other', '2026-10-16T12:00:00.000Z', \
                     '2026-10-16T12:00:00.000Z', 0); \
         INSERT INTO tracked_tdoc(tdoc_number, added_at, added_by, origin) \
             VALUES ('S3-T', '2026-10-16T12:00:00.000Z', 'user', 'manual'); \
         INSERT INTO assertion(subject_kind, subject_ref, predicate, object_kind, \
                               object_ref, source, confidence, verified, active, muted, \
                               observed_at) \
             VALUES ('tdoc', 'S3-O', 'revision_of', 'tdoc', 'S3-T', 'agenda', \
                     1.0, 1, 1, 0, '2026-10-16T12:00:00.000Z'); \
         INSERT INTO assertion(subject_kind, subject_ref, predicate, value, \
                               source, confidence, verified, active, muted, observed_at) \
             VALUES ('tdoc', 'S3-T', 'decision', 'agreed', 'agenda', 1.0, 1, 1, 0, \
                     '2026-10-16T13:00:00.000Z'); \
         INSERT INTO artifact(kind, logical_path, filename, tdoc_number, \
                              first_seen_at, last_seen_at, source_kind, status) \
             VALUES ('working_draft', 'Inbox/Drafts/new.docx', 'new.docx', 'S3-T', \
                     '2026-10-16T13:00:00.000Z', '2026-10-16T13:00:00.000Z', \
                     'ftp', 'remote');",
    )
    .expect("seed notification fixture");
    let decision_id: i64 = conn
        .query_row(
            "SELECT id FROM assertion WHERE predicate = 'decision'",
            [],
            |row| row.get(0),
        )
        .expect("read decision id");
    let decision_ref = format!("decision-{decision_id}");

    let items =
        notifications(&meeting.db(), &NotificationQuery::legacy()).expect("initial notifications");
    assert_eq!(items.len(), 3);
    let lineage_ref = "S3-O-S3-T-revision_of".to_owned();
    let artifact_ref = "Inbox/Drafts/new.docx".to_owned();
    assert!(items.iter().any(|item| item.reference == lineage_ref));
    assert!(items.iter().any(|item| item.reference == artifact_ref));
    assert!(items.iter().any(|item| item.reference == decision_ref));
    assert!(items.iter().all(|item| !item.seen));

    // Duplicate, padded, empty and whitespace-only refs collapse to two.
    let refs = vec![
        lineage_ref.clone(),
        format!("  {lineage_ref}  "),
        artifact_ref.clone(),
        String::new(),
        "   ".to_owned(),
    ];
    assert_eq!(
        mark_notifications_seen(&conn, &refs, at("2026-10-16T14:00:00.250000Z"))
            .expect("mark seen"),
        2
    );
    let seen_rows: Vec<(String, String)> = conn
        .prepare("SELECT ref, seen_at FROM notification_seen ORDER BY ref")
        .expect("prepare seen query")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query seen")
        .collect::<rusqlite::Result<_>>()
        .expect("collect seen");
    assert_eq!(
        seen_rows,
        vec![
            (artifact_ref.clone(), "2026-10-16T14:00:00.250Z".to_owned()),
            (lineage_ref.clone(), "2026-10-16T14:00:00.250Z".to_owned()),
        ]
    );
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM user_action"),
        0,
        "legacy mark_notifications_seen does not write an audit row"
    );

    let updated =
        notifications(&meeting.db(), &NotificationQuery::legacy()).expect("updated notifications");
    let seen_by_ref = updated
        .iter()
        .map(|item| (item.reference.as_str(), item.seen))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(seen_by_ref.get(lineage_ref.as_str()), Some(&true));
    assert_eq!(seen_by_ref.get(artifact_ref.as_str()), Some(&true));
    assert_eq!(seen_by_ref.get(decision_ref.as_str()), Some(&false));

    let unseen = notifications(
        &meeting.db(),
        &NotificationQuery {
            limit: 100,
            only_unseen: true,
        },
    )
    .expect("unseen notifications");
    assert_eq!(unseen.len(), 1);
    assert_eq!(unseen[0].reference, decision_ref);

    // Repeating the same refs is idempotent: existing seen_at is unchanged.
    assert_eq!(
        mark_notifications_seen(&conn, &refs, at("2026-10-16T15:00:00Z")).expect("mark seen again"),
        2
    );
    let seen_at: String = conn
        .query_row(
            "SELECT seen_at FROM notification_seen WHERE ref = ?",
            [&lineage_ref],
            |row| row.get(0),
        )
        .expect("read original seen_at");
    assert_eq!(seen_at, "2026-10-16T14:00:00.250Z");

    // A padded new ref is stored trimmed and existing rows stay untouched.
    let second = vec![
        format!(" {decision_ref} "),
        artifact_ref.clone(),
        " ".to_owned(),
    ];
    assert_eq!(
        mark_notifications_seen(&conn, &second, at("2026-10-16T15:00:00Z"))
            .expect("mark decision seen"),
        2
    );
    let seen_rows: Vec<(String, String)> = conn
        .prepare("SELECT ref, seen_at FROM notification_seen ORDER BY ref")
        .expect("prepare seen query")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query seen")
        .collect::<rusqlite::Result<_>>()
        .expect("collect seen");
    assert_eq!(
        seen_rows,
        vec![
            (artifact_ref, "2026-10-16T14:00:00.250Z".to_owned()),
            (lineage_ref, "2026-10-16T14:00:00.250Z".to_owned()),
            (decision_ref, "2026-10-16T15:00:00.000Z".to_owned()),
        ]
    );

    // Empty or whitespace-only input records nothing and returns zero.
    assert_eq!(
        mark_notifications_seen(&conn, &[], at("2026-10-16T16:00:00Z")).expect("empty refs"),
        0
    );
    assert_eq!(
        mark_notifications_seen(
            &conn,
            &[" ".to_owned(), "\t".to_owned()],
            at("2026-10-16T16:00:00Z")
        )
        .expect("blank refs"),
        0
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM notification_seen"), 3);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 0);
}

// ---------------------------------------------------------------------------
// Transactions and auditing atomicity
// ---------------------------------------------------------------------------

#[test]
fn mutation_and_audit_roll_back_together_on_failure() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-A", "Alpha");
    insert_tdoc(&conn, "S3-B", "Beta");
    insert_edge(
        &conn,
        "S3-B",
        "S3-A",
        "revision_of",
        true,
        false,
        "2026-10-16T12:00:00.000Z",
    );
    insert_draft(&conn, 10, "S3-A");

    conn.execute_batch(
        "CREATE TRIGGER fail_user_action BEFORE INSERT ON user_action \
         BEGIN SELECT RAISE(ABORT, 'audit failure'); END;",
    )
    .expect("create failing audit trigger");

    let error = set_tracked(&conn, "S3-A", true, at("2026-10-16T13:00:00Z"))
        .expect_err("tracking must fail when audit insert fails");
    assert!(matches!(error, MutationError::Sqlite(_)));
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM tdoc WHERE is_tracked = 1"),
        0,
        "tracked flags must roll back"
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM tracked_tdoc"), 0);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 0);

    assert!(matches!(
        add_note(
            &conn,
            "tdoc",
            "S3-A",
            "Should roll back.",
            None,
            "user",
            at("2026-10-16T13:01:00Z")
        ),
        Err(MutationError::Sqlite(_))
    ));
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM note"), 0);

    assert!(matches!(
        set_node_status(
            &conn,
            "tdoc",
            "S3-A",
            Some(NodeStatus::Support),
            at("2026-10-16T13:02:00Z")
        ),
        Err(MutationError::Sqlite(_))
    ));
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM node_status"), 0);

    assert!(matches!(
        set_node_hidden(&conn, "tdoc", "S3-A", true, at("2026-10-16T13:03:00Z")),
        Err(MutationError::Sqlite(_))
    ));
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM hidden_node"), 0);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 0);

    // Prepare an existing note while audit writes work, then verify update and
    // delete also roll back when the audit insert fails.
    conn.execute_batch("DROP TRIGGER fail_user_action;")
        .expect("drop trigger");
    let note = add_note(
        &conn,
        "tdoc",
        "S3-A",
        "Original body.",
        None,
        "user",
        at("2026-10-16T13:04:00Z"),
    )
    .expect("add note before failure");
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 1);
    conn.execute_batch(
        "CREATE TRIGGER fail_user_action BEFORE INSERT ON user_action \
         BEGIN SELECT RAISE(ABORT, 'audit failure'); END;",
    )
    .expect("recreate failing audit trigger");

    assert!(matches!(
        update_note(&conn, note.id, Some("Edited."), at("2026-10-16T13:05:00Z")),
        Err(MutationError::Sqlite(_))
    ));
    let (body, updated_at): (String, String) = conn
        .query_row(
            "SELECT body, updated_at FROM note WHERE id = ?",
            [note.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read rolled back note");
    assert_eq!(body, "Original body.");
    assert_eq!(updated_at, "2026-10-16T13:04:00.000Z");

    assert!(matches!(
        delete_note(&conn, note.id, at("2026-10-16T13:06:00Z")),
        Err(MutationError::Sqlite(_))
    ));
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM note"), 1);
    assert!(matches!(
        record_user_action(
            &conn,
            "manual",
            None,
            None,
            None,
            at("2026-10-16T13:07:00Z")
        ),
        Err(MutationError::Sqlite(_))
    ));
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 1);

    // With the trigger removed mutations commit again.
    conn.execute_batch("DROP TRIGGER fail_user_action;")
        .expect("drop trigger again");
    set_tracked(&conn, "S3-A", true, at("2026-10-16T13:08:00Z")).expect("track after fix");
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM tracked_tdoc"),
        2,
        "component A-B must be committed"
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 2);
}

#[test]
fn nested_savepoints_respect_caller_transaction() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-A", "Alpha");

    conn.execute_batch("BEGIN")
        .expect("begin outer transaction");
    add_note(
        &conn,
        "tdoc",
        "S3-A",
        "Nested note.",
        None,
        "user",
        at("2026-10-16T13:00:00Z"),
    )
    .expect("add note inside outer transaction");
    set_tracked(&conn, "S3-A", true, at("2026-10-16T13:01:00Z"))
        .expect("track inside outer transaction");
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM note"), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM tracked_tdoc"), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 2);
    conn.execute_batch("ROLLBACK")
        .expect("rollback outer transaction");

    assert_eq!(count(&conn, "SELECT COUNT(*) FROM note"), 0);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM tracked_tdoc"), 0);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 0);

    // After the outer rollback a mutation commits on its own again.
    add_note(
        &conn,
        "tdoc",
        "S3-A",
        "Committed note.",
        None,
        "user",
        at("2026-10-16T13:02:00Z"),
    )
    .expect("add note after rollback");
    let reader = meeting.connect_read_only();
    let tdoc = get_tdoc(&reader, "S3-A").expect("read tdoc");
    assert_eq!(tdoc.notes_count, 1);
    assert_eq!(tdoc.notes[0].body, "Committed note.");
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM user_action"), 1);
}
