use std::error::Error;
use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

use glue_core::sidecar::{Sidecar, SidecarError};
use glue_stats::render::animation::AnimationOptions;
use glue_stats::render::chart::{Dimensions, STATIC_DPI};
use glue_stats::{
    chart_sidecar_path, load_bundled_font, render_bar_gif, render_static_bar_png, AnimationFrame,
    ChartSidecar, ChartSpec, RenderError, RgbColor, ANIMATION_TIMELINE_KIND, BUNDLED_FONT_BOLD,
    BUNDLED_FONT_REGULAR, DEFAULT_DPI, DEFAULT_FIGSIZE_IN, FONT_FAMILY, STATIC_CHART_KIND,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn sample_spec() -> ChartSpec {
    ChartSpec::new(
        "Contributions per Meeting",
        vec![
            ("SA3#120".to_owned(), 34.0),
            ("SA3#121".to_owned(), 28.0),
            ("SA3#122".to_owned(), 12.0),
            ("SA3#123".to_owned(), 0.0),
            ("SA3#124".to_owned(), -5.0),
        ],
    )
    .with_y_label("Contributions")
    .with_x_label("Meeting")
}

fn sample_frames() -> Vec<AnimationFrame> {
    vec![
        AnimationFrame::new(
            "SA3#120",
            vec![
                ("Alpha".to_owned(), 4.0),
                ("Beta".to_owned(), 2.0),
                ("Other".to_owned(), 1.0),
            ],
        ),
        AnimationFrame::new(
            "SA3#121",
            vec![("Alpha".to_owned(), 7.0), ("Gamma".to_owned(), 3.0)],
        )
        .with_duration_ms(200),
        AnimationFrame::new("SA3#122", vec![("Beta".to_owned(), 5.0)]),
    ]
}

struct DecodedPng {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

fn decode_png(bytes: &[u8]) -> Result<DecodedPng, Box<dyn Error>> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
    let mut buffer = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer)?;
    if frame.color_type != png::ColorType::Rgb || frame.bit_depth != png::BitDepth::Eight {
        return Err("expected 8-bit RGB PNG".into());
    }
    buffer.truncate(frame.buffer_size());
    Ok(DecodedPng {
        width,
        height,
        rgb: buffer,
    })
}

fn dark_pixels_in_rows(png: &DecodedPng, y_start: usize, y_end: usize) -> usize {
    let width = png.width as usize;
    let mut count = 0;
    for y in y_start..y_end.min(png.height as usize) {
        for x in 0..width {
            let offset = (y * width + x) * 3;
            let r = png.rgb[offset];
            let g = png.rgb[offset + 1];
            let b = png.rgb[offset + 2];
            if r < 120 && g < 120 && b < 120 {
                count += 1;
            }
        }
    }
    count
}

struct DecodedGifFrame {
    delay: u16,
    width: u16,
    height: u16,
    rgba: Vec<u8>,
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
            rgba: frame.buffer.to_vec(),
        });
    }
    Ok(DecodedGif {
        width,
        height,
        repeat,
        frames,
    })
}

#[test]
fn bundled_font_loads_and_renders_visible_text() -> TestResult {
    assert!(!BUNDLED_FONT_REGULAR.is_empty());
    assert!(!BUNDLED_FONT_BOLD.is_empty());
    assert_eq!(&BUNDLED_FONT_REGULAR[..4], &[0, 1, 0, 0]);
    assert_eq!(&BUNDLED_FONT_BOLD[..4], &[0, 1, 0, 0]);
    assert_eq!(FONT_FAMILY, "Glue DejaVu Sans");

    load_bundled_font()?;
    load_bundled_font()?;

    let spec = sample_spec();
    let png = render_static_bar_png(&spec, 720, 420)?;
    let decoded = decode_png(&png)?;
    assert_eq!((decoded.width, decoded.height), (720, 420));

    // Non-uniform image: white background, coloured bars and dark text.
    let white_pixels = decoded
        .rgb
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|pixel| **pixel == [255, 255, 255])
        .count();
    assert!(white_pixels > decoded.rgb.len() / 30);
    let mut distinct: Vec<[u8; 3]> = decoded.rgb.as_chunks::<3>().0.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    assert!(distinct.len() > 20, "expected antialiased text colours");
    assert!(
        distinct
            .iter()
            .any(|color| color[0] < 60 && color[1] < 60 && color[2] < 60),
        "expected dark font pixels"
    );

    // The caption is drawn in the top band; the rotated category labels near
    // the bottom are dark text as well.
    assert!(dark_pixels_in_rows(&decoded, 0, 60) > 50);
    assert!(dark_pixels_in_rows(&decoded, 330, 420) > 50);
    Ok(())
}

