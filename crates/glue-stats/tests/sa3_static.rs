//! SA3 static charts, chart descriptions, exact sidecars and
//! `plot`/`single`/static-`all` recipe tests (P4-10).
//!
//! All workbooks are synthetic in-memory rows, all output goes to tempdirs,
//! and no network/Python/LibreOffice is used. Clean revision filtering is the
//! intentional P4-07 uniform behavior (`G-STATS-EXPECTED-CHANGE`); the
//! expected `delegate`/`coop`/`scas` sidecars below pin the resulting
//! clean-vs-unclean differences.

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use glue_core::sidecar::Sidecar;
use glue_stats::render::{format_sidecar_number, RenderError};
use glue_stats::sa3::{
    build_single_charts, build_static_chart, compute_meeting, description_for, format_figsize,
    parse_figsize, plot_from_directory, render_all_static, render_single_charts,
    render_static_charts, MeetingEntry, PlotOptions, SidecarValue, SingleOptions, StaticChartError,
    StaticChartLayout, StaticChartRequest, StaticPlot, StaticVariant, StatsSidecar, TdocWorkbook,
    VariantSelection, ANIMATION_CHART_KEYS, BSI_SOURCE_REGEX, DESCRIPTIONS, HUAWEI_SOURCE_REGEX,
    REQUIRED_COLUMNS, STATIC_CHART_KEYS,
};
use tempfile::tempdir;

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

fn pair(key: &str, value: impl Into<String>) -> (String, String) {
    (key.to_owned(), value.into())
}

fn header_meta(chart_class: &str, kind: &str, image_file: &str) -> Vec<(String, String)> {
    vec![
        pair("chart_class", chart_class),
        pair("kind", kind),
        pair(
            "description",
            description_for(chart_class).expect("known description"),
        ),
        pair("image_file", image_file),
    ]
}

fn common_static_meta(variant: &str) -> Vec<(String, String)> {
    vec![
        pair("variant", variant),
        pair("source", "BSI"),
        pair("meetings_count", "3"),
        pair("meetings_first", LABELS[0]),
        pair("meetings_last", LABELS[2]),
        pair("meetings", LABELS_JOINED),
        pair("source_filter", BSI_SOURCE_REGEX),
    ]
}

struct ExpectedSidecar {
    meta: Vec<(String, String)>,
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl ExpectedSidecar {
    fn image_file(&self) -> &str {
        self.meta
            .iter()
            .find(|(key, _)| key == "image_file")
            .map(|(_, value)| value.as_str())
            .expect("image_file metadata")
    }
}

fn sidecar_rows(rows: &[&[&str]]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(|cell| (*cell).to_owned()).collect())
        .collect()
}

fn scas_rows(bsi_count: &str) -> Vec<Vec<String>> {
    let mut rows = vec![
        vec!["BSI (DE)".to_owned(), bsi_count.to_owned()],
        vec!["Huawei".to_owned(), "3".to_owned()],
        vec!["Nokia".to_owned(), "2".to_owned()],
        vec!["Nokia Shanghai Bell".to_owned(), "1".to_owned()],
    ];
    for contributor in [
        "TELUS",
        "Hisilicon",
        "Qualcomm",
        "T-Mobile USA",
        "CAICT",
        "IIT Bombay",
        "ZTE",
        "Deutsche Telekom",
        "Keysight Technologies",
        "China Mobile",
        "Samsung",
        "Telecom Italia Mobile",
        "MITRE",
        "China Telecom",
        "Ericsson",
        "China Unicom",
        "ISSDU",
    ] {
        rows.push(vec![contributor.to_owned(), "0".to_owned()]);
    }
    rows
}

