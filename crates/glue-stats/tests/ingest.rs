//! Stats raw snapshot normalization tests (P4-06).
//!
//! Synthetic offline `meetings.json` + `part_*.json` snapshots cover the
//! legacy normalization semantics, ownership versions, atomic rebuild/backup
//! invariants and the legacy presence/filter invariants.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::db;
use glue_stats::db::{
    backup_path, rebuild_stats_database, validate_stats_database, StatsDb, StatsDbError,
};
use glue_stats::ingest::{
    ingest_raw_dir, normalize_into_connection, IngestError, IngestOptions, IngestOutcome,
    DEFAULT_RESULTS_PER_PAGE, MAX_RESOLUTION_VERSION,
};
use glue_stats::resolve::Resolver;
use glue_stats::schema::ensure_stats_schema;
use glue_stats::snapshots::{record_fetch_log, store_snapshot};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::tempdir;

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn decided_at() -> Option<DateTime<Utc>> {
    Some(
        DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
    )
}

fn options() -> IngestOptions {
    IngestOptions {
        results_per_page: DEFAULT_RESULTS_PER_PAGE,
        decided_at: decided_at(),
    }
}

fn memory_db() -> Connection {
    let mut conn = db::open_in_memory().unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    conn
}

/// Comprehensive synthetic fixture: OR/WS/AH/online/cancelled meetings,
/// multi-org/person rows, role map cases, presence quirks, portal countries,
/// legacy map names, `.NET`/raw/invalid dates, missing optional fields,
/// missing part file and orphan part file.
fn write_full_fixture(raw: &Path) {
    fs::create_dir_all(raw).unwrap();
    write_json(
        &raw.join("meetings.json"),
        &json!([
            {
                "Id": 100,
                "TBId": 369,
                "TB": "3GPP SA 3",
                "Type": "OR",
                "Title": "SA3#100",
                "ShortTitle": "SA3#100",
                "StartDate": "/Date(1704067200000+0100)/",
                "EndDate": "2024-01-03 18:00:00",
                "Location": "  Munich ",
                "DocCount": 42,
                "Status": "New",
                "Attendeesf2f": 7
            },
            {
                "Id": 102,
                "TBId": 370,
                "TB": "3GPP RAN 2",
                "Type": "AH",
                "Title": "RAN2 AH online",
                "ShortTitle": "RAN2 AH",
                "StartDate": "/Date(1705276800000)/",
                "EndDate": "/Date(1705363200000)/",
                "Location": " Online ",
                "DocCount": 0,
                "Status": "Cancelled",
                "Attendeesf2f": 0
            },
            {
                "Id": 103,
                "TBId": 369,
                "TB": "3GPP SA 3",
                "Type": "WS",
                "Title": "SA3 workshop",
                "ShortTitle": "SA3 WS",
                "StartDate": "/Date(1706745600000)/",
                "Location": "Paris"
            },
            {
                "Id": 104,
                "Type": "OR",
                "StartDate": "not-a-date"
            },
            {
                "Id": 105,
                "TB": "3GPP SA 3",
                "Type": "OR",
                "Title": "No part snapshot",
                "Status": "Cancelled",
                "StartDate": "/Date(1707955200000)/"
            }
        ]),
    );

    write_json(
        &raw.join("part_100.json"),
        &json!([
            {
                "ParticipantId": 1001,
                "PersonId": 501,
                "Firstname": " Alice ",
                "Lastname": " Smith ",
                "HiringOrganisation": {
                    "ShortName": "ERICSSON",
                    "Name": "Ericsson AB",
                    "Country": { "Name": "SWEDEN" }
                },
                "RepresentingOrganisation": {
                    "ShortName": "Nokia",
                    "Name": "Nokia Corporation",
                    "Country": { "Name": "FINLAND" }
                },
                "Role": { "Name": "Delegate" },
                "PresenceType": 2,
                "PresenceStatus": 1,
                "RegistrationDate": "/Date(1704153600000+0100)/",
                "LastPresenceConfirmationDate": "/Date(1704240000123+0100)/"
            },
            {
                "ParticipantId": 1002,
                "Firstname": "Bob",
                "HiringOrganisation": {
                    "ShortName": null,
                    "Name": "HUAWEI",
                    "Country": { "Name": "CHINA" }
                },
                "Role": { "Name": "Vice Chair" },
                "PresenceType": 2,
                "PresenceStatus": "0",
                "LastPresenceConfirmationDate": "not-a-date"
            },
            {
                "ParticipantId": 1003,
                "PersonId": 501,
                "Firstname": "Alicia",
                "Lastname": "Jones",
                "HiringOrganisation": {
                    "ShortName": "Some Brand New Startup",
                    "Country": { "Name": "MARS" }
                },
                "RepresentingOrganisation": {
                    "ShortName": "Acme Rep",
                    "Country": { "Name": "TAIWAN" }
                },
                "Role": { "Name": "Chair" },
                "PresenceType": 1,
                "PresenceStatus": null,
                "RegistrationDate": ""
            }
        ]),
    );

    write_json(
        &raw.join("part_102.json"),
        &json!([
            {
                "ParticipantId": 2001,
                "PersonId": 601,
                "Firstname": "Cara",
                "Lastname": "Online",
                "HiringOrganisation": {
                    "ShortName": "Nokia",
                    "Country": { "Name": "FINLAND" }
                },
                "RepresentingOrganisation": {
                    "ShortName": "Nokia",
                    "Country": { "Name": "FINLAND" }
                },
                "Role": { "Name": "Subgroup chair" },
                "PresenceType": 2,
                "PresenceStatus": 1
            },
            {
                "ParticipantId": 2002,
                "PersonId": 602,
                "Firstname": "Dan",
                "Lastname": "Online",
                "HiringOrganisation": {
                    "ShortName": "HUAWEI",
                    "Country": { "Name": "CHINA" }
                },
                "RepresentingOrganisation": {
                    "ShortName": "ERICSSON",
                    "Country": { "Name": "SWEDEN" }
                },
                "Role": { "Name": "Staff" },
                "PresenceType": 0,
                "PresenceStatus": 0
            }
        ]),
    );

    write_json(
        &raw.join("part_103.json"),
        &json!([
            {
                "ParticipantId": 3001,
                "PersonId": 501,
                "Firstname": "Alice",
                "Lastname": "Smith",
                "HiringOrganisation": {
                    "ShortName": "ERICSSON",
                    "Country": { "Name": "SWEDEN" }
                },
                "RepresentingOrganisation": {
                    "ShortName": "Nokia",
                    "Country": { "Name": "FINLAND" }
                },
                "Role": { "Name": "Chair" },
                "PresenceType": 2,
                "PresenceStatus": 1,
                "RegistrationDate": "/Date(1486076400000+0100)/",
                "LastPresenceConfirmationDate": "/Date(1486134104263+0100)/"
            },
            {
                "ParticipantId": 3002,
                "PersonId": 701,
                "PresenceStatus": "",
                "Role": { "Name": " " }
            }
        ]),
    );

    write_json(
        &raw.join("part_104.json"),
        &json!([
            {
                "ParticipantId": 4001,
                "Firstname": " Eve ",
                "Lastname": "Raw",
                "HiringOrganisation": {
                    "ShortName": "XYZ Unknown Co",
                    "Country": { "Name": "HONG KONG" }
                },
                "RepresentingOrganisation": {},
                "Role": { "Name": "Rapporteur" },
                "PresenceType": 2,
                "PresenceStatus": "false",
                "RegistrationDate": "2024-03-04 05:06:07",
                "LastPresenceConfirmationDate": null
            }
        ]),
    );

    // Orphan part for a meeting id absent from meetings.json.
    write_json(&raw.join("part_999.json"), &json!([]));
    // Files that must not be scanned as participant snapshots.
    fs::write(raw.join("part_abc.json"), b"not json").unwrap();
    fs::write(raw.join("part_100.json.bak"), b"not json").unwrap();
    fs::write(raw.join("notes.txt"), b"ignore me").unwrap();
}

