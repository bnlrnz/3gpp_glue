//! Stats recipe-to-run executor tests (P4-16b): synthetic SA3 workbooks,
//! synthetic portal facts DB and synthetic contribution inputs; run manifests,
//! artifacts, sidecars, determinism/reuse, validation and failure cleanup.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_stats::analytics::{
    all_groups_payload, country_shares, group_bridges, org_lift, AllGroupsCoverage,
    AttendanceMeeting, AttendanceTables, Basis, ContributionData, ContributionPart, CrossGroupRow,
    MeetingMeta, NegativeHostMeeting, NegativeHostOptions, NegativeHostPayload, Presence,
};
use glue_stats::render::{
    chart_description, contribution_chart_description, DEFAULT_ANIMATED_PIE_FILE,
    DEFAULT_COMPANY_COOPERATION_FILE, DEFAULT_COMPANY_CROSS_GROUP_FILE,
    DEFAULT_COMPANY_OUTCOMES_FILE, DEFAULT_COMPANY_SPEC_HEATMAP_FILE,
    DEFAULT_COMPANY_WI_HEATMAP_FILE, DEFAULT_CONTRIBUTION_CONCENTRATION_FILE,
    DEFAULT_COUNTRY_CONTRIBUTIONS_FILE, DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE,
    DEFAULT_COUNTRY_COOPERATION_FILE, DEFAULT_COUNTRY_LEVERAGE_FILE,
    DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE, DEFAULT_COUNTRY_OUTCOMES_FILE, DEFAULT_COUNTRY_PIE_FILE,
    DEFAULT_COUNTRY_SPEC_HEATMAP_FILE, DEFAULT_COUNTRY_TIMELINE_FILE,
    DEFAULT_COUNTRY_WI_HEATMAP_FILE, DEFAULT_GROUP_BRIDGES_FILE, DEFAULT_HOST_EFFECT_FILE,
    DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE, DEFAULT_NEGATIVE_HOST_EFFECT_FILE,
    DEFAULT_ORG_LIFT_FILE, DEFAULT_PRESENCE_EFFECT_FILE, DEFAULT_REWORK_RATE_FILE,
    DEFAULT_ROLES_PIE_FILE,
};
use glue_stats::sa3::{
    description_for, MeetingEntry, TdocWorkbook, REQUIRED_COLUMNS, STATIC_CHART_KEYS,
};
use glue_stats::schema::ensure_stats_schema;
use glue_stats::{
    execute_recipe, execute_run_spec, AnimatedPieParams, AnimationScaleOption, AnimationVariant,
    ArtifactKind, AttendanceRunParams, ContributionChartKey, ContributionChartRecipe,
    ContributionsAllParams, CountriesParams, CountryContributionsParams, CountryLeverageParams,
    CountryPieParams, CountryTimelineParams, GrainOption, GroupBridgesParams, LegacyImportParams,
    NegativeHostEffectParams, OrgLiftParams, PlotVariant, PresenceOption, Recipe, RecipeError,
    RecipeExecutionContext, RecipeInputs, RolesPieParams, RunOrigin, RunSpec, RunStatus, RunStore,
    Sa3AllParams, Sa3AnimateParams, Sa3PlotParams, Sa3SingleParams, LEGACY_IMPORT_RECIPE,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn open_store(dir: &Path) -> RunStore {
    RunStore::open(dir.join("artifacts"), dir.join("operations.db")).expect("open run store")
}

fn context(created_at: &str, temp_root: Option<&Path>) -> RecipeExecutionContext {
    let mut context = RecipeExecutionContext::new(ts(created_at));
    if let Some(root) = temp_root {
        context = context.with_temp_root(root);
    }
    context
}

// --- SA3 workbook fixture ---------------------------------------------------

const M1_ROWS: [[&str; 8]; 5] = [
    [
        "BSI (DE)",
        "33.501",
        "CR",
        "approved",
        "SCAS_5G",
        "A",
        "Ben Lorenz",
        "Title 501",
    ],
    [
        "BSI (DE), Vivo",
        "33.501",
        "CR",
        "revised",
        "SCAS_5G",
        "A",
        "Joerg Andreas",
        "Title 501",
    ],
    [
        "BSI (DE), Nokia",
        "33.226",
        "CR",
        "agreed",
        "FS_SEC",
        "B",
        "Ben Lorenz",
        "Coop Nokia",
    ],
    [
        "Huawei",
        "33.501",
        "CR",
        "approved",
        "SCAS_5G",
        "A",
        "Other",
        "Huawei doc",
    ],
    [
        "BSI (DE), Nokia Shanghai Bell",
        "33.501",
        "CR",
        "merged",
        "SCAS_5G_Maint",
        "C",
        "Michael Doubrava",
        "Coop NSB",
    ],
];

const M2_ROWS: [[&str; 8]; 4] = [
    [
        "BSI (DE)",
        "33.501",
        "CR",
        "approved",
        "SCAS_5G",
        "A",
        "Ben Lorenz",
        "Title 501",
    ],
    [
        "BSI (DE), vivo",
        "33.117",
        "CR",
        "agreed",
        "FS_SEC",
        "B",
        "Ben Lorenz",
        "Title 117",
    ],
    [
        "Huawei",
        "33.117",
        "CR",
        "approved",
        "SCAS_5G_Maint",
        "A",
        "Other",
        "Huawei doc",
    ],
    [
        "Nokia",
        "33.501",
        "CR",
        "approved",
        "SCAS_5G",
        "C",
        "Other",
        "Nokia doc",
    ],
];

const M3_ROWS: [[&str; 8]; 4] = [
    [
        "BSI (DE)",
        "33.501",
        "CR",
        "approved",
        "SCAS_5G",
        "A",
        "Ben Lorenz",
        "Title 501",
    ],
    [
        "BSI (DE)",
        "33.226",
        "CR",
        "revised",
        "SCAS_5G",
        "A",
        "Lisanne Gebhardt",
        "Title 226",
    ],
    [
        "BSI (DE), Vivo",
        "33.226",
        "CR",
        "agreed",
        "FS_SEC",
        "B",
        "Joerg Andreas",
        "Title 226",
    ],
    [
        "Huawei",
        "33.501",
        "CR",
        "merged",
        "SCAS_5G",
        "B",
        "Other",
        "Huawei doc",
    ],
];

fn sa3_entries() -> Vec<MeetingEntry> {
    vec![
        MeetingEntry::new(
            "TDoc_List_Meeting_SA3#109.xlsx",
            "SA3#109-Toulouse",
            Some("2022-11-14".to_owned()),
        ),
        MeetingEntry::new(
            "TDoc_List_Meeting_SA3#110.xlsx",
            "SA3#110-Athens",
            Some("2023-02-20".to_owned()),
        ),
        MeetingEntry::new("TDoc_List_Meeting_SA3#111.xlsx", "SA3#111-Berlin", None),
    ]
}

fn tdoc_workbook(rows: &[[&str; 8]]) -> TdocWorkbook {
    TdocWorkbook::from_rows(REQUIRED_COLUMNS.iter().copied(), rows.iter().copied())
        .expect("synthetic TDoc workbook")
}

fn sa3_workbooks() -> Vec<TdocWorkbook> {
    vec![
        tdoc_workbook(&M1_ROWS),
        tdoc_workbook(&M2_ROWS),
        tdoc_workbook(&M3_ROWS),
    ]
}

// --- synthetic portal facts DB ---------------------------------------------

fn new_db() -> (tempfile::TempDir, Connection) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("facts.sqlite");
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

fn insert_person(conn: &Connection, person_id: i64, display: &str) {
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

fn seed_db(conn: &Connection) {
    insert_meeting(conn, 1, "SA3", "2024-01-15", 0, 1.0);
    insert_meeting(conn, 2, "SA3", "2024-04-10", 0, 0.5);
    insert_meeting(conn, 3, "RAN2", "2024-05-20", 1, 1.0);
    insert_meeting(conn, 4, "RAN2", "2024-10-01", 0, 1.0);
    insert_meeting(conn, 5, "CT4", "2025-02-01", 0, 1.0);

    for (person_id, display) in [
        (1, "Person One"),
        (2, "Person Two"),
        (3, "Person Three"),
        (4, "Person Four"),
        (5, "Person Five"),
        (6, "Person Six"),
        (7, "Person Seven"),
    ] {
        insert_person(conn, person_id, display);
    }

    insert_org(conn, 1, "Alpha");
    insert_org(conn, 2, "Beta");
    insert_org(conn, 3, "Gamma");
    insert_org(conn, 4, "Delta");
    insert_ownership(conn, 1, 1, Some("SWEDEN"), Some("SWEDEN"));
    insert_ownership(conn, 2, 1, Some("GERMANY"), Some("FRANCE"));
    insert_ownership(conn, 3, 1, None, Some("TAIWAN"));
    insert_ownership(conn, 4, 1, Some("FRANCE"), Some("SWEDEN"));
    insert_ownership(conn, 1, 2, Some("NORWAY"), Some("SWEDEN"));
    insert_ownership(conn, 2, 2, Some("GERMANY"), Some("FRANCE"));
    insert_ownership(conn, 3, 2, None, Some("TAIWAN"));
    insert_ownership(conn, 4, 2, Some("FRANCE"), Some("SWEDEN"));

    let rows = [
        (
            1,
            1,
            1,
            1,
            "chair",
            Some(2),
            1,
            Some("SWEDEN"),
            Some("SWEDEN"),
        ),
        (
            2,
            2,
            1,
            2,
            "delegate",
            Some(2),
            1,
            Some("FRANCE"),
            Some("GERMANY"),
        ),
        (3, 3, 1, 3, "delegate", Some(2), 1, Some("TAIWAN"), None),
        (
            4,
            4,
            1,
            4,
            "vice_chair",
            Some(2),
            1,
            Some("TAIWAN"),
            Some("FRANCE"),
        ),
        (
            5,
            1,
            2,
            1,
            "delegate",
            Some(1),
            1,
            Some("TAIWAN"),
            Some("SWEDEN"),
        ),
        (
            6,
            2,
            2,
            2,
            "chair",
            Some(2),
            0,
            Some("FRANCE"),
            Some("GERMANY"),
        ),
        (
            7,
            4,
            2,
            4,
            "vice_chair",
            Some(2),
            1,
            Some("SWEDEN"),
            Some("FRANCE"),
        ),
        (
            8,
            5,
            2,
            1,
            "delegate",
            Some(2),
            1,
            Some("SWEDEN"),
            Some("SWEDEN"),
        ),
        (
            9,
            1,
            3,
            1,
            "delegate",
            Some(2),
            1,
            Some("SWEDEN"),
            Some("SWEDEN"),
        ),
        (
            10,
            1,
            4,
            1,
            "chair",
            Some(2),
            1,
            Some("SWEDEN"),
            Some("SWEDEN"),
        ),
        (11, 3, 4, 3, "delegate", Some(2), 1, Some("TAIWAN"), None),
        (
            12,
            6,
            4,
            2,
            "delegate",
            Some(2),
            1,
            Some("SWEDEN"),
            Some("GERMANY"),
        ),
        (
            13,
            1,
            5,
            1,
            "delegate",
            Some(2),
            1,
            Some("SWEDEN"),
            Some("SWEDEN"),
        ),
        (
            14,
            7,
            5,
            4,
            "delegate",
            Some(2),
            1,
            Some("FRANCE"),
            Some("FRANCE"),
        ),
        (
            15,
            3,
            5,
            3,
            "subgroup_chair",
            Some(2),
            1,
            Some("TAIWAN"),
            None,
        ),
        (
            16,
            2,
            5,
            2,
            "vice_chair",
            Some(2),
            1,
            Some("FRANCE"),
            Some("GERMANY"),
        ),
    ];
    for (
        participant_id,
        person_id,
        meeting_id,
        org_id,
        role,
        presence_type,
        confirmed,
        reg,
        legacy,
    ) in rows
    {
        insert_attendance(
            conn,
            participant_id,
            person_id,
            meeting_id,
            org_id,
            role,
            presence_type,
            confirmed,
            reg,
            legacy,
        );
    }
}

fn seeded_db() -> (tempfile::TempDir, Connection) {
    let (dir, conn) = new_db();
    seed_db(&conn);
    (dir, conn)
}

// --- synthetic contribution fixtures ---------------------------------------

#[allow(clippy::too_many_arguments)]
fn part(
    doc_id: i64,
    meeting: &str,
    company: &str,
    company_key: &str,
    country: &str,
    weight: f64,
    clean: bool,
    outcome: &str,
    doc_type: &str,
    spec: &str,
    wis: &[&str],
) -> ContributionPart {
    ContributionPart {
        doc_id,
        meeting: meeting.to_owned(),
        number: None,
        date: Some("2024-01-01".to_owned()),
        adhoc: false,
        company: company.to_owned(),
        company_key: company_key.to_owned(),
        country: Some(country.to_owned()),
        weight,
        clean,
        outcome: outcome.to_owned(),
        status: outcome.to_owned(),
        r#type: doc_type.to_owned(),
        spec: spec.to_owned(),
        wis: wis.iter().map(|value| (*value).to_owned()).collect(),
        scas: wis
            .iter()
            .any(|value| value.to_uppercase().contains("SCAS")),
        contact: "A".to_owned(),
        contact_id: Some(1),
    }
}

fn meeting_meta(label: &str, date: Option<&str>, number: Option<u32>) -> MeetingMeta {
    MeetingMeta {
        label: label.to_owned(),
        date: date.map(str::to_owned),
        number,
        adhoc: false,
        file: "TDoc_List.xlsx".to_owned(),
    }
}

fn rich_data() -> ContributionData {
    let meetings = vec![
        meeting_meta("SA3#1-Berlin", Some("2024-01-01"), Some(1)),
        meeting_meta("SA3#2-Berlin", Some("2024-02-01"), Some(2)),
        meeting_meta("SA3#3-Berlin", Some("2024-03-01"), Some(3)),
        meeting_meta("SA3#4-Dallas", Some("2024-04-01"), Some(4)),
        meeting_meta("SA3#5-Dallas", Some("2024-05-01"), Some(5)),
        meeting_meta("SA3#6-Prague", Some("2025-01-15"), Some(6)),
    ];
    let mut parts = Vec::new();
    for (meeting_index, meta) in meetings.iter().enumerate() {
        let label = meta.label.as_str();
        let base = meeting_index as i64 * 10;
        parts.push(part(
            base + 1,
            label,
            "Acme",
            "acme",
            "China",
            0.5,
            true,
            "positive",
            "pCR",
            "33.501",
            &["SCAS-1"],
        ));
        parts.push(part(
            base + 1,
            label,
            "Beta",
            "beta",
            "Sweden",
            0.5,
            true,
            "positive",
            "pCR",
            "33.501",
            &["SCAS-1"],
        ));
        parts.push(part(
            base + 2,
            label,
            "Acme",
            "acme",
            "China",
            1.0,
            true,
            "pending",
            "CR",
            "33.102",
            &["WI-1"],
        ));
        parts.push(part(
            base + 3,
            label,
            "Beta",
            "beta",
            "Sweden",
            0.5,
            true,
            "negative",
            "CR",
            "33.501",
            &["WI-2"],
        ));
        parts.push(part(
            base + 3,
            label,
            "Gamma",
            "gamma",
            "Germany",
            0.5,
            true,
            "negative",
            "CR",
            "33.501",
            &["WI-2"],
        ));
        parts.push(part(
            base + 4,
            label,
            "Gamma",
            "gamma",
            "Germany",
            1.0,
            true,
            "positive",
            "pCR",
            "33.128",
            &["SCAS-1", "WI-1"],
        ));
        parts.push(part(
            base + 5,
            label,
            "Delta",
            "delta",
            "United States",
            0.5,
            true,
            "positive",
            "draftCR",
            "33.102",
            &["WI-2"],
        ));
        parts.push(part(
            base + 5,
            label,
            "Epsilon",
            "epsilon",
            "Czechia",
            0.5,
            true,
            "positive",
            "draftCR",
            "33.102",
            &["WI-2"],
        ));
        parts.push(part(
            base + 6,
            label,
            "NCSC",
            "ncsc",
            "United Kingdom",
            0.5,
            true,
            "pending",
            "pCR",
            "33.501",
            &["SCAS-1"],
        ));
        parts.push(part(
            base + 6,
            label,
            "NIST",
            "nist",
            "United States",
            0.5,
            true,
            "pending",
            "pCR",
            "33.501",
            &["SCAS-1"],
        ));
        parts.push(part(
            base + 7,
            label,
            "BSI",
            "bsi",
            "Germany",
            1.0,
            true,
            "positive",
            "CR",
            "33.128",
            &["WI-1"],
        ));
        parts.push(part(
            base + 8,
            label,
            "Acme",
            "acme",
            "China",
            0.5,
            false,
            "revised",
            "CR",
            "33.501",
            &["SCAS-1"],
        ));
        parts.push(part(
            base + 8,
            label,
            "Gamma",
            "gamma",
            "Germany",
            0.5,
            false,
            "revised",
            "CR",
            "33.501",
            &["SCAS-1"],
        ));
        parts.push(part(
            base + 9,
            label,
            "Acme",
            "acme",
            "China",
            1.0,
            true,
            "positive",
            "CR",
            "33.102",
            &["WI-1"],
        ));
    }
    ContributionData {
        parts,
        meetings,
        docs_total: 54,
        docs_clean: 48,
        parts_institution: 0,
        parts_unresolved_country: 0,
    }
}

fn count_map(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), *value))
        .collect()
}

