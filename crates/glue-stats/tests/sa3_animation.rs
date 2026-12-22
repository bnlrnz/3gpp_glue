//! SA3 timeline animation tests (P4-11): frame building, preparation,
//! recipes, deterministic GIF output, exact sidecars, raw CSV and dry runs.
//!
//! All workbooks are synthetic/offline, output goes to tempdirs, and no
//! network/Python/LibreOffice is used.

use std::error::Error;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;

use glue_core::sidecar::Sidecar;
use glue_stats::render::{AnimationScale, OTHER_COLOR, TAB20};
use glue_stats::sa3::{
    animation_final_values, build_animation_sidecar, build_frames, build_render_frames,
    build_rich_options, compute_meeting, frame_data_csv, parse_animation_scale,
    parse_animation_variant, prepare_frames, render_all_animations, render_animation,
    render_animation_from_directory, AnimateOptions, AnimationError, AnimationMode, AnimationSort,
    MeetingEntry, MeetingMetrics, StaticVariant, TdocWorkbook, ANIMATION_CHART_KEYS,
    BSI_SOURCE_REGEX, REQUIRED_COLUMNS,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const LABELS: [&str; 3] = ["SA3#109-Toulouse", "SA3#110-Athens", "SA3#111-Berlin"];
const LABELS_JOINED: &str = "SA3#109-Toulouse; SA3#110-Athens; SA3#111-Berlin";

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

fn entries() -> Vec<MeetingEntry> {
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

fn workbook(rows: &[[&str; 8]]) -> TdocWorkbook {
    TdocWorkbook::from_rows(REQUIRED_COLUMNS.iter().copied(), rows.iter().copied())
        .expect("synthetic TDoc workbook")
}

fn fixture_workbooks() -> Vec<TdocWorkbook> {
    vec![workbook(&M1_ROWS), workbook(&M2_ROWS), workbook(&M3_ROWS)]
}

fn fixture_metrics(unclean: bool) -> Vec<MeetingMetrics> {
    fixture_workbooks()
        .iter()
        .map(|workbook| compute_meeting(workbook, BSI_SOURCE_REGEX, unclean).unwrap())
        .collect()
}

fn small_options(graph: &str, output: &Path) -> AnimateOptions {
    AnimateOptions {
        graph: graph.to_owned(),
        output: Some(output.to_path_buf()),
        dpi: 40,
        figsize: Some((5.0, 3.5)),
        ..AnimateOptions::default()
    }
}

type TestResult = Result<(), Box<dyn Error>>;

struct DecodedGifFrame {
    delay: u16,
    width: u16,
    height: u16,
}

struct DecodedGif {
    width: u16,
    height: u16,
    repeat: gif::Repeat,
    frames: Vec<DecodedGifFrame>,
}

fn decode_gif(bytes: &[u8]) -> Result<DecodedGif, Box<dyn Error>> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(Cursor::new(bytes))?;
    let width = decoder.width();
    let height = decoder.height();
    let repeat = decoder.repeat();
    let mut frames = Vec::new();
    while let Some(frame) = decoder.read_next_frame()? {
        frames.push(DecodedGifFrame {
            delay: frame.delay,
            width: frame.width,
            height: frame.height,
        });
    }
    Ok(DecodedGif {
        width,
        height,
        repeat,
        frames,
    })
}

fn pair(key: &str, value: impl Into<String>) -> (String, String) {
    (key.to_owned(), value.into())
}

fn expected_sidecar_text(
    meta: &[(String, String)],
    columns: &[String],
    rows: &[Vec<String>],
) -> String {
    let mut text = String::new();
    for (key, value) in meta {
        text.push_str("# ");
        text.push_str(key);
        text.push_str(": ");
        text.push_str(value);
        text.push('\n');
    }
    text.push_str("# ---\n");
    text.push_str(&columns.join(","));
    text.push('\n');
    for row in rows {
        text.push_str(&row.join(","));
        text.push('\n');
    }
    text
}

fn sidecar_rows(rows: &[&[&str]]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(|cell| (*cell).to_owned()).collect())
        .collect()
}

fn frame_rows(data: &[&[&str]]) -> Vec<Vec<String>> {
    sidecar_rows(data)
}

#[allow(clippy::too_many_arguments)]
fn common_sidecar_meta(
    graph: &str,
    variant: &str,
    chart_type: &str,
    top: &str,
    min_value: Option<&str>,
    allocation_title: &str,
    dpi: &str,
    figsize: &str,
    frames_count: &str,
    first_label: &str,
    last_label: &str,
) -> Vec<(String, String)> {
    let mut meta = vec![
        pair("chart_class", format!("{graph}_timeline")),
        pair("kind", "animation_timeline"),
        pair(
            "description",
            glue_stats::sa3::description_for(&format!("{graph}_timeline"))
                .expect("timeline description"),
        ),
        pair("image_file", format!("{graph}_timeline.gif")),
        pair("variant", variant),
        pair("source", "BSI"),
        pair("chart_type", chart_type),
        pair("mode", "cumulative"),
        pair("top", top),
    ];
    if let Some(min_value) = min_value {
        meta.push(pair("min_value", min_value));
    }
    meta.extend([
        pair("sort", "final"),
        pair("scale", "fixed"),
        pair("frame_duration_s", "1.0"),
        pair("hold_first_s", "0.0"),
        pair("hold_last_s", "3.0"),
        pair("loop", "True"),
        pair("labels_shown", "True"),
        pair("title", allocation_title),
        pair("dpi", dpi),
        pair("figsize", figsize),
        pair("frames_count", frames_count),
        pair("meetings_count", frames_count),
        pair("meetings_first", first_label),
        pair("meetings_last", last_label),
        pair(
            "meetings",
            if frames_count == "3" {
                LABELS_JOINED
            } else {
                first_label
            },
        ),
        pair(
            "data_format",
            "long (frame, meeting, series, category, value); values as displayed, including Other folding for --top",
        ),
        pair("source_filter", BSI_SOURCE_REGEX),
    ]);
    meta
}

fn assert_exact_sidecar(path: &Path, meta: &[(String, String)], rows: &[Vec<String>]) {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read sidecar {}: {error}", path.display()));
    assert!(!text.contains('\r'), "sidecar must use LF");
    let columns = vec![
        "frame".to_owned(),
        "meeting".to_owned(),
        "series".to_owned(),
        "category".to_owned(),
        "value".to_owned(),
    ];
    let expected = expected_sidecar_text(meta, &columns, rows);
    assert_eq!(text, expected, "exact sidecar text for {}", path.display());
    let parsed = Sidecar::parse(&text).expect("sidecar parses");
    let parsed_meta: Vec<(&str, &str)> = parsed
        .metadata()
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let expected_meta: Vec<(&str, &str)> = meta
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    assert_eq!(parsed_meta, expected_meta);
}

// --- build_frames ---------------------------------------------------------

