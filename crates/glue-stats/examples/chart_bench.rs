//! S2-12 rendering spike benchmark: static PNG and animated GIF timing,
//! dimensions, byte sizes and determinism. Run with:
//!
//! `cargo run --release -p glue-stats --example chart_bench`

use std::time::Instant;

use glue_stats::render::animation::AnimationOptions;
use glue_stats::render::chart::Dimensions;
use glue_stats::{
    render_bar_gif, render_static_bar_png, AnimationFrame, ChartSpec, DEFAULT_DPI,
    DEFAULT_FIGSIZE_IN, STATIC_DPI,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let categories: Vec<(String, f64)> = vec![
        ("Spec 33.501".to_owned(), 42.0),
        ("Spec 33.128".to_owned(), 31.0),
        ("Spec 33.220".to_owned(), 27.0),
        ("Spec 33.328".to_owned(), 19.0),
        ("Spec 33.511".to_owned(), 12.0),
        ("Spec 33.117".to_owned(), 8.0),
        ("Spec 33.310".to_owned(), 5.0),
        ("Spec 33.401".to_owned(), 3.0),
    ];
    let spec = ChartSpec::new("Contributions by specification", categories.clone())
        .with_y_label("Contributions")
        .with_x_label("3GPP Specifications");

    let default_dimensions = Dimensions::from_figsize(DEFAULT_FIGSIZE_IN, DEFAULT_DPI)?;
    println!(
        "default dimensions: {}x{} ({}x{} in @ {} dpi)",
        default_dimensions.width_px,
        default_dimensions.height_px,
        DEFAULT_FIGSIZE_IN.0,
        DEFAULT_FIGSIZE_IN.1,
        DEFAULT_DPI
    );
    println!("rss before: {}", rss_summary());

    let started = Instant::now();
    let png_a = render_static_bar_png(
        &spec,
        default_dimensions.width_px,
        default_dimensions.height_px,
    )?;
    let static_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let png_b = render_static_bar_png(
        &spec,
        default_dimensions.width_px,
        default_dimensions.height_px,
    )?;
    let static_repeat_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (png_w, png_h) = png_dimensions(&png_a)?;
    println!(
        "static 120dpi: {}x{} bytes={} render_ms={:.2} repeat_ms={:.2} deterministic={}",
        png_w,
        png_h,
        png_a.len(),
        static_ms,
        static_repeat_ms,
        png_a == png_b
    );

    let static_dimensions = Dimensions::from_figsize(DEFAULT_FIGSIZE_IN, STATIC_DPI)?;
    let started = Instant::now();
    let png_300 = render_static_bar_png(
        &spec,
        static_dimensions.width_px,
        static_dimensions.height_px,
    )?;
    let static_300_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (png_w, png_h) = png_dimensions(&png_300)?;
    println!(
        "static 300dpi: {}x{} bytes={} render_ms={:.2}",
        png_w,
        png_h,
        png_300.len(),
        static_300_ms
    );

    let frames: Vec<AnimationFrame> = (0..6)
        .map(|step| {
            let factor = (step + 1) as f64;
            AnimationFrame::new(
                format!("SA3#{}", 120 + step),
                categories
                    .iter()
                    .enumerate()
                    .map(|(index, (category, value))| {
                        (
                            category.clone(),
                            ((value * factor / 2.0).round() + index as f64),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    let animation_dimensions = Dimensions::from_figsize((6.0, 3.5), DEFAULT_DPI)?;
    let mut options = AnimationOptions::new("Contributions over time", animation_dimensions)
        .with_y_label("Contributions")
        .with_frame_duration_ms(500)
        .with_hold_first_ms(250)
        .with_hold_last_ms(1500);
    options.colors.clear();

    let started = Instant::now();
    let gif_a = render_bar_gif(&frames, &options)?;
    let gif_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let gif_b = render_bar_gif(&frames, &options)?;
    let gif_repeat_ms = started.elapsed().as_secs_f64() * 1000.0;
    let gif_info = gif_info(&gif_a)?;
    println!(
        "gif: {}x{} frames={} delays_cs={:?} repeat={:?} bytes={} render_ms={:.2} repeat_ms={:.2} deterministic={}",
        gif_info.width,
        gif_info.height,
        gif_info.frames,
        gif_info.delays,
        gif_info.repeat,
        gif_a.len(),
        gif_ms,
        gif_repeat_ms,
        gif_a == gif_b
    );
    println!("rss after: {}", rss_summary());
    Ok(())
}

fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), Box<dyn std::error::Error>> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let reader = decoder.read_info()?;
    let (width, height) = reader.info().size();
    Ok((width, height))
}

struct GifInfo {
    width: u16,
    height: u16,
    frames: usize,
    delays: Vec<u16>,
    repeat: gif::Repeat,
}

fn gif_info(bytes: &[u8]) -> Result<GifInfo, Box<dyn std::error::Error>> {
    let mut decoder = gif::DecodeOptions::new();
    decoder.set_color_output(gif::ColorOutput::Indexed);
    let mut decoder = decoder.read_info(std::io::Cursor::new(bytes))?;
    let width = decoder.width();
    let height = decoder.height();
    let mut delays = Vec::new();
    while let Some(frame) = decoder.read_next_frame()? {
        delays.push(frame.delay);
    }
    Ok(GifInfo {
        width,
        height,
        frames: delays.len(),
        delays,
        repeat: decoder.repeat(),
    })
}

fn rss_summary() -> String {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return "unavailable".to_owned();
    };
    let wanted = ["VmRSS:", "VmHWM:"];
    let mut parts = Vec::new();
    for line in status.lines() {
        if wanted.iter().any(|prefix| line.starts_with(prefix)) {
            parts.push(line.split_whitespace().collect::<Vec<_>>().join(" "));
        }
    }
    if parts.is_empty() {
        "unavailable".to_owned()
    } else {
        parts.join(", ")
    }
}
