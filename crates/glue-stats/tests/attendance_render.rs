//! Attendance/country/graph renderer tests (P4-14): synthetic facts DB,
//! pie/timeline/animation/heatmap PNG/GIF output, exact deterministic
//! sidecars, and no-data errors.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::io::Cursor;
use std::path::Path;

use glue_core::sidecar::Sidecar;
use glue_stats::analytics::{org_lift, Basis, Grain, OrgLift, Presence};
use glue_stats::render::{
    animated_pie, chart_description, country_pie, country_timeline, format_compact_number,
    format_csv_number, group_bridges_heatmap, group_bridges_heatmap_from_bridges, org_lift_heatmap,
    period_setting, prepare_group_bridges_heatmap, prepare_org_lift_heatmap, render_animated_pie,
    render_country_pie, render_country_timeline, render_group_bridges_heatmap,
    render_org_lift_heatmap, render_roles_pie, roles_pie, write_stats_sidecar, AnimatedPieOptions,
    AttendanceRenderError, AttendanceSidecar, AttendanceSidecarValue, CountryPieOptions,
    CountryTimelineOptions, RolesPieOptions, CHART_DESCRIPTIONS,
};
use glue_stats::schema::ensure_stats_schema;
use rusqlite::{params, Connection};
use tempfile::{tempdir, TempDir};

type TestResult = Result<(), Box<dyn Error>>;

// --- synthetic database fixture -------------------------------------------

fn new_db() -> (TempDir, Connection) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("attendance.sqlite");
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

/// Synthetic fixture covering meetings across quarters/years, cancelled
/// meetings, weights, online/unconfirmed rows, roles and ownership versions.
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

    // participant, person, meeting, org, role, presence_type, confirmed, reg, legacy
    // M1 SA3 2024-Q1
    insert_attendance(
        conn,
        1,
        1,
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
        2,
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
        3,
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
        4,
        1,
        4,
        "vice_chair",
        Some(2),
        1,
        Some("TAIWAN"),
        Some("FRANCE"),
    );
    // M2 SA3 2024-Q2
    insert_attendance(
        conn,
        5,
        1,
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
        6,
        2,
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
        7,
        4,
        2,
        4,
        "vice_chair",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("FRANCE"),
    );
    insert_attendance(
        conn,
        8,
        5,
        2,
        1,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    // M3 RAN2 cancelled 2024-Q2 (ignored by every chart)
    insert_attendance(
        conn,
        9,
        1,
        3,
        1,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    // M4 RAN2 2024-Q4
    insert_attendance(
        conn,
        10,
        1,
        4,
        1,
        "chair",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    insert_attendance(
        conn,
        11,
        3,
        4,
        3,
        "delegate",
        Some(2),
        1,
        Some("TAIWAN"),
        None,
    );
    insert_attendance(
        conn,
        12,
        6,
        4,
        2,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("GERMANY"),
    );
    // M5 CT4 2025-Q1
    insert_attendance(
        conn,
        13,
        1,
        5,
        1,
        "delegate",
        Some(2),
        1,
        Some("SWEDEN"),
        Some("SWEDEN"),
    );
    insert_attendance(
        conn,
        14,
        7,
        5,
        4,
        "delegate",
        Some(2),
        1,
        Some("FRANCE"),
        Some("FRANCE"),
    );
    insert_attendance(
        conn,
        15,
        3,
        5,
        3,
        "subgroup_chair",
        Some(2),
        1,
        Some("TAIWAN"),
        None,
    );
    insert_attendance(
        conn,
        16,
        2,
        5,
        2,
        "vice_chair",
        Some(2),
        1,
        Some("FRANCE"),
        Some("GERMANY"),
    );
}

// --- sidecar and image helpers --------------------------------------------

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
    assert!(!text.contains("generated_at"));
    let parsed = Sidecar::parse(&text).expect("sidecar parses");
    let meta: Vec<(String, String)> = parsed
        .metadata()
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let body = parsed.rows();
    assert!(!body.is_empty(), "sidecar always contains the CSV header");
    let columns = body[0].clone();
    let rows = body[1..].to_vec();
    ParsedSidecar {
        text,
        meta,
        columns,
        rows,
    }
}

struct DecodedPng {
    width: u32,
    height: u32,
}

fn decode_png_dims(bytes: &[u8]) -> Result<DecodedPng, Box<dyn Error>> {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
    let mut buffer = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer)?;
    assert_eq!(frame.color_type, png::ColorType::Rgb);
    Ok(DecodedPng { width, height })
}

struct DecodedGif {
    width: u16,
    height: u16,
    repeat: gif::Repeat,
    frames: Vec<(u16, u16, u16)>, // delay cs, width, height
}

fn decode_gif(bytes: &[u8]) -> Result<DecodedGif, Box<dyn Error>> {
    assert_eq!(&bytes[..6], b"GIF89a");
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(Cursor::new(bytes))?;
    let width = decoder.width();
    let height = decoder.height();
    let repeat = decoder.repeat();
    let mut frames = Vec::new();
    while let Some(frame) = decoder.read_next_frame()? {
        frames.push((frame.delay, frame.width, frame.height));
    }
    Ok(DecodedGif {
        width,
        height,
        repeat,
        frames,
    })
}

fn approx(actual: &str, expected: f64, tolerance: f64) {
    let value: f64 = actual
        .parse()
        .unwrap_or_else(|_| panic!("expected numeric cell, got {actual:?}"));
    assert!(
        (value - expected).abs() <= tolerance,
        "expected {expected}, got {value} ({actual})"
    );
}

// --- descriptions and generic sidecar writer --------------------------------