#[test]
fn build_frames_per_meeting_cumulative_single_and_secondary() {
    let entries = entries();
    let metrics = fixture_metrics(false);

    let cumulative = build_frames("meetings", &entries, &metrics, AnimationMode::Cumulative)
        .expect("cumulative meetings");
    assert_eq!(cumulative.len(), 3);
    assert_eq!(cumulative[0].label, LABELS[0]);
    assert_eq!(
        cumulative[0].values,
        vec![
            (LABELS[0].to_owned(), 3),
            (LABELS[1].to_owned(), 0),
            (LABELS[2].to_owned(), 0),
        ]
    );
    assert_eq!(
        cumulative[1].values,
        vec![
            (LABELS[0].to_owned(), 3),
            (LABELS[1].to_owned(), 2),
            (LABELS[2].to_owned(), 0),
        ]
    );
    assert_eq!(
        cumulative[2].values,
        vec![
            (LABELS[0].to_owned(), 3),
            (LABELS[1].to_owned(), 2),
            (LABELS[2].to_owned(), 2),
        ]
    );
    assert!(cumulative.iter().all(|frame| frame.secondary.is_none()));
    assert!(cumulative
        .iter()
        .all(|frame| frame.primary_name == "value" && frame.secondary_name == "positive"));

    let single = build_frames("meetings", &entries, &metrics, AnimationMode::Single)
        .expect("single meetings");
    for (index, frame) in single.iter().enumerate() {
        for (position, label) in LABELS.iter().enumerate() {
            let expected = if position == index {
                metrics[index].bsi_count
            } else {
                0
            };
            assert_eq!(
                frame
                    .values
                    .iter()
                    .find(|(key, _)| key == label)
                    .map(|(_, value)| *value),
                Some(expected)
            );
        }
    }

    let positive = build_frames(
        "meetings-positive",
        &entries,
        &metrics,
        AnimationMode::Cumulative,
    )
    .expect("cumulative positive");
    assert_eq!(
        positive[0].secondary,
        Some(vec![
            (LABELS[0].to_owned(), 3),
            (LABELS[1].to_owned(), 0),
            (LABELS[2].to_owned(), 0),
        ])
    );
    assert_eq!(
        positive[2].secondary,
        Some(vec![
            (LABELS[0].to_owned(), 3),
            (LABELS[1].to_owned(), 2),
            (LABELS[2].to_owned(), 2),
        ])
    );
    assert_eq!(
        positive[2].values,
        vec![
            (LABELS[0].to_owned(), 3),
            (LABELS[1].to_owned(), 2),
            (LABELS[2].to_owned(), 2),
        ]
    );

    let single_positive = build_frames(
        "meetings-positive",
        &entries,
        &metrics,
        AnimationMode::Single,
    )
    .expect("single positive");
    assert_eq!(
        single_positive[1].secondary,
        Some(vec![
            (LABELS[0].to_owned(), 0),
            (LABELS[1].to_owned(), 2),
            (LABELS[2].to_owned(), 0),
        ])
    );

    // Cumulative per-meeting final values equal the single meeting value; the
    // secondary-aware final values add secondary into the primary totals.
    let final_values =
        animation_final_values(&cumulative, AnimationMode::Cumulative, false).unwrap();
    assert_eq!(
        final_values,
        vec![
            (LABELS[0].to_owned(), 3),
            (LABELS[1].to_owned(), 2),
            (LABELS[2].to_owned(), 2),
        ]
    );
    let combined = animation_final_values(&positive, AnimationMode::Cumulative, true).unwrap();
    assert_eq!(
        combined,
        vec![
            (LABELS[0].to_owned(), 6),
            (LABELS[1].to_owned(), 4),
            (LABELS[2].to_owned(), 4),
        ]
    );
}

fn synthetic_metric(
    bsi_count: i64,
    spec: &[(&str, i64)],
    wi: &[(&str, i64)],
    scas: &[(&str, i64)],
    delegate: &[(&str, i64)],
    coop: &[(&str, i64)],
) -> MeetingMetrics {
    let convert = |items: &[(&str, i64)]| {
        items
            .iter()
            .map(|(key, value)| ((*key).to_owned(), *value))
            .collect()
    };
    MeetingMetrics {
        bsi_total: bsi_count,
        bsi_clean: bsi_count,
        bsi_count,
        bsi_positive: 0,
        spec: convert(spec),
        wi: convert(wi),
        agenda: Vec::new(),
        scas: convert(scas),
        delegate: convert(delegate),
        coop: convert(coop),
    }
}

#[test]
fn build_frames_aggregate_graphs_cumulative_single_and_coop_case_merge() {
    let entries = entries();
    let metrics = vec![
        synthetic_metric(
            3,
            &[("33.501", 2), ("33.226", 1)],
            &[("WI-A", 2)],
            &[("Nokia", 1), ("ZTE", 2)],
            &[("Ben Lorenz", 1)],
            &[("acme", 2)],
        ),
        synthetic_metric(
            2,
            &[("33.501", 1), ("33.117", 1)],
            &[("WI-A", 1), ("WI-B", 1)],
            &[("Nokia", 2)],
            &[("Ben Lorenz", 2)],
            &[("ACME", 3)],
        ),
        synthetic_metric(
            4,
            &[("33.226", 2)],
            &[("WI-C", 3)],
            &[("ZTE", 1)],
            &[("Joerg Andreas", 1)],
            &[("ACME", 1), ("Beta", 2)],
        ),
    ];

    let spec = build_frames("spec", &entries, &metrics, AnimationMode::Cumulative).unwrap();
    assert_eq!(
        spec[0].values,
        vec![("33.501".to_owned(), 2), ("33.226".to_owned(), 1)]
    );
    assert_eq!(
        spec[1].values,
        vec![
            ("33.501".to_owned(), 3),
            ("33.226".to_owned(), 1),
            ("33.117".to_owned(), 1),
        ]
    );
    assert_eq!(
        spec[2].values,
        vec![
            ("33.501".to_owned(), 3),
            ("33.226".to_owned(), 3),
            ("33.117".to_owned(), 1),
        ]
    );
    let spec_single = build_frames("spec", &entries, &metrics, AnimationMode::Single).unwrap();
    assert_eq!(
        spec_single[1].values,
        vec![("33.501".to_owned(), 1), ("33.117".to_owned(), 1)]
    );

    let wi = build_frames("wi", &entries, &metrics, AnimationMode::Single).unwrap();
    assert_eq!(
        wi[1].values,
        vec![("WI-A".to_owned(), 1), ("WI-B".to_owned(), 1)]
    );
    let scas = build_frames("scas", &entries, &metrics, AnimationMode::Cumulative).unwrap();
    assert_eq!(
        scas[2].values,
        vec![("Nokia".to_owned(), 3), ("ZTE".to_owned(), 3),]
    );
    let delegate = build_frames("delegate", &entries, &metrics, AnimationMode::Cumulative).unwrap();
    assert_eq!(
        delegate[2].values,
        vec![
            ("Ben Lorenz".to_owned(), 3),
            ("Joerg Andreas".to_owned(), 1),
        ]
    );

    // Coop case variants are merged after each cumulative sum.
    let coop = build_frames("coop", &entries, &metrics, AnimationMode::Cumulative).unwrap();
    assert_eq!(coop[0].values, vec![("acme".to_owned(), 2)]);
    assert_eq!(coop[1].values, vec![("ACME".to_owned(), 5)]);
    assert_eq!(
        coop[2].values,
        vec![("ACME".to_owned(), 6), ("Beta".to_owned(), 2)]
    );
    let coop_single = build_frames("coop", &entries, &metrics, AnimationMode::Single).unwrap();
    assert_eq!(coop_single[1].values, vec![("ACME".to_owned(), 3)]);

    let error = build_frames("nope", &entries, &metrics, AnimationMode::Cumulative)
        .expect_err("unknown graph");
    assert!(matches!(error, AnimationError::UnknownGraph(ref key) if key == "nope"));
    let error = build_frames("spec", &entries, &metrics[..2], AnimationMode::Cumulative)
        .expect_err("mismatch");
    assert!(matches!(
        error,
        AnimationError::MeetingsMetricsMismatch {
            meetings: 3,
            metrics: 2
        }
    ));
}

// --- prepare_frames -------------------------------------------------------