fn rich_att(data: &ContributionData) -> AttendanceTables {
    let mut matched = BTreeMap::new();
    let mut by_meeting_country = BTreeMap::new();
    let mut by_meeting_people_country = BTreeMap::new();
    let mut by_meeting_company = BTreeMap::new();
    let mut by_meeting_company_people = BTreeMap::new();
    let countries = count_map(&[
        ("China", 3),
        ("Germany", 4),
        ("Sweden", 2),
        ("United States", 3),
        ("Czechia", 1),
        ("United Kingdom", 1),
        ("(unresolved)", 2),
    ]);
    let companies = count_map(&[
        ("acme", 2),
        ("beta", 1),
        ("gamma", 1),
        ("delta", 1),
        ("epsilon", 1),
        ("ncsc", 1),
        ("nist", 1),
    ]);
    for (index, meta) in data.meetings.iter().enumerate() {
        let (city, online) = match index {
            0..=2 => ("Berlin", 0),
            3 | 4 => ("Dallas", 0),
            _ => ("Prague", 1),
        };
        matched.insert(
            meta.label.clone(),
            AttendanceMeeting {
                meeting_id: index as i64 + 1,
                title: Some(meta.label.clone()),
                short_title: Some(meta.label.clone()),
                start_date: meta.date.clone(),
                location: Some(city.to_owned()),
                online: Some(online),
                r#type: Some("OR".to_owned()),
                doc_count: Some(9),
            },
        );
        by_meeting_country.insert(meta.label.clone(), countries.clone());
        by_meeting_people_country.insert(meta.label.clone(), countries.clone());
        by_meeting_company.insert(meta.label.clone(), companies.clone());
        by_meeting_company_people.insert(meta.label.clone(), companies.clone());
    }
    AttendanceTables {
        by_meeting_country,
        by_meeting_people_country,
        by_meeting_company,
        by_meeting_company_people,
        by_meeting_gov_people: BTreeMap::new(),
        company_country: BTreeMap::from([
            ("acme".to_owned(), "China".to_owned()),
            ("beta".to_owned(), "Sweden".to_owned()),
            ("gamma".to_owned(), "Germany".to_owned()),
            ("delta".to_owned(), "United States".to_owned()),
            ("epsilon".to_owned(), "Czechia".to_owned()),
            ("ncsc".to_owned(), "United Kingdom".to_owned()),
            ("nist".to_owned(), "United States".to_owned()),
        ]),
        matched,
    }
}