fn expected_static_sidecar(key: &str, unclean: bool, dpi: u32) -> ExpectedSidecar {
    let variant = if unclean { "unclean" } else { "clean" };
    let prefix = if unclean { "unclean_" } else { "" };
    let col_prefix = if unclean { "unclean" } else { "" };
    let title_prefix = if unclean { "[unclean] " } else { "" };
    let common = common_static_meta(variant);
    let save_bar_meta = |title: &str, figsize: &str, sorted: &str| {
        let mut meta = header_meta(key, "static_chart", &format!("{prefix}{}", image_name(key)));
        meta.push(pair("title", format!("{title_prefix}{title}")));
        meta.push(pair("dpi", dpi.to_string()));
        meta.push(pair("figsize", figsize));
        meta.push(pair("sorted_descending", sorted));
        meta.extend(common.clone());
        meta
    };

    match key {
        "meetings" => {
            let mut meta = header_meta(
                "meetings",
                "static_chart",
                &format!("{prefix}contributions_per_meeting.png"),
            );
            meta.extend(common);
            meta.push(pair("chart_type", "bar"));
            meta.push(pair("dpi", dpi.to_string()));
            meta.push(pair("figsize", "10x7"));
            ExpectedSidecar {
                meta,
                columns: vec![
                    "Meeting".to_owned(),
                    format!("{col_prefix}BSI-Contributions"),
                ],
                rows: sidecar_rows(&[
                    &[LABELS[0], if unclean { "4" } else { "3" }],
                    &[LABELS[1], "2"],
                    &[LABELS[2], if unclean { "3" } else { "2" }],
                ]),
            }
        }
        "meetings-positive" => {
            let mut meta = header_meta(
                "meetings-positive",
                "static_chart",
                &format!("{prefix}contributions_per_meeting_positive.png"),
            );
            meta.extend(common);
            meta.push(pair("chart_type", "bar_overlay_positive"));
            meta.push(pair("dpi", dpi.to_string()));
            meta.push(pair("figsize", "10x7"));
            let totals = if unclean {
                ["4", "2", "3"]
            } else {
                ["3", "2", "2"]
            };
            ExpectedSidecar {
                meta,
                columns: vec![
                    "Meeting".to_owned(),
                    format!("{col_prefix}BSI-Contributions"),
                    "positive_outcome".to_owned(),
                ],
                rows: sidecar_rows(&[
                    &[LABELS[0], totals[0], "3"],
                    &[LABELS[1], totals[1], "2"],
                    &[LABELS[2], totals[2], "2"],
                ]),
            }
        }
        "spec" => ExpectedSidecar {
            meta: save_bar_meta("Contributions of BSI to the specifications", "10x6", "True"),
            columns: vec!["Spec".to_owned(), format!("{col_prefix}BSI-Contributions")],
            rows: sidecar_rows(&[
                &["33.501", if unclean { "5" } else { "4" }],
                &["33.226", if unclean { "3" } else { "2" }],
                &["33.117", "1"],
            ]),
        },
        "wi" => ExpectedSidecar {
            meta: save_bar_meta(
                "Work Items of contributions of BSI to the specifications",
                "10x6",
                "True",
            ),
            columns: vec![
                "Work Item".to_owned(),
                format!("{col_prefix}BSI-Contributions"),
            ],
            rows: sidecar_rows(&[
                &["SCAS_5G", if unclean { "5" } else { "3" }],
                &["FS_SEC", "3"],
                &["SCAS_5G_Maint", "1"],
            ]),
        },
        "scas" => ExpectedSidecar {
            meta: save_bar_meta(
                "Contributions per Contributor to SCAS related Work Items (Since SA3#109-Toulouse)",
                "10x6",
                "True",
            ),
            columns: vec![
                "Contributor".to_owned(),
                format!("{col_prefix}Contributions"),
            ],
            rows: scas_rows(if unclean { "6" } else { "4" }),
        },
        "delegate" => ExpectedSidecar {
            meta: save_bar_meta(
                "Contributions per delegate since SA3#109-Toulouse",
                "10x6",
                "False",
            ),
            columns: vec![
                "Contributions per delegate".to_owned(),
                format!("{col_prefix}BSI-Contributions"),
            ],
            rows: if unclean {
                sidecar_rows(&[
                    &["Joerg Andreas", "2"],
                    &["Ben Lorenz", "5"],
                    &["Michael Doubrava", "1"],
                    &["Andreas Pashalidis", "0"],
                    &["Lisanne Gebhardt", "1"],
                ])
            } else {
                sidecar_rows(&[
                    &["Joerg Andreas", "1"],
                    &["Ben Lorenz", "5"],
                    &["Michael Doubrava", "1"],
                    &["Andreas Pashalidis", "0"],
                    &["Lisanne Gebhardt", "0"],
                ])
            },
        },
        "coop" => ExpectedSidecar {
            meta: save_bar_meta(
                "Contributions with cooperations since SA3#109-Toulouse",
                "10x6",
                "True",
            ),
            columns: vec![
                "Contributions with cooperations".to_owned(),
                format!("{col_prefix}BSI-Contributions"),
            ],
            rows: if unclean {
                sidecar_rows(&[&["Vivo", "3"], &["Nokia", "2"]])
            } else {
                sidecar_rows(&[&["Nokia", "2"], &["Vivo", "2"]])
            },
        },
        other => panic!("unhandled chart key: {other}"),
    }
}

fn image_name(key: &str) -> &'static str {
    match key {
        "meetings" => "contributions_per_meeting.png",
        "meetings-positive" => "contributions_per_meeting_positive.png",
        "spec" => "contributions_per_spec.png",
        "wi" => "contributions_per_WI.png",
        "scas" => "contributions_scas_per_contributor.png",
        "delegate" => "contributions_per_delegate.png",
        "coop" => "contributions_coop.png",
        other => panic!("unhandled chart key: {other}"),
    }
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

fn assert_exact_sidecar(path: &Path, expected: &ExpectedSidecar) {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read sidecar {}: {error}", path.display()));
    assert!(!text.contains('\r'), "sidecar must use LF: {path:?}");
    assert!(!text.contains("generated_at"), "no timestamps: {path:?}");
    let wanted = expected_sidecar_text(&expected.meta, &expected.columns, &expected.rows);
    assert_eq!(text, wanted, "exact sidecar text for {path:?}");

    let parsed = Sidecar::parse(&text).expect("sidecar must parse");
    let parsed_meta: Vec<(&str, &str)> = parsed
        .metadata()
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let wanted_meta: Vec<(&str, &str)> = expected
        .meta
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    assert_eq!(parsed_meta, wanted_meta, "metadata order for {path:?}");
    let mut wanted_rows = vec![expected.columns.clone()];
    wanted_rows.extend(expected.rows.iter().cloned());
    assert_eq!(
        parsed.rows(),
        wanted_rows.as_slice(),
        "CSV rows for {path:?}"
    );
}

