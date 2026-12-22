//! Offline persistence tests for agenda HTML and pre-meeting Excel ingestion
//! (S6-13): TDoc projection precedence, content-hash idempotence, append-only
//! assertions, conflict reconciliation and `select_latest_agenda`.
//!
//! All data comes from the committed synthetic Mirko fixtures or small
//! fictional HTML/workbook builders; no network or real meeting data is used.

mod support;

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use glue_meetings::db::MirkoDb;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::ingest::agenda::{
    close_conflict, content_hash, format_utc_timestamp, ingest_excel, ingest_html, list_conflicts,
    open_conflict, select_latest_agenda, select_latest_agenda_with_pattern, AgendaIngestError,
    AgendaIngestor, ConflictRow, IngestOptions, IngestStatus, DEFAULT_AGENDA_PATTERN, EXCEL_KIND,
    INGEST_KIND, SOURCE_EXCEL, SOURCE_HTML,
};
use glue_meetings::policy::SessionPolicy;
use rusqlite::Connection;
use serde_json::Value;
use tempfile::tempdir;

use support::{
    allocation_sheets_from_fixture, build_xlsx_stored, read_fixture_bytes, read_fixture_json,
    sha256_hex, SyntheticMeetingDb, XlsxSheet,
};

const TEST_ENDPOINT: &str = "ftp://10.10.10.10:21/Meetings_3GPP_SYNC/SA3";
type AssertionState = (i64, String, i64, i64, Option<i64>, i64, f64);

const HTML_HEADER: [&str; 13] = [
    "Agenda",
    "Topic",
    "TDoc",
    "Title",
    "Source",
    "Type",
    "For",
    "Avail",
    "Treated",
    "Decision",
    "Wdrn",
    "Replaced-by",
    "Replaces",
];

fn moment(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("valid RFC3339 test timestamp")
        .with_timezone(&Utc)
}

fn ingestor_at(db: &SyntheticMeetingDb, at: &str) -> AgendaIngestor {
    let when = moment(at);
    AgendaIngestor::new(db.db(), SessionPolicy::sa3())
        .with_endpoint_id(TEST_ENDPOINT)
        .with_clock(move || when)
}

fn make_row(tdoc: &str, overrides: &[(&str, &str)]) -> Vec<String> {
    let mut row: BTreeMap<&str, String> = BTreeMap::from([
        ("agenda", "1".to_owned()),
        ("topic", "Topic".to_owned()),
        ("tdoc", tdoc.to_owned()),
        ("title", format!("Title for {tdoc}")),
        ("source", "Source".to_owned()),
        ("type", "CR".to_owned()),
        ("for_action", "Approval".to_owned()),
        ("avail", "Yes".to_owned()),
        ("treated", "No".to_owned()),
        ("decision", String::new()),
        ("wdrn", "No".to_owned()),
        ("replaced_by", String::new()),
        ("replaces", String::new()),
    ]);
    for (key, value) in overrides {
        row.insert(key, (*value).to_owned());
    }
    [
        "agenda",
        "topic",
        "tdoc",
        "title",
        "source",
        "type",
        "for_action",
        "avail",
        "treated",
        "decision",
        "wdrn",
        "replaced_by",
        "replaces",
    ]
    .iter()
    .map(|key| row.get(key).cloned().unwrap_or_default())
    .collect()
}

fn agenda_html(rows: &[Vec<String>], timestamp: &str) -> String {
    let mut html = String::new();
    html.push_str("<html><body>");
    html.push_str(&format!("<p>{timestamp}</p>"));
    html.push_str("<table><thead><tr>");
    for header in HTML_HEADER {
        html.push_str(&format!("<th>{header}</th>"));
    }
    html.push_str("</tr></thead>");
    for row in rows {
        html.push_str("<tr>");
        for cell in row {
            html.push_str(&format!("<td>{cell}</td>"));
        }
        html.push_str("</tr>");
    }
    html.push_str("</table></body></html>");
    html
}