#[test]
fn descriptions_match_legacy_exactly() {
    let keys: Vec<&str> = CHART_DESCRIPTIONS.iter().map(|(key, _)| *key).collect();
    assert_eq!(
        keys,
        vec![
            "country_pie",
            "roles_pie",
            "country_timeline",
            "animated_pie",
            "group_bridges_heatmap",
            "org_lift_heatmap"
        ]
    );
    assert_eq!(
        chart_description("country_pie"),
        Some("Delegate share by country as a pie for the selected basis/presence/period. Read: slice size = that country's share of all delegates; big slices dominate the room, the others/unresolved remainder shows how much is long tail vs unattributed. Pair with the timeline for absolute numbers — a pie only ever shows relative share.")
    );
    assert_eq!(
        chart_description("roles_pie"),
        Some("Chair and vice-chair positions by country as paired pies. Read: compare the same slice between the two pies — a country larger in leadership than in the delegate pie (country_shares) is over-represented in roles relative to its presence; a country big in attendance but absent here holds presence without formal leadership.")
    );
    assert_eq!(
        chart_description("country_timeline"),
        Some("Attendance over time for the top countries (smoothed lines). Read: height = delegates per period on the selected presence/basis; peaks are meeting seasons, sustained slopes are growth/decline of a national contingent. Use the F2F-only vs F2F+remote variant (settings) to separate physical presence from total engagement — the gap between them is the remote share.")
    );
    assert_eq!(
        chart_description("animated_pie"),
        Some("Animated pie of delegate share by country over successive periods, fixed slice order/colours. Read: slices that grow are gaining relative share even if all countries grow absolutely — the pie always sums to 100%, so use the country timeline for absolute headcounts and this for shifts in balance/overtakes.")
    );
    assert_eq!(
        chart_description("group_bridges_heatmap"),
        Some("Heatmap of distinct people attending pairs of working groups (groups ordered alphabetically on both axes; the top max_groups by shared people are selected). Read: bright off-diagonal cells = large shared delegate pools (the same people carry both groups' work); the diagonal is each group's own size. Bright bridges between otherwise distant groups flag where expertise (or scheduling conflicts) transfers across 3GPP.")
    );
    assert_eq!(
        chart_description("org_lift_heatmap"),
        Some("Heatmap of organisation co-presence lift across meetings. Read: cell >1 = the pair attends the same meetings more often than chance given their sizes, <1 = they tend to appear separately; 1 is independence. Dark cells mark organisations that move in the same circles; check counts in the sidecar — rare organisations can show extreme lift on few meetings.")
    );
    assert_eq!(chart_description("unknown"), None);
    assert_eq!(format_compact_number(3.0), "3");
    assert_eq!(format_compact_number(-0.0), "0");
    assert_eq!(format_compact_number(1.5), "1.5");
    assert_eq!(format_compact_number(1.7), "1.7");
    assert_eq!(format_csv_number(f64::NAN), "");
    assert_eq!(
        AttendanceSidecarValue::list(["a", "b"]).header_value(),
        "a; b"
    );
    assert_eq!(
        AttendanceSidecarValue::text("line1\nline2\r\nline3")
            .header_value()
            .as_str(),
        "line1 line2 line3"
    );
    assert_eq!(AttendanceSidecarValue::boolean(true).header_value(), "True");
    assert_eq!(
        AttendanceSidecarValue::boolean(false).header_value(),
        "False"
    );
    assert_eq!(period_setting(&None).header_value(), "None");
    assert_eq!(
        period_setting(&Some(("2024-01-01".to_owned(), "2024-12-31".to_owned()))).header_value(),
        "2024-01-01; 2024-12-31"
    );
}

#[test]
fn sidecar_writer_exact_format_atomic_writes_and_errors() -> TestResult {
    let dir = tempdir()?;
    let image = dir.path().join("nested/dir/chart.png");
    let mut sidecar = AttendanceSidecar::new("custom_class", "static_chart")
        .with_description("first line\nsecond line");
    sidecar.push_setting("flag", true)?;
    sidecar.push_setting("period", period_setting(&None))?;
    sidecar.push_setting("list", AttendanceSidecarValue::list(["a", "b"]))?;
    sidecar.push_setting("ratio", 1.5_f64)?;
    sidecar.set_columns(["Name", "Note"])?;
    sidecar.push_row(["A, B", "quoted \"value\""])?;
    let expected = "# chart_class: custom_class\n# kind: static_chart\n# description: first line second line\n# image_file: chart.png\n# flag: True\n# period: None\n# list: a; b\n# ratio: 1.5\n# ---\nName,Note\n\"A, B\",\"quoted \"\"value\"\"\"\n";
    assert_eq!(sidecar.render_text(&image)?, expected);
    let sidecar_path = sidecar.write_image_and_sidecar(&image, b"IMAGE")?;
    assert_eq!(sidecar_path, dir.path().join("nested/dir/chart.txt"));
    assert_eq!(fs::read(&image)?, b"IMAGE");
    assert_eq!(fs::read_to_string(&sidecar_path)?, expected);
    let mut names: Vec<String> = fs::read_dir(image.parent().unwrap())?
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["chart.png", "chart.txt"]);

    // Generic free function writes only the sidecar.
    let only_image = dir.path().join("only/chart.png");
    let written = write_stats_sidecar(
        &only_image,
        "custom_class",
        "static_chart",
        Some("override"),
        &[("count".to_owned(), AttendanceSidecarValue::integer(3))],
        &["a", "b"],
        &[vec!["1".to_owned(), "2".to_owned()]],
    )?;
    assert_eq!(written, dir.path().join("only/chart.txt"));
    assert!(!only_image.exists());
    let parsed = read_sidecar(&only_image);
    assert_eq!(parsed.get("description"), "override");
    assert_eq!(parsed.get("count"), "3");
    assert_eq!(parsed.rows, vec![vec!["1".to_owned(), "2".to_owned()]]);

    let unknown = AttendanceSidecar::new("bogus", "static_chart");
    let error = unknown.render_text(&image).unwrap_err();
    assert!(matches!(error, AttendanceRenderError::UnknownChartClass(_)));
    let error = AttendanceSidecar::new("custom_class", "static_chart")
        .with_description("x")
        .render_text(Path::new(""))
        .unwrap_err();
    assert!(matches!(
        error,
        AttendanceRenderError::MissingImageFileName(_)
    ));
    Ok(())
}

