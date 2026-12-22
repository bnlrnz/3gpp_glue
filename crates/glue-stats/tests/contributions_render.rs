//! Contribution/company/country chart renderer tests (P4-15): all 22 chart
//! classes from synthetic in-code data, exact sidecar headers/settings/rows,
//! cutoffs, negative host effect masking/coverage/by-year outputs,
//! determinism, and empty/no-data error paths.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::io::Cursor;
use std::path::Path;

use glue_core::sidecar::Sidecar;
use glue_stats::analytics::{
    all_groups_payload, negative_host_effect, AllGroupsCoverage, AttendanceMeeting,
    AttendanceTables, ContributionData, ContributionPart, CrossGroupRow, Dimension, MeetingMeta,
    NegativeHostMeeting, NegativeHostOptions, NegativeHostPayload, NegativeHostRow,
    PortfolioColumn, Presence,
};
use glue_stats::render::{
    company_cooperation, company_efficiency_chart, company_outcomes, company_spec_heatmap,
    company_wi_heatmap, concentration_chart, contribution_chart_description, country_contributions,
    country_contributions_gif, country_cooperation, country_leverage, country_outcomes,
    country_spec_heatmap, country_wi_heatmap, cross_group_chart, host_effect_chart,
    lifecycle_chart, lift_nodes, negative_host_effect_all_by_year_charts,
    negative_host_effect_all_chart, negative_host_effect_all_year_chart,
    negative_host_effect_chart, portfolio_heatmap, presence_effect_chart, render_all, rework_chart,
    write_sidecar, AttendanceSidecarValue, ChartOutput, CompanyEfficiencyOptions,
    ConcentrationChartOptions, ContributionRenderError, ContributionRenderInputs,
    CountryContributionsOptions, CountryContributionsTimelineOptions, CountryLeverageOptions,
    CrossGroupChartOptions, HostEffectChartOptions, LifecycleChartOptions, LiftHeatmapOptions,
    NegativeHostEffectOptions, OutcomeChartOptions, PortfolioHeatmapOptions, PresenceEffectOptions,
    ReworkChartOptions, CONTRIBUTION_DESCRIPTIONS, NEGATIVE_HOST_FIELDS, STATIC_CHART_KIND,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

// --- synthetic fixtures -----------------------------------------------------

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

/// Rich six-meeting contribution fixture covering every chart family.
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
        // 1: Acme + Beta co-authored, positive technical.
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
        // 2: Acme solo, pending technical.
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
        // 3: Beta + Gamma co-authored, negative technical.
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
        // 4: Gamma solo, positive technical.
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
        // 5: Delta + Epsilon co-authored, positive technical.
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
        // 6: NCSC + NIST co-authored (government-folded keys), pending.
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
        // 7: BSI solo, positive technical.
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
        // 8: unclean revision Acme + Gamma (excluded from clean charts).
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
        // 9: extra clean Acme doc so default rework min_clean=10 has rows.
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

fn negative_meetings() -> Vec<NegativeHostMeeting> {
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
}

fn all_groups_coverage() -> AllGroupsCoverage {
    AllGroupsCoverage {
        meetings_total: 7,
        online: 1,
        unknown_location: 1,
        no_f2f: 0,
    }
}

fn negative_all_payload() -> NegativeHostPayload {
    all_groups_payload(
        &negative_meetings(),
        &all_groups_coverage(),
        None,
        &NegativeHostOptions::for_all_groups(),
    )
}

fn negative_by_year() -> BTreeMap<i32, NegativeHostPayload> {
    let meetings = negative_meetings();
    let coverage = all_groups_coverage();
    let options = NegativeHostOptions::for_all_groups();
    let mut by_year = BTreeMap::new();
    for year in [2024, 2025] {
        by_year.insert(
            year,
            all_groups_payload(&meetings, &coverage, Some(year), &options),
        );
    }
    by_year
}

/// SA3 negative-host fixture (3 Berlin + 2 Dallas + 1 online meeting).
fn sa3_negative_fixture() -> (ContributionData, AttendanceTables) {
    let mut meetings = Vec::new();
    let mut matched = BTreeMap::new();
    let mut people = BTreeMap::new();
    let mut gov = BTreeMap::new();
    for index in 1..=3 {
        let label = format!("SA3#{index}-Berlin");
        meetings.push(meeting_meta(
            &label,
            Some(&format!("2024-0{index}-01")),
            Some(index),
        ));
        matched.insert(
            label.clone(),
            AttendanceMeeting {
                meeting_id: i64::from(index),
                location: Some("Berlin".to_owned()),
                online: Some(0),
                r#type: Some("OR".to_owned()),
                ..AttendanceMeeting::default()
            },
        );
        people.insert(
            label.clone(),
            count_map(&[("China", 100), ("Germany", 900)]),
        );
        gov.insert(label.clone(), count_map(&[("US Gov", 10), ("UK Gov", 15)]));
    }
    for index in 4..=5 {
        let label = format!("SA3#{index}-Dallas");
        meetings.push(meeting_meta(
            &label,
            Some(&format!("2024-0{index}-01")),
            Some(index),
        ));
        matched.insert(
            label.clone(),
            AttendanceMeeting {
                meeting_id: i64::from(index),
                location: Some("Dallas".to_owned()),
                online: Some(0),
                r#type: Some("OR".to_owned()),
                ..AttendanceMeeting::default()
            },
        );
        people.insert(
            label.clone(),
            count_map(&[("United States", 800), ("China", 10), ("Germany", 190)]),
        );
        gov.insert(label.clone(), count_map(&[("US Gov", 1), ("UK Gov", 3)]));
    }
    let label = "SA3#6-Online".to_owned();
    meetings.push(meeting_meta(&label, Some("2024-06-01"), Some(6)));
    matched.insert(
        label.clone(),
        AttendanceMeeting {
            meeting_id: 6,
            location: Some("Online".to_owned()),
            online: Some(1),
            r#type: Some("OR".to_owned()),
            ..AttendanceMeeting::default()
        },
    );
    people.insert(label.clone(), count_map(&[("Germany", 1000)]));
    let data = ContributionData {
        meetings,
        ..ContributionData::default()
    };
    let att = AttendanceTables {
        by_meeting_country: people.clone(),
        by_meeting_people_country: people,
        by_meeting_gov_people: gov,
        matched,
        ..AttendanceTables::default()
    };
    (data, att)
}

// --- sidecar and image helpers ---------------------------------------------

struct ParsedSidecar {
    text: String,
    meta: Vec<(String, String)>,
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl ParsedSidecar {
    fn get(&self, key: &str) -> &str {
        self.meta
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("missing sidecar setting {key}"))
    }

    fn keys(&self) -> Vec<&str> {
        self.meta.iter().map(|(key, _)| key.as_str()).collect()
    }

    fn has_key(&self, key: &str) -> bool {
        self.meta.iter().any(|(existing, _)| existing == key)
    }
}

fn read_sidecar(image_path: &Path) -> ParsedSidecar {
    let sidecar_path = image_path.with_extension("txt");
    assert_eq!(
        sidecar_path,
        glue_stats::chart_sidecar_path(image_path),
        "sidecar path must share the stem"
    );
    let text = fs::read_to_string(&sidecar_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", sidecar_path.display()));
    assert!(!text.contains('\r'), "sidecar must use LF line endings");
    let parsed = Sidecar::parse(&text).expect("sidecar parses");
    let meta: Vec<(String, String)> = parsed
        .metadata()
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let body = parsed.rows();
    assert!(!body.is_empty(), "sidecar always contains the CSV header");
    ParsedSidecar {
        text,
        meta,
        columns: body[0].clone(),
        rows: body[1..].to_vec(),
    }
}

struct PngDimensions {
    width: u32,
    height: u32,
}

fn decode_png_dims(bytes: &[u8]) -> Result<PngDimensions, Box<dyn Error>> {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
    let mut buffer = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer)?;
    assert_eq!(frame.color_type, png::ColorType::Rgb);
    Ok(PngDimensions { width, height })
}

struct DecodedGif {
    width: u16,
    height: u16,
    repeat: gif::Repeat,
    delays: Vec<u16>,
}

fn decode_gif(bytes: &[u8]) -> Result<DecodedGif, Box<dyn Error>> {
    assert_eq!(&bytes[..6], b"GIF89a");
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(Cursor::new(bytes))?;
    let width = decoder.width();
    let height = decoder.height();
    let repeat = decoder.repeat();
    let mut delays = Vec::new();
    while let Some(frame) = decoder.read_next_frame()? {
        delays.push(frame.delay);
    }
    Ok(DecodedGif {
        width,
        height,
        repeat,
        delays,
    })
}

fn assert_image_dims(path: &Path, expected: (u32, u32)) -> TestResult {
    let bytes = fs::read(path)?;
    assert!(
        bytes.len() > 100,
        "image {} must be non-empty",
        path.display()
    );
    if path.extension().and_then(|ext| ext.to_str()) == Some("gif") {
        let decoded = decode_gif(&bytes)?;
        assert_eq!(
            (u32::from(decoded.width), u32::from(decoded.height)),
            expected,
            "GIF dimensions for {}",
            path.display()
        );
    } else {
        let dims = decode_png_dims(&bytes)?;
        assert_eq!(
            (dims.width, dims.height),
            expected,
            "PNG dimensions for {}",
            path.display()
        );
    }
    Ok(())
}

fn assert_header(sidecar: &ParsedSidecar, class: &str, kind: &str, image_name: &str) {
    assert_eq!(
        sidecar.keys()[..4],
        ["chart_class", "kind", "description", "image_file"]
    );
    assert_eq!(sidecar.get("chart_class"), class);
    assert_eq!(sidecar.get("kind"), kind);
    assert_eq!(
        sidecar.get("description"),
        contribution_chart_description(class).unwrap()
    );
    assert_eq!(sidecar.get("image_file"), image_name);
}

fn find_row(sidecar: &ParsedSidecar, predicate: impl Fn(&[String]) -> bool) -> &[String] {
    sidecar
        .rows
        .iter()
        .find(|row| predicate(row))
        .map(Vec::as_slice)
        .expect("expected sidecar row")
}

// --- descriptions and generic sidecar writer --------------------------------

#[test]
fn descriptions_match_legacy_and_sidecar_writer_formats_values() -> TestResult {
    let keys: Vec<&str> = CONTRIBUTION_DESCRIPTIONS
        .iter()
        .map(|(key, _)| *key)
        .collect();
    assert_eq!(
        keys,
        vec![
            "country_contributions",
            "country_contributions_timeline",
            "country_leverage",
            "country_leverage_zoom",
            "country_outcomes",
            "company_outcomes",
            "contribution_concentration",
            "host_effect",
            "negative_host_effect",
            "negative_host_effect_all",
            "negative_host_effect_all_by_year",
            "company_efficiency",
            "country_spec_heatmap",
            "company_spec_heatmap",
            "country_wi_heatmap",
            "company_wi_heatmap",
            "country_cooperation",
            "company_cooperation",
            "presence_effect",
            "rework_rate",
            "company_lifecycle",
            "company_cross_group",
        ]
    );
    assert_eq!(CONTRIBUTION_DESCRIPTIONS.len(), 22);
    assert_eq!(
        contribution_chart_description("negative_host_effect_gov_missing"),
        None
    );
    assert!(contribution_chart_description("negative_host_effect")
        .unwrap()
        .starts_with("Heatmap of the negative host effect on confirmed face-to-face attendance"));

    let dir = tempdir()?;
    let image = dir.path().join("csv_test.png");
    let settings = vec![
        ("flag".to_owned(), AttendanceSidecarValue::boolean(true)),
        (
            "flag_false".to_owned(),
            AttendanceSidecarValue::boolean(false),
        ),
        ("list".to_owned(), AttendanceSidecarValue::list(["a", "b"])),
        (
            "none_setting".to_owned(),
            AttendanceSidecarValue::text("None"),
        ),
        ("ratio".to_owned(), AttendanceSidecarValue::number(1.5)),
        (
            "nan_header".to_owned(),
            AttendanceSidecarValue::number(f64::NAN),
        ),
    ];
    let rows = vec![
        vec![
            "A, B".to_owned(),
            "quoted \"value\"".to_owned(),
            "True".to_owned(),
            String::new(),
            String::new(),
        ],
        vec![
            "plain".to_owned(),
            "line1\nline2".to_owned(),
            "False".to_owned(),
            "1.5".to_owned(),
            "x; y".to_owned(),
        ],
    ];
    let sidecar_path = write_sidecar(
        &image,
        "host_effect",
        STATIC_CHART_KIND,
        &settings,
        &["a", "b", "c", "d", "e"],
        &rows,
    )?;
    assert_eq!(sidecar_path, image.with_extension("txt"));
    let text = fs::read_to_string(&sidecar_path)?;
    assert!(text.contains("# chart_class: host_effect\n# kind: static_chart\n# description: "));
    assert!(text.contains(
        "# flag: True\n# flag_false: False\n# list: a; b\n# none_setting: None\n# ratio: 1.5\n# nan_header: nan\n# ---\n"
    ));
    assert!(text.contains("\"A, B\",\"quoted \"\"value\"\"\",True,,\n"));
    assert!(text.contains("plain,\"line1\nline2\",False,1.5,x; y\n"));

    let error =
        write_sidecar(&image, "unknown_class", STATIC_CHART_KIND, &[], &["a"], &[]).unwrap_err();
    assert!(matches!(
        error,
        ContributionRenderError::UnknownChartClass(ref class) if class == "unknown_class"
    ));
    Ok(())
}

// --- render_all: every chart class, dimensions, sidecars, determinism -------

#[test]
fn render_all_renders_all_chart_classes_with_exact_sidecars_and_is_deterministic() -> TestResult {
    let data = rich_data();
    let att = rich_att(&data);
    let cross = cross_rows();
    let neg_all = negative_all_payload();
    let by_year = negative_by_year();
    let inputs = ContributionRenderInputs {
        attendance: Some(&att),
        cross_group: Some(&cross),
        negative_host_all: Some(&neg_all),
        negative_host_all_by_year: Some(&by_year),
    };
    let dir = tempdir()?;
    let out_a = dir.path().join("run_a");
    let out_b = dir.path().join("run_b");
    let paths = render_all(&data, &inputs, &out_a)?;
    let paths_b = render_all(&data, &inputs, &out_b)?;

    let expected_names = vec![
        "country_contributions.png",
        "country_contributions_timeline.gif",
        "country_outcomes.png",
        "company_outcomes.png",
        "contribution_concentration.png",
        "country_spec_heatmap.png",
        "company_spec_heatmap.png",
        "country_wi_heatmap.png",
        "company_wi_heatmap.png",
        "country_cooperation.png",
        "company_cooperation.png",
        "rework_rate.png",
        "company_lifecycle.png",
        "company_cross_group.png",
        "country_leverage.png",
        "country_leverage_zoom.png",
        "host_effect.png",
        "negative_host_effect.png",
        "company_efficiency.png",
        "presence_effect.png",
        "negative_host_effect_all.png",
        "negative_host_effect_all_2024.png",
        "negative_host_effect_all_2025.png",
    ];
    let names = |paths: &[std::path::PathBuf]| -> Vec<String> {
        paths
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    };
    assert_eq!(names(&paths), expected_names);
    assert_eq!(names(&paths_b), expected_names);

    struct Expected {
        class: &'static str,
        kind: &'static str,
        dims: (u32, u32),
        settings: Vec<&'static str>,
        columns: Vec<&'static str>,
        exact_columns: bool,
    }
    let negative_rows: Vec<&'static str> = NEGATIVE_HOST_FIELDS.to_vec();
    let negative_normal_settings = vec![
        "presence",
        "basis",
        "denominator",
        "baseline",
        "min_hosted_meetings",
        "min_baseline_meetings",
        "min_expected_people",
        "min_expected_people_gov",
        "min_delegate_share_pct",
        "min_delegate_countries",
        "excluded_hosts",
        "dpi",
        "meetings_total",
        "meetings_used",
        "online",
        "unknown_location",
        "no_f2f",
        "scope",
        "figsize",
    ];
    let mut normal_by_year_settings = negative_normal_settings.clone();
    normal_by_year_settings.truncate(12);
    normal_by_year_settings.extend([
        "meetings_total",
        "meetings_used",
        "online",
        "unknown_location",
        "no_f2f",
        "scope",
        "year",
        "period",
        "color_scale_vmax",
        "figsize",
    ]);
    let specs = vec![
        Expected {
            class: "country_contributions",
            kind: "static_chart",
            dims: (1950, 900),
            settings: vec![
                "top",
                "docs_total",
                "docs_clean",
                "unresolved_country_parts",
                "institution_parts_excluded",
                "dpi",
                "figsize",
            ],
            columns: vec!["country", "contributions", "share_pct"],
            exact_columns: true,
        },
        Expected {
            class: "country_contributions_timeline",
            kind: "animation_timeline",
            dims: (1200, 700),
            settings: vec!["top", "fps", "dpi", "figsize", "meetings"],
            columns: vec!["frame", "meeting", "country", "cumulative", "share_pct"],
            exact_columns: true,
        },
        Expected {
            class: "country_outcomes",
            kind: "static_chart",
            dims: (1950, 900),
            settings: vec!["top", "types", "dpi", "figsize"],
            columns: vec!["key", "name", "total", "positive", "pending", "negative"],
            exact_columns: true,
        },
        Expected {
            class: "company_outcomes",
            kind: "static_chart",
            dims: (1950, 900),
            settings: vec!["top", "types", "dpi", "figsize"],
            columns: vec!["key", "name", "total", "positive", "pending", "negative"],
            exact_columns: true,
        },
        Expected {
            class: "contribution_concentration",
            kind: "static_chart",
            dims: (1950, 1200),
            settings: vec!["dpi", "figsize"],
            columns: vec![
                "meeting",
                "date",
                "country_hhi",
                "country_top1",
                "country_top5",
                "company_hhi",
                "company_top1",
                "company_top5",
                "attendance_country_hhi",
                "docs",
            ],
            exact_columns: true,
        },
        Expected {
            class: "country_spec_heatmap",
            kind: "static_chart",
            dims: (2100, 1050),
            settings: vec!["top_rows", "top_cols", "dpi", "figsize"],
            columns: vec!["key", "name", "total", "33.501", "33.102", "33.128"],
            exact_columns: true,
        },
        Expected {
            class: "company_spec_heatmap",
            kind: "static_chart",
            dims: (2100, 1050),
            settings: vec!["top_rows", "top_cols", "dpi", "figsize"],
            columns: vec!["key", "name", "total", "33.501", "33.102", "33.128"],
            exact_columns: true,
        },
        Expected {
            class: "country_wi_heatmap",
            kind: "static_chart",
            dims: (2100, 1050),
            settings: vec!["top_rows", "top_cols", "dpi", "figsize"],
            columns: vec!["key", "name", "total", "WI-1", "SCAS-1", "WI-2"],
            exact_columns: true,
        },
        Expected {
            class: "company_wi_heatmap",
            kind: "static_chart",
            dims: (2100, 1050),
            settings: vec!["top_rows", "top_cols", "dpi", "figsize"],
            columns: vec!["key", "name", "total", "WI-1", "SCAS-1", "WI-2"],
            exact_columns: true,
        },
        Expected {
            class: "country_cooperation",
            kind: "static_chart",
            dims: (1650, 1350),
            settings: vec!["top", "dpi", "figsize"],
            columns: vec!["a", "b", "docs", "lift", "meetings_a", "meetings_b"],
            exact_columns: true,
        },
        Expected {
            class: "company_cooperation",
            kind: "static_chart",
            dims: (1650, 1350),
            settings: vec!["top", "dpi", "figsize"],
            columns: vec!["a", "b", "docs", "lift", "meetings_a", "meetings_b"],
            exact_columns: true,
        },
        Expected {
            class: "rework_rate",
            kind: "static_chart",
            dims: (1950, 900),
            settings: vec!["min_clean", "top", "dpi", "figsize"],
            columns: vec![
                "key", "name", "country", "clean", "revised", "total", "ratio",
            ],
            exact_columns: true,
        },
        Expected {
            class: "company_lifecycle",
            kind: "static_chart",
            dims: (1950, 900),
            settings: vec!["min_docs", "dpi", "figsize"],
            columns: vec![
                "meeting",
                "date",
                "active_companies",
                "within_span",
                "new_companies",
                "departing_companies",
                "eligible_companies",
            ],
            exact_columns: true,
        },
        Expected {
            class: "company_cross_group",
            kind: "static_chart",
            dims: (1950, 900),
            settings: vec!["presence", "dpi", "figsize"],
            columns: vec![
                "key",
                "name",
                "country",
                "sa3_weight",
                "other_groups",
                "other_people",
                "sa3_people",
            ],
            exact_columns: true,
        },
        Expected {
            class: "country_leverage",
            kind: "static_chart",
            dims: (1650, 1050),
            settings: vec!["meetings_matched", "min_share_pct", "dpi", "figsize"],
            columns: vec![
                "country",
                "contribution_share_pct",
                "delegate_share_pct",
                "leverage",
                "contributions",
                "delegates",
            ],
            exact_columns: true,
        },
        Expected {
            class: "country_leverage_zoom",
            kind: "static_chart",
            dims: (1650, 1050),
            settings: vec![
                "meetings_matched",
                "min_share_pct",
                "dpi",
                "figsize",
                "zoom_max_share_pct",
                "countries_shown",
                "countries_total",
            ],
            columns: vec![
                "country",
                "contribution_share_pct",
                "delegate_share_pct",
                "leverage",
                "contributions",
                "delegates",
            ],
            exact_columns: true,
        },
        Expected {
            class: "host_effect",
            kind: "static_chart",
            dims: (1950, 1200),
            settings: vec!["mean_local_share_pct", "baseline", "dpi", "figsize"],
            columns: vec![
                "meeting",
                "date",
                "location",
                "host_country",
                "online",
                "docs",
                "local_docs",
                "local_doc_share_pct",
                "baseline_nonhost_share_pct",
                "excess_pp",
                "lift_ratio",
                "n_baseline_meetings",
            ],
            exact_columns: true,
        },
        Expected {
            class: "negative_host_effect",
            kind: "static_chart",
            dims: (1500, 600),
            settings: vec![
                "presence",
                "basis",
                "min_expected_people",
                "min_expected_people_gov",
                "note",
                "meetings_total",
                "meetings_used",
                "online",
                "unknown_location",
                "unmatched",
                "no_f2f",
                "scope",
                "figsize",
            ],
            columns: negative_rows.clone(),
            exact_columns: true,
        },
        Expected {
            class: "company_efficiency",
            kind: "static_chart",
            dims: (1800, 1050),
            settings: vec!["top", "meetings_matched", "dpi", "figsize"],
            columns: vec![
                "company_key",
                "company",
                "country",
                "contributions",
                "delegates",
                "meetings",
            ],
            exact_columns: true,
        },
        Expected {
            class: "presence_effect",
            kind: "static_chart",
            dims: (1950, 900),
            settings: vec!["dpi", "figsize"],
            columns: vec![
                "meeting",
                "date",
                "online_meeting",
                "type",
                "docs",
                "attendees",
                "country_hhi",
                "contribution_country_hhi",
            ],
            exact_columns: true,
        },
        Expected {
            class: "negative_host_effect_all",
            kind: "static_chart",
            dims: (1500, 825),
            settings: negative_normal_settings.clone(),
            columns: negative_rows.clone(),
            exact_columns: true,
        },
        Expected {
            class: "negative_host_effect_all_by_year",
            kind: "static_chart",
            dims: (1500, 825),
            settings: normal_by_year_settings.clone(),
            columns: negative_rows.clone(),
            exact_columns: true,
        },
        Expected {
            class: "negative_host_effect_all_by_year",
            kind: "static_chart",
            dims: (1500, 825),
            settings: normal_by_year_settings,
            columns: negative_rows,
            exact_columns: true,
        },
    ];
    assert_eq!(paths.len(), specs.len());
    for ((path, path_b), spec) in paths.iter().zip(&paths_b).zip(&specs) {
        let image_name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert_image_dims(path, spec.dims)?;
        assert_eq!(
            fs::read(path)?,
            fs::read(path_b)?,
            "image bytes {image_name}"
        );
        let sidecar = read_sidecar(path);
        assert_header(&sidecar, spec.class, spec.kind, &image_name);
        let settings: Vec<&str> = sidecar.keys()[4..].to_vec();
        assert_eq!(settings, spec.settings, "settings keys for {image_name}");
        if spec.exact_columns {
            assert_eq!(
                sidecar.columns,
                spec.columns
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect::<Vec<_>>(),
                "columns for {image_name}"
            );
        } else {
            assert_eq!(&sidecar.columns[..3], ["key", "name", "total"]);
        }
        let sidecar_b = path_b.with_extension("txt");
        assert_eq!(
            sidecar.text,
            fs::read_to_string(sidecar_b)?,
            "sidecar text {image_name}"
        );
    }

    // Spot-check a few representative rows across the suite.
    let concentration = read_sidecar(&out_a.join("contribution_concentration.png"));
    let first = find_row(&concentration, |row| row[0] == "SA3#1-Berlin");
    assert_eq!(first[1], "2024-01-01");
    assert_eq!(first[2], "0.2344");
    assert_eq!(first[8], "0.1719");
    assert_eq!(first[9], "8");

    let leverage = read_sidecar(&out_a.join("country_leverage.png"));
    let china = find_row(&leverage, |row| row[0] == "China");
    assert_eq!(china[1], "31.25");
    assert_eq!(china[2], "21.43");
    assert_eq!(china[3], "1.46");
    assert_eq!(china[4], "15");
    assert_eq!(china[5], "18");

    let host = read_sidecar(&out_a.join("host_effect.png"));
    let berlin = find_row(&host, |row| row[0] == "SA3#1-Berlin");
    assert_eq!(berlin[3], "Germany");
    assert_eq!(berlin[7], "31.2");
    assert_eq!(berlin[8], "31.2");
    assert_eq!(berlin[9], "0");
    assert_eq!(berlin[10], "1");
    assert_eq!(berlin[11], "3");
    let global = find_row(&host, |row| row[0] == "(global baseline)");
    assert_eq!(global[3], "China");
    assert_eq!(global[7], "31.25");
    assert_eq!(host.get("mean_local_share_pct"), "20.8");

    let all_groups = read_sidecar(&out_a.join("negative_host_effect_all.png"));
    assert_eq!(all_groups.get("meetings_total"), "7");
    assert_eq!(all_groups.get("meetings_used"), "5");
    assert_eq!(all_groups.get("online"), "1");
    assert_eq!(all_groups.get("unknown_location"), "1");
    assert_eq!(all_groups.get("no_f2f"), "0");
    assert_eq!(all_groups.get("excluded_hosts"), "Germany");
    let us_china = find_row(&all_groups, |row| {
        row[0] == "United States" && row[1] == "China"
    });
    assert_eq!(us_china[2], "True");
    assert_eq!(us_china[3], "");
    assert_eq!(us_china[12], "0.5");
    assert_eq!(us_china[14], "country");

    let gif = fs::read(out_a.join("country_contributions_timeline.gif"))?;
    let decoded = decode_gif(&gif)?;
    assert_eq!(decoded.repeat, gif::Repeat::Infinite);
    assert_eq!(decoded.delays, vec![67; 6]);
    Ok(())
}

// --- country contributions and GIF details ---------------------------------

#[test]
fn country_contributions_rows_cutoffs_and_no_data() -> TestResult {
    let data = rich_data();
    let dir = tempdir()?;
    let output = country_contributions(&data, CountryContributionsOptions::default(), dir.path())?;
    assert_eq!(
        output.image_path,
        dir.path().join("country_contributions.png")
    );
    assert_eq!(
        output.sidecar_path,
        dir.path().join("country_contributions.txt")
    );
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "country_contributions",
        STATIC_CHART_KIND,
        "country_contributions.png",
    );
    assert_eq!(sidecar.get("top"), "15");
    assert_eq!(sidecar.get("docs_total"), "54");
    assert_eq!(sidecar.get("docs_clean"), "48");
    assert_eq!(sidecar.get("unresolved_country_parts"), "0");
    assert_eq!(sidecar.get("institution_parts_excluded"), "0");
    assert_eq!(sidecar.get("dpi"), "150");
    assert_eq!(sidecar.get("figsize"), "13x6");
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec![
            "China",
            "Germany",
            "Sweden",
            "United States",
            "Czechia",
            "United Kingdom"
        ]
    );
    assert_eq!(sidecar.rows[0], vec!["China", "15", "31.25"]);
    assert_eq!(sidecar.rows[1], vec!["Germany", "15", "31.25"]);
    assert_image_dims(&output.image_path, (1950, 900))?;

    let top_two = CountryContributionsOptions {
        top: 2,
        ..CountryContributionsOptions::default()
    };
    let cut = dir.path().join("cut/top_two.png");
    let output = country_contributions(&data, top_two, &cut)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("top"), "2");
    assert_eq!(sidecar.rows.len(), 2);
    assert_eq!(sidecar.rows[0][2], "31.25");

    let empty_dir = tempdir()?;
    let missing = empty_dir.path().join("empty.png");
    let error = country_contributions(
        &ContributionData::default(),
        CountryContributionsOptions::default(),
        &missing,
    )
    .unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));
    assert!(!missing.exists());
    assert!(!missing.with_extension("txt").exists());
    Ok(())
}