fn count(connection: &Connection, table: &str) -> i64 {
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

fn tdoc_value(connection: &Connection, tdoc: &str, column: &str) -> Value {
    let value: rusqlite::types::Value = connection
        .query_row(
            &format!("SELECT {column} FROM tdoc WHERE tdoc_number = ?1"),
            [tdoc],
            |row| row.get(0),
        )
        .unwrap_or_else(|error| panic!("read {tdoc}.{column}: {error}"));
    match value {
        rusqlite::types::Value::Null => Value::Null,
        rusqlite::types::Value::Integer(number) => Value::from(number),
        rusqlite::types::Value::Real(number) => Value::from(number),
        rusqlite::types::Value::Text(text) => Value::from(text),
        rusqlite::types::Value::Blob(bytes) => {
            Value::from(String::from_utf8_lossy(&bytes).into_owned())
        }
    }
}

fn raw_meta(connection: &Connection, tdoc: &str) -> Value {
    let raw: String = connection
        .query_row(
            "SELECT raw_meta FROM tdoc WHERE tdoc_number = ?1",
            [tdoc],
            |row| row.get(0),
        )
        .expect("raw_meta");
    serde_json::from_str(&raw).expect("raw_meta is valid JSON")
}

fn assertion_id(connection: &Connection, subject: &str, predicate: &str) -> i64 {
    connection
        .query_row(
            "SELECT id FROM assertion WHERE subject_ref = ?1 AND predicate = ?2 \
             AND active = 1 AND muted = 0 ORDER BY id DESC LIMIT 1",
            [subject, predicate],
            |row| row.get(0),
        )
        .unwrap_or_else(|error| panic!("active assertion {subject}/{predicate}: {error}"))
}

// ---------------------------------------------------------------------------
// Fixture HTML persistence
// ---------------------------------------------------------------------------

#[test]
fn html_ingest_from_folder_persists_documents_assertions_and_conflicts() {
    let dir = tempdir().expect("tempdir");
    let folder = MeetingFolder::create(
        dir.path().join("SA3-900"),
        read_fixture_json("configs/minimal.json"),
    )
    .expect("create meeting folder");
    let observed = "2026-10-16T12:34:56.123456Z";
    let ingestor = AgendaIngestor::from_folder(&folder)
        .expect("ingestor from folder")
        .with_clock(move || moment(observed));
    let bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let result = ingestor
        .ingest_html(
            &bytes,
            Some("Inbox/agenda_synthetic.htm"),
            &IngestOptions::default(),
        )
        .expect("ingest synthetic agenda");

    assert_eq!(result.status, IngestStatus::Ingested);
    assert_eq!(result.status, "ingested");
    assert_eq!(result.row_count, 22);
    assert_eq!(result.edge_count, 9);
    assert_eq!(result.issue_count, 5);
    assert_eq!(
        result.source_timestamp.as_deref(),
        Some("2026-10-16T14:37:00")
    );
    assert_eq!(result.content_hash, sha256_hex(&bytes));
    assert_eq!(result.issues.len(), 5);

    let connection = folder
        .open_db()
        .expect("open db")
        .connect_read_only()
        .expect("read-only");
    let endpoint = folder.config().source.endpoint_id();

    // ingest_run row
    let run_count = count(&connection, "ingest_run");
    assert_eq!(run_count, 1);
    let (kind, endpoint_id, path, fetched_at, hash, rows, status): (
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        i64,
        String,
    ) = connection
        .query_row(
            "SELECT kind, endpoint_id, path, fetched_at, content_hash, row_count, status \
             FROM ingest_run",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .expect("ingest run row");
    assert_eq!(kind, INGEST_KIND);
    assert_eq!(endpoint_id.as_deref(), Some(endpoint.as_str()));
    assert_eq!(path.as_deref(), Some("Inbox/agenda_synthetic.htm"));
    assert_eq!(fetched_at, "2026-10-16T12:34:56.123456Z");
    assert_eq!(hash, result.content_hash);
    assert_eq!(rows, 22);
    assert_eq!(status, "success");

    // TDoc projection
    assert_eq!(count(&connection, "tdoc"), 21);
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "agenda_item"),
        Value::from("5.1")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "topic"),
        Value::from("Synthetic security topics")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "title"),
        Value::from("Baseline CR on fictional interface")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "source"),
        Value::from("Firma Alpha")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "type"),
        Value::from("CR")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "for_action"),
        Value::from("Approval")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "avail"),
        Value::from(1)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "treated"),
        Value::from(1)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "treated_note"),
        Value::from("Delegates to check the fictional LS.")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "first_seen_at"),
        Value::from("2026-10-16T12:34:56.123456Z")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "last_seen_at"),
        Value::from("2026-10-16T12:34:56.123456Z")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "is_tracked"),
        Value::from(0)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "is_provisional"),
        Value::from(0)
    );

    let meta = raw_meta(&connection, "S3-269001");
    assert_eq!(meta["zip_path"], Value::from("docs/S3-269001.zip"));
    assert_eq!(meta["ingest_run_id"], Value::from(result.ingest_run_id));
    assert_eq!(meta["source_timestamp"], Value::from("2026-10-16T14:37:00"));
    assert_eq!(meta["raw"]["decision"], Value::from("Revised"));
    assert_eq!(
        meta["raw"]["treated_note"],
        Value::from("Delegates to check the fictional LS.")
    );

    assert_eq!(
        tdoc_value(&connection, "S3-269000", "decision"),
        Value::from("open")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269000", "state_source"),
        Value::from("inferred")
    );
    assert_eq!(
        raw_meta(&connection, "S3-269000")["raw"]["decision"],
        Value::from("")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269010", "source"),
        Value::from("Firma Delta")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269010", "type"),
        Value::from("CR")
    );

    // Decision assertions: 22 rows with one duplicate TDoc/decision pair -> 21.
    let active_decisions = count_active_assertions(&connection, "decision", SOURCE_HTML);
    assert_eq!(active_decisions, 21);
    let (value, source, source_ref, confidence, verified, detail): (
        String,
        String,
        String,
        f64,
        i64,
        String,
    ) = connection
        .query_row(
            "SELECT value, source, source_ref, confidence, verified, detail FROM assertion \
             WHERE subject_ref = 'S3-269001' AND predicate = 'decision' AND active = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .expect("S3-269001 decision assertion");
    assert_eq!(value, "revised");
    assert_eq!(source, SOURCE_HTML);
    assert_eq!(source_ref, "Inbox/agenda_synthetic.htm");
    assert_eq!(confidence, 1.0);
    assert_eq!(verified, 1);
    let detail: Value = serde_json::from_str(&detail).expect("decision detail JSON");
    assert_eq!(detail["state_source"], Value::from("html"));
    assert_eq!(
        detail["content_hash"],
        Value::from(result.content_hash.as_str())
    );
    assert_eq!(
        detail["source_timestamp"],
        Value::from("2026-10-16T14:37:00")
    );

    let (value, confidence, verified, detail): (String, f64, i64, String) = connection
        .query_row(
            "SELECT value, confidence, verified, detail FROM assertion \
             WHERE subject_ref = 'S3-269000' AND predicate = 'decision' AND active = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("inferred decision assertion");
    assert_eq!(value, "open");
    assert_eq!(confidence, 0.5);
    assert_eq!(verified, 0);
    let detail: Value = serde_json::from_str(&detail).expect("inferred detail JSON");
    assert_eq!(detail["state_source"], Value::from("inferred"));

    // Lineage and LS edges -> active assertions and edge_current projection.
    assert_eq!(count(&connection, "edge_current"), 9);
    assert_eq!(
        count_active_assertions(&connection, "revision_of", SOURCE_HTML),
        3
    );
    let (target, kind, confidence, verified, detail): (String, String, f64, i64, String) =
        connection
            .query_row(
                "SELECT target, kind, confidence, verified, detail FROM edge_current \
             WHERE source = 'S3-269001' AND target = 'S3-269002'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("revision edge");
    assert_eq!(target, "S3-269002");
    assert_eq!(kind, "revision_of");
    assert_eq!(confidence, 1.0);
    assert_eq!(verified, 1);
    let detail: Value = serde_json::from_str(&detail).expect("edge detail JSON");
    assert_eq!(detail["reason"], Value::from(""));
    assert_eq!(
        detail["content_hash"],
        Value::from(result.content_hash.as_str())
    );
    assert_eq!(
        detail["source_timestamp"],
        Value::from("2026-10-16T14:37:00")
    );

    let (confidence, verified, detail): (f64, i64, String) = connection
        .query_row(
            "SELECT confidence, verified, detail FROM edge_current \
             WHERE source = 'S3-269013' AND target = 'S3-269014' AND kind = 'based_on'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("LS edge");
    assert_eq!(confidence, 1.0);
    assert_eq!(verified, 0);
    let detail: Value = serde_json::from_str(&detail).expect("LS detail JSON");
    assert_eq!(detail["reason"], Value::from("LS title match"));

    // Parser/lineage issue conflicts.
    let conflicts = list_conflicts(&connection, Some("open")).expect("list conflicts");
    assert_eq!(conflicts.len(), 5);
    let mut actual: Vec<(String, String)> = conflicts
        .iter()
        .map(|row| (row.predicate.clone(), row.subject_ref.clone()))
        .collect();
    actual.sort();
    let mut expected = vec![
        ("ambiguous_baseline".to_owned(), "S3-269007".to_owned()),
        ("duplicate_tdoc".to_owned(), "S3-269018".to_owned()),
        ("inferred_open".to_owned(), "S3-269000".to_owned()),
        ("lineage".to_owned(), "S3-269012".to_owned()),
        ("target_missing".to_owned(), "S3-269999".to_owned()),
    ];
    expected.sort();
    assert_eq!(actual, expected);
    for conflict in &conflicts {
        assert!(conflict.assertion_ids.is_empty());
        assert_eq!(conflict.status, "open");
        assert_eq!(conflict.resolution, None);
        assert_eq!(conflict.resolved_at, None);
        assert_eq!(conflict.created_at, "2026-10-16T12:34:56.123456Z");
    }
    let raw_ids: Vec<String> = connection
        .prepare("SELECT assertion_ids FROM conflict ORDER BY id")
        .expect("prepare conflicts")
        .query_map([], |row| row.get(0))
        .expect("query conflicts")
        .collect::<Result<_, _>>()
        .expect("collect assertion_ids");
    assert!(raw_ids.iter().all(|ids| ids == "[]"));
}

fn count_active_assertions(connection: &Connection, predicate: &str, source: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*) FROM assertion WHERE predicate = ?1 AND source = ?2 \
             AND active = 1 AND muted = 0",
            [predicate, source],
            |row| row.get(0),
        )
        .expect("count active assertions")
}

// ---------------------------------------------------------------------------
// Idempotence / force / changed content
// ---------------------------------------------------------------------------

#[test]
fn html_content_hash_idempotence_and_force_reingest_are_non_duplicating() {
    let db = SyntheticMeetingDb::empty();
    let bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);

    let first = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html(&bytes, Some("Inbox/agenda.htm"), &options)
        .expect("first ingest");
    assert_eq!(first.status, IngestStatus::Ingested);

    let second = ingestor_at(&db, "2026-10-16T11:00:00.000000Z")
        .ingest_html(&bytes, Some("Inbox/agenda.htm"), &options)
        .expect("second ingest");
    assert_eq!(second.status, IngestStatus::Unchanged);
    assert_eq!(second.ingest_run_id, first.ingest_run_id);
    assert_eq!(second.row_count, 22);
    assert_eq!(second.edge_count, 9);
    assert_eq!(second.issue_count, 5);
    assert_eq!(second.content_hash, first.content_hash);
    assert_eq!(second.source_timestamp, first.source_timestamp);

    let connection = db.connect_writable();
    assert_eq!(count(&connection, "ingest_run"), 1);
    assert_eq!(count(&connection, "tdoc"), 21);
    assert_eq!(count(&connection, "assertion"), 30);
    assert_eq!(count(&connection, "conflict"), 5);
    let (last_seen, meta): (String, String) = connection
        .query_row(
            "SELECT last_seen_at, raw_meta FROM tdoc WHERE tdoc_number = 'S3-269001'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("tdoc before force");
    assert_eq!(last_seen, "2026-10-16T10:00:00.000000Z");
    let meta: Value = serde_json::from_str(&meta).expect("meta JSON");
    assert_eq!(meta["ingest_run_id"], Value::from(first.ingest_run_id));

    let forced_options = options.clone().with_force(true);
    let forced = ingestor_at(&db, "2026-10-16T12:00:00.000000Z")
        .ingest_html(&bytes, Some("Inbox/agenda.htm"), &forced_options)
        .expect("forced ingest");
    assert_eq!(forced.status, IngestStatus::Ingested);
    assert_ne!(forced.ingest_run_id, first.ingest_run_id);
    assert_eq!(forced.content_hash, first.content_hash);

    assert_eq!(count(&connection, "ingest_run"), 2);
    assert_eq!(count(&connection, "tdoc"), 21);
    assert_eq!(count(&connection, "assertion"), 30);
    assert_eq!(
        count_active_assertions(&connection, "decision", SOURCE_HTML),
        21
    );
    assert_eq!(count(&connection, "edge_current"), 9);
    assert_eq!(count(&connection, "conflict"), 5);
    let (first_seen, last_seen, meta): (String, String, String) = connection
        .query_row(
            "SELECT first_seen_at, last_seen_at, raw_meta FROM tdoc WHERE tdoc_number = 'S3-269001'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("tdoc after force");
    assert_eq!(first_seen, "2026-10-16T10:00:00.000000Z");
    assert_eq!(last_seen, "2026-10-16T12:00:00.000000Z");
    let meta: Value = serde_json::from_str(&meta).expect("meta JSON");
    assert_eq!(meta["ingest_run_id"], Value::from(forced.ingest_run_id));

    let statuses: Vec<String> = connection
        .prepare("SELECT status FROM ingest_run ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(statuses, vec!["success".to_owned(), "success".to_owned()]);
}

// ---------------------------------------------------------------------------
// Excel fixture persistence, idempotence and changed workbook
// ---------------------------------------------------------------------------

#[test]
fn excel_ingest_fixture_records_rows_assertions_conflict_and_idempotence() {
    let db = SyntheticMeetingDb::empty();
    let bytes = read_fixture_bytes("agenda/allocation_synthetic.xlsx");
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);
    let first = ingestor_at(&db, "2026-10-16T09:00:00.000000Z")
        .ingest_excel(&bytes, Some("Inbox/allocation_synthetic.xlsx"), &options)
        .expect("ingest excel");

    assert_eq!(first.status, IngestStatus::Ingested);
    assert_eq!(first.row_count, 5);
    assert_eq!(first.edge_count, 1);
    assert_eq!(first.issue_count, 1);
    assert_eq!(first.source_timestamp, None);
    assert_eq!(first.content_hash, sha256_hex(&bytes));

    let connection = db.connect_writable();
    let (kind, endpoint, path, hash, rows, status): (
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
        String,
    ) = connection
        .query_row(
            "SELECT kind, endpoint_id, path, content_hash, row_count, status FROM ingest_run",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .expect("excel ingest run");
    assert_eq!(kind, EXCEL_KIND);
    assert_eq!(endpoint.as_deref(), Some(TEST_ENDPOINT));
    assert_eq!(path.as_deref(), Some("Inbox/allocation_synthetic.xlsx"));
    assert_eq!(hash, first.content_hash);
    assert_eq!(rows, 5);
    assert_eq!(status, "success");

    assert_eq!(count(&connection, "tdoc"), 5);
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "agenda_item"),
        Value::from("5.1")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "title"),
        Value::from("Baseline CR on fictional interface")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "source"),
        Value::from("Firma Alpha")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "type"),
        Value::from("CR")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "for_action"),
        Value::from("Approval")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "avail"),
        Value::from(1)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "treated"),
        Value::from(1)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "state_source"),
        Value::from("excel")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "decision"),
        Value::from("not pursued")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "state_source"),
        Value::from("excel")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269004", "decision"),
        Value::from("open")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269004", "state_source"),
        Value::from("inferred")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269005", "decision"),
        Value::from("withdrawn")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269005", "state_source"),
        Value::from("excel")
    );
    let meta = raw_meta(&connection, "S3-269001");
    assert_eq!(meta["zip_path"], Value::Null);
    assert_eq!(meta["source_timestamp"], Value::Null);
    assert_eq!(meta["ingest_run_id"], Value::from(first.ingest_run_id));
    assert_eq!(meta["raw"]["decision"], Value::from("Revised"));

    // 5 decision assertions + 1 revision edge; all Excel assertions unverified.
    assert_eq!(count(&connection, "assertion"), 6);
    assert_eq!(
        count_active_assertions(&connection, "decision", SOURCE_EXCEL),
        5
    );
    assert_eq!(
        count_active_assertions(&connection, "revision_of", SOURCE_EXCEL),
        1
    );
    let (value, confidence, verified, detail): (String, f64, i64, String) = connection
        .query_row(
            "SELECT value, confidence, verified, detail FROM assertion \
             WHERE source = 'excel' AND subject_ref = 'S3-269004' \
             AND predicate = 'decision' AND active = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("excel inferred decision assertion");
    assert_eq!(value, "open");
    assert_eq!(confidence, 0.5);
    assert_eq!(verified, 0);
    let detail: Value = serde_json::from_str(&detail).expect("detail JSON");
    assert_eq!(detail["state_source"], Value::from("inferred"));
    assert_eq!(detail["source_timestamp"], Value::Null);
    assert_eq!(
        detail["content_hash"],
        Value::from(first.content_hash.as_str())
    );

    let (confidence, verified, source_ref, detail): (f64, i64, String, String) = connection
        .query_row(
            "SELECT confidence, verified, source_ref, detail FROM assertion \
             WHERE source = 'excel' AND subject_ref = 'S3-269001' \
             AND predicate = 'revision_of' AND active = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("excel revision assertion");
    assert_eq!(confidence, 0.5);
    assert_eq!(verified, 0);
    assert_eq!(source_ref, "Inbox/allocation_synthetic.xlsx");
    let detail: Value = serde_json::from_str(&detail).expect("edge detail");
    assert_eq!(detail["reason"], Value::from(""));
    assert_eq!(
        detail["content_hash"],
        Value::from(first.content_hash.as_str())
    );

    // Excel issues are reported in the result but legacy only reconciles
    // conflicts for HTML ingestion.
    assert!(list_conflicts(&connection, Some("open"))
        .expect("conflicts")
        .is_empty());

    // Same content is unchanged; force creates a new run without duplicates.
    let second = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_excel(&bytes, Some("Inbox/allocation_synthetic.xlsx"), &options)
        .expect("second excel");
    assert_eq!(second.status, IngestStatus::Unchanged);
    assert_eq!(second.ingest_run_id, first.ingest_run_id);
    assert_eq!(count(&connection, "ingest_run"), 1);
    assert_eq!(count(&connection, "assertion"), 6);
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "last_seen_at"),
        Value::from("2026-10-16T09:00:00.000000Z")
    );

    let forced = ingestor_at(&db, "2026-10-16T11:00:00.000000Z")
        .ingest_excel(
            &bytes,
            Some("Inbox/allocation_synthetic.xlsx"),
            &options.clone().with_force(true),
        )
        .expect("forced excel");
    assert_eq!(forced.status, IngestStatus::Ingested);
    assert_ne!(forced.ingest_run_id, first.ingest_run_id);
    assert_eq!(count(&connection, "ingest_run"), 2);
    assert_eq!(count(&connection, "assertion"), 6);
    assert_eq!(
        count_active_assertions(&connection, "decision", SOURCE_EXCEL),
        5
    );
    assert_eq!(count(&connection, "conflict"), 0);
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "first_seen_at"),
        Value::from("2026-10-16T09:00:00.000000Z")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "last_seen_at"),
        Value::from("2026-10-16T11:00:00.000000Z")
    );

    // Changed workbook content creates a new run and supersedes the old Excel
    // decision assertion.
    let mut sheets = allocation_sheets_from_fixture();
    let allocation = sheets
        .iter_mut()
        .find(|sheet| sheet.name == "TDoc Allocation")
        .expect("allocation sheet");
    assert_eq!(allocation.rows[2][9], "Revised");
    allocation.rows[2][9] = "Agreed".to_owned();
    let changed_bytes = build_xlsx_stored(&sheets);
    assert_ne!(sha256_hex(&changed_bytes), first.content_hash);

    let changed = ingestor_at(&db, "2026-10-16T12:00:00.000000Z")
        .ingest_excel(
            &changed_bytes,
            Some("Inbox/allocation_synthetic.xlsx"),
            &options,
        )
        .expect("changed excel");
    assert_eq!(changed.status, IngestStatus::Ingested);
    assert_eq!(changed.content_hash, sha256_hex(&changed_bytes));
    assert_eq!(count(&connection, "ingest_run"), 3);
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "decision"),
        Value::from("agreed")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "state_source"),
        Value::from("excel")
    );
    let rows: Vec<(String, i64, i64, Option<i64>)> = connection
        .prepare(
            "SELECT value, active, muted, superseded_by FROM assertion \
             WHERE source = 'excel' AND subject_ref = 'S3-269001' AND predicate = 'decision' \
             ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "revised");
    assert_eq!((rows[0].1, rows[0].2), (0, 1));
    assert_eq!(rows[1].0, "agreed");
    assert_eq!((rows[1].1, rows[1].2), (1, 0));
    let new_id = assertion_id(&connection, "S3-269001", "decision");
    assert_eq!(rows[0].3, Some(new_id));
}