// --- country_pie -----------------------------------------------------------

#[test]
fn country_pie_png_sidecar_rows_and_options() -> TestResult {
    let (dir, conn) = new_db();
    seed_db(&conn);
    let options = CountryPieOptions::default();
    let out = dir.path().join("nested/country_shares.png");
    let output = country_pie(&conn, &options, &out)?;
    assert_eq!(output.image_path, out);
    assert_eq!(output.sidecar_path, out.with_extension("txt"));
    let png = fs::read(&out)?;
    let dims = decode_png_dims(&png)?;
    assert_eq!((dims.width, dims.height), (960, 720));
    assert!(png.len() > 500);

    let sidecar = read_sidecar(&out);
    assert_eq!(
        sidecar.keys(),
        vec![
            "chart_class",
            "kind",
            "description",
            "image_file",
            "version",
            "basis",
            "presence",
            "weighted",
            "period",
            "top",
            "dpi"
        ]
    );
    assert_eq!(sidecar.get("chart_class"), "country_pie");
    assert_eq!(sidecar.get("kind"), "static_chart");
    assert_eq!(
        sidecar.get("description"),
        chart_description("country_pie").unwrap()
    );
    assert_eq!(sidecar.get("image_file"), "country_shares.png");
    assert_eq!(sidecar.get("version"), "1");
    assert_eq!(sidecar.get("basis"), "owner");
    assert_eq!(sidecar.get("presence"), "confirmed_f2f");
    assert_eq!(sidecar.get("weighted"), "False");
    assert_eq!(sidecar.get("period"), "None");
    assert_eq!(sidecar.get("top"), "13");
    assert_eq!(sidecar.get("dpi"), "150");
    assert_eq!(sidecar.columns, vec!["country", "value", "share_pct"]);
    let countries: Vec<&str> = sidecar.rows.iter().map(|row| row[0].as_str()).collect();
    assert_eq!(
        countries,
        vec!["Sweden", "France", "Germany", "(unresolved)"]
    );
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| row[1].as_str())
            .collect::<Vec<_>>(),
        vec!["4", "3", "3", "3"]
    );
    approx(&sidecar.rows[0][2], 400.0 / 13.0, 1e-9);
    approx(&sidecar.rows[1][2], 300.0 / 13.0, 1e-9);
    approx(&sidecar.rows[2][2], 300.0 / 13.0, 1e-9);
    approx(&sidecar.rows[3][2], 300.0 / 13.0, 1e-9);
    let share_sum: f64 = sidecar
        .rows
        .iter()
        .map(|row| row[2].parse::<f64>().unwrap())
        .sum();
    assert!((share_sum - 100.0).abs() < 1e-9);

    // Deterministic re-run is byte-identical for both image and sidecar.
    let out_repeat = dir.path().join("repeat/country_shares.png");
    country_pie(&conn, &options, &out_repeat)?;
    assert_eq!(fs::read(&out_repeat)?, png);
    assert_eq!(
        fs::read_to_string(out_repeat.with_extension("txt"))?,
        sidecar.text
    );

    // Weighted + top folding + period settings.
    let weighted = CountryPieOptions {
        weighted: true,
        top: 2,
        period: Some(("2024-01-01".to_owned(), "2024-12-31".to_owned())),
        ..CountryPieOptions::default()
    };
    let weighted_out = dir.path().join("weighted.png");
    country_pie(&conn, &weighted, &weighted_out)?;
    let sidecar = read_sidecar(&weighted_out);
    assert_eq!(sidecar.get("weighted"), "True");
    assert_eq!(sidecar.get("top"), "2");
    assert_eq!(sidecar.get("period"), "2024-01-01; 2024-12-31");
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec!["Sweden", "Germany", "others", "(unresolved)"]
    );
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| row[1].as_str())
            .collect::<Vec<_>>(),
        vec!["2.5", "2", "1.5", "2"]
    );
    approx(&sidecar.rows[0][2], 100.0 * 2.5 / 8.0, 1e-9);
    approx(&sidecar.rows[1][2], 25.0, 1e-9);
    approx(&sidecar.rows[2][2], 100.0 * 1.5 / 8.0, 1e-9);
    approx(&sidecar.rows[3][2], 25.0, 1e-9);

    // Registration basis ignores ownership version and uses display names.
    let registration = CountryPieOptions {
        basis: Basis::Registration,
        presence: Presence::Registered,
        version: 2,
        ..CountryPieOptions::default()
    };
    let registration_out = dir.path().join("registration.png");
    render_country_pie(&conn, &registration, &registration_out)?;
    let sidecar = read_sidecar(&registration_out);
    assert_eq!(sidecar.get("basis"), "registration");
    assert_eq!(sidecar.get("presence"), "registered");
    assert_eq!(sidecar.get("version"), "2");
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| (row[0].as_str(), row[1].as_str()))
            .collect::<Vec<_>>(),
        vec![("Sweden", "6"), ("Taiwan", "5"), ("France", "4")]
    );
    approx(&sidecar.rows[0][2], 40.0, 1e-9);

    // Empty selection errors and writes no image.
    let empty = CountryPieOptions {
        period: Some(("1990-01-01".to_owned(), "1990-12-31".to_owned())),
        ..CountryPieOptions::default()
    };
    let empty_out = dir.path().join("empty.png");
    assert!(country_pie(&conn, &empty, &empty_out).is_err());
    assert!(!empty_out.exists());
    assert!(!empty_out.with_extension("txt").exists());
    Ok(())
}

