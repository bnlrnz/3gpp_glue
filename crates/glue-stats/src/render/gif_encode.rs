//! Deterministic GIF encoding for arbitrary RGB frames.
//!
//! All frames share one deterministic global 256-colour palette quantised by
//! median cut over a 5-bit RGB histogram. Frames must have identical pixel
//! dimensions; there is no palette churn or per-frame optimalisation. Delays
//! are provided in milliseconds and rounded up to GIF centiseconds.

use std::borrow::Cow;

use super::animation::{GIF_MAX_CENTISECOND_DELAY, MAX_ANIMATION_FRAMES};
use super::canvas::RgbImage;
use super::{Dimensions, RenderError, RgbColor};

/// One RGB frame of a deterministic GIF animation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GifFrame {
    /// Full-canvas RGB frame; all frames in one GIF must have the same size.
    pub image: RgbImage,
    /// Frame delay in milliseconds (rounded up to 10 ms GIF centiseconds).
    pub delay_ms: u32,
}

impl GifFrame {
    pub fn new(image: RgbImage, delay_ms: u32) -> Self {
        Self { image, delay_ms }
    }
}

/// Encodes arbitrary RGB frames as a deterministic GIF89a animation.
///
/// Requirements and validation:
/// - `frames` must be non-empty and at most [`MAX_ANIMATION_FRAMES`].
/// - every frame must have the same non-zero bounded dimensions; frames with
///   different sizes are rejected with [`RenderError::MismatchedFrameDimensions`]
///   (compose/normalise panels before encoding if sizes differ).
/// - every `delay_ms` must be positive and map to at most `u16::MAX`
///   centiseconds (rounded up), consistent with the legacy animation timing.
/// - `loop_forever` emits a `NETSCAPE2.0` infinite repeat extension when true
///   and a finite repeat count of zero when false.
pub fn encode_rgb_gif(frames: &[GifFrame], loop_forever: bool) -> Result<Vec<u8>, RenderError> {
    if frames.is_empty() {
        return Err(RenderError::EmptyAnimation);
    }
    if frames.len() > MAX_ANIMATION_FRAMES {
        return Err(RenderError::TooManyFrames {
            count: frames.len(),
            max: MAX_ANIMATION_FRAMES,
        });
    }

    let first = &frames[0].image;
    first.validate()?;
    let dimensions = first.dimensions();
    let mut delay_cs = Vec::with_capacity(frames.len());
    for (index, frame) in frames.iter().enumerate() {
        let image = &frame.image;
        image.validate()?;
        if image.width != dimensions.width_px || image.height != dimensions.height_px {
            return Err(RenderError::MismatchedFrameDimensions {
                frame: index,
                expected_width: dimensions.width_px,
                expected_height: dimensions.height_px,
                width: image.width,
                height: image.height,
            });
        }
        delay_cs.push(delay_ms_to_centiseconds(index, frame.delay_ms)?);
    }

    encode_gif_frames_cow(frames.len(), dimensions, &delay_cs, loop_forever, |index| {
        Ok(Cow::Borrowed(frames[index].image.pixels.as_slice()))
    })
}

/// Converts a millisecond delay to GIF centiseconds with ceiling rounding.
pub(crate) fn delay_ms_to_centiseconds(index: usize, delay_ms: u32) -> Result<u16, RenderError> {
    if delay_ms == 0 {
        return Err(RenderError::InvalidTiming {
            reason: format!("frame {index} delay must be positive"),
        });
    }
    let centiseconds = u64::from(delay_ms).div_ceil(10);
    if centiseconds > u64::from(GIF_MAX_CENTISECOND_DELAY) {
        return Err(RenderError::InvalidTiming {
            reason: format!(
                "frame {index} delay {delay_ms}ms exceeds the GIF limit of {}ms",
                u64::from(GIF_MAX_CENTISECOND_DELAY) * 10
            ),
        });
    }
    Ok(centiseconds as u16)
}