#[test]
fn country_contributions_gif_frames_delays_sidecar_and_options() -> TestResult {
    let data = rich_data();
    let dir = tempdir()?;
    let output = country_contributions_gif(
        &data,
        CountryContributionsTimelineOptions::default(),
        dir.path(),
    )?;
    assert_eq!(
        output.image_path,
        dir.path().join("country_contributions_timeline.gif")
    );
    let bytes = fs::read(&output.image_path)?;
    let decoded = decode_gif(&bytes)?;
    assert_eq!((decoded.width, decoded.height), (1200, 700));
    assert_eq!(decoded.repeat, gif::Repeat::Infinite);
    assert_eq!(decoded.delays.len(), 6);
    assert!(decoded.delays.iter().all(|delay| *delay == 67));

    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "country_contributions_timeline",
        "animation_timeline",
        "country_contributions_timeline.gif",
    );
    assert_eq!(sidecar.get("top"), "12");
    assert_eq!(sidecar.get("fps"), "1.5");
    assert_eq!(sidecar.get("dpi"), "100");
    assert_eq!(sidecar.get("figsize"), "12x7");
    assert_eq!(
        sidecar.get("meetings"),
        "SA3#1-Berlin; SA3#2-Berlin; SA3#3-Berlin; SA3#4-Dallas; SA3#5-Dallas; SA3#6-Prague"
    );
    assert_eq!(sidecar.columns.len(), 5);
    assert_eq!(sidecar.rows.len(), 6 * 7);
    assert_eq!(
        sidecar.rows[0],
        vec!["1", "SA3#1-Berlin", "China", "2.5", "31.25"]
    );
    assert_eq!(
        sidecar.rows[1],
        vec!["1", "SA3#1-Berlin", "Germany", "2.5", "31.25"]
    );
    assert_eq!(
        sidecar.rows[6],
        vec!["1", "SA3#1-Berlin", "others", "0", "0"]
    );
    let last_frame_first = (5 * 7) as usize;
    assert_eq!(sidecar.rows[last_frame_first][0], "6");
    assert_eq!(sidecar.rows[last_frame_first][3], "15");
    assert_eq!(sidecar.rows[last_frame_first][4], "31.25");

    let options = CountryContributionsTimelineOptions {
        top: 2,
        fps: 2.0,
        ..CountryContributionsTimelineOptions::default()
    };
    let cut_out = dir.path().join("top2.gif");
    let output = country_contributions_gif(&data, options, &cut_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("top"), "2");
    assert_eq!(sidecar.get("fps"), "2");
    assert_eq!(sidecar.rows.len(), 6 * 3);
    assert_eq!(
        sidecar.rows[2],
        vec!["1", "SA3#1-Berlin", "others", "3", "0"]
    );
    let decoded = decode_gif(&fs::read(&output.image_path)?)?;
    assert!(decoded.delays.iter().all(|delay| *delay == 50));

    let bad_fps = CountryContributionsTimelineOptions {
        fps: 0.0,
        ..CountryContributionsTimelineOptions::default()
    };
    let error = country_contributions_gif(&data, bad_fps, dir.path().join("bad.gif")).unwrap_err();
    assert!(matches!(
        error,
        ContributionRenderError::InvalidOption { field: "fps", .. }
    ));
    let empty_error = country_contributions_gif(
        &ContributionData::default(),
        CountryContributionsTimelineOptions::default(),
        dir.path().join("empty.gif"),
    )
    .unwrap_err();
    assert!(matches!(empty_error, ContributionRenderError::NoData));
    Ok(())
}

