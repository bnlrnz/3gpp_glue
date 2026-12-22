//! Offline tests for Mirko manual assertions, assertion state, conflict
//! resolution and discovery promotion (S6-24).
//!
//! Uses a synthetic v7 database built through the real embedded migrations and
//! the committed synthetic agenda fixture; no real data or network is used.

mod support;

use std::fmt::Debug;

use chrono::{DateTime, Utc};
use glue_meetings::ingest::agenda::{AgendaIngestor, IngestOptions};
use glue_meetings::policy::SessionPolicy;
use glue_meetings::repository::assertions::{
    add_assertion, get_assertion, get_conflict, list_assertions, list_conflicts, promote_discovery,
    resolve_conflict, set_assertion_state, AddAssertionResult, Assertion, AssertionError,
    AssertionListQuery, AssertionStatePatch, Conflict, ConflictResolutionKind, NewAssertion,
    PromoteDiscoveryRequest, PromotionResult, ResolveConflictRequest, ACTION_ASSERTION_CREATED,
    ACTION_ASSERTION_PROMOTED, ACTION_ASSERTION_UPDATED, ACTION_CONFLICT_RESOLVED,
};
use glue_meetings::repository::collab::{
    discovery, user_actions, DiscoveryKind, DiscoveryQuery, UserAction, UserActionOrder,
    UserActionQuery,
};
use glue_meetings::repository::tdocs::get_tdoc;
use rusqlite::{params, Connection};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use support::{read_fixture_bytes, SyntheticMeetingDb};

fn at(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn assert_deterministic<T>(items: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let first = serde_json::to_string(items).expect("serialize");
    let second = serde_json::to_string(items).expect("serialize again");
    assert_eq!(first, second, "serde output must be deterministic");
    let round_trip: T = serde_json::from_str(&first).expect("deserialize");
    assert_eq!(&round_trip, items, "serde round trip must preserve data");
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .expect("count rows")
}

fn list_authored_actions(meeting: &SyntheticMeetingDb, target_kind: &str) -> Vec<UserAction> {
    user_actions(
        &meeting.db(),
        &UserActionQuery {
            target_kind: Some(target_kind.to_owned()),
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query user actions")
}

fn all_actions(meeting: &SyntheticMeetingDb) -> Vec<UserAction> {
    user_actions(
        &meeting.db(),
        &UserActionQuery {
            order: UserActionOrder::OldestFirst,
            ..UserActionQuery::default()
        },
    )
    .expect("query user actions")
}

fn insert_tdoc_full(
    conn: &Connection,
    number: &str,
    decision: Option<&str>,
    state_source: Option<&str>,
    is_provisional: bool,
    raw_meta: Option<&str>,
) {
    conn.execute(
        "INSERT INTO tdoc( \
             tdoc_number, title, decision, state_source, first_seen_at, last_seen_at, \
             is_tracked, is_provisional, raw_meta \
         ) VALUES (?1, ?2, ?3, ?4, '2026-10-16T12:00:00.000Z', \
                   '2026-10-16T12:00:00.000Z', 0, ?5, ?6)",
        params![
            number,
            format!("Title {number}"),
            decision,
            state_source,
            if is_provisional { 1 } else { 0 },
            raw_meta
        ],
    )
    .expect("insert synthetic tdoc");
}

fn insert_tdoc(conn: &Connection, number: &str) {
    insert_tdoc_full(conn, number, None, None, false, None);
}

struct SeedAssertion<'a> {
    subject: &'a str,
    predicate: &'a str,
    object_kind: Option<&'a str>,
    object_ref: Option<&'a str>,
    value: Option<&'a str>,
    source: &'a str,
    confidence: f64,
    verified: bool,
    active: bool,
    muted: bool,
    observed_at: &'a str,
    detail: Option<&'a str>,
}

fn seed_assertion(conn: &Connection, seed: SeedAssertion<'_>) -> i64 {
    conn.execute(
        "INSERT INTO assertion( \
             subject_kind, subject_ref, predicate, object_kind, object_ref, value, \
             source, source_ref, confidence, verified, active, muted, observed_at, detail \
         ) VALUES ('tdoc', ?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            seed.subject,
            seed.predicate,
            seed.object_kind,
            seed.object_ref,
            seed.value,
            seed.source,
            seed.confidence,
            if seed.verified { 1 } else { 0 },
            if seed.active { 1 } else { 0 },
            if seed.muted { 1 } else { 0 },
            seed.observed_at,
            seed.detail
        ],
    )
    .expect("insert synthetic assertion");
    conn.last_insert_rowid()
}

fn insert_html_assertion(
    conn: &Connection,
    subject: &str,
    predicate: &str,
    object_ref: Option<&str>,
    value: Option<&str>,
) -> i64 {
    seed_assertion(
        conn,
        SeedAssertion {
            subject,
            predicate,
            object_kind: object_ref.map(|_| "tdoc"),
            object_ref,
            value,
            source: "html",
            confidence: 1.0,
            verified: true,
            active: true,
            muted: false,
            observed_at: "2026-10-16T10:00:00.000000Z",
            detail: None,
        },
    )
}

fn insert_user_decision(conn: &Connection, subject: &str, value: &str) -> i64 {
    seed_assertion(
        conn,
        SeedAssertion {
            subject,
            predicate: "decision",
            object_kind: None,
            object_ref: None,
            value: Some(value),
            source: "user",
            confidence: 0.5,
            verified: false,
            active: true,
            muted: false,
            observed_at: "2026-10-16T10:01:00.000000Z",
            detail: None,
        },
    )
}

fn insert_conflict(
    conn: &Connection,
    predicate: &str,
    subject_ref: &str,
    assertion_ids: &str,
) -> i64 {
    conn.execute(
        "INSERT INTO conflict(predicate, subject_ref, assertion_ids, status, created_at) \
         VALUES (?1, ?2, ?3, 'open', '2026-10-16T10:00:00.000000Z')",
        params![predicate, subject_ref, assertion_ids],
    )
    .expect("insert synthetic conflict");
    conn.last_insert_rowid()
}

fn expect_error<T: Debug>(result: Result<T, AssertionError>) -> AssertionError {
    match result {
        Ok(value) => panic!("expected an error, got {value:?}"),
        Err(error) => error,
    }
}

// ---------------------------------------------------------------------------
// Manual assertions
// ---------------------------------------------------------------------------

#[test]
fn manual_decision_agreeing_with_html_is_verified_and_audited() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-264202");
    let html_id = insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let now = at("2026-10-16T13:00:00.123456Z");
    let input = NewAssertion {
        subject_ref: "S3-264202".to_owned(),
        predicate: "decision".to_owned(),
        value: Some("agreed".to_owned()),
        detail: Some("my read".to_owned()),
        confidence: 0.8,
        ..NewAssertion::default()
    };

    let result = add_assertion(&conn, &input, now).expect("add manual assertion");
    assert!(result.created);
    assert!(result.conflict.is_none());
    let assertion = &result.assertion;
    assert_eq!(assertion.id, html_id + 1);
    assert_eq!(assertion.subject_kind, "tdoc");
    assert_eq!(assertion.subject_ref, "S3-264202");
    assert_eq!(assertion.predicate, "decision");
    assert_eq!(assertion.object_kind, None);
    assert_eq!(assertion.object_ref, None);
    assert_eq!(assertion.value.as_deref(), Some("agreed"));
    assert_eq!(assertion.source, "user");
    assert_eq!(assertion.source_ref, None);
    assert_eq!(assertion.confidence, 0.8);
    assert!(assertion.verified);
    assert!(assertion.active);
    assert!(!assertion.muted);
    assert_eq!(assertion.superseded_by, None);
    assert_eq!(assertion.observed_at, "2026-10-16T13:00:00.123456Z");
    assert_eq!(assertion.detail, Some(json!("my read")));
    assert_deterministic(&result);

    assert!(list_conflicts(&conn, Some("open"))
        .expect("open conflicts")
        .is_empty());
    let user_rows = list_assertions(
        &conn,
        &AssertionListQuery {
            source: Some("user".to_owned()),
            ..AssertionListQuery::default()
        },
    )
    .expect("list user assertions");
    assert_eq!(user_rows, vec![assertion.clone()]);

    let actions = list_authored_actions(&meeting, "tdoc");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action, ACTION_ASSERTION_CREATED);
    assert_eq!(actions[0].target_kind.as_deref(), Some("tdoc"));
    assert_eq!(actions[0].target_ref.as_deref(), Some("S3-264202"));
    assert_eq!(actions[0].detail.as_deref(), Some("decision"));
}

