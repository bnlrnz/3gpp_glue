use std::error::Error;
use std::io::Cursor;

use glue_stats::render::{
    encode_rgb_png, format_sidecar_number, render_rich_bar_gif, render_static_overlay_png,
    render_static_overlay_png_sized, AnimationScale, Dimensions, OverlayBarSpec, OverlayCategory,
    RenderError, RgbColor, RichAnimationOptions, RichFrame, OVERLAY_BACKGROUND_BAR_WIDTH,
    OVERLAY_BACKGROUND_COLOR, OVERLAY_FOREGROUND_BAR_WIDTH, OVERLAY_FOREGROUND_COLOR,
};

type TestResult = Result<(), Box<dyn Error>>;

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

fn count_pixels(frame: &DecodedGifFrame, predicate: impl Fn(u8, u8, u8) -> bool) -> usize {
    frame
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| predicate(pixel[0], pixel[1], pixel[2]))
        .count()
}

fn contains_color_near(rgb: &[u8], target: RgbColor, tolerance: u8) -> bool {
    rgb.as_chunks::<3>().0.iter().any(|pixel| {
        pixel[0].abs_diff(target.r) <= tolerance
            && pixel[1].abs_diff(target.g) <= tolerance
            && pixel[2].abs_diff(target.b) <= tolerance
    })
}

fn sample_overlay_spec() -> OverlayBarSpec {
    OverlayBarSpec::new(
        "BSI Contributions per Meeting (positive outcome)",
        vec![
            OverlayCategory::new("SA3#120", 12.0, 5.0),
            OverlayCategory::new("SA3#121", 0.0, 0.0),
            OverlayCategory::new("SA3#122", 7.0, 2.0),
            OverlayCategory::new("SA3#123", 4.0, 4.0),
        ],
    )
    .with_x_label("Meeting")
    .with_y_label("Contributions")
}

#[test]
fn static_overlay_png_is_deterministic_and_uses_legacy_colors() -> TestResult {
    assert_eq!(OVERLAY_BACKGROUND_COLOR, RgbColor::new(191, 191, 191));
    assert_eq!(OVERLAY_FOREGROUND_COLOR, RgbColor::new(255, 255, 0));
    assert_eq!(OVERLAY_BACKGROUND_BAR_WIDTH, 0.6);
    assert_eq!(OVERLAY_FOREGROUND_BAR_WIDTH, 0.3);

    let spec = sample_overlay_spec();
    let png_a = render_static_overlay_png(&spec, 640, 360)?;
    let png_b = render_static_overlay_png(&spec, 640, 360)?;
    assert_eq!(png_a, png_b, "overlay PNG must be byte-deterministic");
    assert_eq!(&png_a[..8], b"\x89PNG\r\n\x1a\n");
    assert!(png_a.len() > 500);

    let decoded = decode_png(&png_a)?;
    assert_eq!((decoded.width, decoded.height), (640, 360));
    assert!(
        contains_color_near(&decoded.rgb, OVERLAY_BACKGROUND_COLOR, 0),
        "expected legacy 0.75 grey background pixels"
    );
    assert!(
        contains_color_near(&decoded.rgb, OVERLAY_FOREGROUND_COLOR, 0),
        "expected yellow foreground pixels"
    );
    assert!(dark_pixels_in_rows(&decoded, 0, 50) > 20);
    assert!(dark_pixels_in_rows(&decoded, 290, 360) > 20);

    // The same spec via the sized entry point gives identical bytes.
    let sized = render_static_overlay_png_sized(&spec, Dimensions::new(640, 360))?;
    assert_eq!(png_a, sized);

    // Changing a positive value changes the image.
    let mut changed = sample_overlay_spec();
    changed.categories[0].positive = 9.0;
    assert_ne!(png_a, render_static_overlay_png(&changed, 640, 360)?);

    // All-zero totals/positives still render deterministically.
    let zero_spec = OverlayBarSpec::new("Zero", vec![OverlayCategory::new("M1", 0.0, 0.0)]);
    let zero_png = render_static_overlay_png(&zero_spec, 320, 200)?;
    assert_eq!(render_static_overlay_png(&zero_spec, 320, 200)?, zero_png);
    let zero_decoded = decode_png(&zero_png)?;
    assert_eq!((zero_decoded.width, zero_decoded.height), (320, 200));
    Ok(())
}

