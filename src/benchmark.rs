use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::decoder::FfmpegDecoder;
use crate::playback::dimensions_for_width;
use crate::probe::VideoInfo;
use crate::raster::{FontRasterizer, CELL_PIXEL_HEIGHT, CELL_PIXEL_WIDTH};
use crate::render::{
    self, ColorFit, ColorReconstruction, ColorStyle, ContrastMode, Dither, FrameRenderer, GlyphFit,
    GlyphMode, GlyphSearch, Quality, RasterPaint, ToneCell,
};

#[allow(clippy::too_many_arguments)]
pub fn run(
    input: &Path,
    info: &VideoInfo,
    width: u16,
    charset: &[u8],
    invert: bool,
    quality: Quality,
    glyph_mode: GlyphMode,
    braille_threshold: render::BrailleThreshold,
    dither: Dither,
    contrast: ContrastMode,
    gray: bool,
    color: bool,
    color_fit: ColorFit,
    color_style: ColorStyle,
    serialize_ansi: bool,
    paint_raster: bool,
    glyph_search: GlyphSearch,
    glyph_fit: GlyphFit,
    color_reconstruction: ColorReconstruction,
    ascii_readability: f32,
    raster_paint: RasterPaint,
    reuse_static: bool,
    temporal_stability: bool,
    scaler: crate::export_options::Scaler,
    exposure: f32,
    saturation: f32,
    gamma: f32,
    hwaccel: crate::export_options::HwAccel,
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
    let (factor_x, factor_y) = if glyph_mode == GlyphMode::Braille {
        (2, 4)
    } else {
        let (x, y) = quality.sample_factor();
        (x as u16, y as u16)
    };
    let sample_width = width
        .checked_mul(factor_x)
        .ok_or_else(|| anyhow::anyhow!("benchmark width overflow"))?;
    let sample_height = height
        .checked_mul(factor_y)
        .ok_or_else(|| anyhow::anyhow!("benchmark height overflow"))?;
    let mut decoder = FfmpegDecoder::new(
        input,
        info,
        sample_width,
        sample_height,
        None,
        crop,
        scaler,
        hwaccel,
    )?;
    let mut renderer = FrameRenderer::default();
    let canvas_width = u32::from(width)
        .checked_mul(CELL_PIXEL_WIDTH)
        .ok_or_else(|| anyhow::anyhow!("benchmark canvas width overflow"))?;
    let canvas_height = u32::from(height)
        .checked_mul(CELL_PIXEL_HEIGHT)
        .ok_or_else(|| anyhow::anyhow!("benchmark canvas height overflow"))?;
    let mut rasterizer = FontRasterizer::new(
        width,
        height,
        charset,
        canvas_width,
        canvas_height,
        quality,
        (0, 0, canvas_width, canvas_height),
        color_fit,
    )?;
    rasterizer.set_color_style(color_style);
    rasterizer.set_braille_threshold(braille_threshold);
    rasterizer.set_glyph_search(glyph_search);
    rasterizer.set_glyph_fit(glyph_fit);
    rasterizer.set_color_reconstruction(color_reconstruction, ascii_readability);
    rasterizer.set_raster_paint(raster_paint);
    rasterizer.set_reuse_static(reuse_static);
    rasterizer.set_temporal_stability(temporal_stability);
    rasterizer.set_color_grade(
        exposure,
        saturation,
        gamma,
        info.render_color_transfer(),
        info.render_color_primaries(),
    );
    rasterizer.set_frame_rate(info.nominal_fps);
    let mut tones = Vec::<ToneCell>::with_capacity(usize::from(width) * usize::from(height));
    let mut previous_tones =
        Vec::<ToneCell>::with_capacity(usize::from(width) * usize::from(height));
    let mut cells = Vec::new();
    let mut colors = Vec::new();
    let mut ansi = Vec::new();
    let mut ansi_full = Vec::new();
    let mut frames = 0u64;
    let mut checksum = 0u64;
    let mut raster_checksum = 0u64;
    let mut raster_cells_painted = 0u64;
    let mut raster_cleared_bytes = 0u64;
    let mut decode_time = Duration::ZERO;
    let mut render_time = Duration::ZERO;
    let mut ansi_time = Duration::ZERO;
    let mut raster_time = Duration::ZERO;
    let mut render_samples = Vec::new();
    let mut raster_samples = Vec::new();
    let mut ansi_bytes = 0u64;
    let mut candidate_evaluations = 0u64;
    let mut fit_sample_terms = 0u64;
    let mut reused_cells = 0u64;
    let overall_start = Instant::now();

    loop {
        let decode_start = Instant::now();
        let pixels = decoder.next_frame()?;
        decode_time += decode_start.elapsed();
        let Some(pixels) = pixels else {
            break;
        };

        let render_start = Instant::now();
        crate::playback::render_frame(
            pixels,
            info.has_alpha,
            sample_width,
            sample_height,
            charset,
            invert,
            gray,
            quality,
            glyph_mode,
            dither,
            contrast,
            &mut renderer,
            &mut rasterizer,
            &mut cells,
            &mut colors,
            &mut tones,
        )?;
        candidate_evaluations =
            candidate_evaluations.saturating_add(rasterizer.last_candidate_evaluations());
        fit_sample_terms = fit_sample_terms.saturating_add(rasterizer.last_fit_sample_terms());
        reused_cells = reused_cells.saturating_add(rasterizer.last_reused_cells());
        let elapsed = render_start.elapsed();
        render_time += elapsed;
        render_samples.push(elapsed.as_micros().min(u128::from(u64::MAX)) as u64);
        checksum = tones.iter().fold(checksum, |sum, tone| {
            let sum = sum.wrapping_mul(31).wrapping_add(u64::from(tone.glyph));
            tone.foreground
                .iter()
                .chain(tone.background.iter().flatten())
                .fold(sum, |sum, value| {
                    sum.wrapping_mul(31).wrapping_add(u64::from(*value))
                })
        });
        if paint_raster {
            let raster_start = Instant::now();
            let rgb = rasterizer.paint_tones(&tones)?;
            let elapsed = raster_start.elapsed();
            raster_time += elapsed;
            raster_samples.push(elapsed.as_micros().min(u128::from(u64::MAX)) as u64);
            // Hashing is benchmark bookkeeping, kept outside the raster paint stage.
            raster_checksum = rgb.iter().fold(raster_checksum, |sum, value| {
                sum.wrapping_mul(31).wrapping_add(u64::from(*value))
            });
            raster_cells_painted =
                raster_cells_painted.saturating_add(rasterizer.last_raster_cells_painted());
            raster_cleared_bytes =
                raster_cleared_bytes.saturating_add(rasterizer.last_raster_cleared_bytes());
        }
        if serialize_ansi {
            let ansi_start = Instant::now();
            render::append_terminal_diff_tones(
                &previous_tones,
                &tones,
                width,
                height,
                color || gray,
                &mut ansi,
                &mut ansi_full,
            );
            ansi_time += ansi_start.elapsed();
            ansi_bytes = ansi_bytes.saturating_add(ansi.len() as u64);
            previous_tones.clone_from(&tones);
        }
        frames += 1;
    }

    let elapsed = overall_start.elapsed();
    let elapsed_seconds = elapsed.as_secs_f64().max(f64::MIN_POSITIVE);
    render_samples.sort_unstable();
    raster_samples.sort_unstable();
    let percentile = |samples: &[u64], percentile: usize| {
        samples
            .get(
                (samples.len().saturating_mul(percentile).saturating_add(99) / 100)
                    .saturating_sub(1),
            )
            .copied()
            .unwrap_or(0)
    };
    println!(
        "benchmark width={width} height={height} canvas_width={canvas_width} canvas_height={canvas_height} quality={quality:?} glyph_mode={glyph_mode:?} braille_threshold={braille_threshold:?} glyph_search={glyph_search:?} glyph_fit={glyph_fit:?} color_reconstruction={color_reconstruction:?} ascii_readability={ascii_readability:.3} raster_paint={raster_paint:?} reuse_static={reuse_static} temporal_stability={temporal_stability} color_management={:?} color_assumptions={} contrast={contrast:?} gray={gray} dither={dither:?} color_fit={color_fit:?} frames={frames} requested_fps={:.3} effective_fps={:.2} submitted={frames} dropped=0 ansi_enabled={serialize_ansi} bytes={ansi_bytes} decode_ms={:.3} render_ms={:.3} render_p50_ms={:.3} render_p95_ms={:.3} render_p99_ms={:.3} raster_enabled={paint_raster} raster_ms={:.3} raster_p95_ms={:.3} raster_checksum={raster_checksum} raster_cells_painted={raster_cells_painted} raster_cleared_bytes={raster_cleared_bytes} ansi_serialize_ms={:.3} candidate_evaluations={candidate_evaluations} fit_sample_terms={fit_sample_terms} reused_cells={reused_cells} elapsed_ms={:.3} checksum={checksum}",
        info.color_management,
        info.render_color_assumptions(),
        info.nominal_fps,
        frames as f64 / elapsed_seconds,
        decode_time.as_secs_f64() * 1000.0,
        render_time.as_secs_f64() * 1000.0,
        percentile(&render_samples, 50) as f64 / 1000.0,
        percentile(&render_samples, 95) as f64 / 1000.0,
        percentile(&render_samples, 99) as f64 / 1000.0,
        raster_time.as_secs_f64() * 1000.0,
        percentile(&raster_samples, 95) as f64 / 1000.0,
        ansi_time.as_secs_f64() * 1000.0,
        elapsed.as_secs_f64() * 1000.0,
    );
    Ok(())
}