/// Shared two-pass deterministic GIF encoder. The closure supplies RGB8
/// buffers either owned (re-rendered each pass) or borrowed (pre-rendered
/// frames), keeping the quantiser and encoder identical across callers.
pub(crate) fn encode_gif_frames_cow<'a, F>(
    frame_count: usize,
    dimensions: Dimensions,
    delay_cs: &[u16],
    loop_forever: bool,
    mut render_frame: F,
) -> Result<Vec<u8>, RenderError>
where
    F: FnMut(usize) -> Result<Cow<'a, [u8]>, RenderError>,
{
    dimensions.validate()?;
    if delay_cs.len() != frame_count {
        return Err(RenderError::InvalidTiming {
            reason: "internal GIF delay count does not match frame count".to_owned(),
        });
    }
    let width = dimensions.width_px;
    let height = dimensions.height_px;
    let expected_bytes =
        usize::try_from(u64::from(width) * u64::from(height) * 3).map_err(|_| {
            RenderError::InvalidDimensions {
                width,
                height,
                reason: "RGB buffer size overflow",
            }
        })?;

    // First pass: accumulate a 5-bit RGB histogram over all rendered frames.
    // Only the histogram is retained, keeping memory bounded to one RGB frame.
    let mut histogram = vec![HistBin::default(); 32 * 32 * 32];
    for frame_idx in 0..frame_count {
        let rgb = render_frame(frame_idx)?;
        if rgb.len() != expected_bytes {
            return Err(RenderError::InvalidDimensions {
                width,
                height,
                reason: "RGB frame length does not match dimensions and channels",
            });
        }
        accumulate_histogram(&rgb, &mut histogram);
    }
    let (palette, lookup) = build_palette_and_lookup(&histogram);
    if palette.is_empty() {
        return Err(RenderError::Drawing(
            "animation produced no pixels to quantise".to_owned(),
        ));
    }
    let mut palette_bytes = Vec::with_capacity(palette.len() * 3);
    for color in &palette {
        palette_bytes.extend_from_slice(&[color.r, color.g, color.b]);
    }

    // Second pass: encode indexed frames with the global palette.
    let mut out = Vec::new();
    {
        let mut encoder = gif::Encoder::new(
            &mut out,
            u16::try_from(width).map_err(|_| RenderError::InvalidDimensions {
                width,
                height,
                reason: "width exceeds GIF limit",
            })?,
            u16::try_from(height).map_err(|_| RenderError::InvalidDimensions {
                width,
                height,
                reason: "height exceeds GIF limit",
            })?,
            &palette_bytes,
        )?;
        encoder.set_repeat(if loop_forever {
            gif::Repeat::Infinite
        } else {
            gif::Repeat::Finite(0)
        })?;
        for (frame_idx, &delay) in delay_cs.iter().enumerate() {
            let rgb = render_frame(frame_idx)?;
            if rgb.len() != expected_bytes {
                return Err(RenderError::InvalidDimensions {
                    width,
                    height,
                    reason: "RGB frame length does not match dimensions and channels",
                });
            }
            let indexed = map_to_palette(&rgb, &lookup);
            let mut gif_frame =
                gif::Frame::from_indexed_pixels(width as u16, height as u16, indexed, None);
            gif_frame.delay = delay;
            gif_frame.dispose = gif::DisposalMethod::Keep;
            encoder.write_frame(&gif_frame)?;
        }
    }

    Ok(out)
}

#[derive(Debug, Clone, Copy, Default)]
struct HistBin {
    count: u64,
    r_sum: u64,
    g_sum: u64,
    b_sum: u64,
}

fn bin_key(r: u8, g: u8, b: u8) -> usize {
    (usize::from(r >> 3) << 10) | (usize::from(g >> 3) << 5) | usize::from(b >> 3)
}

fn accumulate_histogram(rgb: &[u8], histogram: &mut [HistBin]) {
    for pixel in rgb.as_chunks::<3>().0 {
        let key = bin_key(pixel[0], pixel[1], pixel[2]);
        let bin = &mut histogram[key];
        bin.count += 1;
        bin.r_sum += u64::from(pixel[0]);
        bin.g_sum += u64::from(pixel[1]);
        bin.b_sum += u64::from(pixel[2]);
    }
}

#[derive(Debug, Clone)]
struct ColorEntry {
    key: usize,
    count: u64,
    r_sum: u64,
    g_sum: u64,
    b_sum: u64,
    r: u8,
    g: u8,
    b: u8,
}

impl ColorEntry {
    fn channel(&self, channel: usize) -> u8 {
        match channel {
            0 => self.r,
            1 => self.g,
            _ => self.b,
        }
    }
}

