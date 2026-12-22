use std::error::Error;
use std::io::Cursor;

use glue_stats::render::{
    compose_horizontal, compose_vertical, encode_rgb_gif, render_heatmap_png, render_heatmap_rgb,
    render_horizontal_bar_png, render_horizontal_bar_rgb, render_line_chart_png,
    render_line_chart_rgb, render_pie_png, render_pie_rgb, render_scatter_png, render_scatter_rgb,
    render_stacked_bar_png, ChartOptions, DivergingPalette, GifFrame, HeatmapColorMap, HeatmapSpec,
    HorizontalBarSpec, LegendPosition, LineChartSpec, LineSeries, MarkerShape, PieSlice, PieSpec,
    RenderError, RgbColor, RgbImage, ScatterLegendEntry, ScatterMarker, ScatterPoint,
    ScatterReferenceLine, ScatterSpec, SequentialPalette, StackedBarRow, StackedBarSeries,
    StackedBarSpec, HEATMAP_MISSING_COLOR, MAX_ANIMATION_FRAMES,
};

type TestResult = Result<(), Box<dyn Error>>;

const WHITE: RgbColor = RgbColor::new(255, 255, 255);
const RED: RgbColor = RgbColor::new(220, 30, 30);
const GREEN: RgbColor = RgbColor::new(30, 160, 60);
const BLUE: RgbColor = RgbColor::new(40, 80, 200);
const ORANGE: RgbColor = RgbColor::new(255, 127, 14);

