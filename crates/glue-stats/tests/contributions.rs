//! Stats contribution/company/country analytics tests (P4-13), porting the
//! analytics and data cases from `gpp_stats/tests/test_contributions.py` plus
//! load/normalization, attendance matching and attendance-table/gov coverage.
//!
//! Render-only legacy cases (`host_effect_chart_sidecar`,
//! `lift_nodes_forces_bsi`, `country_leverage_zoom` and
//! `negative_host_effect_chart_sidecars`) belong to the P4-15 render module;
//! their underlying data paths are covered here.

use std::collections::{BTreeMap, BTreeSet};

use glue_stats::analytics::contributions::*;
use glue_stats::analytics::Presence;
use glue_stats::sa3::{MeetingEntry, TdocWorkbook};
use glue_stats::schema::ensure_stats_schema;
use rusqlite::{params, Connection};
use tempfile::{tempdir, TempDir};

fn part(doc_id: i64) -> ContributionPart {
    ContributionPart {
        doc_id,
        meeting: "SA3#1-X".to_owned(),
        number: Some(1),
        date: Some("2024-01-01".to_owned()),
        adhoc: false,
        company: "Huawei".to_owned(),
        company_key: "huawei".to_owned(),
        country: Some("China".to_owned()),
        weight: 1.0,
        clean: true,
        outcome: "positive".to_owned(),
        status: "approved".to_owned(),
        r#type: "pCR".to_owned(),
        spec: "33.501".to_owned(),
        wis: vec!["SCAS-1".to_owned()],
        scas: true,
        contact: "A".to_owned(),
        contact_id: Some(1),
    }
}

fn named_part(
    doc_id: i64,
    meeting: &str,
    company: &str,
    company_key: &str,
    country: Option<&str>,
    weight: f64,
) -> ContributionPart {
    let mut value = part(doc_id);
    value.meeting = meeting.to_owned();
    value.company = company.to_owned();
    value.company_key = company_key.to_owned();
    value.country = country.map(str::to_owned);
    value.weight = weight;
    value
}

fn meta(label: &str, date: Option<&str>, number: Option<u32>) -> MeetingMeta {
    MeetingMeta {
        label: label.to_owned(),
        date: date.map(str::to_owned),
        number,
        adhoc: false,
        file: "x.xlsx".to_owned(),
    }
}

fn matched_entry(location: &str, online: i64) -> AttendanceMeeting {
    AttendanceMeeting {
        location: Some(location.to_owned()),
        online: Some(online),
        r#type: Some("OR".to_owned()),
        ..AttendanceMeeting::default()
    }
}

fn count_map(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), *value))
        .collect()
}

fn count_entries(pairs: &[(&str, i64)]) -> Vec<(String, i64)> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), *value))
        .collect()
}

fn new_db() -> (TempDir, Connection) {
    let dir = tempdir().unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    (dir, conn)
}

fn insert_org(conn: &Connection, org_id: i64, name: &str) {
    conn.execute(
        "INSERT INTO org(org_id, canonical_name) VALUES (?1, ?2)",
        params![org_id, name],
    )
    .unwrap();
}

fn insert_ownership(conn: &Connection, org_id: i64, owner_country: Option<&str>) {
    conn.execute(
        "INSERT INTO org_ownership(org_id, version, registration_country, owner_country, \
         method, confidence, decided_at) VALUES (?1, 1, ?2, ?2, 'test', 1.0, '2024-01-01')",
        params![org_id, owner_country],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn insert_portal_meeting(
    conn: &Connection,
    meeting_id: i64,
    group_code: &str,
    title: Option<&str>,
    short_title: Option<&str>,
    start_date: Option<&str>,
    location: Option<&str>,
    online: Option<i64>,
    meeting_type: Option<&str>,
    doc_count: Option<i64>,
    cancelled: i64,
) {
    conn.execute(
        "INSERT INTO meeting(meeting_id, group_code, type, title, short_title, start_date, \
         location, online, doc_count, cancelled, weight) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1.0)",
        params![
            meeting_id,
            group_code,
            meeting_type,
            title,
            short_title,
            start_date,
            location,
            online,
            doc_count,
            cancelled,
        ],
    )
    .unwrap();
}

fn insert_attendance(
    conn: &Connection,
    person_id: i64,
    meeting_id: i64,
    org_id: i64,
    presence_type: i64,
    presence_confirmed: i64,
) {
    conn.execute(
        "INSERT INTO attendance(person_id, meeting_id, hiring_org_id, presence_type, \
         presence_confirmed, resolution_version) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
        params![
            person_id,
            meeting_id,
            org_id,
            presence_type,
            presence_confirmed
        ],
    )
    .unwrap();
}

// --- totals / outcomes / concentration / portfolio -----------------------

#[test]
fn totals_split_one_over_n() {
    let parts = vec![
        named_part(1, "SA3#1-X", "Huawei", "huawei", Some("China"), 0.5),
        named_part(2, "SA3#1-X", "Ericsson", "ericsson", Some("Sweden"), 0.5),
    ];
    let rows = totals(&parts, Dimension::Country);
    let values: BTreeMap<String, f64> = rows.into_iter().map(|row| (row.name, row.value)).collect();
    assert_eq!(
        values,
        BTreeMap::from([("China".to_owned(), 0.5), ("Sweden".to_owned(), 0.5)])
    );
}

#[test]
fn totals_excludes_unresolved_and_unclean() {
    let mut unresolved = part(1);
    unresolved.country = None;
    let mut unclean = part(2);
    unclean.clean = false;
    unclean.weight = 5.0;
    let parts = vec![unresolved, unclean];
    assert!(totals(&parts, Dimension::Country).is_empty());
}

#[test]
fn outcome_table_technical_only() {
    let parts = vec![
        part(1),
        {
            let mut p = part(2);
            p.outcome = "negative".to_owned();
            p
        },
        {
            let mut p = part(3);
            p.r#type = "discussion".to_owned();
            p
        },
    ];
    let rows = outcome_table(&parts, Dimension::Country);
    assert_eq!(rows[0].positive, 50.0);
    assert_eq!(rows[0].negative, 50.0);
    assert_eq!(rows[0].pending, 0.0);
}

#[test]
fn concentration_series_basic_and_attendance() {
    let meta = meta("SA3#1-X", Some("2024-01-01"), Some(1));
    let parts = vec![
        part(1),
        named_part(2, "SA3#1-X", "Nokia", "nokia", Some("Finland"), 1.0),
    ];
    let mut parts = parts;
    parts[0].weight = 3.0;
    let rows = concentration_series(&parts, std::slice::from_ref(&meta));
    assert_eq!(rows[0].country_hhi, Some(0.625));
    assert_eq!(rows[0].docs, 4.0);
    assert_eq!(rows[0].country_top1, Some(0.75));
    assert_eq!(rows[0].country_top5, Some(1.0));
    assert_eq!(rows[0].attendance_country_hhi, None);

    let attendance = BTreeMap::from([(
        "SA3#1-X".to_owned(),
        count_map(&[("China", 3), ("Finland", 1)]),
    )]);
    let with_attendance = concentration_series_with(&parts, &[meta], Some(&attendance));
    assert_eq!(with_attendance[0].attendance_country_hhi, Some(0.625));
}

#[test]
fn cooperation_pairs_uses_doc_id() {
    let data = ContributionData {
        parts: vec![
            named_part(1, "SA3#1-X", "Huawei", "huawei", Some("China"), 0.5),
            named_part(1, "SA3#1-X", "Ericsson", "ericsson", Some("Sweden"), 0.5),
            named_part(2, "SA3#1-X", "Huawei", "huawei", Some("China"), 1.0),
            named_part(3, "SA3#1-X", "Ericsson", "ericsson", Some("Sweden"), 1.0),
        ],
        ..ContributionData::default()
    };
    let rows = cooperation_pairs(&data, Dimension::Country);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].docs, 1);
    assert_eq!(rows[0].a, "China");
    assert_eq!(rows[0].b, "Sweden");
    assert_eq!(rows[0].lift, 1.0);
}