// ---------------------------------------------------------------------------
// Precedence: Excel -> HTML and HTML -> Excel
// ---------------------------------------------------------------------------

#[test]
fn excel_then_html_prefers_html_and_retires_excel_assertions() {
    let db = SyntheticMeetingDb::empty();
    let html_bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let xlsx_bytes = read_fixture_bytes("agenda/allocation_synthetic.xlsx");
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);

    let excel = ingestor_at(&db, "2026-10-16T09:00:00.000000Z")
        .ingest_excel(
            &xlsx_bytes,
            Some("Inbox/allocation_synthetic.xlsx"),
            &options,
        )
        .expect("excel first");
    let html = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html(&html_bytes, Some("Inbox/agenda.htm"), &options)
        .expect("html second");
    assert_eq!(excel.status, IngestStatus::Ingested);
    assert_eq!(html.status, IngestStatus::Ingested);

    let connection = db.connect_writable();
    assert_eq!(count(&connection, "tdoc"), 21);
    assert_eq!(count(&connection, "ingest_run"), 2);

    // HTML overwrites Excel decisions/raw_meta/state and non-empty fields while
    // preserving first_seen_at from Excel.
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "title"),
        Value::from("Merge source one")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "first_seen_at"),
        Value::from("2026-10-16T09:00:00.000000Z")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "last_seen_at"),
        Value::from("2026-10-16T10:00:00.000000Z")
    );
    let meta = raw_meta(&connection, "S3-269003");
    assert_eq!(meta["ingest_run_id"], Value::from(html.ingest_run_id));
    assert_eq!(meta["source_timestamp"], Value::from("2026-10-16T14:37:00"));

    assert_eq!(
        tdoc_value(&connection, "S3-269004", "decision"),
        Value::from("agreed")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269004", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269005", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269005", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269001", "first_seen_at"),
        Value::from("2026-10-16T09:00:00.000000Z")
    );

    // Every Excel assertion is retired once covered by HTML.
    assert_eq!(
        count_active_assertions(&connection, "decision", SOURCE_EXCEL),
        0
    );
    assert_eq!(
        count_active_assertions(&connection, "revision_of", SOURCE_EXCEL),
        0
    );
    let inactive_excel: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM assertion WHERE source = 'excel' \
             AND active = 0 AND muted = 1",
            [],
            |row| row.get(0),
        )
        .expect("inactive excel assertions");
    assert_eq!(inactive_excel, 6);
    assert_eq!(
        count_active_assertions(&connection, "decision", SOURCE_HTML),
        21
    );
    assert_eq!(count(&connection, "edge_current"), 9);
    assert_eq!(
        connected_decision_assertion(&connection, "S3-269004", "agreed"),
        SOURCE_HTML
    );

    // HTML issue conflicts are opened; Excel issues never opened conflicts.
    let open = list_conflicts(&connection, Some("open")).expect("open conflicts");
    assert_eq!(open.len(), 5);
    assert!(open.iter().any(|row| {
        row.predicate == "inferred_open"
            && row.subject_ref == "S3-269000"
            && row.created_at == "2026-10-16T10:00:00.000000Z"
    }));
    assert!(!open.iter().any(|row| row.subject_ref == "S3-269004"));
}

