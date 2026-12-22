//! Stats resolution policy, normalization, versioned ownership and review
//! workflow tests (P4-03).

use std::collections::BTreeMap;
use std::fs;

use chrono::{DateTime, Utc};
use glue_core::db;
use glue_stats::resolve::{
    apply_review, base_name, candidates, canonical_country, display_name, export_review,
    legacy_map, normalize_name, read_merge_overrides, read_review_decisions, resolve, resolve_v0,
    resolve_v1, seed_key, seed_normalized, Labels, Policy, Presence, Resolution, ResolveError,
    Resolver,
};
use glue_stats::schema::ensure_stats_schema;
use rusqlite::{params, Connection};
use tempfile::tempdir;

type OwnershipSnapshot = (i64, Option<String>, String, f64, String, Option<String>);
type OwnershipFields = (
    Option<String>,
    String,
    f64,
    String,
    Option<String>,
    Option<String>,
);

fn memory_db() -> Connection {
    let mut conn = db::open_in_memory().unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    conn
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn embedded_labels_preserve_policy_sections_and_bucket_order() {
    assert_send_sync::<Resolver>();
    assert_send_sync::<Labels>();
    let labels = Labels::try_embedded().unwrap();
    let resolver = Resolver::embedded();
    let policy: &Policy = resolver.policy();
    assert_eq!(policy, &labels);
    assert_eq!(resolver.labels(), &labels);

    let bucket_names: Vec<&str> = labels
        .country_buckets()
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(bucket_names, vec!["Taiwan", "China", "Korea (Republic of)"]);
    let taiwan = labels.country_bucket("Taiwan").unwrap();
    assert_eq!(
        taiwan,
        &[
            "taiwan".to_owned(),
            "taipei".to_owned(),
            "taiwanese".to_owned(),
            "hsinchu".to_owned()
        ]
    );
    let china = labels.country_bucket("China").unwrap();
    assert!(china.iter().any(|keyword| keyword == "hong kong"));
    assert!(china.iter().any(|keyword| keyword == "china"));

    assert_eq!(
        labels.display_names().get("KOREA (REPUBLIC OF)").unwrap(),
        "Korea (Republic of)"
    );
    assert_eq!(
        labels
            .display_names()
            .get("TAIWAN, PROVINCE OF CHINA")
            .unwrap(),
        "Taiwan"
    );
    assert_eq!(labels.display_names().get("HONG KONG").unwrap(), "China");

    assert_eq!(
        labels.presence(),
        &Presence {
            attendance: "confirmed_f2f".to_owned(),
            series: vec![
                "registered".to_owned(),
                "online".to_owned(),
                "confirmed_f2f".to_owned()
            ],
        }
    );
    assert_eq!(labels.meeting_weights().get("plenary"), Some(&1.0));
    assert_eq!(labels.meeting_weights().get("working_group"), Some(&1.0));
    assert_eq!(labels.meeting_weight("ad_hoc"), Some(0.5));
    assert_eq!(labels.meeting_weight("e_meeting"), Some(0.5));
    assert_eq!(labels.meeting_weight("unknown"), None);

    assert_eq!(labels.color("Taiwan"), Some("#D62728"));
    assert_eq!(labels.color("unresolved"), Some("#000000"));
    assert_eq!(
        labels.colors().get("others").map(String::as_str),
        Some("#B0B0B0")
    );
}

#[test]
fn labels_parse_custom_yaml_with_ordered_duplicate_keys() {
    let yaml = r##"
country_buckets:
  Second:
    - two
  First:
    - one
display_names:
  A: first
  A: second
presence:
  attendance: confirmed_f2f
  series: [one, two]
meeting_weights:
  plenary: 1.0
colors:
  X: "#123456"
"##;
    let labels = Labels::from_yaml_str(yaml).unwrap();
    assert_eq!(
        labels
            .country_buckets()
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["Second", "First"]
    );
    // Duplicate YAML keys use the last value, as Python yaml.safe_load does.
    assert_eq!(
        labels.display_names().get("A").map(String::as_str),
        Some("second")
    );
    assert_eq!(labels.meeting_weight("plenary"), Some(1.0));
    assert_eq!(labels.color("X"), Some("#123456"));
    assert!(Labels::from_yaml_str("country_buckets: [not-a-map]").is_err());
}

#[test]
fn country_policy_matches_legacy_test_cases() {
    let cases = [
        ("MediaTek", "Taiwan"),
        ("Acer", "Taiwan"),
        ("Chunghwa Telecom", "Taiwan"),
        ("Taiwan Mobile", "Taiwan"),
        ("CKH", "China"),
        (
            "Hong Kong Applied Science and Technology Research Institute",
            "China",
        ),
        ("Huawei Technologies Co., Ltd.", "China"),
        ("Samsung Electronics", "Korea (Republic of)"),
        ("SK Telecom", "Korea (Republic of)"),
        ("Ericsson LM", "Sweden"),
        ("Nokia Germany", "Finland"),
    ];
    for (name, expected) in cases {
        let resolved = resolve_v1(name, None);
        assert_eq!(resolved.owner_country.as_deref(), Some(expected), "{name}");
    }

    assert_eq!(
        resolve_v1("MediaTek", Some("TAIWAN"))
            .owner_country
            .as_deref(),
        Some("Taiwan")
    );
    let huawei_france = resolve_v1("Huawei Technologies France", Some("FRANCE"));
    assert_eq!(huawei_france.owner_country.as_deref(), Some("China"));
    assert_eq!(
        huawei_france.registration_country.as_deref(),
        Some("France")
    );
    assert_eq!(
        resolve_v1("Hong Kong Telecom", Some("HONG KONG"))
            .owner_country
            .as_deref(),
        Some("China")
    );
    let unresolved = resolve_v1("Some Brand New Startup", Some("MARS"));
    assert_eq!(unresolved.owner_country, None);
    assert_eq!(unresolved.method, "unresolved");
    assert_eq!(unresolved.confidence, 0.0);
    assert_eq!(unresolved.registration_country.as_deref(), Some("MARS"));
}

#[test]
fn canonical_country_and_display_name_are_exact() {
    assert_eq!(canonical_country(None), None);
    assert_eq!(canonical_country(Some("")), None);
    assert_eq!(canonical_country(Some("  ")), Some(String::new()));
    assert_eq!(canonical_country(Some("TAIWAN")).as_deref(), Some("Taiwan"));
    assert_eq!(
        canonical_country(Some(" TAIWAN, PROVINCE OF CHINA ")).as_deref(),
        Some("Taiwan")
    );
    assert_eq!(
        canonical_country(Some("HONG KONG")).as_deref(),
        Some("China")
    );
    assert_eq!(
        canonical_country(Some("Hong Kong Telecom")).as_deref(),
        Some("China")
    );
    assert_eq!(canonical_country(Some("HK")).as_deref(), Some("China"));
    assert_eq!(
        canonical_country(Some("KOREA (REPUBLIC OF)")).as_deref(),
        Some("Korea (Republic of)")
    );
    assert_eq!(
        canonical_country(Some("GERMANY")).as_deref(),
        Some("Germany")
    );
    assert_eq!(canonical_country(Some("SWEDEN")).as_deref(), Some("Sweden"));
    assert_eq!(canonical_country(Some(" MARS ")).as_deref(), Some("MARS"));
    assert_eq!(canonical_country(Some("mars")).as_deref(), Some("mars"));

    assert_eq!(display_name(None), "unresolved");
    assert_eq!(display_name(Some("")), "unresolved");
    assert_eq!(display_name(Some("UNITED STATES")), "United States");
    assert_eq!(
        display_name(Some("Korea (Republic of)")),
        "Korea (Republic of)"
    );
    assert_eq!(display_name(Some("China")), "China");
    assert_eq!(display_name(Some("MARS")), "MARS");

    let resolver = Resolver::embedded();
    assert_eq!(
        resolver
            .canonical_country(Some("UNITED KINGDOM"))
            .as_deref(),
        Some("United Kingdom")
    );
    assert_eq!(resolver.display_name(Some("SWEDEN")), "Sweden");
}

#[test]
fn entities_normalize_base_candidates_and_stopwords() {
    assert_eq!(
        normalize_name("  Huawei Technologies Co., Ltd. "),
        "huawei technologies co ltd"
    );
    assert_eq!(normalize_name("AT&T"), "at&t");
    assert_eq!(normalize_name("R&D-ITU-T"), "r&d itu t");
    assert_eq!(normalize_name("  Acer   Inc.  "), "acer inc");
    assert_eq!(normalize_name("华为 France"), "france");
    assert_eq!(normalize_name(""), "");
    assert_eq!(normalize_name("!!!"), "");

    assert_eq!(base_name("Nokia Germany"), "nokia");
    assert_eq!(base_name("Nokia"), "nokia");
    assert_eq!(base_name("Qualcomm Incorporated"), "qualcomm");
    assert_eq!(base_name("NEC Corporation"), "nec");
    assert_eq!(base_name("NEC Corporation (ARIB)"), "nec");
    assert_eq!(base_name("Huawei Technologies Co., Ltd."), "huawei");
    assert_eq!(base_name("Samsung Electronics"), "samsung");
    assert_eq!(base_name("BSI (DE)"), "bsi de");
    assert_eq!(base_name("BSI (Germany)"), "bsi");
    assert_eq!(base_name("Oy LM Ericsson AB"), "oy lm ericsson ab");

    assert_eq!(
        candidates("nec corporation arib"),
        vec!["nec corporation arib", "nec arib", "nec"]
    );
    assert_eq!(candidates("nokia germany"), vec!["nokia germany", "nokia"]);
    assert_eq!(
        candidates("sk telecom americas"),
        vec!["sk telecom americas", "sk americas", "sk"]
    );
    assert_eq!(candidates(""), vec![""]);
    assert!(glue_stats::resolve::is_stopword("corporation"));
    assert!(!glue_stats::resolve::is_stopword("communication"));
}

#[test]
fn resolve_v1_methods_confidences_and_registration() {
    let resolver = Resolver::embedded();

    let seed = resolver.resolve_v1("MediaTek", None);
    assert_eq!(
        seed,
        Resolution {
            owner_country: Some("Taiwan".to_owned()),
            method: "seed".to_owned(),
            confidence: 1.0,
            registration_country: None,
        }
    );

    let korea = resolver.resolve_v1("Samsung Electronics", Some("KOREA (REPUBLIC OF)"));
    assert_eq!(korea.owner_country.as_deref(), Some("Korea (Republic of)"));
    assert_eq!(korea.method, "subsidiary");
    assert_eq!(korea.confidence, 0.9);
    assert_eq!(
        korea.registration_country.as_deref(),
        Some("Korea (Republic of)")
    );

    let nec = resolver.resolve_v1("NEC Corporation (ARIB)", None);
    assert_eq!(nec.owner_country.as_deref(), Some("Japan"));
    assert_eq!(nec.method, "subsidiary");
    assert_eq!(nec.confidence, 0.9);

    // starts_with(key + " "): no token-prefix candidate matches first.
    let sk = resolver.resolve_v1("SK Telecom Americas", None);
    assert_eq!(sk.owner_country.as_deref(), Some("Korea (Republic of)"));
    assert_eq!(sk.method, "subsidiary");
    assert_eq!(sk.confidence, 0.9);
    let china_mobile = resolver.resolve_v1("China Mobile Research Institute", None);
    assert_eq!(china_mobile.owner_country.as_deref(), Some("China"));
    assert_eq!(china_mobile.method, "subsidiary");
    assert_eq!(china_mobile.confidence, 0.9);

    let geographic = resolver.resolve_v1(
        "Hong Kong Applied Science and Technology Research Institute",
        None,
    );
    assert_eq!(geographic.owner_country.as_deref(), Some("China"));
    assert_eq!(geographic.method, "geographic");
    assert_eq!(geographic.confidence, 0.6);

    // Country buckets are checked in YAML order: Taiwan before China.
    let order = resolver.resolve_v1("Taiwan China Startup", None);
    assert_eq!(order.owner_country.as_deref(), Some("Taiwan"));
    assert_eq!(order.method, "geographic");

    let seoul = resolver.resolve_v1("Seoul Quantum Research", None);
    assert_eq!(seoul.owner_country.as_deref(), Some("Korea (Republic of)"));
    assert_eq!(seoul.method, "geographic");
    assert_eq!(seoul.confidence, 0.6);

    let unresolved = resolver.resolve_v1("Some Brand New Startup", Some("MARS"));
    assert_eq!(unresolved.owner_country, None);
    assert_eq!(unresolved.method, "unresolved");
    assert_eq!(unresolved.confidence, 0.0);
    assert_eq!(unresolved.registration_country.as_deref(), Some("MARS"));
    assert!(unresolved.is_unresolved());

    assert_eq!(
        resolve(1, "Huawei Technologies France", Some("FRANCE")).unwrap(),
        resolver.resolve_v1("Huawei Technologies France", Some("FRANCE"))
    );
    assert_eq!(
        resolve(0, "AT&T", Some("FRANCE")).unwrap(),
        resolver.resolve_v0("AT&T", Some("FRANCE"))
    );
    assert!(matches!(
        resolve(2, "Acer", None),
        Err(ResolveError::UnsupportedVersion { version: 2 })
    ));
}

#[test]
fn resolve_v0_uses_raw_legacy_lookup_then_portal_fallback() {
    let at_t = resolve_v0("AT&T", Some("FRANCE"));
    assert_eq!(
        at_t,
        Resolution {
            owner_country: Some("United States".to_owned()),
            method: "legacy_csv".to_owned(),
            confidence: 1.0,
            registration_country: Some("France".to_owned()),
        }
    );
    let belgian = resolve_v0("AT&T GNS Belgium SPRL", Some("BELGIUM"));
    assert_eq!(belgian.owner_country.as_deref(), Some("United States"));
    assert_eq!(belgian.method, "legacy_csv");
    assert_eq!(belgian.confidence, 1.0);
    assert_eq!(belgian.registration_country.as_deref(), Some("Belgium"));

    // Legacy keys are raw canonical names, not normalized names.
    let lower = resolve_v0("at&t", Some("FRANCE"));
    assert_eq!(lower.owner_country.as_deref(), Some("France"));
    assert_eq!(lower.method, "portal_country");
    assert_eq!(lower.confidence, 0.5);

    let fallback = resolve_v0("Not In Legacy", Some("SWEDEN"));
    assert_eq!(fallback.owner_country.as_deref(), Some("Sweden"));
    assert_eq!(fallback.method, "portal_country");
    assert_eq!(fallback.confidence, 0.5);
    assert_eq!(fallback.registration_country.as_deref(), Some("Sweden"));

    let taiwan = resolve_v0("Not In Legacy", Some("TAIWAN"));
    assert_eq!(taiwan.owner_country.as_deref(), Some("Taiwan"));
    assert_eq!(taiwan.registration_country.as_deref(), Some("Taiwan"));

    let none = resolve_v0("Not In Legacy", None);
    assert_eq!(none.owner_country, None);
    assert_eq!(none.method, "portal_country");
    assert_eq!(none.confidence, 0.5);
    assert_eq!(none.registration_country, None);

    assert_eq!(
        legacy_map().get("AT&T").map(String::as_str),
        Some("UNITED STATES")
    );
    assert!(!legacy_map().contains_key("Organization Name"));
    assert_eq!(
        seed_normalized().get("mediatek").map(String::as_str),
        Some("Taiwan")
    );
}

#[test]
fn seed_key_collapses_variants_and_handles_unknowns() {
    assert_eq!(seed_key("NEC").as_deref(), Some("nec"));
    assert_eq!(seed_key("NEC Corporation").as_deref(), Some("nec"));
    assert_eq!(seed_key("NEC Corporation (ARIB)").as_deref(), Some("nec"));

    assert_eq!(seed_key("BSI").as_deref(), Some("bsi"));
    assert_eq!(seed_key("BSI (DE)").as_deref(), Some("bsi de"));
    assert_eq!(seed_key("BSI(DE)").as_deref(), Some("bsi de"));
    assert_eq!(seed_key("BSI (Germany)").as_deref(), Some("bsi germany"));
    assert_eq!(
        seed_key("Federal Office for Information Security (BSI)").as_deref(),
        Some("federal office for information security bsi")
    );

    assert_eq!(seed_key("Nokia").as_deref(), Some("nokia"));
    assert_eq!(seed_key("Nokia Germany").as_deref(), Some("nokia"));
    assert_eq!(seed_key("Qualcomm").as_deref(), Some("qualcomm"));
    assert_eq!(
        seed_key("Qualcomm Incorporated").as_deref(),
        Some("qualcomm")
    );
    assert_eq!(seed_key("TELUS").as_deref(), Some("telus"));
    assert_eq!(seed_key("Telus Communications").as_deref(), Some("telus"));

    assert_eq!(seed_key("Ericsson LM").as_deref(), Some("ericsson"));
    assert_eq!(seed_key("Oy LM Ericsson AB").as_deref(), Some("ericsson"));
    assert_eq!(
        seed_key("China Mobile Research Institute").as_deref(),
        Some("china mobile")
    );

    assert_eq!(
        seed_key("Huawei Technologies Co., Ltd.").as_deref(),
        Some("huawei")
    );
    assert_eq!(seed_key("HiSilicon").as_deref(), Some("hisilicon"));
    assert_ne!(seed_key("Huawei"), seed_key("HiSilicon"));

    assert_eq!(seed_key("Acme Widgets Technologies"), None);
    assert_eq!(seed_key(""), None);
    assert_eq!(seed_key("!!!"), None);
}

#[test]
fn resolver_overrides_reload_and_merge_shadow_seed_policy() {
    let dir = tempdir().unwrap();
    let overrides = dir.path().join("resolution").join("overrides.csv");
    let mut resolver = Resolver::new(Some(&overrides)).unwrap();
    // Missing overrides file starts empty.
    assert_eq!(
        resolver.resolve_v1("Nokia Germany", None).method,
        "subsidiary"
    );

    fs::create_dir_all(overrides.parent().unwrap()).unwrap();
    fs::write(
        &overrides,
        "name,country,source\nNokia Germany,United States,review\n\
         Acme Widgets Technologies,TAIWAN,curated\n",
    )
    .unwrap();
    resolver.reload_overrides().unwrap();

    let nokia = resolver.resolve_v1("NOKIA GERMANY", Some("FINLAND"));
    assert_eq!(nokia.owner_country.as_deref(), Some("United States"));
    assert_eq!(nokia.method, "review");
    assert_eq!(nokia.confidence, 1.0);
    assert_eq!(nokia.registration_country.as_deref(), Some("Finland"));
    assert_eq!(
        resolver.resolve_v0("Some Brand New Startup", None).method,
        "portal_country"
    );

    let acme = resolver.resolve_v1("Acme Widgets Technologies", None);
    assert_eq!(acme.owner_country.as_deref(), Some("Taiwan"));
    assert_eq!(acme.method, "review");
    assert_eq!(seed_key("Nokia Germany").as_deref(), Some("nokia"));
    // Override keys are normalized and take precedence in seed_key.
    assert_eq!(
        resolver.seed_key("Nokia Germany").as_deref(),
        Some("nokia germany")
    );
    assert_eq!(
        resolver.seed_key("Acme Widgets Technologies").as_deref(),
        Some("acme widgets technologies")
    );
    // Clone has an independent overrides snapshot, not shared mutable state.
    let clone = resolver.clone();

    fs::write(
        &overrides,
        "name,country,source\nNokia Germany,Japan,review\n\
         MediaTek,Sweden,review\n",
    )
    .unwrap();
    resolver.reload_overrides().unwrap();

    assert_eq!(
        resolver
            .resolve_v1("Nokia Germany", None)
            .owner_country
            .as_deref(),
        Some("Japan")
    );
    assert_eq!(
        resolver
            .resolve_v1("MediaTek", None)
            .owner_country
            .as_deref(),
        Some("Sweden")
    );
    assert_eq!(resolver.resolve_v1("MediaTek", None).method, "review");
    assert_eq!(
        resolver
            .resolve_v1("Acme Widgets Technologies", None)
            .method,
        "unresolved"
    );
    // Older clone retained the previous snapshot.
    assert_eq!(
        clone
            .resolve_v1("Nokia Germany", None)
            .owner_country
            .as_deref(),
        Some("United States")
    );
    assert_eq!(
        clone.resolve_v1("MediaTek", None).owner_country.as_deref(),
        Some("Taiwan")
    );
}

#[test]
fn malformed_overrides_return_typed_errors_without_panicking() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("overrides.csv");
    fs::write(&path, "foo,bar\nx,y\n").unwrap();
    assert!(matches!(
        Resolver::new(Some(&path)),
        Err(ResolveError::CsvColumn { .. })
    ));

    fs::write(&path, b"name,country\n\xff\xfe,bad\n").unwrap();
    assert!(matches!(
        Resolver::new(Some(&path)),
        Err(ResolveError::Io { .. }) | Err(ResolveError::Csv { .. })
    ));

    // Empty overrides file behaves as no overrides.
    fs::write(&path, "").unwrap();
    let resolver = Resolver::new(Some(&path)).unwrap();
    assert_eq!(resolver.resolve_v1("Acer", None).method, "seed");
}