fn cross_rows() -> Vec<CrossGroupRow> {
    vec![
        CrossGroupRow {
            key: "acme".to_owned(),
            name: "Acme".to_owned(),
            country: "China".to_owned(),
            sa3_weight: 15.0,
            other_groups: 3,
            other_people: 5,
            sa3_people: 2,
        },
        CrossGroupRow {
            key: "gamma".to_owned(),
            name: "Gamma".to_owned(),
            country: "Germany".to_owned(),
            sa3_weight: 9.0,
            other_groups: 1,
            other_people: 1,
            sa3_people: 1,
        },
    ]
}

fn negative_all_payload() -> NegativeHostPayload {
    let mut meetings = Vec::new();
    for index in 1..=3 {
        meetings.push(NegativeHostMeeting {
            label: format!("SA3#{index}-Berlin"),
            date: Some(format!("2024-0{index}-01")),
            host_country: "Germany".to_owned(),
            people: vec![("China".to_owned(), 100), ("Germany".to_owned(), 900)],
            gov_people: vec![("US Gov".to_owned(), 10), ("UK Gov".to_owned(), 15)],
        });
    }
    for index in 4..=5 {
        meetings.push(NegativeHostMeeting {
            label: format!("SA3#{index}-Dallas"),
            date: Some(format!("2024-0{index}-01")),
            host_country: "United States".to_owned(),
            people: vec![
                ("United States".to_owned(), 800),
                ("China".to_owned(), 10),
                ("Germany".to_owned(), 190),
            ],
            gov_people: vec![("US Gov".to_owned(), 1), ("UK Gov".to_owned(), 3)],
        });
    }
    all_groups_payload(
        &meetings,
        &AllGroupsCoverage {
            meetings_total: 7,
            online: 1,
            unknown_location: 1,
            no_f2f: 0,
        },
        None,
        &NegativeHostOptions::for_all_groups(),
    )
}

fn negative_by_year() -> BTreeMap<i32, NegativeHostPayload> {
    let coverage = AllGroupsCoverage {
        meetings_total: 7,
        online: 1,
        unknown_location: 1,
        no_f2f: 0,
    };
    let options = NegativeHostOptions::for_all_groups();
    let mut by_year = BTreeMap::new();
    let meetings = {
        let mut meetings = Vec::new();
        for index in 1..=3 {
            meetings.push(NegativeHostMeeting {
                label: format!("SA3#{index}-Berlin"),
                date: Some(format!("2024-0{index}-01")),
                host_country: "Germany".to_owned(),
                people: vec![("China".to_owned(), 100), ("Germany".to_owned(), 900)],
                gov_people: vec![("US Gov".to_owned(), 10), ("UK Gov".to_owned(), 15)],
            });
        }
        for index in 4..=5 {
            meetings.push(NegativeHostMeeting {
                label: format!("SA3#{index}-Dallas"),
                date: Some(format!("2024-0{index}-01")),
                host_country: "United States".to_owned(),
                people: vec![
                    ("United States".to_owned(), 800),
                    ("China".to_owned(), 10),
                    ("Germany".to_owned(), 190),
                ],
                gov_people: vec![("US Gov".to_owned(), 1), ("UK Gov".to_owned(), 3)],
            });
        }
        meetings
    };
    for year in [2024, 2025] {
        by_year.insert(
            year,
            all_groups_payload(&meetings, &coverage, Some(year), &options),
        );
    }
    by_year
}

// --- assertion helpers ------------------------------------------------------

fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
    assert!(bytes.len() >= 24);
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width, height)
}

fn gif_dimensions(bytes: &[u8]) -> (u32, u32) {
    assert!(bytes.len() >= 10);
    assert!(&bytes[..6] == b"GIF89a" || &bytes[..6] == b"GIF87a");
    let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    (width, height)
}

fn assert_image_bytes(name: &str, bytes: &[u8]) -> (u32, u32) {
    assert!(!bytes.is_empty(), "{name} is empty");
    if name.ends_with(".png") {
        let dims = png_dimensions(bytes);
        assert!(dims.0 > 0 && dims.1 > 0, "{name} has zero dims");
        dims
    } else if name.ends_with(".gif") {
        let dims = gif_dimensions(bytes);
        assert!(dims.0 > 0 && dims.1 > 0, "{name} has zero dims");
        dims
    } else {
        panic!("not an image artifact: {name}");
    }
}

fn static_image_name(key: &str) -> &'static str {
    match key {
        "meetings" => "contributions_per_meeting.png",
        "meetings-positive" => "contributions_per_meeting_positive.png",
        "spec" => "contributions_per_spec.png",
        "wi" => "contributions_per_WI.png",
        "scas" => "contributions_scas_per_contributor.png",
        "delegate" => "contributions_per_delegate.png",
        "coop" => "contributions_coop.png",
        other => panic!("unhandled static key: {other}"),
    }
}

fn assert_manifest_sorted_and_hashed(
    store: &RunStore,
    outcome: &glue_stats::RecipeOutcome,
) -> TestResult {
    let manifest = &outcome.manifest;
    assert_eq!(manifest.artifacts, outcome.artifacts);
    assert_eq!(manifest.artifacts, store.list_artifacts(outcome.run_id())?);
    let names: Vec<&str> = manifest
        .artifacts
        .iter()
        .map(|artifact| artifact.name.as_str())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "manifest artifacts must be sorted by name");
    assert_eq!(outcome.artifacts, manifest.artifacts);
    for artifact in &manifest.artifacts {
        assert!(
            artifact.visible,
            "artifact {} should be visible",
            artifact.name
        );
        let bytes = store.read_artifact_bytes(outcome.run_id(), &artifact.name, true)?;
        assert_eq!(bytes.len() as u64, artifact.size_bytes);
        assert_eq!(glue_stats::artifacts::sha256_hex(&bytes), artifact.sha256);
        assert_eq!(
            artifact.kind,
            glue_stats::classify_artifact_kind(&artifact.name)
        );
        assert_eq!(artifact.relative_path, format!("files/{}", artifact.name));
        if artifact.kind == ArtifactKind::Sidecar {
            if let Some(target) = &artifact.sidecar_for {
                let target_record = manifest
                    .artifacts
                    .iter()
                    .find(|candidate| &candidate.name == target)
                    .unwrap_or_else(|| panic!("missing sidecar target {target}"));
                assert!(target_record.kind.is_image());
                assert!(glue_stats::sidecar_image_candidates(&artifact.name)
                    .iter()
                    .any(|candidate| candidate == target));
            }
        }
    }
    Ok(())
}