fn connected_decision_assertion(connection: &Connection, subject: &str, value: &str) -> String {
    connection
        .query_row(
            "SELECT source FROM assertion WHERE subject_ref = ?1 AND predicate = 'decision' \
             AND value = ?2 AND active = 1 AND muted = 0",
            [subject, value],
            |row| row.get(0),
        )
        .expect("active decision assertion")
}

#[test]
fn html_then_excel_fills_gaps_and_never_overwrites_html_assertions() {
    let db = SyntheticMeetingDb::empty();
    let html_bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let xlsx_bytes = read_fixture_bytes("agenda/allocation_synthetic.xlsx");
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);

    let html = ingestor_at(&db, "2026-10-16T09:00:00.000000Z")
        .ingest_html(&html_bytes, Some("Inbox/agenda.htm"), &options)
        .expect("html first");
    let excel = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_excel(
            &xlsx_bytes,
            Some("Inbox/allocation_synthetic.xlsx"),
            &options,
        )
        .expect("excel second");
    assert!(excel.ingest_run_id > html.ingest_run_id);

    let connection = db.connect_writable();
    assert_eq!(count(&connection, "tdoc"), 21);

    // Non-empty HTML projection fields, decisions and raw_meta win; last_seen
    // is updated by the Excel observation and first_seen is preserved.
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "title"),
        Value::from("Merge source one")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "topic"),
        Value::from("Synthetic merge topic")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "first_seen_at"),
        Value::from("2026-10-16T09:00:00.000000Z")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269003", "last_seen_at"),
        Value::from("2026-10-16T10:00:00.000000Z")
    );
    let meta = raw_meta(&connection, "S3-269003");
    assert_eq!(meta["ingest_run_id"], Value::from(html.ingest_run_id));
    assert_eq!(meta["source_timestamp"], Value::from("2026-10-16T14:37:00"));
    assert_eq!(
        tdoc_value(&connection, "S3-269004", "decision"),
        Value::from("agreed")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269004", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269005", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-269005", "state_source"),
        Value::from("html")
    );

    // Excel assertions are written and immediately retired as HTML-covered.
    let excel_total: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM assertion WHERE source = 'excel'",
            [],
            |row| row.get(0),
        )
        .expect("excel assertion total");
    assert_eq!(excel_total, 6);
    let excel_active: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM assertion WHERE source = 'excel' AND active = 1",
            [],
            |row| row.get(0),
        )
        .expect("excel active");
    assert_eq!(excel_active, 0);
    assert_eq!(
        count_active_assertions(&connection, "decision", SOURCE_HTML),
        21
    );
    assert_eq!(count(&connection, "edge_current"), 9);
    assert_eq!(
        connected_decision_assertion(&connection, "S3-269001", "revised"),
        SOURCE_HTML
    );
}