#[test]
fn manual_decision_disagreeing_with_html_opens_conflict_and_deduplicates() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-264202");
    let html_id = insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let now = at("2026-10-16T13:00:00.123456Z");
    let input = NewAssertion {
        subject_ref: "S3-264202".to_owned(),
        predicate: "decision".to_owned(),
        value: Some("revised".to_owned()),
        detail: Some("my read".to_owned()),
        ..NewAssertion::default()
    };

    let first = add_assertion(&conn, &input, now).expect("add manual assertion");
    assert!(first.created);
    let user_id = first.assertion.id;
    let conflict = first.conflict.clone().expect("conflict");
    assert_eq!(conflict.predicate, "decision");
    assert_eq!(conflict.subject_ref, "S3-264202");
    assert_eq!(conflict.status, "open");
    assert_eq!(conflict.resolution, None);
    assert_eq!(conflict.resolved_at, None);
    assert_eq!(conflict.created_at, "2026-10-16T13:00:00.123456Z");
    assert_eq!(conflict.assertions.len(), 2);
    let sources: Vec<&str> = conflict
        .assertions
        .iter()
        .map(|a| a.source.as_str())
        .collect();
    assert_eq!(sources, vec!["html", "user"]);
    assert_eq!(conflict.assertions[0].id, html_id);
    assert_eq!(conflict.assertions[1].id, user_id);
    assert_eq!(
        get_conflict(&conn, conflict.id).expect("get conflict"),
        conflict
    );
    assert_eq!(
        list_conflicts(&conn, Some("open")).unwrap(),
        vec![conflict.clone()]
    );
    assert!(list_conflicts(&conn, Some("resolved")).unwrap().is_empty());
    assert_eq!(list_conflicts(&conn, None).unwrap(), vec![conflict.clone()]);
    assert_deterministic(&conflict);

    // Read-model consistency: TDoc detail flags the open conflict and lists
    // both branches.
    let detail = get_tdoc(&conn, "S3-264202").expect("tdoc detail");
    assert!(detail.has_conflict);
    assert_eq!(detail.assertions.len(), 2);
    assert_eq!(detail.assertions[0].id, html_id);
    assert_eq!(detail.assertions[1].id, user_id);

    // Exact repeat is idempotent: one assertion, one conflict, one audit row.
    let repeat = add_assertion(&conn, &input, at("2026-10-16T13:05:00Z")).expect("repeat");
    assert!(!repeat.created);
    assert_eq!(repeat.assertion.id, user_id);
    assert_eq!(repeat.conflict.expect("conflict").id, conflict.id);
    assert_eq!(count(&conn, "assertion"), 2);
    assert_eq!(count(&conn, "conflict"), 1);
    assert_eq!(list_authored_actions(&meeting, "tdoc").len(), 1);

    // A second distinct manual assertion merges into the single open conflict.
    let second = add_assertion(
        &conn,
        &NewAssertion {
            value: Some("postponed".to_owned()),
            ..input
        },
        at("2026-10-16T13:06:00Z"),
    )
    .expect("second manual assertion");
    assert!(second.created);
    assert_ne!(second.assertion.id, user_id);
    let merged = second.conflict.expect("merged conflict");
    assert_eq!(merged.id, conflict.id);
    assert_eq!(merged.assertions.len(), 3);
    let merged_sources: Vec<&str> = merged
        .assertions
        .iter()
        .map(|a| a.source.as_str())
        .collect();
    assert_eq!(merged_sources, vec!["html", "user", "user"]);
    assert_eq!(count(&conn, "conflict"), 1);
    assert_eq!(list_authored_actions(&meeting, "tdoc").len(), 2);
}

#[test]
fn add_assertion_validates_inputs_links_and_confidence() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-269001");
    insert_tdoc(&conn, "S3-269002");
    let now = at("2026-10-16T13:00:00Z");

    let invalid_subject_kind = expect_error(add_assertion(
        &conn,
        &NewAssertion {
            subject_kind: "artifact".to_owned(),
            subject_ref: "S3-269001".to_owned(),
            predicate: "decision".to_owned(),
            value: Some("agreed".to_owned()),
            ..NewAssertion::default()
        },
        now,
    ));
    assert!(matches!(
        invalid_subject_kind,
        AssertionError::InvalidSubjectKind { .. }
    ));

    let missing_subject = expect_error(add_assertion(
        &conn,
        &NewAssertion::decision("S3-NOPE", "agreed"),
        now,
    ));
    assert!(matches!(
        missing_subject,
        AssertionError::NotFound { kind: "tdoc", .. }
    ));

    let invalid_predicate = expect_error(add_assertion(
        &conn,
        &NewAssertion {
            subject_ref: "S3-269001".to_owned(),
            predicate: "custom_link".to_owned(),
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            ..NewAssertion::default()
        },
        now,
    ));
    assert!(matches!(
        invalid_predicate,
        AssertionError::InvalidPredicate { .. }
    ));

    let self_link = expect_error(add_assertion(
        &conn,
        &NewAssertion::manual_link("S3-269001", "revision_of", "S3-269001"),
        now,
    ));
    assert!(matches!(self_link, AssertionError::SelfLink { .. }));

    let missing_target = expect_error(add_assertion(
        &conn,
        &NewAssertion::manual_link("S3-269001", "merged_into", "S3-NOPE"),
        now,
    ));
    assert!(matches!(
        missing_target,
        AssertionError::NotFound { kind: "tdoc", .. }
    ));

    let invalid_object_kind = expect_error(add_assertion(
        &conn,
        &NewAssertion {
            subject_ref: "S3-269001".to_owned(),
            predicate: "revision_of".to_owned(),
            object_kind: Some("artifact".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            ..NewAssertion::default()
        },
        now,
    ));
    assert!(matches!(
        invalid_object_kind,
        AssertionError::InvalidObjectKind { .. }
    ));

    let invalid_confidence = expect_error(add_assertion(
        &conn,
        &NewAssertion {
            subject_ref: "S3-269001".to_owned(),
            predicate: "revision_of".to_owned(),
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            confidence: 1.5,
            ..NewAssertion::default()
        },
        now,
    ));
    assert!(matches!(
        invalid_confidence,
        AssertionError::InvalidConfidence { .. }
    ));
    let nan_confidence = expect_error(add_assertion(
        &conn,
        &NewAssertion {
            subject_ref: "S3-269001".to_owned(),
            predicate: "revision_of".to_owned(),
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            confidence: f64::NAN,
            ..NewAssertion::default()
        },
        now,
    ));
    assert!(matches!(
        nan_confidence,
        AssertionError::InvalidConfidence { .. }
    ));

    let missing_value = expect_error(add_assertion(
        &conn,
        &NewAssertion::decision("S3-269001", "   "),
        now,
    ));
    assert!(matches!(
        missing_value,
        AssertionError::MissingDecisionValue
    ));

    let decision_object = expect_error(add_assertion(
        &conn,
        &NewAssertion {
            subject_ref: "S3-269001".to_owned(),
            predicate: "decision".to_owned(),
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            value: Some("agreed".to_owned()),
            ..NewAssertion::default()
        },
        now,
    ));
    assert!(matches!(
        decision_object,
        AssertionError::DecisionObjectNotAllowed
    ));

    let empty_subject = expect_error(add_assertion(
        &conn,
        &NewAssertion::decision("  ", "agreed"),
        now,
    ));
    assert!(matches!(
        empty_subject,
        AssertionError::EmptyField {
            field: "subject_ref"
        }
    ));
    assert_eq!(count(&conn, "assertion"), 0);

    // Successful manual lineage link without HTML: unverified but active.
    let link = add_assertion(
        &conn,
        &NewAssertion {
            object_kind: None,
            confidence: 0.8,
            detail: Some("manual link".to_owned()),
            ..NewAssertion::manual_link("S3-269001", "revision_of", "S3-269002")
        },
        now,
    )
    .expect("manual link");
    assert!(link.created);
    assert!(link.conflict.is_none());
    let assertion = &link.assertion;
    assert_eq!(assertion.source, "user");
    assert_eq!(assertion.object_kind.as_deref(), Some("tdoc"));
    assert_eq!(assertion.object_ref.as_deref(), Some("S3-269002"));
    assert!(!assertion.verified);
    assert!(assertion.active);
    assert!(!assertion.muted);
    assert_eq!(assertion.confidence, 0.8);
    assert_eq!(assertion.detail, Some(json!("manual link")));
    let edge: (String, String, String, i64, String, bool) = conn
        .query_row(
            "SELECT e.source, e.target, e.kind, e.assertion_id, a.source, a.verified \
             FROM edge_current e JOIN assertion a ON a.id = e.assertion_id",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get::<_, i64>(5)? != 0,
                ))
            },
        )
        .expect("edge_current row");
    assert_eq!(
        edge,
        (
            "S3-269001".to_owned(),
            "S3-269002".to_owned(),
            "revision_of".to_owned(),
            assertion.id,
            "user".to_owned(),
            false,
        )
    );

    let duplicate = add_assertion(
        &conn,
        &NewAssertion::manual_link("S3-269001", "revision_of", "S3-269002"),
        at("2026-10-16T13:01:00Z"),
    )
    .expect("duplicate manual link");
    assert!(!duplicate.created);
    assert_eq!(duplicate.assertion.id, assertion.id);
    assert_eq!(count(&conn, "assertion"), 1);
}