#[test]
fn portfolio_row_normalised() {
    let mut second = part(2);
    second.spec = "33.102".to_owned();
    let parts = vec![part(1), second];
    let (rows, cols, keys) = portfolio_table(&parts, Dimension::Country, PortfolioColumn::Spec);
    let expected: BTreeSet<String> = ["33.501".to_owned(), "33.102".to_owned()].into();
    assert_eq!(cols.into_iter().collect::<BTreeSet<_>>(), expected);
    assert_eq!(rows[0].value("33.501"), 50.0);
    assert_eq!(rows[0].value("33.102"), 50.0);
    assert_eq!(keys, vec!["China".to_owned()]);
}

// --- location / host effect ---------------------------------------------

#[test]
fn location_country_mapping() {
    assert_eq!(location_country(Some("Prague")), Some("Czechia"));
    assert_eq!(location_country(Some("Vancouver")), Some("Canada"));
    assert_eq!(location_country(Some("Online")), None);
    assert_eq!(location_country(None), None);
    assert_eq!(location_country(Some("  Prague  ")), Some("Czechia"));
    assert_eq!(location_country(Some("San Antonio")), Some("United States"));
}

#[test]
fn host_effect_single_meeting() {
    let meta = meta("SA3#129-Prague", Some("2026-09-23"), Some(129));
    let data = ContributionData {
        parts: vec![
            named_part(
                1,
                "SA3#129-Prague",
                "Ericsson",
                "ericsson",
                Some("Sweden"),
                1.0,
            ),
            named_part(2, "SA3#129-Prague", "Acme", "acme", Some("Czechia"), 1.0),
        ],
        meetings: vec![meta],
        ..ContributionData::default()
    };
    let matched = BTreeMap::from([(
        "SA3#129-Prague".to_owned(),
        AttendanceMeeting {
            location: Some("Prague".to_owned()),
            online: Some(0),
            r#type: Some("OR".to_owned()),
            ..AttendanceMeeting::default()
        },
    )]);
    let rows = host_effect(&data, &matched);
    assert_eq!(rows[0].host_country, "Czechia");
    assert_eq!(rows[0].local_doc_share_pct, Some(50.0));
    assert_eq!(rows[0].baseline_nonhost_share_pct, None);
    assert_eq!(rows[0].excess_pp, None);
    assert_eq!(rows[0].lift_ratio, None);
    assert_eq!(rows[0].n_baseline_meetings, 0);
}

fn host_fixture(
    czech_weights_berlin: &[f64],
) -> (ContributionData, BTreeMap<String, AttendanceMeeting>) {
    let mut parts = Vec::new();
    let mut meetings = Vec::new();
    let mut matched = BTreeMap::new();
    let mut doc = 0;
    for (index, czech_weight) in czech_weights_berlin.iter().enumerate() {
        let number = index + 1;
        let label = format!("SA3#{number}-Berlin");
        meetings.push(meta(
            &label,
            Some(&format!("2024-0{number}-01")),
            Some(u32::try_from(number).unwrap()),
        ));
        matched.insert(label.clone(), matched_entry("Berlin", 0));
        for (country, weight) in [("Czechia", *czech_weight), ("Sweden", 10.0 - *czech_weight)] {
            doc += 1;
            let company = format!("Co{country}");
            let key = company.to_lowercase();
            parts.push(named_part(
                doc,
                &label,
                &company,
                &key,
                Some(country),
                weight,
            ));
        }
    }
    let label = format!("SA3#{}-Prague", meetings.len() + 1);
    let number = u32::try_from(meetings.len() + 1).unwrap();
    meetings.push(meta(&label, Some("2024-12-01"), Some(number)));
    matched.insert(label.clone(), matched_entry("Prague", 0));
    for (country, weight) in [("Czechia", 5.0), ("Sweden", 5.0)] {
        doc += 1;
        let company = format!("Co{country}");
        let key = company.to_lowercase();
        parts.push(named_part(
            doc,
            &label,
            &company,
            &key,
            Some(country),
            weight,
        ));
    }
    (
        ContributionData {
            parts,
            meetings,
            ..ContributionData::default()
        },
        matched,
    )
}

#[test]
fn host_effect_nonhost_baseline() {
    let (data, matched) = host_fixture(&[1.0, 1.0, 1.0]);
    let rows: BTreeMap<String, HostEffectRow> = host_effect(&data, &matched)
        .into_iter()
        .map(|row| (row.meeting.clone(), row))
        .collect();
    let prague = &rows["SA3#4-Prague"];
    assert_eq!(prague.local_doc_share_pct, Some(50.0));
    assert_eq!(prague.baseline_nonhost_share_pct, Some(10.0));
    assert_eq!(prague.excess_pp, Some(40.0));
    assert_eq!(prague.lift_ratio, Some(5.0));
    assert_eq!(prague.n_baseline_meetings, 3);
    let berlin = &rows["SA3#1-Berlin"];
    assert_eq!(berlin.baseline_nonhost_share_pct, None);
    assert_eq!(berlin.n_baseline_meetings, 1);
}

#[test]
fn host_effect_baseline_is_era_matched() {
    let weights = [9.0, 9.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];
    let (data, matched) = host_fixture(&weights);
    let rows: BTreeMap<String, HostEffectRow> = host_effect(&data, &matched)
        .into_iter()
        .map(|row| (row.meeting.clone(), row))
        .collect();
    let prague = &rows["SA3#11-Prague"];
    assert_eq!(prague.baseline_nonhost_share_pct, Some(10.0));
    assert_eq!(prague.n_baseline_meetings, 8);
}

// --- display names / rework / lifecycle / cooperation gov ----------------

#[test]
fn display_names_prefer_exact_then_base() {
    let mut parts = Vec::new();
    for (index, (company, key)) in [
        ("HiSilicon", "hisilicon"),
        ("Huawei", "huawei"),
        ("Qualcomm Incorporated", "qualcomm"),
        ("Qualcomm", "qualcomm"),
        ("Acme Widgets Technologies", "acme widgets"),
    ]
    .into_iter()
    .enumerate()
    {
        parts.push(named_part(
            i64::try_from(index + 1).unwrap(),
            "SA3#1-X",
            company,
            key,
            Some("China"),
            1.0,
        ));
    }
    let names = company_display_names(&parts);
    assert_eq!(names["huawei"], "Huawei");
    assert_eq!(names["hisilicon"], "HiSilicon");
    assert_eq!(names["qualcomm"], "Qualcomm");
    assert_eq!(names["acme widgets"], "Acme Widgets Technologies");
}