#[test]
fn excel_fills_only_missing_fields_and_preserves_html_and_user_state() {
    let db = SyntheticMeetingDb::empty();
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);

    let html = agenda_html(
        &[
            // Blank title/source/type/action/avail/treated; explicit decision.
            make_row(
                "S3-263800",
                &[
                    ("title", ""),
                    ("source", ""),
                    ("type", ""),
                    ("for_action", ""),
                    ("avail", ""),
                    ("treated", ""),
                    ("decision", "revised"),
                ],
            ),
            // Non-empty HTML values must survive Excel.
            make_row(
                "S3-263801",
                &[
                    ("title", "HTML title"),
                    ("source", "Firma HTML"),
                    ("decision", "revised"),
                ],
            ),
            // Simulates a user-owned projection state row.
            make_row("S3-263802", &[("title", "")]),
        ],
        "2026-10-16 09h00",
    );
    ingestor_at(&db, "2026-10-16T09:00:00.000000Z")
        .ingest_html_str(&html, Some("Inbox/agenda.htm"), &options)
        .expect("html first");
    {
        let connection = db.connect_writable();
        connection
            .execute(
                "UPDATE tdoc SET state_source = 'user', decision = 'userchoice', \
                 raw_meta = '{\"user\":true}' WHERE tdoc_number = 'S3-263802'",
                [],
            )
            .expect("seed user state");
    }

    let header = vec![
        "AI",
        "Topic",
        "Temp Doc",
        "Document title",
        "Company",
        "Action",
        "Doc Type",
        "Availability",
        "Handled",
        "TDoc Status",
        "Withdrawn",
        "Superseded By",
        "Baseline",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let row = |tdoc: &str, title: &str, source: &str, decision: &str| -> Vec<String> {
        vec![
            "9.1".to_owned(),
            "Excel topic".to_owned(),
            tdoc.to_owned(),
            title.to_owned(),
            source.to_owned(),
            "Decision".to_owned(),
            "CR".to_owned(),
            "Yes".to_owned(),
            "No".to_owned(),
            decision.to_owned(),
            "No".to_owned(),
            String::new(),
            String::new(),
        ]
    };
    let workbook = build_xlsx_stored(&[XlsxSheet::new(
        "TDoc Allocation",
        vec![
            header,
            row("S3-263800", "Excel title", "Firma Excel", "agreed"),
            row("S3-263801", "Excel override", "Firma Excel", "agreed"),
            row("S3-263802", "Excel fills title", "Firma Excel", "agreed"),
        ],
    )]);

    ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_excel(&workbook, Some("Inbox/allocation.xlsx"), &options)
        .expect("excel second");
    let connection = db.connect_writable();

    // Blank fields are filled from Excel; decision/raw_meta remain HTML.
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "title"),
        Value::from("Excel title")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "source"),
        Value::from("Firma Excel")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "type"),
        Value::from("CR")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "for_action"),
        Value::from("Decision")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "avail"),
        Value::from(1)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "treated"),
        Value::from(0)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263800", "state_source"),
        Value::from("html")
    );
    let meta = raw_meta(&connection, "S3-263800");
    assert_eq!(meta["ingest_run_id"], Value::from(1));

    // Existing non-empty HTML fields and state are never overwritten.
    assert_eq!(
        tdoc_value(&connection, "S3-263801", "title"),
        Value::from("HTML title")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263801", "source"),
        Value::from("Firma HTML")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263801", "decision"),
        Value::from("revised")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263801", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        raw_meta(&connection, "S3-263801")["ingest_run_id"],
        Value::from(1)
    );

    // User-owned state is preserved while its missing title is filled.
    assert_eq!(
        tdoc_value(&connection, "S3-263802", "title"),
        Value::from("Excel fills title")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263802", "decision"),
        Value::from("userchoice")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263802", "state_source"),
        Value::from("user")
    );
    assert_eq!(
        raw_meta(&connection, "S3-263802"),
        serde_json::json!({"user": true})
    );
}

// ---------------------------------------------------------------------------
// Changed HTML and placeholder/provisional handling
// ---------------------------------------------------------------------------