#[derive(Debug, PartialEq)]
struct MeetingRow {
    tb_id: Option<i64>,
    tb: Option<String>,
    group_code: Option<String>,
    meeting_type: Option<String>,
    title: Option<String>,
    short_title: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
    location: Option<String>,
    online: i64,
    doc_count: Option<i64>,
    cancelled: i64,
    truncated: i64,
    f2f_reported: Option<i64>,
    weight: f64,
}

fn meeting_row(conn: &Connection, meeting_id: i64) -> Option<MeetingRow> {
    conn.query_row(
        "SELECT tb_id, tb, group_code, type, title, short_title, start_date, \
         end_date, location, online, doc_count, cancelled, truncated, \
         f2f_reported, weight FROM meeting WHERE meeting_id = ?1",
        params![meeting_id],
        |row| {
            Ok(MeetingRow {
                tb_id: row.get(0)?,
                tb: row.get(1)?,
                group_code: row.get(2)?,
                meeting_type: row.get(3)?,
                title: row.get(4)?,
                short_title: row.get(5)?,
                start_date: row.get(6)?,
                end_date: row.get(7)?,
                location: row.get(8)?,
                online: row.get(9)?,
                doc_count: row.get(10)?,
                cancelled: row.get(11)?,
                truncated: row.get(12)?,
                f2f_reported: row.get(13)?,
                weight: row.get(14)?,
            })
        },
    )
    .ok()
}

#[derive(Debug, PartialEq)]
struct AttendanceRow {
    person_id: i64,
    meeting_id: i64,
    hiring_org_id: i64,
    representing_org_id: Option<i64>,
    role_raw: Option<String>,
    role_class: Option<String>,
    presence_type: Option<i64>,
    presence_confirmed: Option<i64>,
    registered_at: Option<String>,
    confirmed_at: Option<String>,
    registration_country: Option<String>,
    legacy_owner_country: Option<String>,
    resolution_version: i64,
}

fn attendance_row(conn: &Connection, participant_id: i64) -> AttendanceRow {
    conn.query_row(
        "SELECT person_id, meeting_id, hiring_org_id, representing_org_id, role_raw, \
         role_class, presence_type, presence_confirmed, registered_at, confirmed_at, \
         registration_country, legacy_owner_country, resolution_version \
         FROM attendance WHERE participant_id = ?1",
        params![participant_id],
        |row| {
            Ok(AttendanceRow {
                person_id: row.get(0)?,
                meeting_id: row.get(1)?,
                hiring_org_id: row.get(2)?,
                representing_org_id: row.get(3)?,
                role_raw: row.get(4)?,
                role_class: row.get(5)?,
                presence_type: row.get(6)?,
                presence_confirmed: row.get(7)?,
                registered_at: row.get(8)?,
                confirmed_at: row.get(9)?,
                registration_country: row.get(10)?,
                legacy_owner_country: row.get(11)?,
                resolution_version: row.get(12)?,
            })
        },
    )
    .unwrap()
}