#[test]
fn prepare_frames_coop_min_value_top_precedence_and_folding() {
    let frames = vec![glue_stats::sa3::Frame::new(
        "M1",
        vec![
            ("A".to_owned(), 10),
            ("B".to_owned(), 6),
            ("C".to_owned(), 5),
            ("D".to_owned(), 1),
        ],
    )];
    let prepared = prepare_frames(
        "coop",
        frames.clone(),
        AnimationMode::Cumulative,
        15,
        AnimationSort::Final,
        6,
    )
    .unwrap();
    assert_eq!(prepared.order, vec!["A", "B", "Other"]);
    assert_eq!(
        prepared.frames[0].values,
        vec![
            ("A".to_owned(), 10),
            ("B".to_owned(), 6),
            ("Other".to_owned(), 6)
        ]
    );

    let top2 = prepare_frames(
        "spec",
        vec![glue_stats::sa3::Frame::new(
            "M1",
            vec![
                ("A".to_owned(), 10),
                ("B".to_owned(), 6),
                ("C".to_owned(), 5),
            ],
        )],
        AnimationMode::Cumulative,
        2,
        AnimationSort::Final,
        0,
    )
    .unwrap();
    assert_eq!(top2.order, vec!["A", "B", "Other"]);
    assert_eq!(top2.frames[0].values.last(), Some(&("Other".to_owned(), 5)));

    // min_value takes precedence over top.
    let min_over_top = prepare_frames(
        "coop",
        frames.clone(),
        AnimationMode::Cumulative,
        1,
        AnimationSort::Final,
        6,
    )
    .unwrap();
    assert_eq!(min_over_top.order, vec!["A", "B", "Other"]);
    assert_eq!(
        min_over_top.frames[0].values,
        vec![
            ("A".to_owned(), 10),
            ("B".to_owned(), 6),
            ("Other".to_owned(), 6)
        ]
    );

    // All categories kept: no folding, values untouched.
    let all = prepare_frames(
        "spec",
        vec![glue_stats::sa3::Frame::new(
            "M1",
            vec![("A".to_owned(), 10), ("B".to_owned(), 1)],
        )],
        AnimationMode::Cumulative,
        15,
        AnimationSort::Final,
        0,
    )
    .unwrap();
    assert_eq!(all.order, vec!["A", "B"]);
    assert_eq!(
        all.frames[0].values,
        vec![("A".to_owned(), 10), ("B".to_owned(), 1)]
    );
    assert!(!all.order.contains(&"Other".to_owned()));

    // Folding only appends "Other" when the folded sum is nonzero.
    let zero_other = prepare_frames(
        "scas",
        vec![glue_stats::sa3::Frame::new(
            "M1",
            vec![("A".to_owned(), 10), ("B".to_owned(), 0)],
        )],
        AnimationMode::Cumulative,
        1,
        AnimationSort::Final,
        0,
    )
    .unwrap();
    assert_eq!(zero_other.order, vec!["A"]);
    assert_eq!(zero_other.frames[0].values, vec![("A".to_owned(), 10)]);
    assert!(!zero_other.order.contains(&"Other".to_owned()));
}

#[test]
fn prepare_frames_sort_name_colors_and_per_meeting_not_folded() {
    // Keep A and Z, fold the tail into Other; name sort places Other between
    // A and Z, proving colours index the final order and Other is always grey.
    let frames = vec![glue_stats::sa3::Frame::new(
        "M1",
        vec![
            ("A".to_owned(), 10),
            ("Z".to_owned(), 6),
            ("C".to_owned(), 5),
        ],
    )];
    let prepared = prepare_frames(
        "coop",
        frames,
        AnimationMode::Cumulative,
        15,
        AnimationSort::Name,
        6,
    )
    .unwrap();
    assert_eq!(prepared.order, vec!["A", "Other", "Z"]);
    assert_eq!(prepared.colors, vec![TAB20[0], OTHER_COLOR, TAB20[2]]);
    assert_eq!(prepared.color_for("Other"), Some(OTHER_COLOR));
    assert_eq!(prepared.color_for("Z"), Some(TAB20[2]));

    let meeting_entries = entries();
    let metrics = fixture_metrics(false);
    let frames = build_frames(
        "meetings",
        &meeting_entries,
        &metrics,
        AnimationMode::Cumulative,
    )
    .unwrap();
    for sort in [
        AnimationSort::Final,
        AnimationSort::Frame,
        AnimationSort::Name,
    ] {
        let prepared = prepare_frames(
            "meetings",
            frames.clone(),
            AnimationMode::Cumulative,
            1,
            sort,
            6,
        )
        .unwrap();
        assert_eq!(
            prepared.order,
            vec![LABELS[0], LABELS[1], LABELS[2]],
            "per-meeting order ignores sort/top/min folding"
        );
        assert!(prepared
            .frames
            .iter()
            .all(|frame| frame.values.len() == 3
                && !frame.values.iter().any(|(key, _)| key == "Other")));
    }

    // sort=frame shares the base order/colors with sort=final.
    let metrics = fixture_metrics(false);
    let frames = build_frames(
        "delegate",
        &meeting_entries,
        &metrics,
        AnimationMode::Cumulative,
    )
    .unwrap();
    let final_prepared = prepare_frames(
        "delegate",
        frames.clone(),
        AnimationMode::Cumulative,
        15,
        AnimationSort::Final,
        0,
    )
    .unwrap();
    let frame_prepared = prepare_frames(
        "delegate",
        frames,
        AnimationMode::Cumulative,
        15,
        AnimationSort::Frame,
        0,
    )
    .unwrap();
    assert_eq!(final_prepared.order, frame_prepared.order);
    assert_eq!(final_prepared.colors, frame_prepared.colors);
    assert_eq!(
        final_prepared.order,
        vec![
            "Ben Lorenz",
            "Joerg Andreas",
            "Michael Doubrava",
            "Andreas Pashalidis",
            "Lisanne Gebhardt"
        ]
    );

    let error = prepare_frames(
        "spec",
        Vec::new(),
        AnimationMode::Cumulative,
        15,
        AnimationSort::Final,
        0,
    )
    .expect_err("empty frames");
    assert!(matches!(error, AnimationError::EmptyFrames));
}

// --- sidecar goldens and recipe rendering ---------------------------------

fn expected_meetings_meta() -> Vec<(String, String)> {
    common_sidecar_meta(
        "meetings",
        "clean",
        "bar",
        "15",
        None,
        "BSI Contributions per Meeting",
        "40",
        "5x3.5",
        "3",
        LABELS[0],
        LABELS[2],
    )
}

fn expected_meetings_rows() -> Vec<Vec<String>> {
    frame_rows(&[
        &["1", LABELS[0], "value", LABELS[0], "3"],
        &["1", LABELS[0], "value", LABELS[1], "0"],
        &["1", LABELS[0], "value", LABELS[2], "0"],
        &["2", LABELS[1], "value", LABELS[0], "3"],
        &["2", LABELS[1], "value", LABELS[1], "2"],
        &["2", LABELS[1], "value", LABELS[2], "0"],
        &["3", LABELS[2], "value", LABELS[0], "3"],
        &["3", LABELS[2], "value", LABELS[1], "2"],
        &["3", LABELS[2], "value", LABELS[2], "2"],
    ])
}

fn expected_positive_meta() -> Vec<(String, String)> {
    common_sidecar_meta(
        "meetings-positive",
        "clean",
        "bar_overlay_positive",
        "15",
        None,
        "BSI Contributions per Meeting (positive outcome)",
        "40",
        "5x3.5",
        "3",
        LABELS[0],
        LABELS[2],
    )
}

fn expected_positive_rows() -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for (index, counts) in [[3_i64, 0, 0], [3, 2, 0], [3, 2, 2]]
        .into_iter()
        .enumerate()
    {
        let label = LABELS[index];
        let frame_number = (index + 1).to_string();
        for (position, category) in LABELS.iter().enumerate() {
            rows.push(vec![
                frame_number.clone(),
                label.to_owned(),
                "value".to_owned(),
                (*category).to_owned(),
                counts[position].to_string(),
            ]);
        }
        for (position, category) in LABELS.iter().enumerate() {
            rows.push(vec![
                frame_number.clone(),
                label.to_owned(),
                "positive".to_owned(),
                (*category).to_owned(),
                counts[position].to_string(),
            ]);
        }
    }
    rows
}

fn expected_spec_meta() -> Vec<(String, String)> {
    common_sidecar_meta(
        "spec",
        "clean",
        "bar",
        "15",
        None,
        "Contributions of BSI to the specifications",
        "40",
        "5x3.5",
        "3",
        LABELS[0],
        LABELS[2],
    )
}