#[test]
fn changed_html_supersedes_assertion_and_preserves_first_seen_and_blanks() {
    let db = SyntheticMeetingDb::empty();
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);

    let first_html = agenda_html(
        &[make_row("S3-263700", &[("title", "Original title")])],
        "2026-10-16 10h00",
    );
    let first = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html_str(&first_html, Some("Inbox/agenda.htm"), &options)
        .expect("first html");
    assert_eq!(first.status, IngestStatus::Ingested);
    assert_eq!(first.issue_count, 1);

    let second_html = agenda_html(
        &[make_row(
            "S3-263700",
            &[("title", ""), ("decision", "agreed")],
        )],
        "2026-10-16 11h00",
    );
    let second = ingestor_at(&db, "2026-10-16T11:00:00.000000Z")
        .ingest_html_str(&second_html, Some("Inbox/agenda.htm"), &options)
        .expect("second html");
    assert_eq!(second.status, IngestStatus::Ingested);
    assert_eq!(second.issue_count, 0);
    assert_ne!(second.content_hash, first.content_hash);
    assert_ne!(second.ingest_run_id, first.ingest_run_id);

    let connection = db.connect_writable();
    assert_eq!(count(&connection, "ingest_run"), 2);
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "title"),
        Value::from("Original title")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "decision"),
        Value::from("agreed")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "first_seen_at"),
        Value::from("2026-10-16T10:00:00.000000Z")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "last_seen_at"),
        Value::from("2026-10-16T11:00:00.000000Z")
    );

    let rows: Vec<AssertionState> = connection
        .prepare(
            "SELECT id, value, active, muted, superseded_by, verified, confidence \
             FROM assertion WHERE subject_ref = 'S3-263700' AND predicate = 'decision' \
             ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    let old = &rows[0];
    let new = &rows[1];
    assert_eq!(old.1, "open");
    assert_eq!((old.2, old.3, old.5, old.6), (0, 1, 0, 0.5));
    assert_eq!(old.4, Some(new.0));
    assert_eq!(new.1, "agreed");
    assert_eq!((new.2, new.3, new.5, new.6), (1, 0, 1, 1.0));
}

#[test]
fn agenda_ingest_promotes_provisional_tdoc_and_preserves_is_tracked() {
    let db = SyntheticMeetingDb::empty();
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);
    {
        let connection = db.connect_writable();
        connection
            .execute(
                "INSERT INTO tdoc(tdoc_number, agenda_item, topic, title, source, type, \
                 for_action, avail, treated, treated_note, decision, state_source, \
                 first_seen_at, last_seen_at, is_tracked, is_provisional, raw_meta) \
                 VALUES ('S3-263700', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
                 'open', 'filename', '2026-10-01T00:00:00.000000Z', '2026-10-01T00:00:00.000000Z', \
                 1, 1, '{\"discovered_by\":\"filename\"}')",
                [],
            )
            .expect("seed provisional tdoc");
    }
    let html = agenda_html(
        &[make_row(
            "S3-263700",
            &[("title", "Promoted title"), ("decision", "agreed")],
        )],
        "2026-10-16 10h00",
    );
    ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html_str(&html, None, &options)
        .expect("ingest html");
    let connection = db.connect_writable();
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "title"),
        Value::from("Promoted title")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "decision"),
        Value::from("agreed")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "state_source"),
        Value::from("html")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "is_provisional"),
        Value::from(0)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "is_tracked"),
        Value::from(1)
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "first_seen_at"),
        Value::from("2026-10-01T00:00:00.000000Z")
    );
    assert_eq!(
        tdoc_value(&connection, "S3-263700", "last_seen_at"),
        Value::from("2026-10-16T10:00:00.000000Z")
    );
    let meta = raw_meta(&connection, "S3-263700");
    assert_eq!(meta["ingest_run_id"], Value::from(1));
}

// ---------------------------------------------------------------------------
// User decisions and conflict lifecycle
// ---------------------------------------------------------------------------

fn insert_user_decision(connection: &Connection, subject: &str, value: &str) -> i64 {
    connection
        .execute(
            "INSERT INTO assertion(subject_kind, subject_ref, predicate, value, source, \
             confidence, verified, active, muted, observed_at, detail) \
             VALUES ('tdoc', ?1, 'decision', ?2, 'user', 0.5, 0, 1, 0, \
             '2026-10-16T08:00:00.000000Z', 'user decision')",
            [subject, value],
        )
        .expect("insert user decision assertion");
    connection.last_insert_rowid()
}