// --- leverage and zoom ------------------------------------------------------

#[test]
fn country_leverage_writes_main_and_zoom_with_cutoffs() -> TestResult {
    let contributions = [
        ("China", 60.0),
        ("United States", 20.0),
        ("France", 8.0),
        ("SmallA", 4.0),
        ("SmallB", 3.0),
        ("SmallC", 2.0),
        ("Micro", 3.0),
    ];
    let delegates = [
        ("China", 58),
        ("United States", 25),
        ("France", 5),
        ("SmallA", 3),
        ("SmallB", 4),
        ("SmallC", 2),
        ("Micro", 3),
    ];
    let parts: Vec<ContributionPart> = contributions
        .iter()
        .map(|(country, weight)| {
            part(
                1,
                "SA3#1-X",
                &format!("Co{country}"),
                &format!("co{}", country.to_lowercase()),
                country,
                *weight,
                true,
                "positive",
                "pCR",
                "33.501",
                &["WI-1"],
            )
        })
        .collect();
    let data = ContributionData {
        parts,
        ..ContributionData::default()
    };
    let att = AttendanceTables {
        by_meeting_people_country: BTreeMap::from([(
            "SA3#1-X".to_owned(),
            delegates
                .iter()
                .map(|(country, count)| ((*country).to_owned(), *count))
                .collect(),
        )]),
        matched: BTreeMap::from([(
            "SA3#1-X".to_owned(),
            AttendanceMeeting {
                location: Some("X".to_owned()),
                ..AttendanceMeeting::default()
            },
        )]),
        ..AttendanceTables::default()
    };
    let dir = tempdir()?;
    let output = country_leverage(&data, &att, CountryLeverageOptions::default(), dir.path())?;
    assert_eq!(output.image_path, dir.path().join("country_leverage.png"));
    assert_eq!(
        output.zoom_image_path,
        dir.path().join("country_leverage_zoom.png")
    );
    assert_image_dims(&output.image_path, (1650, 1050))?;
    assert_image_dims(&output.zoom_image_path, (1650, 1050))?;

    let main = read_sidecar(&output.image_path);
    assert_header(
        &main,
        "country_leverage",
        STATIC_CHART_KIND,
        "country_leverage.png",
    );
    assert_eq!(
        main.keys()[4..],
        ["meetings_matched", "min_share_pct", "dpi", "figsize"]
    );
    assert_eq!(main.get("meetings_matched"), "SA3#1-X");
    assert_eq!(main.get("min_share_pct"), "0.5");
    assert_eq!(main.get("dpi"), "150");
    assert_eq!(main.get("figsize"), "11x7");
    assert_eq!(main.rows.len(), 7);
    let china = find_row(&main, |row| row[0] == "China");
    assert_eq!(china, ["China", "60", "58", "1.03", "60", "58"]);
    let small_a = find_row(&main, |row| row[0] == "SmallA");
    assert_eq!(small_a[1], "4");
    assert_eq!(small_a[2], "3");
    assert_eq!(small_a[3], "1.33");

    let zoom = read_sidecar(&output.zoom_image_path);
    assert_header(
        &zoom,
        "country_leverage_zoom",
        STATIC_CHART_KIND,
        "country_leverage_zoom.png",
    );
    assert_eq!(
        zoom.keys()[4..],
        [
            "meetings_matched",
            "min_share_pct",
            "dpi",
            "figsize",
            "zoom_max_share_pct",
            "countries_shown",
            "countries_total"
        ]
    );
    assert_eq!(zoom.get("zoom_max_share_pct"), "5");
    assert_eq!(zoom.get("countries_shown"), "4");
    assert_eq!(zoom.get("countries_total"), "7");
    let zoom_countries: BTreeSet<&str> = zoom.rows.iter().map(|row| row[0].as_str()).collect();
    assert_eq!(
        zoom_countries,
        BTreeSet::from(["SmallA", "SmallB", "SmallC", "Micro"])
    );

    let limited = CountryLeverageOptions {
        min_share: 10.0,
        ..CountryLeverageOptions::default()
    };
    let limited_out = dir.path().join("limited.png");
    let output = country_leverage(&data, &att, limited, &limited_out)?;
    let main = read_sidecar(&output.image_path);
    assert_eq!(main.get("min_share_pct"), "10");
    assert_eq!(main.rows.len(), 2);
    assert_eq!(
        main.rows
            .iter()
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec!["China", "United States"]
    );

    let empty_dir = tempdir()?;
    let too_high = CountryLeverageOptions {
        min_share: 100.0,
        ..CountryLeverageOptions::default()
    };
    let missing = empty_dir.path().join("none.png");
    let error = country_leverage(&data, &att, too_high, &missing).unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));
    assert!(!missing.exists());
    assert!(!empty_dir.path().join("country_leverage_zoom.png").exists());
    Ok(())
}