fn expected_spec_rows() -> Vec<Vec<String>> {
    frame_rows(&[
        &["1", LABELS[0], "value", "33.501", "2"],
        &["1", LABELS[0], "value", "33.226", "1"],
        &["2", LABELS[1], "value", "33.501", "3"],
        &["2", LABELS[1], "value", "33.226", "1"],
        &["2", LABELS[1], "value", "33.117", "1"],
        &["3", LABELS[2], "value", "33.501", "4"],
        &["3", LABELS[2], "value", "33.226", "2"],
        &["3", LABELS[2], "value", "33.117", "1"],
    ])
}

fn expected_delegate_meta() -> Vec<(String, String)> {
    common_sidecar_meta(
        "delegate",
        "clean",
        "bar",
        "15",
        None,
        "Contributions per delegate",
        "40",
        "5x3.5",
        "3",
        LABELS[0],
        LABELS[2],
    )
}

fn expected_delegate_rows() -> Vec<Vec<String>> {
    let delegates = [
        "Joerg Andreas",
        "Ben Lorenz",
        "Michael Doubrava",
        "Andreas Pashalidis",
        "Lisanne Gebhardt",
    ];
    let mut rows = Vec::new();
    for (index, (label, counts)) in [
        (LABELS[0], [0, 2, 1, 0, 0]),
        (LABELS[1], [0, 4, 1, 0, 0]),
        (LABELS[2], [1, 5, 1, 0, 0]),
    ]
    .into_iter()
    .enumerate()
    {
        let frame = (index + 1).to_string();
        for (name, count) in delegates.iter().zip(counts) {
            rows.push(vec![
                frame.clone(),
                label.to_owned(),
                "value".to_owned(),
                (*name).to_owned(),
                count.to_string(),
            ]);
        }
    }
    rows
}

fn expected_coop_default_meta() -> Vec<(String, String)> {
    common_sidecar_meta(
        "coop",
        "clean",
        "bar",
        "15",
        Some("6"),
        "Contributions with cooperations",
        "40",
        "5x3.5",
        "3",
        LABELS[0],
        LABELS[2],
    )
}

fn expected_coop_default_rows() -> Vec<Vec<String>> {
    frame_rows(&[
        &["1", LABELS[0], "value", "Other", "2"],
        &["2", LABELS[1], "value", "Other", "3"],
        &["3", LABELS[2], "value", "Other", "4"],
    ])
}

fn expected_coop_unfolded_meta() -> Vec<(String, String)> {
    common_sidecar_meta(
        "coop",
        "clean",
        "bar",
        "15",
        None,
        "Contributions with cooperations",
        "40",
        "5x3.5",
        "3",
        LABELS[0],
        LABELS[2],
    )
}

fn expected_coop_unfolded_rows() -> Vec<Vec<String>> {
    frame_rows(&[
        &["1", LABELS[0], "value", "Nokia", "2"],
        &["2", LABELS[1], "value", "Nokia", "2"],
        &["2", LABELS[1], "value", "vivo", "1"],
        &["3", LABELS[2], "value", "Nokia", "2"],
        &["3", LABELS[2], "value", "Vivo", "2"],
    ])
}

#[test]
fn exact_sidecar_goldens_for_all_animation_graphs() -> TestResult {
    let entries = entries();
    let workbooks = fixture_workbooks();
    let directory = tempdir()?;

    type SidecarCase = (
        &'static str,
        AnimateOptions,
        fn() -> Vec<(String, String)>,
        fn() -> Vec<Vec<String>>,
    );
    let cases: Vec<SidecarCase> = vec![
        (
            "meetings",
            small_options("meetings", &directory.path().join("meetings_timeline")),
            expected_meetings_meta,
            expected_meetings_rows,
        ),
        (
            "meetings-positive",
            small_options(
                "meetings-positive",
                &directory.path().join("meetings-positive_timeline"),
            ),
            expected_positive_meta,
            expected_positive_rows,
        ),
        (
            "spec",
            small_options("spec", &directory.path().join("spec_timeline")),
            expected_spec_meta,
            expected_spec_rows,
        ),
        (
            "delegate",
            small_options("delegate", &directory.path().join("delegate_timeline")),
            expected_delegate_meta,
            expected_delegate_rows,
        ),
        (
            "coop",
            small_options("coop", &directory.path().join("coop_timeline")),
            expected_coop_default_meta,
            expected_coop_default_rows,
        ),
        (
            "coop",
            AnimateOptions {
                min_value: Some(0),
                ..small_options("coop", &directory.path().join("unfolded/coop_timeline"))
            },
            expected_coop_unfolded_meta,
            expected_coop_unfolded_rows,
        ),
    ];

    for (graph, options, meta, rows) in cases {
        let output = render_animation(&entries, &workbooks, &options)?;
        let gif_path = &output.output_path;
        let gif = fs::read(gif_path)?;
        assert_eq!(&gif[..6], b"GIF89a");
        let sidecar_path = output.sidecar_path.expect("sidecar written");
        assert_eq!(sidecar_path, gif_path.with_extension("txt"));
        assert_exact_sidecar(&sidecar_path, &meta(), &rows());
        assert_eq!(output.graph, graph);
        assert!(output.dry_run.is_none());
    }

    // Direct sidecar builder without source_filter omits the setting.
    let metrics = fixture_metrics(false);
    let frames = build_frames("spec", &entries, &metrics, AnimationMode::Cumulative)?;
    let prepared = prepare_frames(
        "spec",
        frames,
        AnimationMode::Cumulative,
        15,
        AnimationSort::Final,
        0,
    )?;
    let options = AnimateOptions::new("spec");
    let sidecar = build_animation_sidecar(
        "spec",
        &prepared.frames,
        &options,
        AnimationMode::Cumulative,
        "BSI",
        "Contributions of BSI to the specifications",
        (12.0, 7.0),
        None,
    )?;
    let text = sidecar.render_text(Path::new("out/spec_timeline.gif"))?;
    assert!(text.contains("# figsize: 12x7\n"));
    assert!(text.contains("# frame_duration_s: 1.0\n"));
    assert!(text.contains("# hold_first_s: 0.0\n"));
    assert!(text.contains("# hold_last_s: 3.0\n"));
    assert!(text.contains("# loop: True\n"));
    assert!(text.ends_with("3,SA3#111-Berlin,value,33.117,1\n"));
    assert!(!text.contains("source_filter"));
    assert!(!text.contains("min_value"));
    Ok(())
}