#[test]
fn list_assertions_filters_every_dimension_and_orders_deterministically() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    let base =
        |subject, predicate, source, active, muted, verified, observed, detail| SeedAssertion {
            subject,
            predicate,
            object_kind: Some("tdoc"),
            object_ref: Some("S3-B"),
            value: None,
            source,
            confidence: 0.5,
            verified,
            active,
            muted,
            observed_at: observed,
            detail,
        };
    let id1 = seed_assertion(
        &conn,
        SeedAssertion {
            object_ref: Some("S3-B"),
            value: None,
            detail: Some("{\"note\":\"x\"}"),
            ..base(
                "S3-A",
                "revision_of",
                "html",
                true,
                false,
                true,
                "2026-10-16T10:00:00.000000Z",
                Some("{\"note\":\"x\"}"),
            )
        },
    );
    let id2 = seed_assertion(
        &conn,
        SeedAssertion {
            object_ref: Some("S3-C"),
            ..base(
                "S3-A",
                "merged_into",
                "user",
                true,
                false,
                false,
                "2026-10-16T10:00:00.000000Z",
                None,
            )
        },
    );
    let id3 = seed_assertion(
        &conn,
        SeedAssertion {
            object_ref: Some("S3-B"),
            ..base(
                "S3-A",
                "based_on",
                "excel",
                false,
                true,
                false,
                "2026-10-16T09:00:00.000000Z",
                None,
            )
        },
    );
    let id4 = seed_assertion(
        &conn,
        SeedAssertion {
            subject: "S3-B",
            predicate: "decision",
            object_kind: None,
            object_ref: None,
            value: Some("agreed"),
            source: "html",
            confidence: 1.0,
            verified: true,
            active: true,
            muted: true,
            observed_at: "2026-10-16T10:00:00.000000Z",
            detail: None,
        },
    );

    let ids = |query: AssertionListQuery| -> Vec<i64> {
        list_assertions(&conn, &query)
            .expect("list assertions")
            .into_iter()
            .map(|assertion| assertion.id)
            .collect()
    };

    assert_eq!(ids(AssertionListQuery::default()), vec![id3, id1, id2, id4]);
    assert_eq!(
        ids(AssertionListQuery {
            subject_kind: Some("tdoc".to_owned()),
            ..AssertionListQuery::default()
        }),
        vec![id3, id1, id2, id4]
    );
    assert_eq!(
        ids(AssertionListQuery {
            subject_ref: Some("S3-A".to_owned()),
            ..AssertionListQuery::default()
        }),
        vec![id3, id1, id2]
    );
    assert_eq!(
        ids(AssertionListQuery {
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some("S3-B".to_owned()),
            ..AssertionListQuery::default()
        }),
        vec![id3, id1]
    );
    assert_eq!(
        ids(AssertionListQuery {
            predicate: Some("merged_into".to_owned()),
            ..AssertionListQuery::default()
        }),
        vec![id2]
    );
    assert_eq!(
        ids(AssertionListQuery {
            source: Some("html".to_owned()),
            ..AssertionListQuery::default()
        }),
        vec![id1, id4]
    );
    assert_eq!(
        ids(AssertionListQuery {
            active: Some(true),
            muted: Some(false),
            ..AssertionListQuery::default()
        }),
        vec![id1, id2]
    );
    assert_eq!(
        ids(AssertionListQuery {
            verified: Some(true),
            ..AssertionListQuery::default()
        }),
        vec![id1, id4]
    );
    assert_eq!(
        ids(AssertionListQuery {
            active: Some(false),
            muted: Some(true),
            verified: Some(false),
            ..AssertionListQuery::default()
        }),
        vec![id3]
    );
    assert_eq!(
        ids(AssertionListQuery {
            superseded_by: Some(id1),
            ..AssertionListQuery::default()
        }),
        Vec::<i64>::new()
    );

    let all = list_assertions(&conn, &AssertionListQuery::default()).expect("all assertions");
    assert_eq!(
        all.iter().map(|assertion| assertion.id).collect::<Vec<_>>(),
        vec![id3, id1, id2, id4]
    );
    assert_eq!(all[0].detail, None);
    assert_eq!(all[1].detail, Some(json!({"note": "x"})));
    assert_eq!(all[2].value, None);
    assert_eq!(all[3].value.as_deref(), Some("agreed"));
    assert_deterministic(&all);
}

// ---------------------------------------------------------------------------
// Assertion state
// ---------------------------------------------------------------------------