#[derive(Debug, PartialEq)]
struct OwnershipRow {
    id: i64,
    org_id: i64,
    version: i64,
    ultimate_org_id: Option<i64>,
    registration_country: Option<String>,
    owner_country: Option<String>,
    worker_country: Option<String>,
    method: String,
    confidence: f64,
    evidence_url: Option<String>,
    decided_at: String,
    decided_by: Option<String>,
}

fn ownership_rows(conn: &Connection, version: i64) -> Vec<OwnershipRow> {
    let mut stmt = conn
        .prepare(
            "SELECT id, org_id, version, ultimate_org_id, registration_country, \
             owner_country, worker_country, method, confidence, evidence_url, \
             decided_at, decided_by FROM org_ownership WHERE version = ?1 \
             ORDER BY id",
        )
        .unwrap();
    stmt.query_map(params![version], |row| {
        Ok(OwnershipRow {
            id: row.get(0)?,
            org_id: row.get(1)?,
            version: row.get(2)?,
            ultimate_org_id: row.get(3)?,
            registration_country: row.get(4)?,
            owner_country: row.get(5)?,
            worker_country: row.get(6)?,
            method: row.get(7)?,
            confidence: row.get(8)?,
            evidence_url: row.get(9)?,
            decided_at: row.get(10)?,
            decided_by: row.get(11)?,
        })
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn outcome_counts(
    outcome: &IngestOutcome,
) -> (usize, usize, usize, usize, usize, usize, usize, usize) {
    (
        outcome.meetings,
        outcome.persons,
        outcome.orgs,
        outcome.aliases,
        outcome.ownership_rows,
        outcome.attendance,
        outcome.cancelled,
        outcome.truncated,
    )
}

#[test]
fn full_fixture_normalizes_exact_rows_and_counts() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    write_full_fixture(&raw);
    let resolver = Resolver::embedded();
    let conn = memory_db();

    let outcome = normalize_into_connection(&conn, &raw, &resolver, &options()).unwrap();
    assert_eq!(
        outcome_counts(&outcome),
        (4, 6, 7, 7, 14, 8, 1, 0),
        "unexpected counts: {outcome:?}"
    );
    assert_eq!(outcome.skipped_parts, 1);
    assert_eq!(outcome.skipped_meetings, 1);
    assert_eq!(outcome.resolved, 3);
    assert_eq!(outcome.unresolved, 4);
    assert_eq!(outcome.warnings.len(), 2);
    assert!(outcome
        .warnings
        .iter()
        .any(|warning| warning.contains("part_999.json")));
    assert!(outcome
        .warnings
        .iter()
        .any(|warning| warning.contains("meeting 105 skipped")));

    assert_eq!(count(&conn, "meeting"), 4);
    assert_eq!(count(&conn, "person"), 6);
    assert_eq!(count(&conn, "org"), 7);
    assert_eq!(count(&conn, "org_alias"), 7);
    assert_eq!(count(&conn, "org_ownership"), 14);
    assert_eq!(count(&conn, "attendance"), 8);

    let m100 = meeting_row(&conn, 100).unwrap();
    assert_eq!(
        m100,
        MeetingRow {
            tb_id: Some(369),
            tb: Some("3GPP SA 3".to_owned()),
            group_code: Some("SA3".to_owned()),
            meeting_type: Some("OR".to_owned()),
            title: Some("SA3#100".to_owned()),
            short_title: Some("SA3#100".to_owned()),
            start_date: Some("2024-01-01T00:00:00+00:00".to_owned()),
            end_date: Some("2024-01-03 18:00:00".to_owned()),
            location: Some("  Munich ".to_owned()),
            online: 0,
            doc_count: Some(42),
            cancelled: 0,
            truncated: 0,
            f2f_reported: Some(7),
            weight: 1.0,
        }
    );
    let m102 = meeting_row(&conn, 102).unwrap();
    assert_eq!(
        m102.start_date.as_deref(),
        Some("2024-01-15T00:00:00+00:00")
    );
    assert_eq!(m102.end_date.as_deref(), Some("2024-01-16T00:00:00+00:00"));
    assert_eq!(m102.group_code.as_deref(), Some("RAN2"));
    assert_eq!(m102.meeting_type.as_deref(), Some("AH"));
    assert_eq!(m102.online, 1, "online");
    assert_eq!(m102.cancelled, 1, "cancelled");
    assert_eq!(m102.weight, 0.5, "AH online weight");
    let m103 = meeting_row(&conn, 103).unwrap();
    assert_eq!(m103.group_code.as_deref(), Some("SA3"));
    assert_eq!(m103.meeting_type.as_deref(), Some("WS"));
    assert_eq!(
        m103.start_date.as_deref(),
        Some("2024-02-01T00:00:00+00:00")
    );
    assert_eq!(m103.end_date, None);
    assert_eq!(m103.weight, 1.0, "WS weight");
    let m104 = meeting_row(&conn, 104).unwrap();
    assert_eq!(m104.tb_id, None);
    assert_eq!(m104.tb, None);
    assert_eq!(m104.group_code.as_deref(), Some("OTHER"));
    assert_eq!(m104.meeting_type.as_deref(), Some("OR"));
    assert_eq!(m104.title, None);
    assert_eq!(m104.start_date.as_deref(), Some("not-a-date"));
    assert_eq!(m104.end_date, None);
    assert_eq!(m104.location, None);
    assert_eq!(m104.online, 0);
    assert_eq!(m104.doc_count, None);
    assert_eq!(m104.cancelled, 0);
    assert_eq!(m104.f2f_reported, None);
    assert_eq!(m104.weight, 1.0, "OR weight");
    assert!(meeting_row(&conn, 105).is_none());

    let r1001 = attendance_row(&conn, 1001);
    assert_eq!(
        r1001,
        AttendanceRow {
            person_id: 501,
            meeting_id: 100,
            hiring_org_id: 1,
            representing_org_id: Some(2),
            role_raw: Some("Delegate".to_owned()),
            role_class: Some("delegate".to_owned()),
            presence_type: Some(2),
            presence_confirmed: Some(1),
            registered_at: Some("2024-01-02T00:00:00+00:00".to_owned()),
            confirmed_at: Some("2024-01-03T00:00:00.123000+00:00".to_owned()),
            registration_country: Some("Sweden".to_owned()),
            legacy_owner_country: Some("Sweden".to_owned()),
            resolution_version: MAX_RESOLUTION_VERSION,
        }
    );
    let r1002 = attendance_row(&conn, 1002);
    assert_eq!(r1002.person_id, 1002, "PersonId fallback to ParticipantId");
    assert_eq!(r1002.hiring_org_id, 3);
    assert_eq!(r1002.representing_org_id, Some(3));
    assert_eq!(r1002.role_class.as_deref(), Some("vice_chair"));
    assert_eq!(r1002.presence_type, Some(2));
    assert_eq!(
        r1002.presence_confirmed,
        Some(1),
        "string \"0\" is truthy in Python"
    );
    assert_eq!(r1002.registered_at, None);
    assert_eq!(r1002.confirmed_at.as_deref(), Some("not-a-date"));
    assert_eq!(r1002.registration_country.as_deref(), Some("China"));
    assert_eq!(r1002.legacy_owner_country.as_deref(), Some("China"));

    let r1003 = attendance_row(&conn, 1003);
    assert_eq!(r1003.person_id, 501);
    assert_eq!(r1003.hiring_org_id, 4);
    assert_eq!(r1003.representing_org_id, Some(5));
    assert_eq!(r1003.role_class.as_deref(), Some("chair"));
    assert_eq!(r1003.presence_type, Some(1));
    assert_eq!(r1003.presence_confirmed, Some(0));
    assert_eq!(r1003.registered_at, None);
    assert_eq!(r1003.registration_country.as_deref(), Some("MARS"));
    assert_eq!(r1003.legacy_owner_country.as_deref(), Some("MARS"));

    let r2001 = attendance_row(&conn, 2001);
    assert_eq!(
        r2001.presence_type,
        Some(1),
        "online meeting forces presence_type=1"
    );
    assert_eq!(r2001.presence_confirmed, Some(1));
    assert_eq!(r2001.role_class.as_deref(), Some("subgroup_chair"));
    let r2002 = attendance_row(&conn, 2002);
    assert_eq!(r2002.hiring_org_id, 3);
    assert_eq!(r2002.representing_org_id, Some(1));
    assert_eq!(r2002.role_class.as_deref(), Some("staff"));
    assert_eq!(r2002.presence_type, Some(1));
    assert_eq!(r2002.presence_confirmed, Some(0));

    let r3001 = attendance_row(&conn, 3001);
    assert_eq!(
        r3001.registered_at.as_deref(),
        Some("2017-02-02T23:00:00+00:00")
    );
    assert_eq!(
        r3001.confirmed_at.as_deref(),
        Some("2017-02-03T15:01:44.263000+00:00")
    );
    let r3002 = attendance_row(&conn, 3002);
    assert_eq!(r3002.hiring_org_id, 6);
    assert_eq!(r3002.representing_org_id, Some(6));
    assert_eq!(r3002.role_raw.as_deref(), Some(" "));
    assert_eq!(r3002.role_class.as_deref(), Some("other"));
    assert_eq!(r3002.presence_type, None);
    assert_eq!(r3002.presence_confirmed, Some(0));
    assert_eq!(r3002.registration_country, None);
    assert_eq!(r3002.legacy_owner_country, None);

    let r4001 = attendance_row(&conn, 4001);
    assert_eq!(r4001.person_id, 4001);
    assert_eq!(r4001.role_class.as_deref(), Some("other"));
    assert_eq!(r4001.presence_confirmed, Some(1), "\"false\" is truthy");
    assert_eq!(r4001.registered_at.as_deref(), Some("2024-03-04 05:06:07"));
    assert_eq!(r4001.registration_country.as_deref(), Some("China"));
    assert_eq!(r4001.legacy_owner_country.as_deref(), Some("China"));

    type PersonRow = (i64, Option<String>, Option<String>, Option<String>);
    let persons: Vec<PersonRow> = {
        let mut stmt = conn
            .prepare(
                "SELECT person_id, display, first_seen, last_seen FROM person ORDER BY person_id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let find_person = |id: i64| {
        persons
            .iter()
            .find(|row| row.0 == id)
            .unwrap_or_else(|| panic!("missing person {id}"))
    };
    let p501 = find_person(501);
    assert_eq!(p501.1.as_deref(), Some("Alice Smith"));
    assert_eq!(p501.2.as_deref(), Some("2024-01-01T00:00:00+00:00"));
    assert_eq!(p501.3.as_deref(), Some("2024-02-01T00:00:00+00:00"));
    let p1002 = find_person(1002);
    assert_eq!(p1002.1.as_deref(), Some("Bob"));
    let p701 = find_person(701);
    assert_eq!(p701.1, None);
    assert_eq!(p701.2.as_deref(), Some("2024-02-01T00:00:00+00:00"));
    assert_eq!(p701.3.as_deref(), Some("2024-02-01T00:00:00+00:00"));
    let p4001 = find_person(4001);
    assert_eq!(p4001.1.as_deref(), Some("Eve Raw"));
    assert_eq!(p4001.2.as_deref(), Some("not-a-date"));
    assert_eq!(p4001.3.as_deref(), Some("not-a-date"));

    let orgs: Vec<(i64, String, Option<String>)> = {
        let mut stmt = conn
            .prepare("SELECT org_id, canonical_name, kind FROM org ORDER BY org_id")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        orgs,
        vec![
            (1, "ERICSSON".to_owned(), Some("unknown".to_owned())),
            (2, "Nokia".to_owned(), Some("unknown".to_owned())),
            (3, "HUAWEI".to_owned(), Some("unknown".to_owned())),
            (
                4,
                "Some Brand New Startup".to_owned(),
                Some("unknown".to_owned())
            ),
            (5, "Acme Rep".to_owned(), Some("unknown".to_owned())),
            (6, "UNKNOWN".to_owned(), Some("unknown".to_owned())),
            (7, "XYZ Unknown Co".to_owned(), Some("unknown".to_owned())),
        ]
    );
    let aliases: Vec<(i64, String, i64, i64, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT alias_id, raw_name_norm, org_id, seen_count, source \
                 FROM org_alias ORDER BY alias_id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    assert_eq!(
        aliases,
        vec![
            (1, "ericsson".to_owned(), 1, 0, "portal".to_owned()),
            (2, "nokia".to_owned(), 2, 0, "portal".to_owned()),
            (3, "huawei".to_owned(), 3, 0, "portal".to_owned()),
            (
                4,
                "some brand new startup".to_owned(),
                4,
                0,
                "portal".to_owned()
            ),
            (5, "acme rep".to_owned(), 5, 0, "portal".to_owned()),
            (6, "unknown".to_owned(), 6, 0, "portal".to_owned()),
            (7, "xyz unknown co".to_owned(), 7, 0, "portal".to_owned()),
        ]
    );

    let v0 = ownership_rows(&conn, 0);
    let v1 = ownership_rows(&conn, 1);
    assert_eq!(v0.len(), 7);
    assert_eq!(v1.len(), 7);
    assert_eq!(
        v0.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(
        v1.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![8, 9, 10, 11, 12, 13, 14]
    );
    let decision_time = "2026-06-01T12:00:00+00:00";
    for row in v0.iter().chain(v1.iter()) {
        assert_eq!(row.ultimate_org_id, None);
        assert_eq!(row.worker_country, None);
        assert_eq!(row.evidence_url, None);
        assert_eq!(row.decided_at, decision_time);
        assert_eq!(row.decided_by.as_deref(), Some("ingest"));
        assert_eq!(row.version, if row.id <= 7 { 0 } else { 1 });
    }
    let expected_v0 = vec![
        (1, Some("Sweden"), Some("Sweden"), "legacy_csv", 1.0),
        (2, Some("Finland"), Some("Finland"), "legacy_csv", 1.0),
        (3, Some("China"), Some("China"), "portal_country", 0.5),
        (4, Some("MARS"), Some("MARS"), "portal_country", 0.5),
        (5, Some("Taiwan"), Some("Taiwan"), "portal_country", 0.5),
        (6, None, None, "portal_country", 0.5),
        (7, Some("China"), Some("China"), "portal_country", 0.5),
    ];
    for (row, (org_id, reg, owner, method, confidence)) in v0.iter().zip(expected_v0) {
        assert_eq!(row.org_id, org_id);
        assert_eq!(row.registration_country.as_deref(), reg);
        assert_eq!(row.owner_country.as_deref(), owner);
        assert_eq!(row.method, method);
        assert_eq!(row.confidence, confidence);
    }
    let expected_v1 = vec![
        (1, Some("Sweden"), Some("Sweden"), "seed", 1.0),
        (2, Some("Finland"), Some("Finland"), "seed", 1.0),
        (3, Some("China"), Some("China"), "seed", 1.0),
        (4, Some("MARS"), None, "unresolved", 0.0),
        (5, Some("Taiwan"), None, "unresolved", 0.0),
        (6, None, None, "unresolved", 0.0),
        (7, Some("China"), None, "unresolved", 0.0),
    ];
    for (row, (org_id, reg, owner, method, confidence)) in v1.iter().zip(expected_v1) {
        assert_eq!(row.org_id, org_id);
        assert_eq!(row.registration_country.as_deref(), reg);
        assert_eq!(row.owner_country.as_deref(), owner);
        assert_eq!(row.method, method);
        assert_eq!(row.confidence, confidence);
    }
}

#[test]
fn presence_online_and_unresolved_invariants_hold() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    write_full_fixture(&raw);
    let resolver = Resolver::embedded();
    let conn = memory_db();
    normalize_into_connection(&conn, &raw, &resolver, &options()).unwrap();

    let online_physical: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM attendance a JOIN meeting m \
             ON m.meeting_id = a.meeting_id \
             WHERE m.online = 1 AND a.presence_type = 2 AND a.presence_confirmed = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(online_physical, 0);

    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM attendance", [], |row| row.get(0))
        .unwrap();
    let confirmed_f2f: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM attendance a JOIN meeting m \
             ON m.meeting_id = a.meeting_id \
             WHERE a.presence_type = 2 AND a.presence_confirmed = 1 AND m.cancelled = 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let online: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM attendance WHERE presence_type = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(confirmed_f2f, 4);
    assert!(confirmed_f2f > 0);
    assert!(confirmed_f2f < total);
    assert_eq!(online, 3);

    let unresolved_v1: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM org_ownership \
             WHERE version = 1 AND owner_country IS NULL AND method = 'unresolved'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let resolved_v1: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM org_ownership \
             WHERE version = 1 AND owner_country IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unresolved_v1, 4);
    assert_eq!(resolved_v1, 3);
}

#[test]
fn truncation_uses_results_per_page_threshold() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    write_json(
        &raw.join("meetings.json"),
        &json!([{
            "Id": 1,
            "TB": "3GPP SA 3",
            "Type": "OR",
            "StartDate": "2024-01-01 00:00:00",
            "Location": "Paris"
        }]),
    );
    let participants = json!([
        {
            "ParticipantId": 11,
            "PersonId": 11,
            "Firstname": "A",
            "HiringOrganisation": { "ShortName": "ERICSSON" },
            "PresenceType": 2,
            "PresenceStatus": 1
        },
        {
            "ParticipantId": 12,
            "PersonId": 12,
            "Firstname": "B",
            "HiringOrganisation": { "ShortName": "ERICSSON" },
            "PresenceType": 2,
            "PresenceStatus": 1
        }
    ]);
    write_json(&raw.join("part_1.json"), &participants);
    let resolver = Resolver::embedded();

    let conn = memory_db();
    let mut opts = options();
    opts.results_per_page = 2;
    let outcome = normalize_into_connection(&conn, &raw, &resolver, &opts).unwrap();
    assert_eq!(outcome.truncated, 1);
    let truncated: i64 = conn
        .query_row(
            "SELECT truncated FROM meeting WHERE meeting_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(truncated, 1);

    let conn = memory_db();
    opts.results_per_page = 3;
    let outcome = normalize_into_connection(&conn, &raw, &resolver, &opts).unwrap();
    assert_eq!(outcome.truncated, 0);
    let truncated: i64 = conn
        .query_row(
            "SELECT truncated FROM meeting WHERE meeting_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(truncated, 0);
    assert_eq!(IngestOptions::default().results_per_page, 1000);
}

#[test]
fn duplicate_meeting_id_keeps_last_entry_with_warning_and_missing_id_is_error() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    write_json(
        &raw.join("meetings.json"),
        &json!([
            {
                "Id": 5,
                "TB": "3GPP SA 3",
                "Type": "OR",
                "Title": "Old",
                "StartDate": "2024-01-01 00:00:00"
            },
            {
                "Id": 5,
                "TB": "3GPP SA 3",
                "Type": "OR",
                "Title": "New",
                "StartDate": "2024-01-01 00:00:00"
            }
        ]),
    );
    write_json(&raw.join("part_5.json"), &json!([]));
    let resolver = Resolver::embedded();
    let conn = memory_db();
    let outcome = normalize_into_connection(&conn, &raw, &resolver, &options()).unwrap();
    assert_eq!(outcome.meetings, 1);
    assert!(outcome
        .warnings
        .iter()
        .any(|warning| warning.contains("duplicate Id 5")));
    let title: String = conn
        .query_row(
            "SELECT title FROM meeting WHERE meeting_id = 5",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title, "New");

    write_json(&raw.join("meetings.json"), &json!([{ "TB": "3GPP SA 3" }]));
    let error = normalize_into_connection(&conn, &raw, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::InvalidRaw { .. }));
}

#[test]
fn connection_level_normalization_preserves_snapshots_and_rolls_back_facts() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    write_json(
        &raw.join("meetings.json"),
        &json!([
            {
                "Id": 1,
                "TB": "3GPP SA 3",
                "Type": "OR",
                "Title": "Meeting 1",
                "StartDate": "2024-01-01 00:00:00"
            },
            {
                "Id": 2,
                "TB": "3GPP SA 3",
                "Type": "OR",
                "Title": "Meeting 2",
                "StartDate": "2024-02-01 00:00:00"
            }
        ]),
    );
    let participant = json!([{
        "ParticipantId": 10,
        "PersonId": 10,
        "Firstname": "Alice",
        "Lastname": "Smith",
        "HiringOrganisation": { "ShortName": "ERICSSON" },
        "Role": { "Name": "Delegate" },
        "PresenceType": 2,
        "PresenceStatus": 1
    }]);
    write_json(&raw.join("part_1.json"), &participant);
    let mut second = participant.clone();
    second[0]["ParticipantId"] = json!(20);
    second[0]["PersonId"] = json!(20);
    write_json(&raw.join("part_2.json"), &second);

    let resolver = Resolver::embedded();
    let conn = memory_db();
    store_snapshot(
        &conn,
        "meetings",
        "meetings",
        "2026-01-01T00:00:00Z",
        "{\"keep\":true}",
    )
    .unwrap();
    record_fetch_log(
        &conn,
        "meetings",
        "meetings",
        "ok",
        "2026-01-01T00:00:00Z",
        Some("seed"),
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO org (org_id, canonical_name, kind) VALUES (1, 'Old Org', 'unknown');
         INSERT INTO org_alias (alias_id, raw_name_norm, org_id, seen_count, source)
           VALUES (1, 'old org', 1, 0, 'portal');
         INSERT INTO org_ownership
           (org_id, version, method, confidence, decided_at, decided_by)
           VALUES (1, 1, 'manual', 0.9, '2026-01-01T00:00:00+00:00', 'manual');
         INSERT INTO meeting (meeting_id, title, online, cancelled, weight)
           VALUES (99, 'Old Meeting', 0, 0, 1.0);
         INSERT INTO person (person_id, display) VALUES (99, 'Old Person');
         INSERT INTO attendance
           (participant_id, person_id, meeting_id, hiring_org_id, resolution_version)
           VALUES (99, 99, 99, 1, 1);",
    )
    .unwrap();

    let outcome = normalize_into_connection(&conn, &raw, &resolver, &options()).unwrap();
    assert_eq!(outcome.meetings, 2);
    assert_eq!(count(&conn, "snapshot"), 1);
    assert_eq!(count(&conn, "fetch_log"), 1);
    assert!(
        conn.query_row(
            "SELECT COUNT(*) FROM meeting WHERE meeting_id = 99",
            [],
            |row| { row.get::<_, i64>(0) }
        )
        .unwrap()
            == 0
    );
    assert_eq!(count(&conn, "meeting"), 2);
    assert_eq!(count(&conn, "org"), 1);
    assert_eq!(count(&conn, "attendance"), 2);

    // Make the second participant snapshot corrupt; the transaction must roll
    // back to the previously committed canonical facts.
    let before_meeting: String = conn
        .query_row(
            "SELECT title FROM meeting WHERE meeting_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let before_orgs = count(&conn, "org");
    fs::write(raw.join("part_2.json"), b"{ not json").unwrap();
    let error = normalize_into_connection(&conn, &raw, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::MalformedJson { .. }));
    assert_eq!(
        conn.query_row(
            "SELECT title FROM meeting WHERE meeting_id = 1",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        before_meeting
    );
    assert_eq!(count(&conn, "org"), before_orgs);
    assert_eq!(count(&conn, "meeting"), 2);
    assert_eq!(count(&conn, "attendance"), 2);
    assert_eq!(count(&conn, "snapshot"), 1);
    assert_eq!(count(&conn, "fetch_log"), 1);
}

fn seed_existing_metadata(path: &Path) {
    let db = StatsDb::open(path).unwrap();
    let conn = db.connect_writable().unwrap();
    store_snapshot(
        &conn,
        "meetings",
        "meetings",
        "2026-01-01T00:00:00Z",
        "{\"snapshot\":\"keep\"}",
    )
    .unwrap();
    record_fetch_log(
        &conn,
        "meetings",
        "meetings",
        "ok",
        "2026-01-01T00:00:00Z",
        Some("seed"),
    )
    .unwrap();
}

fn snapshot_count(path: &Path) -> i64 {
    let conn = db::open_read_only(path).unwrap();
    count(&conn, "snapshot")
}

fn fetch_log_count(path: &Path) -> i64 {
    let conn = db::open_read_only(path).unwrap();
    count(&conn, "fetch_log")
}

fn meeting_title(path: &Path, meeting_id: i64) -> Option<String> {
    let conn = db::open_read_only(path).unwrap();
    conn.query_row(
        "SELECT title FROM meeting WHERE meeting_id = ?1",
        params![meeting_id],
        |row| row.get(0),
    )
    .ok()
}

#[test]
fn atomic_ingest_creates_db_first_time_preserves_metadata_and_backs_up_previous() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    write_full_fixture(&raw);
    let resolver = Resolver::embedded();
    let state = dir.path().join("missing-parent");
    let canonical = state.join("3gpp.sqlite");
    let backup = backup_path(&canonical);

    let first = ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap();
    assert_eq!(outcome_counts(&first), (4, 6, 7, 7, 14, 8, 1, 0));
    assert!(canonical.is_file());
    assert!(!backup.exists());
    let validation = validate_stats_database(&canonical).unwrap();
    assert_eq!(validation.meeting_count, 4);
    assert_eq!(validation.attendance_count, 8);
    assert_eq!(validation.org_ownership_count, 14);

    // Insert immutable snapshot/fetch-log metadata before the next ingest.
    seed_existing_metadata(&canonical);
    assert_eq!(snapshot_count(&canonical), 1);
    assert_eq!(fetch_log_count(&canonical), 1);

    // Idempotent replay produces identical counts.
    let replay = ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap();
    assert_eq!(replay, first);
    assert_eq!(snapshot_count(&canonical), 1);
    assert_eq!(fetch_log_count(&canonical), 1);
    assert!(backup.is_file());
    assert_eq!(snapshot_count(&backup), 1);
    assert_eq!(fetch_log_count(&backup), 1);
    assert_eq!(meeting_title(&canonical, 100).as_deref(), Some("SA3#100"));
    assert_eq!(meeting_title(&backup, 100).as_deref(), Some("SA3#100"));

    // Modify the raw snapshot and ingest again: canonical is new, .bak is old.
    let mut meetings: Value =
        serde_json::from_str(&fs::read_to_string(raw.join("meetings.json")).unwrap()).unwrap();
    meetings[0]["Title"] = json!("SA3#100 Updated");
    write_json(&raw.join("meetings.json"), &meetings);
    let third = ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap();
    assert_eq!(third.meetings, 4);
    assert_eq!(
        meeting_title(&canonical, 100).as_deref(),
        Some("SA3#100 Updated")
    );
    assert_eq!(meeting_title(&backup, 100).as_deref(), Some("SA3#100"));
    assert_eq!(snapshot_count(&canonical), 1);
    assert_eq!(fetch_log_count(&canonical), 1);
    assert_eq!(snapshot_count(&backup), 1);
    assert_eq!(fetch_log_count(&backup), 1);
    // No stale staging directories remain.
    let entries: Vec<String> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries.len(), 2, "unexpected state files: {entries:?}");
}