#[test]
fn unclean_variant_and_custom_title_sidecars_and_metric_differences() -> TestResult {
    let entries = entries();
    let workbooks = fixture_workbooks();
    let directory = tempdir()?;

    let clean = render_animation(
        &entries,
        &workbooks,
        &small_options("spec", &directory.path().join("clean/spec")),
    )?;
    let unclean_options = AnimateOptions {
        variant: StaticVariant::Unclean,
        ..small_options("spec", &directory.path().join("unclean/spec"))
    };
    let unclean = render_animation(&entries, &workbooks, &unclean_options)?;
    let clean_text = fs::read_to_string(clean.sidecar_path.as_ref().unwrap())?;
    let unclean_text = fs::read_to_string(unclean.sidecar_path.as_ref().unwrap())?;
    assert!(clean_text.contains("# variant: clean\n"));
    assert!(clean_text.contains("# title: Contributions of BSI to the specifications\n"));
    assert!(unclean_text.contains("# variant: unclean\n"));
    assert!(
        unclean_text.contains("# title: [unclean] Contributions of BSI to the specifications\n")
    );
    assert!(unclean_text.contains("# ---\nframe,meeting,series,category,value\n"));
    assert_ne!(
        clean_text.split("# ---\n").nth(1),
        unclean_text.split("# ---\n").nth(1)
    );

    // Custom title override replaces the default verbatim (no unclean prefix)
    // while the class description remains the timeline description.
    let custom_options = AnimateOptions {
        variant: StaticVariant::Unclean,
        title: Some("Custom timeline title".to_owned()),
        ..small_options("spec", &directory.path().join("custom/spec"))
    };
    let custom = render_animation(&entries, &workbooks, &custom_options)?;
    let custom_text = fs::read_to_string(custom.sidecar_path.as_ref().unwrap())?;
    assert!(custom_text.contains("# title: Custom timeline title\n"));
    assert!(custom_text.contains(&format!(
        "# description: {}\n",
        glue_stats::sa3::description_for("spec_timeline").unwrap()
    )));
    assert!(!custom_text.contains("[unclean]"));

    // Empty title falls back to the default like Python `args.title or ...`.
    let empty_title = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            title: Some(String::new()),
            ..small_options("spec", &directory.path().join("empty/spec"))
        },
    )?;
    let empty_text = fs::read_to_string(empty_title.sidecar_path.as_ref().unwrap())?;
    assert!(empty_text.contains("# title: Contributions of BSI to the specifications\n"));

    // Intentional clean revision filtering difference for delegate/coop.
    let clean_delegate = render_animation(
        &entries,
        &workbooks,
        &small_options("delegate", &directory.path().join("clean/delegate")),
    )?;
    let unclean_delegate = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            variant: StaticVariant::Unclean,
            ..small_options("delegate", &directory.path().join("unclean/delegate"))
        },
    )?;
    let clean_delegate_text = fs::read_to_string(clean_delegate.sidecar_path.as_ref().unwrap())?;
    let unclean_delegate_text =
        fs::read_to_string(unclean_delegate.sidecar_path.as_ref().unwrap())?;
    assert!(clean_delegate_text.contains("3,SA3#111-Berlin,value,Joerg Andreas,1\n"));
    assert!(clean_delegate_text.contains("3,SA3#111-Berlin,value,Lisanne Gebhardt,0\n"));
    assert!(unclean_delegate_text.contains("3,SA3#111-Berlin,value,Joerg Andreas,2\n"));
    assert!(unclean_delegate_text.contains("3,SA3#111-Berlin,value,Lisanne Gebhardt,1\n"));

    let clean_coop = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            min_value: Some(0),
            ..small_options("coop", &directory.path().join("clean/coop"))
        },
    )?;
    let unclean_coop = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            variant: StaticVariant::Unclean,
            min_value: Some(0),
            ..small_options("coop", &directory.path().join("unclean/coop"))
        },
    )?;
    let clean_coop_text = fs::read_to_string(clean_coop.sidecar_path.as_ref().unwrap())?;
    let unclean_coop_text = fs::read_to_string(unclean_coop.sidecar_path.as_ref().unwrap())?;
    assert_ne!(
        clean_coop_text.split("# ---\n").nth(1),
        unclean_coop_text.split("# ---\n").nth(1)
    );
    assert!(unclean_coop_text.contains(",Other,") || unclean_coop_text.contains(",Nokia,"));
    Ok(())
}

// --- full render behavior -------------------------------------------------

#[test]
fn render_gif_dimensions_delays_holds_loop_determinism_and_suffix() -> TestResult {
    let entries = entries();
    let workbooks = fixture_workbooks();
    let directory = tempdir()?;
    let output_without_suffix = directory.path().join("nested/meetings_timeline");
    let options = AnimateOptions {
        frame_duration: 0.5,
        hold_first: 0.25,
        hold_last: 1.0,
        dpi: 72,
        figsize: Some((4.0, 3.0)),
        ..small_options("meetings", &output_without_suffix)
    };
    let first = render_animation(&entries, &workbooks, &options)?;
    assert_eq!(
        first.output_path,
        directory.path().join("nested/meetings_timeline.gif")
    );
    let bytes = fs::read(&first.output_path)?;
    assert_eq!(&bytes[..6], b"GIF89a");
    let decoded = decode_gif(&bytes)?;
    assert_eq!((decoded.width, decoded.height), (288, 216));
    assert_eq!(decoded.frames.len(), 3);
    assert_eq!(decoded.repeat, gif::Repeat::Infinite);
    // 500ms base; first +250ms -> 75cs; middle 50cs; last +1000ms -> 150cs.
    let delays: Vec<u16> = decoded.frames.iter().map(|frame| frame.delay).collect();
    assert_eq!(delays, vec![75, 50, 150]);
    for frame in &decoded.frames {
        assert_eq!((frame.width, frame.height), (288, 216));
    }

    // Deterministic bytes and sidecar across runs (same output basename).
    let directory2 = tempdir()?;
    let options2 = AnimateOptions {
        output: Some(directory2.path().join("meetings_timeline")),
        ..options.clone()
    };
    let second = render_animation(&entries, &workbooks, &options2)?;
    assert_eq!(bytes, fs::read(&second.output_path)?);
    assert_eq!(
        fs::read_to_string(first.sidecar_path.as_ref().unwrap())?,
        fs::read_to_string(second.sidecar_path.as_ref().unwrap())?
    );

    // Existing .gif suffix (case-insensitive) is kept; other suffix is forced.
    let dir3 = tempdir()?;
    let keep = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            output: Some(dir3.path().join("already.GIF")),
            ..small_options("meetings", &dir3.path().join("ignored"))
        },
    )?;
    assert_eq!(keep.output_path, dir3.path().join("already.GIF"));
    assert!(keep.output_path.exists());
    let forced = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            output: Some(dir3.path().join("other.png")),
            ..small_options("meetings", &dir3.path().join("ignored"))
        },
    )?;
    assert_eq!(forced.output_path, dir3.path().join("other.gif"));
    assert!(forced.output_path.exists());

    // no_loop drops the NETSCAPE loop extension and decodes as finite.
    let no_loop = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            no_loop: true,
            ..small_options("meetings", &dir3.path().join("once"))
        },
    )?;
    let once_bytes = fs::read(&no_loop.output_path)?;
    assert!(!once_bytes
        .windows(b"NETSCAPE2.0".len())
        .any(|window| window == b"NETSCAPE2.0"));
    assert_eq!(decode_gif(&once_bytes)?.repeat, gif::Repeat::Finite(0));
    assert!(fs::read_to_string(no_loop.sidecar_path.unwrap())?.contains("# loop: False\n"));
    Ok(())
}

#[test]
fn timing_floors_fps_and_single_frame_holds() -> TestResult {
    let entries = entries();
    let workbooks = fixture_workbooks();
    let directory = tempdir()?;

    // 1/3 s -> int(333.333ms) = 333ms -> ceil centiseconds 34cs; last adds
    // hold_last 0.25s = int(250ms) -> 583ms -> 59cs.
    let fps_options = AnimateOptions {
        fps: Some(3.0),
        hold_first: 0.0,
        hold_last: 0.25,
        ..small_options("meetings", &directory.path().join("fps"))
    };
    let output = render_animation(&entries, &workbooks, &fps_options)?;
    let decoded = decode_gif(&fs::read(&output.output_path)?)?;
    assert_eq!(
        decoded
            .frames
            .iter()
            .map(|frame| frame.delay)
            .collect::<Vec<_>>(),
        vec![34, 34, 59]
    );
    let sidecar_text = fs::read_to_string(output.sidecar_path.unwrap())?;
    assert!(sidecar_text.contains("# frame_duration_s: 0.3333333333333333\n"));
    assert!(sidecar_text.contains("# hold_last_s: 0.25\n"));

    // One frame receives both first and last holds. Base 1.2345s ->
    // floor 1234ms; holds 0.2s->200ms and 0.3s->300ms; total 1734ms -> 174cs.
    let single_options = AnimateOptions {
        from: None,
        to: None,
        last: Some(1),
        frame_duration: 1.2345,
        hold_first: 0.2,
        hold_last: 0.3,
        ..small_options("meetings", &directory.path().join("single_hold"))
    };
    let output = render_animation(&entries, &workbooks, &single_options)?;
    let decoded = decode_gif(&fs::read(&output.output_path)?)?;
    assert_eq!(decoded.frames.len(), 1);
    assert_eq!(decoded.frames[0].delay, 174);

    // Dry-run uses raw effective seconds (not floored milliseconds).
    let dry_options = AnimateOptions {
        graph: "meetings".to_owned(),
        dry_run: true,
        frame_duration: 1.0,
        fps: Some(2.0),
        hold_first: 0.25,
        hold_last: 1.0,
        output: Some(directory.path().join("dry")),
        ..AnimateOptions::default()
    };
    let output = render_animation(&entries, &workbooks, &dry_options)?;
    let info = output.dry_run.expect("dry run info");
    assert!((info.frame_duration_s - 0.5).abs() < 1e-12);
    assert!((info.total_duration_s - (3.0 * 0.5 + 1.0 + 0.25)).abs() < 1e-12);
    Ok(())
}