fn png_dimensions(path: &Path) -> (u32, u32) {
    let bytes = fs::read(path).expect("read PNG");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "PNG magic for {path:?}");
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let reader = decoder.read_info().expect("PNG info");
    (reader.info().width, reader.info().height)
}

// --- descriptions ---------------------------------------------------------

#[test]
fn descriptions_cover_exact_legacy_keys_and_unknown_lookup() {
    assert_eq!(DESCRIPTIONS.len(), 17);
    assert_eq!(
        STATIC_CHART_KEYS,
        &[
            "meetings",
            "meetings-positive",
            "spec",
            "wi",
            "scas",
            "delegate",
            "coop"
        ]
    );
    assert_eq!(ANIMATION_CHART_KEYS, STATIC_CHART_KEYS);
    for key in STATIC_CHART_KEYS {
        assert!(description_for(key).is_some_and(|text| !text.trim().is_empty()));
        assert!(DESCRIPTIONS
            .iter()
            .any(|(name, description)| name == key && !description.trim().is_empty()));
    }
    for key in ["single-wi", "single-agenda", "timeline"] {
        assert!(description_for(key).is_some_and(|text| !text.trim().is_empty()));
    }
    for key in ANIMATION_CHART_KEYS {
        let timeline = format!("{key}_timeline");
        assert!(
            description_for(&timeline).is_some_and(|text| !text.trim().is_empty()),
            "missing description for {timeline}"
        );
    }
    for removed in [
        "roaming",
        "status",
        "agenda",
        "type",
        "roaming_timeline",
        "status_timeline",
        "agenda_timeline",
        "type_timeline",
        "unknown",
    ] {
        assert!(description_for(removed).is_none());
        assert!(!DESCRIPTIONS.iter().any(|(key, _)| *key == removed));
    }

    assert_eq!(
        description_for("meetings"),
        Some("Bar chart of contributions from the selected source per SA3 meeting, in meeting order. Read: bar height = that meeting's output; sustained high bars = durable capacity, single spikes = meeting-specific pushes (hosting, deadlines, agenda peaks). Compare neighbouring meetings before calling a trend — one tall bar is an event, a rising run is a trend.")
    );
    assert_eq!(
        description_for("single-wi"),
        Some("Bar chart of the selected source's contributions in one meeting, grouped by work item (clean only). Read: this meeting's work-item focus — tall bars are what this source pushed that week. Compare across meetings (each file is separate) rather than over time in one chart.")
    );
    assert_eq!(
        description_for("coop_timeline"),
        Some("Animated co-authored contributions per cooperation partner, accumulating (or per meeting); partners below 6 final docs fold into 'Other'. Read: partners whose bars keep growing are durable alliances; a sudden new bar is a new partnership forming. The final frame matches the static coop chart (plus the <6 tail in 'Other').")
    );
}

// --- generic sidecar writer ----------------------------------------------