fn seed_db(conn: &Connection) {
    let orgs = [
        (1, "Zeta Unknown", Some("MARS")),
        (2, "Alpha Unknown", Some("TAIWAN")),
        (3, "Huawei Technologies France", Some("FRANCE")),
        (4, "Some Brand New Startup", None),
        (5, "Version Two Unknown", Some("FRANCE")),
        (6, "MediaTek", None),
    ];
    for (org_id, name, registration) in orgs {
        conn.execute(
            "INSERT INTO org (org_id, canonical_name, kind) VALUES (?1, ?2, 'company')",
            params![org_id, name],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO org_ownership (org_id, version, registration_country, owner_country, \
             method, confidence, decided_at, decided_by) VALUES (?1, 1, ?2, NULL, 'unresolved', \
             0.0, '2026-01-01T00:00:00+00:00', 'seed')",
            params![org_id, registration],
        )
        .unwrap();
    }
    // Simulate stale/incorrect pre-existing resolution for org 3, and version 2.
    conn.execute(
        "UPDATE org_ownership SET owner_country='Sweden', method='seed', confidence=1.0, \
         decided_by='curated' WHERE org_id=3 AND version=1",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO org_ownership (org_id, version, registration_country, owner_country, \
         method, confidence, decided_at, decided_by) VALUES (1, 2, 'MARS', 'Sweden', 'seed', \
         1.0, '2026-02-02T00:00:00+00:00', 'legacy')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO org_ownership (org_id, version, registration_country, owner_country, \
         method, confidence, decided_at, decided_by) VALUES (5, 2, 'FRANCE', NULL, \
         'unresolved', 0.0, '2026-02-02T00:00:00+00:00', 'legacy')",
        [],
    )
    .unwrap();

    let attendance: &[(i64, i64)] = &[
        (101, 1),
        (102, 1),
        (103, 1),
        (201, 2),
        (202, 2),
        (203, 2),
        (301, 3),
        (302, 3),
        (303, 3),
        (304, 3),
        (305, 3),
        (501, 5),
        (502, 5),
        (601, 6),
    ];
    for (participant_id, org_id) in attendance {
        conn.execute(
            "INSERT INTO attendance (participant_id, person_id, meeting_id, hiring_org_id, \
             resolution_version) VALUES (?1, ?1, 1, ?2, 1)",
            params![participant_id, org_id],
        )
        .unwrap();
    }
}