// --- roles_pie -------------------------------------------------------------

#[test]
fn roles_pie_series_order_rows_and_dimensions() -> TestResult {
    let (dir, conn) = new_db();
    seed_db(&conn);
    let options = RolesPieOptions::default();
    let out = dir.path().join("nested/role_shares.png");
    let output = roles_pie(&conn, &options, &out)?;
    let png = fs::read(&out)?;
    let dims = decode_png_dims(&png)?;
    assert_eq!((dims.width, dims.height), (2700, 1050));
    assert_eq!(output.sidecar_path, out.with_extension("txt"));

    let sidecar = read_sidecar(&out);
    assert_eq!(
        sidecar.keys(),
        vec![
            "chart_class",
            "kind",
            "description",
            "image_file",
            "version",
            "basis",
            "presence",
            "weighted",
            "period",
            "top",
            "dpi",
            "figsize"
        ]
    );
    assert_eq!(sidecar.get("chart_class"), "roles_pie");
    assert_eq!(
        sidecar.get("description"),
        chart_description("roles_pie").unwrap()
    );
    assert_eq!(sidecar.get("top"), "9");
    assert_eq!(sidecar.get("dpi"), "150");
    assert_eq!(sidecar.get("figsize"), "18x7");
    assert_eq!(sidecar.get("period"), "None");
    assert_eq!(
        sidecar.columns,
        vec!["series", "country", "value", "share_pct"]
    );
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| (row[0].as_str(), row[1].as_str(), row[2].as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("chair", "Sweden", "2"),
            ("chair", "(unresolved)", "1"),
            ("vice_chair", "France", "2"),
            ("vice_chair", "Germany", "1"),
        ]
    );
    approx(&sidecar.rows[0][3], 200.0 / 3.0, 1e-9);
    approx(&sidecar.rows[1][3], 100.0 / 3.0, 1e-9);
    approx(&sidecar.rows[2][3], 200.0 / 3.0, 1e-9);
    approx(&sidecar.rows[3][3], 100.0 / 3.0, 1e-9);

    // Determinism.
    let out_repeat = dir.path().join("repeat/role_shares.png");
    render_roles_pie(&conn, &options, &out_repeat)?;
    assert_eq!(fs::read(&out_repeat)?, png);
    assert_eq!(
        fs::read_to_string(out_repeat.with_extension("txt"))?,
        sidecar.text
    );

    // Title suffix and no-data error.
    let suffix = RolesPieOptions {
        title_suffix: " (FY)".to_owned(),
        presence: Presence::ConfirmedF2f,
        ..RolesPieOptions::default()
    };
    roles_pie(&conn, &suffix, dir.path().join("suffix.png"))?;
    let empty = RolesPieOptions {
        period: Some(("1990-01-01".to_owned(), "1990-12-31".to_owned())),
        ..RolesPieOptions::default()
    };
    assert!(roles_pie(&conn, &empty, dir.path().join("empty.png")).is_err());
    Ok(())
}

// --- country_timeline ------------------------------------------------------