#[test]
fn atomic_ingest_failures_leave_canonical_and_backup_untouched() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    write_full_fixture(&raw);
    let resolver = Resolver::embedded();
    let canonical = dir.path().join("3gpp.sqlite");
    let backup = backup_path(&canonical);

    // Establish canonical + backup.
    ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap();
    ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap();
    assert!(backup.is_file());
    let canonical_before = fs::read(&canonical).unwrap();
    let backup_before = fs::read(&backup).unwrap();

    // Corrupt part JSON matching an existing meeting id.
    fs::write(raw.join("part_103.json"), b"{ broken json").unwrap();
    let error = ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::MalformedJson { .. }));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);

    // Missing meetings.json.
    fs::remove_file(raw.join("meetings.json")).unwrap();
    let error = ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::MissingMeetings { .. }));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);

    // Invalid raw_dir (regular file instead of directory).
    let file_raw = dir.path().join("not-a-dir");
    fs::write(&file_raw, b"x").unwrap();
    let error = ingest_raw_dir(&canonical, &file_raw, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::NotDirectory { .. }));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);

    // Malformed meetings.json.
    let raw2 = dir.path().join("raw2");
    fs::create_dir_all(&raw2).unwrap();
    fs::write(raw2.join("meetings.json"), b"[not json").unwrap();
    let error = ingest_raw_dir(&canonical, &raw2, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::MalformedJson { .. }));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);

    // Missing Id is an error and leaves both files unchanged.
    write_json(&raw2.join("meetings.json"), &json!([{ "TB": "3GPP SA 3" }]));
    let error = ingest_raw_dir(&canonical, &raw2, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::InvalidRaw { .. }));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);

    // Failure on a fresh path creates nothing.
    let fresh = dir.path().join("fresh.sqlite");
    let error = ingest_raw_dir(&fresh, &raw2, &resolver, &options()).unwrap_err();
    assert!(matches!(error, IngestError::InvalidRaw { .. }));
    assert!(!fresh.exists());
    assert!(!backup_path(&fresh).exists());
}