// --- outcomes, concentration, presence effect ------------------------------

#[test]
fn outcomes_concentration_and_presence_effect_rows() -> TestResult {
    let data = rich_data();
    let att = rich_att(&data);
    let dir = tempdir()?;

    let output = country_outcomes(&data, OutcomeChartOptions::default(), dir.path())?;
    assert_eq!(output.image_path, dir.path().join("country_outcomes.png"));
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "country_outcomes",
        STATIC_CHART_KIND,
        "country_outcomes.png",
    );
    assert_eq!(sidecar.get("top"), "15");
    assert_eq!(
        sidecar.get("types"),
        "pcr/cr/draftCR/draft TR/draft TS/TS or TR cover"
    );
    assert_eq!(sidecar.get("dpi"), "150");
    assert_eq!(sidecar.get("figsize"), "13x6");
    let china = find_row(&sidecar, |row| row[0] == "China");
    assert_eq!(china, ["China", "China", "15", "60", "40", "0"]);

    let company = company_outcomes(&data, OutcomeChartOptions::default(), dir.path())?;
    let sidecar = read_sidecar(&company.image_path);
    assert_header(
        &sidecar,
        "company_outcomes",
        STATIC_CHART_KIND,
        "company_outcomes.png",
    );
    let acme = find_row(&sidecar, |row| row[0] == "acme");
    assert_eq!(acme, ["acme", "Acme", "15", "60", "40", "0"]);

    let top_one = OutcomeChartOptions {
        top: 1,
        ..OutcomeChartOptions::default()
    };
    let cut = dir.path().join("top1.png");
    outcome_chart_country_top(&data, top_one, &cut)?;
    let sidecar = read_sidecar(&cut);
    assert_eq!(sidecar.get("top"), "1");
    assert_eq!(sidecar.rows.len(), 1);
    let empty = tempdir()?;
    let error = country_outcomes(
        &ContributionData::default(),
        OutcomeChartOptions::default(),
        empty.path().join("none.png"),
    )
    .unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));

    let output = concentration_chart(
        &data,
        Some(&att),
        ConcentrationChartOptions::default(),
        dir.path(),
    )?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "contribution_concentration",
        STATIC_CHART_KIND,
        "contribution_concentration.png",
    );
    assert_eq!(sidecar.keys()[4..], ["dpi", "figsize"]);
    assert_eq!(sidecar.rows.len(), 6);
    let first = find_row(&sidecar, |row| row[0] == "SA3#1-Berlin");
    assert_eq!(first[1], "2024-01-01");
    assert_eq!(first[2], "0.2344");
    assert_eq!(first[8], "0.1719");
    assert_eq!(first[9], "8");
    let no_att = dir.path().join("no_att.png");
    concentration_chart(&data, None, ConcentrationChartOptions::default(), &no_att)?;
    let sidecar = read_sidecar(&no_att);
    let first = find_row(&sidecar, |row| row[0] == "SA3#1-Berlin");
    assert_eq!(first[8], "");

    let output = presence_effect_chart(&data, &att, PresenceEffectOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1950, 900))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "presence_effect",
        STATIC_CHART_KIND,
        "presence_effect.png",
    );
    assert_eq!(sidecar.keys()[4..], ["dpi", "figsize"]);
    assert_eq!(sidecar.rows.len(), 6);
    let first = find_row(&sidecar, |row| row[0] == "SA3#1-Berlin");
    assert_eq!(first[2], "0");
    assert_eq!(first[3], "OR");
    assert_eq!(first[4], "8");
    assert_eq!(first[5], "16");
    assert_eq!(first[6], "0.2344");
    assert_eq!(first[7], "0.2344");
    let online = find_row(&sidecar, |row| row[0] == "SA3#6-Prague");
    assert_eq!(online[2], "1");
    let error = presence_effect_chart(
        &data,
        &AttendanceTables::default(),
        PresenceEffectOptions::default(),
        dir.path().join("none.png"),
    )
    .unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));
    Ok(())
}