#[test]
fn set_assertion_state_applies_transitions_and_records_audit() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-264202");
    let html_id = insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let user_id = insert_user_decision(&conn, "S3-264202", "revised");
    let now = at("2026-10-16T13:00:00Z");

    let muted = set_assertion_state(&conn, user_id, &AssertionStatePatch::muted(true), now)
        .expect("mute assertion");
    assert!(muted.active);
    assert!(muted.muted);
    assert!(!muted.verified);
    let actions = list_authored_actions(&meeting, "assertion");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action, ACTION_ASSERTION_UPDATED);
    assert_eq!(actions[0].target_kind.as_deref(), Some("assertion"));
    assert_eq!(actions[0].target_ref, Some(user_id.to_string()));
    assert_eq!(actions[0].detail.as_deref(), Some("muted=true"));

    let updated = set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch {
            active: Some(false),
            muted: Some(false),
            verified: Some(true),
            ..AssertionStatePatch::default()
        },
        now,
    )
    .expect("update assertion flags");
    assert!(!updated.active);
    assert!(!updated.muted);
    assert!(updated.verified);
    assert_eq!(
        list_authored_actions(&meeting, "assertion")[1]
            .detail
            .as_deref(),
        Some("active=false,muted=false,verified=true")
    );

    // No-op and empty patches do not record actions.
    let noop = set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch {
            active: Some(false),
            muted: Some(false),
            verified: Some(true),
            ..AssertionStatePatch::default()
        },
        now,
    )
    .expect("noop patch");
    assert_eq!(noop, updated);
    let empty = set_assertion_state(&conn, user_id, &AssertionStatePatch::default(), now)
        .expect("empty patch");
    assert_eq!(empty, updated);
    assert_eq!(list_authored_actions(&meeting, "assertion").len(), 2);

    // Superseding validates target id and defaults to inactive/muted.
    let self_supersede = expect_error(set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch {
            superseded_by: Some(user_id),
            ..AssertionStatePatch::default()
        },
        now,
    ));
    assert!(matches!(
        self_supersede,
        AssertionError::InvalidTransition { .. }
    ));
    let missing_target = expect_error(set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch {
            superseded_by: Some(99_999),
            ..AssertionStatePatch::default()
        },
        now,
    ));
    assert!(matches!(
        missing_target,
        AssertionError::NotFound {
            kind: "assertion",
            ..
        }
    ));
    let both = expect_error(set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch {
            superseded_by: Some(html_id),
            clear_superseded_by: true,
            ..AssertionStatePatch::default()
        },
        now,
    ));
    assert!(matches!(both, AssertionError::InvalidTransition { .. }));

    let superseded = set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch {
            superseded_by: Some(html_id),
            ..AssertionStatePatch::default()
        },
        now,
    )
    .expect("supersede assertion");
    assert!(!superseded.active);
    assert!(superseded.muted);
    assert!(superseded.verified);
    assert_eq!(superseded.superseded_by, Some(html_id));
    assert_eq!(
        list_authored_actions(&meeting, "assertion")[2]
            .detail
            .as_deref(),
        Some("muted=true,superseded_by=1")
    );

    let reactivate_superseded = expect_error(set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch::active(true),
        now,
    ));
    assert!(matches!(
        reactivate_superseded,
        AssertionError::InvalidTransition { .. }
    ));

    let cleared = set_assertion_state(
        &conn,
        user_id,
        &AssertionStatePatch {
            active: Some(true),
            muted: Some(false),
            clear_superseded_by: true,
            ..AssertionStatePatch::default()
        },
        now,
    )
    .expect("reactivate cleared assertion");
    assert!(cleared.active);
    assert!(!cleared.muted);
    assert_eq!(cleared.superseded_by, None);
    assert_eq!(
        list_authored_actions(&meeting, "assertion")[3]
            .detail
            .as_deref(),
        Some("active=true,muted=false,superseded_by=null")
    );

    let missing = expect_error(get_assertion(&conn, 99_999));
    assert!(matches!(
        missing,
        AssertionError::NotFound {
            kind: "assertion",
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// Conflict resolution
// ---------------------------------------------------------------------------

fn seed_related_rows(conn: &Connection, tdoc: &str) {
    conn.execute(
        "INSERT INTO note(target_kind, target_ref, body, author, source, created_at, updated_at) \
         VALUES ('tdoc', ?1, 'keep me', 'alice', 'user', \
                 '2026-10-16T10:00:00.000Z', '2026-10-16T10:00:00.000Z')",
        [tdoc],
    )
    .expect("seed note");
    conn.execute(
        "INSERT INTO artifact(id, kind, logical_path, filename, tdoc_number, source_kind, status) \
         VALUES (1, 'working_draft', 'Inbox/Drafts/draft.docx', 'draft.docx', ?1, 'ftp', 'present')",
        [tdoc],
    )
    .expect("seed artifact");
    conn.execute(
        "INSERT INTO email(message_id, subject, from_addr, date_utc, ingested_at) \
         VALUES ('m@test.invalid', 'Keep mail', 'a@test.invalid', \
                 '2026-10-16T10:00:00.000Z', '2026-10-16T10:00:00.000Z')",
        [],
    )
    .expect("seed email");
}

fn assert_related_rows_preserved(conn: &Connection) {
    let note_body: String = conn
        .query_row("SELECT body FROM note WHERE id = 1", [], |row| row.get(0))
        .expect("note preserved");
    assert_eq!(note_body, "keep me");
    let artifact_path: String = conn
        .query_row(
            "SELECT logical_path FROM artifact WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .expect("artifact preserved");
    assert_eq!(artifact_path, "Inbox/Drafts/draft.docx");
    let email_subject: String = conn
        .query_row("SELECT subject FROM email WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("email preserved");
    assert_eq!(email_subject, "Keep mail");
}

#[test]
fn resolve_accept_html_mutes_user_updates_projection_and_preserves_related_data() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc_full(
        &conn,
        "S3-264202",
        Some("agreed"),
        Some("html"),
        false,
        Some("{\"zip_path\":\"docs/S3-264202.zip\"}"),
    );
    seed_related_rows(&conn, "S3-264202");
    let html_id = insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let added = add_assertion(
        &conn,
        &NewAssertion::decision("S3-264202", "revised"),
        at("2026-10-16T13:00:00Z"),
    )
    .expect("add manual assertion");
    let user_id = added.assertion.id;
    let conflict = added.conflict.expect("conflict");

    let resolved = resolve_conflict(
        &conn,
        conflict.id,
        &ResolveConflictRequest::new(ConflictResolutionKind::AcceptHtml),
        at("2026-10-16T13:01:00.654321Z"),
    )
    .expect("resolve accept_html");
    assert_eq!(resolved.id, conflict.id);
    assert_eq!(resolved.status, "resolved");
    assert_eq!(resolved.resolution.as_deref(), Some("accept_html"));
    assert_eq!(
        resolved.resolved_at.as_deref(),
        Some("2026-10-16T13:01:00.654321Z")
    );
    let html = resolved
        .assertions
        .iter()
        .find(|assertion| assertion.id == html_id)
        .expect("html assertion");
    let user = resolved
        .assertions
        .iter()
        .find(|assertion| assertion.id == user_id)
        .expect("user assertion");
    assert!(html.active);
    assert!(!html.muted);
    assert!(html.verified);
    assert_eq!(html.superseded_by, None);
    assert!(!user.active);
    assert!(user.muted);
    assert!(!user.verified);
    assert_eq!(user.superseded_by, Some(html_id));
    assert_deterministic(&resolved);

    let detail = get_tdoc(&conn, "S3-264202").expect("tdoc detail");
    assert!(!detail.has_conflict);
    assert_eq!(detail.decision.as_deref(), Some("agreed"));
    assert_eq!(detail.state_source.as_deref(), Some("html"));
    let raw_meta: String = conn
        .query_row(
            "SELECT raw_meta FROM tdoc WHERE tdoc_number = 'S3-264202'",
            [],
            |row| row.get(0),
        )
        .expect("raw meta");
    assert_eq!(
        serde_json::from_str::<Value>(&raw_meta).expect("raw meta JSON"),
        json!({"zip_path": "docs/S3-264202.zip"})
    );
    assert_related_rows_preserved(&conn);
    assert_eq!(count(&conn, "note"), 1);
    assert_eq!(count(&conn, "artifact"), 1);
    assert_eq!(count(&conn, "email"), 1);

    assert!(list_conflicts(&conn, Some("open"))
        .expect("open conflicts")
        .is_empty());
    assert_eq!(
        list_conflicts(&conn, Some("resolved"))
            .expect("resolved conflicts")
            .len(),
        1
    );
    assert_eq!(list_conflicts(&conn, None).expect("all conflicts").len(), 1);

    let actions = list_authored_actions(&meeting, "conflict");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action, ACTION_CONFLICT_RESOLVED);
    assert_eq!(actions[0].target_kind.as_deref(), Some("conflict"));
    assert_eq!(actions[0].target_ref, Some(conflict.id.to_string()));
    assert_eq!(actions[0].detail.as_deref(), Some("accept_html"));

    let already = expect_error(resolve_conflict(
        &conn,
        conflict.id,
        &ResolveConflictRequest::new(ConflictResolutionKind::AcceptHtml),
        at("2026-10-16T13:02:00Z"),
    ));
    assert!(matches!(
        already,
        AssertionError::ConflictNotOpen {
            id,
            ref status
        } if id == conflict.id && status == "resolved"
    ));
    let unknown = expect_error(resolve_conflict(
        &conn,
        99_999,
        &ResolveConflictRequest::new(ConflictResolutionKind::KeepMine),
        at("2026-10-16T13:02:00Z"),
    ));
    assert!(matches!(
        unknown,
        AssertionError::NotFound {
            kind: "conflict",
            ..
        }
    ));
    let invalid = expect_error(ConflictResolutionKind::parse("bogus"));
    assert!(matches!(invalid, AssertionError::UnknownResolution { .. }));
}

#[test]
fn resolve_keep_mine_activates_user_and_updates_decision_projection() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc_full(
        &conn,
        "S3-264202",
        Some("agreed"),
        Some("html"),
        false,
        Some("{\"raw\":\"keep\"}"),
    );
    let html_id = insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let added = add_assertion(
        &conn,
        &NewAssertion::decision("S3-264202", "revised"),
        at("2026-10-16T13:00:00Z"),
    )
    .expect("add manual assertion");
    let user_id = added.assertion.id;
    let conflict = added.conflict.expect("conflict");

    let resolved = resolve_conflict(
        &conn,
        conflict.id,
        &ResolveConflictRequest::new(ConflictResolutionKind::KeepMine)
            .with_note("SA3 agreed to revise"),
        at("2026-10-16T13:01:00Z"),
    )
    .expect("resolve keep_mine");
    assert_eq!(resolved.status, "resolved");
    assert_eq!(resolved.resolution.as_deref(), Some("SA3 agreed to revise"));
    let html = resolved
        .assertions
        .iter()
        .find(|assertion| assertion.id == html_id)
        .expect("html assertion");
    let user = resolved
        .assertions
        .iter()
        .find(|assertion| assertion.id == user_id)
        .expect("user assertion");
    assert!(user.active);
    assert!(!user.muted);
    assert!(user.verified);
    assert_eq!(user.superseded_by, None);
    assert!(!html.active);
    assert!(html.muted);
    assert_eq!(html.superseded_by, Some(user_id));

    let detail = get_tdoc(&conn, "S3-264202").expect("tdoc detail");
    assert!(!detail.has_conflict);
    assert_eq!(detail.decision.as_deref(), Some("revised"));
    assert_eq!(detail.state_source.as_deref(), Some("user"));
    let raw_meta: String = conn
        .query_row(
            "SELECT raw_meta FROM tdoc WHERE tdoc_number = 'S3-264202'",
            [],
            |row| row.get(0),
        )
        .expect("raw meta");
    assert_eq!(
        serde_json::from_str::<Value>(&raw_meta).expect("raw meta JSON"),
        json!({"raw": "keep"})
    );
    let actions = list_authored_actions(&meeting, "conflict");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].detail.as_deref(), Some("SA3 agreed to revise"));
}