fn verify_sidecar_header(
    store: &RunStore,
    run_id: &str,
    sidecar_name: &str,
    chart_class: &str,
    kind: &str,
    image_file: &str,
    description: Option<&str>,
) -> TestResult {
    let sidecar = store.verify_sidecar(run_id, sidecar_name)?;
    assert_eq!(sidecar.get("chart_class"), Some(chart_class));
    assert_eq!(sidecar.get("kind"), Some(kind));
    assert_eq!(sidecar.get("image_file"), Some(image_file));
    if let Some(description) = description {
        assert_eq!(sidecar.get("description"), Some(description));
    }
    Ok(())
}

fn staging_dir(store: &RunStore) -> PathBuf {
    store.artifacts_root().join("runs").join(".staging")
}

fn assert_no_temp_leftovers(store: &RunStore, temp_root: Option<&Path>) -> TestResult {
    let staging = staging_dir(store);
    assert_eq!(fs::read_dir(&staging)?.count(), 0, "staging not empty");
    let root_entries: Vec<PathBuf> = fs::read_dir(store.artifacts_root())?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>, std::io::Error>>()?;
    assert_eq!(root_entries, vec![store.artifacts_root().join("runs")]);
    if let Some(temp_root) = temp_root {
        if temp_root.exists() {
            assert_eq!(
                fs::read_dir(temp_root)?.count(),
                0,
                "temp workspace not empty"
            );
        }
    }
    Ok(())
}

// --- tests ------------------------------------------------------------------

#[test]
fn recipe_identity_normalizes_output_paths_and_validates_options() -> TestResult {
    let plot_a = Recipe::from_recipe_params(
        "sa3.plot",
        &json!({"only": "wi, spec", "output_dir": "/tmp/ignored-a", "dpi": 40}),
    )?;
    let plot_b = Recipe::from_recipe_params(
        "sa3.plot",
        &json!({"only": ["spec", "wi"], "output_dir": "/tmp/ignored-b", "dpi": 40}),
    )?;
    assert_eq!(plot_a, plot_b);
    let spec_a = plot_a.to_run_spec()?;
    let spec_b = plot_b.to_run_spec()?;
    assert_eq!(spec_a.run_key(), spec_b.run_key());
    assert_eq!(spec_a.run_id(), spec_b.run_id());
    assert!(spec_a.params().get("output_dir").is_none());
    assert_eq!(spec_a.recipe(), "sa3.plot");

    let animate_path = Recipe::from_recipe_params(
        "sa3.animate",
        &json!({
            "graph": "meetings",
            "save_data": "/tmp/raw/frames.csv",
            "output": "/tmp/out/custom.gif",
            "mode": "auto"
        }),
    )?;
    let animate_bool = Recipe::from_recipe_params(
        "sa3.animate",
        &json!({"graph": "meetings", "save_data": true, "mode": "cumulative"}),
    )?;
    assert_eq!(animate_path, animate_bool);
    assert_eq!(
        animate_path.to_run_spec()?.run_key(),
        animate_bool.to_run_spec()?.run_key()
    );
    let params = animate_path.params_value()?;
    assert_eq!(params.get("save_data"), Some(&Value::Bool(true)));
    assert!(params.get("output").is_none());
    assert!(params.get("output_dir").is_none());

    // Serde roundtrip preserves canonical recipe identity.
    let encoded = serde_json::to_string(&plot_a)?;
    let decoded: Recipe = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, plot_a);
    let from_json = Recipe::from_json(&encoded)?;
    assert_eq!(from_json, plot_a);

    assert!(matches!(
        Recipe::from_recipe_params("does.not.exist", &json!({})),
        Err(RecipeError::UnknownRecipe(_))
    ));
    assert!(matches!(
        Recipe::from_recipe_params("sa3.plot", &json!({"only": ["bogus"]})),
        Err(RecipeError::InvalidOption { .. })
    ));
    assert!(matches!(
        Recipe::from_recipe_params("sa3.animate", &json!({"graph": "bogus"})),
        Err(RecipeError::InvalidOption { .. })
    ));
    assert!(matches!(
        Recipe::from_recipe_params(
            "contributions.chart",
            &json!({"chart": "not_a_chart", "options": {}})
        ),
        Err(RecipeError::UnknownChart(_))
    ));
    assert!(matches!(
        Recipe::from_recipe_params("sa3.plot", &json!({"figsize": "bad"})),
        Err(RecipeError::InvalidOption { .. })
    ));
    assert!(matches!(
        Recipe::from_recipe_params("attendance.country_pie", &json!({"period": "2024-01-01"})),
        Err(RecipeError::Json(_))
    ));
    assert!(matches!(
        Recipe::from_recipe_params(
            "attendance.country_pie",
            &json!({"period": ["2024-02-01", "2024-01-01"]})
        ),
        Err(RecipeError::InvalidOption { .. })
    ));

    // Invalid typed recipe fails before creating any run.
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let invalid = Recipe::Sa3Plot(Sa3PlotParams {
        dpi: 0,
        ..Sa3PlotParams::default()
    });
    let entries = sa3_entries();
    let workbooks = sa3_workbooks();
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let error = execute_recipe(
        &invalid,
        &inputs,
        &store,
        &context("2026-01-01T00:00:00Z", None),
    )
    .unwrap_err();
    assert!(matches!(error, RecipeError::InvalidOption { .. }));
    assert_eq!(store.count_runs()?, 0);
    assert_no_temp_leftovers(&store, None)?;

    // RunSpec path also validates/normalizes.
    let raw_spec = RunSpec::new(
        "sa3.plot",
        json!({"only": "wi", "dpi": 40, "output_dir": "/elsewhere"}),
    )?;
    let via_spec = execute_run_spec(
        &raw_spec,
        &inputs,
        &store,
        &context("2026-01-01T00:00:00Z", None),
    )?;
    assert!(!via_spec.reused);
    assert_eq!(via_spec.run.recipe, "sa3.plot");
    assert!(via_spec.run.params.get("output_dir").is_none());
    assert_eq!(
        via_spec.artifact_names(),
        vec![
            "contributions_per_WI.png",
            "contributions_per_WI.txt",
            "unclean_contributions_per_WI.png",
            "unclean_contributions_per_WI.txt",
        ]
    );
    Ok(())
}

