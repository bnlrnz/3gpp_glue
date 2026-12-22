//! Offline integration tests for Mirko filename ingest (S6-16): artifact
//! attachment, provisional TDocs, filename parse metadata, ghost based_on
//! assertions, unfiled reporting, discovery and idempotence.
//!
//! All data is synthetic or comes from the committed filename corpus fixture;
//! no network or real meeting data is used.

mod support;

use chrono::{DateTime, Utc};
use glue_meetings::db::MirkoDb;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::ingest::filename_ingest::{
    discover_new_numbers, discover_new_numbers_in_db, FilenameIngestError, FilenameIngestResult,
    FilenameIngestor, NewNumber, ARTIFACT_KINDS, MAX_HINT_CONFIDENCE, SOURCE_FILENAME,
};
use glue_meetings::policy::SessionPolicy;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::tempdir;

use support::{read_fixture_json, SyntheticMeetingDb};

const NOW: &str = "2026-10-16T12:00:00.000000Z";

fn moment(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("valid RFC3339 test timestamp")
        .with_timezone(&Utc)
}

fn ingestor_at(db: &SyntheticMeetingDb, policy: SessionPolicy, at: &str) -> FilenameIngestor {
    let when = moment(at);
    FilenameIngestor::new(db.db(), policy).with_clock(move || when)
}

fn insert_artifact_full(
    conn: &Connection,
    kind: &str,
    logical_path: &str,
    filename: &str,
    status: &str,
    raw_meta: Option<&str>,
) -> i64 {
    conn.execute(
        "INSERT INTO artifact(kind, logical_path, filename, source_kind, status, raw_meta) \
         VALUES (?1, ?2, ?3, 'ftp', ?4, ?5)",
        params![kind, logical_path, filename, status, raw_meta],
    )
    .expect("insert synthetic artifact");
    conn.last_insert_rowid()
}

fn insert_artifact(
    conn: &Connection,
    kind: &str,
    logical_path: &str,
    filename: &str,
    raw_meta: Option<&str>,
) -> i64 {
    insert_artifact_full(conn, kind, logical_path, filename, "present", raw_meta)
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .expect("count rows")
}

fn artifact_state(conn: &Connection, id: i64) -> (Option<String>, Option<String>) {
    conn.query_row(
        "SELECT tdoc_number, raw_meta FROM artifact WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("read artifact state")
}

fn artifact_meta(conn: &Connection, id: i64) -> Value {
    let (_, raw) = artifact_state(conn, id);
    serde_json::from_str(&raw.expect("artifact raw_meta present")).expect("artifact raw_meta JSON")
}

#[derive(Debug)]
struct AssertionRow {
    subject_kind: String,
    subject_ref: String,
    predicate: String,
    object_kind: Option<String>,
    object_ref: Option<String>,
    value: Option<String>,
    source: String,
    source_ref: Option<String>,
    confidence: f64,
    verified: i64,
    active: i64,
    muted: i64,
    superseded_by: Option<i64>,
    observed_at: String,
    detail: Option<String>,
}

fn assertion_rows(conn: &Connection) -> Vec<AssertionRow> {
    let mut statement = conn
        .prepare(
            "SELECT subject_kind, subject_ref, predicate, object_kind, object_ref, value, \
                    source, source_ref, confidence, verified, active, muted, superseded_by, \
                    observed_at, detail \
             FROM assertion ORDER BY id",
        )
        .expect("prepare assertion query");
    let mapped = statement
        .query_map([], |row| {
            Ok(AssertionRow {
                subject_kind: row.get(0)?,
                subject_ref: row.get(1)?,
                predicate: row.get(2)?,
                object_kind: row.get(3)?,
                object_ref: row.get(4)?,
                value: row.get(5)?,
                source: row.get(6)?,
                source_ref: row.get(7)?,
                confidence: row.get(8)?,
                verified: row.get(9)?,
                active: row.get(10)?,
                muted: row.get(11)?,
                superseded_by: row.get(12)?,
                observed_at: row.get(13)?,
                detail: row.get(14)?,
            })
        })
        .expect("query assertions");
    mapped
        .collect::<Result<Vec<_>, _>>()
        .expect("collect assertions")
}

type TdocFieldRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    i64,
    i64,
    Option<String>,
);

