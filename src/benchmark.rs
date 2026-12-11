use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::decoder::FfmpegDecoder;
use crate::playback::dimensions_for_width;
use crate::probe::VideoInfo;
use crate::render::FrameRenderer;

pub fn run(
    input: &Path,
    info: &VideoInfo,
    width: u16,
    charset: &[u8],
    invert: bool,
    contrast_stretch: bool,
    crop: Option<crate::geometry::CropRect>,
) -> Result<()> {
    let display_aspect = crop
        .map(|crop| {
            crop.display_aspect(
                info.display_aspect,
                (info.raw_oriented_width, info.raw_oriented_height),
            )
        })
        .unwrap_or(info.display_aspect);
    let (width, height) = dimensions_for_width(display_aspect, width)?;
    let mut decoder = FfmpegDecoder::new(input, info, width, height, None, crop)?;
    let mut renderer = FrameRenderer::default();
    let mut frames = 0u64;
    let mut checksum = 0u64;
    let mut decode_time = Duration::ZERO;
    let mut render_time = Duration::ZERO;
    let overall_start = Instant::now();

    loop {
        let decode_start = Instant::now();
        let pixels = decoder.next_frame()?;
        decode_time += decode_start.elapsed();
        let Some(pixels) = pixels else {
            break;
        };

        let render_start = Instant::now();
        let cells = renderer.render(pixels, info.has_alpha, charset, invert, contrast_stretch);
        checksum = cells.iter().fold(checksum, |sum, &cell| {
            sum.wrapping_mul(31).wrapping_add(u64::from(cell))
        });
        render_time += render_start.elapsed();
        frames += 1;
    }

    let elapsed = overall_start.elapsed();
    let elapsed_seconds = elapsed.as_secs_f64().max(f64::MIN_POSITIVE);
    println!(
        "benchmark width={width} height={height} frames={frames} decode_ms={:.3} render_ms={:.3} elapsed_ms={:.3} frames_per_second={:.2} checksum={checksum}",
        decode_time.as_secs_f64() * 1000.0,
        render_time.as_secs_f64() * 1000.0,
        elapsed.as_secs_f64() * 1000.0,
        frames as f64 / elapsed_seconds,
    );
    Ok(())
}