#[test]
fn country_timeline_gap_fill_smoothing_min_attendees_and_errors() -> TestResult {
    let (dir, conn) = new_db();
    seed_db(&conn);
    let options = CountryTimelineOptions {
        top: 1,
        smooth: 1,
        ..CountryTimelineOptions::default()
    };
    let out = dir.path().join("nested/country_attendance_timeline.png");
    let output = country_timeline(&conn, &options, &out)?;
    let png = fs::read(&out)?;
    let dims = decode_png_dims(&png)?;
    assert_eq!((dims.width, dims.height), (1800, 900));
    assert_eq!(
        output.periods,
        vec!["2024-Q1", "2024-Q2", "2024-Q3", "2024-Q4", "2025-Q1"]
    );
    assert_eq!(output.countries, vec!["Sweden"]);
    assert_eq!(output.active, vec![true, true, false, true, true]);

    let sidecar = read_sidecar(&out);
    assert_eq!(
        sidecar.keys(),
        vec![
            "chart_class",
            "kind",
            "description",
            "image_file",
            "grain",
            "top",
            "smooth",
            "min_attendees",
            "presence",
            "basis",
            "version",
            "weighted",
            "period",
            "dpi",
            "figsize"
        ]
    );
    assert_eq!(sidecar.get("chart_class"), "country_timeline");
    assert_eq!(sidecar.get("kind"), "static_chart");
    assert_eq!(
        sidecar.get("description"),
        chart_description("country_timeline").unwrap()
    );
    assert_eq!(sidecar.get("image_file"), "country_attendance_timeline.png");
    assert_eq!(sidecar.get("grain"), "quarter");
    assert_eq!(sidecar.get("top"), "1");
    assert_eq!(sidecar.get("smooth"), "1");
    assert_eq!(sidecar.get("min_attendees"), "0");
    assert_eq!(sidecar.get("presence"), "confirmed");
    assert_eq!(sidecar.get("basis"), "owner");
    assert_eq!(sidecar.get("version"), "1");
    assert_eq!(sidecar.get("weighted"), "False");
    assert_eq!(sidecar.get("period"), "None");
    assert_eq!(sidecar.get("dpi"), "150");
    assert_eq!(sidecar.get("figsize"), "12x6");
    assert_eq!(
        sidecar.columns,
        vec![
            "period",
            "country",
            "share_pct",
            "smoothed_share_pct",
            "total_attendees",
            "active"
        ]
    );
    assert_eq!(sidecar.rows.len(), 5);
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec!["2024-Q1", "2024-Q2", "2024-Q3", "2024-Q4", "2025-Q1"]
    );
    assert!(sidecar.rows.iter().all(|row| row[1] == "Sweden"));
    approx(&sidecar.rows[0][2], 25.0, 1e-9);
    approx(&sidecar.rows[0][3], 25.0, 1e-9);
    assert_eq!(sidecar.rows[0][4], "4");
    assert_eq!(sidecar.rows[0][5], "True");
    approx(&sidecar.rows[1][2], 200.0 / 3.0, 1e-9);
    approx(&sidecar.rows[1][3], 200.0 / 3.0, 1e-9);
    assert_eq!(sidecar.rows[1][4], "3");
    assert_eq!(sidecar.rows[1][5], "True");
    // Gap quarter: NaN cells are empty CSV fields and active is False.
    assert_eq!(sidecar.rows[2][2], "");
    assert_eq!(sidecar.rows[2][3], "");
    assert_eq!(sidecar.rows[2][4], "");
    assert_eq!(sidecar.rows[2][5], "False");
    approx(&sidecar.rows[3][2], 100.0 / 3.0, 1e-9);
    assert_eq!(sidecar.rows[3][4], "3");
    assert_eq!(sidecar.rows[4][4], "4");
    approx(&sidecar.rows[4][2], 25.0, 1e-9);

    // Rolling mean window across active/gap periods.
    let smooth_out = dir.path().join("smooth.png");
    let smooth_options = CountryTimelineOptions {
        top: 1,
        smooth: 2,
        ..CountryTimelineOptions::default()
    };
    country_timeline(&conn, &smooth_options, &smooth_out)?;
    let sidecar = read_sidecar(&smooth_out);
    assert_eq!(sidecar.get("smooth"), "2");
    approx(&sidecar.rows[0][3], 25.0, 1e-9);
    approx(&sidecar.rows[1][3], (25.0 + 200.0 / 3.0) / 2.0, 1e-9);
    assert_eq!(sidecar.rows[2][3], "");
    approx(&sidecar.rows[3][3], 100.0 / 3.0, 1e-9);
    approx(&sidecar.rows[4][3], (100.0 / 3.0 + 25.0) / 2.0, 1e-9);

    // Weighted and F2F variations change values/totals and settings.
    let weighted_out = dir.path().join("weighted.png");
    let weighted = CountryTimelineOptions {
        top: 1,
        smooth: 1,
        weighted: true,
        ..CountryTimelineOptions::default()
    };
    country_timeline(&conn, &weighted, &weighted_out)?;
    let sidecar = read_sidecar(&weighted_out);
    assert_eq!(sidecar.get("weighted"), "True");
    approx(&sidecar.rows[1][2], 200.0 / 3.0, 1e-9);
    approx(&sidecar.rows[1][4], 1.5, 1e-9);

    let f2f_out = dir.path().join("f2f.png");
    let f2f = CountryTimelineOptions {
        top: 1,
        smooth: 1,
        presence: Presence::ConfirmedF2f,
        ..CountryTimelineOptions::default()
    };
    country_timeline(&conn, &f2f, &f2f_out)?;
    let sidecar = read_sidecar(&f2f_out);
    assert_eq!(sidecar.get("presence"), "confirmed_f2f");
    approx(&sidecar.rows[1][2], 50.0, 1e-9);
    assert_eq!(sidecar.rows[1][4], "2");

    // min_attendees filters periods with empty share/total cells.
    let filtered_out = dir.path().join("filtered.png");
    let filtered = CountryTimelineOptions {
        top: 1,
        smooth: 1,
        min_attendees: 4.0,
        ..CountryTimelineOptions::default()
    };
    let output = country_timeline(&conn, &filtered, &filtered_out)?;
    assert_eq!(output.active, vec![true, false, false, false, true]);
    let sidecar = read_sidecar(&filtered_out);
    assert_eq!(sidecar.get("min_attendees"), "4");
    for index in [1, 2, 3] {
        assert_eq!(sidecar.rows[index][2], "");
        assert_eq!(sidecar.rows[index][3], "");
        assert_eq!(sidecar.rows[index][4], "");
        assert_eq!(sidecar.rows[index][5], "False");
    }
    approx(&sidecar.rows[0][2], 25.0, 1e-9);
    approx(&sidecar.rows[4][2], 25.0, 1e-9);

    // Year grain still fills empty years and preserves settings.
    let year_out = dir.path().join("year.png");
    let year = CountryTimelineOptions {
        top: 1,
        smooth: 1,
        grain: Grain::Year,
        ..CountryTimelineOptions::default()
    };
    render_country_timeline(&conn, &year, &year_out)?;
    let sidecar = read_sidecar(&year_out);
    assert_eq!(sidecar.get("grain"), "year");
    assert_eq!(
        sidecar
            .rows
            .iter()
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec!["2024", "2025"]
    );

    // No rows and no active periods produce the exact legacy errors.
    let empty = CountryTimelineOptions {
        period: Some(("1990-01-01".to_owned(), "1990-12-31".to_owned())),
        ..CountryTimelineOptions::default()
    };
    let error = country_timeline(&conn, &empty, dir.path().join("none.png")).unwrap_err();
    assert_eq!(error.to_string(), "no data for the requested selection");
    assert!(matches!(error, AttendanceRenderError::NoData));
    let too_high = CountryTimelineOptions {
        min_attendees: 100.0,
        ..CountryTimelineOptions::default()
    };
    let error = country_timeline(&conn, &too_high, dir.path().join("none2.png")).unwrap_err();
    assert_eq!(error.to_string(), "no periods above --min-attendees");
    assert!(matches!(
        error,
        AttendanceRenderError::NoPeriodsAboveMinAttendees
    ));
    Ok(())
}