fn outcome_chart_country_top(
    data: &ContributionData,
    options: OutcomeChartOptions,
    out_path: &Path,
) -> Result<ChartOutput, ContributionRenderError> {
    country_outcomes(data, options, out_path)
}

// --- host effect ------------------------------------------------------------

#[test]
fn host_effect_rows_global_baseline_and_no_data() -> TestResult {
    let data = rich_data();
    let att = rich_att(&data);
    let dir = tempdir()?;
    let output = host_effect_chart(&data, &att, HostEffectChartOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1950, 1200))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "host_effect",
        STATIC_CHART_KIND,
        "host_effect.png",
    );
    assert_eq!(
        sidecar.keys()[4..],
        ["mean_local_share_pct", "baseline", "dpi", "figsize"]
    );
    assert_eq!(
        sidecar.get("baseline"),
        "nearest up to 8 known-location meetings not hosted in the country (min 3)"
    );
    assert_eq!(sidecar.get("mean_local_share_pct"), "20.8");
    assert_eq!(sidecar.rows.len(), 12);
    let berlin = find_row(&sidecar, |row| row[0] == "SA3#1-Berlin");
    assert_eq!(berlin[3], "Germany");
    assert_eq!(berlin[7], "31.2");
    assert_eq!(berlin[8], "31.2");
    assert_eq!(berlin[9], "0");
    assert_eq!(berlin[10], "1");
    assert_eq!(berlin[11], "3");
    let dallas = find_row(&sidecar, |row| row[0] == "SA3#4-Dallas");
    assert_eq!(dallas[3], "United States");
    assert_eq!(dallas[7], "12.5");
    assert_eq!(dallas[11], "4");
    let global = find_row(&sidecar, |row| row[0] == "(global baseline)");
    assert_eq!(global[3], "China");
    assert_eq!(global[7], "31.25");
    assert_eq!(global[8], "");
    assert_eq!(global[11], "");

    let error = host_effect_chart(
        &data,
        &AttendanceTables::default(),
        HostEffectChartOptions::default(),
        dir.path().join("none.png"),
    )
    .unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));
    Ok(())
}

// --- negative host effect family -------------------------------------------

#[test]
fn negative_host_effect_mask_reasons_coverage_and_normal_chart() -> TestResult {
    let (data, att) = sa3_negative_fixture();
    let payload = negative_host_effect(&data, &att, &att.matched);
    assert!(!payload.hosts.is_empty());
    let dir = tempdir()?;
    let output = negative_host_effect_chart(
        &data,
        &att,
        NegativeHostEffectOptions::default(),
        dir.path(),
    )?;
    assert_eq!(
        output.image_path,
        dir.path().join("negative_host_effect.png")
    );
    assert_image_dims(&output.image_path, (1500, 825))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "negative_host_effect",
        STATIC_CHART_KIND,
        "negative_host_effect.png",
    );
    assert_eq!(
        sidecar.keys()[4..],
        [
            "presence",
            "basis",
            "denominator",
            "baseline",
            "min_hosted_meetings",
            "min_baseline_meetings",
            "min_expected_people",
            "min_expected_people_gov",
            "min_delegate_share_pct",
            "min_delegate_countries",
            "excluded_hosts",
            "dpi",
            "meetings_total",
            "meetings_used",
            "online",
            "unknown_location",
            "unmatched",
            "no_f2f",
            "scope",
            "figsize",
        ]
    );
    assert_eq!(sidecar.get("presence"), "confirmed_f2f");
    assert_eq!(sidecar.get("basis"), "owner");
    assert_eq!(sidecar.get("min_hosted_meetings"), "2");
    assert_eq!(sidecar.get("min_baseline_meetings"), "3");
    assert_eq!(sidecar.get("min_expected_people"), "30");
    assert_eq!(sidecar.get("min_expected_people_gov"), "5");
    assert_eq!(sidecar.get("min_delegate_share_pct"), "2");
    assert_eq!(sidecar.get("min_delegate_countries"), "10");
    assert_eq!(sidecar.get("excluded_hosts"), "Germany");
    assert_eq!(sidecar.get("meetings_total"), "6");
    assert_eq!(sidecar.get("meetings_used"), "5");
    assert_eq!(sidecar.get("online"), "1");
    assert_eq!(sidecar.get("unknown_location"), "0");
    assert_eq!(sidecar.get("unmatched"), "0");
    assert_eq!(sidecar.get("no_f2f"), "0");
    assert_eq!(sidecar.get("scope"), "SA3 matched meetings");
    assert_eq!(sidecar.get("figsize"), "auto");
    assert_eq!(
        sidecar.columns,
        NEGATIVE_HOST_FIELDS
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>()
    );
    let us_china = find_row(&sidecar, |row| {
        row[0] == "United States" && row[1] == "China"
    });
    assert_eq!(us_china[2], "True");
    assert_eq!(us_china[3], "");
    assert_eq!(us_china[4], "2");
    assert_eq!(us_china[6], "3");
    assert_eq!(us_china[7], "20");
    assert_eq!(us_china[8], "40");
    assert_eq!(us_china[9], "300");
    assert_eq!(us_china[10], "5");
    assert_eq!(us_china[11], "10");
    assert_eq!(us_china[12], "0.5");
    assert_eq!(us_china[13], "-5");
    assert_eq!(us_china[14], "country");
    let us_us = find_row(&sidecar, |row| {
        row[0] == "United States" && row[1] == "United States"
    });
    assert_eq!(us_us[2], "False");
    assert!(us_us[3].contains("host_country"));
    assert_eq!(us_us[12], "");
    let uk_gov = find_row(&sidecar, |row| {
        row[0] == "United States" && row[1] == "UK Gov"
    });
    assert_eq!(uk_gov[2], "True");
    assert_eq!(uk_gov[8], "6");
    assert_eq!(uk_gov[12], "1");
    assert_eq!(uk_gov[14], "gov");
    let us_gov = find_row(&sidecar, |row| {
        row[0] == "United States" && row[1] == "US Gov"
    });
    assert_eq!(us_gov[2], "False");
    assert!(us_gov[3].contains("host_country"));
    assert_eq!(us_gov[14], "gov");

    // Deterministic repeat of the normal heatmap.
    let repeat = tempdir()?;
    let again = negative_host_effect_chart(
        &data,
        &att,
        NegativeHostEffectOptions::default(),
        repeat.path(),
    )?;
    assert_eq!(fs::read(&output.image_path)?, fs::read(&again.image_path)?);
    assert_eq!(
        sidecar.text,
        fs::read_to_string(again.image_path.with_extension("txt"))?
    );
    Ok(())
}