#[test]
fn render_toggles_title_labels_scale_and_frame_sort_change_bytes() -> TestResult {
    let entries = entries();
    let workbooks = fixture_workbooks();
    let directory = tempdir()?;
    let base = render_animation(
        &entries,
        &workbooks,
        &small_options("delegate", &directory.path().join("base")),
    )?;
    let base_bytes = fs::read(&base.output_path)?;

    let no_labels = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            no_labels: true,
            ..small_options("delegate", &directory.path().join("no_labels"))
        },
    )?;
    assert_ne!(base_bytes, fs::read(&no_labels.output_path)?);
    let labels_sidecar = fs::read_to_string(no_labels.sidecar_path.unwrap())?;
    assert!(labels_sidecar.contains("# labels_shown: False\n"));

    let title = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            title: Some("A completely different title".to_owned()),
            ..small_options("delegate", &directory.path().join("title"))
        },
    )?;
    assert_ne!(base_bytes, fs::read(&title.output_path)?);
    assert!(fs::read_to_string(title.sidecar_path.unwrap())?
        .contains("# title: A completely different title\n"));

    let frame_scale = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            scale: AnimationScale::Frame,
            ..small_options("delegate", &directory.path().join("frame_scale"))
        },
    )?;
    assert_ne!(base_bytes, fs::read(&frame_scale.output_path)?);
    assert!(fs::read_to_string(frame_scale.sidecar_path.unwrap())?.contains("# scale: frame\n"));

    let frame_sort = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            sort: AnimationSort::Frame,
            ..small_options("delegate", &directory.path().join("frame_sort"))
        },
    )?;
    assert_ne!(base_bytes, fs::read(&frame_sort.output_path)?);
    assert!(fs::read_to_string(frame_sort.sidecar_path.unwrap())?.contains("# sort: frame\n"));

    // Prepared order/colors stay stable under sort=frame while rendered
    // per-frame ordering changes; render frames zero-fill in base order.
    let metrics = fixture_metrics(false);
    let frames = build_frames("delegate", &entries, &metrics, AnimationMode::Cumulative)?;
    let prepared = prepare_frames(
        "delegate",
        frames,
        AnimationMode::Cumulative,
        15,
        AnimationSort::Frame,
        0,
    )?;
    let render_frames = build_render_frames(&prepared, AnimationMode::Cumulative);
    assert_eq!(render_frames.len(), 3);
    assert_eq!(
        render_frames[0]
            .values
            .iter()
            .map(|(category, _)| category.as_str())
            .collect::<Vec<_>>(),
        prepared
            .order
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        render_frames[0].caption.as_deref(),
        Some("cumulative through 1/3")
    );
    let rich_options = build_rich_options(
        &AnimateOptions {
            sort: AnimationSort::Frame,
            ..AnimateOptions::new("delegate")
        },
        "BSI",
        prepared.colors.clone(),
    )?;
    assert!(rich_options.sort_by_frame);
    assert_eq!(rich_options.y_label.as_deref(), Some("Contributions"));
    assert!(rich_options.x_label.is_none());
    assert!(rich_options.show_labels);
    assert!(rich_options.total_annotation);
    assert_eq!(rich_options.frame_duration_ms, 1000);
    assert_eq!(rich_options.hold_last_ms, 3000);
    Ok(())
}

#[test]
fn save_data_raw_csv_no_data_conflict_and_dry_run_no_writes() -> TestResult {
    let entries = entries();
    let workbooks = fixture_workbooks();
    let directory = tempdir()?;

    let raw_path = directory.path().join("nested/raw.csv");
    let output_path = directory.path().join("out/meetings");
    let output = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            save_data: Some(raw_path.clone()),
            ..small_options("meetings", &output_path)
        },
    )?;
    assert_eq!(output.save_data_path, Some(raw_path.clone()));
    let raw = fs::read_to_string(&raw_path)?;
    assert!(!raw.contains("# chart_class"));
    assert!(raw.starts_with("frame,meeting,series,category,value\n"));
    assert!(raw.ends_with("3,SA3#111-Berlin,value,SA3#111-Berlin,2\n"));
    let sidecar_text = fs::read_to_string(output.sidecar_path.as_ref().unwrap())?;
    let sidecar_body = sidecar_text
        .split_once("# ---\n")
        .map(|(_, body)| body)
        .expect("sidecar separator");
    assert_eq!(raw, sidecar_body);
    assert_eq!(raw.lines().count(), 1 + 9);

    // Conflict: save-data resolves to the sidecar path -> sidecar wins and raw
    // CSV is skipped.
    let conflict_gif = directory.path().join("conflict/same.gif");
    let conflict_txt = directory.path().join("conflict/same.txt");
    let dotted_txt = directory.path().join("conflict/../conflict/same.txt");
    let output = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            output: Some(conflict_gif.clone()),
            save_data: Some(dotted_txt),
            ..small_options("meetings", &directory.path().join("unused"))
        },
    )?;
    assert_eq!(output.output_path, conflict_gif);
    assert_eq!(output.save_data_path, None);
    let conflict_text = fs::read_to_string(&conflict_txt)?;
    assert!(conflict_text.starts_with("# chart_class: meetings_timeline\n"));
    assert!(!fs::read_dir(conflict_gif.parent().unwrap())?
        .filter_map(Result::ok)
        .any(|entry| entry.file_name() == "same.csv"));

    // --no-data suppresses the sidecar but still writes --save-data.
    let no_data_raw = directory.path().join("nodata/raw.csv");
    let no_data = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            no_data: true,
            save_data: Some(no_data_raw.clone()),
            ..small_options("meetings", &directory.path().join("nodata/gif"))
        },
    )?;
    assert_eq!(no_data.sidecar_path, None);
    assert!(!no_data.output_path.with_extension("txt").exists());
    assert_eq!(no_data.save_data_path, Some(no_data_raw.clone()));
    assert_eq!(fs::read_to_string(&no_data_raw)?, raw);

    // --no-data with save-data pointing at the sidecar path matches legacy:
    // the conflict skip happens regardless of no-data, so neither is written.
    let both = directory.path().join("both/same.gif");
    let both_txt = directory.path().join("both/same.txt");
    let output = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            output: Some(both.clone()),
            no_data: true,
            save_data: Some(both_txt.clone()),
            ..small_options("meetings", &directory.path().join("unused2"))
        },
    )?;
    assert!(both.exists());
    assert!(!both_txt.exists());
    assert_eq!(output.save_data_path, None);

    // Dry-run returns structured summary + legacy-formatted text and writes
    // no GIF, sidecar or raw CSV.
    let dry_dir = directory.path().join("dry");
    let dry_output = render_animation(
        &entries,
        &workbooks,
        &AnimateOptions {
            dry_run: true,
            save_data: Some(dry_dir.join("raw.csv")),
            output: Some(dry_dir.join("nested/timeline")),
            ..small_options("meetings", &directory.path().join("unused3"))
        },
    )?;
    assert!(dry_output.is_dry_run());
    assert_eq!(dry_output.sidecar_path, None);
    assert_eq!(dry_output.save_data_path, None);
    assert!(!dry_dir.exists());
    let info = dry_output.dry_run.expect("dry run info");
    assert_eq!(info.graph, "meetings");
    assert_eq!(info.source, "BSI");
    assert_eq!(info.mode, AnimationMode::Cumulative);
    assert_eq!(info.meetings_count, 3);
    assert_eq!(info.first_label, LABELS[0]);
    assert_eq!(info.last_label, LABELS[2]);
    assert_eq!(info.frames, 3);
    assert_eq!(info.frame_duration_s, 1.0);
    assert_eq!(info.hold_last_s, 3.0);
    assert_eq!(info.hold_first_s, 0.0);
    assert_eq!(info.total_duration_s, 6.0);
    assert_eq!(info.output, dry_dir.join("nested/timeline.gif"));
    let text = info.format_text();
    assert!(text.starts_with("Graph:   meetings (BSI)\n"));
    assert!(text.contains("Mode:    cumulative\n"));
    assert!(text.contains(&format!("Meetings: 3 ({} ... {})\n", LABELS[0], LABELS[2])));
    assert!(text.contains("Frames:  3 at 1s + 3s hold = 6s\n"));
    assert!(text.ends_with(&format!(
        "Output:  {}",
        dry_dir.join("nested/timeline.gif").display()
    )));

    // frame_rows CSV serializer matches the sidecar body for positive charts.
    let metrics = fixture_metrics(false);
    let frames = build_frames(
        "meetings-positive",
        &entries,
        &metrics,
        AnimationMode::Cumulative,
    )?;
    let prepared = prepare_frames(
        "meetings-positive",
        frames,
        AnimationMode::Cumulative,
        15,
        AnimationSort::Final,
        0,
    )?;
    let csv = frame_data_csv(&prepared.frames);
    assert!(csv.starts_with("frame,meeting,series,category,value\n"));
    assert!(csv.contains(&format!(
        "1,{},value,{},3\n1,{},value,{},0\n",
        LABELS[0], LABELS[0], LABELS[0], LABELS[1]
    )));
    assert!(csv.contains(&format!("1,{},positive,{},3\n", LABELS[0], LABELS[0])));
    Ok(())
}