#[test]
fn resolve_repair_creates_or_reuses_user_assertions_and_updates_tdoc() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();

    // Case 1: override differs from the existing user assertion -> append a
    // new verified assertion and supersede the old branches.
    insert_tdoc_full(
        &conn,
        "S3-264202",
        Some("agreed"),
        Some("html"),
        false,
        None,
    );
    let html_id = insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let first = add_assertion(
        &conn,
        &NewAssertion::decision("S3-264202", "revised"),
        at("2026-10-16T13:00:00Z"),
    )
    .expect("add first user assertion");
    let old_user_id = first.assertion.id;
    let conflict = first.conflict.expect("conflict");
    let repaired = resolve_conflict(
        &conn,
        conflict.id,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            note: Some("corrected".to_owned()),
            value: Some("postponed".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        at("2026-10-16T13:01:00Z"),
    )
    .expect("repair decision");
    assert_eq!(repaired.status, "resolved");
    assert_eq!(repaired.resolution.as_deref(), Some("corrected"));
    assert_eq!(repaired.assertions.len(), 3);
    let new_user = repaired
        .assertions
        .iter()
        .find(|assertion| {
            assertion.source == "user" && assertion.value.as_deref() == Some("postponed")
        })
        .expect("repaired user assertion");
    assert_ne!(new_user.id, old_user_id);
    assert!(new_user.active);
    assert!(!new_user.muted);
    assert!(new_user.verified);
    assert_eq!(new_user.superseded_by, None);
    let old_user = repaired
        .assertions
        .iter()
        .find(|assertion| assertion.id == old_user_id)
        .expect("old user assertion");
    assert!(!old_user.active);
    assert!(old_user.muted);
    assert_eq!(old_user.superseded_by, Some(new_user.id));
    let html = repaired
        .assertions
        .iter()
        .find(|assertion| assertion.id == html_id)
        .expect("html assertion");
    assert!(!html.active);
    assert!(html.muted);
    assert_eq!(html.superseded_by, Some(new_user.id));
    let detail = get_tdoc(&conn, "S3-264202").expect("tdoc detail");
    assert_eq!(detail.decision.as_deref(), Some("postponed"));
    assert_eq!(detail.state_source.as_deref(), Some("user"));

    // Case 2: override matches the existing user assertion -> reused, no new
    // assertion row.
    insert_tdoc_full(
        &conn,
        "S3-264203",
        Some("agreed"),
        Some("html"),
        false,
        None,
    );
    let html2_id = insert_html_assertion(&conn, "S3-264203", "decision", None, Some("agreed"));
    let added2 = add_assertion(
        &conn,
        &NewAssertion::decision("S3-264203", "revised"),
        at("2026-10-16T13:02:00Z"),
    )
    .expect("add second user assertion");
    let user2_id = added2.assertion.id;
    let conflict2 = added2.conflict.expect("conflict 2");
    let repaired2 = resolve_conflict(
        &conn,
        conflict2.id,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            value: Some("revised".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        at("2026-10-16T13:03:00Z"),
    )
    .expect("repair reusing existing user assertion");
    assert_eq!(repaired2.resolution.as_deref(), Some("repair"));
    assert_eq!(repaired2.assertions.len(), 2);
    let user2 = repaired2
        .assertions
        .iter()
        .find(|assertion| assertion.id == user2_id)
        .expect("user2");
    assert!(user2.active);
    assert!(user2.verified);
    let html2 = repaired2
        .assertions
        .iter()
        .find(|assertion| assertion.id == html2_id)
        .expect("html2");
    assert_eq!(html2.superseded_by, Some(user2_id));
    let detail2 = get_tdoc(&conn, "S3-264203").expect("tdoc detail 2");
    assert_eq!(detail2.decision.as_deref(), Some("revised"));
    assert_eq!(detail2.state_source.as_deref(), Some("user"));
    let user_rows_for_tdoc: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM assertion WHERE subject_ref = 'S3-264203' AND source = 'user'",
            [],
            |row| row.get(0),
        )
        .expect("count user assertions");
    assert_eq!(user_rows_for_tdoc, 1);
}