#[test]
fn export_review_writes_unresolved_rows_ordered_and_filters_version_attendance() {
    let dir = tempdir().unwrap();
    let conn = memory_db();
    seed_db(&conn);

    let out = dir.path().join("nested").join("review.csv");
    let count = export_review(&conn, &out, 1, 1).unwrap();
    assert_eq!(count, 4);
    let content = fs::read_to_string(&out).unwrap();
    assert_eq!(
        content,
        "org_id,name,attendance,registration_country,country,note\r\n\
         2,Alpha Unknown,3,TAIWAN,,\r\n\
         1,Zeta Unknown,3,MARS,,\r\n\
         5,Version Two Unknown,2,FRANCE,,\r\n\
         6,MediaTek,1,,,\r\n"
    );

    let all = dir.path().join("all.csv");
    assert_eq!(export_review(&conn, &all, 1, 0).unwrap(), 5);
    assert!(fs::read_to_string(&all)
        .unwrap()
        .contains("4,Some Brand New Startup,0,,,\r\n"));

    let filtered = dir.path().join("filtered.csv");
    assert_eq!(export_review(&conn, &filtered, 1, 3).unwrap(), 2);
    let content = fs::read_to_string(&filtered).unwrap();
    assert!(content.contains("2,Alpha Unknown,3,TAIWAN,,\r\n"));
    assert!(content.contains("1,Zeta Unknown,3,MARS,,\r\n"));
    assert!(!content.contains("Some Brand New Startup"));

    let version_two = dir.path().join("v2.csv");
    assert_eq!(export_review(&conn, &version_two, 2, 1).unwrap(), 1);
    let content = fs::read_to_string(&version_two).unwrap();
    assert_eq!(
        content,
        "org_id,name,attendance,registration_country,country,note\r\n\
         5,Version Two Unknown,2,FRANCE,,\r\n"
    );

    let empty_conn = Connection::open_in_memory().unwrap();
    assert!(matches!(
        export_review(&empty_conn, dir.path().join("missing.csv"), 1, 1),
        Err(ResolveError::Schema(_))
    ));
}