#[test]
fn atomic_ingest_handles_wal_database_with_uncheckpointed_rows() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    write_full_fixture(&raw);
    let resolver = Resolver::embedded();
    let canonical = dir.path().join("3gpp.sqlite");

    let mut writer = db::open(&canonical).unwrap();
    writer
        .execute_batch("PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    ensure_stats_schema(&mut writer).unwrap();
    store_snapshot(
        &writer,
        "meetings",
        "meetings",
        "2026-01-01T00:00:00Z",
        "{\"wal\":\"row\"}",
    )
    .unwrap();
    record_fetch_log(
        &writer,
        "meetings",
        "meetings",
        "ok",
        "2026-01-01T00:00:00Z",
        Some("wal"),
    )
    .unwrap();
    assert!(PathBuf::from(format!("{}-wal", canonical.display())).exists());

    let outcome = ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap();
    assert_eq!(outcome.meetings, 4);
    drop(writer);
    assert_eq!(snapshot_count(&canonical), 1);
    assert_eq!(fetch_log_count(&canonical), 1);
    let backup = backup_path(&canonical);
    assert_eq!(snapshot_count(&backup), 1);
    assert_eq!(fetch_log_count(&backup), 1);
    assert!(meeting_title(&backup, 100).is_none());
    assert_eq!(meeting_title(&canonical, 100).as_deref(), Some("SA3#100"));
    validate_stats_database(&canonical).unwrap();
    validate_stats_database(&backup).unwrap();
}