#[test]
fn sidecar_writer_exact_header_lists_newlines_csv_and_atomic_writes() {
    assert_eq!(format_figsize((10.0, 6.0)), "10x6");
    assert_eq!(format_figsize((8.5, 4.0)), "8.5x4");
    assert_eq!(format_sidecar_number(3.0), "3");
    assert_eq!(format_sidecar_number(1.5), "1.5");

    let mut sidecar = StatsSidecar::new("custom-class")
        .with_kind("test_kind")
        .with_description("override\nsecond line");
    sidecar
        .push_setting("list", SidecarValue::list(["a", "b"]))
        .unwrap();
    sidecar
        .push_setting("note", "line1\nline2\r\nline3")
        .unwrap();
    sidecar.push_setting("flag", true).unwrap();
    sidecar.push_setting("count", 3_i64).unwrap();
    sidecar.push_setting("ratio", 1.5_f64).unwrap();
    sidecar.set_columns(["Name", "Note"]).unwrap();
    sidecar.push_row(["A, B", "quoted \"value\""]).unwrap();
    sidecar.push_row(["line", "multi\nline"]).unwrap();

    let directory = tempdir().expect("tempdir");
    let image = directory.path().join("nested/chart.png");
    let expected = "# chart_class: custom-class\n# kind: test_kind\n# description: override second line\n# image_file: chart.png\n# list: a; b\n# note: line1 line2 line3\n# flag: True\n# count: 3\n# ratio: 1.5\n# ---\nName,Note\n\"A, B\",\"quoted \"\"value\"\"\"\nline,\"multi\nline\"\n";
    let text = sidecar.render_text(&image).expect("render sidecar text");
    assert_eq!(text, expected);
    assert!(!text.contains("generated_at"));
    let parsed = Sidecar::parse(&text).expect("parse rendered sidecar");
    assert_eq!(
        parsed.rows(),
        [
            vec!["Name".to_owned(), "Note".to_owned()],
            vec!["A, B".to_owned(), "quoted \"value\"".to_owned()],
            vec!["line".to_owned(), "multi\nline".to_owned()],
        ]
    );

    let sidecar_path = sidecar
        .write_image_and_sidecar(&image, b"PNG-BYTES")
        .expect("atomic image+sidecar write");
    assert_eq!(sidecar_path, directory.path().join("nested/chart.txt"));
    assert_eq!(fs::read(&image).unwrap(), b"PNG-BYTES");
    assert_eq!(fs::read_to_string(&sidecar_path).unwrap(), expected);

    let mut written_names: Vec<String> = fs::read_dir(image.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_str().unwrap().to_owned())
        .collect();
    written_names.sort();
    assert_eq!(written_names, vec!["chart.png", "chart.txt"]);

    assert_eq!(StatsSidecar::new("unknown").resolved_description(), "");
    assert_eq!(
        StatsSidecar::new("spec").resolved_description(),
        description_for("spec").unwrap()
    );
    let plain = StatsSidecar::new("x")
        .with_description("d")
        .to_sidecar(Some(Path::new("/dir/x.png")))
        .expect("sidecar without kind");
    let keys: Vec<&str> = plain
        .metadata()
        .iter()
        .map(|(key, _)| key.as_str())
        .collect();
    assert_eq!(keys, vec!["chart_class", "description", "image_file"]);

    let error = StatsSidecar::new("x")
        .render_text(Path::new(""))
        .expect_err("missing image filename must error");
    assert!(matches!(error, StaticChartError::MissingImageFileName(_)));

    let duplicate = sidecar
        .push_setting("flag", false)
        .expect_err("duplicate setting");
    assert!(matches!(duplicate, StaticChartError::Sidecar(_)));
}

// --- metric fixture sanity ------------------------------------------------

#[test]
fn fixture_metrics_pin_clean_unclean_differences() {
    let workbooks = fixture_workbooks();
    let clean: Vec<_> = workbooks
        .iter()
        .map(|wb| compute_meeting(wb, BSI_SOURCE_REGEX, false).expect("clean metrics"))
        .collect();
    let unclean: Vec<_> = workbooks
        .iter()
        .map(|wb| compute_meeting(wb, BSI_SOURCE_REGEX, true).expect("unclean metrics"))
        .collect();
    assert_eq!(
        clean.iter().map(|m| m.bsi_count).collect::<Vec<_>>(),
        vec![3, 2, 2]
    );
    assert_eq!(
        unclean.iter().map(|m| m.bsi_count).collect::<Vec<_>>(),
        vec![4, 2, 3]
    );
    // Intentional P4-07 change: revised rows excluded from clean delegate/coop.
    assert_eq!(
        clean
            .iter()
            .map(|m| {
                m.delegate
                    .iter()
                    .find(|(name, _)| name == "Joerg Andreas")
                    .unwrap()
                    .1
            })
            .collect::<Vec<_>>(),
        vec![0, 0, 1]
    );
    assert_eq!(
        unclean
            .iter()
            .map(|m| {
                m.delegate
                    .iter()
                    .find(|(name, _)| name == "Joerg Andreas")
                    .unwrap()
                    .1
            })
            .collect::<Vec<_>>(),
        vec![1, 0, 1]
    );
    assert_eq!(clean[0].coop, vec![("Nokia".to_owned(), 2)]);
    assert_eq!(
        unclean[0].coop,
        vec![("Nokia".to_owned(), 2), ("Vivo".to_owned(), 1)]
    );
}

// --- plot recipe ----------------------------------------------------------

#[test]
fn plot_clean_unclean_all_sidecars_dimensions_and_determinism() {
    let workbooks = fixture_workbooks();
    let entries = entries();
    let first_dir = tempdir().expect("tempdir");
    let options = PlotOptions {
        output_dir: first_dir.path().to_path_buf(),
        dpi: 72,
        ..PlotOptions::default()
    };
    let outputs = render_static_charts(&entries, &workbooks, &options).expect("plot both variants");
    assert_eq!(outputs.len(), 14);

    let mut expected_order = Vec::new();
    for variant in [StaticVariant::Clean, StaticVariant::Unclean] {
        for key in STATIC_CHART_KEYS {
            expected_order.push((*key, variant));
        }
    }
    let actual_order: Vec<(&str, StaticVariant)> = outputs
        .iter()
        .map(|output| (output.chart_class.as_str(), output.variant))
        .collect();
    assert_eq!(actual_order, expected_order);

    for output in &outputs {
        let unclean = output.variant == StaticVariant::Unclean;
        let expected = expected_static_sidecar(&output.chart_class, unclean, 72);
        let sidecar_path = output
            .sidecar_path
            .as_ref()
            .expect("sidecar path with write_data");
        assert_eq!(sidecar_path, &output.image_path.with_extension("txt"));
        assert!(output.image_path.exists());
        assert_eq!(
            output.image_path.file_name().unwrap().to_str().unwrap(),
            expected.image_file()
        );
        let (width, height) = png_dimensions(&output.image_path);
        let (fig_w, fig_h) = if output.chart_class.starts_with("meetings") {
            (10.0_f64, 7.0_f64)
        } else {
            (10.0_f64, 6.0_f64)
        };
        assert_eq!(
            (width, height),
            ((fig_w * 72.0) as u32, (fig_h * 72.0) as u32),
            "dimensions for {:?}",
            output.chart_class
        );
        assert_exact_sidecar(sidecar_path, &expected);
    }

    // Deterministic bytes across independent output directories.
    let second_dir = tempdir().expect("tempdir");
    let second_options = PlotOptions {
        output_dir: second_dir.path().to_path_buf(),
        ..options.clone()
    };
    let second_outputs =
        render_static_charts(&entries, &workbooks, &second_options).expect("second plot");
    assert_eq!(second_outputs.len(), outputs.len());
    for (first, second) in outputs.iter().zip(&second_outputs) {
        assert_eq!(
            fs::read(&first.image_path).unwrap(),
            fs::read(&second.image_path).unwrap()
        );
        assert_eq!(
            fs::read(first.sidecar_path.as_ref().unwrap()).unwrap(),
            fs::read(second.sidecar_path.as_ref().unwrap()).unwrap()
        );
    }
}