#[test]
fn repair_lineage_issue_creates_link_and_rejects_invalid_overrides() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-269001");
    insert_tdoc(&conn, "S3-269002");
    let issue_conflict = insert_conflict(&conn, "lineage", "S3-269001", "[]");
    let now = at("2026-10-16T13:00:00Z");

    let repaired = resolve_conflict(
        &conn,
        issue_conflict,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            note: Some("linked manually".to_owned()),
            predicate: Some("revision_of".to_owned()),
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        now,
    )
    .expect("repair lineage issue");
    assert_eq!(repaired.status, "resolved");
    assert_eq!(repaired.resolution.as_deref(), Some("linked manually"));
    assert_eq!(repaired.assertions.len(), 1);
    let assertion = &repaired.assertions[0];
    assert_eq!(assertion.source, "user");
    assert_eq!(assertion.predicate, "revision_of");
    assert_eq!(assertion.object_kind.as_deref(), Some("tdoc"));
    assert_eq!(assertion.object_ref.as_deref(), Some("S3-269002"));
    assert!(assertion.active);
    assert!(assertion.verified);
    let edge: (String, String, String, i64) = conn
        .query_row(
            "SELECT source, target, kind, assertion_id FROM edge_current",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("edge_current row");
    assert_eq!(
        edge,
        (
            "S3-269001".to_owned(),
            "S3-269002".to_owned(),
            "revision_of".to_owned(),
            assertion.id,
        )
    );

    // Legacy no-override repair still resolves an issue conflict.
    let no_override_conflict = insert_conflict(&conn, "lineage", "S3-269001", "[]");
    let resolved = resolve_conflict(
        &conn,
        no_override_conflict,
        &ResolveConflictRequest::new(ConflictResolutionKind::Repair),
        now,
    )
    .expect("legacy repair");
    assert_eq!(resolved.status, "resolved");
    assert_eq!(resolved.resolution.as_deref(), Some("repair"));
    assert!(resolved.assertions.is_empty());

    let invalid_conflict = insert_conflict(&conn, "lineage", "S3-269001", "[]");
    let before_assertions = count(&conn, "assertion");
    let before_conflicts = count(&conn, "conflict");
    let missing_predicate = expect_error(resolve_conflict(
        &conn,
        invalid_conflict,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            object_ref: Some("S3-269002".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        now,
    ));
    assert!(matches!(
        missing_predicate,
        AssertionError::InvalidRepair { .. }
    ));
    let invalid_predicate = expect_error(resolve_conflict(
        &conn,
        invalid_conflict,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            predicate: Some("bogus".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        now,
    ));
    assert!(matches!(
        invalid_predicate,
        AssertionError::InvalidPredicate { .. }
    ));
    let self_link = expect_error(resolve_conflict(
        &conn,
        invalid_conflict,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            predicate: Some("revision_of".to_owned()),
            object_ref: Some("S3-269001".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        now,
    ));
    assert!(matches!(self_link, AssertionError::SelfLink { .. }));
    let non_repair_override = expect_error(resolve_conflict(
        &conn,
        invalid_conflict,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::KeepMine,
            value: Some("forbidden".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::KeepMine)
        },
        now,
    ));
    assert!(matches!(
        non_repair_override,
        AssertionError::InvalidRepair { .. }
    ));
    assert_eq!(count(&conn, "assertion"), before_assertions);
    assert_eq!(count(&conn, "conflict"), before_conflicts);
    assert_eq!(
        get_conflict(&conn, invalid_conflict)
            .expect("invalid conflict remains open")
            .status,
        "open"
    );

    // Decision repair validation: object refused, empty value refused.
    insert_tdoc(&conn, "S3-269003");
    let decision_conflict = insert_conflict(&conn, "decision", "S3-269003", "[]");
    let decision_object = expect_error(resolve_conflict(
        &conn,
        decision_conflict,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            value: Some("agreed".to_owned()),
            object_ref: Some("S3-269002".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        now,
    ));
    assert!(matches!(
        decision_object,
        AssertionError::InvalidRepair { .. }
    ));
    let empty_value = expect_error(resolve_conflict(
        &conn,
        decision_conflict,
        &ResolveConflictRequest {
            resolution: ConflictResolutionKind::Repair,
            value: Some("   ".to_owned()),
            ..ResolveConflictRequest::new(ConflictResolutionKind::Repair)
        },
        now,
    ));
    assert!(matches!(empty_value, AssertionError::InvalidRepair { .. }));
}

#[test]
fn reingesting_agenda_html_interacts_consistently_with_resolutions() {
    let meeting = SyntheticMeetingDb::empty();
    let ingest_at = at("2026-10-16T12:34:56.123456Z");
    let ingestor =
        AgendaIngestor::new(meeting.db(), SessionPolicy::sa3()).with_clock(move || ingest_at);
    let html = read_fixture_bytes("agenda/agenda_synthetic.htm");
    ingestor
        .ingest_html(
            &html,
            Some("Inbox/agenda_synthetic.htm"),
            &IngestOptions::default(),
        )
        .expect("initial agenda ingest");

    let conn = meeting.connect_writable();
    let detail = get_tdoc(&conn, "S3-269001").expect("tdoc after ingest");
    assert_eq!(detail.decision.as_deref(), Some("revised"));
    assert_eq!(detail.state_source.as_deref(), Some("html"));

    let added = add_assertion(
        &conn,
        &NewAssertion::decision("S3-269001", "agreed"),
        at("2026-10-16T13:00:00Z"),
    )
    .expect("add conflicting manual decision");
    let user_id = added.assertion.id;
    let conflict = added.conflict.expect("decision conflict");
    assert_eq!(conflict.predicate, "decision");
    assert_eq!(conflict.subject_ref, "S3-269001");

    let resolved = resolve_conflict(
        &conn,
        conflict.id,
        &ResolveConflictRequest::new(ConflictResolutionKind::KeepMine),
        at("2026-10-16T13:01:00Z"),
    )
    .expect("keep mine");
    assert_eq!(resolved.status, "resolved");
    let detail = get_tdoc(&conn, "S3-269001").expect("tdoc after keep_mine");
    assert_eq!(detail.decision.as_deref(), Some("agreed"));
    assert_eq!(detail.state_source.as_deref(), Some("user"));
    drop(conn);

    // Re-ingesting the authoritative HTML resets the projection and re-opens
    // the conflict because the manual assertion remains active.
    ingestor
        .ingest_html(
            &html,
            Some("Inbox/agenda_synthetic.htm"),
            &IngestOptions::new().with_force(true),
        )
        .expect("forced reingest");
    let conn = meeting.connect_writable();
    let detail = get_tdoc(&conn, "S3-269001").expect("tdoc after reingest");
    assert_eq!(detail.decision.as_deref(), Some("revised"));
    assert_eq!(detail.state_source.as_deref(), Some("html"));
    let open = list_conflicts(&conn, Some("open")).expect("open conflicts");
    let reopened = open
        .iter()
        .find(|conflict| conflict.predicate == "decision" && conflict.subject_ref == "S3-269001")
        .expect("decision conflict reopened");
    assert!(reopened.assertions.iter().any(|assertion| {
        assertion.source == "user" && assertion.id == user_id && assertion.active
    }));
    assert!(reopened.assertions.iter().any(
        |assertion| assertion.source == "html" && assertion.value.as_deref() == Some("revised")
    ));

    let accepted = resolve_conflict(
        &conn,
        reopened.id,
        &ResolveConflictRequest::new(ConflictResolutionKind::AcceptHtml),
        at("2026-10-16T13:02:00Z"),
    )
    .expect("accept html after reopen");
    assert_eq!(accepted.status, "resolved");
    let detail = get_tdoc(&conn, "S3-269001").expect("tdoc after accept_html");
    assert_eq!(detail.decision.as_deref(), Some("revised"));
    assert_eq!(detail.state_source.as_deref(), Some("html"));
    drop(conn);

    // A further reingest with the accepted HTML keeps the user branch muted
    // and does not reopen the conflict.
    ingestor
        .ingest_html(
            &html,
            Some("Inbox/agenda_synthetic.htm"),
            &IngestOptions::new().with_force(true),
        )
        .expect("second forced reingest");
    let conn = meeting.connect_writable();
    let open = list_conflicts(&conn, Some("open")).expect("open conflicts");
    assert!(!open
        .iter()
        .any(|conflict| conflict.predicate == "decision" && conflict.subject_ref == "S3-269001"));
    let user_assertion = get_assertion(&conn, user_id).expect("user assertion");
    assert!(!user_assertion.active);
    assert!(user_assertion.muted);
}

// ---------------------------------------------------------------------------
// Discovery promotion
// ---------------------------------------------------------------------------

#[test]
fn promote_provisional_tdoc_tracks_active_component_and_audits() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc_full(
        &conn,
        "S3-269010",
        None,
        Some("filename"),
        true,
        Some("{\"discovered_by\":\"filename\"}"),
    );
    insert_tdoc(&conn, "S3-269011");
    conn.execute(
        "INSERT INTO artifact(id, kind, logical_path, filename, tdoc_number, source_kind, status) \
         VALUES (1, 'working_draft', 'Inbox/Drafts/draft S3-269010-r1.docx', \
                 'draft S3-269010-r1.docx', 'S3-269010', 'ftp', 'present')",
        [],
    )
    .expect("seed artifact");
    seed_assertion(
        &conn,
        SeedAssertion {
            subject: "S3-269010",
            predicate: "revision_of",
            object_kind: Some("tdoc"),
            object_ref: Some("S3-269011"),
            value: None,
            source: "test",
            confidence: 1.0,
            verified: true,
            active: true,
            muted: false,
            observed_at: "2026-10-16T10:00:00.000000Z",
            detail: None,
        },
    );

    let items = discovery(&meeting.db(), &DiscoveryQuery::legacy()).expect("discovery");
    let item = items
        .iter()
        .find(|item| item.kind == DiscoveryKind::ProvisionalTdoc)
        .expect("provisional item");
    assert_eq!(item.reference, "S3-269010");
    let request = PromoteDiscoveryRequest::from(item);
    let now = at("2026-10-16T13:20:00.123456Z");
    let result = promote_discovery(&conn, &request, now).expect("promote provisional");
    let tracked = result.tracked.clone().expect("track result");
    assert_eq!(tracked.tdoc_number, "S3-269010");
    assert!(tracked.is_tracked);
    assert_eq!(tracked.affected_tdocs, ["S3-269010", "S3-269011"]);
    assert_eq!(tracked.changed_tdocs, ["S3-269010", "S3-269011"]);
    assert!(result.assertion.is_none());
    assert_eq!(result.source_assertion_id, None);
    assert!(result.created_provisional_tdocs.is_empty());
    assert_deterministic(&result);

    let tracked_rows: Vec<(String, String, String)> = conn
        .prepare("SELECT tdoc_number, added_by, origin FROM tracked_tdoc ORDER BY tdoc_number")
        .expect("prepare tracked query")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query tracked")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect tracked");
    assert_eq!(
        tracked_rows,
        vec![
            (
                "S3-269010".to_owned(),
                "user".to_owned(),
                "manual".to_owned()
            ),
            (
                "S3-269011".to_owned(),
                "user".to_owned(),
                "manual".to_owned()
            ),
        ]
    );
    let actions = all_actions(&meeting);
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action, "track");
    assert_eq!(actions[0].target_kind.as_deref(), Some("tdoc"));
    assert_eq!(actions[0].target_ref.as_deref(), Some("S3-269010"));

    let missing = expect_error(promote_discovery(
        &conn,
        &PromoteDiscoveryRequest {
            kind: DiscoveryKind::ProvisionalTdoc,
            reference: "S3-NOPE".to_owned(),
            assertion_id: None,
        },
        now,
    ));
    assert!(matches!(
        missing,
        AssertionError::NotFound { kind: "tdoc", .. }
    ));
}