struct DecodedPng {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

fn decode_png(bytes: &[u8]) -> Result<DecodedPng, Box<dyn Error>> {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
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

#[derive(Debug, Clone)]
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
    assert_eq!(&bytes[..6], b"GIF89a");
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

fn count_color_near(rgb: &[u8], target: RgbColor, tolerance: u8) -> usize {
    rgb.as_chunks::<3>()
        .0
        .iter()
        .filter(|pixel| {
            pixel[0].abs_diff(target.r) <= tolerance
                && pixel[1].abs_diff(target.g) <= tolerance
                && pixel[2].abs_diff(target.b) <= tolerance
        })
        .count()
}

fn png_has_color(png: &DecodedPng, target: RgbColor, tolerance: u8) -> bool {
    count_color_near(&png.rgb, target, tolerance) > 0
}

fn assert_png_basic(bytes: &[u8], dims: (u32, u32)) -> Result<DecodedPng, Box<dyn Error>> {
    assert!(bytes.len() > 500, "PNG should contain rendered content");
    let decoded = decode_png(bytes)?;
    assert_eq!((decoded.width, decoded.height), dims);
    assert_eq!(decoded.rgb.len(), (dims.0 * dims.1 * 3) as usize);
    let first = &decoded.rgb[..3];
    assert!(
        decoded
            .rgb
            .as_chunks::<3>()
            .0
            .iter()
            .any(|pixel| pixel != first),
        "image should be non-uniform"
    );
    assert!(
        count_color_near(&decoded.rgb, WHITE, 0) < decoded.rgb.len() / 3,
        "image should contain non-white content"
    );
    Ok(decoded)
}

fn sample_line_spec() -> LineChartSpec {
    LineChartSpec::new(
        ChartOptions::new("Top countries")
            .with_subtitle("quarterly share")
            .with_x_label("Quarter")
            .with_y_label("Share (%)")
            .with_figsize((8.0, 4.0), 100),
        vec![
            "2024-Q1".to_owned(),
            "2024-Q2".to_owned(),
            "2024-Q3".to_owned(),
            "2024-Q4".to_owned(),
            "2025-Q1".to_owned(),
        ],
        vec![
            LineSeries::new(
                "Country A",
                vec![Some(10.0), None, Some(30.0), Some(25.0), Some(40.0)],
                RED,
            ),
            LineSeries::new(
                "Country B",
                vec![Some(20.0), Some(22.0), Some(24.0), Some(26.0), Some(28.0)],
                BLUE,
            )
            .with_dashed(true),
        ],
    )
    .with_secondary(vec![LineSeries::new(
        "total attendees",
        vec![Some(100.0), None, Some(120.0), Some(130.0), Some(140.0)],
        RgbColor::new(176, 176, 176),
    )
    .with_dashed(true)
    .with_markers(false)])
    .with_secondary_y_label("Total attendees (raw)")
}

#[test]
fn rgb_image_validation_encode_and_panel_composition() -> TestResult {
    let image = RgbImage::filled(2, 2, RED)?;
    assert_eq!(image.pixel(0, 0), Some(RED));
    assert_eq!(image.pixel(2, 0), None);
    let png = image.encode_png()?;
    let decoded = decode_png(&png)?;
    assert_eq!((decoded.width, decoded.height), (2, 2));
    assert_eq!(count_color_near(&decoded.rgb, RED, 0), 4);
    assert_eq!(png, image.encode_png()?);

    assert!(matches!(
        RgbImage::new(0, 2, Vec::new()),
        Err(RenderError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        RgbImage::new(2, 2, vec![0; 11]),
        Err(RenderError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        RgbImage::white(8193, 1),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
    assert!(matches!(
        RgbImage::white(5000, 4000),
        Err(RenderError::DimensionsTooLarge { .. })
    ));

    let red_panel = RgbImage::filled(10, 10, RED)?;
    let blue_panel = RgbImage::filled(20, 6, BLUE)?;
    let composed = compose_horizontal(&[red_panel.clone(), blue_panel.clone()], WHITE, 4)?;
    assert_eq!((composed.width, composed.height), (34, 10));
    assert_eq!(composed.pixel(0, 0), Some(RED));
    assert_eq!(composed.pixel(9, 9), Some(RED));
    for x in 10..14 {
        assert_eq!(composed.pixel(x, 0), Some(WHITE));
        assert_eq!(composed.pixel(x, 9), Some(WHITE));
    }
    // Blue panel is vertically centred: y = (10 - 6) / 2 = 2.
    assert_eq!(composed.pixel(14, 0), Some(WHITE));
    assert_eq!(composed.pixel(14, 2), Some(BLUE));
    assert_eq!(composed.pixel(33, 7), Some(BLUE));
    assert_eq!(composed.pixel(33, 8), Some(WHITE));
    let composed_png = composed.encode_png()?;
    assert_eq!(
        composed_png,
        compose_horizontal(&[red_panel, blue_panel], WHITE, 4)?.encode_png()?
    );

    let red_panel = RgbImage::filled(8, 4, RED)?;
    let blue_panel = RgbImage::filled(12, 6, BLUE)?;
    let stacked = compose_vertical(&[red_panel, blue_panel], WHITE, 2)?;
    assert_eq!((stacked.width, stacked.height), (12, 12));
    // Red panel is horizontally centred: x = (12 - 8) / 2 = 2.
    assert_eq!(stacked.pixel(0, 0), Some(WHITE));
    assert_eq!(stacked.pixel(2, 0), Some(RED));
    assert_eq!(stacked.pixel(9, 3), Some(RED));
    assert_eq!(stacked.pixel(11, 3), Some(WHITE));
    // Gap rows 4..6 are background.
    for y in 4..6 {
        for x in 0..12 {
            assert_eq!(stacked.pixel(x, y), Some(WHITE));
        }
    }
    assert_eq!(stacked.pixel(0, 6), Some(BLUE));
    assert_eq!(stacked.pixel(11, 11), Some(BLUE));

    assert!(matches!(
        compose_horizontal(&[], WHITE, 4),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        compose_vertical(&[], WHITE, 4),
        Err(RenderError::EmptyData)
    ));
    let big_a = RgbImage::white(5000, 1000)?;
    let big_b = RgbImage::white(5000, 1000)?;
    assert!(matches!(
        compose_horizontal(&[big_a.clone(), big_b.clone()], WHITE, 0),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
    let tall_a = RgbImage::white(3000, 3000)?;
    let tall_b = RgbImage::white(3000, 3000)?;
    assert!(matches!(
        compose_vertical(&[tall_a, tall_b], WHITE, 0),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
    Ok(())
}

#[test]
fn rgb_gif_encoding_validation_timing_and_determinism() -> TestResult {
    let frames = vec![
        GifFrame::new(RgbImage::filled(16, 12, RED)?, 1),
        GifFrame::new(RgbImage::filled(16, 12, GREEN)?, 250),
        GifFrame::new(RgbImage::filled(16, 12, BLUE)?, 1500),
    ];
    let gif = encode_rgb_gif(&frames, true)?;
    assert_eq!(gif, encode_rgb_gif(&frames, true)?);
    let decoded = decode_gif(&gif)?;
    assert_eq!((decoded.width, decoded.height), (16, 12));
    assert_eq!(decoded.repeat, gif::Repeat::Infinite);
    assert_eq!(decoded.frames.len(), 3);
    assert_eq!(
        decoded
            .frames
            .iter()
            .map(|frame| frame.delay)
            .collect::<Vec<_>>(),
        vec![1, 25, 150]
    );
    for frame in &decoded.frames {
        assert_eq!((frame.width, frame.height), (16, 12));
    }
    assert!(
        count_color_near(&decoded.frames[0].rgba, RED, 16) > 0,
        "first GIF frame should contain red"
    );
    assert!(
        count_color_near(&decoded.frames[1].rgba, GREEN, 16) > 0,
        "second GIF frame should contain green"
    );
    assert!(
        count_color_near(&decoded.frames[2].rgba, BLUE, 16) > 0,
        "third GIF frame should contain blue"
    );

    let once = encode_rgb_gif(&frames, false)?;
    let once_decoded = decode_gif(&once)?;
    assert_eq!(once_decoded.repeat, gif::Repeat::Finite(0));

    assert!(matches!(
        encode_rgb_gif(&[], true),
        Err(RenderError::EmptyAnimation)
    ));
    let zero_delay = vec![GifFrame::new(RgbImage::white(4, 4)?, 0)];
    assert!(matches!(
        encode_rgb_gif(&zero_delay, true),
        Err(RenderError::InvalidTiming { .. })
    ));
    let huge_delay = vec![GifFrame::new(RgbImage::white(4, 4)?, u32::MAX)];
    assert!(matches!(
        encode_rgb_gif(&huge_delay, true),
        Err(RenderError::InvalidTiming { .. })
    ));
    let mismatched = vec![
        GifFrame::new(RgbImage::white(4, 4)?, 100),
        GifFrame::new(RgbImage::white(5, 4)?, 100),
    ];
    assert!(matches!(
        encode_rgb_gif(&mismatched, true),
        Err(RenderError::MismatchedFrameDimensions { frame: 1, .. })
    ));
    let invalid_buffer = RgbImage {
        width: 4,
        height: 4,
        pixels: vec![0; 3],
    };
    assert!(matches!(
        encode_rgb_gif(&[GifFrame::new(invalid_buffer, 100)], true),
        Err(RenderError::InvalidDimensions { .. })
    ));
    let many = vec![GifFrame::new(RgbImage::white(2, 2)?, 100); MAX_ANIMATION_FRAMES + 1];
    assert!(matches!(
        encode_rgb_gif(&many, true),
        Err(RenderError::TooManyFrames { .. })
    ));
    Ok(())
}

#[test]
fn horizontal_bar_chart_content_determinism_and_edge_cases() -> TestResult {
    let rows = vec![
        ("Alpha".to_owned(), 10.0),
        ("Beta".to_owned(), 5.5),
        ("Gamma".to_owned(), 2.0),
        ("Zero".to_owned(), 0.0),
        ("Delta".to_owned(), -4.0),
        (
            "A very long category label that should be truncated".to_owned(),
            7.0,
        ),
    ];
    let spec = HorizontalBarSpec::new(
        ChartOptions::new("Contributions by country")
            .with_subtitle("clean SA3 contributions")
            .with_x_label("Contributions")
            .with_y_label("Country")
            .with_figsize((6.0, 3.0), 100),
        rows,
    )
    .with_colors(vec![RED, BLUE, GREEN]);
    let png = render_horizontal_bar_png(&spec)?;
    assert_eq!(png, render_horizontal_bar_png(&spec)?);
    let decoded = assert_png_basic(&png, (600, 300))?;
    assert!(png_has_color(&decoded, RED, 2));
    assert!(png_has_color(&decoded, BLUE, 2));
    assert!(png_has_color(&decoded, GREEN, 2));

    let rgb = render_horizontal_bar_rgb(&spec)?;
    assert_eq!((rgb.width, rgb.height), (600, 300));
    assert_eq!(rgb.encode_png()?, png);

    let mut annotated = spec.clone();
    annotated.annotations = vec![
        None,
        None,
        None,
        None,
        None,
        Some("7 docs annotated".to_owned()),
    ];
    let annotated_png = render_horizontal_bar_png(&annotated)?;
    assert_ne!(annotated_png, png);

    let with_range = spec.clone().with_value_range((-10.0, 20.0));
    let range_png = render_horizontal_bar_png(&with_range)?;
    assert_ne!(range_png, png);
    let _ = assert_png_basic(&range_png, (600, 300))?;

    let single_zero = HorizontalBarSpec::new(
        ChartOptions::new("Zero").with_figsize((3.0, 2.0), 100),
        vec![("Only".to_owned(), 0.0)],
    );
    let zero_png = render_horizontal_bar_png(&single_zero)?;
    assert_eq!(zero_png, render_horizontal_bar_png(&single_zero)?);
    let _ = assert_png_basic(&zero_png, (300, 200))?;

    let tiny = HorizontalBarSpec::new(
        ChartOptions::new("Long label").with_figsize((2.0, 1.5), 100),
        vec![("X".repeat(120), 1.0)],
    );
    let tiny_png = render_horizontal_bar_png(&tiny)?;
    assert_eq!(tiny_png, render_horizontal_bar_png(&tiny)?);
    let _ = assert_png_basic(&tiny_png, (200, 150))?;
    Ok(())
}

#[test]
fn horizontal_bar_chart_validation_errors() {
    let base = ChartOptions::new("Title").with_figsize((4.0, 2.0), 100);
    assert!(matches!(
        render_horizontal_bar_png(&HorizontalBarSpec::new(base.clone(), Vec::new())),
        Err(RenderError::EmptyData)
    ));
    let too_many = (0..513).map(|index| (index.to_string(), 1.0)).collect();
    assert!(matches!(
        render_horizontal_bar_png(&HorizontalBarSpec::new(base.clone(), too_many)),
        Err(RenderError::TooManyCategories { .. })
    ));
    assert!(matches!(
        render_horizontal_bar_png(&HorizontalBarSpec::new(
            base.clone(),
            vec![("A".to_owned(), f64::NAN)]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_horizontal_bar_png(&HorizontalBarSpec::new(
            base.clone(),
            vec![("A".to_owned(), f64::INFINITY)]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_horizontal_bar_png(&HorizontalBarSpec::new(
            base.clone(),
            vec![("A".to_owned(), 1e300)]
        )),
        Err(RenderError::ValueOutOfRange { .. })
    ));
    assert!(matches!(
        render_horizontal_bar_png(&HorizontalBarSpec::new(
            base.clone(),
            vec![("bad\tlabel".to_owned(), 1.0)]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    assert!(matches!(
        render_horizontal_bar_png(&HorizontalBarSpec::new(
            ChartOptions::new("bad\ntitle"),
            vec![("A".to_owned(), 1.0)]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    let mismatched = HorizontalBarSpec::new(base.clone(), vec![("A".to_owned(), 1.0)])
        .with_annotations(vec![None, None]);
    assert!(matches!(
        render_horizontal_bar_png(&mismatched),
        Err(RenderError::MismatchedSeriesLength { .. })
    ));
    let bad_range = HorizontalBarSpec::new(base.clone(), vec![("A".to_owned(), 1.0)])
        .with_value_range((2.0, 1.0));
    assert!(matches!(
        render_horizontal_bar_png(&bad_range),
        Err(RenderError::InvalidAxisRange { .. })
    ));
    let nan_range = HorizontalBarSpec::new(base.clone(), vec![("A".to_owned(), 1.0)])
        .with_value_range((f64::NAN, 1.0));
    assert!(matches!(
        render_horizontal_bar_png(&nan_range),
        Err(RenderError::InvalidAxisRange { .. })
    ));
    let bad_figsize = HorizontalBarSpec::new(
        ChartOptions::new("Title").with_figsize((0.0, 2.0), 100),
        vec![("A".to_owned(), 1.0)],
    );
    assert!(matches!(
        render_horizontal_bar_png(&bad_figsize),
        Err(RenderError::InvalidFigsize { .. })
    ));
    let huge = HorizontalBarSpec::new(
        ChartOptions::new("Title").with_figsize((1000.0, 1000.0), 150),
        vec![("A".to_owned(), 1.0)],
    );
    assert!(matches!(
        render_horizontal_bar_png(&huge),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
}

#[test]
fn stacked_bar_chart_colors_zero_rows_and_edge_cases() -> TestResult {
    let spec = StackedBarSpec::new(
        ChartOptions::new("Outcome mix")
            .with_subtitle("positive / pending / negative")
            .with_x_label("Share (%)")
            .with_y_label("Country")
            .with_figsize((6.0, 3.0), 100),
        vec![
            StackedBarRow::new("Country A", vec![6.0, 3.0, 1.0]),
            StackedBarRow::new("Zero row", vec![0.0, 0.0, 0.0]),
        ],
        vec![
            StackedBarSeries::new("positive", GREEN),
            StackedBarSeries::new("pending", ORANGE),
            StackedBarSeries::new("negative", RED),
        ],
    );
    let png = render_stacked_bar_png(&spec)?;
    assert_eq!(png, render_stacked_bar_png(&spec)?);
    let decoded = assert_png_basic(&png, (600, 300))?;
    assert!(png_has_color(&decoded, GREEN, 2));
    assert!(png_has_color(&decoded, ORANGE, 2));
    assert!(png_has_color(&decoded, RED, 2));
    let _ = png_has_color(&decoded, RgbColor::new(229, 229, 229), 2);

    let labelled = spec.clone().with_segment_labels(true).with_row_totals(true);
    let labelled_png = render_stacked_bar_png(&labelled)?;
    assert_ne!(labelled_png, png);
    let _ = assert_png_basic(&labelled_png, (600, 300))?;

    let all_zero = StackedBarSpec::new(
        ChartOptions::new("All zero").with_figsize((4.0, 2.0), 100),
        vec![StackedBarRow::new("Empty", vec![0.0, 0.0])],
        vec![
            StackedBarSeries::new("a", GREEN),
            StackedBarSeries::new("b", RED),
        ],
    );
    let zero_png = render_stacked_bar_png(&all_zero)?;
    assert_eq!(zero_png, render_stacked_bar_png(&all_zero)?);
    let zero_decoded = assert_png_basic(&zero_png, (400, 200))?;
    assert!(png_has_color(
        &zero_decoded,
        RgbColor::new(229, 229, 229),
        2
    ));
    Ok(())
}

#[test]
fn stacked_bar_chart_validation_errors() {
    let options = ChartOptions::new("Outcomes").with_figsize((4.0, 2.0), 100);
    let series = vec![StackedBarSeries::new("a", GREEN)];
    assert!(matches!(
        render_stacked_bar_png(&StackedBarSpec::new(
            options.clone(),
            Vec::new(),
            series.clone()
        )),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_stacked_bar_png(&StackedBarSpec::new(
            options.clone(),
            vec![StackedBarRow::new("A", vec![1.0])],
            Vec::new()
        )),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_stacked_bar_png(&StackedBarSpec::new(
            options.clone(),
            vec![StackedBarRow::new("A", vec![1.0, 2.0])],
            series.clone()
        )),
        Err(RenderError::MismatchedSeriesLength { .. })
    ));
    assert!(matches!(
        render_stacked_bar_png(&StackedBarSpec::new(
            options.clone(),
            vec![StackedBarRow::new("A", vec![-1.0])],
            series.clone()
        )),
        Err(RenderError::InvalidValue { .. })
    ));
    assert!(matches!(
        render_stacked_bar_png(&StackedBarSpec::new(
            options.clone(),
            vec![StackedBarRow::new("A", vec![f64::NAN])],
            series.clone()
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_stacked_bar_png(&StackedBarSpec::new(
            options.clone(),
            vec![StackedBarRow::new("bad\nlabel", vec![1.0])],
            series
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    let too_many_series = (0..65)
        .map(|index| StackedBarSeries::new(index.to_string(), GREEN))
        .collect();
    let row_values = vec![1.0; 65];
    assert!(matches!(
        render_stacked_bar_png(&StackedBarSpec::new(
            options,
            vec![StackedBarRow::new("A", row_values)],
            too_many_series
        )),
        Err(RenderError::TooManySeries { .. })
    ));
}

#[test]
fn pie_chart_content_legend_and_supplied_percentages() -> TestResult {
    let spec = PieSpec::new(
        ChartOptions::new("Delegates by country")
            .with_subtitle("confirmed physical attendance")
            .with_figsize((6.0, 4.0), 100),
        vec![
            PieSlice::new("Alpha", 50.0),
            PieSlice::new("Beta", 30.0),
            PieSlice::new("Gamma", 20.0),
        ],
    )
    .with_colors(vec![RED, GREEN, BLUE])
    .with_legend_position(LegendPosition::Right);
    let png = render_pie_png(&spec)?;
    assert_eq!(png, render_pie_png(&spec)?);
    let decoded = assert_png_basic(&png, (600, 400))?;
    assert!(png_has_color(&decoded, RED, 2));
    assert!(png_has_color(&decoded, GREEN, 2));
    assert!(png_has_color(&decoded, BLUE, 2));
    let rgb = render_pie_rgb(&spec)?;
    assert_eq!((rgb.width, rgb.height), (600, 400));
    assert_eq!(rgb.encode_png()?, png);

    let left = spec.clone().with_legend_position(LegendPosition::Left);
    assert_ne!(render_pie_png(&left)?, png);

    let mut supplied = spec.clone();
    supplied.slices[0].percentage = Some(90.0);
    assert_ne!(render_pie_png(&supplied)?, png);

    let no_pct = spec.clone().with_percentages(false);
    assert_ne!(render_pie_png(&no_pct)?, png);

    let no_legend = spec.clone().with_legend(false);
    let no_legend_decoded = assert_png_basic(&render_pie_png(&no_legend)?, (600, 400))?;
    assert!(png_has_color(&no_legend_decoded, RED, 2));
    Ok(())
}

#[test]
fn pie_chart_equal_zero_and_tiny_slices() -> TestResult {
    let options = ChartOptions::new("Edge pie").with_figsize((5.0, 4.0), 100);
    let equal = PieSpec::new(
        options.clone(),
        vec![
            PieSlice::new("A", 25.0),
            PieSlice::new("B", 25.0),
            PieSlice::new("C", 25.0),
            PieSlice::new("D", 25.0),
        ],
    )
    .with_colors(vec![RED, GREEN, BLUE, ORANGE]);
    let equal_png = render_pie_png(&equal)?;
    assert_eq!(equal_png, render_pie_png(&equal)?);
    let decoded = assert_png_basic(&equal_png, (500, 400))?;
    for color in [RED, GREEN, BLUE, ORANGE] {
        assert!(png_has_color(&decoded, color, 2), "missing slice colour");
    }

    let zeros = PieSpec::new(
        options.clone(),
        vec![PieSlice::new("A", 0.0), PieSlice::new("B", 0.0)],
    );
    let zero_png = render_pie_png(&zeros)?;
    assert_eq!(zero_png, render_pie_png(&zeros)?);
    let zero_decoded = assert_png_basic(&zero_png, (500, 400))?;
    assert!(png_has_color(
        &zero_decoded,
        RgbColor::new(229, 229, 229),
        2
    ));

    let mixed_zero = PieSpec::new(
        options.clone(),
        vec![
            PieSlice::new("A", 10.0),
            PieSlice::new("B", 0.0),
            PieSlice::new("Tiny", 0.000001),
        ],
    )
    .with_colors(vec![RED, GREEN, BLUE]);
    let mixed_png = render_pie_png(&mixed_zero)?;
    let mixed = assert_png_basic(&mixed_png, (500, 400))?;
    assert!(png_has_color(&mixed, RED, 2));
    assert!(
        png_has_color(&mixed, BLUE, 2),
        "tiny slice must stay visible"
    );

    let single =
        PieSpec::new(options.clone(), vec![PieSlice::new("Only", 5.0)]).with_colors(vec![GREEN]);
    let single_png = render_pie_png(&single)?;
    let single_decoded = assert_png_basic(&single_png, (500, 400))?;
    assert!(png_has_color(&single_decoded, GREEN, 2));

    let many_slices = PieSpec::new(
        options,
        (0..40)
            .map(|index| PieSlice::new(format!("S{index}"), 1.0))
            .collect(),
    );
    let many_png = render_pie_png(&many_slices)?;
    assert_eq!(many_png, render_pie_png(&many_slices)?);
    let _ = assert_png_basic(&many_png, (500, 400))?;
    Ok(())
}

#[test]
fn pie_chart_validation_errors() {
    let options = ChartOptions::new("Pie").with_figsize((4.0, 3.0), 100);
    assert!(matches!(
        render_pie_png(&PieSpec::new(options.clone(), Vec::new())),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_pie_png(&PieSpec::new(
            options.clone(),
            vec![PieSlice::new("A", -1.0)]
        )),
        Err(RenderError::InvalidValue { .. })
    ));
    assert!(matches!(
        render_pie_png(&PieSpec::new(
            options.clone(),
            vec![PieSlice::new("A", f64::NAN)]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_pie_png(&PieSpec::new(
            options.clone(),
            vec![PieSlice::new("A", 1.0).with_percentage(-5.0)]
        )),
        Err(RenderError::InvalidValue { .. })
    ));
    assert!(matches!(
        render_pie_png(&PieSpec::new(
            options.clone(),
            vec![PieSlice::new("bad\tlabel", 1.0)]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    assert!(matches!(
        render_pie_png(
            &PieSpec::new(options, vec![PieSlice::new("A", 1.0)]).with_percentage_decimals(7)
        ),
        Err(RenderError::InvalidOption { .. })
    ));
    assert!(matches!(
        render_pie_png(
            &PieSpec::new(
                ChartOptions::new("Pie").with_figsize((4.0, 3.0), 100),
                vec![PieSlice::new("A", 1.0)]
            )
            .with_start_angle_deg(f64::INFINITY)
        ),
        Err(RenderError::InvalidValue { .. })
    ));
    let too_many = (0..513)
        .map(|index| PieSlice::new(index.to_string(), 1.0))
        .collect();
    assert!(matches!(
        render_pie_png(&PieSpec::new(
            ChartOptions::new("Pie").with_figsize((4.0, 3.0), 100),
            too_many
        )),
        Err(RenderError::TooManyCategories { .. })
    ));
}

#[test]
fn two_pie_panel_composition_is_bounded_and_white_gapped() -> TestResult {
    let left = render_pie_rgb(
        &PieSpec::new(
            ChartOptions::new("Chair positions").with_figsize((4.0, 3.0), 100),
            vec![PieSlice::new("A", 1.0), PieSlice::new("B", 1.0)],
        )
        .with_colors(vec![RED, GREEN]),
    )?;
    let right = render_pie_rgb(
        &PieSpec::new(
            ChartOptions::new("Vice-chair positions").with_figsize((4.0, 3.0), 100),
            vec![PieSlice::new("A", 2.0), PieSlice::new("C", 1.0)],
        )
        .with_colors(vec![BLUE, ORANGE]),
    )?;
    let panel = compose_horizontal(&[left, right], WHITE, 20)?;
    assert_eq!((panel.width, panel.height), (820, 300));
    for y in 0..panel.height {
        for x in 400..420 {
            assert_eq!(panel.pixel(x, y), Some(WHITE));
        }
    }
    assert!(panel.encode_png()?.len() > 500);
    assert!(panel
        .pixels
        .as_chunks::<3>()
        .0
        .windows(2)
        .any(|pair| pair[0] != pair[1]));
    Ok(())
}

#[test]
fn line_chart_dual_axis_gaps_dashes_and_determinism() -> TestResult {
    let spec = sample_line_spec();
    let png = render_line_chart_png(&spec)?;
    assert_eq!(png, render_line_chart_png(&spec)?);
    let decoded = assert_png_basic(&png, (800, 400))?;
    assert!(png_has_color(&decoded, RED, 8));
    assert!(png_has_color(&decoded, BLUE, 8));
    assert!(png_has_color(&decoded, RgbColor::new(176, 176, 176), 8));
    let rgb = render_line_chart_rgb(&spec)?;
    assert_eq!((rgb.width, rgb.height), (800, 400));
    assert_eq!(rgb.encode_png()?, png);

    let mut changed_gap = spec.clone();
    changed_gap.series[0].values[1] = Some(15.0);
    assert_ne!(render_line_chart_png(&changed_gap)?, png);

    let explicit = spec
        .clone()
        .with_y_range((0.0, 100.0))
        .with_secondary_y_range((0.0, 200.0));
    assert_ne!(render_line_chart_png(&explicit)?, png);
    let _ = assert_png_basic(&render_line_chart_png(&explicit)?, (800, 400))?;

    let no_markers = {
        let mut changed = spec.clone();
        changed.series[0].markers = false;
        changed
    };
    assert_ne!(render_line_chart_png(&no_markers)?, png);

    let no_legend = spec.clone().with_legend(false);
    assert_ne!(render_line_chart_png(&no_legend)?, png);

    let single_point = LineChartSpec::new(
        ChartOptions::new("Single").with_figsize((4.0, 2.0), 100),
        vec!["Only".to_owned()],
        vec![LineSeries::new("One", vec![Some(5.0)], GREEN)],
    );
    let single_png = render_line_chart_png(&single_point)?;
    let single_decoded = assert_png_basic(&single_png, (400, 200))?;
    assert!(png_has_color(&single_decoded, GREEN, 8));

    let all_gaps = LineChartSpec::new(
        ChartOptions::new("Gaps").with_figsize((4.0, 2.0), 100),
        vec!["A".to_owned(), "B".to_owned()],
        vec![LineSeries::new("Gap", vec![None, None], BLUE)],
    );
    let gap_png = render_line_chart_png(&all_gaps)?;
    assert_eq!(gap_png, render_line_chart_png(&all_gaps)?);
    let _ = assert_png_basic(&gap_png, (400, 200))?;

    let sparse_labels: Vec<String> = (0..40).map(|index| format!("P{index:02}")).collect();
    let sparse = LineChartSpec::new(
        ChartOptions::new("Many periods").with_figsize((5.0, 2.5), 100),
        sparse_labels.clone(),
        vec![LineSeries::new(
            "Trend",
            sparse_labels
                .iter()
                .enumerate()
                .map(|(index, _)| Some(index as f64))
                .collect(),
            BLUE,
        )],
    );
    let sparse_png = render_line_chart_png(&sparse)?;
    assert_eq!(sparse_png, render_line_chart_png(&sparse)?);
    let _ = assert_png_basic(&sparse_png, (500, 250))?;

    let negative = LineChartSpec::new(
        ChartOptions::new("Negative").with_figsize((4.0, 2.0), 100),
        vec!["A".to_owned(), "B".to_owned(), "C".to_owned()],
        vec![LineSeries::new(
            "Neg",
            vec![Some(-5.0), Some(3.0), Some(-2.0)],
            RED,
        )],
    );
    let negative_png = render_line_chart_png(&negative)?;
    let _ = assert_png_basic(&negative_png, (400, 200))?;
    Ok(())
}

#[test]
fn line_chart_validation_errors() {
    let options = ChartOptions::new("Line").with_figsize((4.0, 2.0), 100);
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            Vec::new(),
            vec![LineSeries::new("A", Vec::new(), RED)]
        )),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            vec!["A".to_owned()],
            Vec::new()
        )),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            vec!["A".to_owned(), "B".to_owned()],
            vec![LineSeries::new("A", vec![Some(1.0)], RED)]
        )),
        Err(RenderError::MismatchedSeriesLength { .. })
    ));
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            vec!["A".to_owned()],
            vec![LineSeries::new("A", vec![Some(f64::NAN)], RED)]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            vec!["A".to_owned()],
            vec![LineSeries::new("A", vec![Some(f64::INFINITY)], RED)]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_line_chart_png(
            &LineChartSpec::new(
                options.clone(),
                vec!["A".to_owned()],
                vec![LineSeries::new("A", vec![Some(1.0)], RED)]
            )
            .with_y_range((5.0, 1.0))
        ),
        Err(RenderError::InvalidAxisRange { .. })
    ));
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            vec!["bad\nx".to_owned()],
            vec![LineSeries::new("A", vec![Some(1.0)], RED)]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            vec!["A".to_owned()],
            vec![LineSeries::new("bad\tseries", vec![Some(1.0)], RED)]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    let too_many_series = (0..65)
        .map(|index| LineSeries::new(index.to_string(), vec![Some(1.0)], RED))
        .collect();
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options.clone(),
            vec!["A".to_owned()],
            too_many_series
        )),
        Err(RenderError::TooManySeries { .. })
    ));
    let too_many_labels: Vec<String> = (0..513).map(|index| index.to_string()).collect();
    let values = vec![Some(1.0); 513];
    assert!(matches!(
        render_line_chart_png(&LineChartSpec::new(
            options,
            too_many_labels,
            vec![LineSeries::new("A", values, RED)]
        )),
        Err(RenderError::TooManyCategories { .. })
    ));
}

#[test]
fn scatter_bubble_render_reference_labels_and_edge_cases() -> TestResult {
    let spec = ScatterSpec::new(
        ChartOptions::new("Voice vs presence")
            .with_subtitle("above diagonal = punches above weight")
            .with_x_label("Delegate share (%)")
            .with_y_label("Contribution share (%)")
            .with_figsize((7.0, 4.0), 100),
        vec![
            ScatterPoint::new("Alpha", 2.0, 8.0)
                .with_size(120.0)
                .with_color(RED),
            ScatterPoint::new("Beta", 6.0, 4.0)
                .with_size(20.0)
                .with_color(BLUE),
            ScatterPoint::new("Gamma", 1.0, 1.0),
        ],
    )
    .with_reference(
        ScatterReferenceLine::new(0.0, 0.0, 10.0, 10.0, RgbColor::new(128, 128, 128), true)
            .with_label("proportional (leverage 1)"),
    )
    .with_x_range((0.0, 10.0))
    .with_y_range((0.0, 10.0));
    let png = render_scatter_png(&spec)?;
    assert_eq!(png, render_scatter_png(&spec)?);
    let decoded = assert_png_basic(&png, (700, 400))?;
    assert!(png_has_color(&decoded, RED, 8));
    assert!(png_has_color(&decoded, BLUE, 8));
    assert!(png_has_color(&decoded, RgbColor::new(128, 128, 128), 20));
    let rgb = render_scatter_rgb(&spec)?;
    assert_eq!((rgb.width, rgb.height), (700, 400));
    assert_eq!(rgb.encode_png()?, png);

    let no_labels = spec.clone().with_labels(false);
    assert_ne!(render_scatter_png(&no_labels)?, png);

    let with_legend = spec.clone().with_legend(vec![
        ScatterLegendEntry::marker("Category A", GREEN, MarkerShape::Diamond),
        ScatterLegendEntry::line("baseline", ORANGE, true),
    ]);
    assert_ne!(render_scatter_png(&with_legend)?, png);
    let _ = assert_png_basic(&render_scatter_png(&with_legend)?, (700, 400))?;

    let negative = ScatterSpec::new(
        ChartOptions::new("Negative bubble").with_figsize((4.0, 2.5), 100),
        vec![
            ScatterPoint::new("Neg", -3.0, -2.0)
                .with_size(0.0)
                .with_marker(ScatterMarker::Cross),
            ScatterPoint::new("Pos", 4.0, 5.0).with_marker(ScatterMarker::Diamond),
            ScatterPoint::new("Zero", 0.0, 0.0).with_marker(ScatterMarker::Square),
        ],
    );
    let neg_png = render_scatter_png(&negative)?;
    assert_eq!(neg_png, render_scatter_png(&negative)?);
    let _ = assert_png_basic(&neg_png, (400, 250))?;

    let single = ScatterSpec::new(
        ChartOptions::new("One point").with_figsize((3.0, 2.0), 100),
        vec![ScatterPoint::new("Only", 3.0, 4.0).with_color(GREEN)],
    );
    let single_png = render_scatter_png(&single)?;
    let single_decoded = assert_png_basic(&single_png, (300, 200))?;
    assert!(png_has_color(&single_decoded, GREEN, 8));
    Ok(())
}

#[test]
fn scatter_chart_validation_errors() {
    let options = ChartOptions::new("Scatter").with_figsize((4.0, 2.0), 100);
    assert!(matches!(
        render_scatter_png(&ScatterSpec::new(options.clone(), Vec::new())),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_scatter_png(&ScatterSpec::new(
            options.clone(),
            vec![ScatterPoint::new("A", f64::NAN, 1.0)]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_scatter_png(&ScatterSpec::new(
            options.clone(),
            vec![ScatterPoint::new("A", 1.0, f64::INFINITY)]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_scatter_png(&ScatterSpec::new(
            options.clone(),
            vec![ScatterPoint::new("A", 1.0, 1.0).with_size(-2.0)]
        )),
        Err(RenderError::InvalidValue { .. })
    ));
    assert!(matches!(
        render_scatter_png(&ScatterSpec::new(
            options.clone(),
            vec![ScatterPoint::new("A", 1.0, 1.0).with_size(1e300)]
        )),
        Err(RenderError::ValueOutOfRange { .. })
    ));
    assert!(matches!(
        render_scatter_png(
            &ScatterSpec::new(options.clone(), vec![ScatterPoint::new("A", 1.0, 1.0)])
                .with_x_range((4.0, 2.0))
        ),
        Err(RenderError::InvalidAxisRange { .. })
    ));
    assert!(matches!(
        render_scatter_png(&ScatterSpec::new(
            options.clone(),
            vec![ScatterPoint::new("bad\nlabel", 1.0, 1.0)]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    assert!(matches!(
        render_scatter_png(
            &ScatterSpec::new(options.clone(), vec![ScatterPoint::new("A", 1.0, 1.0)])
                .with_reference(ScatterReferenceLine::new(
                    0.0,
                    f64::NAN,
                    1.0,
                    1.0,
                    RED,
                    false
                ))
        ),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let too_many = (0..513)
        .map(|index| ScatterPoint::new(index.to_string(), 1.0, 1.0))
        .collect();
    assert!(matches!(
        render_scatter_png(&ScatterSpec::new(options, too_many)),
        Err(RenderError::TooManyCategories { .. })
    ));
}

#[test]
fn heatmap_sequential_missing_annotation_colorbar_and_separator() -> TestResult {
    let spec = HeatmapSpec::new(
        ChartOptions::new("Contribution mix")
            .with_subtitle("row-normalised %")
            .with_x_label("Specification")
            .with_y_label("Country")
            .with_figsize((8.0, 4.0), 100),
        vec!["Country A".to_owned(), "Country B".to_owned()],
        vec!["spec1".to_owned(), "spec2".to_owned(), "spec3".to_owned()],
        vec![
            vec![Some(10.0), Some(50.0), None],
            vec![Some(80.0), Some(5.0), Some(15.0)],
        ],
    )
    .with_color_map(HeatmapColorMap::viridis())
    .with_colorbar(true, Some("% of row".to_owned()))
    .with_column_separator_after(1)
    .with_row_separator_after(0);
    let png = render_heatmap_png(&spec)?;
    assert_eq!(png, render_heatmap_png(&spec)?);
    let decoded = assert_png_basic(&png, (800, 400))?;
    assert!(png_has_color(&decoded, HEATMAP_MISSING_COLOR, 0));
    // Viridis endpoints should be represented by the extreme cells.
    assert!(png_has_color(&decoded, RgbColor::new(68, 1, 84), 4));
    assert!(png_has_color(&decoded, RgbColor::new(253, 231, 37), 4));
    let rgb = render_heatmap_rgb(&spec)?;
    assert_eq!((rgb.width, rgb.height), (800, 400));
    assert_eq!(rgb.encode_png()?, png);

    let annotated = spec.clone().with_annotations(0, Some(5.0));
    let annotated_png = render_heatmap_png(&annotated)?;
    assert_ne!(annotated_png, png);
    let _ = assert_png_basic(&annotated_png, (800, 400))?;

    let no_colorbar = spec.clone().with_colorbar(false, None);
    assert_ne!(render_heatmap_png(&no_colorbar)?, png);

    let no_separators = {
        let mut changed = spec.clone();
        changed.column_separator_after = None;
        changed.row_separator_after = None;
        changed
    };
    assert_ne!(render_heatmap_png(&no_separators)?, png);

    let yl_or_rd = spec.clone().with_color_map(HeatmapColorMap::yl_or_rd());
    let yl_png = render_heatmap_png(&yl_or_rd)?;
    assert_ne!(yl_png, png);
    let yl_decoded = assert_png_basic(&yl_png, (800, 400))?;
    assert!(png_has_color(&yl_decoded, HEATMAP_MISSING_COLOR, 0));

    let explicit_range = spec
        .clone()
        .with_color_map(HeatmapColorMap::viridis_range(0.0, 100.0));
    let _ = assert_png_basic(&render_heatmap_png(&explicit_range)?, (800, 400))?;

    let threshold_hides = spec.clone().with_annotations(0, Some(1000.0));
    assert_ne!(render_heatmap_png(&threshold_hides)?, annotated_png);

    let constant = HeatmapSpec::new(
        ChartOptions::new("Constant").with_figsize((4.0, 2.0), 100),
        vec!["R".to_owned()],
        vec!["C1".to_owned(), "C2".to_owned()],
        vec![vec![Some(5.0), Some(5.0)]],
    );
    let constant_png = render_heatmap_png(&constant)?;
    assert_eq!(constant_png, render_heatmap_png(&constant)?);
    let _ = assert_png_basic(&constant_png, (400, 200))?;

    let all_missing = HeatmapSpec::new(
        ChartOptions::new("Missing").with_figsize((4.0, 2.0), 100),
        vec!["R".to_owned()],
        vec!["C".to_owned()],
        vec![vec![None]],
    );
    let missing_png = render_heatmap_png(&all_missing)?;
    let missing_decoded = assert_png_basic(&missing_png, (400, 200))?;
    assert!(png_has_color(&missing_decoded, HEATMAP_MISSING_COLOR, 0));
    Ok(())
}

#[test]
fn heatmap_diverging_scale_center_missing_and_diagonal() -> TestResult {
    let spec = HeatmapSpec::new(
        ChartOptions::new("Negative host effect")
            .with_subtitle("ratio vs baseline")
            .with_figsize((7.0, 4.0), 100),
        vec!["Host A".to_owned(), "Host B".to_owned()],
        vec!["A".to_owned(), "B".to_owned(), "C".to_owned()],
        vec![
            vec![Some(0.0), Some(1.0), Some(2.0)],
            vec![Some(0.5), None, Some(1.5)],
        ],
    )
    .with_color_map(HeatmapColorMap::diverging(1.0, 0.0, 2.0))
    .with_annotations(2, None)
    .with_colorbar(true, Some("presence ratio".to_owned()))
    .with_column_separator_after(1);
    let png = render_heatmap_png(&spec)?;
    assert_eq!(png, render_heatmap_png(&spec)?);
    let decoded = assert_png_basic(&png, (700, 400))?;
    // Centre, low, high and missing colours are all present.
    assert!(png_has_color(&decoded, RgbColor::new(247, 247, 247), 2));
    assert!(png_has_color(&decoded, RgbColor::new(178, 24, 43), 4));
    assert!(png_has_color(&decoded, RgbColor::new(26, 152, 80), 4));
    assert!(png_has_color(&decoded, HEATMAP_MISSING_COLOR, 0));

    let red_blue = spec
        .clone()
        .with_color_map(HeatmapColorMap::diverging_palette(
            DivergingPalette::RedBlue,
            1.0,
            0.0,
            4.0,
        ));
    let rb_png = render_heatmap_png(&red_blue)?;
    assert_ne!(rb_png, png);
    let rb_decoded = assert_png_basic(&rb_png, (700, 400))?;
    assert!(png_has_color(&rb_decoded, RgbColor::new(33, 102, 172), 4));

    let no_diagonal = spec.clone().with_diagonal_annotation(false);
    assert_ne!(render_heatmap_png(&no_diagonal)?, png);

    let zero_threshold = spec.clone().with_annotations(1, Some(1.4));
    assert_ne!(render_heatmap_png(&zero_threshold)?, png);

    let dense = HeatmapSpec::new(
        ChartOptions::new("Dense matrix").with_figsize((4.0, 3.0), 100),
        (0..40).map(|index| format!("R{index}")).collect(),
        (0..40).map(|index| format!("C{index}")).collect(),
        (0..40)
            .map(|row| {
                (0..40)
                    .map(|col| {
                        if (row + col) % 11 == 0 {
                            None
                        } else {
                            Some((row * 40 + col) as f64)
                        }
                    })
                    .collect()
            })
            .collect(),
    )
    .with_annotations(1, Some(100.0));
    let dense_png = render_heatmap_png(&dense)?;
    assert_eq!(dense_png, render_heatmap_png(&dense)?);
    let _ = assert_png_basic(&dense_png, (400, 300))?;
    Ok(())
}

#[test]
fn heatmap_validation_errors() {
    let options = ChartOptions::new("Heatmap").with_figsize((4.0, 2.5), 100);
    assert!(matches!(
        render_heatmap_png(&HeatmapSpec::new(
            options.clone(),
            Vec::new(),
            vec!["C".to_owned()],
            Vec::new()
        )),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_heatmap_png(&HeatmapSpec::new(
            options.clone(),
            vec!["R".to_owned()],
            Vec::new(),
            vec![Vec::new()]
        )),
        Err(RenderError::EmptyData)
    ));
    assert!(matches!(
        render_heatmap_png(&HeatmapSpec::new(
            options.clone(),
            vec!["R".to_owned()],
            vec!["C".to_owned()],
            Vec::new()
        )),
        Err(RenderError::MismatchedSeriesLength { .. })
    ));
    assert!(matches!(
        render_heatmap_png(&HeatmapSpec::new(
            options.clone(),
            vec!["R".to_owned()],
            vec!["C".to_owned()],
            vec![vec![Some(1.0), Some(2.0)]]
        )),
        Err(RenderError::MismatchedSeriesLength { .. })
    ));
    assert!(matches!(
        render_heatmap_png(&HeatmapSpec::new(
            options.clone(),
            vec!["R".to_owned()],
            vec!["C".to_owned()],
            vec![vec![Some(f64::NAN)]]
        )),
        Err(RenderError::NonFiniteValue { .. })
    ));
    assert!(matches!(
        render_heatmap_png(&HeatmapSpec::new(
            options.clone(),
            vec!["bad\trow".to_owned()],
            vec!["C".to_owned()],
            vec![vec![Some(1.0)]]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    assert!(matches!(
        render_heatmap_png(&HeatmapSpec::new(
            options.clone(),
            vec!["R".to_owned()],
            vec!["bad\ncol".to_owned()],
            vec![vec![Some(1.0)]]
        )),
        Err(RenderError::InvalidLabel { .. })
    ));
    assert!(matches!(
        render_heatmap_png(
            &HeatmapSpec::new(
                options.clone(),
                vec!["R".to_owned()],
                vec!["C".to_owned()],
                vec![vec![Some(1.0)]]
            )
            .with_colorbar(true, Some("bad\nlabel".to_owned()))
        ),
        Err(RenderError::InvalidLabel { .. })
    ));
    assert!(matches!(
        render_heatmap_png(
            &HeatmapSpec::new(
                options.clone(),
                vec!["R".to_owned()],
                vec!["C".to_owned()],
                vec![vec![Some(1.0)]]
            )
            .with_column_separator_after(2)
        ),
        Err(RenderError::InvalidOption { .. })
    ));
    assert!(matches!(
        render_heatmap_png(
            &HeatmapSpec::new(
                options.clone(),
                vec!["R".to_owned()],
                vec!["C".to_owned()],
                vec![vec![Some(1.0)]]
            )
            .with_annotations(7, None)
        ),
        Err(RenderError::InvalidOption { .. })
    ));
    assert!(matches!(
        render_heatmap_png(
            &HeatmapSpec::new(
                options.clone(),
                vec!["R".to_owned()],
                vec!["C".to_owned()],
                vec![vec![Some(1.0)]]
            )
            .with_annotations(2, Some(-1.0))
        ),
        Err(RenderError::InvalidValue { .. })
    ));
    let bad_center = HeatmapSpec::new(
        options.clone(),
        vec!["R".to_owned()],
        vec!["C".to_owned()],
        vec![vec![Some(1.0)]],
    )
    .with_color_map(HeatmapColorMap::diverging(2.0, 0.0, 2.0));
    assert!(matches!(
        render_heatmap_png(&bad_center),
        Err(RenderError::InvalidOption { .. })
    ));
    let bad_range = HeatmapSpec::new(
        options,
        vec!["R".to_owned()],
        vec!["C".to_owned()],
        vec![vec![Some(1.0)]],
    )
    .with_color_map(HeatmapColorMap::viridis_range(2.0, 1.0));
    assert!(matches!(
        render_heatmap_png(&bad_range),
        Err(RenderError::InvalidAxisRange { .. })
    ));
}

#[test]
fn two_panel_vertical_composition_supports_stacked_charts() -> TestResult {
    let top = render_line_chart_rgb(&LineChartSpec::new(
        ChartOptions::new("HHI")
            .with_y_label("HHI (0..1)")
            .with_figsize((6.0, 3.0), 100),
        vec!["M1".to_owned(), "M2".to_owned(), "M3".to_owned()],
        vec![LineSeries::new(
            "country",
            vec![Some(0.4), Some(0.5), Some(0.6)],
            BLUE,
        )],
    ))?;
    let bottom = render_line_chart_rgb(&LineChartSpec::new(
        ChartOptions::new("Top-5 share")
            .with_x_label("Meeting")
            .with_figsize((6.0, 3.0), 100),
        vec!["M1".to_owned(), "M2".to_owned(), "M3".to_owned()],
        vec![LineSeries::new(
            "top-5",
            vec![Some(0.7), Some(0.8), Some(0.75)],
            RED,
        )],
    ))?;
    let panel = compose_vertical(&[top, bottom], WHITE, 16)?;
    assert_eq!((panel.width, panel.height), (600, 616));
    for y in 300..316 {
        for x in 0..600 {
            assert_eq!(panel.pixel(x, y), Some(WHITE));
        }
    }
    let png = panel.encode_png()?;
    let decoded = assert_png_basic(&png, (600, 616))?;
    assert!(png_has_color(&decoded, BLUE, 8) || png_has_color(&decoded, RED, 8));
    Ok(())
}

#[test]
fn color_map_constructors_cover_sequential_palettes() {
    let spec = ChartOptions::new("Palette test").with_figsize((4.0, 2.0), 100);
    let cells = vec![vec![Some(0.0), Some(1.0)]];
    let labels = vec!["R".to_owned()];
    let cols = vec!["C1".to_owned(), "C2".to_owned()];
    let map = HeatmapColorMap::Sequential {
        palette: SequentialPalette::YellowOrangeRed,
        range: Some((0.0, 1.0)),
    };
    let png = render_heatmap_png(
        &HeatmapSpec::new(spec.clone(), labels.clone(), cols.clone(), cells.clone())
            .with_color_map(map),
    )
    .expect("valid heatmap");
    let decoded = decode_png(&png).expect("valid png");
    assert!(png_has_color(&decoded, RgbColor::new(255, 255, 204), 4));
    assert!(png_has_color(&decoded, RgbColor::new(189, 0, 38), 4));

    let map = HeatmapColorMap::Sequential {
        palette: SequentialPalette::Viridis,
        range: Some((0.0, 1.0)),
    };
    let png = render_heatmap_png(&HeatmapSpec::new(spec, labels, cols, cells).with_color_map(map))
        .expect("valid heatmap");
    let decoded = decode_png(&png).expect("valid png");
    assert!(png_has_color(&decoded, RgbColor::new(68, 1, 84), 4));
    assert!(png_has_color(&decoded, RgbColor::new(253, 231, 37), 4));
}
