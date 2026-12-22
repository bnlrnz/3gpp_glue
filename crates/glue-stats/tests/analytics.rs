//! Stats analytics tests (P4-12): country shares, series metrics and graph
//! builders over synthetic canonical-schema SQLite databases.

use std::collections::BTreeMap;
use std::str::FromStr;

use glue_stats::analytics::{
    betweenness, country_series, country_shares, f2f_ratio, group_bridges, hhi_by_group, newcomers,
    org_churn, org_graph, org_lift, AnalyticsError, Basis, ChurnRow, CountryShares, F2fRow, Grain,
    GroupBridgeRow, HhiRow, NewcomerRow, OrgLiftRow, Presence, SeriesRow, UNRESOLVED,
};
use glue_stats::schema::ensure_stats_schema;
use rusqlite::{params, Connection};
use tempfile::{tempdir, TempDir};

fn new_db() -> (TempDir, Connection) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("analytics.sqlite");
    let mut conn = Connection::open(path).unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    (dir, conn)
}

fn insert_meeting(
    conn: &Connection,
    meeting_id: i64,
    group_code: &str,
    start_date: &str,
    cancelled: i64,
    weight: f64,
) {
    conn.execute(
        "INSERT INTO meeting(meeting_id, group_code, start_date, cancelled, weight) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![meeting_id, group_code, start_date, cancelled, weight],
    )
    .unwrap();
}

fn insert_org(conn: &Connection, org_id: i64, canonical_name: &str) {
    conn.execute(
        "INSERT INTO org(org_id, canonical_name) VALUES (?1, ?2)",
        params![org_id, canonical_name],
    )
    .unwrap();
}

fn insert_ownership(
    conn: &Connection,
    org_id: i64,
    version: i64,
    owner_country: Option<&str>,
    registration_country: Option<&str>,
) {
    conn.execute(
        "INSERT INTO org_ownership(org_id, version, registration_country, owner_country, \
         method, confidence, decided_at, decided_by) \
         VALUES (?1, ?2, ?3, ?4, 'test', 1.0, '2026-01-01T00:00:00Z', 'test')",
        params![org_id, version, registration_country, owner_country],
    )
    .unwrap();
}