#[test]
fn promote_filename_hint_creates_manual_link_and_hides_ghost() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-269010");
    let hint_id = seed_assertion(
        &conn,
        SeedAssertion {
            subject: "S3-269031",
            predicate: "based_on",
            object_kind: Some("tdoc"),
            object_ref: Some("S3-269010"),
            value: None,
            source: "filename",
            confidence: 0.7,
            verified: false,
            active: false,
            muted: false,
            observed_at: "2026-10-16T10:00:00.000000Z",
            detail: Some("{\"hint_kind\":\"merger_of\",\"working_rev\":1,\"tier\":1}"),
        },
    );
    conn.execute(
        "UPDATE assertion SET source_ref = 'Inbox/Drafts/draft S3-269010-r1 merger of S3-269031.docx' \
         WHERE id = ?1",
        [hint_id],
    )
    .expect("set hint source_ref");

    let items = discovery(&meeting.db(), &DiscoveryQuery::legacy()).expect("discovery");
    let hint_item = items
        .iter()
        .find(|item| item.kind == DiscoveryKind::FilenameHint)
        .expect("filename hint item");
    assert_eq!(hint_item.assertion_id, Some(hint_id));
    let request = PromoteDiscoveryRequest::from(hint_item);
    assert_eq!(request.assertion_id, Some(hint_id));

    let now = at("2026-10-16T13:10:00.654321Z");
    let result = promote_discovery(&conn, &request, now).expect("promote hint");
    assert_eq!(result.source_assertion_id, Some(hint_id));
    assert_eq!(result.created_provisional_tdocs, ["S3-269031"]);
    assert!(result.tracked.is_none());
    assert!(result.conflict.is_none());
    let assertion = result.assertion.clone().expect("promoted assertion");
    assert_eq!(assertion.subject_ref, "S3-269031");
    assert_eq!(assertion.predicate, "based_on");
    assert_eq!(assertion.object_kind.as_deref(), Some("tdoc"));
    assert_eq!(assertion.object_ref.as_deref(), Some("S3-269010"));
    assert_eq!(assertion.source, "user");
    assert_eq!(assertion.confidence, 0.7);
    assert!(!assertion.verified);
    assert!(assertion.active);
    assert!(!assertion.muted);
    assert_eq!(assertion.superseded_by, None);
    assert_eq!(assertion.observed_at, "2026-10-16T13:10:00.654321Z");
    assert_eq!(
        assertion.detail,
        Some(json!({"hint_kind": "merger_of", "working_rev": 1, "tier": 1}))
    );
    assert_deterministic(&result);

    let ghost = get_assertion(&conn, hint_id).expect("ghost row retained");
    assert_eq!(ghost.source, "filename");
    assert!(ghost.active);
    assert!(ghost.muted);
    assert_eq!(ghost.superseded_by, Some(assertion.id));

    let tdoc_row: (String, i64, String, String) = conn
        .query_row(
            "SELECT state_source, is_provisional, first_seen_at, raw_meta \
             FROM tdoc WHERE tdoc_number = 'S3-269031'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("created provisional tdoc");
    assert_eq!(tdoc_row.0, "filename");
    assert_eq!(tdoc_row.1, 1);
    assert_eq!(tdoc_row.2, "2026-10-16T13:10:00.654321Z");
    assert_eq!(
        serde_json::from_str::<Value>(&tdoc_row.3).expect("raw_meta JSON"),
        json!({"discovered_by": "filename"})
    );

    let edges: Vec<(String, String, String, i64)> = conn
        .prepare("SELECT source, target, kind, assertion_id FROM edge_current")
        .expect("prepare edges")
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query edges")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect edges");
    assert_eq!(
        edges,
        vec![(
            "S3-269031".to_owned(),
            "S3-269010".to_owned(),
            "based_on".to_owned(),
            assertion.id
        )]
    );

    let after_items = discovery(&meeting.db(), &DiscoveryQuery::legacy()).expect("discovery");
    assert!(!after_items
        .iter()
        .any(|item| item.kind == DiscoveryKind::FilenameHint));
    let actions = list_authored_actions(&meeting, "assertion");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action, ACTION_ASSERTION_PROMOTED);
    assert_eq!(actions[0].target_ref, Some(hint_id.to_string()));
    assert_eq!(actions[0].detail.as_deref(), Some("based_on"));

    // Repeating the same promotion is idempotent.
    let repeat =
        promote_discovery(&conn, &request, at("2026-10-16T13:11:00Z")).expect("repeat promotion");
    assert_eq!(repeat.assertion.expect("reused assertion").id, assertion.id);
    assert_eq!(repeat.source_assertion_id, Some(hint_id));
    assert!(repeat.created_provisional_tdocs.is_empty());
    assert_eq!(count(&conn, "assertion"), 2);
    assert_eq!(list_authored_actions(&meeting, "assertion").len(), 1);
}