#[test]
fn user_decision_conflict_opens_merges_on_force_and_closes_when_html_agrees() {
    let db = SyntheticMeetingDb::empty();
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);
    let user_id = insert_user_decision(&db.connect_writable(), "S3-263700", "agreed");

    let html1 = agenda_html(
        &[make_row("S3-263700", &[("decision", "withdrawn")])],
        "2026-10-16 10h00",
    );
    let first = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html_str(&html1, Some("Inbox/agenda.htm"), &options)
        .expect("html disagreeing with user");
    let connection = db.connect_writable();
    let html1_id = assertion_id(&connection, "S3-263700", "decision");
    assert_ne!(html1_id, user_id);

    let conflicts = list_conflicts(&connection, Some("open")).expect("open conflict");
    assert_eq!(conflicts.len(), 1);
    let conflict = &conflicts[0];
    assert_eq!(conflict.predicate, "decision");
    assert_eq!(conflict.subject_ref, "S3-263700");
    assert_eq!(conflict.assertion_ids, vec![user_id, html1_id]);
    assert_eq!(conflict.status, "open");
    assert_eq!(conflict.resolution, None);
    assert_eq!(conflict.resolved_at, None);
    assert_eq!(conflict.created_at, "2026-10-16T10:00:00.000000Z");
    let raw_ids: String = connection
        .query_row(
            "SELECT assertion_ids FROM conflict WHERE id = ?1",
            [conflict.id],
            |row| row.get(0),
        )
        .expect("raw assertion ids");
    assert_eq!(raw_ids, format!("[{user_id}, {html1_id}]"));
    let (user_verified, user_active): (i64, i64) = connection
        .query_row(
            "SELECT verified, active FROM assertion WHERE id = ?1",
            [user_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("user assertion");
    assert_eq!((user_verified, user_active), (0, 1));

    // Forced re-ingest of the same HTML merges into the existing open conflict
    // without duplicating assertions or conflict rows.
    ingestor_at(&db, "2026-10-16T10:30:00.000000Z")
        .ingest_html_str(
            &html1,
            Some("Inbox/agenda.htm"),
            &options.clone().with_force(true),
        )
        .expect("forced re-ingest");
    assert_eq!(count(&connection, "assertion"), 2);
    assert_eq!(count(&connection, "conflict"), 1);
    let conflict_after_force = list_conflicts(&connection, Some("open")).expect("open conflict");
    assert_eq!(
        conflict_after_force[0].assertion_ids,
        vec![user_id, html1_id]
    );
    assert_eq!(
        conflict_after_force[0].created_at,
        "2026-10-16T10:00:00.000000Z"
    );

    // Changed HTML agreeing with the user re-verifies the user assertion and
    // resolves the conflict with `html_agrees`.
    let html2 = agenda_html(
        &[make_row("S3-263700", &[("decision", "Agreed")])],
        "2026-10-16 11h00",
    );
    ingestor_at(&db, "2026-10-16T11:00:00.000000Z")
        .ingest_html_str(&html2, Some("Inbox/agenda.htm"), &options)
        .expect("html agreeing with user");
    let all = list_conflicts(&connection, None).expect("all conflicts");
    assert_eq!(all.len(), 1);
    let resolved = &all[0];
    assert_eq!(resolved.id, conflict.id);
    assert_eq!(resolved.status, "resolved");
    assert_eq!(resolved.resolution.as_deref(), Some("html_agrees"));
    assert_eq!(
        resolved.resolved_at.as_deref(),
        Some("2026-10-16T11:00:00.000000Z")
    );
    assert_eq!(resolved.assertion_ids, vec![user_id, html1_id]);
    let raw_ids: String = connection
        .query_row(
            "SELECT assertion_ids FROM conflict WHERE id = ?1",
            [conflict.id],
            |row| row.get(0),
        )
        .expect("resolved raw ids");
    assert_eq!(raw_ids, format!("[{user_id}, {html1_id}]"));
    let (user_verified, user_active, user_muted): (i64, i64, i64) = connection
        .query_row(
            "SELECT verified, active, muted FROM assertion WHERE id = ?1",
            [user_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("re-verified user assertion");
    assert_eq!((user_verified, user_active, user_muted), (1, 1, 0));

    let html2_id = assertion_id(&connection, "S3-263700", "decision");
    assert_ne!(html2_id, html1_id);
    let (old_active, old_muted, old_superseded, old_verified): (i64, i64, Option<i64>, i64) =
        connection
            .query_row(
                "SELECT active, muted, superseded_by, verified FROM assertion WHERE id = ?1",
                [html1_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("old html assertion");
    assert_eq!(
        (old_active, old_muted, old_superseded),
        (0, 1, Some(html2_id))
    );
    assert_eq!(old_verified, 1);
    assert_eq!(first.status, IngestStatus::Ingested);

    let (new_value, new_verified): (String, i64) = connection
        .query_row(
            "SELECT value, verified FROM assertion WHERE id = ?1",
            [html2_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("new html assertion");
    assert_eq!(new_value, "agreed");
    assert_eq!(new_verified, 1);
}

#[test]
fn html_agreeing_with_user_verifies_without_creating_conflict() {
    let db = SyntheticMeetingDb::empty();
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);
    let user_id = insert_user_decision(&db.connect_writable(), "S3-263700", "agreed");
    let html = agenda_html(
        &[make_row("S3-263700", &[("decision", "Agreed")])],
        "2026-10-16 10h00",
    );
    ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html_str(&html, None, &options)
        .expect("html agreeing");
    let connection = db.connect_writable();
    assert_eq!(count(&connection, "conflict"), 0);
    let verified: i64 = connection
        .query_row(
            "SELECT verified FROM assertion WHERE id = ?1",
            [user_id],
            |row| row.get(0),
        )
        .expect("user verified");
    assert_eq!(verified, 1);
}

#[test]
fn public_conflict_helpers_merge_parse_and_close_rows() {
    let db = SyntheticMeetingDb::empty();
    let connection = db.connect_writable();
    let id = open_conflict(
        &connection,
        "decision",
        "S3-263700",
        &[3],
        "2026-10-16T10:00:00.000000Z",
    )
    .expect("open conflict");
    let same = open_conflict(
        &connection,
        "decision",
        "S3-263700",
        &[3, 7],
        "2026-10-16T10:01:00.000000Z",
    )
    .expect("merge conflict");
    assert_eq!(id, same);
    let rows = list_conflicts(&connection, Some("open")).expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].assertion_ids, vec![3, 7]);
    assert_eq!(rows[0].created_at, "2026-10-16T10:00:00.000000Z");

    // Tolerant legacy parsing of malformed/unexpected assertion_ids values.
    connection
        .execute(
            "UPDATE conflict SET assertion_ids = '1' WHERE id = ?1",
            [id],
        )
        .expect("seed malformed ids");
    let rows = list_conflicts(&connection, Some("open")).expect("list malformed");
    assert!(rows[0].assertion_ids.is_empty());
    let merged = open_conflict(
        &connection,
        "decision",
        "S3-263700",
        &[9],
        "2026-10-16T10:02:00.000000Z",
    )
    .expect("replace malformed ids");
    assert_eq!(merged, id);
    let rows = list_conflicts(&connection, Some("open")).expect("list after merge");
    assert_eq!(rows[0].assertion_ids, vec![9]);

    let updated = close_conflict(
        &connection,
        "decision",
        "S3-263700",
        "accept_html",
        "2026-10-16T10:03:00.000000Z",
    )
    .expect("close conflict");
    assert_eq!(updated, 1);
    let rows = list_conflicts(&connection, None).expect("all");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "resolved");
    assert_eq!(rows[0].resolution.as_deref(), Some("accept_html"));
    assert_eq!(
        rows[0].resolved_at.as_deref(),
        Some("2026-10-16T10:03:00.000000Z")
    );
    assert_eq!(
        close_conflict(&connection, "decision", "missing", "x", "t").unwrap(),
        0
    );
}

// ---------------------------------------------------------------------------
// select_latest_agenda
// ---------------------------------------------------------------------------

#[test]
fn select_latest_agenda_prefers_newest_timestamp_then_name_and_preserves_paths() {
    assert_eq!(DEFAULT_AGENDA_PATTERN, "AgendaWithTdocAllocation_*.htm");
    let names = [
        "AgendaWithTdocAllocation_2026-10-16_09h00.htm",
        "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
        "unrelated.htm",
    ];
    assert_eq!(
        select_latest_agenda(names).as_deref(),
        Some("AgendaWithTdocAllocation_2026-10-16_14h37.htm")
    );
    assert_eq!(select_latest_agenda(["unrelated.htm"]), None);
    assert_eq!(select_latest_agenda(Vec::<String>::new()), None);

    let paths = [
        "Inbox/AgendaWithTdocAllocation_2026-10-15_09h00.htm",
        "Inbox/AgendaWithTdocAllocation_2026-10-16_09h00.htm",
    ];
    assert_eq!(
        select_latest_agenda(paths).as_deref(),
        Some("Inbox/AgendaWithTdocAllocation_2026-10-16_09h00.htm")
    );

    // Same filename timestamp: full name (including path) breaks ties.
    let tie = [
        "Archive/AgendaWithTdocAllocation_2026-10-16_09h00.htm",
        "Inbox/AgendaWithTdocAllocation_2026-10-16_09h00.htm",
        "Inbox/AgendaWithTdocAllocation_2026-10-16_09h00_b.htm",
    ];
    assert_eq!(
        select_latest_agenda(tie).as_deref(),
        Some("Inbox/AgendaWithTdocAllocation_2026-10-16_09h00_b.htm")
    );

    // No filename timestamp: key falls back to empty timestamp then name.
    let untimed = [
        "AgendaWithTdocAllocation_b.htm",
        "AgendaWithTdocAllocation_a.htm",
        "AgendaWithTdocAllocation_2026-10-16_09h00.htm",
    ];
    assert_eq!(
        select_latest_agenda(untimed).as_deref(),
        Some("AgendaWithTdocAllocation_2026-10-16_09h00.htm")
    );
    let untimed_only = [
        "AgendaWithTdocAllocation_a.htm",
        "AgendaWithTdocAllocation_c.htm",
        "AgendaWithTdocAllocation_b.htm",
    ];
    assert_eq!(
        select_latest_agenda(untimed_only).as_deref(),
        Some("AgendaWithTdocAllocation_c.htm")
    );

    // Pattern is matched case-sensitively against the POSIX basename.
    let custom = [
        "Docs/agenda_2026.htm",
        "Docs/Agenda_2026-10-16_14h37.htm",
        "Docs/Agenda_2026-10-16_14h38.txt",
        "Docs/Agenda_2026-10-16_09h00.htm",
    ];
    assert_eq!(
        select_latest_agenda_with_pattern(custom, "Agenda_*.htm").as_deref(),
        Some("Docs/Agenda_2026-10-16_14h37.htm")
    );
    assert_eq!(
        select_latest_agenda_with_pattern(
            ["AgendaWithTdocAllocation_2026-10-16_14h37.htm"],
            "agenda*"
        ),
        None
    );
    assert_eq!(
        select_latest_agenda_with_pattern(
            [
                "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
                "AgendaWithTdocAllocation_2026-10-16_14h38.htm",
            ],
            "AgendaWithTdocAllocation_????-??-??_??h??.htm"
        )
        .as_deref(),
        Some("AgendaWithTdocAllocation_2026-10-16_14h38.htm")
    );
}

// ---------------------------------------------------------------------------
// Errors, free functions and atomic rollback
// ---------------------------------------------------------------------------

#[test]
fn invalid_or_failing_inputs_leave_database_unchanged() {
    let db = SyntheticMeetingDb::empty();
    let connection = db.connect_writable();
    let options = IngestOptions::default().with_endpoint_id(TEST_ENDPOINT);

    // Invalid workbook bytes fail before opening a transaction.
    let error = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_excel(b"not a zip workbook", None, &options)
        .expect_err("invalid excel");
    assert!(
        matches!(error, AgendaIngestError::Excel(_)),
        "unexpected error: {error}"
    );
    assert_eq!(count(&connection, "ingest_run"), 0);
    assert_eq!(count(&connection, "tdoc"), 0);
    assert_eq!(count(&connection, "assertion"), 0);
    assert_eq!(count(&connection, "conflict"), 0);

    // Workbook without a TDoc header fails cleanly.
    let no_header = build_xlsx_stored(&[XlsxSheet::new(
        "Sheet1",
        vec![vec!["Just".to_owned(), "notes".to_owned()]],
    )]);
    let error = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_excel(&no_header, None, &options)
        .expect_err("missing header");
    assert!(matches!(error, AgendaIngestError::Excel(_)));
    assert_eq!(count(&connection, "ingest_run"), 0);

    // Unsupported explicit HTML encoding fails during parsing.
    let bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let error = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html(
            &bytes,
            None,
            &options.clone().with_encoding_override("bogus-encoding"),
        )
        .expect_err("bad encoding");
    assert!(
        matches!(
            &error,
            AgendaIngestError::Html(glue_meetings::ingest::agenda_html::AgendaHtmlError::UnsupportedEncoding(label))
                if label == "bogus-encoding"
        ),
        "unexpected error: {error}"
    );
    assert_eq!(count(&connection, "ingest_run"), 0);
    assert_eq!(count(&connection, "tdoc"), 0);

    // Missing file helper.
    let missing = tempdir().expect("tempdir").path().join("missing.htm");
    let error = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html_file(&missing, None, &options)
        .expect_err("missing file");
    assert!(matches!(error, AgendaIngestError::ReadFile { .. }));
    assert_eq!(count(&connection, "ingest_run"), 0);

    // Mid-transaction SQLite failure rolls back the run, TDocs, assertions and
    // conflicts together.
    let html = agenda_html(
        &[make_row("S3-263700", &[("decision", "revised")])],
        "2026-10-16 10h00",
    );
    connection
        .execute_batch(
            "CREATE TRIGGER fail_assertion BEFORE INSERT ON assertion \
             BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
        )
        .expect("create failure trigger");
    let error = ingestor_at(&db, "2026-10-16T10:00:00.000000Z")
        .ingest_html_str(&html, Some("Inbox/agenda.htm"), &options)
        .expect_err("trigger failure");
    assert!(
        matches!(error, AgendaIngestError::Sqlite(_)),
        "unexpected error: {error}"
    );
    assert_eq!(count(&connection, "ingest_run"), 0);
    assert_eq!(count(&connection, "tdoc"), 0);
    assert_eq!(count(&connection, "assertion"), 0);
    assert_eq!(count(&connection, "conflict"), 0);
    connection
        .execute_batch("DROP TRIGGER fail_assertion;")
        .expect("drop trigger");
}

#[test]
fn free_functions_and_connection_entry_points_ingest_fixture_bytes() {
    let holder = SyntheticMeetingDb::empty();
    let db: MirkoDb = holder.db();
    let policy = SessionPolicy::sa3();
    let bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let options = IngestOptions::default()
        .with_endpoint_id(TEST_ENDPOINT)
        .with_source_ref("custom/source-ref");
    let result = ingest_html(&db, &policy, &bytes, Some("Inbox/agenda.htm"), &options)
        .expect("free ingest html");
    assert_eq!(result.status, IngestStatus::Ingested);
    let connection = db.connect_writable().expect("connection");
    let source_ref: String = connection
        .query_row(
            "SELECT source_ref FROM assertion WHERE subject_ref = 'S3-269001' \
             AND predicate = 'decision' AND active = 1",
            [],
            |row| row.get(0),
        )
        .expect("assertion source_ref");
    assert_eq!(source_ref, "custom/source-ref");
    let endpoint: Option<String> = connection
        .query_row("SELECT endpoint_id FROM ingest_run LIMIT 1", [], |row| {
            row.get(0)
        })
        .expect("run endpoint");
    assert_eq!(endpoint.as_deref(), Some(TEST_ENDPOINT));

    let xlsx = read_fixture_bytes("agenda/allocation_synthetic.xlsx");
    let excel = ingest_excel(&db, &policy, &xlsx, Some("Inbox/allocation.xlsx"), &options)
        .expect("free ingest excel");
    assert_eq!(excel.status, IngestStatus::Ingested);
    assert_eq!(count(&connection, "ingest_run"), 2);

    let mut connection = db.connect_writable().expect("connection");
    let observed = "2026-10-16T12:00:00.000000Z";
    let in_conn = glue_meetings::ingest::agenda::ingest_html_in_connection(
        &mut connection,
        &policy,
        &bytes,
        Some("Inbox/agenda.htm"),
        &options.clone().with_force(true),
        observed,
    )
    .expect("connection ingest html");
    assert_eq!(in_conn.status, IngestStatus::Ingested);
    assert_eq!(count(&connection, "ingest_run"), 3);
    let excel_in_conn = glue_meetings::ingest::agenda::ingest_excel_in_connection(
        &mut connection,
        &policy,
        &xlsx,
        Some("Inbox/allocation.xlsx"),
        &options.clone().with_force(true),
        observed,
    )
    .expect("connection ingest excel");
    assert_eq!(excel_in_conn.status, IngestStatus::Ingested);
    assert_eq!(count(&connection, "ingest_run"), 4);
    assert_eq!(
        content_hash(&bytes),
        result.content_hash,
        "public content hash helper matches"
    );
}

#[test]
fn timestamp_and_conflict_row_types_serialize_deterministically() {
    let stamp = moment("2026-10-16T13:00:00.123456Z");
    assert_eq!(format_utc_timestamp(stamp), "2026-10-16T13:00:00.123456Z");
    let row = ConflictRow {
        id: 1,
        predicate: "decision".to_owned(),
        subject_ref: "S3-263700".to_owned(),
        assertion_ids: vec![1, 2],
        status: "open".to_owned(),
        resolution: None,
        created_at: "2026-10-16T13:00:00.123456Z".to_owned(),
        resolved_at: None,
    };
    let json = serde_json::to_string(&row).expect("serialize conflict row");
    let round_trip: ConflictRow = serde_json::from_str(&json).expect("deserialize conflict row");
    assert_eq!(round_trip, row);
}
