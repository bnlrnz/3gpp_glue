//! TDoc Source splitting, institution/company classification and company
//! grouping key tests (P4-04), ported from
//! `gpp_stats/tests/test_source_bridge.py`.

use glue_stats::resolve::source_bridge::{
    classify_part, company_key, resolve_sources, split_sources, split_sources_str, OrgInfo,
    FUNCTIONAL_RE, GEOGRAPHIC_FRAGMENTS, GROUP_ALIASES, GROUP_CODE_RE, INSTITUTION_NAMES,
    INSTITUTION_PREFIXES, KIND_COMPANY, KIND_INSTITUTION, LEGAL_SUFFIX_TOKENS, METHOD_INSTITUTION,
    TDOC_JUNK_RE,
};

fn as_strs(parts: &[String]) -> Vec<&str> {
    parts.iter().map(String::as_str).collect()
}

// --- split_sources -------------------------------------------------------

#[test]
fn split_sources_cases() {
    let cases: &[(Option<&str>, &[&str])] = &[
        (Some("Huawei, HiSilicon"), &["Huawei", "HiSilicon"]),
        (
            Some("Nokia, Nokia Shanghai Bell"),
            &["Nokia", "Nokia Shanghai Bell"],
        ),
        (
            Some("BSI (DE), Deutsche Telekom"),
            &["BSI (DE)", "Deutsche Telekom"],
        ),
        (Some("Huawei; HiSilicon"), &["Huawei", "HiSilicon"]),
        (
            Some("Huawei;HiSilicon; ZTE"),
            &["Huawei", "HiSilicon", "ZTE"],
        ),
        // Legal-suffix commas are not separators.
        (
            Some("vivo Mobile Communication Co., Ltd."),
            &["vivo Mobile Communication Co., Ltd."],
        ),
        (Some("Qualcomm Incorporated"), &["Qualcomm Incorporated"]),
        (Some("Some Corp., Inc."), &["Some Corp., Inc."]),
        (Some("Acme GmbH"), &["Acme GmbH"]),
        (Some("Foo Ltd., Bar Inc."), &["Foo Ltd.", "Bar Inc."]),
        (Some("Huawei"), &["Huawei"]),
        (Some(""), &[]),
        (Some("   "), &[]),
        (None, &[]),
    ];
    for &(raw, expected) in cases {
        let actual = split_sources(raw);
        assert_eq!(as_strs(&actual), expected, "raw={raw:?}");
    }
}

// --- classify_part / resolve_sources ------------------------------------

#[test]
fn huawei_hisilicon_two_china_companies() {
    let infos = resolve_sources(Some("Huawei, HiSilicon"));
    let raws: Vec<&str> = infos.iter().map(|info| info.raw.as_str()).collect();
    assert_eq!(raws, ["Huawei", "HiSilicon"]);
    assert!(infos.iter().all(|info| info.kind == "company"));
    assert!(infos
        .iter()
        .all(|info| info.country.as_deref() == Some("China")));
    let weights: Vec<f64> = infos.iter().map(|info| info.weight).collect();
    assert_eq!(weights, [0.5, 0.5]);
    assert_eq!(infos[1].canonical, "HiSilicon");
}

#[test]
fn single_part_weight_is_one() {
    let infos = resolve_sources(Some("Huawei"));
    let info = &infos[0];
    assert_eq!(info.weight, 1.0);
    assert_eq!(info.country.as_deref(), Some("China"));
    assert_eq!(info.method, "seed");
}

#[test]
fn bsi_variants_are_german_companies() {
    for raw in [
        "BSI",
        "BSI(DE)",
        "BSI (DE)",
        "BSI (Germany)",
        "Federal Office for Information Security (BSI)",
    ] {
        let info = classify_part(raw);
        assert_eq!(info.kind, "company", "raw={raw}");
        assert_eq!(info.country.as_deref(), Some("Germany"), "raw={raw}");
    }
}

#[test]
fn bsi_de_and_deutsche_telekom_both_germany() {
    let infos = resolve_sources(Some("BSI (DE), Deutsche Telekom"));
    let countries: Vec<Option<&str>> = infos.iter().map(|info| info.country.as_deref()).collect();
    assert_eq!(countries, [Some("Germany"), Some("Germany")]);
    assert!(infos.iter().all(|info| info.kind == "company"));
}

#[test]
fn deutsche_telekom_germany() {
    let info = classify_part("Deutsche Telekom");
    assert_eq!(info.kind, "company");
    assert_eq!(info.country.as_deref(), Some("Germany"));
}

#[test]
fn telekom_deutschland_germany() {
    let info = classify_part("Telekom Deutschland GmbH");
    assert_eq!(info.kind, "company");
    assert_eq!(info.country.as_deref(), Some("Germany"));
}

#[test]
fn iit_bombay_india() {
    let info = classify_part("IIT Bombay");
    assert_eq!(info.kind, "company");
    assert_eq!(info.country.as_deref(), Some("India"));
}