#[test]
fn read_merge_overrides_merges_sorted_and_preserves_existing_names() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("overrides.csv");
    fs::write(
        &path,
        "name,country,source\nExisting Co,India,curated\nZeta Unknown,old,review\n",
    )
    .unwrap();
    let mut decisions = BTreeMap::new();
    decisions.insert("Zeta Unknown".to_owned(), "Sweden".to_owned());
    decisions.insert("Alpha Unknown".to_owned(), "TAIWAN".to_owned());

    assert_eq!(read_merge_overrides(&path, &decisions).unwrap(), 2);
    let content = fs::read_to_string(&path).unwrap();
    assert_eq!(
        content,
        "name,country,source\r\n\
         Alpha Unknown,TAIWAN,review\r\n\
         Existing Co,India,review\r\n\
         Zeta Unknown,Sweden,review\r\n"
    );
}

#[test]
fn read_review_decisions_trims_countries_and_ignores_empty_rows() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("review.csv");
    fs::write(
        &input,
        "org_id,name,attendance,registration_country,country,note\n\
         1,Zeta Unknown,3,MARS,  Sweden  ,ok\n\
         4,Low Attendee,0,,   ,skip\n\
         5,,1,,China,no-name\n\
         1,Zeta Unknown,3,MARS,Germany,last-wins\n",
    )
    .unwrap();
    let decisions = read_review_decisions(&input).unwrap();
    assert_eq!(
        decisions.into_iter().collect::<Vec<_>>(),
        vec![("Zeta Unknown".to_owned(), "Germany".to_owned())]
    );

    let missing_columns = dir.path().join("bad.csv");
    fs::write(&missing_columns, "foo,bar\n1,2\n").unwrap();
    assert!(read_review_decisions(&missing_columns).unwrap().is_empty());
}