#[test]
fn plot_only_skip_custom_dpi_figsize_and_no_data() {
    let workbooks = fixture_workbooks();
    let entries = entries();
    let directory = tempdir().expect("tempdir");

    let options = PlotOptions {
        variant: VariantSelection::Clean,
        only: Some(vec!["meetings, spec".to_owned()]),
        skip: Some(vec!["spec".to_owned()]),
        output_dir: directory.path().to_path_buf(),
        dpi: 100,
        figsize: Some((8.0, 4.0)),
        source: "bsi".to_owned(),
        top: 99,
        write_data: false,
    };
    let outputs = render_static_charts(&entries, &workbooks, &options).expect("plot meetings only");
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].chart_class, "meetings");
    assert_eq!(
        outputs[0].image_path,
        directory.path().join("contributions_per_meeting.png")
    );
    assert_eq!(outputs[0].sidecar_path, None);
    assert!(!directory
        .path()
        .join("contributions_per_meeting.txt")
        .exists());
    assert_eq!(png_dimensions(&outputs[0].image_path), (800, 400));

    // only/skip order follows STATIC_CHART_KEYS and variant order.
    let directory2 = tempdir().expect("tempdir");
    let options2 = PlotOptions {
        only: Some(vec!["wi,Spec".to_owned(), "spec".to_owned()]),
        output_dir: directory2.path().to_path_buf(),
        dpi: 80,
        ..PlotOptions::default()
    };
    // "Spec" is case-sensitive and therefore unknown.
    let error = render_static_charts(&entries, &workbooks, &options2)
        .expect_err("unknown case-sensitive key must fail");
    assert!(matches!(error, StaticChartError::UnknownCharts(ref names) if names == "Spec"));

    let options3 = PlotOptions {
        only: Some(vec!["wi".to_owned(), "spec".to_owned()]),
        output_dir: directory2.path().to_path_buf(),
        dpi: 80,
        ..PlotOptions::default()
    };
    let outputs3 = render_static_charts(&entries, &workbooks, &options3).expect("subset");
    let classes: Vec<(&str, StaticVariant)> = outputs3
        .iter()
        .map(|output| (output.chart_class.as_str(), output.variant))
        .collect();
    assert_eq!(
        classes,
        vec![
            ("spec", StaticVariant::Clean),
            ("wi", StaticVariant::Clean),
            ("spec", StaticVariant::Unclean),
            ("wi", StaticVariant::Unclean),
        ]
    );
    // Default figure sizes at dpi 80: spec/wi 10x6.
    assert_eq!(png_dimensions(&outputs3[0].image_path), (800, 480));

    // skip unknown is also rejected, and skipping everything selects none.
    let error = render_static_charts(
        &entries,
        &workbooks,
        &PlotOptions {
            skip: Some(vec!["coop,zeta,alpha".to_owned()]),
            ..options.clone()
        },
    )
    .expect_err("unknown skip key");
    assert!(matches!(error, StaticChartError::UnknownCharts(ref names) if names == "alpha, zeta"));

    let error = render_static_charts(
        &entries,
        &workbooks,
        &PlotOptions {
            skip: Some(vec![STATIC_CHART_KEYS.join(",")]),
            ..options.clone()
        },
    )
    .expect_err("skip all charts");
    assert!(matches!(error, StaticChartError::NoChartsSelected));

    // Empty only list behaves like no --only (all keys) like legacy _keys.
    let directory3 = tempdir().expect("tempdir");
    let outputs4 = render_static_charts(
        &entries,
        &workbooks,
        &PlotOptions {
            variant: VariantSelection::Clean,
            only: Some(vec!["".to_owned()]),
            output_dir: directory3.path().to_path_buf(),
            dpi: 72,
            ..PlotOptions::default()
        },
    )
    .expect("empty only means all");
    assert_eq!(outputs4.len(), STATIC_CHART_KEYS.len());
}