#[test]
fn rework_table_ratio_and_threshold() {
    let mut acme_revised = part(2);
    acme_revised.company = "Acme".to_owned();
    acme_revised.company_key = "acme".to_owned();
    acme_revised.clean = false;
    let mut acme_clean = part(1);
    acme_clean.company = "Acme".to_owned();
    acme_clean.company_key = "acme".to_owned();
    let mut beta = part(3);
    beta.company = "Beta".to_owned();
    beta.company_key = "beta".to_owned();
    let parts = vec![acme_clean, acme_revised, beta];
    let rows = rework_table_with(&parts, Dimension::Company, 0.5, 25);
    let by_key: BTreeMap<String, ReworkRow> =
        rows.into_iter().map(|row| (row.key.clone(), row)).collect();
    assert_eq!(by_key["acme"].ratio, Some(1.0));
    assert_eq!(by_key["acme"].clean, 1.0);
    assert_eq!(by_key["acme"].revised, 1.0);
    assert_eq!(by_key["beta"].ratio, Some(0.0));
}

#[test]
fn lifecycle_series_threshold() {
    let m1 = MeetingMeta {
        label: "M1".to_owned(),
        date: Some("2026-01-01".to_owned()),
        number: Some(1),
        adhoc: false,
        file: "a.xlsx".to_owned(),
    };
    let m2 = MeetingMeta {
        label: "M2".to_owned(),
        date: Some("2026-02-01".to_owned()),
        number: Some(2),
        adhoc: false,
        file: "b.xlsx".to_owned(),
    };
    let mut parts = Vec::new();
    for _ in 0..5 {
        parts.push(named_part(1, "M1", "Acme", "acme", Some("China"), 1.0));
    }
    for _ in 0..5 {
        parts.push(named_part(9, "M2", "Beta", "beta", Some("China"), 1.0));
    }
    parts.push(named_part(20, "M1", "Tiny", "tiny", Some("China"), 1.0));
    let rows = lifecycle_series_with(&parts, &[m1, m2], 5.0);
    assert_eq!(rows[0].new_companies, 1);
    assert_eq!(rows[0].departing_companies, 1);
    assert_eq!(rows[0].active_companies, 1);
    assert_eq!(rows[0].within_span, 1);
    assert_eq!(rows[1].new_companies, 1);
    assert_eq!(rows[1].active_companies, 1);
    assert_eq!(rows[0].eligible_companies, 2);
}