#[test]
fn dimensions_convert_figsize_and_dpi() -> TestResult {
    let default = Dimensions::from_figsize(DEFAULT_FIGSIZE_IN, DEFAULT_DPI)?;
    assert_eq!(default, Dimensions::new(1440, 840));
    let static_dims = Dimensions::from_figsize(DEFAULT_FIGSIZE_IN, STATIC_DPI)?;
    assert_eq!(static_dims, Dimensions::new(3600, 2100));
    assert_eq!(Dimensions::legacy_default(), Dimensions::new(1440, 840));
    assert_eq!(Dimensions::static_default(), Dimensions::new(3600, 2100));

    assert!(matches!(
        Dimensions::from_figsize((0.0, 7.0), 120),
        Err(RenderError::InvalidFigsize { .. })
    ));
    assert!(matches!(
        Dimensions::from_figsize((f64::NAN, 7.0), 120),
        Err(RenderError::InvalidFigsize { .. })
    ));
    assert!(matches!(
        Dimensions::new(0, 100).validate(),
        Err(RenderError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        Dimensions::new(10_000, 10).validate(),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
    Ok(())
}

#[test]
fn static_png_is_valid_deterministic_and_handles_edges() -> TestResult {
    let spec = sample_spec();
    let png_a = render_static_bar_png(&spec, 640, 360)?;
    let png_b = render_static_bar_png(&spec, 640, 360)?;
    assert_eq!(png_a, png_b, "static PNG must be byte-deterministic");
    assert_eq!(&png_a[..8], b"\x89PNG\r\n\x1a\n");
    let decoded = decode_png(&png_a)?;
    assert_eq!((decoded.width, decoded.height), (640, 360));
    assert!(png_a.len() > 500);

    let different = ChartSpec::new(
        "Contributions per Meeting",
        vec![("SA3#120".to_owned(), 35.0), ("SA3#121".to_owned(), 28.0)],
    )
    .with_y_label("Contributions");
    let png_c = render_static_bar_png(&different, 640, 360)?;
    assert_ne!(png_a, png_c);

    // Single category and all-zero data are valid charts.
    let single = ChartSpec::new("Single", vec![("only".to_owned(), 0.0)]);
    let single_png = render_static_bar_png(&single, 320, 240)?;
    let single_decoded = decode_png(&single_png)?;
    assert_eq!((single_decoded.width, single_decoded.height), (320, 240));
    assert_eq!(render_static_bar_png(&single, 320, 240)?, single_png);

    // Negative-only data keeps a visible baseline and deterministic bytes.
    let negative = ChartSpec::new("Negative", vec![("a".to_owned(), -4.0)]);
    let negative_png = render_static_bar_png(&negative, 320, 240)?;
    let decoded = decode_png(&negative_png)?;
    assert_eq!((decoded.width, decoded.height), (320, 240));
    assert_eq!(render_static_bar_png(&negative, 320, 240)?, negative_png);
    Ok(())
}

#[test]
fn static_png_custom_colours_and_dpi_canvas() -> TestResult {
    let spec = sample_spec().with_colors(vec![
        RgbColor::new(200, 20, 40),
        RgbColor::new(20, 120, 200),
    ]);
    let dimensions = Dimensions::from_figsize(DEFAULT_FIGSIZE_IN, DEFAULT_DPI)?;
    let png = render_static_bar_png(&spec, dimensions.width_px, dimensions.height_px)?;
    let decoded = decode_png(&png)?;
    assert_eq!((decoded.width, decoded.height), (1440, 840));
    let has_red = decoded.rgb.as_chunks::<3>().0.contains(&[200, 20, 40]);
    let has_blue = decoded.rgb.as_chunks::<3>().0.contains(&[20, 120, 200]);
    assert!(has_red && has_blue);
    Ok(())
}

#[test]
fn static_png_rejects_invalid_input_with_typed_errors() {
    let empty = ChartSpec::new("Empty", Vec::new());
    assert!(matches!(
        render_static_bar_png(&empty, 320, 200),
        Err(RenderError::EmptyData)
    ));

    let nan = ChartSpec::new("NaN", vec![("a".to_owned(), f64::NAN)]);
    assert!(matches!(
        render_static_bar_png(&nan, 320, 200),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let infinite = ChartSpec::new("Inf", vec![("a".to_owned(), f64::INFINITY)]);
    assert!(matches!(
        render_static_bar_png(&infinite, 320, 200),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let huge = ChartSpec::new("Huge", vec![("a".to_owned(), 1e300)]);
    assert!(matches!(
        render_static_bar_png(&huge, 320, 200),
        Err(RenderError::ValueOutOfRange { .. })
    ));
    let bad_label = ChartSpec::new("Bad", vec![("line\nbreak".to_owned(), 1.0)]);
    assert!(matches!(
        render_static_bar_png(&bad_label, 320, 200),
        Err(RenderError::InvalidLabel { .. })
    ));
    let spec = sample_spec();
    assert!(matches!(
        render_static_bar_png(&spec, 0, 200),
        Err(RenderError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        render_static_bar_png(&spec, 9000, 200),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
    let too_many: Vec<(String, f64)> = (0..600).map(|i| (i.to_string(), 1.0)).collect();
    let crowded = ChartSpec::new("Crowded", too_many);
    assert!(matches!(
        render_static_bar_png(&crowded, 320, 200),
        Err(RenderError::TooManyCategories { .. })
    ));
}

#[test]
fn gif_has_frame_metadata_determinism_and_delays() -> TestResult {
    let frames = sample_frames();
    let options = AnimationOptions::new("Timeline", Dimensions::new(480, 280))
        .with_y_label("Contributions")
        .with_frame_duration_ms(500)
        .with_hold_first_ms(250)
        .with_hold_last_ms(1000)
        .with_loop(true);

    let gif_a = render_bar_gif(&frames, &options)?;
    let gif_b = render_bar_gif(&frames, &options)?;
    assert_eq!(gif_a, gif_b, "GIF must be byte-deterministic");
    assert_eq!(&gif_a[..6], b"GIF89a");

    let decoded = decode_gif(&gif_a)?;
    assert_eq!((decoded.width, decoded.height), (480, 280));
    assert_eq!(decoded.repeat, gif::Repeat::Infinite);
    assert_eq!(decoded.frames.len(), frames.len());
    // frame 0: 500 + 250 = 750ms -> 75cs
    // frame 1: override 200ms -> 20cs
    // frame 2: 500 + 1000 = 1500ms -> 150cs
    let delays: Vec<u16> = decoded.frames.iter().map(|frame| frame.delay).collect();
    assert_eq!(delays, vec![75, 20, 150]);
    for frame in &decoded.frames {
        assert_eq!((frame.width, frame.height), (480, 280));
        assert_eq!(frame.rgba.len(), 480 * 280 * 4);
    }
    assert_ne!(decoded.frames[0].rgba, decoded.frames[1].rgba);
    assert_ne!(decoded.frames[1].rgba, decoded.frames[2].rgba);

    // Changing loop/time settings changes bytes and loop metadata.
    let no_loop = options.clone().with_loop(false);
    let gif_once = render_bar_gif(&frames, &no_loop)?;
    assert_ne!(gif_a, gif_once);
    assert!(
        !gif_once
            .windows(b"NETSCAPE2.0".len())
            .any(|window| window == b"NETSCAPE2.0"),
        "non-looping GIF must not contain a loop extension"
    );
    let decoded_once = decode_gif(&gif_once)?;
    assert_eq!(decoded_once.repeat, gif::Repeat::Finite(0));

    // Different data changes bytes.
    let mut changed = frames.clone();
    changed[0].values[0].1 = 9.0;
    assert_ne!(gif_a, render_bar_gif(&changed, &options)?);
    Ok(())
}

#[test]
fn gif_single_frame_and_holds() -> TestResult {
    let frames = vec![AnimationFrame::new(
        "Only",
        vec![("Alpha".to_owned(), 3.0), ("Beta".to_owned(), 1.0)],
    )];
    let options = AnimationOptions::new("Single frame", Dimensions::new(320, 200))
        .with_frame_duration_ms(300)
        .with_hold_first_ms(100)
        .with_hold_last_ms(200)
        .with_loop(false);
    let gif = render_bar_gif(&frames, &options)?;
    assert_eq!(&gif[..6], b"GIF89a");
    let decoded = decode_gif(&gif)?;
    assert_eq!(decoded.frames.len(), 1);
    assert_eq!((decoded.width, decoded.height), (320, 200));
    // Single frame receives both first and last holds: 300 + 100 + 200 = 600ms.
    assert_eq!(decoded.frames[0].delay, 60);
    assert_eq!(decoded.repeat, gif::Repeat::Finite(0));
    assert_eq!(render_bar_gif(&frames, &options)?, gif);
    Ok(())
}

#[test]
fn gif_rejects_invalid_input_with_typed_errors() {
    let options = AnimationOptions::new("Timeline", Dimensions::new(320, 200));
    assert!(matches!(
        render_bar_gif(&[], &options),
        Err(RenderError::EmptyAnimation)
    ));
    let empty_frame = vec![AnimationFrame::new("M1", Vec::new())];
    assert!(matches!(
        render_bar_gif(&empty_frame, &options),
        Err(RenderError::EmptyFrame { .. })
    ));
    let non_finite = vec![AnimationFrame::new("M1", vec![("A".to_owned(), f64::NAN)])];
    assert!(matches!(
        render_bar_gif(&non_finite, &options),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let duplicate = vec![AnimationFrame::new(
        "M1",
        vec![("A".to_owned(), 1.0), ("A".to_owned(), 2.0)],
    )];
    assert!(matches!(
        render_bar_gif(&duplicate, &options),
        Err(RenderError::DuplicateCategory { .. })
    ));
    let frames = sample_frames();
    let zero_duration = options.clone().with_frame_duration_ms(0);
    assert!(matches!(
        render_bar_gif(&frames, &zero_duration),
        Err(RenderError::InvalidTiming { .. })
    ));
    let huge_hold = options.clone().with_hold_last_ms(1_000_000);
    assert!(matches!(
        render_bar_gif(&frames, &huge_hold),
        Err(RenderError::InvalidTiming { .. })
    ));
    let mut too_many = Vec::new();
    for index in 0..=600 {
        too_many.push(AnimationFrame::new(
            format!("M{index}"),
            vec![("A".to_owned(), 1.0)],
        ));
    }
    assert!(matches!(
        render_bar_gif(&too_many, &options),
        Err(RenderError::TooManyFrames { .. })
    ));
    let zero_dims = AnimationOptions::new("Timeline", Dimensions::new(0, 200));
    assert!(matches!(
        render_bar_gif(&frames, &zero_dims),
        Err(RenderError::InvalidDimensions { .. })
    ));
}

#[test]
fn sidecar_static_bar_is_exact_and_roundtrips() -> TestResult {
    let spec = ChartSpec::new(
        "Contributions with cooperations",
        vec![
            ("Partner, \"Alpha\"".to_owned(), 3.0),
            ("Beta".to_owned(), 0.0),
        ],
    );
    let sidecar = ChartSidecar::static_bar(
        &spec,
        "coop",
        "Coop contributions for spike test",
        ["Contributor", "Contributions"],
        [("dpi", "120"), ("figsize", "12x7")],
    )?;
    assert_eq!(sidecar.kind, STATIC_CHART_KIND);
    let text = sidecar.render_text(Path::new("out/contributions_coop.png"))?;
    let expected = concat!(
        "# chart_class: coop\n",
        "# kind: static_chart\n",
        "# description: Coop contributions for spike test\n",
        "# image_file: contributions_coop.png\n",
        "# chart_type: bar\n",
        "# title: Contributions with cooperations\n",
        "# dpi: 120\n",
        "# figsize: 12x7\n",
        "# ---\n",
        "Contributor,Contributions\n",
        "\"Partner, \"\"Alpha\"\"\",3\n",
        "Beta,0\n",
    );
    assert_eq!(text, expected);
    assert!(!text.to_ascii_lowercase().contains("timestamp"));
    assert!(!text.to_ascii_lowercase().contains("date:"));

    let parsed = Sidecar::parse(&text)?;
    assert_eq!(
        parsed.metadata()[0],
        ("chart_class".to_owned(), "coop".to_owned())
    );
    assert_eq!(parsed.metadata()[1].0, "kind");
    assert_eq!(parsed.metadata()[2].0, "description");
    assert_eq!(
        parsed.metadata()[3],
        ("image_file".to_owned(), "contributions_coop.png".to_owned())
    );
    assert_eq!(
        parsed.metadata()[4],
        ("chart_type".to_owned(), "bar".to_owned())
    );
    assert_eq!(parsed.metadata()[5].0, "title");
    assert_eq!(parsed.metadata()[6], ("dpi".to_owned(), "120".to_owned()));
    assert_eq!(
        parsed.metadata()[7],
        ("figsize".to_owned(), "12x7".to_owned())
    );
    assert_eq!(parsed.rows()[0], vec!["Contributor", "Contributions"]);
    assert_eq!(parsed.rows()[1], vec!["Partner, \"Alpha\"", "3"]);
    assert_eq!(parsed.rows()[2], vec!["Beta", "0"]);
    assert_eq!(parsed.to_string(), text);
    assert_eq!(
        sidecar.render_text(Path::new("out/contributions_coop.png"))?,
        text
    );
    assert_eq!(
        chart_sidecar_path("out/contributions_coop.png"),
        Path::new("out/contributions_coop.txt").to_path_buf()
    );
    assert_eq!(
        chart_sidecar_path("out/spec_timeline.gif"),
        Path::new("out/spec_timeline.txt").to_path_buf()
    );
    Ok(())
}

#[test]
fn sidecar_animation_rows_are_exact_and_zero_filled() -> TestResult {
    let frames = sample_frames();
    let options = AnimationOptions::new("Timeline", Dimensions::new(480, 280))
        .with_frame_duration_ms(500)
        .with_hold_first_ms(250)
        .with_hold_last_ms(1000)
        .with_loop(true);
    let sidecar = ChartSidecar::animation_bar(
        &frames,
        &options,
        "spec_timeline",
        "Animated contributions per specification",
        [("variant", "clean"), ("source", "BSI")],
    )?;
    assert_eq!(sidecar.kind, ANIMATION_TIMELINE_KIND);
    let text = sidecar.render_text(Path::new("out/spec_timeline.gif"))?;
    let expected = concat!(
        "# chart_class: spec_timeline\n",
        "# kind: animation_timeline\n",
        "# description: Animated contributions per specification\n",
        "# image_file: spec_timeline.gif\n",
        "# chart_type: bar\n",
        "# title: Timeline\n",
        "# variant: clean\n",
        "# source: BSI\n",
        "# frame_duration_s: 0.5\n",
        "# hold_first_s: 0.25\n",
        "# hold_last_s: 1\n",
        "# loop: true\n",
        "# frames_count: 3\n",
        "# meetings_count: 3\n",
        "# meetings_first: SA3#120\n",
        "# meetings_last: SA3#122\n",
        "# meetings: SA3#120; SA3#121; SA3#122\n",
        "# series_name: value\n",
        "# data_format: long (frame, meeting, series, category, value); zero-filled for categories absent from a frame\n",
        "# ---\n",
        "frame,meeting,series,category,value\n",
        "1,SA3#120,value,Alpha,4\n",
        "1,SA3#120,value,Beta,2\n",
        "1,SA3#120,value,Other,1\n",
        "1,SA3#120,value,Gamma,0\n",
        "2,SA3#121,value,Alpha,7\n",
        "2,SA3#121,value,Beta,0\n",
        "2,SA3#121,value,Other,0\n",
        "2,SA3#121,value,Gamma,3\n",
        "3,SA3#122,value,Alpha,0\n",
        "3,SA3#122,value,Beta,5\n",
        "3,SA3#122,value,Other,0\n",
        "3,SA3#122,value,Gamma,0\n",
    );
    assert_eq!(text, expected);
    let parsed = Sidecar::parse(&text)?;
    assert_eq!(parsed.get("chart_class"), Some("spec_timeline"));
    assert_eq!(parsed.get("frames_count"), Some("3"));
    assert_eq!(parsed.rows().len(), 1 + 3 * 4);
    assert_eq!(parsed.rows()[2], vec!["1", "SA3#120", "value", "Beta", "2"]);
    assert_eq!(parsed.to_string(), text);
    Ok(())
}

#[test]
fn sidecar_writes_image_and_same_stem_txt() -> TestResult {
    let spec = sample_spec();
    let png = render_static_bar_png(&spec, 480, 280)?;
    let sidecar = ChartSidecar::static_bar(
        &spec,
        "meetings",
        "Contributions per SA3 meeting",
        ["Meeting", "Contributions"],
        [("dpi", "120")],
    )?;
    let directory = tempdir()?;
    let image_path = directory
        .path()
        .join("nested/contributions_per_meeting.png");
    let txt_path = sidecar.write_image_and_sidecar(&image_path, &png)?;
    assert_eq!(
        txt_path,
        directory
            .path()
            .join("nested/contributions_per_meeting.txt")
    );
    assert_eq!(std::fs::read(&image_path)?, png);
    let text = std::fs::read_to_string(&txt_path)?;
    assert_eq!(text, sidecar.render_text(&image_path)?);
    let parsed = Sidecar::parse(&text)?;
    assert_eq!(
        parsed.get("image_file"),
        Some("contributions_per_meeting.png")
    );
    assert_eq!(parsed.rows()[0], vec!["Meeting", "Contributions"]);
    assert_eq!(parsed.rows()[1], vec!["SA3#120", "34"]);
    Ok(())
}

#[test]
fn sidecar_rejects_bad_metadata_and_rows() -> TestResult {
    let spec = sample_spec();
    let mut sidecar = ChartSidecar::static_bar(
        &spec,
        "meetings",
        "Description",
        ["Meeting", "Contributions"],
        Vec::<(&str, &str)>::new(),
    )?;
    assert!(matches!(
        sidecar.push_setting("title", "duplicate"),
        Err(RenderError::DuplicateSetting(_))
    ));
    assert!(matches!(
        sidecar.push_setting("line\nbreak", "x"),
        Err(RenderError::Sidecar(SidecarError::InvalidKey(_)))
    ));
    assert!(matches!(
        sidecar.push_setting("ok", "line\nbreak"),
        Err(RenderError::Sidecar(SidecarError::InvalidValue { .. }))
    ));
    assert!(matches!(
        sidecar.push_row(["only-one"]),
        Err(RenderError::RowWidthMismatch { .. })
    ));
    assert!(matches!(
        sidecar.to_sidecar(Path::new("/")),
        Err(RenderError::MissingImageFileName(_))
    ));
    let bad_description = ChartSidecar::new("x", "static_chart", "line\nbreak");
    assert!(matches!(
        bad_description.to_sidecar(Path::new("x.png")),
        Err(RenderError::Sidecar(SidecarError::InvalidValue { .. }))
    ));
    let mut custom = ChartSidecar::new("custom", "static_chart", "ok");
    assert!(matches!(
        custom.set_columns(Vec::<String>::new()),
        Err(RenderError::RowWidthMismatch { .. })
    ));
    Ok(())
}

#[test]
fn default_12x7_chart_renders_quickly_and_deterministically() -> TestResult {
    let spec = sample_spec();
    let dimensions = Dimensions::from_figsize(DEFAULT_FIGSIZE_IN, DEFAULT_DPI)?;
    let started = Instant::now();
    let png = render_static_bar_png(&spec, dimensions.width_px, dimensions.height_px)?;
    let elapsed = started.elapsed();
    let decoded = decode_png(&png)?;
    eprintln!(
        "s2-12 perf: 12x7@120dpi -> {}x{} png {} bytes in {:.2} ms",
        decoded.width,
        decoded.height,
        png.len(),
        elapsed.as_secs_f64() * 1000.0
    );
    assert_eq!((decoded.width, decoded.height), (1440, 840));
    assert!(!png.is_empty());
    assert_eq!(
        png,
        render_static_bar_png(&spec, dimensions.width_px, dimensions.height_px)?
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "static chart render took {elapsed:?}, expected under 15s even in debug builds"
    );
    Ok(())
}