#[test]
fn plot_source_presets_custom_regex_and_errors() {
    let workbooks = fixture_workbooks();
    let entries = entries();

    let directory = tempdir().expect("tempdir");
    let outputs = render_static_charts(
        &entries,
        &workbooks,
        &PlotOptions {
            variant: VariantSelection::Clean,
            only: Some(vec!["meetings".to_owned()]),
            output_dir: directory.path().to_path_buf(),
            dpi: 72,
            source: "huawei".to_owned(),
            ..PlotOptions::default()
        },
    )
    .expect("huawei preset plot");
    assert_eq!(outputs.len(), 1);
    let text = fs::read_to_string(outputs[0].sidecar_path.as_ref().unwrap()).unwrap();
    assert!(text.contains("# source: Huawei\n"));
    assert!(text.contains(&format!("# source_filter: {HUAWEI_SOURCE_REGEX}\n")));
    assert!(text.contains("# ---\nMeeting,Huawei-Contributions\n"));
    assert!(text.ends_with(&format!(
        "Meeting,Huawei-Contributions\n{},{}\n{},{}\n{},{}\n",
        LABELS[0], 1, LABELS[1], 1, LABELS[2], 1
    )));

    let directory2 = tempdir().expect("tempdir");
    let outputs2 = render_static_charts(
        &entries,
        &workbooks,
        &PlotOptions {
            variant: VariantSelection::Clean,
            only: Some(vec!["meetings".to_owned()]),
            output_dir: directory2.path().to_path_buf(),
            dpi: 72,
            source: "Nokia".to_owned(),
            ..PlotOptions::default()
        },
    )
    .expect("custom source plot");
    let text2 = fs::read_to_string(outputs2[0].sidecar_path.as_ref().unwrap()).unwrap();
    assert!(text2.contains("# source: Nokia\n"));
    assert!(text2.contains("# source_filter: Nokia\n"));
    assert!(text2.contains("# ---\nMeeting,Selected-Contributions\n"));
    assert!(text2.ends_with(&format!(
        "Meeting,Selected-Contributions\n{},{}\n{},{}\n{},{}\n",
        LABELS[0], 2, LABELS[1], 1, LABELS[2], 0
    )));

    let error = render_static_charts(
        &entries,
        &workbooks,
        &PlotOptions {
            source: "[unclosed".to_owned(),
            output_dir: directory.path().to_path_buf(),
            ..PlotOptions::default()
        },
    )
    .expect_err("invalid source regex");
    assert!(matches!(error, StaticChartError::InvalidSource { .. }));
    assert!(error.to_string().contains("invalid source regex"));

    let error = plot_from_directory(
        &directory3_path(),
        None,
        &PlotOptions {
            only: Some(vec!["not-a-chart".to_owned()]),
            ..PlotOptions::default()
        },
    )
    .expect_err("keys validate before reading data dir");
    assert!(matches!(error, StaticChartError::UnknownCharts(ref names) if names == "not-a-chart"));

    assert!(parse_figsize("12x7").is_ok());
    assert_eq!(parse_figsize("8.5X4.0").unwrap(), (8.5, 4.0));
    for bad in ["12", "12x", "a x b", "1x2x3"] {
        let error = parse_figsize(bad).expect_err("invalid figsize");
        assert!(matches!(error, StaticChartError::InvalidFigsize(_)));
    }
}

fn directory3_path() -> PathBuf {
    PathBuf::from("/definitely/missing/stats-data")
}

// --- all helper -----------------------------------------------------------

#[test]
fn render_all_static_uses_clean_and_unclean_defaults() {
    let workbooks = fixture_workbooks();
    let entries = entries();
    let directory = tempdir().expect("tempdir");
    let outputs = render_all_static(&entries, &workbooks, directory.path()).expect("all static");
    assert_eq!(outputs.len(), 14);
    assert_eq!(outputs[0].chart_class, "meetings");
    assert_eq!(outputs[0].variant, StaticVariant::Clean);
    assert_eq!(outputs[7].chart_class, "meetings");
    assert_eq!(outputs[7].variant, StaticVariant::Unclean);

    let meetings_sidecar =
        fs::read_to_string(directory.path().join("contributions_per_meeting.txt"))
            .expect("clean meetings sidecar");
    assert!(meetings_sidecar.contains("# chart_class: meetings\n"));
    assert!(meetings_sidecar.contains("# variant: clean\n"));
    assert!(meetings_sidecar.contains("# dpi: 300\n"));
    assert!(meetings_sidecar.contains("# figsize: 10x7\n"));
    assert!(meetings_sidecar.contains("Meeting,BSI-Contributions\n"));
    assert!(!meetings_sidecar.contains("sorted_descending"));

    let spec_sidecar =
        fs::read_to_string(directory.path().join("unclean_contributions_per_spec.txt"))
            .expect("unclean spec sidecar");
    assert!(
        spec_sidecar.contains("# title: [unclean] Contributions of BSI to the specifications\n")
    );
    assert!(spec_sidecar.contains("# sorted_descending: True\n"));
    assert!(spec_sidecar.contains("# dpi: 300\n"));
    assert!(spec_sidecar.contains("# figsize: 10x6\n"));
    assert!(spec_sidecar.contains("Spec,uncleanBSI-Contributions\n"));

    assert_eq!(
        png_dimensions(&directory.path().join("contributions_per_meeting.png")),
        (3000, 2100)
    );
    assert_eq!(
        png_dimensions(&directory.path().join("contributions_per_spec.png")),
        (3000, 1800)
    );
}