#[test]
fn negative_host_effect_all_insufficient_by_year_and_custom_mask_reasons() -> TestResult {
    let dir = tempdir()?;
    let payload = negative_all_payload();
    assert!(!payload.rows.is_empty());
    let output =
        negative_host_effect_all_chart(&payload, NegativeHostEffectOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1500, 825))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "negative_host_effect_all",
        STATIC_CHART_KIND,
        "negative_host_effect_all.png",
    );
    assert!(!sidecar.text.contains("# year:"));
    assert_eq!(
        sidecar.keys()[4..],
        [
            "presence",
            "basis",
            "denominator",
            "baseline",
            "min_hosted_meetings",
            "min_baseline_meetings",
            "min_expected_people",
            "min_expected_people_gov",
            "min_delegate_share_pct",
            "min_delegate_countries",
            "excluded_hosts",
            "dpi",
            "meetings_total",
            "meetings_used",
            "online",
            "unknown_location",
            "no_f2f",
            "scope",
            "figsize",
        ]
    );
    assert_eq!(sidecar.get("scope"), "all 3GPP groups");
    assert_eq!(sidecar.get("meetings_total"), "7");
    assert_eq!(sidecar.get("meetings_used"), "5");
    assert_eq!(sidecar.get("online"), "1");
    assert_eq!(sidecar.get("unknown_location"), "1");
    assert_eq!(sidecar.get("no_f2f"), "0");
    assert_eq!(sidecar.get("excluded_hosts"), "Germany");

    // Insufficient-data branch (empty payload): legacy 10x4 figure + reduced
    // settings (no dpi key, note present).
    let insufficient_dir = tempdir()?;
    let insufficient = negative_host_effect_all_chart(
        &NegativeHostPayload::default(),
        NegativeHostEffectOptions::default(),
        insufficient_dir.path(),
    )?;
    assert_image_dims(&insufficient.image_path, (1500, 600))?;
    let sidecar = read_sidecar(&insufficient.image_path);
    assert_header(
        &sidecar,
        "negative_host_effect_all",
        STATIC_CHART_KIND,
        "negative_host_effect_all.png",
    );
    assert_eq!(
        sidecar.keys()[4..],
        [
            "presence",
            "basis",
            "min_expected_people",
            "min_expected_people_gov",
            "note",
            "scope",
            "figsize",
        ]
    );
    assert_eq!(
        sidecar.get("note"),
        "no eligible host x major-delegate pairs"
    );
    assert!(!sidecar.has_key("dpi"));
    assert!(sidecar.rows.is_empty());

    // Custom payload checks multiple mask reasons, None row cells, bools and
    // the column order (host_country, delegate_country, eligible, ...).
    let custom = NegativeHostPayload {
        rows: vec![
            NegativeHostRow {
                host_country: "Hostland".to_owned(),
                delegate_country: "Absent".to_owned(),
                eligible: false,
                mask_reason: "few_hosted_meetings;few_baseline_meetings;small_expected".to_owned(),
                n_hosted_meetings: 1,
                hosted_meetings: "M1".to_owned(),
                n_baseline_meetings: 2,
                actual_people: 1,
                expected_people: None,
                baseline_people: 2,
                actual_share_pct: None,
                baseline_share_pct: Some(4.0),
                presence_ratio: None,
                deficit_pp: None,
                delegate_kind: "country".to_owned(),
            },
            NegativeHostRow {
                host_country: "Hostland".to_owned(),
                delegate_country: "Agency".to_owned(),
                eligible: true,
                mask_reason: String::new(),
                n_hosted_meetings: 2,
                hosted_meetings: "M1;M2".to_owned(),
                n_baseline_meetings: 3,
                actual_people: 5,
                expected_people: Some(6.0),
                baseline_people: 10,
                actual_share_pct: Some(1.5),
                baseline_share_pct: Some(2.0),
                presence_ratio: Some(0.833),
                deficit_pp: Some(-0.5),
                delegate_kind: "gov".to_owned(),
            },
        ],
        delegate_countries: vec!["Absent".to_owned(), "Agency".to_owned()],
        gov_delegates: vec!["Agency".to_owned()],
        hosts: vec!["Hostland".to_owned()],
        excluded_hosts: vec![],
        meetings_used: 2,
        coverage: None,
        year: Some(2025),
    };
    let custom_out = dir.path().join("custom.png");
    let output =
        negative_host_effect_all_chart(&custom, NegativeHostEffectOptions::default(), &custom_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("excluded_hosts"), "");
    assert_eq!(sidecar.rows.len(), 2);
    assert_eq!(sidecar.rows[0][0], "Hostland");
    assert_eq!(sidecar.rows[0][1], "Absent");
    assert_eq!(sidecar.rows[0][2], "False");
    assert_eq!(
        sidecar.rows[0][3],
        "few_hosted_meetings;few_baseline_meetings;small_expected"
    );
    assert_eq!(sidecar.rows[0][8], "");
    assert_eq!(sidecar.rows[0][10], "");
    assert_eq!(sidecar.rows[0][12], "");
    assert_eq!(sidecar.rows[0][13], "");
    assert_eq!(sidecar.rows[0][14], "country");
    assert_eq!(sidecar.rows[1][2], "True");
    assert_eq!(sidecar.rows[1][12], "0.833");
    assert_eq!(sidecar.rows[1][13], "-0.5");
    assert_eq!(sidecar.rows[1][14], "gov");

    // By-year outputs: ascending filenames, year/period/vmax settings, fixed
    // vmax 2.0.
    let by_year = negative_by_year();
    let year_dir = tempdir()?;
    let paths = negative_host_effect_all_by_year_charts(&by_year, year_dir.path())?;
    let names: Vec<String> = paths
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec![
            "negative_host_effect_all_2024.png",
            "negative_host_effect_all_2025.png"
        ]
    );
    for (path, year) in paths.iter().zip([2024_i32, 2025]) {
        assert_image_dims(path, (1500, 825))?;
        let sidecar = read_sidecar(path);
        assert_header(
            &sidecar,
            "negative_host_effect_all_by_year",
            STATIC_CHART_KIND,
            &format!("negative_host_effect_all_{year}.png"),
        );
        assert_eq!(sidecar.get("year"), year.to_string());
        assert_eq!(
            sidecar.get("period"),
            format!("{year}-01-01..{year}-12-31 (by meeting start date)")
        );
        assert_eq!(sidecar.get("color_scale_vmax"), "2");
        assert_eq!(sidecar.get("scope"), "all 3GPP groups");
        assert_eq!(sidecar.get("figsize"), "auto");
        assert_eq!(
            sidecar.keys()[4..],
            [
                "presence",
                "basis",
                "denominator",
                "baseline",
                "min_hosted_meetings",
                "min_baseline_meetings",
                "min_expected_people",
                "min_expected_people_gov",
                "min_delegate_share_pct",
                "min_delegate_countries",
                "excluded_hosts",
                "dpi",
                "meetings_total",
                "meetings_used",
                "online",
                "unknown_location",
                "no_f2f",
                "scope",
                "year",
                "period",
                "color_scale_vmax",
                "figsize",
            ]
        );
    }
    let single = negative_host_effect_all_year_chart(&payload, 2024, year_dir.path())?;
    assert_eq!(
        single.image_path,
        year_dir.path().join("negative_host_effect_all_2024.png")
    );
    Ok(())
}