// --- animated_pie ----------------------------------------------------------

#[test]
fn animated_pie_keys_others_unresolved_frames_delays_and_errors() -> TestResult {
    let (dir, conn) = new_db();
    seed_db(&conn);
    let options = AnimatedPieOptions {
        top: 1,
        fps: 2.0,
        ..AnimatedPieOptions::default()
    };
    let out = dir.path().join("nested/countries.gif");
    let output = animated_pie(&conn, &options, &out)?;
    let gif = fs::read(&out)?;
    let decoded = decode_gif(&gif)?;
    assert_eq!((decoded.width, decoded.height), (1200, 700));
    assert_eq!(decoded.repeat, gif::Repeat::Infinite);
    assert_eq!(decoded.frames.len(), 4);
    assert_eq!(
        output.periods,
        vec!["2024-Q1", "2024-Q2", "2024-Q4", "2025-Q1"]
    );
    assert_eq!(output.keys, vec!["Sweden", "others", "(unresolved)"]);
    assert_eq!(output.frame_delay_ms, 500);
    assert!(decoded
        .frames
        .iter()
        .all(|(delay, width, height)| *delay == 50 && *width == 1200 && *height == 700));

    let sidecar = read_sidecar(&out);
    assert_eq!(
        sidecar.keys(),
        vec![
            "chart_class",
            "kind",
            "description",
            "image_file",
            "grain",
            "top",
            "fps",
            "presence",
            "basis",
            "version",
            "weighted",
            "period",
            "dpi",
            "figsize"
        ]
    );
    assert_eq!(sidecar.get("chart_class"), "animated_pie");
    assert_eq!(sidecar.get("kind"), "animation_timeline");
    assert_eq!(
        sidecar.get("description"),
        chart_description("animated_pie").unwrap()
    );
    assert_eq!(sidecar.get("image_file"), "countries.gif");
    assert_eq!(sidecar.get("grain"), "quarter");
    assert_eq!(sidecar.get("top"), "1");
    assert_eq!(sidecar.get("fps"), "2");
    assert_eq!(sidecar.get("presence"), "confirmed_f2f");
    assert_eq!(sidecar.get("basis"), "owner");
    assert_eq!(sidecar.get("version"), "1");
    assert_eq!(sidecar.get("weighted"), "False");
    assert_eq!(sidecar.get("period"), "None");
    assert_eq!(sidecar.get("dpi"), "100");
    assert_eq!(sidecar.get("figsize"), "12x7");
    assert_eq!(
        sidecar.columns,
        vec!["period", "country", "value", "share_pct"]
    );
    assert_eq!(sidecar.rows.len(), 12);
    let expected_rows = [
        ("2024-Q1", "Sweden", "1", 25.0),
        ("2024-Q1", "others", "2", 50.0),
        ("2024-Q1", "(unresolved)", "1", 25.0),
        ("2024-Q2", "Sweden", "1", 50.0),
        ("2024-Q2", "others", "1", 50.0),
        ("2024-Q2", "(unresolved)", "0", 0.0),
        ("2024-Q4", "Sweden", "1", 100.0 / 3.0),
        ("2024-Q4", "others", "1", 100.0 / 3.0),
        ("2024-Q4", "(unresolved)", "1", 100.0 / 3.0),
        ("2025-Q1", "Sweden", "1", 25.0),
        ("2025-Q1", "others", "2", 50.0),
        ("2025-Q1", "(unresolved)", "1", 25.0),
    ];
    for (row, (period, country, value, share)) in sidecar.rows.iter().zip(expected_rows) {
        assert_eq!(row[0], period);
        assert_eq!(row[1], country);
        assert_eq!(row[2], value);
        approx(&row[3], share, 1e-9);
    }

    // Default options reflect legacy top=13/fps=1.5 and include all named
    // countries plus unresolved (no others fold).
    let default_out = dir.path().join("default.gif");
    let output = animated_pie(&conn, AnimatedPieOptions::default(), &default_out)?;
    let sidecar = read_sidecar(&default_out);
    assert_eq!(sidecar.get("top"), "13");
    assert_eq!(sidecar.get("fps"), "1.5");
    let mut keys = output.keys.clone();
    keys.sort();
    assert_eq!(keys, vec!["(unresolved)", "France", "Germany", "Sweden"]);
    assert_eq!(output.frame_delay_ms, 666);
    let decoded = decode_gif(&fs::read(&default_out)?)?;
    assert_eq!(decoded.frames[0].0, 67); // 666ms rounds up to 67 centiseconds

    // Determinism.
    let repeat_out = dir.path().join("repeat/countries.gif");
    let options_sidecar_text = read_sidecar(&out).text;
    render_animated_pie(&conn, &options, &repeat_out)?;
    assert_eq!(fs::read(&repeat_out)?, gif);
    assert_eq!(
        fs::read_to_string(repeat_out.with_extension("txt"))?,
        options_sidecar_text
    );

    let empty = AnimatedPieOptions {
        period: Some(("1990-01-01".to_owned(), "1990-12-31".to_owned())),
        ..AnimatedPieOptions::default()
    };
    let error = animated_pie(&conn, &empty, dir.path().join("none.gif")).unwrap_err();
    assert_eq!(error.to_string(), "no data for the requested selection");
    let bad_fps = AnimatedPieOptions {
        fps: 0.0,
        ..AnimatedPieOptions::default()
    };
    assert!(matches!(
        animated_pie(&conn, &bad_fps, dir.path().join("bad.gif")).unwrap_err(),
        AttendanceRenderError::InvalidOption { field: "fps", .. }
    ));
    Ok(())
}