fn tdoc_row(conn: &Connection, tdoc: &str) -> Value {
    let (title, source, state_source, first_seen, last_seen, tracked, provisional, raw_meta): TdocFieldRow = conn
        .query_row(
            "SELECT title, source, state_source, first_seen_at, last_seen_at, \
                    is_tracked, is_provisional, raw_meta \
             FROM tdoc WHERE tdoc_number = ?1",
            [tdoc],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .unwrap_or_else(|error| panic!("read tdoc {tdoc}: {error}"));
    json!({
        "title": title,
        "source": source,
        "state_source": state_source,
        "first_seen_at": first_seen,
        "last_seen_at": last_seen,
        "is_tracked": tracked,
        "is_provisional": provisional,
        "raw_meta": raw_meta.map(|text| serde_json::from_str::<Value>(&text).expect("tdoc raw_meta JSON")),
    })
}

// ---------------------------------------------------------------------------
// Core legacy behavior
// ---------------------------------------------------------------------------

#[test]
fn drafts_attach_create_provisional_tdocs_ghost_hints_and_metadata() {
    let db = SyntheticMeetingDb::empty();
    let ids = {
        let conn = db.connect_writable();
        let a = insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-264314-r1.docx",
            "draft S3-264314-r1.docx",
            Some(
                r#"{"remote_path":"Inbox/Drafts/draft S3-264314-r1.docx","raw":"draft S3-264314-r1.docx"}"#,
            ),
        );
        let b = insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft-S3-264163-r1-merger_of_S3-263756_S3-263845_S3-264163.docx",
            "draft-S3-264163-r1-merger_of_S3-263756_S3-263845_S3-264163.docx",
            Some("not valid json"),
        );
        let c = insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/Meeting notes for Monday.docx",
            "Meeting notes for Monday.docx",
            None,
        );
        let d = insert_artifact(
            &conn,
            "inbox_document",
            "Inbox/S3-263915.zip",
            "S3-263915.zip",
            Some("{}"),
        );
        let ignored = insert_artifact(
            &conn,
            "agenda",
            "Inbox/agenda_S3-269999.htm",
            "agenda_S3-269999.htm",
            Some(r#"{"kept":true}"#),
        );
        (a, b, c, d, ignored)
    };

    let result = ingestor_at(&db, SessionPolicy::sa3(), NOW)
        .ingest()
        .expect("filename ingest");

    assert_eq!(result.processed, 4);
    assert_eq!(result.attached, 3);
    assert_eq!(
        result.provisional,
        vec![
            "S3-264314".to_owned(),
            "S3-264163".to_owned(),
            "S3-263915".to_owned()
        ]
    );
    assert_eq!(result.hints, 2);
    assert_eq!(
        result.unfiled,
        vec!["Inbox/Drafts/Meeting notes for Monday.docx".to_owned()]
    );
    assert!(result.issues.is_empty());
    assert_eq!(result.new_numbers.len(), 3);
    let merger = result
        .new_numbers
        .iter()
        .find(|item| item.tdoc_number == "S3-264163")
        .expect("provisional merger TDoc");
    assert_eq!(merger.first_seen_at, NOW);
    assert_eq!(merger.artifact_count, 1);
    assert_eq!(
        merger.filenames,
        vec!["draft-S3-264163-r1-merger_of_S3-263756_S3-263845_S3-264163.docx".to_owned()]
    );
    // Result structs are serde-friendly round trips.
    let encoded = serde_json::to_string(&result).expect("serialize result");
    let decoded: FilenameIngestResult = serde_json::from_str(&encoded).expect("deserialize result");
    assert_eq!(decoded, result);

    let conn = db.connect_read_only();
    // Artifact attachments and filename_parse metadata.
    assert_eq!(artifact_state(&conn, ids.0).0.as_deref(), Some("S3-264314"));
    assert_eq!(artifact_state(&conn, ids.1).0.as_deref(), Some("S3-264163"));
    assert_eq!(artifact_state(&conn, ids.2).0, None);
    assert_eq!(artifact_state(&conn, ids.3).0.as_deref(), Some("S3-263915"));

    let meta_a = artifact_meta(&conn, ids.0);
    assert_eq!(
        meta_a["remote_path"],
        "Inbox/Drafts/draft S3-264314-r1.docx"
    );
    assert_eq!(meta_a["raw"], "draft S3-264314-r1.docx");
    assert_eq!(meta_a["filename_parse"]["primary_tdoc"], "S3-264314");
    assert_eq!(meta_a["filename_parse"]["working_rev"], 1);
    assert_eq!(meta_a["filename_parse"]["source_hints"], json!([]));
    assert_eq!(meta_a["filename_parse"]["confidence"], 0.75);
    assert_eq!(meta_a["filename_parse"]["tier"], 1);

    // Malformed raw_meta is preserved under unparsed_raw_meta (legacy).
    let meta_b = artifact_meta(&conn, ids.1);
    assert_eq!(meta_b["unparsed_raw_meta"], "not valid json");
    assert_eq!(meta_b["filename_parse"]["primary_tdoc"], "S3-264163");
    assert_eq!(meta_b["filename_parse"]["working_rev"], 1);
    assert_eq!(
        meta_b["filename_parse"]["source_hints"],
        json!(["S3-263756", "S3-263845"])
    );
    assert_eq!(meta_b["filename_parse"]["hint_kind"], "merger_of");
    assert_eq!(meta_b["filename_parse"]["confidence"], 0.85);
    assert_eq!(meta_b["filename_parse"]["tier"], 1);

    // Unfiled artifact still records its parse metadata.
    let meta_c = artifact_meta(&conn, ids.2);
    assert_eq!(meta_c["filename_parse"]["primary_tdoc"], Value::Null);
    assert_eq!(meta_c["filename_parse"]["tier"], 4);
    assert_eq!(meta_c["filename_parse"]["confidence"], 0.0);

    // Other artifact kinds are completely untouched.
    let meta_ignored = artifact_meta(&conn, ids.4);
    assert_eq!(meta_ignored, json!({"kept": true}));

    // Provisional TDoc rows match legacy ensure_tdoc fields.
    for tdoc in ["S3-264314", "S3-264163", "S3-263915"] {
        let row = tdoc_row(&conn, tdoc);
        assert_eq!(row["is_provisional"], 1, "{tdoc}");
        assert_eq!(row["is_tracked"], 0, "{tdoc}");
        assert_eq!(row["state_source"], SOURCE_FILENAME, "{tdoc}");
        assert_eq!(row["title"], Value::Null, "{tdoc}");
        assert_eq!(row["source"], Value::Null, "{tdoc}");
        assert_eq!(row["first_seen_at"], NOW, "{tdoc}");
        assert_eq!(row["last_seen_at"], NOW, "{tdoc}");
        assert_eq!(
            row["raw_meta"],
            json!({"discovered_by": "filename"}),
            "{tdoc}"
        );
    }

    // Ghost based_on assertions: exact columns, inactive, confidence capped.
    let assertions = assertion_rows(&conn);
    assert_eq!(assertions.len(), 2);
    assert_eq!(
        assertions
            .iter()
            .map(|row| row.subject_ref.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-263756", "S3-263845"]
    );
    for row in &assertions {
        assert_eq!(row.subject_kind, "tdoc");
        assert_eq!(row.predicate, "based_on");
        assert_eq!(row.object_kind.as_deref(), Some("tdoc"));
        assert_eq!(row.object_ref.as_deref(), Some("S3-264163"));
        assert_eq!(row.value, None);
        assert_eq!(row.source, SOURCE_FILENAME);
        assert_eq!(
            row.source_ref.as_deref(),
            Some("Inbox/Drafts/draft-S3-264163-r1-merger_of_S3-263756_S3-263845_S3-264163.docx")
        );
        assert_eq!(row.confidence, MAX_HINT_CONFIDENCE);
        assert_eq!(row.verified, 0);
        assert_eq!(row.active, 0);
        assert_eq!(row.muted, 0);
        assert_eq!(row.superseded_by, None);
        assert_eq!(row.observed_at, NOW);
        let detail: Value =
            serde_json::from_str(row.detail.as_deref().expect("hint detail JSON")).unwrap();
        assert_eq!(
            detail,
            json!({"hint_kind": "merger_of", "working_rev": 1, "tier": 1})
        );
    }

    // Free-function discovery matches the ingest report.
    let discovered = discover_new_numbers(&conn).expect("discover new numbers");
    assert_eq!(discovered, result.new_numbers);
    assert_eq!(
        discover_new_numbers_in_db(&db.db()).expect("discover via db"),
        result.new_numbers
    );
    assert_eq!(count(&conn, "ingest_run"), 0);
}