#[test]
fn new_seed_entries() {
    for (raw, country) in [
        ("MITRE", "United States"),
        ("MITRE Corporation", "United States"),
        ("NCSC", "United Kingdom"),
    ] {
        let info = classify_part(raw);
        assert_eq!(info.kind, "company", "raw={raw}");
        assert_eq!(info.country.as_deref(), Some(country), "raw={raw}");
    }
}

#[test]
fn functional_roles_are_institutions() {
    for raw in [
        "SA WG3 Chair",
        "WG Chair",
        "SA3",
        "RAN2",
        "CT1",
        "TSG SA",
        "Vice-Chair",
        "Secretary",
    ] {
        let info = classify_part(raw);
        assert_eq!(info.kind, "institution", "raw={raw}");
        assert_eq!(info.country, None, "raw={raw}");
        assert_eq!(info.method, "institution", "raw={raw}");
    }
}

#[test]
fn known_sdons_are_institutions() {
    for raw in [
        "MCC",
        "Mobile Competence Centre",
        "ETSI",
        "GSMA",
        "ITU-T",
        "3GPP",
    ] {
        let info = classify_part(raw);
        assert_eq!(info.kind, "institution", "raw={raw}");
        assert_eq!(info.country, None, "raw={raw}");
    }
}

#[test]
fn mcc_and_sa_wg3_chair_institutional_country_none() {
    for raw in ["MCC", "SA WG3 Chair"] {
        let info = classify_part(raw);
        assert_eq!(info.kind, "institution", "raw={raw}");
        assert_eq!(info.country, None, "raw={raw}");
    }
}

#[test]
fn legal_comma_company_classifies() {
    let info = classify_part("vivo Mobile Communication Co., Ltd.");
    assert_eq!(info.kind, "company");
    assert_eq!(info.country.as_deref(), Some("China"));
}

#[test]
fn resolve_sources_empty() {
    assert_eq!(resolve_sources(Some("")), Vec::<OrgInfo>::new());
    assert_eq!(resolve_sources(None), Vec::<OrgInfo>::new());
}

#[test]
fn classify_empty_part() {
    let info = classify_part("");
    assert_eq!(info.country, None);
    assert_eq!(info.method, "unresolved");
    assert_eq!(info.weight, 1.0);
}

// --- company_key ----------------------------------------------------------

#[test]
fn company_key_huawei_hisilicon_separate_entities() {
    let parts = split_sources(Some("Huawei, HiSilicon"));
    let keys: Vec<String> = parts.iter().map(|part| company_key(part)).collect();
    assert_eq!(keys, ["huawei", "hisilicon"]);
}

#[test]
fn company_key_huawei_variants() {
    assert_eq!(
        company_key("HUAWEI TECHNOLOGIES Co. Ltd."),
        company_key("Huawei")
    );
    assert_eq!(company_key("Huawei"), "huawei");
    assert_eq!(company_key("HiSilicon"), "hisilicon");
}

#[test]
fn company_key_ericsson_variants() {
    assert_eq!(company_key("Ericsson LM"), "ericsson");
    assert_eq!(company_key("Ericsson"), "ericsson");
    assert_eq!(company_key("Oy LM Ericsson AB"), "ericsson");
    assert_eq!(company_key("LM Ericsson"), "ericsson");
}

#[test]
fn company_key_nokia_variants() {
    assert_eq!(company_key("Nokia Germany"), company_key("Nokia"));
    assert_eq!(company_key("Nokia"), "nokia");
}

#[test]
fn company_key_bsi_variants() {
    assert_eq!(company_key("BSI (DE)"), "bsi");
    assert_eq!(company_key("BSI"), "bsi");
    assert_eq!(company_key("BSI(DE)"), "bsi");
    assert_eq!(company_key("BSI (Germany)"), "bsi");
    assert_eq!(
        company_key("Federal Office for Information Security (BSI)"),
        company_key("BSI (DE)")
    );
    assert_eq!(
        company_key("Federal Office for Information Security (BSI)"),
        company_key("BSI")
    );
}

#[test]
fn company_key_unknown_falls_back_to_base_name() {
    assert_eq!(company_key("Acme Widgets Technologies"), "acme widgets");
    assert_eq!(company_key(""), "");
}

#[test]
fn company_key_matches_source_and_portal_styles() {
    // TDoc Source style vs portal attendance style for the same company.
    assert_eq!(
        company_key("HUAWEI TECHNOLOGIES Co. Ltd."),
        company_key("Huawei")
    );
    assert_eq!(company_key("Oy LM Ericsson AB"), company_key("Ericsson LM"));
    assert_eq!(company_key("Nokia Germany"), company_key("Nokia"));
}

#[test]
fn split_sources_geographic_fragment_merges() {
    assert_eq!(
        as_strs(&split_sources(Some(
            "InterDigital, Europe, Ltd., LG Electronics"
        ))),
        ["InterDigital, Europe, Ltd.", "LG Electronics"]
    );
}

#[test]
fn split_sources_bracket_annotations() {
    assert_eq!(
        as_strs(&split_sources(Some(
            "Ericsson [was: Ericsson, Nokia], BSI (DE)"
        ))),
        ["Ericsson", "BSI (DE)"]
    );
    assert_eq!(
        as_strs(&split_sources(Some("[OPPO, CATT], vivo"))),
        ["OPPO", "CATT", "vivo"]
    );
}