// --- company efficiency, portfolio, cooperation -----------------------------

#[test]
fn company_efficiency_and_portfolio_heatmaps_rows_and_cutoffs() -> TestResult {
    let data = rich_data();
    let att = rich_att(&data);
    let dir = tempdir()?;
    let output =
        company_efficiency_chart(&data, &att, CompanyEfficiencyOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1800, 1050))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "company_efficiency",
        STATIC_CHART_KIND,
        "company_efficiency.png",
    );
    assert_eq!(
        sidecar.keys()[4..],
        ["top", "meetings_matched", "dpi", "figsize"]
    );
    assert_eq!(sidecar.rows.len(), 8);
    assert_eq!(sidecar.rows[0][0], "acme");
    assert_eq!(sidecar.rows[0][1], "Acme");
    assert_eq!(sidecar.rows[0][2], "China");
    assert_eq!(sidecar.rows[0][3], "15");
    assert_eq!(sidecar.rows[0][4], "12");
    assert_eq!(sidecar.rows[0][5], "6");
    assert_eq!(sidecar.rows[1][0], "gamma");
    assert_eq!(sidecar.rows[2][0], "beta");
    assert_eq!(sidecar.rows[7][0], "bsi");
    assert_eq!(sidecar.rows[7][4], "0");
    assert_eq!(sidecar.rows[7][5], "0");
    let top_three = CompanyEfficiencyOptions {
        top: 3,
        ..CompanyEfficiencyOptions::default()
    };
    let cut_out = dir.path().join("top3.png");
    let output = company_efficiency_chart(&data, &att, top_three, &cut_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("top"), "3");
    assert_eq!(sidecar.rows.len(), 3);
    let error = company_efficiency_chart(
        &ContributionData::default(),
        &AttendanceTables::default(),
        CompanyEfficiencyOptions::default(),
        dir.path().join("none.png"),
    )
    .unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));

    let portfolio_cases = [
        (
            "country_spec_heatmap",
            "country_spec_heatmap.png",
            Dimension::Country,
            PortfolioColumn::Spec,
            vec!["key", "name", "total", "33.501", "33.102", "33.128"],
        ),
        (
            "company_spec_heatmap",
            "company_spec_heatmap.png",
            Dimension::Company,
            PortfolioColumn::Spec,
            vec!["key", "name", "total", "33.501", "33.102", "33.128"],
        ),
        (
            "country_wi_heatmap",
            "country_wi_heatmap.png",
            Dimension::Country,
            PortfolioColumn::Wi,
            vec!["key", "name", "total", "WI-1", "SCAS-1", "WI-2"],
        ),
        (
            "company_wi_heatmap",
            "company_wi_heatmap.png",
            Dimension::Company,
            PortfolioColumn::Wi,
            vec!["key", "name", "total", "WI-1", "SCAS-1", "WI-2"],
        ),
    ];
    for (class, file, row_by, col, expected_columns) in portfolio_cases {
        let out = dir.path().join(file);
        let output =
            portfolio_heatmap(&data, row_by, col, PortfolioHeatmapOptions::default(), &out)?;
        assert_image_dims(&output.image_path, (2100, 1050))?;
        let sidecar = read_sidecar(&output.image_path);
        assert_header(&sidecar, class, STATIC_CHART_KIND, file);
        assert_eq!(
            sidecar.keys()[4..],
            ["top_rows", "top_cols", "dpi", "figsize"]
        );
        assert_eq!(sidecar.columns, expected_columns);
        if row_by == Dimension::Country {
            assert_eq!(sidecar.rows.len(), 6);
            let china = find_row(&sidecar, |row| row[0] == "China");
            assert_eq!(china[0], "China");
            assert_eq!(china[2], "15");
        } else {
            assert_eq!(sidecar.rows.len(), 8);
            let acme = find_row(&sidecar, |row| row[0] == "acme");
            assert_eq!(acme[1], "Acme");
            assert_eq!(acme[2], "15");
        }
    }
    let cutoff_options = PortfolioHeatmapOptions {
        top_rows: 1,
        top_cols: 1,
        ..PortfolioHeatmapOptions::default()
    };
    let cutoff_out = dir.path().join("cutoff.png");
    let output = country_spec_heatmap(&data, cutoff_options, &cutoff_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("top_rows"), "1");
    assert_eq!(sidecar.get("top_cols"), "1");
    assert_eq!(sidecar.columns, vec!["key", "name", "total", "33.501"]);
    assert_eq!(sidecar.rows.len(), 1);
    assert_eq!(sidecar.rows[0][..4], ["China", "China", "15", "20"]);
    assert_eq!(
        country_wi_heatmap(
            &ContributionData::default(),
            PortfolioHeatmapOptions::default(),
            dir.path().join("empty.png"),
        )
        .unwrap_err()
        .to_string(),
        "no data for the requested contribution chart"
    );
    // Named wrappers also resolve directories to their legacy filenames.
    let wrapper_dir = tempdir()?;
    let output = country_wi_heatmap(
        &data,
        PortfolioHeatmapOptions::default(),
        wrapper_dir.path(),
    )?;
    assert_eq!(
        output.image_path,
        wrapper_dir.path().join("country_wi_heatmap.png")
    );
    let output = company_spec_heatmap(
        &data,
        PortfolioHeatmapOptions::default(),
        wrapper_dir.path(),
    )?;
    assert_eq!(
        output.image_path,
        wrapper_dir.path().join("company_spec_heatmap.png")
    );
    let output = company_wi_heatmap(
        &data,
        PortfolioHeatmapOptions::default(),
        wrapper_dir.path(),
    )?;
    assert_eq!(
        output.image_path,
        wrapper_dir.path().join("company_wi_heatmap.png")
    );
    Ok(())
}

#[test]
fn cooperation_lift_nodes_rows_cutoffs_and_no_data() -> TestResult {
    let docs: Vec<(String, i64)> = (0..20)
        .map(|index| (format!("c{index}"), 100 - index))
        .chain(std::iter::once(("bsi".to_owned(), 50)))
        .collect();
    let nodes = lift_nodes(&docs, 15, &["bsi"]);
    assert_eq!(nodes.len(), 16);
    assert_eq!(nodes.last().map(String::as_str), Some("bsi"));
    let wide = lift_nodes(&docs, 25, &["bsi"]);
    assert_eq!(wide.len(), 21);
    assert_eq!(wide.iter().filter(|node| *node == "bsi").count(), 1);
    assert!(!lift_nodes(&[("a".to_owned(), 1)], 15, &["bsi"]).contains(&"bsi".to_owned()));

    let data = rich_data();
    let dir = tempdir()?;
    let output = country_cooperation(&data, LiftHeatmapOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1650, 1350))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "country_cooperation",
        STATIC_CHART_KIND,
        "country_cooperation.png",
    );
    assert_eq!(sidecar.keys()[4..], ["top", "dpi", "figsize"]);
    assert_eq!(
        sidecar.columns,
        vec!["a", "b", "docs", "lift", "meetings_a", "meetings_b"]
    );
    assert_eq!(sidecar.rows.len(), 4);
    let china_sweden = find_row(&sidecar, |row| row[0] == "China" && row[1] == "Sweden");
    assert_eq!(china_sweden[2], "6");
    assert_eq!(china_sweden[3], "2");
    assert_eq!(china_sweden[4], "6");
    assert_eq!(china_sweden[5], "12");

    let company_out = dir.path().join("company_cooperation.png");
    let output = company_cooperation(&data, LiftHeatmapOptions::default(), &company_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "company_cooperation",
        STATIC_CHART_KIND,
        "company_cooperation.png",
    );
    assert_eq!(sidecar.rows.len(), 4);
    let govs = find_row(&sidecar, |row| row[0] == "uk gov" && row[1] == "us gov");
    assert_eq!(govs[2], "6");
    assert_eq!(govs[3], "4");
    assert_eq!(govs[4], "6");
    assert_eq!(govs[5], "6");
    let delta_epsilon = find_row(&sidecar, |row| row[0] == "delta" && row[1] == "epsilon");
    assert_eq!(delta_epsilon[3], "4");

    let top_two = LiftHeatmapOptions {
        top: 2,
        ..LiftHeatmapOptions::default()
    };
    let cut_out = dir.path().join("top2.png");
    let output = company_cooperation(&data, top_two, &cut_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("top"), "2");
    assert_eq!(sidecar.rows.len(), 4);

    let empty = tempdir()?;
    let error = country_cooperation(
        &ContributionData::default(),
        LiftHeatmapOptions::default(),
        empty.path().join("none.png"),
    )
    .unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));
    Ok(())
}

// --- rework, lifecycle, cross-group ----------------------------------------