#[test]
fn corpus_cases_cover_issues_unfiled_bare_expansion_shortcuts_and_fallback() {
    let db = SyntheticMeetingDb::empty();
    let conn = db.connect_writable();
    let cases: &[(&str, &str)] = &[
        // Draft prefix + Unicode normalization.
        (
            "Inbox/Drafts/draft\u{2011}S3\u{2011}269001\t r1  .docx",
            "draft\u{2011}S3\u{2011}269001\t r1  .docx",
        ),
        // Revision conflict issue + "was" hint.
        (
            "Inbox/Drafts/draft_S3-269010-r3 was 269011 r2.docx",
            "draft_S3-269010-r3 was 269011 r2.docx",
        ),
        // Hint-only (no primary) -> unfiled, no ghost assertion.
        (
            "Inbox/Drafts/notes was 9017 and 9018.docx",
            "notes was 9017 and 9018.docx",
        ),
        // Malformed primary with recovered hint -> unfiled + issue.
        (
            "Inbox/Drafts/draft_S3-26abcd-r3 was 9025_A#8.docx",
            "draft_S3-26abcd-r3 was 9025_A#8.docx",
        ),
        // Shortcut extension + bare serial hint.
        (
            "Inbox/Drafts/draft_S3-269026-r4 was 9027 - A#9.docx.lnk",
            "draft_S3-269026-r4 was 9027 - A#9.docx.lnk",
        ),
        // Self-reference removed from merger hint chain.
        (
            "Inbox/Drafts/draft S3-269028-r1 merger of 9028 9029 and 9030.docx",
            "draft S3-269028-r1 merger of 9028 9029 and 9030.docx",
        ),
        // Wrong-width malformed token -> unfiled + issue.
        (
            "Inbox/Drafts/draft S3-2690410-r1.docx",
            "draft S3-2690410-r1.docx",
        ),
        // Empty filename falls back to logical_path basename.
        ("Inbox/Drafts/draft S3-269050-r1.docx", ""),
    ];
    let mut ids = Vec::new();
    for (logical, filename) in cases {
        ids.push(insert_artifact(
            &conn,
            "working_draft",
            logical,
            filename,
            None,
        ));
    }
    drop(conn);

    let result = ingestor_at(&db, SessionPolicy::sa3(), NOW)
        .ingest()
        .expect("ingest");

    assert_eq!(result.processed, cases.len());
    assert_eq!(result.attached, 5);
    assert_eq!(
        result.unfiled,
        vec![
            "Inbox/Drafts/notes was 9017 and 9018.docx".to_owned(),
            "Inbox/Drafts/draft_S3-26abcd-r3 was 9025_A#8.docx".to_owned(),
            "Inbox/Drafts/draft S3-2690410-r1.docx".to_owned(),
        ]
    );
    assert_eq!(
        result.issues,
        vec![
            "Inbox/Drafts/draft_S3-269010-r3 was 269011 r2.docx: revision_conflict".to_owned(),
            "Inbox/Drafts/draft_S3-26abcd-r3 was 9025_A#8.docx: malformed_tdoc:S3-26abcd"
                .to_owned(),
            "Inbox/Drafts/draft S3-2690410-r1.docx: malformed_tdoc:S3-2690410".to_owned(),
        ]
    );
    // Hints: revision-conflict "was" (269011), shortcut "was" (9027), merger
    // (269029, 269030).
    assert_eq!(result.hints, 4);
    assert_eq!(
        result.provisional,
        vec![
            "S3-269001".to_owned(),
            "S3-269010".to_owned(),
            "S3-269026".to_owned(),
            "S3-269028".to_owned(),
            "S3-269050".to_owned(),
        ]
    );

    let conn = db.connect_read_only();
    let shortcut = artifact_meta(&conn, ids[4]);
    assert_eq!(shortcut["filename_parse"]["primary_tdoc"], "S3-269026");
    assert_eq!(shortcut["filename_parse"]["is_shortcut"], true);
    assert_eq!(shortcut["filename_parse"]["extension"], ".lnk");
    assert_eq!(
        shortcut["filename_parse"]["source_hints"],
        json!(["S3-269027"])
    );

    let fallback = artifact_meta(&conn, ids[7]);
    assert_eq!(fallback["filename_parse"]["primary_tdoc"], "S3-269050");
    assert_eq!(fallback["filename_parse"]["working_rev"], 1);

    let unfiled_hint_only = artifact_meta(&conn, ids[2]);
    assert_eq!(
        unfiled_hint_only["filename_parse"]["primary_tdoc"],
        Value::Null
    );
    assert_eq!(
        unfiled_hint_only["filename_parse"]["source_hints"],
        json!(["S3-269017", "S3-269018"])
    );
    assert_eq!(unfiled_hint_only["filename_parse"]["tier"], 3);

    let assertions = assertion_rows(&conn);
    let pairs: Vec<(&str, &str)> = assertions
        .iter()
        .map(|row| {
            (
                row.subject_ref.as_str(),
                row.object_ref.as_deref().expect("object_ref"),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("S3-269011", "S3-269010"),
            ("S3-269027", "S3-269026"),
            ("S3-269029", "S3-269028"),
            ("S3-269030", "S3-269028"),
        ]
    );
    // No assertion exists for hint-only unfiled artifacts.
    assert!(!pairs
        .iter()
        .any(|(subject, _)| *subject == "S3-269017" || *subject == "S3-269018"));
}

#[test]
fn custom_s3_series_prefix_expands_bare_serial_hints() {
    let db = SyntheticMeetingDb::empty();
    {
        let conn = db.connect_writable();
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft_S3-269043-r1 was 9044.docx",
            "draft_S3-269043-r1 was 9044.docx",
            None,
        );
    }
    let policy = SessionPolicy::from_legacy_config(
        "SA3#900",
        "SA3#900 Synthetic Fictional Meeting",
        None,
        "S3-25",
        None,
    )
    .expect("custom prefix policy");
    let result = ingestor_at(&db, policy, NOW)
        .ingest()
        .expect("custom prefix ingest");
    assert_eq!(result.provisional, vec!["S3-269043".to_owned()]);
    assert_eq!(result.hints, 1);
    let conn = db.connect_read_only();
    let meta = artifact_meta(&conn, 1);
    assert_eq!(meta["filename_parse"]["source_hints"], json!(["S3-259044"]));
    let assertions = assertion_rows(&conn);
    assert_eq!(assertions.len(), 1);
    assert_eq!(assertions[0].subject_ref, "S3-259044");
    assert_eq!(assertions[0].object_ref.as_deref(), Some("S3-269043"));
}