#[test]
fn rebuild_helper_failure_is_wrapped_as_db_error() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    write_full_fixture(&raw);
    let resolver = Resolver::embedded();
    // A directory at the canonical path makes the atomic rebuild fail before
    // normalization starts; the error stays a typed Db error.
    let canonical = dir.path().join("3gpp.sqlite");
    fs::create_dir(&canonical).unwrap();
    let error = ingest_raw_dir(&canonical, &raw, &resolver, &options()).unwrap_err();
    assert!(matches!(
        error,
        IngestError::Db(StatsDbError::NotRegularFile { .. })
    ));

    // Also check rebuild_stats_database is not needed to be wrapped twice: our
    // public helper maps closure errors back to typed ingest errors.
    let mut outcome_slot = None;
    let result = rebuild_stats_database(dir.path().join("other.sqlite"), |stage| {
        let mut conn = db::open(stage).map_err(StatsDbError::from)?;
        ensure_stats_schema(&mut conn).map_err(StatsDbError::from)?;
        outcome_slot = Some(
            normalize_into_connection(&conn, &raw, &resolver, &options())
                .map_err(|error| StatsDbError::Build(error.to_string()))?,
        );
        Ok(())
    });
    assert!(result.is_ok());
    assert_eq!(outcome_slot.unwrap().meetings, 4);
}