fn build_palette_and_lookup(histogram: &[HistBin]) -> (Vec<RgbColor>, Vec<u8>) {
    let mut entries = Vec::new();
    for (key, bin) in histogram.iter().enumerate() {
        if bin.count == 0 {
            continue;
        }
        let r = ((bin.r_sum + bin.count / 2) / bin.count).min(255) as u8;
        let g = ((bin.g_sum + bin.count / 2) / bin.count).min(255) as u8;
        let b = ((bin.b_sum + bin.count / 2) / bin.count).min(255) as u8;
        entries.push(ColorEntry {
            key,
            count: bin.count,
            r_sum: bin.r_sum,
            g_sum: bin.g_sum,
            b_sum: bin.b_sum,
            r,
            g,
            b,
        });
    }

    let palette = median_cut(entries, 256);
    let mut lookup = vec![0u8; 32 * 32 * 32];
    for (key, bin) in histogram.iter().enumerate() {
        if bin.count == 0 {
            continue;
        }
        let r = ((bin.r_sum + bin.count / 2) / bin.count).min(255) as i64;
        let g = ((bin.g_sum + bin.count / 2) / bin.count).min(255) as i64;
        let b = ((bin.b_sum + bin.count / 2) / bin.count).min(255) as i64;
        let mut best_index = 0usize;
        let mut best_distance = i64::MAX;
        for (index, color) in palette.iter().enumerate() {
            let dr = r - i64::from(color.r);
            let dg = g - i64::from(color.g);
            let db = b - i64::from(color.b);
            let distance = dr * dr + dg * dg + db * db;
            if distance < best_distance {
                best_distance = distance;
                best_index = index;
            }
        }
        lookup[key] = best_index as u8;
    }
    (palette, lookup)
}

fn median_cut(entries: Vec<ColorEntry>, max_colors: usize) -> Vec<RgbColor> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut boxes: Vec<Vec<ColorEntry>> = vec![entries];
    while boxes.len() < max_colors {
        let mut candidate: Option<(usize, usize, u8)> = None;
        for (index, color_box) in boxes.iter().enumerate() {
            if color_box.len() < 2 {
                continue;
            }
            let (channel, range) = widest_channel(color_box);
            if range == 0 {
                continue;
            }
            let better = match candidate {
                None => true,
                Some((_, best_channel, best_range)) => {
                    range > best_range || (range == best_range && channel < best_channel)
                }
            };
            if better {
                candidate = Some((index, channel, range));
            }
        }
        let Some((box_index, channel, _)) = candidate else {
            break;
        };
        let mut color_box = boxes.remove(box_index);
        color_box.sort_by(|a, b| {
            a.channel(channel)
                .cmp(&b.channel(channel))
                .then_with(|| a.r.cmp(&b.r))
                .then_with(|| a.g.cmp(&b.g))
                .then_with(|| a.b.cmp(&b.b))
                .then_with(|| a.key.cmp(&b.key))
        });
        let total_weight: u64 = color_box.iter().map(|entry| entry.count).sum();
        let half = total_weight / 2;
        let mut cumulative = 0u64;
        let mut split = 1usize;
        for (index, entry) in color_box.iter().enumerate() {
            cumulative += entry.count;
            if cumulative > half {
                split = index + 1;
                break;
            }
        }
        if split >= color_box.len() {
            split = color_box.len() - 1;
        }
        if split == 0 {
            split = 1;
        }
        let right = color_box.split_off(split);
        boxes.insert(box_index, right);
        boxes.insert(box_index, color_box);
    }

    boxes
        .into_iter()
        .map(|color_box| {
            let mut count = 0u64;
            let mut r_sum = 0u64;
            let mut g_sum = 0u64;
            let mut b_sum = 0u64;
            for entry in &color_box {
                count += entry.count;
                r_sum += entry.r_sum;
                g_sum += entry.g_sum;
                b_sum += entry.b_sum;
            }
            let r = ((r_sum + count / 2) / count).min(255) as u8;
            let g = ((g_sum + count / 2) / count).min(255) as u8;
            let b = ((b_sum + count / 2) / count).min(255) as u8;
            RgbColor::new(r, g, b)
        })
        .collect()
}

fn widest_channel(color_box: &[ColorEntry]) -> (usize, u8) {
    let mut min = [255u8; 3];
    let mut max = [0u8; 3];
    for entry in color_box {
        let values = [entry.r, entry.g, entry.b];
        for channel in 0..3 {
            min[channel] = min[channel].min(values[channel]);
            max[channel] = max[channel].max(values[channel]);
        }
    }
    let mut best_channel = 0usize;
    let mut best_range = 0u8;
    for channel in 0..3 {
        let range = max[channel] - min[channel];
        if range > best_range {
            best_range = range;
            best_channel = channel;
        }
    }
    (best_channel, best_range)
}

fn map_to_palette(rgb: &[u8], lookup: &[u8]) -> Vec<u8> {
    let mut indexed = Vec::with_capacity(rgb.len() / 3);
    for pixel in rgb.as_chunks::<3>().0 {
        let key = bin_key(pixel[0], pixel[1], pixel[2]);
        indexed.push(lookup[key]);
    }
    indexed
}