// ---------------------------------------------------------------------------
// Idempotence, existing TDocs and changed filenames
// ---------------------------------------------------------------------------

#[test]
fn idempotent_rerun_preserves_existing_tdocs_and_updates_changed_filename() {
    let db = SyntheticMeetingDb::empty();
    {
        let conn = db.connect_writable();
        conn.execute(
            "INSERT INTO tdoc(tdoc_number, title, source, state_source, first_seen_at, \
             last_seen_at, is_tracked, is_provisional, raw_meta) \
             VALUES ('S3-264314', 'Official title', 'Firma Alpha', 'html', \
                     '2026-10-01T00:00:00.000000Z', '2026-10-01T00:00:00.000000Z', \
                     1, 0, '{\"authoritative\":true}')",
            [],
        )
        .expect("seed authoritative tdoc");
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-264314-r1.docx",
            "draft S3-264314-r1.docx",
            Some(r#"{"remote_path":"Inbox/Drafts/draft S3-264314-r1.docx"}"#),
        );
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft-S3-264163-r1-merger_of_S3-263756_S3-263845.docx",
            "draft-S3-264163-r1-merger_of_S3-263756_S3-263845.docx",
            Some("{}"),
        );
    }
    let ingestor = ingestor_at(&db, SessionPolicy::sa3(), NOW);
    let first = ingestor.ingest().expect("first ingest");
    assert_eq!(first.processed, 2);
    assert_eq!(first.attached, 2);
    assert_eq!(first.provisional, vec!["S3-264163".to_owned()]);
    assert_eq!(first.hints, 2);

    let conn = db.connect_read_only();
    let official = tdoc_row(&conn, "S3-264314");
    assert_eq!(official["is_provisional"], 0);
    assert_eq!(official["is_tracked"], 1);
    assert_eq!(official["title"], "Official title");
    assert_eq!(official["source"], "Firma Alpha");
    assert_eq!(official["state_source"], "html");
    assert_eq!(official["first_seen_at"], "2026-10-01T00:00:00.000000Z");
    assert_eq!(official["last_seen_at"], "2026-10-01T00:00:00.000000Z");
    assert_eq!(official["raw_meta"], json!({"authoritative": true}));
    let meta_before = artifact_meta(&conn, 2);
    drop(conn);

    // Second run at a later time: no duplicates, no provisional, no hints.
    let second = ingestor_at(&db, SessionPolicy::sa3(), "2026-10-16T12:30:00.000000Z")
        .ingest()
        .expect("second ingest");
    assert_eq!(second.processed, 2);
    assert_eq!(second.attached, 2);
    assert!(second.provisional.is_empty());
    assert_eq!(second.hints, 0);
    assert_eq!(second.new_numbers.len(), 1);

    let conn = db.connect_read_only();
    assert_eq!(count(&conn, "tdoc"), 2);
    assert_eq!(count(&conn, "assertion"), 2);
    assert_eq!(artifact_meta(&conn, 2), meta_before);
    let official = tdoc_row(&conn, "S3-264314");
    assert_eq!(official["title"], "Official title");
    assert_eq!(official["last_seen_at"], "2026-10-01T00:00:00.000000Z");
    drop(conn);

    // Changed filename on the same logical path: attachment + metadata update;
    // a new hint is appended while old assertions remain append-only.
    {
        let conn = db.connect_writable();
        conn.execute(
            "UPDATE artifact SET filename = 'draft-S3-264163-r2-merger_of_S3-263757.docx', \
             raw_meta = '{\"remote_path\":\"changed\",\"raw\":\"changed\"}' WHERE id = 2",
            [],
        )
        .expect("change artifact filename");
    }
    let third = ingestor.ingest().expect("third ingest");
    assert_eq!(third.processed, 2);
    assert_eq!(third.attached, 2);
    assert!(third.provisional.is_empty());
    assert_eq!(third.hints, 1);

    let conn = db.connect_read_only();
    let meta_after = artifact_meta(&conn, 2);
    assert_eq!(meta_after["remote_path"], "changed");
    assert_eq!(meta_after["filename_parse"]["primary_tdoc"], "S3-264163");
    assert_eq!(meta_after["filename_parse"]["working_rev"], 2);
    assert_eq!(
        meta_after["filename_parse"]["source_hints"],
        json!(["S3-263757"])
    );
    let assertions = assertion_rows(&conn);
    assert_eq!(assertions.len(), 3);
    let pairs: Vec<(&str, &str)> = assertions
        .iter()
        .map(|row| {
            (
                row.subject_ref.as_str(),
                row.object_ref.as_deref().expect("object_ref"),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("S3-263756", "S3-264163"),
            ("S3-263845", "S3-264163"),
            ("S3-263757", "S3-264163"),
        ]
    );

    // Changing the primary TDoc re-attaches the artifact and creates a new
    // provisional TDoc; the previously attached provisional TDoc is preserved.
    {
        let conn = db.connect_writable();
        conn.execute(
            "UPDATE artifact SET filename = 'draft S3-264400-r1.docx', logical_path = \
             'Inbox/Drafts/draft S3-264400-r1.docx' WHERE id = 2",
            [],
        )
        .expect("change artifact primary");
    }
    let fourth = ingestor.ingest().expect("fourth ingest");
    assert_eq!(fourth.provisional, vec!["S3-264400".to_owned()]);
    assert_eq!(fourth.hints, 0);
    let conn = db.connect_read_only();
    assert_eq!(artifact_state(&conn, 2).0.as_deref(), Some("S3-264400"));
    assert_eq!(tdoc_row(&conn, "S3-264163")["is_provisional"], 1);
    assert_eq!(tdoc_row(&conn, "S3-264400")["is_provisional"], 1);
}