// --- group_bridges_heatmap -------------------------------------------------

#[test]
fn group_bridges_heatmap_selection_matrix_sidecar_and_empty() -> TestResult {
    let (dir, conn) = new_db();
    seed_db(&conn);
    let out = dir.path().join("nested/group_bridges.png");
    let output = render_group_bridges_heatmap(&conn, &out)?;
    let png = fs::read(&out)?;
    let dims = decode_png_dims(&png)?;
    assert_eq!((dims.width, dims.height), (1500, 1200));
    assert_eq!(output.groups, vec!["CT4", "RAN2", "SA3"]);
    assert_eq!(output.matrix.len(), 3);
    assert_eq!(output.matrix[0][0], 0.0);
    assert_eq!(output.matrix[0][2], 3.0); // CT4-SA3
    assert_eq!(output.matrix[2][0], 3.0);
    assert_eq!(output.matrix[0][1], 2.0); // CT4-RAN2
    assert_eq!(output.matrix[1][2], 2.0); // RAN2-SA3
    assert_eq!(output.matrix[1][1], 0.0);
    assert_eq!(output.rows.len(), 3);

    let sidecar = read_sidecar(&out);
    assert_eq!(
        sidecar.keys(),
        vec![
            "chart_class",
            "kind",
            "description",
            "image_file",
            "max_groups",
            "groups",
            "dpi",
            "figsize"
        ]
    );
    assert_eq!(sidecar.get("chart_class"), "group_bridges_heatmap");
    assert_eq!(sidecar.get("kind"), "static_chart");
    assert_eq!(
        sidecar.get("description"),
        chart_description("group_bridges_heatmap").unwrap()
    );
    assert_eq!(sidecar.get("image_file"), "group_bridges.png");
    assert_eq!(sidecar.get("max_groups"), "18");
    assert_eq!(sidecar.get("groups"), "CT4; RAN2; SA3");
    assert_eq!(sidecar.get("dpi"), "150");
    assert_eq!(sidecar.get("figsize"), "10x8");
    assert_eq!(
        sidecar.columns,
        vec!["group_a", "group_b", "people", "people_a", "people_b"]
    );
    assert_eq!(
        sidecar.rows,
        vec![
            vec!["CT4", "SA3", "3", "4", "5"],
            vec!["CT4", "RAN2", "2", "4", "3"],
            vec!["RAN2", "SA3", "2", "3", "5"],
        ]
    );

    // max_groups=2 picks CT4 and SA3 (tied totals, insertion order), sorted.
    let top_out = dir.path().join("top2.png");
    let output = group_bridges_heatmap(&conn, &top_out, 2)?;
    assert_eq!(output.groups, vec!["CT4", "SA3"]);
    assert_eq!(output.rows.len(), 1);
    let sidecar = read_sidecar(&top_out);
    assert_eq!(sidecar.get("max_groups"), "2");
    assert_eq!(sidecar.get("groups"), "CT4; SA3");
    assert_eq!(sidecar.rows, vec![vec!["CT4", "SA3", "3", "4", "5"]]);

    // Legacy alphabetical axis/header case.
    let bridges = vec![
        glue_stats::analytics::GroupBridgeRow {
            group_a: "SA2".to_owned(),
            group_b: "SA3".to_owned(),
            people: 50,
            people_a: 60,
            people_b: 55,
        },
        glue_stats::analytics::GroupBridgeRow {
            group_a: "RAN1".to_owned(),
            group_b: "SA2".to_owned(),
            people: 40,
            people_a: 45,
            people_b: 60,
        },
        glue_stats::analytics::GroupBridgeRow {
            group_a: "RAN1".to_owned(),
            group_b: "RAN2".to_owned(),
            people: 10,
            people_a: 45,
            people_b: 20,
        },
        glue_stats::analytics::GroupBridgeRow {
            group_a: "CT4".to_owned(),
            group_b: "SA3".to_owned(),
            people: 5,
            people_a: 8,
            people_b: 55,
        },
    ];
    let prepared = prepare_group_bridges_heatmap(&bridges, 18);
    assert_eq!(prepared.groups, vec!["CT4", "RAN1", "RAN2", "SA2", "SA3"]);
    let legacy_out = dir.path().join("legacy.png");
    let output = group_bridges_heatmap_from_bridges(&bridges, &legacy_out, 18)?;
    assert_eq!(output.rows.len(), 4);
    let sidecar = read_sidecar(&legacy_out);
    assert_eq!(sidecar.get("groups"), "CT4; RAN1; RAN2; SA2; SA3");
    // The joined string appears exactly once in its header line.
    assert_eq!(
        sidecar
            .text
            .lines()
            .filter(|line| line.starts_with("# groups: "))
            .count(),
        1
    );
    assert_eq!(sidecar.get("groups").matches(';').count(), 4);

    // Empty bridges error.
    let empty_out = dir.path().join("empty.png");
    assert!(group_bridges_heatmap_from_bridges(&[], &empty_out, 18).is_err());
    assert!(!empty_out.exists());
    Ok(())
}

// --- org_lift_heatmap ------------------------------------------------------