#[test]
fn apply_review_merges_reloads_re_resolves_all_target_version_orgs() {
    let dir = tempdir().unwrap();
    let conn = memory_db();
    seed_db(&conn);
    let overrides = dir.path().join("resolution").join("overrides.csv");
    fs::create_dir_all(overrides.parent().unwrap()).unwrap();
    fs::write(
        &overrides,
        "name,country,source\nExisting Co,India,curated\nZeta Unknown,old,review\n",
    )
    .unwrap();
    let input = dir.path().join("review.csv");
    fs::write(
        &input,
        "org_id,name,attendance,registration_country,country,note\n\
         1,Zeta Unknown,3,MARS,Sweden,decision\n\
         2,Alpha Unknown,3,TAIWAN,  TAIWAN  ,decision\n\
         4,Some Brand New Startup,0,,   ,skipped\n",
    )
    .unwrap();
    let now = DateTime::<Utc>::from_timestamp(1_700_000_000, 123_456_000).unwrap();
    let count = apply_review(&conn, &input, &overrides, 1, Some(now)).unwrap();
    assert_eq!(count, 2);

    let overrides_content = fs::read_to_string(&overrides).unwrap();
    assert_eq!(
        overrides_content,
        "name,country,source\r\n\
         Alpha Unknown,TAIWAN,review\r\n\
         Existing Co,India,review\r\n\
         Zeta Unknown,Sweden,review\r\n"
    );

    let expected_time = "2023-11-14T22:13:20.123456+00:00";
    let row = |org_id: i64, version: i64| -> OwnershipFields {
        conn.query_row(
            "SELECT owner_country, method, confidence, decided_at, decided_by, registration_country \
             FROM org_ownership WHERE org_id=?1 AND version=?2",
            params![org_id, version],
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
        .unwrap()
    };

    // Decisions win for both unresolved orgs.
    let zeta = row(1, 1);
    assert_eq!(zeta.0.as_deref(), Some("Sweden"));
    assert_eq!(zeta.1, "review");
    assert_eq!(zeta.2, 1.0);
    assert_eq!(zeta.3, expected_time);
    assert_eq!(zeta.4.as_deref(), Some("review"));
    assert_eq!(zeta.5.as_deref(), Some("MARS"));

    let alpha = row(2, 1);
    assert_eq!(alpha.0.as_deref(), Some("Taiwan"));
    assert_eq!(alpha.1, "review");
    assert_eq!(alpha.2, 1.0);
    assert_eq!(alpha.3, expected_time);
    assert_eq!(alpha.4.as_deref(), Some("review"));
    assert_eq!(alpha.5.as_deref(), Some("TAIWAN"));

    // Every org in the target version is re-resolved, not only unresolved ones.
    let huawei = row(3, 1);
    assert_eq!(huawei.0.as_deref(), Some("China"));
    assert_eq!(huawei.1, "subsidiary");
    assert_eq!(huawei.2, 0.9);
    assert_eq!(huawei.3, expected_time);
    assert_eq!(huawei.4.as_deref(), Some("review"));
    assert_eq!(huawei.5.as_deref(), Some("FRANCE"));

    let startup = row(4, 1);
    assert_eq!(startup.0, None);
    assert_eq!(startup.1, "unresolved");
    assert_eq!(startup.2, 0.0);
    assert_eq!(startup.3, expected_time);
    assert_eq!(startup.4.as_deref(), Some("review"));
    assert_eq!(startup.5, None);

    let mediatek = row(6, 1);
    assert_eq!(mediatek.0.as_deref(), Some("Taiwan"));
    assert_eq!(mediatek.1, "seed");
    assert_eq!(mediatek.2, 1.0);
    assert_eq!(mediatek.4.as_deref(), Some("review"));

    // Other versions are untouched.
    let v2_org1 = row(1, 2);
    assert_eq!(
        v2_org1,
        (
            Some("Sweden".to_owned()),
            "seed".to_owned(),
            1.0,
            "2026-02-02T00:00:00+00:00".to_owned(),
            Some("legacy".to_owned()),
            Some("MARS".to_owned()),
        )
    );
    let v2_org5 = row(5, 2);
    assert_eq!(
        v2_org5,
        (
            None,
            "unresolved".to_owned(),
            0.0,
            "2026-02-02T00:00:00+00:00".to_owned(),
            Some("legacy".to_owned()),
            Some("FRANCE".to_owned()),
        )
    );
}

#[test]
fn apply_review_with_no_decisions_is_a_noop() {
    let dir = tempdir().unwrap();
    let conn = memory_db();
    seed_db(&conn);
    let overrides = dir.path().join("overrides.csv");
    let original_overrides = "name,country,source\nExisting Co,India,curated\n";
    fs::write(&overrides, original_overrides).unwrap();
    let input = dir.path().join("review.csv");
    fs::write(
        &input,
        "org_id,name,attendance,registration_country,country,note\n\
         1,Zeta Unknown,3,MARS,   ,\n",
    )
    .unwrap();

    let before: Vec<OwnershipSnapshot> = {
        let mut stmt = conn
            .prepare(
                "SELECT org_id, owner_country, method, confidence, decided_at, decided_by \
                 FROM org_ownership ORDER BY org_id, version",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };

    assert_eq!(apply_review(&conn, &input, &overrides, 1, None).unwrap(), 0);
    assert_eq!(fs::read_to_string(&overrides).unwrap(), original_overrides);
    let after: Vec<OwnershipSnapshot> = {
        let mut stmt = conn
            .prepare(
                "SELECT org_id, owner_country, method, confidence, decided_at, decided_by \
                 FROM org_ownership ORDER BY org_id, version",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    assert_eq!(before, after);

    let missing = dir.path().join("missing-review.csv");
    assert!(matches!(
        apply_review(&conn, &missing, &overrides, 1, None),
        Err(ResolveError::Io { .. })
    ));
}

#[test]
fn workflow_helpers_export_and_reject_bad_override_csv() {
    let dir = tempdir().unwrap();
    let conn = memory_db();
    seed_db(&conn);
    // Relative output file created in the current directory would pollute the
    // workspace, so use a tempdir path without a parent component.
    let out = dir.path().join("review.csv");
    assert_eq!(export_review(&conn, &out, 1, 1).unwrap(), 4);

    let bad = dir.path().join("bad-overrides.csv");
    fs::write(&bad, "wrong,header\nfoo,bar\n").unwrap();
    let mut decisions = BTreeMap::new();
    decisions.insert("Zeta Unknown".to_owned(), "Sweden".to_owned());
    assert!(matches!(
        read_merge_overrides(&bad, &decisions),
        Err(ResolveError::CsvColumn { .. })
    ));
}