// ---------------------------------------------------------------------------
// Discovery semantics
// ---------------------------------------------------------------------------

#[test]
fn discover_new_numbers_orders_groups_and_aggregates_filenames() {
    let db = SyntheticMeetingDb::empty();
    {
        let conn = db.connect_writable();
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269020-r1.docx",
            "draft S3-269020-r1.docx",
            None,
        );
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269020-r2.docx",
            "draft S3-269020-r2.docx",
            None,
        );
    }
    let first = ingestor_at(&db, SessionPolicy::sa3(), "2026-10-16T12:00:00.000000Z")
        .ingest()
        .expect("first ingest");
    assert_eq!(first.new_numbers.len(), 1);

    {
        let conn = db.connect_writable();
        insert_artifact(
            &conn,
            "inbox_document",
            "Inbox/S3-269010.zip",
            "S3-269010.zip",
            None,
        );
    }
    let second = ingestor_at(&db, SessionPolicy::sa3(), "2026-10-16T12:05:00.000000Z")
        .ingest()
        .expect("second ingest");
    assert_eq!(
        second
            .new_numbers
            .iter()
            .map(|item| item.tdoc_number.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-269020", "S3-269010"]
    );
    assert_eq!(
        second.new_numbers[0],
        NewNumber {
            tdoc_number: "S3-269020".to_owned(),
            first_seen_at: "2026-10-16T12:00:00.000000Z".to_owned(),
            artifact_count: 2,
            filenames: vec![
                "draft S3-269020-r1.docx".to_owned(),
                "draft S3-269020-r2.docx".to_owned(),
            ],
        }
    );
    assert_eq!(
        second.new_numbers[1],
        NewNumber {
            tdoc_number: "S3-269010".to_owned(),
            first_seen_at: "2026-10-16T12:05:00.000000Z".to_owned(),
            artifact_count: 1,
            filenames: vec!["S3-269010.zip".to_owned()],
        }
    );

    // Official (non-provisional) TDocs are never reported, even with artifacts.
    {
        let conn = db.connect_writable();
        conn.execute(
            "INSERT INTO tdoc(tdoc_number, title, is_provisional) \
             VALUES ('S3-269000', 'Official', 0)",
            [],
        )
        .expect("insert official tdoc");
        conn.execute(
            "INSERT INTO artifact(kind, logical_path, filename, tdoc_number, source_kind, status) \
             VALUES ('working_draft', 'Inbox/Drafts/S3-269000.docx', 'S3-269000.docx', \
                     'S3-269000', 'ftp', 'present')",
            [],
        )
        .expect("attach official artifact");
    }
    let numbers = discover_new_numbers_in_db(&db.db()).expect("discover");
    assert_eq!(
        numbers
            .iter()
            .map(|item| item.tdoc_number.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-269020", "S3-269010"]
    );

    // Promotion clears provisional status and removes the TDoc from discovery.
    {
        let conn = db.connect_writable();
        conn.execute(
            "UPDATE tdoc SET is_provisional = 0 WHERE tdoc_number = 'S3-269010'",
            [],
        )
        .expect("promote provisional tdoc");
    }
    let numbers = discover_new_numbers_in_db(&db.db()).expect("discover after promotion");
    assert_eq!(
        numbers
            .iter()
            .map(|item| item.tdoc_number.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-269020"]
    );
}

// ---------------------------------------------------------------------------
// Selection, status, single-artifact ingest and policy variants
// ---------------------------------------------------------------------------

#[test]
fn artifact_kinds_and_statuses_follow_legacy_filter() {
    let db = SyntheticMeetingDb::empty();
    let ids = {
        let conn = db.connect_writable();
        let present = insert_artifact_full(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269101-r1.docx",
            "draft S3-269101-r1.docx",
            "present",
            None,
        );
        let remote = insert_artifact_full(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269102-r1.docx",
            "draft S3-269102-r1.docx",
            "remote",
            None,
        );
        let failed = insert_artifact_full(
            &conn,
            "inbox_document",
            "Inbox/S3-269103.zip",
            "S3-269103.zip",
            "failed",
            None,
        );
        let missing = insert_artifact_full(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269104-r1.docx",
            "draft S3-269104-r1.docx",
            "missing",
            None,
        );
        let other_kinds: Vec<i64> = ["agenda", "excel", "mail", "artifact", "draft"]
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                insert_artifact(
                    &conn,
                    kind,
                    &format!("Inbox/S3-2692{index:02}.docx"),
                    &format!("S3-2692{index:02}.docx"),
                    Some(r#"{"keep":true}"#),
                )
            })
            .collect();
        (present, remote, failed, missing, other_kinds)
    };

    let result = ingestor_at(&db, SessionPolicy::sa3(), NOW)
        .ingest()
        .expect("ingest");
    // Legacy filename ingest has no status filter: remote (lazy), failed and
    // missing artifacts are still parsed/attached; only kinds are filtered.
    assert_eq!(result.processed, 4);
    assert_eq!(result.attached, 4);
    assert_eq!(result.provisional.len(), 4);
    assert_eq!(result.unfiled, Vec::<String>::new());

    let conn = db.connect_read_only();
    for (id, expected) in [
        (ids.0, "S3-269101"),
        (ids.1, "S3-269102"),
        (ids.2, "S3-269103"),
        (ids.3, "S3-269104"),
    ] {
        assert_eq!(artifact_state(&conn, id).0.as_deref(), Some(expected));
    }
    for id in ids.4 {
        assert_eq!(artifact_state(&conn, id).0, None);
        assert_eq!(artifact_meta(&conn, id), json!({"keep": true}));
    }
    assert_eq!(count(&conn, "tdoc"), 4);
    assert_eq!(count(&conn, "assertion"), 0);
    assert!(ARTIFACT_KINDS.contains(&"working_draft"));
    assert!(ARTIFACT_KINDS.contains(&"inbox_document"));
}

#[test]
fn ingest_artifact_and_alias_scan_only_selected_rows() {
    let db = SyntheticMeetingDb::empty();
    let (first_id, second_id) = {
        let conn = db.connect_writable();
        (
            insert_artifact(
                &conn,
                "working_draft",
                "Inbox/Drafts/draft S3-269301-r1.docx",
                "draft S3-269301-r1.docx",
                None,
            ),
            insert_artifact(
                &conn,
                "working_draft",
                "Inbox/Drafts/draft S3-269302-r1.docx",
                "draft S3-269302-r1.docx",
                None,
            ),
        )
    };
    let ingestor = ingestor_at(&db, SessionPolicy::sa3(), NOW);
    let one = ingestor
        .ingest_artifact(first_id)
        .expect("ingest single artifact");
    assert_eq!(one.processed, 1);
    assert_eq!(one.attached, 1);
    assert_eq!(one.provisional, vec!["S3-269301".to_owned()]);
    {
        let conn = db.connect_read_only();
        assert_eq!(
            artifact_state(&conn, first_id).0.as_deref(),
            Some("S3-269301")
        );
        assert_eq!(artifact_state(&conn, second_id).0, None);
        assert_eq!(count(&conn, "tdoc"), 1);
    }

    let missing = ingestor.ingest_artifact(9999).expect("missing id");
    assert_eq!(missing.processed, 0);
    assert_eq!(missing.attached, 0);
    assert!(missing.provisional.is_empty());
    assert_eq!(
        missing
            .new_numbers
            .iter()
            .map(|item| item.tdoc_number.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-269301"]
    );

    let all = ingestor.ingest_artifacts().expect("ingest all alias");
    assert_eq!(all.processed, 2);
    assert_eq!(all.attached, 2);
    assert_eq!(all.provisional, vec!["S3-269302".to_owned()]);
    assert_eq!(all.new_numbers.len(), 2);
}

#[test]
fn sa2_and_custom_policy_filename_behavior() {
    // SA2 template: S2 family, 2 year + 5 serial digits.
    let db = SyntheticMeetingDb::empty();
    {
        let conn = db.connect_writable();
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft_S2-2600001-r1 was 00002.docx",
            "draft_S2-2600001-r1 was 00002.docx",
            None,
        );
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft_S2-260001-r1.docx",
            "draft_S2-260001-r1.docx",
            None,
        );
        insert_artifact(
            &conn,
            "inbox_document",
            "Inbox/S3-260001.docx",
            "S3-260001.docx",
            None,
        );
    }
    let result = ingestor_at(&db, SessionPolicy::sa2(), NOW)
        .ingest()
        .expect("SA2 ingest");
    assert_eq!(result.processed, 3);
    assert_eq!(result.attached, 1);
    assert_eq!(result.provisional, vec!["S2-2600001".to_owned()]);
    assert_eq!(result.hints, 1);
    assert_eq!(result.unfiled.len(), 2);
    assert_eq!(
        result.issues,
        vec!["Inbox/Drafts/draft_S2-260001-r1.docx: malformed_tdoc:S2-260001".to_owned()]
    );
    let conn = db.connect_read_only();
    let meta = artifact_meta(&conn, 1);
    assert_eq!(meta["filename_parse"]["primary_tdoc"], "S2-2600001");
    assert_eq!(
        meta["filename_parse"]["source_hints"],
        json!(["S2-2600002"])
    );
    let assertions = assertion_rows(&conn);
    assert_eq!(assertions.len(), 1);
    assert_eq!(assertions[0].subject_ref, "S2-2600002");
    assert_eq!(assertions[0].object_ref.as_deref(), Some("S2-2600001"));
    drop(conn);

    // Custom legacy prefix changes bare-serial expansion but not full forms.
    let custom = SessionPolicy::from_legacy_config(
        "SA2#900",
        "SA2#900 Synthetic Fictional Meeting",
        None,
        "S2-25",
        None,
    )
    .expect("custom SA2 prefix policy");
    let custom_db = SyntheticMeetingDb::empty();
    {
        let conn = custom_db.connect_writable();
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft_S2-2600003-r1 was 00004.docx",
            "draft_S2-2600003-r1 was 00004.docx",
            None,
        );
    }
    let custom_result = ingestor_at(&custom_db, custom, NOW)
        .ingest()
        .expect("custom prefix ingest");
    assert_eq!(custom_result.provisional, vec!["S2-2600003".to_owned()]);
    assert_eq!(custom_result.hints, 1);
    let conn = custom_db.connect_read_only();
    let meta = artifact_meta(&conn, 1);
    assert_eq!(
        meta["filename_parse"]["source_hints"],
        json!(["S2-2500004"])
    );
    let assertions = assertion_rows(&conn);
    assert_eq!(assertions.len(), 1);
    assert_eq!(assertions[0].subject_ref, "S2-2500004");
}