#[test]
fn sa3_plot_recipe_outputs_sidecars_clean_unclean_and_no_data() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let entries = sa3_entries();
    let workbooks = sa3_workbooks();
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);

    let recipe = Recipe::Sa3Plot(Sa3PlotParams {
        variant: PlotVariant::Both,
        only: Some(vec!["wi".to_owned(), "spec".to_owned()]),
        skip: Some(vec!["spec".to_owned()]),
        dpi: 40,
        figsize: Some((5.0, 3.0)),
        source: "bsi".to_owned(),
        no_data: false,
    });
    let outcome = execute_recipe(
        &recipe,
        &inputs,
        &store,
        &context("2026-01-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(!outcome.reused);
    assert_eq!(outcome.run.status, RunStatus::Succeeded);
    assert_eq!(outcome.run.origin, RunOrigin::Generated);
    assert_eq!(outcome.run.recipe, "sa3.plot");
    assert_eq!(outcome.run.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(
        outcome.run.finished_at.as_deref(),
        Some("2026-01-01T00:00:00.000Z")
    );
    assert_eq!(
        outcome.artifact_names(),
        vec![
            "contributions_per_WI.png",
            "contributions_per_WI.txt",
            "unclean_contributions_per_WI.png",
            "unclean_contributions_per_WI.txt",
        ]
    );
    assert_manifest_sorted_and_hashed(&store, &outcome)?;
    for (image, sidecar, class, desc) in [
        (
            "contributions_per_WI.png",
            "contributions_per_WI.txt",
            "wi",
            description_for("wi"),
        ),
        (
            "unclean_contributions_per_WI.png",
            "unclean_contributions_per_WI.txt",
            "wi",
            description_for("wi"),
        ),
    ] {
        let bytes = store.read_artifact_bytes(outcome.run_id(), image, true)?;
        assert_image_bytes(image, &bytes);
        verify_sidecar_header(
            &store,
            outcome.run_id(),
            sidecar,
            class,
            "static_chart",
            image,
            desc,
        )?;
        let artifact = outcome
            .artifacts
            .iter()
            .find(|artifact| artifact.name == sidecar)
            .unwrap();
        assert_eq!(artifact.sidecar_for.as_deref(), Some(image));
        assert_eq!(artifact.kind, ArtifactKind::Sidecar);
    }
    let wi_sidecar = store.verify_sidecar(outcome.run_id(), "contributions_per_WI.txt")?;
    assert_eq!(wi_sidecar.get("variant"), Some("clean"));
    let unclean_sidecar =
        store.verify_sidecar(outcome.run_id(), "unclean_contributions_per_WI.txt")?;
    assert_eq!(unclean_sidecar.get("variant"), Some("unclean"));
    assert_no_temp_leftovers(&store, Some(&temp_root))?;

    // Repeating the same recipe+params returns the existing immutable run.
    let manifest_bytes_before = fs::read(store.manifest_path(outcome.run_id())?)?;
    let artifact_bytes_before =
        store.read_artifact_bytes(outcome.run_id(), "contributions_per_WI.png", true)?;
    let repeated = execute_recipe(
        &recipe,
        &inputs,
        &store,
        &context("2026-01-02T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(repeated.reused);
    assert_eq!(repeated.run_id(), outcome.run_id());
    assert_eq!(repeated.manifest, outcome.manifest);
    assert_eq!(repeated.artifacts, outcome.artifacts);
    assert_eq!(
        fs::read(store.manifest_path(outcome.run_id())?)?,
        manifest_bytes_before
    );
    assert_eq!(
        store.read_artifact_bytes(outcome.run_id(), "contributions_per_WI.png", true)?,
        artifact_bytes_before
    );
    assert_eq!(store.count_runs()?, 1);
    assert_no_temp_leftovers(&store, Some(&temp_root))?;

    // Different parameters create a new run; --no-data suppresses sidecars.
    let no_data_recipe = Recipe::Sa3Plot(Sa3PlotParams {
        variant: PlotVariant::Clean,
        only: Some(vec!["wi".to_owned()]),
        skip: None,
        dpi: 40,
        figsize: Some((5.0, 3.0)),
        source: "bsi".to_owned(),
        no_data: true,
    });
    let no_data = execute_recipe(
        &no_data_recipe,
        &inputs,
        &store,
        &context("2026-01-03T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(!no_data.reused);
    assert_ne!(no_data.run_id(), outcome.run_id());
    assert_eq!(no_data.artifact_names(), vec!["contributions_per_WI.png"]);
    assert_manifest_sorted_and_hashed(&store, &no_data)?;
    assert_eq!(store.count_runs()?, 2);
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}

#[test]
fn sa3_animate_recipe_gif_raw_csv_options_and_dry_run() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let entries = sa3_entries();
    let workbooks = sa3_workbooks();
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);

    let recipe = Recipe::Sa3Animate(Sa3AnimateParams {
        graph: "meetings".to_owned(),
        variant: AnimationVariant::Clean,
        source: "bsi".to_owned(),
        step: 1,
        mode: glue_stats::sa3::AnimationMode::Cumulative,
        top: 2,
        sort: glue_stats::sa3::AnimationSort::Name,
        scale: AnimationScaleOption::Frame,
        fps: Some(2.0),
        hold_last: 1.5,
        hold_first: 0.5,
        dpi: 40,
        figsize: Some((5.0, 3.5)),
        no_loop: true,
        no_labels: true,
        title: Some("Custom title".to_owned()),
        save_data: true,
        ..Sa3AnimateParams::default()
    });
    let outcome = execute_recipe(
        &recipe,
        &inputs,
        &store,
        &context("2026-01-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        outcome.artifact_names(),
        vec![
            "meetings_frames.csv",
            "meetings_timeline.gif",
            "meetings_timeline.txt"
        ]
    );
    assert_manifest_sorted_and_hashed(&store, &outcome)?;
    let gif = store.read_artifact_bytes(outcome.run_id(), "meetings_timeline.gif", true)?;
    assert_image_bytes("meetings_timeline.gif", &gif);
    verify_sidecar_header(
        &store,
        outcome.run_id(),
        "meetings_timeline.txt",
        "meetings_timeline",
        "animation_timeline",
        "meetings_timeline.gif",
        description_for("meetings_timeline"),
    )?;
    let sidecar = store.verify_sidecar(outcome.run_id(), "meetings_timeline.txt")?;
    assert_eq!(sidecar.get("variant"), Some("clean"));
    assert_eq!(sidecar.get("source"), Some("BSI"));
    assert_eq!(sidecar.get("mode"), Some("cumulative"));
    assert_eq!(sidecar.get("top"), Some("2"));
    assert_eq!(sidecar.get("sort"), Some("name"));
    assert_eq!(sidecar.get("scale"), Some("frame"));
    assert_eq!(sidecar.get("frame_duration_s"), Some("0.5"));
    assert_eq!(sidecar.get("hold_first_s"), Some("0.5"));
    assert_eq!(sidecar.get("hold_last_s"), Some("1.5"));
    assert_eq!(sidecar.get("loop"), Some("False"));
    assert_eq!(sidecar.get("labels_shown"), Some("False"));
    assert_eq!(sidecar.get("title"), Some("Custom title"));
    let csv = store.read_artifact_bytes(outcome.run_id(), "meetings_frames.csv", true)?;
    let csv_text = std::str::from_utf8(&csv)?;
    assert!(csv_text.starts_with("frame,meeting,series,category,value\n"));
    assert!(!csv_text.contains("# chart_class"));
    let sidecar_artifact = outcome
        .artifacts
        .iter()
        .find(|artifact| artifact.name == "meetings_timeline.txt")
        .unwrap();
    assert_eq!(
        sidecar_artifact.sidecar_for.as_deref(),
        Some("meetings_timeline.gif")
    );
    assert_eq!(
        outcome
            .artifacts
            .iter()
            .find(|artifact| artifact.name == "meetings_frames.csv")
            .unwrap()
            .kind,
        ArtifactKind::Csv
    );
    assert_no_temp_leftovers(&store, Some(&temp_root))?;

    // Dry-run stores deterministic JSON only, with no absolute temp path.
    let dry_recipe = Recipe::Sa3Animate(Sa3AnimateParams {
        graph: "meetings".to_owned(),
        source: "bsi".to_owned(),
        dpi: 40,
        figsize: Some((5.0, 3.5)),
        save_data: true,
        dry_run: true,
        ..Sa3AnimateParams::default()
    });
    let dry = execute_recipe(
        &dry_recipe,
        &inputs,
        &store,
        &context("2026-01-02T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(dry.artifact_names(), vec!["meetings_timeline.dry_run.json"]);
    assert_eq!(dry.artifacts[0].kind, ArtifactKind::Json);
    assert_manifest_sorted_and_hashed(&store, &dry)?;
    let bytes = store.read_artifact_bytes(dry.run_id(), "meetings_timeline.dry_run.json", true)?;
    let document: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(document["dry_run"], Value::Bool(true));
    assert_eq!(document["graph"], "meetings");
    assert_eq!(document["source"], "BSI");
    assert_eq!(document["mode"], "cumulative");
    assert_eq!(document["frames"], 3);
    assert_eq!(document["meetings_count"], 3);
    assert_eq!(document["total_duration_s"], 6.0);
    assert_eq!(document["output"], "meetings_timeline.gif");
    let summary = document["summary"].as_str().unwrap();
    assert!(summary.starts_with("Graph:   meetings (BSI)\n"));
    assert!(summary.ends_with("Output:  meetings_timeline.gif"));
    assert!(!summary.contains(&temp_root.to_string_lossy().to_string()));
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)?["frame_duration_s"],
        json!(1.0)
    );

    // Repeated dry run reuses the same immutable run.
    let repeated = execute_recipe(
        &dry_recipe,
        &inputs,
        &store,
        &context("2026-01-03T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(repeated.reused);
    assert_eq!(repeated.run_id(), dry.run_id());
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}

#[test]
fn sa3_single_and_all_recipes() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let entries = sa3_entries();
    let workbooks = sa3_workbooks();

    let single_recipe = Recipe::Sa3Single(Sa3SingleParams {
        meeting: "TDoc_List_Meeting_SA3#109.xlsx".to_owned(),
        dpi: 40,
        source: "bsi".to_owned(),
    });
    let mut single_inputs = RecipeInputs::new();
    single_inputs.single_entry = Some(&entries[0]);
    single_inputs.single_workbook = Some(&workbooks[0]);
    let single = execute_recipe(
        &single_recipe,
        &single_inputs,
        &store,
        &context("2026-01-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        single.artifact_names(),
        vec![
            "contributions_per_WI_TDoc_List_Meeting_SA3#109.png",
            "contributions_per_WI_TDoc_List_Meeting_SA3#109.txt",
            "contributions_per_agenda_TDoc_List_Meeting_SA3#109.png",
            "contributions_per_agenda_TDoc_List_Meeting_SA3#109.txt",
        ]
    );
    assert_manifest_sorted_and_hashed(&store, &single)?;
    for (image, sidecar, class) in [
        (
            "contributions_per_WI_TDoc_List_Meeting_SA3#109.png",
            "contributions_per_WI_TDoc_List_Meeting_SA3#109.txt",
            "single-wi",
        ),
        (
            "contributions_per_agenda_TDoc_List_Meeting_SA3#109.png",
            "contributions_per_agenda_TDoc_List_Meeting_SA3#109.txt",
            "single-agenda",
        ),
    ] {
        let bytes = store.read_artifact_bytes(single.run_id(), image, true)?;
        assert_image_bytes(image, &bytes);
        verify_sidecar_header(
            &store,
            single.run_id(),
            sidecar,
            class,
            "single_meeting_chart",
            image,
            description_for(class),
        )?;
    }
    assert_no_temp_leftovers(&store, Some(&temp_root))?;

    // Also resolve the single meeting from the parallel entries/workbooks arrays.
    let single_array = execute_run_spec(
        &single_recipe.to_run_spec()?,
        &RecipeInputs::new().with_sa3(&entries, &workbooks),
        &store,
        &context("2026-01-04T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(single_array.reused);
    assert_eq!(single_array.run_id(), single.run_id());

    // SA3 all (skip countries) renders all static clean/unclean + animations.
    let all_recipe = Recipe::Sa3All(Sa3AllParams {
        skip_countries: true,
        countries: CountriesParams::default(),
    });
    let all = execute_recipe(
        &all_recipe,
        &single_inputs_with_sa3(&entries, &workbooks),
        &store,
        &context("2026-01-02T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(!all.reused);
    assert_eq!(all.run.status, RunStatus::Succeeded);
    let names: BTreeSet<&str> = all.artifact_names().into_iter().collect();
    for key in STATIC_CHART_KEYS {
        let image = static_image_name(key);
        let sidecar = format!("{}.txt", image.trim_end_matches(".png"));
        let unclean_image = format!("unclean_{image}");
        let unclean_sidecar = format!("{}.txt", unclean_image.trim_end_matches(".png"));
        assert!(names.contains(image), "missing {image}");
        assert!(names.contains(sidecar.as_str()), "missing {sidecar}");
        assert!(
            names.contains(unclean_image.as_str()),
            "missing {unclean_image}"
        );
        assert!(
            names.contains(unclean_sidecar.as_str()),
            "missing {unclean_sidecar}"
        );
    }
    for key in glue_stats::sa3::ANIMATION_CHART_KEYS {
        let gif = format!("{key}_timeline.gif");
        let txt = format!("{key}_timeline.txt");
        assert!(names.contains(gif.as_str()), "missing {gif}");
        assert!(names.contains(txt.as_str()), "missing {txt}");
        let bytes = store.read_artifact_bytes(all.run_id(), &gif, true)?;
        assert_image_bytes(&gif, &bytes);
        verify_sidecar_header(
            &store,
            all.run_id(),
            &txt,
            &format!("{key}_timeline"),
            "animation_timeline",
            &gif,
            description_for(&format!("{key}_timeline")),
        )?;
    }
    assert_eq!(all.artifacts.len(), 28 + 14);
    assert_manifest_sorted_and_hashed(&store, &all)?;
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}

// Helper keeps the all-recipe call readable without borrowing locals twice.
fn single_inputs_with_sa3<'a>(
    entries: &'a [MeetingEntry],
    workbooks: &'a [TdocWorkbook],
) -> RecipeInputs<'a> {
    RecipeInputs::new().with_sa3(entries, workbooks)
}

#[test]
fn attendance_recipes_from_db_and_data_level_inputs() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let (_db_dir, conn) = seeded_db();
    let inputs = RecipeInputs::new().with_db(&conn);

    let cases: Vec<(Recipe, &str, &str, &str, bool)> = vec![
        (
            Recipe::CountryPie(CountryPieParams {
                period: Some(("2024-01-01".to_owned(), "2024-12-31".to_owned())),
                top: 5,
                dpi: 50,
                figsize: (4.0, 3.0),
                ..CountryPieParams::default()
            }),
            DEFAULT_COUNTRY_PIE_FILE,
            "country_pie",
            "static_chart",
            false,
        ),
        (
            Recipe::RolesPie(RolesPieParams {
                presence: PresenceOption::Confirmed,
                top: 3,
                dpi: 50,
                figsize: (8.0, 4.0),
                title_suffix: " (test)".to_owned(),
                ..RolesPieParams::default()
            }),
            DEFAULT_ROLES_PIE_FILE,
            "roles_pie",
            "static_chart",
            false,
        ),
        (
            Recipe::CountryTimeline(CountryTimelineParams {
                grain: GrainOption::Quarter,
                presence: PresenceOption::ConfirmedF2f,
                top: 3,
                smooth: 2,
                dpi: 50,
                figsize: (5.0, 3.0),
                ..CountryTimelineParams::default()
            }),
            DEFAULT_COUNTRY_TIMELINE_FILE,
            "country_timeline",
            "static_chart",
            false,
        ),
        (
            Recipe::AnimatedPie(AnimatedPieParams {
                top: 3,
                fps: 2.0,
                dpi: 40,
                figsize: (4.0, 3.0),
                ..AnimatedPieParams::default()
            }),
            DEFAULT_ANIMATED_PIE_FILE,
            "animated_pie",
            "animation_timeline",
            true,
        ),
        (
            Recipe::GroupBridges(GroupBridgesParams { max_groups: 5 }),
            DEFAULT_GROUP_BRIDGES_FILE,
            "group_bridges_heatmap",
            "static_chart",
            false,
        ),
        (
            Recipe::OrgLift(OrgLiftParams {
                top_n: 4,
                min_co: 1,
            }),
            DEFAULT_ORG_LIFT_FILE,
            "org_lift_heatmap",
            "static_chart",
            false,
        ),
    ];

    let mut run_ids = BTreeSet::new();
    for (index, (recipe, image_name, class, kind, is_gif)) in cases.into_iter().enumerate() {
        let created = format!("2026-01-{:02}T00:00:00Z", index + 1);
        let outcome = execute_recipe(
            &recipe,
            &inputs,
            &store,
            &context(&created, Some(&temp_root)),
        )?;
        assert!(!outcome.reused);
        assert_eq!(outcome.run.status, RunStatus::Succeeded);
        assert!(run_ids.insert(outcome.run_id().to_owned()));
        let sidecar_name = format!(
            "{}.txt",
            image_name.trim_end_matches(".png").trim_end_matches(".gif")
        );
        assert_eq!(
            outcome.artifact_names(),
            vec![image_name, sidecar_name.as_str()]
        );
        assert_manifest_sorted_and_hashed(&store, &outcome)?;
        let bytes = store.read_artifact_bytes(outcome.run_id(), image_name, true)?;
        if is_gif {
            gif_dimensions(&bytes);
        } else {
            png_dimensions(&bytes);
        }
        verify_sidecar_header(
            &store,
            outcome.run_id(),
            &sidecar_name,
            class,
            kind,
            image_name,
            chart_description(class),
        )?;
        assert_no_temp_leftovers(&store, Some(&temp_root))?;
    }

    // Legacy run recipe renders the paired pies.
    let run_recipe = Recipe::AttendanceRun(AttendanceRunParams::default());
    let run_outcome = execute_recipe(
        &run_recipe,
        &inputs,
        &store,
        &context("2026-02-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        run_outcome.artifact_names(),
        vec![
            "country_shares.png",
            "country_shares.txt",
            "role_shares.png",
            "role_shares.txt",
        ]
    );
    assert_manifest_sorted_and_hashed(&store, &run_outcome)?;

    // Data-level inputs work without a DB connection.
    let shares = country_shares(
        &conn,
        1,
        Basis::Owner,
        Presence::ConfirmedF2f,
        false,
        None,
        None,
        None,
        false,
    )?;
    let bridge_rows = group_bridges(&conn)?;
    let lift = org_lift(&conn, 4, 1)?;
    let mut data_inputs = RecipeInputs::new();
    data_inputs.country_shares = Some(&shares);
    data_inputs.group_bridge_rows = Some(&bridge_rows);
    data_inputs.org_lift = Some(&lift);
    let pie = execute_recipe(
        &Recipe::CountryPie(CountryPieParams {
            top: 4,
            dpi: 40,
            figsize: (4.0, 3.0),
            ..CountryPieParams::default()
        }),
        &data_inputs,
        &store,
        &context("2026-03-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        pie.artifact_names(),
        vec!["country_shares.png", "country_shares.txt"]
    );
    let bridges = execute_recipe(
        &Recipe::GroupBridges(GroupBridgesParams { max_groups: 5 }),
        &data_inputs,
        &store,
        &context("2026-03-02T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        bridges.artifact_names(),
        vec!["group_bridges.png", "group_bridges.txt"]
    );
    let lift_out = execute_recipe(
        &Recipe::OrgLift(OrgLiftParams {
            top_n: 4,
            min_co: 1,
        }),
        &data_inputs,
        &store,
        &context("2026-03-03T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        lift_out.artifact_names(),
        vec!["org_lift.png", "org_lift.txt"]
    );
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}

fn small_all_options() -> ContributionsAllParams {
    let dpi = 40;
    let figsize = (5.0, 3.0);
    ContributionsAllParams {
        country_contributions: CountryContributionsParams {
            top: 5,
            dpi,
            figsize,
        },
        country_contributions_timeline: glue_stats::CountryContributionsTimelineParams {
            top: 4,
            fps: 2.0,
            dpi,
            figsize,
        },
        outcomes: glue_stats::OutcomeChartParams {
            top: 5,
            dpi,
            figsize,
        },
        concentration: glue_stats::ConcentrationChartParams { dpi, figsize },
        portfolio: glue_stats::PortfolioHeatmapParams {
            top_rows: 5,
            top_cols: 5,
            dpi,
            figsize,
        },
        cooperation: glue_stats::CooperationHeatmapParams {
            top: 4,
            dpi,
            figsize,
        },
        rework: glue_stats::ReworkChartParams {
            min_clean: 10.0,
            top: 5,
            dpi,
            figsize,
        },
        lifecycle: glue_stats::LifecycleChartParams {
            min_docs: 5.0,
            dpi,
            figsize,
        },
        cross_group: glue_stats::CrossGroupChartParams { dpi, figsize },
        country_leverage: CountryLeverageParams {
            min_share: 0.5,
            zoom_max_share: 5.0,
            dpi,
            figsize,
        },
        host_effect: glue_stats::HostEffectChartParams { dpi, figsize },
        negative_host_effect: NegativeHostEffectParams::default(),
        company_efficiency: glue_stats::CompanyEfficiencyParams {
            top: 5,
            dpi,
            figsize,
        },
        presence_effect: glue_stats::PresenceEffectParams { dpi, figsize },
    }
}

#[test]
fn contribution_chart_and_render_all_recipes() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let data = rich_data();
    let attendance = rich_att(&data);
    let cross = cross_rows();
    let negative_all = negative_all_payload();
    let negative_year = negative_by_year();
    let mut inputs = RecipeInputs::new();
    inputs.contribution_data = Some(&data);
    inputs.attendance_tables = Some(&attendance);
    inputs.cross_group = Some(&cross);
    inputs.negative_host_all = Some(&negative_all);
    inputs.negative_host_all_by_year = Some(&negative_year);

    // Individual chart with custom options.
    let chart_recipe = Recipe::ContributionChart(ContributionChartRecipe::CountryContributions(
        CountryContributionsParams {
            top: 5,
            dpi: 40,
            figsize: (5.0, 3.0),
        },
    ));
    let chart = execute_recipe(
        &chart_recipe,
        &inputs,
        &store,
        &context("2026-01-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        chart.artifact_names(),
        vec![
            DEFAULT_COUNTRY_CONTRIBUTIONS_FILE,
            "country_contributions.txt"
        ]
    );
    assert_manifest_sorted_and_hashed(&store, &chart)?;
    let bytes =
        store.read_artifact_bytes(chart.run_id(), DEFAULT_COUNTRY_CONTRIBUTIONS_FILE, true)?;
    let dims = assert_image_bytes(DEFAULT_COUNTRY_CONTRIBUTIONS_FILE, &bytes);
    assert_eq!(dims, (200, 120));
    verify_sidecar_header(
        &store,
        chart.run_id(),
        "country_contributions.txt",
        "country_contributions",
        "static_chart",
        DEFAULT_COUNTRY_CONTRIBUTIONS_FILE,
        contribution_chart_description("country_contributions"),
    )?;

    // Leverage recipe publishes only its requested variant.
    let leverage_params = CountryLeverageParams {
        dpi: 40,
        figsize: (4.0, 3.0),
        ..CountryLeverageParams::default()
    };
    let leverage = execute_recipe(
        &Recipe::ContributionChart(ContributionChartRecipe::CountryLeverage(
            leverage_params.clone(),
        )),
        &inputs,
        &store,
        &context("2026-01-02T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        leverage.artifact_names(),
        vec![DEFAULT_COUNTRY_LEVERAGE_FILE, "country_leverage.txt"]
    );
    let zoom = execute_recipe(
        &Recipe::ContributionChart(ContributionChartRecipe::CountryLeverageZoom(
            leverage_params,
        )),
        &inputs,
        &store,
        &context("2026-01-03T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        zoom.artifact_names(),
        vec![
            DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE,
            "country_leverage_zoom.txt"
        ]
    );
    verify_sidecar_header(
        &store,
        zoom.run_id(),
        "country_leverage_zoom.txt",
        "country_leverage_zoom",
        "static_chart",
        DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE,
        contribution_chart_description("country_leverage_zoom"),
    )?;

    // Individual negative-host-all and cross-group charts use preloaded data.
    let neg_chart = execute_recipe(
        &Recipe::ContributionChart(ContributionChartRecipe::NegativeHostEffectAll(
            NegativeHostEffectParams::default(),
        )),
        &inputs,
        &store,
        &context("2026-01-04T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        neg_chart.artifact_names(),
        vec![
            DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE,
            "negative_host_effect_all.txt"
        ]
    );
    let cross_chart = execute_recipe(
        &Recipe::ContributionChart(ContributionChartRecipe::CompanyCrossGroup(
            glue_stats::CrossGroupChartParams {
                dpi: 40,
                figsize: (5.0, 3.0),
            },
        )),
        &inputs,
        &store,
        &context("2026-01-05T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        cross_chart.artifact_names(),
        vec![DEFAULT_COMPANY_CROSS_GROUP_FILE, "company_cross_group.txt"]
    );

    // render_all produces all 23 images (22 classes; one per year) + sidecars.
    assert_eq!(ContributionChartKey::ALL.len(), 22);
    let all_recipe = Recipe::ContributionsAll(small_all_options());
    let all = execute_recipe(
        &all_recipe,
        &inputs,
        &store,
        &context("2026-01-06T00:00:00Z", Some(&temp_root)),
    )?;
    let expected_images = vec![
        DEFAULT_COUNTRY_CONTRIBUTIONS_FILE,
        DEFAULT_COUNTRY_CONTRIBUTIONS_TIMELINE_FILE,
        DEFAULT_COUNTRY_OUTCOMES_FILE,
        DEFAULT_COMPANY_OUTCOMES_FILE,
        DEFAULT_CONTRIBUTION_CONCENTRATION_FILE,
        DEFAULT_COUNTRY_SPEC_HEATMAP_FILE,
        DEFAULT_COMPANY_SPEC_HEATMAP_FILE,
        DEFAULT_COUNTRY_WI_HEATMAP_FILE,
        DEFAULT_COMPANY_WI_HEATMAP_FILE,
        DEFAULT_COUNTRY_COOPERATION_FILE,
        DEFAULT_COMPANY_COOPERATION_FILE,
        DEFAULT_REWORK_RATE_FILE,
        "company_lifecycle.png",
        DEFAULT_COMPANY_CROSS_GROUP_FILE,
        DEFAULT_COUNTRY_LEVERAGE_FILE,
        DEFAULT_COUNTRY_LEVERAGE_ZOOM_FILE,
        DEFAULT_HOST_EFFECT_FILE,
        DEFAULT_NEGATIVE_HOST_EFFECT_FILE,
        "company_efficiency.png",
        DEFAULT_PRESENCE_EFFECT_FILE,
        DEFAULT_NEGATIVE_HOST_EFFECT_ALL_FILE,
        "negative_host_effect_all_2024.png",
        "negative_host_effect_all_2025.png",
    ];
    let names: BTreeSet<&str> = all.artifact_names().into_iter().collect();
    for image in &expected_images {
        assert!(names.contains(image), "missing render_all image {image}");
        let bytes = store.read_artifact_bytes(all.run_id(), image, true)?;
        assert_image_bytes(image, &bytes);
        let sidecar_name = format!(
            "{}.txt",
            image.trim_end_matches(".png").trim_end_matches(".gif")
        );
        assert!(
            names.contains(sidecar_name.as_str()),
            "missing {sidecar_name}"
        );
        let class = if image.starts_with("negative_host_effect_all_20") {
            "negative_host_effect_all_by_year"
        } else if image.ends_with(".gif") {
            "country_contributions_timeline"
        } else {
            image.trim_end_matches(".png")
        };
        let kind = if image.ends_with(".gif") {
            "animation_timeline"
        } else {
            "static_chart"
        };
        verify_sidecar_header(
            &store,
            all.run_id(),
            &sidecar_name,
            class,
            kind,
            image,
            contribution_chart_description(class),
        )?;
    }
    assert_eq!(all.artifacts.len(), expected_images.len() * 2);
    assert_manifest_sorted_and_hashed(&store, &all)?;
    assert_no_temp_leftovers(&store, Some(&temp_root))?;

    // Deterministic repeat reuses the exact run and bytes.
    let manifest_bytes = fs::read(store.manifest_path(all.run_id())?)?;
    let repeated = execute_recipe(
        &all_recipe,
        &inputs,
        &store,
        &context("2026-01-07T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(repeated.reused);
    assert_eq!(repeated.run_id(), all.run_id());
    assert_eq!(
        fs::read(store.manifest_path(all.run_id())?)?,
        manifest_bytes
    );
    assert_eq!(repeated.artifacts, all.artifacts);
    assert_no_temp_leftovers(&store, Some(&temp_root))?;

    // Different options create a new immutable run.
    let changed = execute_recipe(
        &Recipe::ContributionsAll(ContributionsAllParams {
            outcomes: glue_stats::OutcomeChartParams {
                top: 3,
                dpi: 40,
                figsize: (5.0, 3.0),
            },
            ..small_all_options()
        }),
        &inputs,
        &store,
        &context("2026-01-08T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(!changed.reused);
    assert_ne!(changed.run_id(), all.run_id());

    // DB/workbook-backed contribution fallback: no preloaded ContributionData.
    let entries = sa3_entries();
    let workbooks = sa3_workbooks();
    let sa3_inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let db_backed = execute_recipe(
        &Recipe::ContributionChart(ContributionChartRecipe::CountryContributions(
            CountryContributionsParams {
                top: 5,
                dpi: 40,
                figsize: (5.0, 3.0),
            },
        )),
        &sa3_inputs,
        &store,
        &context("2026-01-09T00:00:00Z", Some(&temp_root)),
    )?;
    assert_eq!(
        db_backed.artifact_names(),
        vec![
            DEFAULT_COUNTRY_CONTRIBUTIONS_FILE,
            "country_contributions.txt"
        ]
    );
    assert_manifest_sorted_and_hashed(&store, &db_backed)?;
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}

#[test]
fn legacy_import_recipe_reuses_import_semantics() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let source = dir.path().join("legacy-out");
    fs::create_dir_all(source.join("nested"))?;
    fs::write(source.join("chart.png"), b"legacy-png")?;
    fs::write(
        source.join("chart.txt"),
        b"# chart_class: country_pie\n# kind: static_chart\n# description: d\n# image_file: chart.png\n# ---\ncountry,value\nDE,1\n",
    )?;
    fs::write(source.join("nested/table.csv"), b"a,b\n1,2\n")?;
    fs::write(source.join("nested/info.json"), b"{\"ok\":true}\n")?;
    fs::write(source.join("notes.md"), b"# Legacy\n")?;
    fs::write(source.join("ignore.bin"), b"ignored")?;

    let recipe = Recipe::LegacyImport(LegacyImportParams {
        source_dir: source.clone(),
        source_label: Some("legacy-test".to_owned()),
    });
    let inputs = RecipeInputs::new();
    let outcome = execute_recipe(
        &recipe,
        &inputs,
        &store,
        &context("2026-01-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(!outcome.reused);
    assert_eq!(outcome.run.recipe, LEGACY_IMPORT_RECIPE);
    assert_eq!(outcome.run.status, RunStatus::Imported);
    assert_eq!(outcome.run.origin, RunOrigin::Imported);
    assert_eq!(
        outcome.artifact_names(),
        vec![
            "chart.png",
            "chart.txt",
            "nested/info.json",
            "nested/table.csv",
            "notes.md"
        ]
    );
    assert_manifest_sorted_and_hashed(&store, &outcome)?;
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].path, "ignore.bin");
    assert_eq!(outcome.skipped[0].reason, "unsupported_extension");
    assert_eq!(
        store.read_artifact_bytes(outcome.run_id(), "chart.png", true)?,
        b"legacy-png"
    );
    let sidecar = store.verify_sidecar(outcome.run_id(), "chart.txt")?;
    assert_eq!(sidecar.get("chart_class"), Some("country_pie"));
    let txt = outcome
        .artifacts
        .iter()
        .find(|artifact| artifact.name == "chart.txt")
        .unwrap();
    assert_eq!(txt.kind, ArtifactKind::Sidecar);
    assert_eq!(txt.sidecar_for.as_deref(), Some("chart.png"));
    let info = outcome
        .artifacts
        .iter()
        .find(|artifact| artifact.name == "nested/info.json")
        .unwrap();
    assert_eq!(info.kind, ArtifactKind::Json);
    assert_eq!(
        outcome
            .artifacts
            .iter()
            .find(|artifact| artifact.name == "notes.md")
            .unwrap()
            .kind,
        ArtifactKind::Markdown
    );

    let repeated = execute_recipe(
        &recipe,
        &inputs,
        &store,
        &context("2026-02-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(repeated.reused);
    assert_eq!(repeated.run_id(), outcome.run_id());
    assert_eq!(repeated.artifacts, outcome.artifacts);

    fs::write(source.join("new.png"), b"new-png")?;
    let changed = execute_recipe(
        &recipe,
        &inputs,
        &store,
        &context("2026-03-01T00:00:00Z", Some(&temp_root)),
    )?;
    assert!(!changed.reused);
    assert_ne!(changed.run_id(), outcome.run_id());
    assert_eq!(changed.artifacts.len(), 6);
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}

#[test]
fn failure_path_aborts_cleans_and_emits_failed_event() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let empty = ContributionData::default();
    let inputs = RecipeInputs::new().with_contribution_data(&empty);
    let recipe = Recipe::ContributionChart(ContributionChartRecipe::CountryContributions(
        CountryContributionsParams {
            top: 5,
            dpi: 40,
            figsize: (5.0, 3.0),
        },
    ));
    let spec = recipe.to_run_spec()?;
    let expected_run_id = spec.run_id().to_owned();
    let ctx = context("2026-01-01T00:00:00Z", Some(&temp_root))
        .with_error_message("custom render failure");
    let error = execute_recipe(&recipe, &inputs, &store, &ctx).unwrap_err();
    let rendered_error = match &error {
        RecipeError::ExecutionFailed { run_id, source } => {
            assert_eq!(run_id, &expected_run_id);
            assert!(source.to_string().contains("no data"));
            source.to_string()
        }
        other => panic!("unexpected error: {other}"),
    };
    assert!(rendered_error.contains("no data"));
    assert_eq!(store.count_runs()?, 0);
    assert!(store.get_run(&expected_run_id)?.is_none());
    assert!(!store.run_dir(&expected_run_id)?.exists());
    assert!(!store.staging_dir(&expected_run_id)?.exists());
    let events = store.control_store().list_events_after(0, 100)?;
    let failed: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "stats.run.failed")
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].payload["status"], "failed");
    assert_eq!(failed[0].payload["cleaned"], true);
    assert_eq!(failed[0].payload["error"], "custom render failure");
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}

#[test]
fn countries_composite_renders_legacy_suite_and_contributions() -> TestResult {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let (_db_dir, conn) = seeded_db();
    let data = rich_data();
    let attendance = rich_att(&data);
    let cross = cross_rows();
    let negative_all = negative_all_payload();
    let negative_year = negative_by_year();
    let lift = org_lift(&conn, 4, 1)?;
    let mut inputs = RecipeInputs::new().with_db(&conn);
    inputs.contribution_data = Some(&data);
    inputs.attendance_tables = Some(&attendance);
    inputs.cross_group = Some(&cross);
    inputs.negative_host_all = Some(&negative_all);
    inputs.negative_host_all_by_year = Some(&negative_year);
    inputs.org_lift = Some(&lift);

    let recipe = Recipe::Countries(CountriesParams {
        presence: PresenceOption::ConfirmedF2f,
        grain: GrainOption::Quarter,
        ..CountriesParams::default()
    });
    let outcome = execute_recipe(
        &recipe,
        &inputs,
        &store,
        &context("2026-01-01T00:00:00Z", Some(&temp_root)),
    )?;
    let names: BTreeSet<&str> = outcome.artifact_names().into_iter().collect();
    for expected in [
        DEFAULT_COUNTRY_PIE_FILE,
        DEFAULT_ROLES_PIE_FILE,
        "country_attendance_timeline_f2f.png",
        "country_attendance_timeline_f2f_remote.png",
        "country_shares_timeline_f2f.gif",
        "country_shares_timeline_f2f_remote.gif",
        DEFAULT_GROUP_BRIDGES_FILE,
        DEFAULT_ORG_LIFT_FILE,
        DEFAULT_COUNTRY_CONTRIBUTIONS_FILE,
        "negative_host_effect_all_2024.png",
    ] {
        assert!(
            names.contains(expected),
            "missing countries artifact {expected}"
        );
    }
    let gif =
        store.read_artifact_bytes(outcome.run_id(), "country_shares_timeline_f2f.gif", true)?;
    assert_image_bytes("country_shares_timeline_f2f.gif", &gif);
    let png = store.read_artifact_bytes(
        outcome.run_id(),
        "country_attendance_timeline_f2f.png",
        true,
    )?;
    assert_image_bytes("country_attendance_timeline_f2f.png", &png);
    verify_sidecar_header(
        &store,
        outcome.run_id(),
        "country_attendance_timeline_f2f.txt",
        "country_timeline",
        "static_chart",
        "country_attendance_timeline_f2f.png",
        chart_description("country_timeline"),
    )?;
    assert_manifest_sorted_and_hashed(&store, &outcome)?;
    assert_no_temp_leftovers(&store, Some(&temp_root))?;
    Ok(())
}