#[test]
fn split_sources_rapporteur_unwrapped() {
    assert_eq!(
        as_strs(&split_sources(Some("Rapporteur (Orange), Nokia"))),
        ["Orange", "Nokia"]
    );
    assert_eq!(
        as_strs(&split_sources(Some(
            "Motorola Mobility [Rapporteur], Ericsson"
        ))),
        ["Motorola Mobility", "Ericsson"]
    );
}

#[test]
fn tdoc_number_source_is_institution() {
    assert_eq!(classify_part("C4-224418").kind, "institution");
    assert_eq!(classify_part("S2-2306210").kind, "institution");
    assert_eq!(classify_part("not treated").kind, "institution");
    assert_eq!(classify_part("SA3-LI").kind, "institution");
    assert_eq!(classify_part("IETF").kind, "institution");
}

#[test]
fn company_key_classification_pass_aliases() {
    assert_eq!(company_key("China Telecommunications"), "china telecom");
    assert_eq!(company_key("China Telecom"), "china telecom");
    assert_eq!(company_key("China Telecomunication Corp."), "china telecom");
    assert_eq!(company_key("DOCOMO Communications Lab."), "ntt docomo");
    assert_eq!(company_key("DoCoMo"), "ntt docomo");
    assert_eq!(company_key("PML"), "purple mountain laboratories");
    assert_eq!(company_key("Home Offi"), "home office");
    assert_eq!(company_key("TIM"), "telecom italia");
    assert_eq!(company_key("Telecom Italia Mobile"), "telecom italia");
}

#[test]
fn classification_pass_countries() {
    assert_eq!(
        resolve_sources(Some("Vaan Megam"))[0].country.as_deref(),
        Some("India")
    );
    assert_eq!(
        resolve_sources(Some("Montsecure GmbH"))[0]
            .country
            .as_deref(),
        Some("Germany")
    );
    assert_eq!(
        resolve_sources(Some("NDRE"))[0].country.as_deref(),
        Some("Norway")
    );
    assert_eq!(
        resolve_sources(Some("ST Engineering iDirect"))[0]
            .country
            .as_deref(),
        Some("United States")
    );
    assert_eq!(
        resolve_sources(Some("ISSDU"))[0].country.as_deref(),
        Some("Taiwan")
    );
    assert_eq!(
        resolve_sources(Some("Novamint"))[0].country.as_deref(),
        Some("United Kingdom")
    );
    assert_eq!(
        resolve_sources(Some("PML"))[0].country.as_deref(),
        Some("China")
    );
    assert_eq!(
        resolve_sources(Some("BMWE"))[0].country.as_deref(),
        Some("Germany")
    );
    assert_eq!(
        resolve_sources(Some("Federated Telecoms Hub"))[0]
            .country
            .as_deref(),
        Some("United Kingdom")
    );
    assert_eq!(
        resolve_sources(Some("CMCC"))[0].country.as_deref(),
        Some("China")
    );
}

#[test]
fn radix_is_montsecure() {
    assert_eq!(company_key("Radix Security"), company_key("Montsecure"));
    assert_eq!(company_key("Radix"), "montsecure");
    assert_eq!(
        resolve_sources(Some("Radix Security"))[0]
            .country
            .as_deref(),
        Some("Germany")
    );
}

// --- sanity checks --------------------------------------------------------

#[test]
fn split_sources_str_matches_optional_api() {
    assert_eq!(
        split_sources_str("Huawei; HiSilicon"),
        split_sources(Some("Huawei; HiSilicon"))
    );
    assert!(split_sources_str("   ").is_empty());
}

#[test]
fn org_info_serializes_legacy_shape() {
    let info = classify_part("Huawei");
    assert_eq!(info.kind, KIND_COMPANY);
    let value = serde_json::to_value(&info).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "raw": "Huawei",
            "canonical": "Huawei",
            "kind": "company",
            "country": "China",
            "method": "seed",
            "confidence": 1.0,
            "weight": 1.0,
        })
    );
    let roundtrip: OrgInfo = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, info);

    let institution = classify_part("SA WG3 Chair");
    assert_eq!(institution.kind, KIND_INSTITUTION);
    assert_eq!(institution.method, METHOD_INSTITUTION);
}

#[test]
fn exported_legacy_constants_are_populated() {
    assert!(LEGAL_SUFFIX_TOKENS.contains(&"ltd"));
    assert!(GEOGRAPHIC_FRAGMENTS.contains(&"europe"));
    assert!(INSTITUTION_NAMES.contains(&"ietf"));
    assert!(INSTITUTION_PREFIXES.contains(&"3gpp"));
    assert!(GROUP_ALIASES.contains(&("radix", "montsecure")));
    assert!(FUNCTIONAL_RE.is_match("Vice-Chair"));
    assert!(GROUP_CODE_RE.is_match("SA WG3 Chair"));
    assert!(TDOC_JUNK_RE.is_match("S2-2306210"));
}

#[test]
fn org_info_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OrgInfo>();
}