#[test]
fn rework_lifecycle_and_cross_group_cutoffs_ordering_and_rows() -> TestResult {
    let data = rich_data();
    let dir = tempdir()?;
    let output = rework_chart(&data, ReworkChartOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1950, 900))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "rework_rate",
        STATIC_CHART_KIND,
        "rework_rate.png",
    );
    assert_eq!(sidecar.keys()[4..], ["min_clean", "top", "dpi", "figsize"]);
    assert_eq!(sidecar.get("min_clean"), "10");
    assert_eq!(sidecar.get("top"), "25");
    assert_eq!(sidecar.rows.len(), 1);
    assert_eq!(
        sidecar.rows[0],
        vec!["acme", "Acme", "China", "15", "3", "18", "0.2"]
    );

    let cutoff = ReworkChartOptions {
        min_clean: 5.0,
        top: 2,
        ..ReworkChartOptions::default()
    };
    let cut_out = dir.path().join("cut.png");
    let output = rework_chart(&data, cutoff, &cut_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("min_clean"), "5");
    assert_eq!(sidecar.get("top"), "2");
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec!["acme", "gamma"]
    );
    assert_eq!(sidecar.rows[1][3], "9");
    assert_eq!(sidecar.rows[1][4], "3");
    assert_eq!(sidecar.rows[1][6], "0.333");
    let error = rework_chart(
        &data,
        ReworkChartOptions {
            min_clean: 100.0,
            ..ReworkChartOptions::default()
        },
        dir.path().join("none.png"),
    )
    .unwrap_err();
    assert!(matches!(error, ContributionRenderError::NoData));

    let output = lifecycle_chart(&data, LifecycleChartOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1950, 900))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "company_lifecycle",
        STATIC_CHART_KIND,
        "company_lifecycle.png",
    );
    assert_eq!(sidecar.keys()[4..], ["min_docs", "dpi", "figsize"]);
    assert_eq!(sidecar.get("min_docs"), "5");
    assert_eq!(sidecar.rows.len(), 6);
    assert_eq!(
        sidecar.rows[0],
        vec!["SA3#1-Berlin", "2024-01-01", "4", "4", "4", "0", "4"]
    );
    assert_eq!(
        sidecar.rows[5],
        vec!["SA3#6-Prague", "2025-01-15", "4", "4", "0", "4", "4"]
    );
    let lifecycle_cut = LifecycleChartOptions {
        min_docs: 10.0,
        ..LifecycleChartOptions::default()
    };
    let cut_out = dir.path().join("lifecycle_cut.png");
    let output = lifecycle_chart(&data, lifecycle_cut, &cut_out)?;
    let sidecar = read_sidecar(&output.image_path);
    assert_eq!(sidecar.get("min_docs"), "10");
    assert_eq!(sidecar.rows[0][6], "1");
    assert_eq!(sidecar.rows[0][2], "1");
    let empty = tempdir()?;
    assert!(matches!(
        lifecycle_chart(
            &ContributionData::default(),
            LifecycleChartOptions::default(),
            empty.path().join("none.png")
        )
        .unwrap_err(),
        ContributionRenderError::NoData
    ));

    let rows = cross_rows();
    let output = cross_group_chart(&rows, CrossGroupChartOptions::default(), dir.path())?;
    assert_image_dims(&output.image_path, (1950, 900))?;
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "company_cross_group",
        STATIC_CHART_KIND,
        "company_cross_group.png",
    );
    assert_eq!(sidecar.keys()[4..], ["presence", "dpi", "figsize"]);
    assert_eq!(sidecar.get("presence"), "confirmed_f2f");
    assert_eq!(
        sidecar.columns,
        vec![
            "key",
            "name",
            "country",
            "sa3_weight",
            "other_groups",
            "other_people",
            "sa3_people"
        ]
    );
    assert_eq!(
        sidecar.rows[0],
        vec!["acme", "Acme", "China", "15", "3", "5", "2"]
    );
    assert!(matches!(
        cross_group_chart(
            &[],
            CrossGroupChartOptions::default(),
            empty.path().join("none.png")
        )
        .unwrap_err(),
        ContributionRenderError::NoData
    ));
    Ok(())
}

// --- DB-level wrappers ------------------------------------------------------

#[test]
fn db_wrappers_render_all_groups_and_cross_group() -> TestResult {
    use glue_stats::analytics::cross_group_footprint_with;
    use glue_stats::render::cross_group_chart_from_db;
    use glue_stats::schema::ensure_stats_schema;
    use rusqlite::{params, Connection};

    let mut conn = Connection::open_in_memory()?;
    ensure_stats_schema(&mut conn)?;
    for (org_id, name, country) in [
        (1_i64, "Acme", "China"),
        (2_i64, "GermanyCo", "Germany"),
        (3_i64, "USCo", "United States"),
        (4_i64, "NCSC", "United Kingdom"),
        (5_i64, "NIST", "United States"),
    ] {
        conn.execute(
            "INSERT INTO org(org_id, canonical_name) VALUES (?1, ?2)",
            params![org_id, name],
        )?;
        conn.execute(
            "INSERT INTO org_ownership(org_id, version, registration_country, owner_country, \
             method, confidence, decided_at) VALUES (?1, 1, ?2, ?2, 'test', 1.0, '2024-01-01')",
            params![org_id, country],
        )?;
    }
    let mut person = 0_i64;
    let mut add_meeting = |mid: i64,
                           group_code: &str,
                           city: &str,
                           date: &str,
                           online: i64,
                           counts: &[(&str, i64)]|
     -> TestResult {
        conn.execute(
            "INSERT INTO meeting(meeting_id, group_code, type, title, short_title, start_date, \
             location, online, doc_count, cancelled, weight) \
             VALUES (?1, ?2, 'OR', ?3, ?3, ?4, ?5, ?6, 0, 0, 1.0)",
            params![mid, group_code, format!("M{mid}"), date, city, online],
        )?;
        let org_ids: BTreeMap<&str, i64> = BTreeMap::from([
            ("Acme", 1),
            ("GermanyCo", 2),
            ("USCo", 3),
            ("NCSC", 4),
            ("NIST", 5),
        ]);
        for (name, count) in counts {
            for _ in 0..*count {
                person += 1;
                conn.execute(
                    "INSERT INTO attendance(person_id, meeting_id, hiring_org_id, presence_type, \
                     presence_confirmed, resolution_version) VALUES (?1, ?2, ?3, 2, 1, 1)",
                    params![person, mid, org_ids[name]],
                )?;
            }
        }
        Ok(())
    };
    for index in 1..=3 {
        add_meeting(
            index,
            "SA3",
            "Berlin",
            &format!("2024-0{index}-01"),
            0,
            &[("Acme", 100), ("GermanyCo", 900), ("NCSC", 15), ("NIST", 5)],
        )?;
    }
    for index in 4..=5 {
        add_meeting(
            index,
            "SA3",
            "Dallas",
            &format!("2024-0{index}-01"),
            0,
            &[
                ("USCo", 800),
                ("Acme", 10),
                ("GermanyCo", 190),
                ("NCSC", 3),
                ("NIST", 1),
            ],
        )?;
    }
    add_meeting(
        6,
        "RAN2",
        "Prague",
        "2024-06-01",
        0,
        &[("Acme", 2), ("GermanyCo", 1)],
    )?;

    let dir = tempdir()?;
    let output = glue_stats::render::negative_host_effect_all_chart_from_db(
        &conn,
        None,
        NegativeHostEffectOptions::default(),
        dir.path(),
    )?;
    assert_eq!(
        output.image_path,
        dir.path().join("negative_host_effect_all.png")
    );
    assert!(downloads_sidecar_exists(&output.image_path));
    let sidecar = read_sidecar(&output.image_path);
    assert_header(
        &sidecar,
        "negative_host_effect_all",
        STATIC_CHART_KIND,
        "negative_host_effect_all.png",
    );
    assert_eq!(sidecar.get("meetings_total"), "6");
    assert_eq!(sidecar.get("meetings_used"), "6");
    let by_year_paths =
        glue_stats::render::negative_host_effect_all_by_year_charts_from_db(&conn, dir.path())?;
    assert_eq!(by_year_paths.len(), 1);
    assert_eq!(
        by_year_paths[0].file_name().unwrap().to_string_lossy(),
        "negative_host_effect_all_2024.png"
    );

    let data = ContributionData {
        parts: vec![part(
            1,
            "SA3#1-Berlin",
            "Acme",
            "acme",
            "China",
            1.0,
            true,
            "positive",
            "pCR",
            "33.501",
            &["WI-1"],
        )],
        ..ContributionData::default()
    };
    let footprint = cross_group_footprint_with(&data.parts, &conn, 20, Presence::ConfirmedF2f)?;
    assert_eq!(footprint.len(), 1);
    assert_eq!(footprint[0].other_groups, 1);
    assert_eq!(footprint[0].other_people, 2);
    let cross_out = dir.path().join("cross.png");
    let cross = cross_group_chart_from_db(
        &data,
        &conn,
        20,
        Presence::ConfirmedF2f,
        CrossGroupChartOptions::default(),
        &cross_out,
    )?;
    assert!(downloads_sidecar_exists(&cross.image_path));
    let sidecar = read_sidecar(&cross.image_path);
    assert_header(
        &sidecar,
        "company_cross_group",
        STATIC_CHART_KIND,
        "cross.png",
    );
    assert_eq!(sidecar.rows.len(), 1);
    assert_eq!(sidecar.rows[0][0], "acme");
    assert_eq!(sidecar.rows[0][4], "1");
    Ok(())
}

fn downloads_sidecar_exists(image: &Path) -> bool {
    image.with_extension("txt").is_file()
}