// --- selection, validation and errors -------------------------------------

#[test]
#[allow(clippy::result_large_err)]
fn selection_last_from_to_step_and_validation_errors() -> TestResult {
    let entries = entries();
    let workbooks = fixture_workbooks();
    let directory = tempdir()?;

    let dry = |extra: AnimateOptions| {
        let mut options = AnimateOptions {
            graph: "meetings".to_owned(),
            dry_run: true,
            output: Some(directory.path().join("dry/timeline")),
            ..AnimateOptions::default()
        };
        options.title = extra.title;
        options.variant = extra.variant;
        options.source = extra.source;
        options.from = extra.from;
        options.to = extra.to;
        options.last = extra.last;
        options.step = extra.step;
        options.mode = extra.mode;
        options.top = extra.top;
        options.min_value = extra.min_value;
        options.sort = extra.sort;
        options.scale = extra.scale;
        options.frame_duration = extra.frame_duration;
        options.fps = extra.fps;
        options.hold_last = extra.hold_last;
        options.hold_first = extra.hold_first;
        options.dpi = extra.dpi;
        options.figsize = extra.figsize;
        render_animation(&entries, &workbooks, &options)
    };

    let last = dry(AnimateOptions {
        last: Some(2),
        ..AnimateOptions::default()
    })?
    .dry_run
    .unwrap();
    assert_eq!(last.meetings_count, 2);
    assert_eq!(last.first_label, LABELS[1]);
    assert_eq!(last.last_label, LABELS[2]);

    let range = dry(AnimateOptions {
        from: Some("109".to_owned()),
        to: Some("SA3#110".to_owned()),
        ..AnimateOptions::default()
    })?
    .dry_run
    .unwrap();
    assert_eq!(range.meetings_count, 2);
    assert_eq!(range.first_label, LABELS[0]);
    assert_eq!(range.last_label, LABELS[1]);

    let stepped = dry(AnimateOptions {
        step: 2,
        ..AnimateOptions::default()
    })?
    .dry_run
    .unwrap();
    assert_eq!(stepped.meetings_count, 2);
    assert_eq!(stepped.first_label, LABELS[0]);
    assert_eq!(stepped.last_label, LABELS[2]);

    let single = dry(AnimateOptions {
        mode: AnimationMode::Single,
        ..AnimateOptions::default()
    })?
    .dry_run
    .unwrap();
    assert_eq!(single.mode, AnimationMode::Single);

    let error = dry(AnimateOptions {
        from: Some("111".to_owned()),
        to: Some("109".to_owned()),
        ..AnimateOptions::default()
    })
    .expect_err("from after to");
    assert!(matches!(error, AnimationError::FromAfterTo));
    let error = dry(AnimateOptions {
        from: Some("unknown".to_owned()),
        ..AnimateOptions::default()
    })
    .expect_err("unknown token");
    assert!(matches!(error, AnimationError::UnknownMeeting(ref token) if token == "unknown"));

    let assert_error = |options: AnimateOptions, check: &dyn Fn(&AnimationError) -> bool| {
        let error = render_animation(&entries, &workbooks, &options)
            .expect_err("expected validation error");
        assert!(check(&error), "unexpected error: {error}");
    };

    assert_error(
        AnimateOptions {
            graph: "bogus".to_owned(),
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::UnknownGraph(key) if key == "bogus"),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            source: "[unclosed".to_owned(),
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::InvalidSource { .. }),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            step: 0,
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::InvalidStep),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            last: Some(1),
            from: Some("109".to_owned()),
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::LastWithRange),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            last: Some(0),
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::InvalidLast),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            top: -1,
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::InvalidTop(-1)),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            min_value: Some(-1),
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::InvalidMinValue(-1)),
    );
    for (hold_first, hold_last) in [(-0.1, 0.0), (0.0, -1.0)] {
        assert_error(
            AnimateOptions {
                graph: "spec".to_owned(),
                hold_first,
                hold_last,
                ..AnimateOptions::default()
            },
            &|error| matches!(error, AnimationError::InvalidHold { .. }),
        );
    }
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            fps: Some(0.0),
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::InvalidFps(_)),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            frame_duration: 0.0,
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::InvalidFrameDuration(_)),
    );
    assert_error(
        AnimateOptions {
            graph: "spec".to_owned(),
            fps: Some(2.0),
            frame_duration: 0.5,
            ..AnimateOptions::default()
        },
        &|error| matches!(error, AnimationError::FrameDurationFpsConflict),
    );

    assert!(matches!(
        AnimationMode::parse("auto"),
        Err(AnimationError::UnknownMode(_))
    ));
    assert_eq!(
        AnimationMode::parse_arg("auto").unwrap(),
        AnimationMode::Cumulative
    );
    assert!(matches!(
        AnimationMode::parse("bad"),
        Err(AnimationError::UnknownMode(_))
    ));
    assert!(matches!(
        AnimationSort::parse("bad"),
        Err(AnimationError::UnknownSort(_))
    ));
    assert!(matches!(
        parse_animation_scale("bad"),
        Err(AnimationError::UnknownScale(_))
    ));
    assert!(matches!(
        parse_animation_variant("both"),
        Err(AnimationError::UnknownVariant(_))
    ));
    assert_eq!(
        parse_animation_scale("frame").unwrap(),
        AnimationScale::Frame
    );

    // Serde names are the legacy lowercase strings.
    assert_eq!(
        serde_json::to_string(&AnimationMode::Cumulative)?,
        "\"cumulative\""
    );
    assert_eq!(
        serde_json::from_str::<AnimationMode>("\"single\"")?,
        AnimationMode::Single
    );
    assert_eq!(serde_json::to_string(&AnimationSort::Frame)?, "\"frame\"");
    assert_eq!(
        serde_json::from_str::<AnimationSort>("\"name\"")?,
        AnimationSort::Name
    );

    // Empty selections / frames are typed errors.
    let error =
        render_animation(&[], &[], &AnimateOptions::new("spec")).expect_err("empty selection");
    assert!(matches!(error, AnimationError::FromAfterTo));
    let error = render_animation(
        &[],
        &[],
        &AnimateOptions {
            last: Some(1),
            ..AnimateOptions::new("spec")
        },
    )
    .expect_err("empty frames");
    assert!(matches!(error, AnimationError::EmptyFrames));

    let error = render_animation(&entries, &workbooks[..2], &AnimateOptions::new("spec"))
        .expect_err("count mismatch");
    assert!(matches!(
        error,
        AnimationError::CountMismatch {
            meetings: 3,
            workbooks: 2
        }
    ));
    Ok(())
}