// --- single recipe --------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn expected_single_meta(
    chart_class: &str,
    image_file: &str,
    dpi: u32,
    source_label: &str,
    source_filter: &str,
    meeting_file: &str,
    label: &str,
    date: &str,
    title: &str,
) -> Vec<(String, String)> {
    let mut meta = header_meta(chart_class, "single_meeting_chart", image_file);
    meta.push(pair("title", title));
    meta.push(pair("dpi", dpi.to_string()));
    meta.push(pair("figsize", "10x6"));
    meta.push(pair("sorted_descending", "True"));
    meta.push(pair("variant", "clean"));
    meta.push(pair("source", source_label));
    meta.push(pair("source_filter", source_filter));
    meta.push(pair("meeting_file", meeting_file));
    meta.push(pair("meeting_label", label));
    meta.push(pair("meeting_date", date));
    meta
}

#[test]
fn single_charts_titles_columns_settings_and_stem() {
    let workbooks = fixture_workbooks();
    let wb = &workbooks[0];
    let directory = tempdir().expect("tempdir");
    let meeting = MeetingEntry::new(
        "TDoc_List_Meeting_SA3#126.xlsx",
        "SA3#126-Goa",
        Some("2023-11-01".to_owned()),
    );
    let file_path = Path::new("TDoc_List_Meeting_SA3#126.xlsx");
    let options = SingleOptions {
        output_dir: directory.path().to_path_buf(),
        dpi: 100,
        source: "bsi".to_owned(),
    };
    let outputs =
        render_single_charts(wb, file_path, Some(&meeting), &options).expect("single charts");
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0].chart_class, "single-wi");
    assert_eq!(outputs[1].chart_class, "single-agenda");
    assert_eq!(outputs[0].variant, StaticVariant::Clean);

    let wi_image = directory
        .path()
        .join("contributions_per_WI_TDoc_List_Meeting_SA3#126.png");
    let agenda_image = directory
        .path()
        .join("contributions_per_agenda_TDoc_List_Meeting_SA3#126.png");
    assert_eq!(outputs[0].image_path, wi_image);
    assert_eq!(outputs[1].image_path, agenda_image);
    assert_eq!(png_dimensions(&wi_image), (1000, 600));
    assert_eq!(png_dimensions(&agenda_image), (1000, 600));

    let wi_expected = ExpectedSidecar {
        meta: expected_single_meta(
            "single-wi",
            "contributions_per_WI_TDoc_List_Meeting_SA3#126.png",
            100,
            "BSI",
            BSI_SOURCE_REGEX,
            "TDoc_List_Meeting_SA3#126.xlsx",
            "SA3#126-Goa",
            "2023-11-01",
            "Work Items of contributions of BSI to the specifications",
        ),
        columns: vec!["Work Item".to_owned(), "BSI-Contributions".to_owned()],
        rows: sidecar_rows(&[&["SCAS_5G", "1"], &["FS_SEC", "1"], &["SCAS_5G_Maint", "1"]]),
    };
    assert_exact_sidecar(outputs[0].sidecar_path.as_ref().unwrap(), &wi_expected);

    let agenda_expected = ExpectedSidecar {
        meta: expected_single_meta(
            "single-agenda",
            "contributions_per_agenda_TDoc_List_Meeting_SA3#126.png",
            100,
            "BSI",
            BSI_SOURCE_REGEX,
            "TDoc_List_Meeting_SA3#126.xlsx",
            "SA3#126-Goa",
            "2023-11-01",
            "Documents per Agenda Item",
        ),
        columns: vec!["Agenda item".to_owned(), "Documents".to_owned()],
        rows: sidecar_rows(&[&["A", "2"], &["B", "1"], &["C", "1"]]),
    };
    assert_exact_sidecar(outputs[1].sidecar_path.as_ref().unwrap(), &agenda_expected);

    // Data-level fallback: no entry -> label derived from filename, empty
    // date, Huawei source, hardcoded BSI column, final extension dropped.
    let file_name = "TDoc_List_Meeting_SA3#126.part.xlsx";
    let charts = build_single_charts(wb, Path::new(file_name), None, "huawei", 72)
        .expect("build single fallback");
    assert_eq!(charts.len(), 2);
    assert_eq!(
        charts[0].file_name,
        "contributions_per_WI_TDoc_List_Meeting_SA3#126.part.png"
    );
    assert_eq!(
        charts[1].file_name,
        "contributions_per_agenda_TDoc_List_Meeting_SA3#126.part.png"
    );
    match &charts[0].plot {
        StaticPlot::Bar(spec) => {
            assert_eq!(
                spec.title,
                "Work Items of contributions of Huawei to the specifications"
            );
            assert_eq!(spec.x_label.as_deref(), Some("WI of Contribution"));
            assert_eq!(spec.y_label.as_deref(), Some("Contributions"));
        }
        other => panic!("unexpected plot: {other:?}"),
    }
    let image = directory.path().join(&charts[0].file_name);
    let expected = ExpectedSidecar {
        meta: expected_single_meta(
            "single-wi",
            &charts[0].file_name,
            72,
            "Huawei",
            HUAWEI_SOURCE_REGEX,
            file_name,
            "SA3#126.part",
            "",
            "Work Items of contributions of Huawei to the specifications",
        ),
        columns: vec!["Work Item".to_owned(), "BSI-Contributions".to_owned()],
        rows: sidecar_rows(&[&["SCAS_5G", "1"]]),
    };
    let rendered = charts[0]
        .sidecar
        .render_text(&image)
        .expect("render single sidecar");
    assert_eq!(
        rendered,
        expected_sidecar_text(&expected.meta, &expected.columns, &expected.rows)
    );

    let error = build_single_charts(wb, Path::new(""), None, "bsi", 72)
        .expect_err("empty path must be rejected");
    assert!(matches!(error, StaticChartError::InvalidMeetingFile { .. }));

    let error = build_single_charts(wb, Path::new("bad.xlsx"), None, "[bad", 72)
        .expect_err("invalid source must be rejected");
    assert!(matches!(error, StaticChartError::InvalidSource { .. }));
}