// ---------------------------------------------------------------------------
// Folder integration, malformed metadata and transaction rollback
// ---------------------------------------------------------------------------

#[test]
fn from_folder_uses_configured_policy_and_endpoint() {
    let dir = tempdir().expect("tempdir");
    let folder = MeetingFolder::create(
        dir.path().join("SA3-900"),
        read_fixture_json("configs/minimal.json"),
    )
    .expect("create meeting folder");
    {
        let db = folder.open_db().expect("open folder db");
        let conn = db.connect().expect("connect");
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269501-r1.docx",
            "draft S3-269501-r1.docx",
            None,
        );
    }
    let when = moment(NOW);
    let ingestor = FilenameIngestor::from_folder(&folder)
        .expect("ingestor from folder")
        .with_clock(move || when);
    assert_eq!(ingestor.policy().tdoc.family, "S3");
    assert_eq!(ingestor.policy().tdoc.series_prefix, "S3-26");
    assert_eq!(
        ingestor.endpoint_id(),
        Some(folder.config().source.endpoint_id().as_str())
    );
    let result = ingestor.ingest().expect("ingest from folder");
    assert_eq!(result.processed, 1);
    assert_eq!(result.provisional, vec!["S3-269501".to_owned()]);
    let numbers = ingestor
        .discover_new_numbers()
        .expect("discover via method");
    assert_eq!(numbers.len(), 1);
    assert_eq!(numbers[0].tdoc_number, "S3-269501");
    assert_eq!(numbers[0].first_seen_at, NOW);
}