#[test]
fn static_overlay_rejects_invalid_input_with_typed_errors() {
    let empty = OverlayBarSpec::new("Empty", Vec::new());
    assert!(matches!(
        render_static_overlay_png(&empty, 320, 200),
        Err(RenderError::EmptyData)
    ));

    let duplicate = OverlayBarSpec::new(
        "Dup",
        vec![
            OverlayCategory::new("A", 1.0, 1.0),
            OverlayCategory::new("A", 2.0, 1.0),
        ],
    );
    assert!(matches!(
        render_static_overlay_png(&duplicate, 320, 200),
        Err(RenderError::DuplicateCategory { .. })
    ));

    let nan = OverlayBarSpec::new("NaN", vec![OverlayCategory::new("A", f64::NAN, 1.0)]);
    assert!(matches!(
        render_static_overlay_png(&nan, 320, 200),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let inf = OverlayBarSpec::new("Inf", vec![OverlayCategory::new("A", 1.0, f64::INFINITY)]);
    assert!(matches!(
        render_static_overlay_png(&inf, 320, 200),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let huge = OverlayBarSpec::new("Huge", vec![OverlayCategory::new("A", 1e300, 1.0)]);
    assert!(matches!(
        render_static_overlay_png(&huge, 320, 200),
        Err(RenderError::ValueOutOfRange { .. })
    ));
    let bad_title = OverlayBarSpec::new("bad\ntitle", vec![OverlayCategory::new("A", 1.0, 1.0)]);
    assert!(matches!(
        render_static_overlay_png(&bad_title, 320, 200),
        Err(RenderError::InvalidLabel { .. })
    ));
    let bad_category = OverlayBarSpec::new("Bad", vec![OverlayCategory::new("A\tB", 1.0, 1.0)]);
    assert!(matches!(
        render_static_overlay_png(&bad_category, 320, 200),
        Err(RenderError::InvalidLabel { .. })
    ));

    let too_many = OverlayBarSpec::new(
        "Crowded",
        (0..513)
            .map(|index| OverlayCategory::new(index.to_string(), 1.0, 1.0))
            .collect(),
    );
    assert!(matches!(
        render_static_overlay_png(&too_many, 320, 200),
        Err(RenderError::TooManyCategories { .. })
    ));

    let spec = sample_overlay_spec();
    assert!(matches!(
        render_static_overlay_png(&spec, 0, 200),
        Err(RenderError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        render_static_overlay_png(&spec, 9000, 200),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
}

fn overlay_rich_frames() -> Vec<RichFrame> {
    vec![
        RichFrame::new(
            "SA3#120",
            vec![
                ("Alpha".to_owned(), 10.0),
                ("Beta".to_owned(), 6.0),
                ("Gamma".to_owned(), 2.0),
            ],
        )
        .with_secondary(vec![
            ("Alpha".to_owned(), 4.0),
            ("Beta".to_owned(), 3.0),
            ("Gamma".to_owned(), 1.0),
        ])
        .with_caption("1/2")
        .with_duration_ms(400),
        RichFrame::new(
            "SA3#121",
            vec![("Alpha".to_owned(), 8.0), ("Beta".to_owned(), 12.0)],
        )
        .with_secondary(vec![("Alpha".to_owned(), 5.0), ("Beta".to_owned(), 4.0)])
        .with_caption("2/2"),
    ]
}

#[test]
fn rich_overlay_animation_is_deterministic_with_metadata_and_grey_yellow() -> TestResult {
    let frames = overlay_rich_frames();
    let options = RichAnimationOptions::new(
        "Contributions per Meeting (positive outcome)",
        Dimensions::new(480, 320),
    )
    .with_frame_duration_ms(500)
    .with_hold_first_ms(250)
    .with_hold_last_ms(1000)
    .with_loop(true)
    .with_y_label("Contributions")
    .with_series_name("Contributions");

    let gif_a = render_rich_bar_gif(&frames, &options)?;
    let gif_b = render_rich_bar_gif(&frames, &options)?;
    assert_eq!(gif_a, gif_b, "rich GIF must be byte-deterministic");
    assert_eq!(&gif_a[..6], b"GIF89a");
    assert!(gif_a.len() > 500);

    let decoded = decode_gif(&gif_a)?;
    assert_eq!((decoded.width, decoded.height), (480, 320));
    assert_eq!(decoded.repeat, gif::Repeat::Infinite);
    assert_eq!(decoded.frames.len(), 2);
    let delays: Vec<u16> = decoded.frames.iter().map(|frame| frame.delay).collect();
    // frame 0 override 400ms + first hold 250ms = 650ms -> 65cs
    // frame 1 default 500ms + last hold 1000ms = 1500ms -> 150cs
    assert_eq!(delays, vec![65, 150]);
    for frame in &decoded.frames {
        assert_eq!((frame.width, frame.height), (480, 320));
        let grey = count_pixels(frame, |r, g, b| {
            r.abs_diff(191) <= 35 && g.abs_diff(191) <= 35 && b.abs_diff(191) <= 35
        });
        let yellow = count_pixels(frame, |r, g, b| r > 200 && g > 200 && b < 80);
        assert!(grey > 100, "expected grey total bars, got {grey} pixels");
        assert!(
            yellow > 100,
            "expected yellow positive bars, got {yellow} pixels"
        );
    }
    assert_ne!(decoded.frames[0].rgba, decoded.frames[1].rgba);

    // Frames without secondary data render regular bars, and the output differs.
    let plain_frames: Vec<RichFrame> = frames
        .iter()
        .map(|frame| RichFrame::new(frame.label.clone(), frame.values.clone()))
        .collect();
    let plain_gif = render_rich_bar_gif(&plain_frames, &options)?;
    assert_ne!(gif_a, plain_gif);
    let plain_decoded = decode_gif(&plain_gif)?;
    assert_eq!(plain_decoded.frames.len(), 2);

    // Absent categories/positives are zero-filled identically to explicit zeros.
    let mut explicit = overlay_rich_frames();
    explicit[1].values.push(("Gamma".to_owned(), 0.0));
    explicit[1]
        .secondary
        .as_mut()
        .expect("secondary present")
        .push(("Gamma".to_owned(), 0.0));
    let explicit_gif = render_rich_bar_gif(&explicit, &options)?;
    assert_eq!(
        gif_a, explicit_gif,
        "missing categories must match explicit zero values"
    );
    Ok(())
}

fn scaled_rich_frames() -> Vec<RichFrame> {
    vec![
        RichFrame::new(
            "M1",
            vec![
                ("Alpha".to_owned(), 10.0),
                ("Beta".to_owned(), 2.0),
                ("Gamma".to_owned(), 5.0),
            ],
        )
        .with_caption("1/2"),
        RichFrame::new(
            "M2",
            vec![
                ("Alpha".to_owned(), 2.0),
                ("Beta".to_owned(), 12.0),
                ("Gamma".to_owned(), 4.0),
            ],
        )
        .with_caption("2/2"),
    ]
}

#[test]
fn rich_fixed_frame_scale_and_sort_by_frame_change_output() -> TestResult {
    let frames = scaled_rich_frames();
    let base_options =
        RichAnimationOptions::new("Scale", Dimensions::new(420, 280)).with_loop(false);

    let fixed_gif = render_rich_bar_gif(&frames, &base_options)?;
    let frame_gif = render_rich_bar_gif(
        &frames,
        &base_options.clone().with_scale(AnimationScale::Frame),
    )?;
    assert_ne!(
        fixed_gif, frame_gif,
        "fixed and per-frame scale must differ on varied data"
    );
    let fixed_decoded = decode_gif(&fixed_gif)?;
    let frame_decoded = decode_gif(&frame_gif)?;
    assert_eq!(fixed_decoded.repeat, gif::Repeat::Finite(0));
    assert_ne!(
        fixed_decoded.frames[0].rgba, frame_decoded.frames[0].rgba,
        "frame 0 y-axis scaling must differ"
    );

    let sorted_gif = render_rich_bar_gif(&frames, &base_options.clone().with_sort_by_frame(true))?;
    assert_ne!(
        fixed_gif, sorted_gif,
        "sort_by_frame must change the rendered output"
    );
    let sorted_decoded = decode_gif(&sorted_gif)?;
    assert_eq!(sorted_decoded.frames.len(), 2);
    assert_eq!(sorted_decoded.repeat, gif::Repeat::Finite(0));

    // Fixed-scale with secondary values uses the secondary maximum too.
    let mut overlay_frames = vec![RichFrame::new("M1", vec![("A".to_owned(), 5.0)])
        .with_secondary(vec![("A".to_owned(), 1.0)])];
    let fixed_overlay = render_rich_bar_gif(&overlay_frames, &base_options)?;
    overlay_frames[0].secondary = Some(vec![("A".to_owned(), 20.0)]);
    let taller_overlay = render_rich_bar_gif(&overlay_frames, &base_options)?;
    assert_ne!(fixed_overlay, taller_overlay);
    Ok(())
}

fn dominant_color_mean_x(frame: &DecodedGifFrame, color: u8) -> Option<f64> {
    let width = frame.width as usize;
    let mut sum_x = 0usize;
    let mut count = 0usize;
    for (index, pixel) in frame.rgba.as_chunks::<4>().0.iter().enumerate() {
        let (r, g, b) = (pixel[0], pixel[1], pixel[2]);
        let matches = match color {
            0 => r > 120 && r > g.saturating_add(60) && r > b.saturating_add(60),
            1 => g > 120 && g > r.saturating_add(60) && g > b.saturating_add(60),
            _ => b > 120 && b > r.saturating_add(60) && b > g.saturating_add(60),
        };
        if matches {
            sum_x += index % width;
            count += 1;
        }
    }
    (count > 0).then_some(sum_x as f64 / count as f64)
}

#[test]
fn rich_category_colors_stay_keyed_to_base_order_when_sorted() -> TestResult {
    // Base first-seen order is Alpha (red), Beta (green), Gamma (blue).
    let frames = vec![
        RichFrame::new(
            "M1",
            vec![
                ("Alpha".to_owned(), 6.0),
                ("Beta".to_owned(), 10.0),
                ("Gamma".to_owned(), 8.0),
            ],
        ),
        RichFrame::new(
            "M2",
            vec![
                ("Alpha".to_owned(), 10.0),
                ("Beta".to_owned(), 6.0),
                ("Gamma".to_owned(), 8.0),
            ],
        ),
    ];
    let options = RichAnimationOptions::new("Colors", Dimensions::new(480, 320))
        .with_sort_by_frame(true)
        .with_colors(vec![
            RgbColor::new(220, 20, 20),
            RgbColor::new(20, 180, 20),
            RgbColor::new(20, 20, 220),
        ])
        .with_frame_duration_ms(500);
    let gif = render_rich_bar_gif(&frames, &options)?;
    let decoded = decode_gif(&gif)?;
    assert_eq!(decoded.frames.len(), 2);

    // Frame 1 sorted order: Beta (green), Gamma (blue), Alpha (red).
    let red0 = dominant_color_mean_x(&decoded.frames[0], 0).ok_or("missing red pixels")?;
    let green0 = dominant_color_mean_x(&decoded.frames[0], 1).ok_or("missing green pixels")?;
    let blue0 = dominant_color_mean_x(&decoded.frames[0], 2).ok_or("missing blue pixels")?;
    assert!(
        green0 < blue0 && blue0 < red0,
        "frame 0 colors/order wrong: red={red0}, green={green0}, blue={blue0}"
    );

    // Frame 2 sorted order: Alpha (red), Gamma (blue), Beta (green).
    let red1 = dominant_color_mean_x(&decoded.frames[1], 0).ok_or("missing red pixels")?;
    let green1 = dominant_color_mean_x(&decoded.frames[1], 1).ok_or("missing green pixels")?;
    let blue1 = dominant_color_mean_x(&decoded.frames[1], 2).ok_or("missing blue pixels")?;
    assert!(
        red1 < blue1 && blue1 < green1,
        "frame 1 colors/order wrong: red={red1}, green={green1}, blue={blue1}"
    );
    Ok(())
}

#[test]
fn rich_labels_total_caption_and_title_layout_options() -> TestResult {
    let frames = vec![
        RichFrame::new(
            "SA3#120",
            vec![("Alpha".to_owned(), 5.0), ("Beta".to_owned(), 2.0)],
        )
        .with_caption("1/2"),
        RichFrame::new(
            "SA3#121",
            vec![("Alpha".to_owned(), 3.0), ("Beta".to_owned(), 7.0)],
        )
        .with_caption("2/2"),
    ];
    let options = RichAnimationOptions::new("Timeline", Dimensions::new(360, 240));
    let default_gif = render_rich_bar_gif(&frames, &options)?;
    assert_eq!(render_rich_bar_gif(&frames, &options)?, default_gif);

    let no_labels = render_rich_bar_gif(&frames, &options.clone().with_show_labels(false))?;
    assert_ne!(default_gif, no_labels);
    assert_eq!(
        render_rich_bar_gif(&frames, &options.clone().with_show_labels(false))?,
        no_labels
    );

    let no_total = render_rich_bar_gif(&frames, &options.clone().with_total_annotation(false))?;
    assert_ne!(default_gif, no_total);

    // With labels hidden the total annotation is still drawn independently.
    let hidden_both = render_rich_bar_gif(
        &frames,
        &options
            .clone()
            .with_show_labels(false)
            .with_total_annotation(false),
    )?;
    assert_ne!(no_labels, hidden_both);
    assert_eq!(
        render_rich_bar_gif(
            &frames,
            &options
                .clone()
                .with_show_labels(false)
                .with_total_annotation(false),
        )?,
        hidden_both
    );

    // Captions form the second title line; rendering without captions differs.
    let uncaptioned: Vec<RichFrame> = frames
        .iter()
        .map(|frame| {
            let mut copy = frame.clone();
            copy.caption = None;
            copy
        })
        .collect();
    assert_ne!(default_gif, render_rich_bar_gif(&uncaptioned, &options)?);

    // A very long two-line title is fitted/truncated without shifting canvas size.
    let long = RichAnimationOptions::new(
        "A deliberately very long timeline title that cannot fit on a narrow canvas without fitting",
        Dimensions::new(320, 200),
    );
    let long_frames = vec![RichFrame::new(
        "Meeting label with a very long caption that also cannot fit on one line",
        vec![("Alpha".to_owned(), 4.0)],
    )
    .with_caption("cumulative through this very long progress caption 123/456")];
    let long_gif = render_rich_bar_gif(&long_frames, &long)?;
    assert_eq!(render_rich_bar_gif(&long_frames, &long)?, long_gif);
    let decoded = decode_gif(&long_gif)?;
    assert_eq!((decoded.width, decoded.height), (320, 200));
    Ok(())
}

#[test]
fn rich_animation_rejects_invalid_input_with_typed_errors() {
    let dims = Dimensions::new(320, 200);
    let options = RichAnimationOptions::new("Timeline", dims);
    assert!(matches!(
        render_rich_bar_gif(&[], &options),
        Err(RenderError::EmptyAnimation)
    ));

    let empty_frame = vec![RichFrame::new("M1", Vec::new())];
    assert!(matches!(
        render_rich_bar_gif(&empty_frame, &options),
        Err(RenderError::EmptyFrame { .. })
    ));
    let empty_secondary =
        vec![RichFrame::new("M1", vec![("A".to_owned(), 1.0)]).with_secondary(Vec::new())];
    assert!(matches!(
        render_rich_bar_gif(&empty_secondary, &options),
        Err(RenderError::EmptyFrame { .. })
    ));

    let non_finite = vec![RichFrame::new("M1", vec![("A".to_owned(), f64::NAN)])];
    assert!(matches!(
        render_rich_bar_gif(&non_finite, &options),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let secondary_non_finite = vec![RichFrame::new("M1", vec![("A".to_owned(), 1.0)])
        .with_secondary(vec![("A".to_owned(), f64::INFINITY)])];
    assert!(matches!(
        render_rich_bar_gif(&secondary_non_finite, &options),
        Err(RenderError::NonFiniteValue { .. })
    ));
    let secondary_huge = vec![RichFrame::new("M1", vec![("A".to_owned(), 1.0)])
        .with_secondary(vec![("A".to_owned(), 1e300)])];
    assert!(matches!(
        render_rich_bar_gif(&secondary_huge, &options),
        Err(RenderError::ValueOutOfRange { .. })
    ));

    let duplicate_primary = vec![RichFrame::new(
        "M1",
        vec![("A".to_owned(), 1.0), ("A".to_owned(), 2.0)],
    )];
    assert!(matches!(
        render_rich_bar_gif(&duplicate_primary, &options),
        Err(RenderError::DuplicateCategory { .. })
    ));
    let duplicate_secondary = vec![RichFrame::new("M1", vec![("A".to_owned(), 1.0)])
        .with_secondary(vec![("A".to_owned(), 1.0), ("A".to_owned(), 2.0)])];
    assert!(matches!(
        render_rich_bar_gif(&duplicate_secondary, &options),
        Err(RenderError::DuplicateCategory { .. })
    ));

    let bad_caption =
        vec![RichFrame::new("M1", vec![("A".to_owned(), 1.0)]).with_caption("line\nbreak")];
    assert!(matches!(
        render_rich_bar_gif(&bad_caption, &options),
        Err(RenderError::InvalidLabel { .. })
    ));
    let bad_title = RichAnimationOptions::new("bad\ntitle", dims);
    let good = vec![RichFrame::new("M1", vec![("A".to_owned(), 1.0)])];
    assert!(matches!(
        render_rich_bar_gif(&good, &bad_title),
        Err(RenderError::InvalidLabel { .. })
    ));

    let zero_duration = options.clone().with_frame_duration_ms(0);
    assert!(matches!(
        render_rich_bar_gif(&good, &zero_duration),
        Err(RenderError::InvalidTiming { .. })
    ));
    let zero_frame_duration =
        vec![RichFrame::new("M1", vec![("A".to_owned(), 1.0)]).with_duration_ms(0)];
    assert!(matches!(
        render_rich_bar_gif(&zero_frame_duration, &options),
        Err(RenderError::InvalidTiming { .. })
    ));
    let huge_hold = options.clone().with_hold_last_ms(1_000_000);
    assert!(matches!(
        render_rich_bar_gif(&good, &huge_hold),
        Err(RenderError::InvalidTiming { .. })
    ));

    let mut too_many_frames = Vec::new();
    for index in 0..=600 {
        too_many_frames.push(RichFrame::new(
            format!("M{index}"),
            vec![("A".to_owned(), 1.0)],
        ));
    }
    assert!(matches!(
        render_rich_bar_gif(&too_many_frames, &options),
        Err(RenderError::TooManyFrames { .. })
    ));
    let too_many_categories = vec![RichFrame::new(
        "M1",
        (0..513)
            .map(|index| (index.to_string(), 1.0))
            .collect::<Vec<_>>(),
    )];
    assert!(matches!(
        render_rich_bar_gif(&too_many_categories, &options),
        Err(RenderError::TooManyCategories { .. })
    ));

    let zero_dims = RichAnimationOptions::new("Timeline", Dimensions::new(0, 200));
    assert!(matches!(
        render_rich_bar_gif(&good, &zero_dims),
        Err(RenderError::InvalidDimensions { .. })
    ));
    let huge_dims = RichAnimationOptions::new("Timeline", Dimensions::new(9000, 200));
    assert!(matches!(
        render_rich_bar_gif(&good, &huge_dims),
        Err(RenderError::DimensionsTooLarge { .. })
    ));
}

#[test]
fn sidecar_number_and_rgb_png_helpers_are_deterministic() -> TestResult {
    assert_eq!(format_sidecar_number(3.0), "3");
    assert_eq!(format_sidecar_number(-0.0), "0");
    assert_eq!(format_sidecar_number(1.25), "1.25");
    assert_eq!(format_sidecar_number(0.0004), "0");
    assert_eq!(format_sidecar_number(f64::NAN), "NaN");

    let pixels = vec![255u8, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
    let dims = Dimensions::new(2, 2);
    let png_a = encode_rgb_png(&pixels, dims)?;
    let png_b = encode_rgb_png(&pixels, dims)?;
    assert_eq!(png_a, png_b);
    assert_eq!(&png_a[..8], b"\x89PNG\r\n\x1a\n");
    let decoded = decode_png(&png_a)?;
    assert_eq!((decoded.width, decoded.height), (2, 2));
    assert_eq!(decoded.rgb, pixels);
    assert!(matches!(
        encode_rgb_png(&pixels[..3], dims),
        Err(RenderError::InvalidDimensions { .. })
    ));
    Ok(())
}