#[test]
fn cooperation_pairs_group_gov() {
    let data = ContributionData {
        parts: vec![
            named_part(1, "SA3#1-X", "NCSC", "ncsc", Some("United Kingdom"), 1.0),
            named_part(1, "SA3#1-X", "BSI (DE)", "bsi", Some("Germany"), 1.0),
            named_part(2, "SA3#1-X", "US NSA", "us nsa", Some("United States"), 1.0),
            named_part(2, "SA3#1-X", "NIST", "nist", Some("United States"), 1.0),
            named_part(2, "SA3#1-X", "BSI (DE)", "bsi", Some("Germany"), 1.0),
        ],
        ..ContributionData::default()
    };
    let grouped = cooperation_pairs_with(&data, Dimension::Company, true);
    let keys: BTreeSet<String> = grouped
        .iter()
        .flat_map(|row| [row.a.clone(), row.b.clone()])
        .collect();
    assert_eq!(
        keys,
        ["bsi", "uk gov", "us gov"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
    let plain = cooperation_pairs(&data, Dimension::Company);
    let plain_keys: BTreeSet<String> = plain
        .iter()
        .flat_map(|row| [row.a.clone(), row.b.clone()])
        .collect();
    assert!(!plain_keys.contains("uk gov"));
    assert!(plain_keys.contains("ncsc"));
    assert_eq!(government_group_key("ncsc"), Some("uk gov"));
    assert_eq!(government_group_key("nist"), Some("us gov"));
    assert_eq!(government_group_label("NCSC"), Some("UK Gov"));
}

// --- negative host effect: SA3 -------------------------------------------

fn neg_host_fixture() -> (
    ContributionData,
    AttendanceTables,
    BTreeMap<String, AttendanceMeeting>,
) {
    let mut meetings = Vec::new();
    let mut matched = BTreeMap::new();
    let mut people: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let spec: Vec<(&str, BTreeMap<String, i64>)> = vec![
        ("Berlin", count_map(&[("China", 100), ("Germany", 900)])),
        ("Berlin", count_map(&[("China", 100), ("Germany", 900)])),
        ("Berlin", count_map(&[("China", 100), ("Germany", 900)])),
        (
            "Dallas",
            count_map(&[("United States", 800), ("China", 10), ("Germany", 190)]),
        ),
        (
            "Dallas",
            count_map(&[("United States", 800), ("China", 10), ("Germany", 190)]),
        ),
    ];
    for (index, (city, counts)) in spec.into_iter().enumerate() {
        let number = u32::try_from(index + 1).unwrap();
        let label = format!("SA3#{number}-{city}");
        meetings.push(meta(
            &label,
            Some(&format!("2024-0{number}-01")),
            Some(number),
        ));
        matched.insert(label.clone(), matched_entry(city, 0));
        people.insert(label, counts);
    }
    let label = "SA3#6-Online".to_owned();
    meetings.push(meta(label.as_str(), Some("2024-06-01"), Some(6)));
    matched.insert(label.clone(), matched_entry("Online", 1));
    people.insert(label, count_map(&[("Germany", 1000)]));
    let data = ContributionData {
        parts: Vec::new(),
        meetings,
        ..ContributionData::default()
    };
    let att = AttendanceTables {
        by_meeting_people_country: people,
        matched: matched.clone(),
        ..AttendanceTables::default()
    };
    (data, att, matched)
}

fn neg_rows(payload: &NegativeHostPayload) -> BTreeMap<(String, String), &NegativeHostRow> {
    payload
        .rows
        .iter()
        .map(|row| {
            (
                (row.host_country.clone(), row.delegate_country.clone()),
                row,
            )
        })
        .collect()
}

#[test]
fn negative_host_effect_sa3() {
    let (data, att, matched) = neg_host_fixture();
    let payload = negative_host_effect(&data, &att, &matched);
    let coverage = payload.coverage.as_ref().unwrap();
    assert_eq!(coverage.meetings_used, 5);
    assert_eq!(coverage.online, 1);
    assert_eq!(coverage.unmatched, Some(0));
    let rows = neg_rows(&payload);
    let us_china = rows[&("United States".to_owned(), "China".to_owned())];
    assert!(us_china.eligible);
    assert_eq!(us_china.actual_people, 20);
    assert_eq!(us_china.expected_people, Some(40.0));
    assert_eq!(us_china.presence_ratio, Some(0.5));
    assert_eq!(us_china.deficit_pp, Some(-5.0));
    assert_eq!(us_china.n_hosted_meetings, 2);
    assert_eq!(us_china.n_baseline_meetings, 3);
    let us_us = rows[&("United States".to_owned(), "United States".to_owned())];
    assert!(!us_us.eligible);
    assert!(us_us.mask_reason.contains("host_country"));
    assert!(!rows.contains_key(&("Germany".to_owned(), "China".to_owned())));
    assert!(payload.excluded_hosts.contains(&"Germany".to_owned()));
    assert!(!payload.hosts.contains(&"Germany".to_owned()));
}

// --- negative host effect: all groups ------------------------------------

fn insert_all_groups_orgs(conn: &Connection, entries: &[(&str, &str)]) -> BTreeMap<String, i64> {
    let mut ids = BTreeMap::new();
    for (index, (name, country)) in entries.iter().enumerate() {
        let id = i64::try_from(index + 1).unwrap();
        insert_org(conn, id, name);
        insert_ownership(conn, id, Some(country));
        ids.insert((*name).to_owned(), id);
    }
    ids
}

#[test]
fn negative_host_effect_all_groups_impl() {
    let (_dir, conn) = new_db();
    let orgs = insert_all_groups_orgs(
        &conn,
        &[
            ("ChinaCo", "China"),
            ("GermanyCo", "Germany"),
            ("USCo", "United States"),
        ],
    );
    let mut person: i64 = 0;
    let mut add_meeting =
        |mid: i64, city: &str, online: i64, counts: &[(&str, i64)], unconfirmed_china: i64| {
            insert_portal_meeting(
                &conn,
                mid,
                "SA3",
                Some(&format!("SA3#{mid}")),
                Some(&format!("SA3#{mid}")),
                Some(&format!("2024-0{mid}-01")),
                Some(city),
                Some(online),
                Some("OR"),
                None,
                0,
            );
            for (country, count) in counts {
                for _ in 0..*count {
                    person += 1;
                    insert_attendance(&conn, person, mid, orgs[*country], 2, 1);
                }
            }
            for _ in 0..unconfirmed_china {
                person += 1;
                insert_attendance(&conn, person, mid, orgs["ChinaCo"], 2, 0);
            }
        };
    for mid in 1..=3 {
        add_meeting(mid, "Berlin", 0, &[("ChinaCo", 100), ("GermanyCo", 900)], 0);
    }
    for mid in 4..=5 {
        add_meeting(
            mid,
            "Dallas",
            0,
            &[("USCo", 800), ("ChinaCo", 10), ("GermanyCo", 190)],
            500,
        );
    }
    add_meeting(6, "Berlin", 1, &[("GermanyCo", 50)], 0);
    add_meeting(7, "Atlantis", 0, &[("GermanyCo", 50)], 0);

    let payload = negative_host_effect_all_groups(&conn, None).unwrap();
    let coverage = payload.coverage.as_ref().unwrap();
    assert_eq!(coverage.meetings_used, 5);
    assert_eq!(coverage.online, 1);
    assert_eq!(coverage.unknown_location, 1);
    assert_eq!(coverage.no_f2f, 0);
    assert_eq!(coverage.unmatched, None);
    assert_eq!(payload.year, None);
    let rows = neg_rows(&payload);
    let us_china = rows[&("United States".to_owned(), "China".to_owned())];
    assert!(us_china.eligible);
    assert_eq!(us_china.actual_people, 20);
    assert_eq!(us_china.presence_ratio, Some(0.5));
}

#[test]
fn negative_host_effect_all_groups_by_year_impl() {
    let (_dir, conn) = new_db();
    let orgs = insert_all_groups_orgs(
        &conn,
        &[
            ("ChinaCo", "China"),
            ("GermanyCo", "Germany"),
            ("USCo", "United States"),
        ],
    );
    let mut person: i64 = 0;
    let mut add_meeting =
        |mid: i64, date: &str, city: &str, online: i64, counts: &[(&str, i64)]| {
            insert_portal_meeting(
                &conn,
                mid,
                "SA3",
                Some(&format!("SA3#{mid}")),
                Some(&format!("SA3#{mid}")),
                Some(date),
                Some(city),
                Some(online),
                Some("OR"),
                None,
                0,
            );
            for (country, count) in counts {
                for _ in 0..*count {
                    person += 1;
                    insert_attendance(&conn, person, mid, orgs[*country], 2, 1);
                }
            }
        };
    let berlin = [("ChinaCo", 100), ("GermanyCo", 900)];
    let dallas = [("USCo", 800), ("ChinaCo", 10), ("GermanyCo", 190)];
    for mid in 1..=3 {
        add_meeting(mid, &format!("2024-0{mid}-01"), "Berlin", 0, &berlin);
    }
    for mid in 4..=5 {
        add_meeting(mid, &format!("2024-0{mid}-01"), "Dallas", 0, &dallas);
    }
    add_meeting(6, "2024-06-01", "Atlantis", 0, &[("GermanyCo", 50)]);
    for mid in 7..=9 {
        add_meeting(mid, &format!("2025-0{}-01", mid - 6), "Berlin", 0, &berlin);
    }
    for mid in 10..=11 {
        add_meeting(mid, &format!("2025-0{}-01", mid - 6), "Dallas", 0, &dallas);
    }
    add_meeting(12, "2025-06-01", "Berlin", 1, &[("GermanyCo", 50)]);

    let overall = negative_host_effect_all_groups(&conn, None).unwrap();
    assert_eq!(overall.year, None);
    let coverage = overall.coverage.as_ref().unwrap();
    assert_eq!(
        (
            coverage.meetings_total,
            coverage.meetings_used,
            coverage.online,
            coverage.unknown_location,
            coverage.no_f2f
        ),
        (12, 10, 1, 1, 0)
    );
    let us_china = neg_rows(&overall)[&("United States".to_owned(), "China".to_owned())];
    assert!(us_china.eligible);
    assert_eq!(us_china.actual_people, 40);
    assert_eq!(us_china.presence_ratio, Some(0.5));

    let by_year = negative_host_effect_all_groups_by_year(&conn).unwrap();
    assert_eq!(
        by_year.keys().copied().collect::<Vec<_>>(),
        vec![2024, 2025]
    );
    for (year, excluded_online, excluded_unknown) in [(2024, 0, 1), (2025, 1, 0)] {
        let payload = &by_year[&year];
        assert_eq!(payload.year, Some(year));
        let coverage = payload.coverage.as_ref().unwrap();
        assert_eq!(coverage.meetings_total, 6);
        assert_eq!(coverage.meetings_used, 5);
        assert_eq!(coverage.online, excluded_online);
        assert_eq!(coverage.unknown_location, excluded_unknown);
        let row = neg_rows(payload)[&("United States".to_owned(), "China".to_owned())];
        assert!(row.eligible);
        assert_eq!(row.actual_people, 20);
        assert_eq!(row.expected_people, Some(40.0));
        assert_eq!(row.presence_ratio, Some(0.5));
    }

    let only_2025 = negative_host_effect_all_groups(&conn, Some(2025)).unwrap();
    assert_eq!(only_2025.year, Some(2025));
    assert_eq!(only_2025.coverage.as_ref().unwrap().meetings_used, 5);
    let (combined, combined_by_year) = negative_host_effect_all_groups_with_by_year(&conn).unwrap();
    assert_eq!(combined.coverage.as_ref().unwrap().meetings_used, 10);
    assert_eq!(
        combined_by_year.keys().copied().collect::<Vec<_>>(),
        vec![2024, 2025]
    );
}

#[test]
fn negative_host_effect_major_countries_only() {
    let fillers = [
        "France",
        "Japan",
        "Netherlands",
        "Australia",
        "Brazil",
        "Poland",
        "Norway",
        "Denmark",
    ];
    let mut meetings = Vec::new();
    for k in 0..3 {
        let mut people: Vec<(String, i64)> = vec![
            ("China".to_owned(), 100),
            ("Germany".to_owned(), 900),
            ("Malta".to_owned(), 2),
        ];
        for filler in fillers {
            people.push((filler.to_owned(), 50));
        }
        meetings.push(NegativeHostMeeting {
            label: format!("B{k}"),
            date: Some(format!("2024-0{}-01", k + 1)),
            host_country: "Germany".to_owned(),
            people,
            gov_people: Vec::new(),
        });
    }
    for k in 0..2 {
        let mut people: Vec<(String, i64)> = vec![
            ("United States".to_owned(), 800),
            ("China".to_owned(), 10),
            ("Germany".to_owned(), 190),
            ("Malta".to_owned(), 2),
        ];
        for filler in fillers {
            people.push((filler.to_owned(), 20));
        }
        meetings.push(NegativeHostMeeting {
            label: format!("D{k}"),
            date: Some(format!("2024-0{}-01", k + 4)),
            host_country: "United States".to_owned(),
            people,
            gov_people: Vec::new(),
        });
    }
    meetings.push(NegativeHostMeeting {
        label: "T0".to_owned(),
        date: Some("2024-06-01".to_owned()),
        host_country: "Canada".to_owned(),
        people: count_entries(&[("Canada", 990), ("China", 10)]),
        gov_people: Vec::new(),
    });
    let payload = negative_host_effect_rows(&meetings);
    assert!(!payload.delegate_countries.contains(&"Malta".to_owned()));
    assert!(payload.delegate_countries.contains(&"China".to_owned()));
    assert!(payload.delegate_countries.len() >= 10);
    assert!(!payload.hosts.contains(&"Canada".to_owned()));
    assert!(payload.excluded_hosts.contains(&"Canada".to_owned()));
    assert!(payload.rows.iter().all(|row| row.host_country != "Canada"));
    let row_delegates: BTreeSet<String> = payload
        .rows
        .iter()
        .map(|row| row.delegate_country.clone())
        .collect();
    let delegates: BTreeSet<String> = payload.delegate_countries.iter().cloned().collect();
    assert_eq!(row_delegates, delegates);
}

#[test]
fn negative_host_effect_keeps_ten_largest_delegate_countries() {
    let mut pairs: Vec<(String, i64)> = (1..=8).map(|index| (format!("Big{index}"), 100)).collect();
    for (name, count) in [
        ("Rank9", 10),
        ("Rank10", 5),
        ("Rank11", 5),
        ("Rank12", 5),
        ("Germany", 5),
    ] {
        pairs.push((name.to_owned(), count));
    }
    let meetings: Vec<NegativeHostMeeting> = (0..3)
        .map(|k| NegativeHostMeeting {
            label: format!("M{k}"),
            date: Some(format!("2024-0{}-01", k + 1)),
            host_country: "Germany".to_owned(),
            people: pairs.clone(),
            gov_people: Vec::new(),
        })
        .collect();
    let payload = negative_host_effect_rows(&meetings);
    let delegates = &payload.delegate_countries;
    assert!(delegates.contains(&"Rank9".to_owned()));
    assert!(delegates.contains(&"Rank10".to_owned()));
    assert!(!delegates.contains(&"Rank11".to_owned()));
    assert!(!delegates.contains(&"Rank12".to_owned()));
    assert_eq!(delegates.len(), 10);
}

#[test]
fn negative_host_effect_gov_columns() {
    let mut meetings = Vec::new();
    for k in 1..=3 {
        meetings.push(NegativeHostMeeting {
            label: format!("B{k}"),
            date: Some(format!("2024-0{k}-01")),
            host_country: "Germany".to_owned(),
            people: count_entries(&[("China", 100), ("Germany", 900)]),
            gov_people: count_entries(&[("US Gov", 10), ("UK Gov", 15)]),
        });
    }
    for k in 4..=5 {
        meetings.push(NegativeHostMeeting {
            label: format!("D{k}"),
            date: Some(format!("2024-0{k}-01")),
            host_country: "United States".to_owned(),
            people: count_entries(&[("United States", 800), ("China", 10), ("Germany", 190)]),
            gov_people: count_entries(&[("US Gov", 1), ("UK Gov", 3)]),
        });
    }
    let payload = negative_host_effect_rows(&meetings);
    assert_eq!(
        payload.delegate_countries[payload.delegate_countries.len() - 2..],
        ["US Gov".to_owned(), "UK Gov".to_owned()]
    );
    assert_eq!(payload.gov_delegates, vec!["US Gov", "UK Gov"]);
    let rows = neg_rows(&payload);
    let us_germany = &rows[&("United States".to_owned(), "China".to_owned())];
    assert_eq!(us_germany.expected_people, Some(40.0));
    let uk = rows[&("United States".to_owned(), "UK Gov".to_owned())];
    assert_eq!(uk.delegate_kind, "gov");
    assert!(uk.eligible);
    assert_eq!(uk.expected_people, Some(6.0));
    assert_eq!(uk.actual_people, 6);
    assert_eq!(uk.presence_ratio, Some(1.0));
    let us_gov = rows[&("United States".to_owned(), "US Gov".to_owned())];
    assert!(!us_gov.eligible);
    assert!(us_gov.mask_reason.contains("host_country"));

    let options = NegativeHostOptions {
        min_expected_gov: 7.0,
        ..NegativeHostOptions::default()
    };
    let tighter = negative_host_effect_rows_with(&meetings, &options);
    let tighter_rows = neg_rows(&tighter);
    let tighter_uk = tighter_rows[&("United States".to_owned(), "UK Gov".to_owned())];
    assert!(!tighter_uk.eligible);
    assert!(tighter_uk.mask_reason.contains("small_expected"));
    assert_eq!(
        tighter_rows[&("United States".to_owned(), "China".to_owned())].presence_ratio,
        Some(0.5)
    );

    let plain: Vec<NegativeHostMeeting> = meetings
        .iter()
        .cloned()
        .map(|mut meeting| {
            meeting.gov_people = Vec::new();
            meeting
        })
        .collect();
    let plain_payload = negative_host_effect_rows(&plain);
    let plain_rows = neg_rows(&plain_payload);
    let key = ("United States".to_owned(), "China".to_owned());
    assert_eq!(plain_rows[&key], rows[&key]);
}

#[test]
fn negative_host_effect_all_groups_gov_columns() {
    let (_dir, conn) = new_db();
    let orgs = insert_all_groups_orgs(
        &conn,
        &[
            ("ChinaCo", "China"),
            ("GermanyCo", "Germany"),
            ("USCo", "United States"),
            ("NCSC", "United Kingdom"),
            ("NIST", "United States"),
        ],
    );
    let mut person: i64 = 0;
    let mut add_meeting = |mid: i64, city: &str, counts: &[(&str, i64)]| {
        insert_portal_meeting(
            &conn,
            mid,
            "SA3",
            Some(&format!("SA3#{mid}")),
            Some(&format!("SA3#{mid}")),
            Some(&format!("2024-0{mid}-01")),
            Some(city),
            Some(0),
            Some("OR"),
            None,
            0,
        );
        for (org_name, count) in counts {
            for _ in 0..*count {
                person += 1;
                insert_attendance(&conn, person, mid, orgs[*org_name], 2, 1);
            }
        }
    };
    for mid in 1..=3 {
        add_meeting(
            mid,
            "Berlin",
            &[
                ("ChinaCo", 100),
                ("GermanyCo", 900),
                ("NCSC", 15),
                ("NIST", 5),
            ],
        );
    }
    for mid in 4..=5 {
        add_meeting(
            mid,
            "Dallas",
            &[
                ("USCo", 800),
                ("ChinaCo", 10),
                ("GermanyCo", 190),
                ("NCSC", 3),
                ("NIST", 1),
            ],
        );
    }

    let matched = BTreeMap::from([(
        "SA3#1-Berlin".to_owned(),
        AttendanceMeeting {
            meeting_id: 1,
            ..AttendanceMeeting::default()
        },
    )]);
    let att = attendance_tables(&conn, &matched, Presence::ConfirmedF2f).unwrap();
    assert_eq!(att.by_meeting_gov_people["SA3#1-Berlin"]["UK Gov"], 15);
    assert_eq!(att.by_meeting_gov_people["SA3#1-Berlin"]["US Gov"], 5);

    let payload = negative_host_effect_all_groups(&conn, None).unwrap();
    assert_eq!(payload.gov_delegates, vec!["US Gov", "UK Gov"]);
    let rows = neg_rows(&payload);
    let uk = rows[&("United States".to_owned(), "UK Gov".to_owned())];
    assert!(uk.eligible);
    assert_eq!(uk.expected_people, Some(6.0));
    assert_eq!(uk.presence_ratio, Some(1.0));
    let us_gov = rows[&("United States".to_owned(), "US Gov".to_owned())];
    assert!(!us_gov.eligible);
    assert!(us_gov.mask_reason.contains("host_country"));
}

#[test]
fn all_groups_coverage_counts_no_f2f() {
    let (_dir, conn) = new_db();
    insert_portal_meeting(
        &conn,
        1,
        "SA3",
        Some("SA3#1"),
        Some("SA3#1"),
        Some("2024-01-01"),
        Some("Berlin"),
        Some(0),
        Some("OR"),
        None,
        0,
    );
    insert_portal_meeting(
        &conn,
        2,
        "RAN2",
        Some("RAN2#1"),
        Some("RAN2#1"),
        Some("2024-02-01"),
        Some("Prague"),
        Some(0),
        Some("OR"),
        None,
        0,
    );
    let scan = all_groups_meetings(&conn).unwrap();
    assert_eq!(scan.coverage.meetings_total, 2);
    assert_eq!(scan.coverage.no_f2f, 2);
    assert!(scan.meetings.is_empty());
    let payload = negative_host_effect_all_groups(&conn, None).unwrap();
    let coverage = payload.coverage.as_ref().unwrap();
    assert_eq!(coverage.meetings_total, 2);
    assert_eq!(coverage.no_f2f, 2);
    assert_eq!(coverage.meetings_used, 0);
}

// --- load_contributions / outcome / clean / spec normalization -----------

#[test]
fn outcome_classification() {
    assert_eq!(outcome("Revised - approved"), "revised");
    assert_eq!(outcome("Approved"), "positive");
    assert_eq!(outcome("Agreed"), "positive");
    assert_eq!(outcome("Merged"), "positive");
    assert_eq!(outcome("Endorsed"), "positive");
    assert_eq!(outcome("Withdrawn"), "negative");
    assert_eq!(outcome("Not Pursued"), "negative");
    assert_eq!(outcome("Pending"), "pending");
    assert_eq!(outcome(""), "pending");
}

#[test]
fn norm_spec_and_adhoc_and_text() {
    assert_eq!(norm_spec("33.501"), "33.501");
    assert_eq!(norm_spec(" 33.50 "), "33.500");
    assert_eq!(norm_spec("33.5010"), "33.5010");
    assert_eq!(norm_spec(""), "");
    assert!(is_adhoc_file("TDoc_List_Meeting_SA3#129-AdHoc.xlsx"));
    assert!(is_adhoc_file("SA3#129 ad hoc.xlsx"));
    assert!(!is_adhoc_file("SA3#129.xlsx"));
    assert_eq!(text_cell(None), "");
    assert_eq!(text_cell(Some("42")), "42");
}

#[test]
fn load_contributions_explodes_sources_and_normalizes() {
    let headers = [
        "Source",
        "Spec",
        "Type",
        "TDoc Status",
        "Related WIs",
        "Agenda item description",
        "Contact",
        "Title",
        "Contact ID",
    ];
    let workbook = TdocWorkbook::from_rows(
        headers,
        vec![
            vec![
                "Huawei, MCC",
                "33.501",
                "pCR",
                "Revised (approved)",
                "SCAS-1, nan, , WI-2",
                "agenda",
                "Alice",
                "title",
                "42",
            ],
            vec![
                "Nokia, Ericsson",
                "33.50",
                "CR",
                "Approved",
                "WI-1",
                "agenda",
                "Bob",
                "title",
                "",
            ],
            vec![
                "SA WG3 Chair",
                "33.102",
                "CR",
                "Withdrawn",
                "WI-3",
                "agenda",
                "Carol",
                "title",
                "",
            ],
            vec![
                "Zzz Unknown",
                "33.128",
                "discussion",
                "Not pursued",
                "",
                "agenda",
                "Dave",
                "title",
                "",
            ],
        ],
    )
    .unwrap();
    let entry = MeetingEntry::new(
        "TDoc_List_Meeting_SA3#129.xlsx",
        "SA3#129-Test",
        Some("2026-09-23".to_owned()),
    );
    let data =
        load_contributions_from_workbooks(std::slice::from_ref(&entry), &[workbook]).unwrap();

    assert_eq!(data.meetings.len(), 1);
    let meeting = &data.meetings[0];
    assert_eq!(meeting.label, "SA3#129-Test");
    assert_eq!(meeting.date.as_deref(), Some("2026-09-23"));
    assert_eq!(meeting.number, Some(129));
    assert!(!meeting.adhoc);
    assert_eq!(meeting.file, "TDoc_List_Meeting_SA3#129.xlsx");

    assert_eq!(data.docs_total, 4);
    assert_eq!(data.docs_clean, 3);
    assert_eq!(data.parts_institution, 2);
    assert_eq!(data.parts_unresolved_country, 1);
    assert_eq!(data.parts.len(), 4);

    let huawei = &data.parts[0];
    assert_eq!(huawei.doc_id, 1);
    assert_eq!(huawei.company, "Huawei");
    assert_eq!(huawei.country.as_deref(), Some("China"));
    assert_eq!(huawei.weight, 1.0); // MCC excluded from denominator
    assert!(!huawei.clean);
    assert_eq!(huawei.outcome, "revised");
    assert_eq!(huawei.status, "Revised (approved)");
    assert_eq!(huawei.spec, "33.501");
    assert_eq!(huawei.wis, vec!["SCAS-1".to_owned(), "WI-2".to_owned()]);
    assert!(huawei.scas);
    assert_eq!(huawei.contact, "Alice");
    assert_eq!(huawei.contact_id, Some(42));
    assert_eq!(huawei.r#type, "pCR");

    let nokia = &data.parts[1];
    let ericsson = &data.parts[2];
    assert_eq!(nokia.doc_id, 2);
    assert_eq!(ericsson.doc_id, 2);
    assert_eq!(nokia.weight, 0.5);
    assert_eq!(ericsson.weight, 0.5);
    assert_eq!(nokia.country.as_deref(), Some("Finland"));
    assert_eq!(ericsson.country.as_deref(), Some("Sweden"));
    assert!(nokia.clean);
    assert_eq!(nokia.outcome, "positive");
    assert_eq!(nokia.spec, "33.500");
    assert_eq!(nokia.wis, vec!["WI-1".to_owned()]);
    assert!(!nokia.scas);
    assert_eq!(nokia.contact_id, None);

    let unknown = &data.parts[3];
    assert_eq!(unknown.doc_id, 4);
    assert_eq!(unknown.company, "Zzz Unknown");
    assert_eq!(unknown.country, None);
    assert_eq!(unknown.weight, 1.0);
    assert!(unknown.clean);
    assert_eq!(unknown.outcome, "negative");
    assert_eq!(unknown.spec, "33.128");
    assert!(unknown.wis.is_empty());

    let mismatch =
        load_contributions_from_workbooks(std::slice::from_ref(&entry), &[]).unwrap_err();
    assert!(matches!(
        mismatch,
        ContributionsError::MeetingCountMismatch {
            entries: 1,
            workbooks: 0
        }
    ));
}

// --- attendance matching and tables --------------------------------------

#[test]
fn match_attendance_meetings_rules() {
    let (_dir, conn) = new_db();
    insert_portal_meeting(
        &conn,
        1,
        "SA3",
        Some("SA3#129 original"),
        Some("SA3#129"),
        Some("2026-09-20T09:00:00"),
        Some("Prague"),
        Some(0),
        Some("OR"),
        Some(10),
        0,
    );
    insert_portal_meeting(
        &conn,
        2,
        "SA3",
        Some("SA3#129 adhoc"),
        Some("SA3#129 AH"),
        Some("2026-09-23"),
        Some("Prague"),
        Some(0),
        Some("AH"),
        Some(2),
        0,
    );
    insert_portal_meeting(
        &conn,
        3,
        "SA3",
        Some("SA3#129 other OR"),
        Some("SA3#129"),
        Some("2026-09-19"),
        Some("Prague"),
        Some(0),
        Some("OR"),
        Some(100),
        0,
    );
    insert_portal_meeting(
        &conn,
        4,
        "SA3",
        Some("SA3#130 cancelled"),
        Some("SA3#130"),
        Some("2026-01-01"),
        Some("Berlin"),
        Some(0),
        Some("OR"),
        Some(5),
        1,
    );
    insert_portal_meeting(
        &conn,
        5,
        "RAN2",
        Some("SA3#130 other group"),
        Some("SA3#130"),
        Some("2026-01-01"),
        Some("Berlin"),
        Some(0),
        Some("OR"),
        Some(5),
        0,
    );
    insert_portal_meeting(
        &conn,
        6,
        "SA3",
        None,
        Some("SA3#131 short"),
        Some("2024-05-01"),
        Some("Dallas"),
        Some(0),
        Some("OR"),
        Some(7),
        0,
    );
    insert_portal_meeting(
        &conn,
        7,
        "SA3",
        Some("SA3#132 low docs"),
        None,
        Some("2024-01-01"),
        Some("Berlin"),
        Some(0),
        Some("OR"),
        Some(5),
        0,
    );
    insert_portal_meeting(
        &conn,
        8,
        "SA3",
        Some("SA3#132 high docs"),
        None,
        Some("2024-01-01"),
        Some("Berlin"),
        Some(0),
        Some("OR"),
        Some(9),
        0,
    );

    let meetings = vec![
        meta("SA3#129-Main", Some("2026-09-20"), Some(129)),
        MeetingMeta {
            label: "SA3#129-Adhoc".to_owned(),
            date: Some("2026-09-23".to_owned()),
            number: Some(129),
            adhoc: true,
            file: "adhoc.xlsx".to_owned(),
        },
        meta("SA3#130-Missing", None, Some(130)),
        meta("SA3#131-Short", Some("2024-05-01"), Some(131)),
        meta("SA3#132-Docs", Some("2024-01-01"), Some(132)),
        meta("SA3#NoNumber", None, None),
    ];
    let matched = match_attendance_meetings(&conn, &meetings).unwrap();
    assert_eq!(
        matched.keys().cloned().collect::<Vec<_>>(),
        vec![
            "SA3#129-Adhoc",
            "SA3#129-Main",
            "SA3#131-Short",
            "SA3#132-Docs"
        ]
    );
    // Main prefers OR candidates; closest to 2026-09-20 is meeting 1.
    assert_eq!(matched["SA3#129-Main"].meeting_id, 1);
    // Ad-hoc prefers AH even if OR is closer.
    assert_eq!(matched["SA3#129-Adhoc"].meeting_id, 2);
    // Falls back to short_title for extraction.
    assert_eq!(matched["SA3#131-Short"].meeting_id, 6);
    // Same date -> most documents wins.
    assert_eq!(matched["SA3#132-Docs"].meeting_id, 8);
    assert_eq!(matched["SA3#132-Docs"].doc_count, Some(9));
}

#[test]
fn attendance_tables_countries_companies_gov_and_presence() {
    let (_dir, conn) = new_db();
    insert_portal_meeting(
        &conn,
        1,
        "SA3",
        Some("SA3#129"),
        Some("SA3#129"),
        Some("2026-09-20"),
        Some("Prague"),
        Some(0),
        Some("OR"),
        Some(10),
        0,
    );
    insert_org(&conn, 1, "Huawei");
    insert_org(&conn, 2, "Ericsson");
    insert_org(&conn, 3, "NCSC");
    insert_org(&conn, 4, "NIST");
    insert_ownership(&conn, 1, Some("China"));
    insert_ownership(&conn, 2, Some("Sweden"));
    insert_ownership(&conn, 3, Some("United Kingdom"));
    insert_ownership(&conn, 4, Some("United States"));
    // Older/other ownership version must not be used.
    conn.execute(
        "INSERT INTO org_ownership(org_id, version, owner_country, method, confidence, decided_at) \
         VALUES (1, 0, 'Other', 'test', 1.0, '2023-01-01')",
        [],
    )
    .unwrap();

    // F2F confirmed: 1,2 Huawei; 8 Ericsson; 4,5 NCSC; 9 NIST.
    insert_attendance(&conn, 1, 1, 1, 2, 1);
    insert_attendance(&conn, 2, 1, 1, 2, 1);
    // Person 3 Ericsson: online confirmed -> only registered/online/confirmed.
    insert_attendance(&conn, 3, 1, 2, 1, 1);
    insert_attendance(&conn, 4, 1, 3, 2, 1);
    insert_attendance(&conn, 5, 1, 3, 2, 1);
    // Person 6 NIST unconfirmed F2F: registered only.
    insert_attendance(&conn, 6, 1, 4, 2, 0);
    insert_attendance(&conn, 8, 1, 2, 2, 1);
    insert_attendance(&conn, 9, 1, 4, 2, 1);
    // Person 10 Huawei unconfirmed F2F: registered only.
    insert_attendance(&conn, 10, 1, 1, 2, 0);

    let matched = BTreeMap::from([(
        "SA3#1-Prague".to_owned(),
        AttendanceMeeting {
            meeting_id: 1,
            location: Some("Prague".to_owned()),
            online: Some(0),
            r#type: Some("OR".to_owned()),
            ..AttendanceMeeting::default()
        },
    )]);
    let f2f = attendance_tables(&conn, &matched, Presence::ConfirmedF2f).unwrap();
    assert_eq!(f2f.by_meeting_country["SA3#1-Prague"]["China"], 2);
    assert_eq!(f2f.by_meeting_country["SA3#1-Prague"]["Sweden"], 1);
    assert_eq!(f2f.by_meeting_people_country["SA3#1-Prague"]["China"], 2);
    assert_eq!(f2f.by_meeting_people_country["SA3#1-Prague"]["Sweden"], 1);
    assert_eq!(f2f.by_meeting_company["SA3#1-Prague"]["huawei"], 2);
    assert_eq!(f2f.by_meeting_company["SA3#1-Prague"]["ericsson"], 1);
    assert_eq!(f2f.by_meeting_company_people["SA3#1-Prague"]["ncsc"], 2);
    assert_eq!(f2f.company_country["huawei"], "China");
    assert_eq!(f2f.company_country["ericsson"], "Sweden");
    assert_eq!(f2f.company_country["ncsc"], "United Kingdom");
    assert_eq!(f2f.company_country["nist"], "United States");
    assert_eq!(f2f.by_meeting_gov_people["SA3#1-Prague"]["UK Gov"], 2);
    assert_eq!(f2f.by_meeting_gov_people["SA3#1-Prague"]["US Gov"], 1);
    assert_eq!(f2f.matched, matched);

    let registered = attendance_tables(&conn, &matched, Presence::Registered).unwrap();
    assert_eq!(registered.by_meeting_country["SA3#1-Prague"]["China"], 3);
    assert_eq!(registered.by_meeting_country["SA3#1-Prague"]["Sweden"], 2);
    let confirmed = attendance_tables(&conn, &matched, Presence::Confirmed).unwrap();
    assert_eq!(confirmed.by_meeting_country["SA3#1-Prague"]["Sweden"], 2);
    assert_eq!(confirmed.by_meeting_country["SA3#1-Prague"]["China"], 2);
}

// --- file-based load_contributions (registry + workbook) -----------------

mod xlsx {
    use std::fs;
    use std::io::{Cursor, Write};
    use std::path::Path;

    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, DateTime, ZipWriter};

    fn xml_escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    fn text_cell(reference: &str, text: &str) -> String {
        format!(
            r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
            xml_escape(text)
        )
    }

    fn column_letter(index: usize) -> String {
        let mut number = index + 1;
        let mut letters = String::new();
        while number > 0 {
            let remainder = (number - 1) % 26;
            letters.insert(0, (b'A' + remainder as u8) as char);
            number = (number - 1) / 26;
        }
        letters
    }

    fn sheet_row(row: usize, cells: &[&str]) -> String {
        let mut xml = format!(r#"<row r="{row}">"#);
        for (column, text) in cells.iter().enumerate() {
            xml.push_str(&text_cell(
                &format!("{}{}", column_letter(column), row),
                text,
            ));
        }
        xml.push_str("</row>");
        xml
    }

    pub fn write_sheet_xlsx(path: &Path, rows: &[&[&str]]) {
        let sheet_name = "TDoc";
        let mut data = String::new();
        for (index, row) in rows.iter().enumerate() {
            data.push_str(&sheet_row(index + 1, row));
        }
        let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>
"#;
        let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;
        let workbook = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="{sheet_name}" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>
"#
        );
        let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
        let styles = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
  </cellXfs>
</styleSheet>
"#;
        let sheet = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{data}</sheetData>
</worksheet>
"#
        );
        let entries: Vec<(&str, Vec<u8>)> = vec![
            ("[Content_Types].xml", content_types.as_bytes().to_vec()),
            ("_rels/.rels", package_rels.as_bytes().to_vec()),
            ("xl/workbook.xml", workbook.into_bytes()),
            (
                "xl/_rels/workbook.xml.rels",
                workbook_rels.as_bytes().to_vec(),
            ),
            ("xl/styles.xml", styles.as_bytes().to_vec()),
            ("xl/worksheets/sheet1.xml", sheet.into_bytes()),
        ];
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .last_modified_time(DateTime::default());
            writer.start_file(name, options).unwrap();
            writer.write_all(&bytes).unwrap();
        }
        fs::write(path, writer.finish().unwrap().into_inner()).unwrap();
    }
}