#[test]
fn transaction_rolls_back_on_non_object_raw_meta() {
    let db = SyntheticMeetingDb::empty();
    {
        let conn = db.connect_writable();
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269601-r1 was 9602.docx",
            "draft S3-269601-r1 was 9602.docx",
            Some(r#"{"remote_path":"Inbox/Drafts/draft S3-269601-r1 was 9602.docx"}"#),
        );
        insert_artifact(
            &conn,
            "working_draft",
            "Inbox/Drafts/draft S3-269603-r1.docx",
            "draft S3-269603-r1.docx",
            Some("[]"),
        );
    }
    let ingestor = ingestor_at(&db, SessionPolicy::sa3(), NOW);
    let error = ingestor.ingest().expect_err("array raw_meta must fail");
    assert!(matches!(
        error,
        FilenameIngestError::InvalidRawMeta { artifact_id: 2 }
    ));

    let conn = db.connect_read_only();
    assert_eq!(count(&conn, "tdoc"), 0);
    assert_eq!(count(&conn, "assertion"), 0);
    assert_eq!(artifact_state(&conn, 1).0, None);
    assert_eq!(
        artifact_state(&conn, 1).1.as_deref(),
        Some(r#"{"remote_path":"Inbox/Drafts/draft S3-269601-r1 was 9602.docx"}"#)
    );
    assert_eq!(artifact_state(&conn, 2).1.as_deref(), Some("[]"));
}

#[test]
fn empty_database_and_result_defaults() {
    let db = SyntheticMeetingDb::empty();
    let result = ingestor_at(&db, SessionPolicy::sa3(), NOW)
        .ingest()
        .expect("empty ingest");
    assert_eq!(
        result,
        FilenameIngestResult {
            processed: 0,
            attached: 0,
            provisional: Vec::new(),
            hints: 0,
            unfiled: Vec::new(),
            new_numbers: Vec::new(),
            issues: Vec::new(),
        }
    );
    assert_eq!(
        discover_new_numbers_in_db(&MirkoDb::new(db.db_path())).expect("discover empty"),
        Vec::new()
    );
    let conn = db.connect_read_only();
    assert_eq!(count(&conn, "ingest_run"), 0);
}