fn insert_person(conn: &Connection, person_id: i64, display: Option<&str>) {
    conn.execute(
        "INSERT INTO person(person_id, display) VALUES (?1, ?2)",
        params![person_id, display],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn insert_attendance(
    conn: &Connection,
    participant_id: i64,
    person_id: i64,
    meeting_id: i64,
    org_id: i64,
    role_class: &str,
    presence_type: Option<i64>,
    presence_confirmed: i64,
    registration_country: Option<&str>,
    legacy_owner_country: Option<&str>,
) {
    conn.execute(
        "INSERT INTO attendance(participant_id, person_id, meeting_id, hiring_org_id, \
         role_class, presence_type, presence_confirmed, registration_country, \
         legacy_owner_country, resolution_version) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
        params![
            participant_id,
            person_id,
            meeting_id,
            org_id,
            role_class,
            presence_type,
            presence_confirmed,
            registration_country,
            legacy_owner_country,
        ],
    )
    .unwrap();
}

fn rows_map(shares: &CountryShares) -> BTreeMap<String, f64> {
    shares.rows.iter().cloned().collect()
}

/// Country fixture covering presence definitions, versions, bases, weights,
/// role/group/period filters and cancelled meetings.
fn seed_country_db(conn: &Connection) {
    insert_meeting(conn, 1, "SA3", "2024-01-15", 0, 1.0);
    insert_meeting(conn, 2, "SA3", "2024-04-10", 0, 0.5);
    insert_meeting(conn, 3, "RAN2", "2024-05-20", 1, 0.5);
    insert_meeting(conn, 4, "RAN2", "2025-02-01", 0, 1.0);

    insert_org(conn, 1, "Alpha");
    insert_org(conn, 2, "Beta");
    insert_org(conn, 3, "Gamma");
    insert_org(conn, 4, "Delta");

    for version in [1, 2] {
        let (owner1, owner2) = if version == 1 {
            (Some("SWEDEN"), Some("GERMANY"))
        } else {
            (Some("NORWAY"), Some("GERMANY"))
        };
        insert_ownership(conn, 1, version, owner1, Some("SWEDEN"));
        insert_ownership(conn, 2, version, owner2, Some("FRANCE"));
        insert_ownership(conn, 3, version, None, Some("TAIWAN"));
        insert_ownership(conn, 4, version, Some("FRANCE"), Some("SWEDEN"));
    }

    // participant, person, meeting, org, role, presence_type, confirmed, registration, legacy
    insert_attendance(
        conn,
        1,
        101,
        1,
        1,
        "chair",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    insert_attendance(
        conn,
        2,
        102,
        1,
        2,
        "delegate",
        Some(2),
        1,
        Some("FRANCE"),
        Some("GERMANY"),
    );
    insert_attendance(
        conn,
        3,
        103,
        1,
        3,
        "delegate",
        Some(2),
        1,
        Some("TAIWAN"),
        None,
    );
    insert_attendance(
        conn,
        4,
        104,
        2,
        1,
        "delegate",
        Some(1),
        1,
        Some("TAIWAN"),
        Some("SWEDEN"),
    );
    insert_attendance(
        conn,
        5,
        105,
        2,
        2,
        "chair",
        Some(2),
        0,
        Some("FRANCE"),
        Some("GERMANY"),
    );
    insert_attendance(
        conn,
        6,
        106,
        3,
        1,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    insert_attendance(
        conn,
        7,
        107,
        4,
        4,
        "delegate",
        Some(2),
        1,
        Some("FRANCE"),
        Some("FRANCE"),
    );
    insert_attendance(
        conn,
        8,
        108,
        4,
        2,
        "chair",
        Some(1),
        1,
        Some("SWEDEN"),
        Some("GERMANY"),
    );
    insert_attendance(
        conn,
        9,
        109,
        1,
        4,
        "vice_chair",
        Some(2),
        1,
        Some("TAIWAN"),
        Some("GERMANY"),
    );
    insert_attendance(
        conn,
        10,
        110,
        2,
        3,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        None,
    );
}

#[test]
fn country_shares_presence_definitions_and_cancelled_filter() {
    let (_dir, conn) = new_db();
    seed_country_db(&conn);

    let confirmed_f2f = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(confirmed_f2f.version, 1);
    assert_eq!(confirmed_f2f.basis, Basis::Owner);
    assert_eq!(confirmed_f2f.presence, Presence::ConfirmedF2f);
    assert!(!confirmed_f2f.weighted);
    assert_eq!(
        confirmed_f2f.rows,
        vec![
            (UNRESOLVED.to_owned(), 2.0),
            ("FRANCE".to_owned(), 2.0),
            ("GERMANY".to_owned(), 1.0),
            ("SWEDEN".to_owned(), 1.0),
        ]
    );
    assert_eq!(confirmed_f2f.total, 6.0);
    assert_eq!(confirmed_f2f.unresolved, 2.0);
    assert_eq!(confirmed_f2f.resolved(), 4.0);
    assert!((confirmed_f2f.resolved_share() - 4.0 / 6.0).abs() < 1e-12);
    assert_eq!(
        confirmed_f2f.coverage_note(),
        "67% resolved, 2 unclassified"
    );

    let registered = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::Registered,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(registered.total, 9.0);
    assert_eq!(
        rows_map(&registered),
        BTreeMap::from([
            (UNRESOLVED.to_owned(), 2.0),
            ("FRANCE".to_owned(), 2.0),
            ("GERMANY".to_owned(), 3.0),
            ("SWEDEN".to_owned(), 2.0),
        ])
    );

    let online = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::Online,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(online.total, 2.0);
    assert_eq!(
        online.rows,
        vec![("GERMANY".to_owned(), 1.0), ("SWEDEN".to_owned(), 1.0),]
    );

    let confirmed = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::Confirmed,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(confirmed.total, 8.0);
    assert_eq!(
        rows_map(&confirmed),
        BTreeMap::from([
            (UNRESOLVED.to_owned(), 2.0),
            ("FRANCE".to_owned(), 2.0),
            ("GERMANY".to_owned(), 2.0),
            ("SWEDEN".to_owned(), 2.0),
        ])
    );

    let with_cancelled = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        false,
        None,
        None,
        None,
        true,
    )
    .unwrap();
    assert_eq!(with_cancelled.total, 7.0);
    assert_eq!(
        with_cancelled.rows,
        vec![
            (UNRESOLVED.to_owned(), 2.0),
            ("FRANCE".to_owned(), 2.0),
            ("GERMANY".to_owned(), 1.0),
            ("SWEDEN".to_owned(), 2.0),
        ]
    );
    assert_eq!(
        with_cancelled.coverage_note(),
        "71% resolved, 2 unclassified"
    );
}

#[test]
fn country_shares_basis_versions_weighting_and_filters() {
    let (_dir, conn) = new_db();
    seed_country_db(&conn);

    // version 0 uses attendance.legacy_owner_country (absolute historical
    // mapping, distinct here for FRANCE/GERMANY).
    let v0 = country_shares(
        &conn,
        0,
        Basis::Owner,
        Presence::ConfirmedF2f,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(v0.version, 0);
    assert_eq!(v0.total, 6.0);
    assert_eq!(
        v0.rows,
        vec![
            (UNRESOLVED.to_owned(), 2.0),
            ("FRANCE".to_owned(), 1.0),
            ("GERMANY".to_owned(), 2.0),
            ("SWEDEN".to_owned(), 1.0),
        ]
    );

    let v2 = country_shares(
        &conn,
        2,
        Basis::Owner,
        Presence::ConfirmedF2f,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(v2.total, 6.0);
    assert_eq!(
        v2.rows,
        vec![
            (UNRESOLVED.to_owned(), 2.0),
            ("FRANCE".to_owned(), 2.0),
            ("GERMANY".to_owned(), 1.0),
            ("NORWAY".to_owned(), 1.0),
        ]
    );

    let registration = country_shares(
        &conn,
        1,
        Basis::Registration,
        Presence::ConfirmedF2f,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(registration.version, 1);
    assert_eq!(registration.total, 6.0);
    assert_eq!(registration.unresolved, 0.0);
    assert_eq!(
        registration.rows,
        vec![
            ("FRANCE".to_owned(), 2.0),
            ("SWEDEN".to_owned(), 2.0),
            ("TAIWAN".to_owned(), 2.0),
        ]
    );
    assert_eq!(registration.resolved_share(), 1.0);
    assert_eq!(
        registration.coverage_note(),
        "100% resolved, 0 unclassified"
    );

    let weighted = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        true,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert!(weighted.weighted);
    assert_eq!(weighted.total, 5.5);
    assert_eq!(weighted.unresolved, 1.5);
    assert_eq!(
        weighted.rows,
        vec![
            (UNRESOLVED.to_owned(), 1.5),
            ("FRANCE".to_owned(), 2.0),
            ("GERMANY".to_owned(), 1.0),
            ("SWEDEN".to_owned(), 1.0),
        ]
    );

    let roles = vec!["chair".to_owned()];
    let by_role = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::Registered,
        false,
        Some(&roles),
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(by_role.total, 3.0);
    assert_eq!(
        by_role.rows,
        vec![("GERMANY".to_owned(), 2.0), ("SWEDEN".to_owned(), 1.0),]
    );

    let groups = vec!["RAN2".to_owned()];
    let by_group = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::Registered,
        false,
        None,
        Some(&groups),
        None,
        false,
    )
    .unwrap();
    assert_eq!(by_group.total, 2.0);
    assert_eq!(
        by_group.rows,
        vec![("FRANCE".to_owned(), 1.0), ("GERMANY".to_owned(), 1.0),]
    );
    let by_group_cancelled = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::Registered,
        false,
        None,
        Some(&groups),
        None,
        true,
    )
    .unwrap();
    assert_eq!(by_group_cancelled.total, 3.0);
    assert_eq!(
        by_group_cancelled.rows,
        vec![
            ("FRANCE".to_owned(), 1.0),
            ("GERMANY".to_owned(), 1.0),
            ("SWEDEN".to_owned(), 1.0),
        ]
    );

    let by_period = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::Registered,
        false,
        None,
        None,
        Some(("2024-01-01", "2024-04-30")),
        false,
    )
    .unwrap();
    assert_eq!(by_period.total, 7.0);
    assert_eq!(
        by_period.rows,
        vec![
            (UNRESOLVED.to_owned(), 2.0),
            ("FRANCE".to_owned(), 1.0),
            ("GERMANY".to_owned(), 2.0),
            ("SWEDEN".to_owned(), 2.0),
        ]
    );

    // Empty optional filters behave like falsy Python lists (ignored).
    let empty: Vec<String> = Vec::new();
    let no_filters = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        false,
        Some(&empty),
        Some(&empty),
        None,
        false,
    )
    .unwrap();
    assert_eq!(no_filters.total, 6.0);
}

#[test]
fn country_shares_top_folding_and_coverage() {
    let shares = CountryShares {
        rows: vec![
            ("SWEDEN".to_owned(), 3.0),
            ("GERMANY".to_owned(), 2.0),
            (UNRESOLVED.to_owned(), 5.0),
            ("FRANCE".to_owned(), 2.0),
            ("TAIWAN".to_owned(), 1.0),
        ],
        total: 13.0,
        unresolved: 5.0,
        version: 1,
        basis: Basis::Owner,
        presence: Presence::ConfirmedF2f,
        weighted: false,
    };
    assert_eq!(shares.resolved(), 8.0);
    assert!((shares.resolved_share() - 8.0 / 13.0).abs() < 1e-12);
    assert_eq!(shares.coverage_note(), "62% resolved, 5 unclassified");

    let top2 = shares.top(2);
    assert_eq!(
        top2.rows,
        vec![
            ("SWEDEN".to_owned(), 3.0),
            ("GERMANY".to_owned(), 2.0),
            ("others".to_owned(), 3.0),
            (UNRESOLVED.to_owned(), 5.0),
        ]
    );
    assert_eq!(top2.total, 13.0);
    assert_eq!(top2.unresolved, 5.0);
    assert_eq!(top2.version, 1);
    assert_eq!(top2.basis, Basis::Owner);
    assert_eq!(top2.presence, Presence::ConfirmedF2f);
    assert!(!top2.weighted);

    let top0 = shares.top(0);
    assert_eq!(
        top0.rows,
        vec![("others".to_owned(), 8.0), (UNRESOLVED.to_owned(), 5.0),]
    );

    // Ties keep the input row order (stable sort); unresolved rows stay last.
    let top_all = shares.top(10);
    assert_eq!(
        top_all.rows,
        vec![
            ("SWEDEN".to_owned(), 3.0),
            ("GERMANY".to_owned(), 2.0),
            ("FRANCE".to_owned(), 2.0),
            ("TAIWAN".to_owned(), 1.0),
            (UNRESOLVED.to_owned(), 5.0),
        ]
    );

    let empty = CountryShares {
        rows: Vec::new(),
        total: 0.0,
        unresolved: 0.0,
        version: 1,
        basis: Basis::Registration,
        presence: Presence::Registered,
        weighted: true,
    };
    assert_eq!(empty.resolved(), 0.0);
    assert_eq!(empty.resolved_share(), 0.0);
    assert_eq!(empty.coverage_note(), "no rows");
    assert!(empty.top(5).rows.is_empty());
}

#[test]
fn enum_parsing_and_errors() {
    assert_eq!(Basis::as_str(&Basis::Owner), "owner");
    assert_eq!(Basis::as_str(&Basis::Registration), "registration");
    assert_eq!(Basis::from_str("owner").unwrap(), Basis::Owner);
    assert_eq!(
        "registration".parse::<Basis>().unwrap(),
        Basis::Registration
    );
    let basis_error = "subsidiary".parse::<Basis>().unwrap_err();
    assert!(matches!(
        basis_error,
        AnalyticsError::UnknownBasis(ref value) if value == "subsidiary"
    ));
    assert_eq!(basis_error.to_string(), "unknown basis: subsidiary");

    let presences = [
        (Presence::Registered, "registered"),
        (Presence::Online, "online"),
        (Presence::Confirmed, "confirmed"),
        (Presence::ConfirmedF2f, "confirmed_f2f"),
    ];
    for (presence, text) in presences {
        assert_eq!(presence.as_str(), text);
        assert_eq!(Presence::from_str(text).unwrap(), presence);
        assert_eq!(text.parse::<Presence>().unwrap(), presence);
    }
    let presence_error = "maybe".parse::<Presence>().unwrap_err();
    assert!(matches!(
        presence_error,
        AnalyticsError::UnknownPresence(ref value) if value == "maybe"
    ));
    assert_eq!(presence_error.to_string(), "unknown presence: maybe");

    let grains = [
        (Grain::Quarter, "quarter"),
        (Grain::Year, "year"),
        (Grain::Month, "month"),
    ];
    for (grain, text) in grains {
        assert_eq!(grain.as_str(), text);
        assert_eq!(Grain::from_str(text).unwrap(), grain);
        assert_eq!(text.parse::<Grain>().unwrap(), grain);
    }
    let grain_error = "week".parse::<Grain>().unwrap_err();
    assert!(matches!(
        grain_error,
        AnalyticsError::UnknownGrain(ref value) if value == "week"
    ));
    assert_eq!(grain_error.to_string(), "unknown grain: week");
}

#[test]
fn country_series_grains_display_names_and_filters() {
    let (_dir, conn) = new_db();
    seed_country_db(&conn);

    let quarter = country_series(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        Grain::Quarter,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(quarter.len(), 6);
    assert!(quarter
        .iter()
        .all(|row| row.period.ends_with("-Q1") || row.period.ends_with("-Q2")));
    let q1: Vec<&SeriesRow> = quarter
        .iter()
        .filter(|row| row.period == "2024-Q1")
        .collect();
    assert_eq!(q1.len(), 4);
    assert_eq!(
        q1.iter()
            .map(|row| row.country.as_str())
            .collect::<Vec<_>>()
            .len(),
        4
    );
    let q1_countries: BTreeMap<String, f64> = quarter
        .iter()
        .filter(|row| row.period == "2024-Q1")
        .map(|row| (row.country.clone(), row.n))
        .collect();
    assert_eq!(
        q1_countries,
        BTreeMap::from([
            (UNRESOLVED.to_owned(), 1.0),
            ("France".to_owned(), 1.0),
            ("Germany".to_owned(), 1.0),
            ("Sweden".to_owned(), 1.0),
        ])
    );
    assert!(quarter.iter().any(|row| {
        row.period == "2024-Q2" && row.group_code == "SA3" && row.country == UNRESOLVED
    }));
    assert!(quarter.iter().any(|row| {
        row.period == "2025-Q1"
            && row.group_code == "RAN2"
            && row.country == "France"
            && row.n == 1.0
    }));

    let year = country_series(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        Grain::Year,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(year.len(), 5);
    assert_eq!(year[0].period, "2024");
    assert_eq!(year[0].group_code, "SA3");
    assert_eq!(year[0].country, UNRESOLVED);
    assert_eq!(year[0].n, 2.0);
    assert_eq!(year.last().unwrap().period, "2025");
    assert_eq!(year.last().unwrap().group_code, "RAN2");
    assert_eq!(year.last().unwrap().country, "France");

    let month = country_series(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        Grain::Month,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(month.len(), 6);
    assert!(month.iter().any(|row| row.period == "2024-01"));
    assert!(month.iter().any(|row| row.period == "2024-04"));
    assert!(month.iter().any(|row| row.period == "2025-02"));

    let registration = country_series(
        &conn,
        1,
        Basis::Registration,
        Presence::ConfirmedF2f,
        Grain::Quarter,
        false,
        None,
        None,
    )
    .unwrap();
    // n DESC ordering within the period/group: Taiwan has two rows.
    assert_eq!(registration[0].period, "2024-Q1");
    assert_eq!(registration[0].country, "Taiwan");
    assert_eq!(registration[0].n, 2.0);
    assert!(registration.iter().any(|row| row.country == "Sweden"));
    assert!(registration.iter().any(|row| row.country == "France"));

    let weighted = country_series(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        Grain::Quarter,
        true,
        None,
        None,
    )
    .unwrap();
    assert!(weighted.iter().any(|row| {
        row.period == "2024-Q2"
            && row.group_code == "SA3"
            && row.country == UNRESOLVED
            && row.n == 0.5
    }));
    let weighted_total: f64 = weighted.iter().map(|row| row.n).sum();
    assert_eq!(weighted_total, 5.5);

    let roles = vec!["delegate".to_owned()];
    let by_role = country_series(
        &conn,
        1,
        Basis::Owner,
        Presence::Registered,
        Grain::Quarter,
        false,
        Some(&roles),
        None,
    )
    .unwrap();
    assert_eq!(by_role.len(), 5);
    assert_eq!(by_role.iter().map(|row| row.n).sum::<f64>(), 5.0);

    let by_period = country_series(
        &conn,
        1,
        Basis::Owner,
        Presence::Registered,
        Grain::Quarter,
        false,
        None,
        Some(("2024-01-01", "2024-04-30")),
    )
    .unwrap();
    assert_eq!(by_period.len(), 7);
    assert!(by_period.iter().all(|row| row.period.starts_with("2024-")));
}

#[test]
fn hhi_skips_unresolved_and_reports_top_country() {
    let series = vec![
        SeriesRow {
            period: "2024-Q1".to_owned(),
            group_code: "SA3".to_owned(),
            country: "Sweden".to_owned(),
            n: 1.0,
        },
        SeriesRow {
            period: "2024-Q1".to_owned(),
            group_code: "SA3".to_owned(),
            country: "Germany".to_owned(),
            n: 1.0,
        },
        SeriesRow {
            period: "2024-Q1".to_owned(),
            group_code: "SA3".to_owned(),
            country: UNRESOLVED.to_owned(),
            n: 1.0,
        },
        SeriesRow {
            period: "2024-Q1".to_owned(),
            group_code: "SA3".to_owned(),
            country: "France".to_owned(),
            n: 2.0,
        },
        SeriesRow {
            period: "2024-Q2".to_owned(),
            group_code: "SA3".to_owned(),
            country: "Sweden".to_owned(),
            n: 1.0,
        },
        SeriesRow {
            period: "2024-Q2".to_owned(),
            group_code: "SA3".to_owned(),
            country: "Germany".to_owned(),
            n: 1.0,
        },
        SeriesRow {
            period: "2024-Q3".to_owned(),
            group_code: "RAN2".to_owned(),
            country: UNRESOLVED.to_owned(),
            n: 3.0,
        },
    ];
    let rows = hhi_by_group(&series);
    assert_eq!(
        rows,
        vec![
            HhiRow {
                period: "2024-Q1".to_owned(),
                group_code: "SA3".to_owned(),
                hhi: 0.375,
                top_country: "France".to_owned(),
                top_share: 0.5,
                n: 4.0,
            },
            HhiRow {
                period: "2024-Q2".to_owned(),
                group_code: "SA3".to_owned(),
                hhi: 0.5,
                top_country: "Germany".to_owned(),
                top_share: 0.5,
                n: 2.0,
            },
        ]
    );
}

#[test]
fn hhi_from_series_is_bounded() {
    let (_dir, conn) = new_db();
    seed_country_db(&conn);
    let series = country_series(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        Grain::Quarter,
        false,
        None,
        None,
    )
    .unwrap();
    let rows = hhi_by_group(&series);
    assert!(!rows.is_empty());
    for row in rows {
        assert!((0.0..=1.0).contains(&row.hhi));
        assert!((0.0..=1.0).contains(&row.top_share));
        assert!(row.n > 0.0);
    }
}

fn seed_newcomers_db(conn: &Connection) {
    insert_meeting(conn, 1, "SA3", "2024-01-10", 0, 1.0);
    insert_meeting(conn, 2, "SA3", "2024-03-15", 0, 1.0);
    insert_meeting(conn, 3, "RAN2", "2024-02-01", 0, 1.0);
    insert_meeting(conn, 4, "SA3", "2024-02-20", 1, 1.0);
    insert_org(conn, 1, "Alpha");
    insert_org(conn, 2, "Beta");
    insert_org(conn, 3, "Gamma");
    insert_org(conn, 4, "Delta");
    insert_ownership(conn, 1, 1, Some("SWEDEN"), Some("SWEDEN"));
    insert_ownership(conn, 2, 1, Some("GERMANY"), Some("GERMANY"));
    insert_ownership(conn, 3, 1, None, Some("TAIWAN"));
    insert_ownership(conn, 4, 1, Some("FRANCE"), Some("FRANCE"));

    // Online first appearance still counts (presence_confirmed=1 quirk).
    insert_attendance(
        conn,
        20,
        201,
        1,
        1,
        "delegate",
        Some(1),
        1,
        Some("FRANCE"),
        Some("GERMANY"),
    );
    insert_attendance(
        conn,
        21,
        201,
        2,
        2,
        "delegate",
        Some(2),
        1,
        Some("GERMANY"),
        Some("SWEDEN"),
    );
    // NULL presence_type still counts: only presence_confirmed is filtered.
    insert_attendance(
        conn,
        22,
        202,
        2,
        3,
        "delegate",
        None,
        1,
        Some("TAIWAN"),
        None,
    );
    insert_attendance(
        conn,
        23,
        203,
        3,
        2,
        "delegate",
        Some(2),
        1,
        Some("GERMANY"),
        Some("FRANCE"),
    );
    // Cancelled meeting is excluded.
    insert_attendance(
        conn,
        24,
        204,
        4,
        1,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    // Unconfirmed first row is excluded; first confirmed row is at meeting 2.
    insert_attendance(
        conn,
        25,
        205,
        1,
        1,
        "delegate",
        Some(2),
        0,
        Some("FRANCE"),
        Some("SWEDEN"),
    );
    insert_attendance(
        conn,
        26,
        205,
        2,
        4,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("FRANCE"),
    );
    // Same person/group/date at two orgs: first participant_id wins country.
    insert_attendance(
        conn,
        27,
        206,
        1,
        1,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    insert_attendance(
        conn,
        28,
        206,
        1,
        2,
        "delegate",
        Some(2),
        1,
        Some("GERMANY"),
        Some("GERMANY"),
    );
}

#[test]
fn newcomers_counts_first_confirmed_month_and_country() {
    let (_dir, conn) = new_db();
    seed_newcomers_db(&conn);

    let owner = newcomers(&conn, 1, Basis::Owner).unwrap();
    assert_eq!(
        owner,
        vec![
            NewcomerRow {
                month: "2024-01".to_owned(),
                country: "Sweden".to_owned(),
                new_people: 2,
            },
            NewcomerRow {
                month: "2024-02".to_owned(),
                country: "Germany".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-03".to_owned(),
                country: UNRESOLVED.to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-03".to_owned(),
                country: "France".to_owned(),
                new_people: 1,
            },
        ]
    );

    let registration = newcomers(&conn, 1, Basis::Registration).unwrap();
    assert_eq!(
        registration,
        vec![
            NewcomerRow {
                month: "2024-01".to_owned(),
                country: "France".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-01".to_owned(),
                country: "Sweden".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-02".to_owned(),
                country: "Germany".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-03".to_owned(),
                country: "Sweden".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-03".to_owned(),
                country: "Taiwan".to_owned(),
                new_people: 1,
            },
        ]
    );

    let v0 = newcomers(&conn, 0, Basis::Owner).unwrap();
    assert_eq!(
        v0,
        vec![
            NewcomerRow {
                month: "2024-01".to_owned(),
                country: "Germany".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-01".to_owned(),
                country: "Sweden".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-02".to_owned(),
                country: "France".to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-03".to_owned(),
                country: UNRESOLVED.to_owned(),
                new_people: 1,
            },
            NewcomerRow {
                month: "2024-03".to_owned(),
                country: "France".to_owned(),
                new_people: 1,
            },
        ]
    );
}

#[test]
fn f2f_ratio_uses_registered_base_and_sorts_descending() {
    let (_dir, conn) = new_db();
    seed_country_db(&conn);

    let rows = f2f_ratio(&conn, 1, Basis::Owner).unwrap();
    assert_eq!(
        rows,
        vec![
            F2fRow {
                country: UNRESOLVED.to_owned(),
                confirmed_f2f: 2.0,
                registered: 2.0,
                ratio: Some(1.0),
            },
            F2fRow {
                country: "France".to_owned(),
                confirmed_f2f: 2.0,
                registered: 2.0,
                ratio: Some(1.0),
            },
            F2fRow {
                country: "Germany".to_owned(),
                confirmed_f2f: 1.0,
                registered: 3.0,
                ratio: Some(0.333),
            },
            F2fRow {
                country: "Sweden".to_owned(),
                confirmed_f2f: 1.0,
                registered: 2.0,
                ratio: Some(0.5),
            },
        ]
    );

    let registration = f2f_ratio(&conn, 1, Basis::Registration).unwrap();
    assert_eq!(registration.len(), 3);
    assert!(registration
        .iter()
        .all(|row| row.confirmed_f2f == 2.0 && row.registered == 3.0 && row.ratio == Some(0.667)));
    let countries: Vec<&str> = registration
        .iter()
        .map(|row| row.country.as_str())
        .collect();
    assert_eq!(countries, vec!["France", "Sweden", "Taiwan"]);
}

fn seed_churn_db(conn: &Connection) {
    insert_meeting(conn, 1, "SA3", "2024-01-10", 0, 1.0);
    insert_meeting(conn, 2, "SA3", "2024-03-05", 0, 1.0);
    insert_meeting(conn, 3, "SA3", "2024-02-01", 1, 1.0);
    insert_meeting(conn, 4, "RAN2", "2024-04-01", 0, 1.0);
    insert_org(conn, 1, "Alpha");
    insert_org(conn, 2, "Beta");
    insert_org(conn, 3, "Gamma");
    insert_person(conn, 301, Some("Alice"));
    insert_person(conn, 302, Some("Bob"));
    insert_person(conn, 303, None);
    insert_person(conn, 304, Some("Dave"));
    insert_person(conn, 305, Some("Eve"));

    // Alice: three orgs over time; the repeated org1 at meeting 4 keeps the
    // earlier first date.
    insert_attendance(conn, 1, 301, 1, 1, "delegate", Some(2), 1, None, None);
    insert_attendance(conn, 2, 301, 2, 2, "delegate", Some(2), 1, None, None);
    insert_attendance(conn, 3, 301, 4, 3, "delegate", Some(2), 1, None, None);
    insert_attendance(conn, 4, 301, 4, 1, "delegate", Some(2), 1, None, None);
    // Bob: single org is filtered out.
    insert_attendance(conn, 5, 302, 1, 1, "delegate", Some(2), 1, None, None);
    insert_attendance(conn, 6, 302, 2, 1, "delegate", Some(2), 1, None, None);
    // Carol: no display name; Beta -> Gamma.
    insert_attendance(conn, 7, 303, 1, 2, "delegate", Some(2), 1, None, None);
    insert_attendance(conn, 8, 303, 2, 3, "delegate", Some(2), 1, None, None);
    // Dave: unconfirmed row ignored; two orgs on the same date order by org_id.
    insert_attendance(conn, 9, 304, 1, 3, "delegate", Some(2), 0, None, None);
    insert_attendance(conn, 10, 304, 4, 2, "delegate", Some(2), 1, None, None);
    insert_attendance(conn, 11, 304, 4, 1, "delegate", Some(2), 1, None, None);
    // Eve: cancelled meeting ignored, leaving a single org.
    insert_attendance(conn, 12, 305, 3, 1, "delegate", Some(2), 1, None, None);
    insert_attendance(conn, 13, 305, 2, 2, "delegate", Some(2), 1, None, None);
}

#[test]
fn org_churn_paths_movements_and_order() {
    let (_dir, conn) = new_db();
    seed_churn_db(&conn);

    let rows = org_churn(&conn).unwrap();
    assert_eq!(
        rows,
        vec![
            ChurnRow {
                person_id: 301,
                display: Some("Alice".to_owned()),
                orgs: "Alpha -> Beta -> Gamma".to_owned(),
                first_date: "2024-01-10".to_owned(),
                movements: 2,
            },
            ChurnRow {
                person_id: 303,
                display: None,
                orgs: "Beta -> Gamma".to_owned(),
                first_date: "2024-01-10".to_owned(),
                movements: 1,
            },
            ChurnRow {
                person_id: 304,
                display: Some("Dave".to_owned()),
                orgs: "Alpha -> Beta".to_owned(),
                first_date: "2024-04-01".to_owned(),
                movements: 1,
            },
        ]
    );
}

#[test]
fn betweenness_path_and_triangle() {
    let path = BTreeMap::from([
        (1, BTreeMap::from([(2, 1)])),
        (2, BTreeMap::from([(1, 1), (3, 1)])),
        (3, BTreeMap::from([(2, 1)])),
    ]);
    let scores = betweenness(&path);
    assert_eq!(scores.keys().copied().collect::<Vec<_>>(), vec![1, 2, 3]);
    assert_eq!(scores[&1], 0.0);
    assert_eq!(scores[&2], 1.0);
    assert_eq!(scores[&3], 0.0);

    let triangle = BTreeMap::from([
        (1, BTreeMap::from([(2, 1), (3, 1)])),
        (2, BTreeMap::from([(1, 1), (3, 1)])),
        (3, BTreeMap::from([(1, 1), (2, 1)])),
    ]);
    let triangle_scores = betweenness(&triangle);
    assert!(triangle_scores.values().all(|value| *value == 0.0));
}

/// Shared confirmed-participation fixture for org graph, group bridges and
/// org lift. Includes cancelled, unconfirmed and online-confirmed rows.
fn seed_graph_db(conn: &Connection) {
    for (id, name) in [
        (1, "Acme"),
        (2, "Bravo"),
        (3, "Ciel"),
        (4, "Delta"),
        (5, "Echo"),
        (6, "Foxtrot"),
    ] {
        insert_org(conn, id, name);
    }
    insert_meeting(conn, 1, "G1", "2024-01-01", 0, 1.0);
    insert_meeting(conn, 2, "G2", "2024-02-01", 0, 1.0);
    insert_meeting(conn, 3, "G1", "2024-03-01", 0, 1.0);
    insert_meeting(conn, 4, "G3", "2024-04-01", 1, 1.0);
    insert_meeting(conn, 5, "G3", "2024-05-01", 0, 1.0);

    let mut participant = 0_i64;
    let mut add =
        |person: i64, meeting: i64, org: i64, presence_type: Option<i64>, confirmed: i64| {
            participant += 1;
            insert_attendance(
                conn,
                participant,
                person,
                meeting,
                org,
                "delegate",
                presence_type,
                confirmed,
                None,
                None,
            );
        };

    // Meeting 1 (G1): org1 x3, org2 x2 (one online-confirmed), org3 x1;
    // plus an unconfirmed org4 row that must be ignored.
    add(1, 1, 1, Some(2), 1);
    add(2, 1, 1, Some(2), 1);
    add(3, 1, 1, Some(2), 1);
    add(4, 1, 2, Some(2), 1);
    add(5, 1, 2, Some(1), 1);
    add(6, 1, 3, Some(2), 1);
    add(13, 1, 4, Some(2), 0);

    // Meeting 2 (G2): org1 x3, org2 x2, org4 x2.
    add(1, 2, 1, Some(2), 1);
    add(2, 2, 1, Some(2), 1);
    add(3, 2, 1, Some(2), 1);
    add(4, 2, 2, Some(2), 1);
    add(5, 2, 2, Some(2), 1);
    add(7, 2, 4, Some(2), 1);
    add(8, 2, 4, Some(2), 1);

    // Meeting 3 (G1): org1 x2, org3 x2, org5 x1, org6 x1.
    add(1, 3, 1, Some(2), 1);
    add(2, 3, 1, Some(2), 1);
    add(6, 3, 3, Some(2), 1);
    add(9, 3, 3, Some(2), 1);
    add(10, 3, 5, Some(2), 1);
    add(11, 3, 6, Some(2), 1);

    // Meeting 4 (G3, cancelled): must be ignored by every graph builder.
    add(1, 4, 1, Some(2), 1);
    add(2, 4, 2, Some(2), 1);
    add(3, 4, 3, Some(2), 1);

    // Meeting 5 (G3): org1 x2, org2 x1.
    add(1, 5, 1, Some(2), 1);
    add(6, 5, 1, Some(2), 1);
    add(7, 5, 2, Some(2), 1);
}

#[test]
fn org_graph_threshold_copresence_and_symmetry() {
    let (_dir, conn) = new_db();
    seed_graph_db(&conn);

    let adjacency = org_graph(&conn, 3).unwrap();
    let expected = BTreeMap::from([
        (1, BTreeMap::from([(2, 3), (3, 2)])),
        (2, BTreeMap::from([(1, 3), (3, 1)])),
        (3, BTreeMap::from([(1, 2), (2, 1)])),
    ]);
    assert_eq!(adjacency, expected);
    for (left, neighbors) in &adjacency {
        for (right, weight) in neighbors {
            assert_eq!(adjacency[right][left], *weight);
        }
    }

    // At threshold 4 only org1 (10) and org2 (5) survive; they share 3
    // meetings. Org4's unconfirmed row must not push it over any threshold.
    let strict = org_graph(&conn, 4).unwrap();
    assert_eq!(
        strict,
        BTreeMap::from([(1, BTreeMap::from([(2, 3)])), (2, BTreeMap::from([(1, 3)])),])
    );

    let too_high = org_graph(&conn, 11).unwrap();
    assert!(too_high.is_empty());
}

#[test]
fn group_bridges_unique_pairs_and_people_counts() {
    let (_dir, conn) = new_db();
    seed_graph_db(&conn);

    let rows = group_bridges(&conn).unwrap();
    assert_eq!(
        rows,
        vec![
            GroupBridgeRow {
                group_a: "G1".to_owned(),
                group_b: "G2".to_owned(),
                people: 5,
                people_a: 9,
                people_b: 7,
            },
            GroupBridgeRow {
                group_a: "G1".to_owned(),
                group_b: "G3".to_owned(),
                people: 2,
                people_a: 9,
                people_b: 3,
            },
            GroupBridgeRow {
                group_a: "G2".to_owned(),
                group_b: "G3".to_owned(),
                people: 2,
                people_a: 7,
                people_b: 3,
            },
        ]
    );
    let pairs: Vec<(String, String)> = rows
        .iter()
        .map(|row| (row.group_a.clone(), row.group_b.clone()))
        .collect();
    let unique: std::collections::BTreeSet<(String, String)> = pairs.iter().cloned().collect();
    assert_eq!(pairs.len(), unique.len());
    assert!(rows
        .iter()
        .all(|row| row.group_a <= row.group_b && row.people >= 1));
}

#[test]
fn org_lift_shape_labels_matrix_rounding_and_filters() {
    let (_dir, conn) = new_db();
    seed_graph_db(&conn);

    let lift = org_lift(&conn, 4, 1).unwrap();
    assert_eq!(lift.top_orgs, vec![1, 2, 3, 4]);
    assert_eq!(lift.labels, vec!["Acme", "Bravo", "Ciel", "Delta"]);
    assert_eq!(lift.rows.len(), 5);
    assert!(!lift.matrix.contains_key(&(3, 4)));
    assert!(!lift.matrix.contains_key(&(4, 3)));
    for ((left, right), value) in &lift.matrix {
        let symmetric = lift.matrix[&(*right, *left)];
        assert_eq!(symmetric, *value);
    }
    assert!((lift.matrix[&(1, 2)] - 1.0).abs() < 1e-12);
    assert!((lift.matrix[&(1, 3)] - 1.0).abs() < 1e-12);
    assert!((lift.matrix[&(1, 4)] - 1.0).abs() < 1e-12);
    assert!((lift.matrix[&(2, 3)] - 2.0 / 3.0).abs() < 1e-12);
    assert!((lift.matrix[&(2, 4)] - 4.0 / 3.0).abs() < 1e-12);

    assert_eq!(
        lift.rows,
        vec![
            OrgLiftRow {
                org_a: "Bravo".to_owned(),
                org_b: "Delta".to_owned(),
                meetings_a: 3,
                meetings_b: 1,
                shared: 1,
                lift: 1.33,
                jaccard: 0.333,
            },
            OrgLiftRow {
                org_a: "Acme".to_owned(),
                org_b: "Bravo".to_owned(),
                meetings_a: 4,
                meetings_b: 3,
                shared: 3,
                lift: 1.0,
                jaccard: 0.75,
            },
            OrgLiftRow {
                org_a: "Acme".to_owned(),
                org_b: "Ciel".to_owned(),
                meetings_a: 4,
                meetings_b: 2,
                shared: 2,
                lift: 1.0,
                jaccard: 0.5,
            },
            OrgLiftRow {
                org_a: "Acme".to_owned(),
                org_b: "Delta".to_owned(),
                meetings_a: 4,
                meetings_b: 1,
                shared: 1,
                lift: 1.0,
                jaccard: 0.25,
            },
            OrgLiftRow {
                org_a: "Bravo".to_owned(),
                org_b: "Ciel".to_owned(),
                meetings_a: 3,
                meetings_b: 2,
                shared: 1,
                lift: 0.67,
                jaccard: 0.25,
            },
        ]
    );

    let filtered = org_lift(&conn, 4, 2).unwrap();
    assert_eq!(filtered.top_orgs, vec![1, 2, 3, 4]);
    assert_eq!(filtered.labels, vec!["Acme", "Bravo", "Ciel", "Delta"]);
    assert_eq!(filtered.rows.len(), 2);
    assert_eq!(
        filtered
            .rows
            .iter()
            .map(|row| (row.org_a.as_str(), row.org_b.as_str(), row.shared))
            .collect::<Vec<_>>(),
        vec![("Acme", "Bravo", 3), ("Acme", "Ciel", 2)]
    );
    assert_eq!(
        filtered.matrix.keys().copied().collect::<Vec<_>>(),
        vec![(1, 2), (1, 3), (2, 1), (3, 1)]
    );

    let small = org_lift(&conn, 2, 1).unwrap();
    assert_eq!(small.top_orgs, vec![1, 2]);
    assert_eq!(small.labels, vec!["Acme", "Bravo"]);
    assert_eq!(small.rows.len(), 1);
    assert_eq!(small.rows[0].org_a, "Acme");
    assert_eq!(small.rows[0].org_b, "Bravo");
    assert_eq!(small.rows[0].shared, 3);
    assert_eq!(small.rows[0].lift, 1.0);
    assert_eq!(small.rows[0].jaccard, 0.75);
    assert_eq!(
        small.matrix.keys().copied().collect::<Vec<_>>(),
        vec![(1, 2), (2, 1)]
    );
}