// --- directory and all recipes -------------------------------------------

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
  </cellXfs>
</styleSheet>
"#;

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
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

fn sheet_row(row: usize, cells: &[Option<&str>]) -> String {
    let mut xml = format!(r#"<row r="{row}">"#);
    for (column, value) in cells.iter().enumerate() {
        if let Some(text) = value {
            let reference = format!("{}{}", column_letter(column), row);
            xml.push_str(&text_cell(&reference, text));
        }
    }
    xml.push_str("</row>");
    xml
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default());
        writer
            .start_file(name.as_str(), options)
            .expect("start zip member");
        writer.write_all(data).expect("write zip member");
    }
    writer.finish().expect("finish zip").into_inner()
}

fn build_xlsx(sheet_data: &str) -> Vec<u8> {
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>
"#;
    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="TDoc" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>
"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
    let sheet_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet_data}</sheetData>
</worksheet>
"#
    );
    zip_entries(&[
        (
            "[Content_Types].xml".to_owned(),
            content_types.as_bytes().to_vec(),
        ),
        ("_rels/.rels".to_owned(), package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml".to_owned(), workbook.as_bytes().to_vec()),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_rels.as_bytes().to_vec(),
        ),
        ("xl/styles.xml".to_owned(), STYLES_XML.as_bytes().to_vec()),
        (
            "xl/worksheets/sheet1.xml".to_owned(),
            sheet_xml.into_bytes(),
        ),
    ])
}

fn tdoc_sheet(rows: &[[&str; 8]]) -> String {
    let headers: Vec<Option<&str>> = REQUIRED_COLUMNS
        .iter()
        .map(|header| Some(*header))
        .collect();
    let mut data = sheet_row(1, &headers);
    for (index, row) in rows.iter().enumerate() {
        let cells: Vec<Option<&str>> = row.iter().map(|cell| Some(*cell)).collect();
        data.push_str(&sheet_row(index + 2, &cells));
    }
    data
}

#[test]
fn directory_recipe_loads_selects_and_renders() -> TestResult {
    let directory = tempdir()?;
    let data_dir = directory.path().join("data");
    fs::create_dir_all(&data_dir)?;
    fs::write(
        data_dir.join("TDoc_List_Meeting_SA3#109.xlsx"),
        build_xlsx(&tdoc_sheet(&M1_ROWS)),
    )?;
    fs::write(
        data_dir.join("TDoc_List_Meeting_SA3#110.xlsx"),
        build_xlsx(&tdoc_sheet(&M2_ROWS)),
    )?;
    fs::write(
        data_dir.join("meetings.toml"),
        r#"meetings = [
  { file = "TDoc_List_Meeting_SA3#109.xlsx", label = "SA3#109-Toulouse", date = "2022-11-14" },
  { file = "TDoc_List_Meeting_SA3#110.xlsx", label = "SA3#110-Athens", date = "2023-02-20" },
]
"#,
    )?;
    let output = directory.path().join("out/meetings_timeline");
    let options = AnimateOptions {
        last: Some(1),
        ..small_options("meetings", &output)
    };
    let rendered = render_animation_from_directory(&data_dir, None, &options)?;
    assert_eq!(
        rendered.output_path,
        directory.path().join("out/meetings_timeline.gif")
    );
    let sidecar = fs::read_to_string(rendered.sidecar_path.as_ref().unwrap())?;
    assert!(sidecar.contains("# meetings_count: 1\n"));
    assert!(sidecar.contains("# meetings_first: SA3#110-Athens\n"));
    assert!(sidecar.contains("# meetings_last: SA3#110-Athens\n"));
    assert!(sidecar.contains("1,SA3#110-Athens,value,SA3#110-Athens,2\n"));
    let decoded = decode_gif(&fs::read(&rendered.output_path)?)?;
    assert_eq!(decoded.frames.len(), 1);

    let error = render_animation_from_directory(
        &directory.path().join("missing-data"),
        None,
        &AnimateOptions {
            graph: "spec".to_owned(),
            source: "[bad".to_owned(),
            ..AnimateOptions::default()
        },
    )
    .expect_err("source validates before loading directory");
    assert!(matches!(error, AnimationError::InvalidSource { .. }));
    Ok(())
}

#[test]
fn render_all_animations_writes_all_keys_with_clean_defaults() -> TestResult {
    let directory = tempdir()?;
    let entries = vec![MeetingEntry::new(
        "TDoc_List_Meeting_SA3#109.xlsx",
        "SA3#109-Toulouse",
        None,
    )];
    let workbook = workbook(&[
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
            "BSI (DE), Nokia",
            "33.501",
            "CR",
            "agreed",
            "SCAS_5G",
            "A",
            "Joerg Andreas",
            "Title 501",
        ],
        [
            "Huawei",
            "33.117",
            "CR",
            "approved",
            "SCAS_5G",
            "B",
            "Other",
            "Huawei doc",
        ],
    ]);
    let outputs = render_all_animations(&entries, &[workbook], directory.path())?;
    assert_eq!(outputs.len(), ANIMATION_CHART_KEYS.len());
    for (output, key) in outputs.iter().zip(ANIMATION_CHART_KEYS) {
        assert_eq!(output.graph, *key);
        assert_eq!(output.variant, StaticVariant::Clean);
        assert_eq!(output.mode, AnimationMode::Cumulative);
        assert_eq!(
            output.output_path,
            directory.path().join(format!("{key}_timeline.gif"))
        );
        assert!(output.output_path.exists());
        let bytes = fs::read(&output.output_path)?;
        assert_eq!(&bytes[..6], b"GIF89a");
        let sidecar_path = output.sidecar_path.as_ref().expect("sidecar enabled");
        assert_eq!(
            sidecar_path,
            &directory.path().join(format!("{key}_timeline.txt"))
        );
        let text = fs::read_to_string(sidecar_path)?;
        assert!(text.contains(&format!("# chart_class: {key}_timeline\n")));
        assert!(text.contains("# kind: animation_timeline\n"));
        assert!(text.contains("# variant: clean\n"));
        assert!(text.contains("# source: BSI\n"));
        assert!(text.contains("# mode: cumulative\n"));
        assert!(text.contains("# top: 15\n"));
        assert!(text.contains("# sort: final\n"));
        assert!(text.contains("# scale: fixed\n"));
        assert!(text.contains("# frame_duration_s: 1.0\n"));
        assert!(text.contains("# hold_first_s: 0.0\n"));
        assert!(text.contains("# hold_last_s: 3.0\n"));
        assert!(text.contains("# loop: True\n"));
        assert!(text.contains("# labels_shown: True\n"));
        assert!(text.contains("# dpi: 120\n"));
        assert!(text.contains("# figsize: 12x7\n"));
        assert!(text.contains("# frames_count: 1\n"));
        assert!(text.contains("# meetings_count: 1\n"));
        assert!(text.contains("# meetings_first: SA3#109-Toulouse\n"));
        assert!(text.contains(&format!("# source_filter: {BSI_SOURCE_REGEX}\n")));
        if *key == "coop" {
            assert!(text.contains("# min_value: 6\n"));
        } else {
            assert!(!text.contains("# min_value:"));
        }
    }
    Ok(())
}