#[test]
fn promote_filename_hint_reconciles_html_and_validates_errors() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-269031");
    insert_tdoc(&conn, "S3-269010");
    insert_tdoc(&conn, "S3-269099");
    let hint_id = seed_assertion(
        &conn,
        SeedAssertion {
            subject: "S3-269031",
            predicate: "based_on",
            object_kind: Some("tdoc"),
            object_ref: Some("S3-269010"),
            value: None,
            source: "filename",
            confidence: 0.7,
            verified: false,
            active: false,
            muted: false,
            observed_at: "2026-10-16T10:00:00.000000Z",
            detail: Some("{\"hint_kind\":\"revision_of\"}"),
        },
    );
    let html_id = insert_html_assertion(&conn, "S3-269031", "based_on", Some("S3-269099"), None);
    let missing_object_hint = seed_assertion(
        &conn,
        SeedAssertion {
            subject: "S3-269031",
            predicate: "based_on",
            object_kind: Some("tdoc"),
            object_ref: None,
            value: None,
            source: "filename",
            confidence: 0.5,
            verified: false,
            active: false,
            muted: false,
            observed_at: "2026-10-16T10:01:00.000000Z",
            detail: None,
        },
    );
    let now = at("2026-10-16T13:30:00Z");

    let promoted = promote_discovery(
        &conn,
        &PromoteDiscoveryRequest {
            kind: DiscoveryKind::FilenameHint,
            reference: "hint".to_owned(),
            assertion_id: Some(hint_id),
        },
        now,
    )
    .expect("promote hint with HTML conflict");
    let assertion = promoted.assertion.expect("promoted assertion");
    let conflict = promoted.conflict.expect("conflict from HTML disagreement");
    assert_eq!(conflict.status, "open");
    assert_eq!(conflict.predicate, "based_on");
    assert_eq!(conflict.subject_ref, "S3-269031");
    assert_eq!(conflict.assertions.len(), 2);
    assert!(conflict
        .assertions
        .iter()
        .any(|item| item.id == html_id && item.source == "html"));
    assert!(conflict.assertions.iter().any(|item| {
        item.id == assertion.id && item.source == "user" && item.active && !item.verified
    }));
    assert!(promoted.created_provisional_tdocs.is_empty());
    let ghost = get_assertion(&conn, hint_id).expect("ghost");
    assert_eq!(ghost.superseded_by, Some(assertion.id));
    assert!(ghost.muted);

    let agenda_mail = expect_error(promote_discovery(
        &conn,
        &PromoteDiscoveryRequest {
            kind: DiscoveryKind::AgendaMail,
            reference: "1".to_owned(),
            assertion_id: None,
        },
        now,
    ));
    assert!(matches!(
        agenda_mail,
        AssertionError::UnsupportedDiscoveryKind {
            kind: "agenda_mail"
        }
    ));

    let not_filename = expect_error(promote_discovery(
        &conn,
        &PromoteDiscoveryRequest {
            kind: DiscoveryKind::FilenameHint,
            reference: "html".to_owned(),
            assertion_id: Some(html_id),
        },
        now,
    ));
    assert!(matches!(
        not_filename,
        AssertionError::InvalidPromotion { .. }
    ));

    let missing_hint = expect_error(promote_discovery(
        &conn,
        &PromoteDiscoveryRequest {
            kind: DiscoveryKind::FilenameHint,
            reference: "missing-path".to_owned(),
            assertion_id: None,
        },
        now,
    ));
    assert!(matches!(
        missing_hint,
        AssertionError::NotFound {
            kind: "filename_hint",
            ..
        }
    ));

    let missing_object = expect_error(promote_discovery(
        &conn,
        &PromoteDiscoveryRequest {
            kind: DiscoveryKind::FilenameHint,
            reference: "missing-object".to_owned(),
            assertion_id: Some(missing_object_hint),
        },
        now,
    ));
    assert!(matches!(
        missing_object,
        AssertionError::InvalidPromotion { .. }
    ));
}

// ---------------------------------------------------------------------------
// Transaction rollback
// ---------------------------------------------------------------------------

#[test]
fn injected_audit_failure_rolls_back_assertions_and_resolution() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc_full(
        &conn,
        "S3-264202",
        Some("agreed"),
        Some("html"),
        false,
        None,
    );
    let html_id = insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let now = at("2026-10-16T13:00:00Z");

    conn.execute_batch(
        "CREATE TRIGGER fail_assertion_action BEFORE INSERT ON user_action \
         WHEN NEW.action = 'assertion_created' \
         BEGIN SELECT RAISE(ABORT, 'injected assertion failure'); END;",
    )
    .expect("create trigger");
    let failed_add = expect_error(add_assertion(
        &conn,
        &NewAssertion::decision("S3-264202", "revised"),
        now,
    ));
    assert!(matches!(failed_add, AssertionError::Sqlite(_)));
    assert_eq!(count(&conn, "assertion"), 1);
    assert_eq!(count(&conn, "conflict"), 0);
    assert_eq!(count(&conn, "user_action"), 0);
    conn.execute_batch("DROP TRIGGER fail_assertion_action;")
        .expect("drop trigger");
    assert!(get_assertion(&conn, html_id).unwrap().active);

    let added = add_assertion(&conn, &NewAssertion::decision("S3-264202", "revised"), now)
        .expect("add after trigger removal");
    let user_id = added.assertion.id;
    let conflict = added.conflict.expect("conflict");
    assert_eq!(count(&conn, "conflict"), 1);
    assert_eq!(list_authored_actions(&meeting, "tdoc").len(), 1);

    conn.execute_batch(
        "CREATE TRIGGER fail_conflict_action BEFORE INSERT ON user_action \
         WHEN NEW.action = 'conflict_resolved' \
         BEGIN SELECT RAISE(ABORT, 'injected conflict failure'); END;",
    )
    .expect("create conflict trigger");
    let failed_resolve = expect_error(resolve_conflict(
        &conn,
        conflict.id,
        &ResolveConflictRequest::new(ConflictResolutionKind::KeepMine),
        at("2026-10-16T13:01:00Z"),
    ));
    assert!(matches!(failed_resolve, AssertionError::Sqlite(_)));

    let open_conflict = get_conflict(&conn, conflict.id).expect("still open");
    assert_eq!(open_conflict.status, "open");
    assert_eq!(open_conflict.resolution, None);
    assert_eq!(open_conflict.resolved_at, None);
    let user = get_assertion(&conn, user_id).expect("user row");
    assert!(user.active);
    assert!(!user.muted);
    assert!(!user.verified);
    assert_eq!(user.superseded_by, None);
    let html = get_assertion(&conn, html_id).expect("html row");
    assert!(html.active);
    assert!(!html.muted);
    let detail = get_tdoc(&conn, "S3-264202").expect("tdoc");
    assert_eq!(detail.decision.as_deref(), Some("agreed"));
    assert_eq!(detail.state_source.as_deref(), Some("html"));
    assert_eq!(list_authored_actions(&meeting, "tdoc").len(), 1);
    assert!(list_authored_actions(&meeting, "conflict").is_empty());

    conn.execute_batch("DROP TRIGGER fail_conflict_action;")
        .expect("drop conflict trigger");
    let resolved = resolve_conflict(
        &conn,
        conflict.id,
        &ResolveConflictRequest::new(ConflictResolutionKind::KeepMine),
        at("2026-10-16T13:02:00Z"),
    )
    .expect("resolve after trigger removal");
    assert_eq!(resolved.status, "resolved");
    let detail = get_tdoc(&conn, "S3-264202").expect("tdoc after resolve");
    assert_eq!(detail.decision.as_deref(), Some("revised"));
    assert_eq!(detail.state_source.as_deref(), Some("user"));
}

#[test]
fn add_assertion_result_and_conflict_models_serialize_stably() {
    let meeting = SyntheticMeetingDb::empty();
    let conn = meeting.connect_writable();
    insert_tdoc(&conn, "S3-264202");
    insert_html_assertion(&conn, "S3-264202", "decision", None, Some("agreed"));
    let result: AddAssertionResult = add_assertion(
        &conn,
        &NewAssertion {
            subject_ref: "S3-264202".to_owned(),
            predicate: "decision".to_owned(),
            value: Some("revised".to_owned()),
            detail: Some("{\"origin\":\"manual\"}".to_owned()),
            ..NewAssertion::default()
        },
        at("2026-10-16T13:00:00Z"),
    )
    .expect("add");
    assert_deterministic(&result);
    let assertion: Assertion = result.assertion.clone();
    assert_deterministic(&assertion);
    let conflict: Conflict = result.conflict.expect("conflict");
    assert_deterministic(&conflict);
    let value = serde_json::to_value(&conflict).expect("json conflict");
    assert_eq!(value["status"], "open");
    assert_eq!(value["predicate"], "decision");
    assert_eq!(value["assertions"][1]["detail"]["origin"], "manual");
    let promotion: PromotionResult = PromotionResult {
        kind: DiscoveryKind::ProvisionalTdoc,
        reference: "S3-264202".to_owned(),
        tracked: None,
        assertion: Some(assertion),
        conflict: Some(conflict),
        source_assertion_id: None,
        created_provisional_tdocs: Vec::new(),
    };
    assert_deterministic(&promotion);
}