#[test]
fn load_contributions_from_registry_and_xlsx() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path();
    std::fs::write(
        data_dir.join("meetings.toml"),
        "meetings = [\n  { file = \"TDoc_List_Meeting_SA3#129.xlsx\", label = \"SA3#129-Prague\", date = \"2026-09-23\" },\n]\n",
    )
    .unwrap();
    xlsx::write_sheet_xlsx(
        &data_dir.join("TDoc_List_Meeting_SA3#129.xlsx"),
        &[
            &[
                "Source",
                "Spec",
                "Type",
                "TDoc Status",
                "Related WIs",
                "Agenda item description",
                "Contact",
                "Title",
            ],
            &[
                "Ericsson", "33.501", "CR", "Approved", "SCAS-2", "agenda", "Alice", "title",
            ],
        ],
    );
    let data = load_contributions(data_dir, None).unwrap();
    assert_eq!(data.docs_total, 1);
    assert_eq!(data.docs_clean, 1);
    assert_eq!(data.parts.len(), 1);
    let part = &data.parts[0];
    assert_eq!(part.meeting, "SA3#129-Prague");
    assert_eq!(part.company, "Ericsson");
    assert_eq!(part.country.as_deref(), Some("Sweden"));
    assert_eq!(part.weight, 1.0);
    assert_eq!(part.spec, "33.501");
    assert!(part.scas);
}