// --- data-level builder ---------------------------------------------------

#[test]
fn build_static_chart_exposes_specs_and_empty_meetings_error_documentedly() {
    let workbooks = fixture_workbooks();
    let entries = entries();
    let metrics = vec![
        compute_meeting(&workbooks[0], BSI_SOURCE_REGEX, false).unwrap(),
        compute_meeting(&workbooks[1], BSI_SOURCE_REGEX, false).unwrap(),
        compute_meeting(&workbooks[2], BSI_SOURCE_REGEX, false).unwrap(),
    ];
    let request = StaticChartRequest {
        key: "meetings-positive",
        meetings: &entries,
        metrics: &metrics,
        variant: StaticVariant::Clean,
        source: "BSI",
        source_filter: Some(BSI_SOURCE_REGEX),
        layout: StaticChartLayout {
            dpi: 72,
            figsize: None,
        },
    };
    let chart = build_static_chart(&request).expect("build positive chart");
    assert_eq!(chart.key, "meetings-positive");
    assert_eq!(chart.file_name, "contributions_per_meeting_positive.png");
    assert_eq!(chart.dimensions.width_px, 720);
    assert_eq!(chart.dimensions.height_px, 504);
    assert_eq!(chart.sidecar.settings[0].0, "variant");
    match &chart.plot {
        StaticPlot::OverlayPositive(spec) => {
            assert_eq!(
                spec.title,
                "BSI Contributions per Meeting (positive outcome)"
            );
            assert_eq!(spec.categories.len(), 3);
            assert_eq!(spec.categories[0].name, LABELS[0]);
            assert_eq!(spec.categories[0].total, 3.0);
            assert_eq!(spec.categories[0].positive, 3.0);
        }
        other => panic!("unexpected plot: {other:?}"),
    }

    let error = build_static_chart(&StaticChartRequest {
        key: "bogus",
        ..request
    })
    .expect_err("unknown key");
    assert!(matches!(error, StaticChartError::UnknownCharts(ref key) if key == "bogus"));

    let error = build_static_chart(&StaticChartRequest {
        metrics: &metrics[..2],
        ..request
    })
    .expect_err("mismatched metrics");
    assert!(matches!(
        error,
        StaticChartError::WorkbookCountMismatch {
            meetings: 3,
            workbooks: 2
        }
    ));

    // Empty meetings: settings degrade gracefully ("" first/last, count 0)
    // and rendering reports the typed EmptyData render error.
    let empty = build_static_chart(&StaticChartRequest {
        key: "meetings",
        meetings: &[],
        metrics: &[],
        variant: StaticVariant::Clean,
        source: "BSI",
        source_filter: None,
        layout: StaticChartLayout {
            dpi: 72,
            figsize: None,
        },
    })
    .expect("empty meeting chart spec");
    let settings: BTreeMap<&str, String> = empty
        .sidecar
        .settings
        .iter()
        .map(|(key, value)| (key.as_str(), value.header_value()))
        .collect();
    assert_eq!(
        settings.get("meetings_count").map(String::as_str),
        Some("0")
    );
    assert_eq!(settings.get("meetings_first").map(String::as_str), Some(""));
    assert_eq!(settings.get("meetings_last").map(String::as_str), Some(""));
    assert_eq!(settings.get("meetings").map(String::as_str), Some(""));
    assert!(!settings.contains_key("source_filter"));
    let error = empty
        .render_png()
        .expect_err("empty chart must fail render");
    assert!(matches!(
        error,
        StaticChartError::Render(RenderError::EmptyData)
    ));
}