#[test]
fn org_lift_heatmap_upper_triangle_sidecar_and_query_source() -> TestResult {
    let (dir, conn) = new_db();
    seed_db(&conn);

    let lift = OrgLift {
        top_orgs: vec![1, 2],
        labels: vec!["OrgA".to_owned(), "OrgB".to_owned()],
        matrix: BTreeMap::from([((1, 2), 1.7), ((2, 1), 1.7)]),
        rows: Vec::new(),
    };
    let out = dir.path().join("nested/org_lift.png");
    let output = org_lift_heatmap(&lift, &out)?;
    let png = fs::read(&out)?;
    let dims = decode_png_dims(&png)?;
    assert_eq!((dims.width, dims.height), (1650, 1350));
    assert_eq!(output.labels, vec!["OrgA", "OrgB"]);
    assert_eq!(output.matrix, vec![vec![1.0, 1.7], vec![1.7, 1.0]]);
    assert_eq!(output.rows.len(), 1);

    let sidecar = read_sidecar(&out);
    assert_eq!(
        sidecar.keys(),
        vec![
            "chart_class",
            "kind",
            "description",
            "image_file",
            "n_orgs",
            "dpi",
            "figsize"
        ]
    );
    assert_eq!(sidecar.get("chart_class"), "org_lift_heatmap");
    assert_eq!(sidecar.get("kind"), "static_chart");
    assert_eq!(
        sidecar.get("description"),
        chart_description("org_lift_heatmap").unwrap()
    );
    assert_eq!(sidecar.get("image_file"), "org_lift.png");
    assert_eq!(sidecar.get("n_orgs"), "2");
    assert_eq!(sidecar.get("dpi"), "150");
    assert_eq!(sidecar.get("figsize"), "11x9");
    assert_eq!(sidecar.columns, vec!["org_a", "org_b", "lift"]);
    assert_eq!(sidecar.rows, vec![vec!["OrgA", "OrgB", "1.7"]]);

    // Query-derived lift report: upper triangle in top_orgs order, raw values.
    let queried = org_lift(&conn, 4, 1)?;
    assert_eq!(queried.labels, vec!["Alpha", "Beta", "Gamma", "Delta"]);
    let queried_out = dir.path().join("queried.png");
    let output = render_org_lift_heatmap(&queried, &queried_out)?;
    let sidecar = read_sidecar(&queried_out);
    assert_eq!(sidecar.get("n_orgs"), "4");
    assert_eq!(
        sidecar.rows,
        vec![
            vec!["Alpha", "Beta", "1"],
            vec!["Alpha", "Gamma", "1"],
            vec!["Alpha", "Delta", "1"],
            vec!["Beta", "Gamma", "1.3333333333333333"],
            vec!["Beta", "Delta", "0.8888888888888888"],
            vec!["Gamma", "Delta", "0.8888888888888888"],
        ]
    );
    assert_eq!(output.matrix[0][0], 1.0);
    assert_eq!(output.matrix[0][1], 1.0);
    assert_eq!(output.matrix[1][2], 4.0 / 3.0);

    // Passing a connection uses legacy defaults (top_n=30, min_co=10).
    let conn_out = dir.path().join("conn.png");
    let output = render_org_lift_heatmap(&conn, &conn_out)?;
    assert_eq!(output.labels.len(), 4);
    let sidecar = read_sidecar(&conn_out);
    assert_eq!(sidecar.get("n_orgs"), "4");
    assert_eq!(sidecar.rows.len(), 6);
    assert!(sidecar.rows.iter().all(|row| row[2] == "0"));

    // Full labels stay in the sidecar; only display labels truncate to 26.
    let long_label = "A Very Long Organisation Name Over Twenty Six Chars".to_owned();
    let long_lift = OrgLift {
        top_orgs: vec![10, 20],
        labels: vec![long_label.clone(), "Second Org".to_owned()],
        matrix: BTreeMap::from([((10, 20), 2.5), ((20, 10), 2.5)]),
        rows: Vec::new(),
    };
    let prepared = prepare_org_lift_heatmap(&long_lift);
    assert_eq!(prepared.short_labels[0].chars().count(), 26);
    assert_eq!(prepared.short_labels[1], "Second Org");
    assert_eq!(prepared.labels[0], long_label);
    let long_out = dir.path().join("long.png");
    org_lift_heatmap(&long_lift, &long_out)?;
    let sidecar = read_sidecar(&long_out);
    assert_eq!(
        sidecar.rows,
        vec![vec![long_label, "Second Org".to_owned(), "2.5".to_owned()]]
    );

    // 17 organisations disables annotations and still writes all 136 pairs.
    let ids: Vec<i64> = (1..=17).collect();
    let labels: Vec<String> = (1..=17).map(|id| format!("Org{id:02}")).collect();
    let big_lift = OrgLift {
        top_orgs: ids.clone(),
        labels: labels.clone(),
        matrix: BTreeMap::new(),
        rows: Vec::new(),
    };
    let big_out = dir.path().join("big.png");
    let output = org_lift_heatmap(&big_lift, &big_out)?;
    assert_eq!(output.labels.len(), 17);
    let sidecar = read_sidecar(&big_out);
    assert_eq!(sidecar.get("n_orgs"), "17");
    assert_eq!(sidecar.rows.len(), 17 * 16 / 2);
    assert_eq!(sidecar.rows[0], vec!["Org01", "Org02", "0"]);

    // Empty lift report errors before writing files.
    let empty = OrgLift {
        top_orgs: Vec::new(),
        labels: Vec::new(),
        matrix: BTreeMap::new(),
        rows: Vec::new(),
    };
    let empty_out = dir.path().join("empty.png");
    assert!(org_lift_heatmap(&empty, &empty_out).is_err());
    assert!(!empty_out.exists());
    Ok(())
}
