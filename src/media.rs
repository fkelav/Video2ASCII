use std::io::Write;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tempfile::{Builder as TempFileBuilder, NamedTempFile};

use anyhow::{anyhow, bail, Context, Result};

use crate::decoder::{FfmpegDecoder, FrameReadAhead};
use crate::export_options::{
    ColorManagement, Encoder, ExportOptions, ExportPipeline, GifPalette, Resolution,
};
use crate::geometry::Geometry;
use crate::output_file::{create_sibling_temp, publish_without_overwrite};
use crate::playback::dimensions_for_width;
use crate::probe::VideoInfo;
use crate::progress::ProgressReporter;
use crate::raster::FontRasterizer;
use crate::render::FrameRenderer;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Gif,
    Mp4,
    Mkv,
}

fn resolve_canvas(
    resolution: Option<Resolution>,
    format: OutputFormat,
    source_canvas: (u32, u32),
    display_aspect: f64,
) -> Result<(u32, u32)> {
    match resolution {
        Some(Resolution::Source) => Ok(source_canvas),
        Some(Resolution::ShortEdge(short_edge)) => {
            Geometry::short_edge_canvas(display_aspect, short_edge)
        }
        Some(Resolution::Explicit(width, height)) => Ok((width, height)),
        None if matches!(format, OutputFormat::Mp4 | OutputFormat::Mkv)
            && source_canvas.0.min(source_canvas.1) < 1080 =>
        {
            Geometry::short_edge_canvas(display_aspect, 1080)
        }
        None => Ok(source_canvas),
    }
}

const MAX_GIF_SPOOL_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ASYNC_RGB_BYTES: usize = 64 * 1024 * 1024;
const AUTO_ASYNC_MAX_PIXELS: u64 = 1_000_000;
const MAX_OPENH264_BITRATE_KBPS: u64 = 20_000;

fn open_h264_bitrate(
    width: u32,
    height: u32,
    fps: f64,
    quality: crate::render::Quality,
    encoder_quality: Option<u8>,
) -> String {
    let base_kbps: u64 = match quality {
        crate::render::Quality::Classic => 1_200,
        crate::render::Quality::Balanced => 1_800,
        crate::render::Quality::Detail => 2_600,
    };
    let pixel_rate = f64::from(width) * f64::from(height) * fps;
    let scale = (pixel_rate / (1280.0 * 720.0 * 15.0)).max(1.0);
    let quality_scale = encoder_quality.map_or(1.0, |requested| {
        let default_qp = match quality {
            crate::render::Quality::Classic => 23.0,
            crate::render::Quality::Balanced => 20.0,
            crate::render::Quality::Detail => 17.0,
        };
        2.0_f64.powf((default_qp - f64::from(requested)) / 6.0)
    });
    let bitrate = (base_kbps as f64 * scale * quality_scale)
        .round()
        .clamp(base_kbps as f64, MAX_OPENH264_BITRATE_KBPS as f64) as u64;
    format!("{bitrate}k")
}

fn async_rgb_buffer_count(frame_bytes: usize) -> usize {
    if frame_bytes == 0 {
        return 0;
    }
    let budget_count = MAX_ASYNC_RGB_BYTES.checked_div(frame_bytes).unwrap_or(0);
    let cpu_count = available_parallelism();
    budget_count.min(cpu_count.max(2).min(3))
}

fn auto_pipeline_enabled(pixel_count: u64, buffer_count: usize, parallelism: usize) -> bool {
    pixel_count < AUTO_ASYNC_MAX_PIXELS && buffer_count >= 2 && parallelism >= 2
}

fn available_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
}

fn scale_bitrate(bitrate: &str, multiplier: f64) -> String {
    let (digits, suffix) = bitrate.split_at(bitrate.len().saturating_sub(1));
    let kbps = digits.parse::<f64>().unwrap_or(1_800.0);
    let scaled = (kbps * multiplier)
        .round()
        .clamp(100.0, MAX_OPENH264_BITRATE_KBPS as f64) as u64;
    format!("{scaled}{suffix}")
}

#[derive(Clone, Copy, Debug)]
enum VideoEncoder {
    Libx264,
    Libopenh264,
    Mpeg4,
    Nvenc,
    Qsv,
    Vaapi,
    Amf,
    VideoToolbox,
}

impl VideoEncoder {
    fn name(self) -> &'static str {
        match self {
            Self::Libx264 => "libx264",
            Self::Libopenh264 => "libopenh264",
            Self::Mpeg4 => "mpeg4",
            Self::Nvenc => "h264_nvenc",
            Self::Qsv => "h264_qsv",
            Self::Vaapi => "h264_vaapi",
            Self::Amf => "h264_amf",
            Self::VideoToolbox => "h264_videotoolbox",
        }
    }
}

pub fn export(
    input: &Path,
    output: &Path,
    info: &VideoInfo,
    options: ExportOptions<'_>,
) -> Result<()> {
    let export_start = Instant::now();
    let ExportOptions {
        width: requested_width,
        fps,
        pipeline,
        charset,
        invert,
        gray,
        contrast,
        color_fit,
        color_reconstruction,
        ascii_readability,
        color_style,
        glyph_search,
        glyph_fit,
        raster_paint,
        reuse_static,
        temporal_stability,
        scaler,
        encoder_preset,
        encoder_quality,
        encoder,
        chroma,
        hwaccel,
        exposure,
        saturation,
        gamma,
        export_cell_aspect,
        resolution,
        quality,
        crop,
        dither,
        gif_palette,
        glyph_mode,
        braille_threshold,
        ..
    } = options;
    let format = output_format(output)?;
    if !matches!(format, OutputFormat::Mp4) {
        if chroma == crate::export_options::Chroma::Yuv444 {
            bail!("--chroma 444 applies only to MP4 output");
        }
        if encoder_quality.is_some() {
            bail!("--encoder-quality applies only to MP4 output");
        }
        if format == OutputFormat::Mkv && encoder != Encoder::Auto {
            bail!("--encoder applies only to MP4 output; .mkv uses lossless FFV1");
        }
    }
    if output.exists() {
        bail!(
            "output already exists; refusing to overwrite {}",
            output.display()
        );
    }
    let display_aspect = crop
        .map(|crop| {
            crop.display_aspect(
                info.display_aspect,
                (info.raw_oriented_width, info.raw_oriented_height),
            )
        })
        .unwrap_or(info.display_aspect);
    let source_canvas = if let Some(crop) = crop {
        Geometry::source_canvas(
            (f64::from(crop.height) * display_aspect).round() as u32,
            crop.height,
        )
    } else {
        Geometry::source_canvas(info.display_width, info.display_height)
    };
    let canvas = resolve_canvas(resolution, format, source_canvas, display_aspect)?;
    let geometry = if let Some(width) = requested_width {
        let (cell_width, _) = dimensions_for_width(display_aspect, width)?;
        Geometry::from_source(display_aspect, cell_width, canvas)?
            .with_columns_and_cell_aspect(cell_width, export_cell_aspect)?
    } else {
        let fitted = Geometry::from_source(display_aspect, 1, canvas)?;
        let auto_width = (fitted.content_width / 8).clamp(1, u32::from(u16::MAX)) as u16;
        fitted.with_columns_and_cell_aspect(auto_width, export_cell_aspect)?
    };
    let cell_width = geometry.columns;
    let cell_height = geometry.rows;
    eprintln!(
        "Resolved geometry: {}x{} cells columns={} rows={}, {}x{} raster canvas ({}x{} pixels per cell)",
        geometry.columns,
        geometry.rows,
        geometry.columns,
        geometry.rows,
        geometry.canvas_width,
        geometry.canvas_height,
        geometry.canvas_width / u32::from(geometry.columns.max(1)),
        geometry.canvas_height / u32::from(geometry.rows.max(1))
    );
    let mut rasterizer = FontRasterizer::new(
        cell_width,
        cell_height,
        charset,
        canvas.0,
        canvas.1,
        quality,
        (
            geometry.content_x,
            geometry.content_y,
            geometry.content_width,
            geometry.content_height,
        ),
        color_fit,
    )?;
    rasterizer.set_color_style(color_style);
    rasterizer.set_color_reconstruction(color_reconstruction, ascii_readability);
    rasterizer.set_braille_threshold(braille_threshold);
    rasterizer.set_glyph_search(glyph_search);
    rasterizer.set_glyph_fit(glyph_fit);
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
    rasterizer.set_frame_rate(fps);
    let (pixel_width, pixel_height) = rasterizer.pixel_dimensions();
    if chroma == crate::export_options::Chroma::Yuv420
        && (pixel_width % 2 != 0 || pixel_height % 2 != 0)
    {
        bail!("raster dimensions must be even for yuv420p output");
    }
    let selected_video_encoder = if format == OutputFormat::Mp4 {
        Some(choose_video_encoder(
            encoder,
            pixel_width,
            pixel_height,
            chroma,
            quality,
            encoder_quality,
            encoder_preset,
            fps,
        )?)
    } else {
        None
    };
    let expected_frames = info
        .duration_seconds
        .map(|duration| (duration * fps).round().clamp(1.0, u64::MAX as f64) as u64)
        .or(info.frame_count);
    let fixed_palette_gif = matches!(format, OutputFormat::Gif) && gif_palette == GifPalette::Fixed;
    if fixed_palette_gif {
        if let Some(expected_frames) = expected_frames {
            let estimated_bytes = u64::from(pixel_width)
                .checked_mul(u64::from(pixel_height))
                .and_then(|pixels| pixels.checked_mul(3))
                .and_then(|bytes_per_frame| bytes_per_frame.checked_mul(expected_frames));
            if estimated_bytes.is_some_and(|bytes| bytes > MAX_GIF_SPOOL_BYTES) {
                bail!("fixed-palette GIF is estimated to need more than the 512 MiB frame-spool limit; use --gif-palette streaming or a smaller --resolution");
            }
        }
    }
    let progress = ProgressReporter::new(
        expected_frames,
        format!("{pixel_width}x{pixel_height} at {fps:.3} fps"),
    )?;
    let temp = create_sibling_temp(output)?;
    let temp_path = temp.path().to_owned();
    let (subcell_x, subcell_y) = if glyph_mode == crate::render::GlyphMode::Braille {
        (2, 4)
    } else {
        quality.sample_factor()
    };
    let sample_width = cell_width
        .checked_mul(subcell_x as u16)
        .ok_or_else(|| anyhow!("subcell decode width overflow"))?;
    let sample_height = cell_height
        .checked_mul(subcell_y as u16)
        .ok_or_else(|| anyhow!("subcell decode height overflow"))?;
    let decoder = FfmpegDecoder::new(
        input,
        info,
        sample_width,
        sample_height,
        Some(fps),
        crop,
        scaler,
        hwaccel,
    )?;
    let mut decoder = FrameReadAhead::new(decoder)?;
    let mut renderer = FrameRenderer::default();
    let mut gif_spool = fixed_palette_gif.then(NamedTempFile::new).transpose()?;
    let mut encoder = if fixed_palette_gif {
        None
    } else {
        let encoder = FfmpegEncoder::new(
            &temp_path,
            input,
            info,
            format,
            pixel_width,
            pixel_height,
            fps,
            quality,
            encoder_preset,
            encoder_quality,
            selected_video_encoder,
            chroma,
        )?;
        let frame_bytes = usize::try_from(pixel_width)
            .ok()
            .and_then(|width| {
                usize::try_from(pixel_height)
                    .ok()
                    .and_then(|height| width.checked_mul(height))
            })
            .and_then(|pixels| pixels.checked_mul(3))
            .ok_or_else(|| anyhow!("RGB encoder frame size overflow"))?;
        let async_buffers = async_rgb_buffer_count(frame_bytes);
        if pipeline == ExportPipeline::Async && async_buffers < 2 {
            bail!("--export-pipeline async cannot fit two RGB frames within the 64 MiB limit");
        }
        let use_async = match pipeline {
            ExportPipeline::Serial => false,
            ExportPipeline::Async => async_buffers >= 2,
            ExportPipeline::Auto => auto_pipeline_enabled(
                u64::from(pixel_width) * u64::from(pixel_height),
                async_buffers,
                available_parallelism(),
            ),
        };
        if use_async {
            Some(EncoderOutput::Async(AsyncRgbWriter::new(
                encoder,
                frame_bytes,
                async_buffers,
            )?))
        } else {
            Some(EncoderOutput::Synchronous(encoder))
        }
    };
    let rgb_queue_depth = encoder
        .as_ref()
        .and_then(EncoderOutput::queue_depth)
        .unwrap_or(0);
    let rgb_buffers = encoder
        .as_ref()
        .and_then(EncoderOutput::buffer_count)
        .unwrap_or(0);
    let rgb_buffer_copies = 0u64;
    let mut frames = 0u64;
    let mut decode_time = Duration::ZERO;
    let mut render_time = Duration::ZERO;
    let mut raster_time = Duration::ZERO;
    let mut encode_write_time = Duration::ZERO;
    let mut gif_spool_time = Duration::ZERO;
    let mut gif_spool_bytes = 0u64;
    let cell_count = usize::from(cell_width) * usize::from(cell_height);
    let mut cell_buffer = Vec::with_capacity(cell_count);
    let mut cell_pixel_buffer = Vec::with_capacity(cell_count * if info.has_alpha { 4 } else { 3 });

    loop {
        let Some((pixels, decoded)) = decoder.next_frame()? else {
            break;
        };
        decode_time += decoded;
        let stage = Instant::now();
        if glyph_mode == crate::render::GlyphMode::Braille {
            rasterizer.match_braille(
                &pixels,
                sample_width,
                sample_height,
                info.has_alpha,
                gray,
                invert,
                contrast,
                dither,
            )?;
            render_time += stage.elapsed();
            rasterizer.apply_temporal_stability_to_prepared_with_gray(
                &pixels,
                sample_width,
                sample_height,
                info.has_alpha,
                gray,
            );
            rasterizer.grade_prepared_tones();
            let stage = Instant::now();
            let _ = rasterizer.paint_prepared_tones()?;
            raster_time += stage.elapsed();
        } else {
            cell_buffer.clear();
            cell_pixel_buffer.clear();
            let matched_subcells = !(quality == crate::render::Quality::Classic
                && dither == crate::render::Dither::None
                && contrast != crate::render::ContrastMode::Adaptive);
            if !matched_subcells {
                cell_buffer.extend_from_slice(renderer.render(
                    &pixels,
                    info.has_alpha,
                    charset,
                    invert,
                    contrast == crate::render::ContrastMode::Legacy,
                ));
                cell_pixel_buffer.extend_from_slice(&pixels);
            } else {
                let (cells, cell_pixels) = rasterizer.match_subcells(
                    &pixels,
                    sample_width,
                    sample_height,
                    info.has_alpha,
                    charset,
                    gray,
                    invert,
                    contrast,
                    dither,
                )?;
                cell_buffer.extend_from_slice(cells);
                cell_pixel_buffer.extend_from_slice(cell_pixels);
            }
            render_time += stage.elapsed();
            let stage = Instant::now();
            if matched_subcells {
                rasterizer.prepare_matched_tones(
                    &cell_buffer,
                    &cell_pixel_buffer,
                    info.has_alpha,
                    gray,
                )?;
                rasterizer.apply_temporal_stability_to_prepared_with_gray(
                    &pixels,
                    sample_width,
                    sample_height,
                    info.has_alpha,
                    gray,
                );
                rasterizer.grade_prepared_tones();
                let _ = rasterizer.paint_prepared_tones()?;
            } else {
                let _ =
                    rasterizer.render(&cell_buffer, &cell_pixel_buffer, info.has_alpha, gray)?;
            }
            raster_time += stage.elapsed();
        }
        let stage = Instant::now();
        if let Some(spool) = gif_spool.as_mut() {
            let rgb = rasterizer.rgb_buffer();
            gif_spool_bytes = gif_spool_bytes
                .checked_add(rgb.len() as u64)
                .filter(|bytes| *bytes <= MAX_GIF_SPOOL_BYTES)
                .ok_or_else(|| anyhow!("fixed-palette GIF export exceeds the 512 MiB frame-spool limit; use --gif-palette streaming or a smaller --resolution"))?;
            spool
                .write_all(rgb)
                .context("could not spool GIF raster frame")?;
            gif_spool_time += stage.elapsed();
        } else if let Some(encoder) = encoder.as_mut() {
            if encoder.is_async() {
                let frame = rasterizer.take_rgb_buffer();
                let recycled = encoder
                    .write_owned_frame(frame)?
                    .expect("async writer returns a recycled RGB buffer");
                rasterizer.restore_rgb_buffer(recycled);
            } else {
                encoder.write_frame(rasterizer.rgb_buffer())?;
            }
            encode_write_time += stage.elapsed();
        }
        frames += 1;
        progress.inc();
        decoder.recycle(pixels)?;
    }
    if frames == 0 {
        bail!("ffmpeg produced no video frames");
    }
    let encode_finish_start = Instant::now();
    if let Some(spool) = gif_spool {
        spool
            .as_file()
            .sync_all()
            .context("could not sync GIF frame spool")?;
        encode_gif_fixed_palette(spool.path(), &temp_path, pixel_width, pixel_height, fps)?;
    } else if let Some(mut encoder) = encoder {
        encoder.finish()?;
    }
    let encode_finish_time = encode_finish_start.elapsed();
    temp.as_file()
        .sync_all()
        .context("could not sync temporary media output")?;
    publish_without_overwrite(temp, output)?;
    let output_bytes = std::fs::metadata(output)
        .with_context(|| format!("could not inspect published output {}", output.display()))?
        .len();
    let elapsed = export_start.elapsed();
    let elapsed_seconds = elapsed.as_secs_f64().max(f64::MIN_POSITIVE);
    progress.finish(format!("Wrote {frames} frames"));
    let encoder_name = selected_video_encoder
        .map(VideoEncoder::name)
        .or_else(|| (format == OutputFormat::Mkv).then_some("ffv1"))
        .unwrap_or("none");
    let encoder_quality_report = if format == OutputFormat::Mkv {
        "lossless".to_owned()
    } else {
        encoder_quality
            .map(|value| value.to_string())
            .unwrap_or_else(|| "preset".to_owned())
    };
    eprintln!(
        "export_timing frames={frames} decode_ms={:.3} render_ms={:.3} raster_ms={:.3} encode_write_ms={:.3} gif_spool_ms={:.3} encode_finish_ms={:.3} elapsed_ms={:.3} effective_fps={:.3} output_bytes={output_bytes} encoder={} encoder_quality={encoder_quality_report} rgb_queue_depth={rgb_queue_depth} rgb_buffers={rgb_buffers} rgb_buffer_copies={rgb_buffer_copies}",
        decode_time.as_secs_f64() * 1000.0,
        render_time.as_secs_f64() * 1000.0,
        raster_time.as_secs_f64() * 1000.0,
        encode_write_time.as_secs_f64() * 1000.0,
        gif_spool_time.as_secs_f64() * 1000.0,
        encode_finish_time.as_secs_f64() * 1000.0,
        elapsed.as_secs_f64() * 1000.0,
        frames as f64 / elapsed_seconds,
        encoder_name,
    );
    Ok(())
}

fn encode_gif_fixed_palette(
    raw_path: &Path,
    output: &Path,
    width: u32,
    height: u32,
    fps: f64,
) -> Result<()> {
    let size = format!("{width}x{height}");
    let fps = format!("{fps:.6}");
    let palette = TempFileBuilder::new()
        .suffix(".png")
        .tempfile()
        .context("could not create GIF palette temporary file")?;
    let palette_status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-y",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &size,
            "-framerate",
            &fps,
            "-i",
        ])
        .arg(raw_path)
        .args(["-vf", "palettegen=stats_mode=full", "-frames:v", "1"])
        .arg(palette.path())
        .status()
        .context("could not run FFmpeg GIF palette pass")?;
    check_encoder_status(palette_status)?;
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-y",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &size,
            "-framerate",
            &fps,
            "-i",
        ])
        .arg(raw_path)
        .arg("-i")
        .arg(palette.path())
        .args([
            "-lavfi",
            "paletteuse=dither=bayer",
            "-fps_mode",
            "passthrough",
            "-loop",
            "0",
            "-f",
            "gif",
        ])
        .arg(output)
        .status()
        .context("could not run FFmpeg GIF palette-use pass")?;
    check_encoder_status(status)
}

fn output_format(output: &Path) -> Result<OutputFormat> {
    match output.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("gif") => Ok(OutputFormat::Gif),
        Some(extension) if extension.eq_ignore_ascii_case("mp4") => Ok(OutputFormat::Mp4),
        Some(extension) if extension.eq_ignore_ascii_case("mkv") => Ok(OutputFormat::Mkv),
        _ => bail!("media export needs a .gif, .mp4, or .mkv output extension"),
    }
}

enum EncoderOutput {
    Synchronous(FfmpegEncoder),
    Async(AsyncRgbWriter),
}

impl EncoderOutput {
    fn write_frame(&mut self, rgb: &[u8]) -> Result<()> {
        match self {
            Self::Synchronous(encoder) => encoder.write_frame(rgb),
            Self::Async(_) => bail!("asynchronous RGB frames must transfer ownership"),
        }
    }

    fn finish(&mut self) -> Result<()> {
        match self {
            Self::Synchronous(encoder) => encoder.finish(),
            Self::Async(encoder) => encoder.finish(),
        }
    }

    fn is_async(&self) -> bool {
        matches!(self, Self::Async(_))
    }

    fn write_owned_frame(&mut self, rgb: Vec<u8>) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Synchronous(encoder) => {
                encoder.write_frame(&rgb)?;
                Ok(Some(rgb))
            }
            Self::Async(encoder) => encoder.write_frame(rgb).map(Some),
        }
    }

    fn queue_depth(&self) -> Option<usize> {
        match self {
            Self::Synchronous(_) => None,
            Self::Async(encoder) => Some(encoder.queue_depth),
        }
    }

    fn buffer_count(&self) -> Option<usize> {
        match self {
            Self::Synchronous(_) => None,
            Self::Async(encoder) => Some(encoder.buffer_count),
        }
    }
}

struct AsyncRgbWriter {
    sender: Option<SyncSender<Vec<u8>>>,
    recycled: Receiver<Vec<u8>>,
    thread: Option<JoinHandle<Result<()>>>,
    queue_depth: usize,
    buffer_count: usize,
}

impl AsyncRgbWriter {
    fn new(mut encoder: FfmpegEncoder, frame_bytes: usize, buffer_count: usize) -> Result<Self> {
        if buffer_count < 2 {
            bail!("asynchronous RGB writing needs at least two frame buffers");
        }
        Self::spawn_with_writer(
            frame_bytes,
            buffer_count,
            move |receiver, recycle_sender| {
                while let Ok(frame) = receiver.recv() {
                    if let Err(error) = encoder.write_frame(&frame) {
                        return Err(error);
                    }
                    if recycle_sender.send(frame).is_err() {
                        break;
                    }
                }
                encoder.finish()
            },
        )
    }

    fn spawn_with_writer<F>(frame_bytes: usize, buffer_count: usize, worker: F) -> Result<Self>
    where
        F: FnOnce(Receiver<Vec<u8>>, SyncSender<Vec<u8>>) -> Result<()> + Send + 'static,
    {
        if buffer_count < 2 {
            bail!("asynchronous RGB writing needs at least two frame buffers");
        }
        let queue_depth = buffer_count - 1;
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(queue_depth);
        let (recycle_sender, recycled) = mpsc::sync_channel::<Vec<u8>>(queue_depth);
        for _ in 1..buffer_count {
            recycle_sender
                .send(vec![0; frame_bytes])
                .expect("writer recycle receiver is active");
        }
        let thread = thread::Builder::new()
            .name("vid2ascii-rgb-writer".to_owned())
            .spawn(move || worker(receiver, recycle_sender))
            .context("could not start RGB writer thread")?;
        Ok(Self {
            sender: Some(sender),
            recycled,
            thread: Some(thread),
            queue_depth,
            buffer_count,
        })
    }

    fn write_frame(&mut self, frame: Vec<u8>) -> Result<Vec<u8>> {
        let Some(sender) = self.sender.as_ref() else {
            bail!("RGB writer is already closed");
        };
        if let Err(error) = sender.send(frame) {
            self.sender.take();
            let worker_result = self.join_worker();
            if let Err(worker_error) = worker_result {
                return Err(worker_error);
            }
            bail!(
                "RGB writer stopped before accepting a frame: {}",
                error.0.len()
            );
        }
        match self.recycled.recv() {
            Ok(frame) => Ok(frame),
            Err(_) => {
                self.sender.take();
                self.join_worker()?;
                bail!("RGB writer stopped before returning a recycled frame")
            }
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.sender.take();
        self.join_worker()
    }

    fn join_worker(&mut self) -> Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread
            .join()
            .map_err(|_| anyhow!("RGB writer thread panicked"))?
    }
}

impl Drop for AsyncRgbWriter {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct FfmpegEncoder {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
}

impl FfmpegEncoder {
    #[allow(clippy::too_many_arguments)]
    fn new(
        temp_path: &Path,
        input: &Path,
        info: &VideoInfo,
        format: OutputFormat,
        width: u32,
        height: u32,
        fps: f64,
        quality: crate::render::Quality,
        preset: crate::export_options::EncoderPreset,
        encoder_quality: Option<u8>,
        selected_video_encoder: Option<VideoEncoder>,
        chroma: crate::export_options::Chroma,
    ) -> Result<Self> {
        let fps_text = format!("{fps:.6}");
        let size = format!("{width}x{height}");
        let qp = quality_quantizer(quality, encoder_quality);
        let mut command = Command::new("ffmpeg");
        command.args(["-hide_banner", "-loglevel", "error", "-xerror", "-y"]);
        if matches!(selected_video_encoder, Some(VideoEncoder::Vaapi)) {
            let device = "/dev/dri/renderD128";
            if !Path::new(device).exists() {
                bail!("requested VAAPI encoding needs a DRM render device at {device}");
            }
            command.args(["-vaapi_device", device]);
        }
        if matches!(format, OutputFormat::Mp4 | OutputFormat::Mkv) {
            command.args(["-copyts", "-start_at_zero"]);
            if let Some(video_start) = info.video_start_time {
                let format_start = info.format_start_time.unwrap_or(0.0);
                let video_offset = video_start - format_start;
                if video_offset.abs() > 0.000_001 {
                    command.args(["-itsoffset", &format!("{video_offset:.9}")]);
                }
            }
        }
        command.args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &size,
            "-framerate",
            &fps_text,
            "-i",
            "pipe:0",
        ]);

        match format {
            OutputFormat::Gif => {
                command.args([
                    "-fps_mode",
                    "passthrough",
                    "-filter_complex",
                    "[0:v]split[a][b];[a]palettegen=stats_mode=single[p];[b][p]paletteuse=new=1:dither=bayer[out]",
                    "-map",
                    "[out]",
                    "-loop",
                    "0",
                    "-f",
                    "gif",
                ]);
            }
            OutputFormat::Mp4 => {
                command.arg("-i").arg(input).args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0?",
                    "-fps_mode",
                    "passthrough",
                ]);
                let video_encoder = selected_video_encoder
                    .ok_or_else(|| anyhow!("MP4 output has no selected video encoder"))?;
                command.args(["-c:v", video_encoder.name()]);
                match video_encoder {
                    VideoEncoder::Libx264 => command.args([
                        "-preset",
                        match preset {
                            crate::export_options::EncoderPreset::Fast => "ultrafast",
                            crate::export_options::EncoderPreset::Balanced => "veryfast",
                            crate::export_options::EncoderPreset::High => "medium",
                        },
                        "-crf",
                        qp.as_str(),
                    ]),
                    VideoEncoder::Libopenh264 => {
                        let bitrate =
                            open_h264_bitrate(width, height, fps, quality, encoder_quality);
                        let multiplier = match preset {
                            crate::export_options::EncoderPreset::Fast => 0.8,
                            crate::export_options::EncoderPreset::Balanced => 1.0,
                            crate::export_options::EncoderPreset::High => 1.25,
                        };
                        let bitrate = scale_bitrate(&bitrate, multiplier);
                        command.args(["-b:v", &bitrate])
                    }
                    VideoEncoder::Mpeg4 => {
                        let q = mpeg4_quantizer(quality, preset, encoder_quality);
                        command.args(["-q:v", q.as_str()])
                    }
                    VideoEncoder::Nvenc => command.args([
                        "-preset",
                        match preset {
                            crate::export_options::EncoderPreset::Fast => "p1",
                            crate::export_options::EncoderPreset::Balanced => "p4",
                            crate::export_options::EncoderPreset::High => "p6",
                        },
                        "-rc",
                        "vbr",
                        "-cq",
                        qp.as_str(),
                        "-b:v",
                        "0",
                    ]),
                    VideoEncoder::Qsv => command.args([
                        "-preset",
                        match preset {
                            crate::export_options::EncoderPreset::Fast => "veryfast",
                            crate::export_options::EncoderPreset::Balanced => "medium",
                            crate::export_options::EncoderPreset::High => "slow",
                        },
                        "-global_quality",
                        qp.as_str(),
                    ]),
                    VideoEncoder::Vaapi => command.args(["-qp", qp.as_str()]),
                    VideoEncoder::Amf => command.args([
                        "-quality",
                        match preset {
                            crate::export_options::EncoderPreset::Fast => "speed",
                            crate::export_options::EncoderPreset::Balanced => "balanced",
                            crate::export_options::EncoderPreset::High => "quality",
                        },
                        "-qp_i",
                        qp.as_str(),
                        "-qp_p",
                        qp.as_str(),
                    ]),
                    VideoEncoder::VideoToolbox => {
                        let q = videotoolbox_quality(quality, encoder_quality);
                        command.args([
                            "-realtime",
                            if preset == crate::export_options::EncoderPreset::Fast {
                                "1"
                            } else {
                                "0"
                            },
                            "-q:v",
                            q.as_str(),
                        ])
                    }
                };
                match (video_encoder, chroma) {
                    (VideoEncoder::Libx264, crate::export_options::Chroma::Yuv444) => {
                        command.args(["-profile:v", "high444"]);
                    }
                    (VideoEncoder::Nvenc, crate::export_options::Chroma::Yuv444) => {
                        command.args(["-profile:v", "high444p"]);
                    }
                    _ => {}
                }
                let (matrix, transfer, primaries) = info.effective_output_color_tags();
                let video_filter = if info.color_management == ColorManagement::Accurate {
                    let convert = "zscale=matrixin=gbr:rangein=full:transferin=iec61966-2-1:primariesin=bt709:matrix=bt709:range=limited:transfer=iec61966-2-1:primaries=bt709";
                    if matches!(video_encoder, VideoEncoder::Vaapi) {
                        format!("{convert},format=nv12,hwupload,setsar=1")
                    } else {
                        format!("{convert},setsar=1")
                    }
                } else if matches!(video_encoder, VideoEncoder::Vaapi) {
                    format!("setparams=colorspace={matrix}:color_primaries={primaries}:color_trc={transfer}:range=tv,format=nv12,hwupload,setsar=1")
                } else {
                    format!(
                        "setparams=colorspace={matrix}:color_primaries={primaries}:color_trc={transfer}:range=tv,setsar=1"
                    )
                };
                let output_pixel_format = match (video_encoder, chroma) {
                    (VideoEncoder::Qsv, _) => "nv12",
                    (VideoEncoder::Vaapi, _) => "vaapi",
                    (
                        VideoEncoder::Libx264 | VideoEncoder::Nvenc,
                        crate::export_options::Chroma::Yuv444,
                    ) => "yuv444p",
                    _ => "yuv420p",
                };
                command.args(["-vf", &video_filter, "-pix_fmt", output_pixel_format]);
                command.args([
                    "-colorspace",
                    matrix,
                    "-color_trc",
                    transfer,
                    "-color_primaries",
                    primaries,
                    "-color_range",
                    "tv",
                ]);
                if let Some(codec) = info.audio_codec.as_deref() {
                    if audio_codec_is_mp4_compatible(codec) {
                        command.args(["-c:a", "copy"]);
                    } else {
                        command.args(["-c:a", "aac", "-b:a", "192k"]);
                    }
                }
                command.args(["-movflags", "+faststart", "-f", "mp4"]);
            }
            OutputFormat::Mkv => {
                command.arg("-i").arg(input).args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0?",
                    "-fps_mode",
                    "passthrough",
                    "-c:v",
                    "ffv1",
                    "-level",
                    "3",
                    "-pix_fmt",
                    "bgr0",
                    "-c:a",
                    "copy",
                    "-f",
                    "matroska",
                ]);
            }
        }
        let child = command
            .arg(temp_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    anyhow!("ffmpeg was not found. Install FFmpeg and ensure it is on PATH.")
                } else {
                    anyhow!(error).context("could not start FFmpeg media encoder")
                }
            })?;
        let mut child = child;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            bail!("could not open FFmpeg raw RGB input pipe");
        };
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
        })
    }

    fn write_frame(&mut self, rgb: &[u8]) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            bail!("FFmpeg encoder stdin is closed before the frame was written");
        };
        let result = stdin.write_all(rgb);
        if let Err(error) = result {
            self.stop();
            return Err(error).context("could not stream RGB frame to ffmpeg");
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.stdin.take();
        let Some(mut child) = self.child.take() else {
            bail!("FFmpeg encoder process was already finished");
        };
        let status = match child.wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("could not wait for FFmpeg media encoder");
            }
        };
        check_encoder_status(status)
    }

    fn stop(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn choose_video_encoder(
    requested: Encoder,
    width: u32,
    height: u32,
    chroma: crate::export_options::Chroma,
    quality: crate::render::Quality,
    encoder_quality: Option<u8>,
    preset: crate::export_options::EncoderPreset,
    fps: f64,
) -> Result<VideoEncoder> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow!("ffmpeg was not found. Install FFmpeg and ensure it is on PATH.")
            } else {
                anyhow!(error).context("could not inspect available FFmpeg encoders")
            }
        })?;
    if !output.status.success() {
        bail!("ffmpeg could not list available encoders");
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let available = |name: &str| {
        listing
            .lines()
            .any(|line| line.split_whitespace().any(|field| field == name))
    };
    let cpu_fallback = || {
        if available("libx264") {
            Some(VideoEncoder::Libx264)
        } else if available("libopenh264") {
            Some(VideoEncoder::Libopenh264)
        } else if available("mpeg4") {
            Some(VideoEncoder::Mpeg4)
        } else {
            None
        }
    };
    let supports_chroma = |encoder: VideoEncoder| {
        chroma != crate::export_options::Chroma::Yuv444
            || matches!(encoder, VideoEncoder::Libx264 | VideoEncoder::Nvenc)
    };
    let hardware_for_request = |requested: Encoder| -> Option<VideoEncoder> {
        let (listed, encoder) = match requested {
            Encoder::Nvenc => ("h264_nvenc", VideoEncoder::Nvenc),
            Encoder::Qsv => ("h264_qsv", VideoEncoder::Qsv),
            Encoder::Vaapi => ("h264_vaapi", VideoEncoder::Vaapi),
            Encoder::Amf => ("h264_amf", VideoEncoder::Amf),
            Encoder::VideoToolbox => ("h264_videotoolbox", VideoEncoder::VideoToolbox),
            Encoder::Auto | Encoder::AutoHardware | Encoder::Cpu => return None,
        };
        available(listed).then_some(encoder)
    };
    let requested_encoder = match requested {
        Encoder::Auto | Encoder::Cpu => cpu_fallback(),
        Encoder::AutoHardware => {
            let candidates = [
                Encoder::Nvenc,
                Encoder::Qsv,
                Encoder::Vaapi,
                Encoder::Amf,
                Encoder::VideoToolbox,
            ];
            let mut selected = None;
            for candidate in candidates {
                let Some(candidate) = hardware_for_request(candidate) else {
                    continue;
                };
                if !supports_chroma(candidate) {
                    continue;
                }
                match probe_video_encoder(
                    candidate,
                    width,
                    height,
                    chroma,
                    quality,
                    encoder_quality,
                    preset,
                    fps,
                ) {
                    Ok(()) => {
                        selected = Some(candidate);
                        break;
                    }
                    Err(error) => eprintln!(
                        "Hardware encoder {} could not initialize at {}x{} for {:?}: {}; trying the next available encoder",
                        candidate.name(), width, height, chroma, error
                    ),
                }
            }
            selected.or_else(|| {
                let fallback = cpu_fallback();
                if let Some(encoder) = fallback {
                    eprintln!(
                        "No compatible hardware encoder initialized at {width}x{height} for {chroma:?}; falling back to {}",
                        encoder.name()
                    );
                }
                fallback
            })
        }
        requested => {
            let selected = hardware_for_request(requested).ok_or_else(|| {
                let name = match requested {
                    Encoder::Nvenc => "nvenc",
                    Encoder::Qsv => "qsv",
                    Encoder::Vaapi => "vaapi",
                    Encoder::Amf => "amf",
                    Encoder::VideoToolbox => "videotoolbox",
                    Encoder::Auto | Encoder::AutoHardware | Encoder::Cpu => unreachable!(),
                };
                anyhow!("requested FFmpeg encoder backend `{name}` is not listed in this build")
            })?;
            if !supports_chroma(selected) {
                bail!("--chroma 444 requires libx264 or h264_nvenc; the selected encoder `{}` does not support this export mode", selected.name());
            }
            probe_video_encoder(
                selected,
                width,
                height,
                chroma,
                quality,
                encoder_quality,
                preset,
                fps,
            )
            .with_context(|| {
                format!(
                    "requested encoder {} cannot initialize at {width}x{height} for {chroma:?}",
                    selected.name()
                )
            })?;
            Some(selected)
        }
    };
    match requested_encoder {
        Some(encoder) if supports_chroma(encoder) => Ok(encoder),
        Some(encoder) => {
            bail!("--chroma 444 requires libx264 or h264_nvenc; the selected encoder `{}` does not support this export mode", encoder.name())
        }
        None if requested == Encoder::Cpu => {
            bail!("FFmpeg needs a CPU video encoder: libx264, libopenh264, or mpeg4")
        }
        None => {
            if chroma == crate::export_options::Chroma::Yuv444 {
                bail!("no available encoder can initialize 4:4:4 output at {width}x{height}; use --chroma 420 or an encoder that supports libx264/NVENC 4:4:4")
            }
            bail!("no hardware encoder initialized at {width}x{height}, and FFmpeg needs libx264, libopenh264, or mpeg4 as a CPU fallback")
        }
    }
}

fn probe_video_encoder(
    encoder: VideoEncoder,
    width: u32,
    height: u32,
    chroma: crate::export_options::Chroma,
    quality: crate::render::Quality,
    encoder_quality: Option<u8>,
    preset: crate::export_options::EncoderPreset,
    fps: f64,
) -> Result<()> {
    let probe_file = NamedTempFile::new().context("could not create hardware encoder probe")?;
    let size = format!("{width}x{height}");
    let pixel_format = if chroma == crate::export_options::Chroma::Yuv444 {
        "yuv444p"
    } else {
        "yuv420p"
    };
    let qp = quality_quantizer(quality, encoder_quality);
    let mut command = Command::new("ffmpeg");
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ]);
    command.arg(format!("color=c=black:s={size}:r={fps:.6}"));
    command.args(["-frames:v", "1", "-c:v", encoder.name()]);
    match encoder {
        VideoEncoder::Nvenc => {
            command.args([
                "-preset",
                match preset {
                    crate::export_options::EncoderPreset::Fast => "p1",
                    crate::export_options::EncoderPreset::Balanced => "p4",
                    crate::export_options::EncoderPreset::High => "p6",
                },
                "-rc",
                "vbr",
                "-cq",
                qp.as_str(),
                "-b:v",
                "0",
            ]);
            if chroma == crate::export_options::Chroma::Yuv444 {
                command.args(["-profile:v", "high444p"]);
            }
        }
        VideoEncoder::Qsv => {
            command.args([
                "-preset",
                match preset {
                    crate::export_options::EncoderPreset::Fast => "veryfast",
                    crate::export_options::EncoderPreset::Balanced => "medium",
                    crate::export_options::EncoderPreset::High => "slow",
                },
                "-global_quality",
                qp.as_str(),
            ]);
        }
        VideoEncoder::Vaapi => {
            let device = "/dev/dri/renderD128";
            if !Path::new(device).exists() {
                bail!("VAAPI render device is absent at {device}");
            }
            command.args(["-vaapi_device", device, "-qp", qp.as_str()]);
            command.args(["-vf", "format=nv12,hwupload"]);
        }
        VideoEncoder::Amf => {
            command.args([
                "-quality",
                match preset {
                    crate::export_options::EncoderPreset::Fast => "speed",
                    crate::export_options::EncoderPreset::Balanced => "balanced",
                    crate::export_options::EncoderPreset::High => "quality",
                },
                "-qp_i",
                qp.as_str(),
                "-qp_p",
                qp.as_str(),
            ]);
        }
        VideoEncoder::VideoToolbox => {
            let q = videotoolbox_quality(quality, encoder_quality);
            command.args([
                "-realtime",
                if preset == crate::export_options::EncoderPreset::Fast {
                    "1"
                } else {
                    "0"
                },
                "-q:v",
                q.as_str(),
            ]);
        }
        VideoEncoder::Libx264 | VideoEncoder::Libopenh264 | VideoEncoder::Mpeg4 => {
            unreachable!("software encoders are not initialized by the hardware probe")
        }
    };
    if !matches!(encoder, VideoEncoder::Vaapi) {
        command.arg("-pix_fmt").arg(pixel_format);
    }
    command.args(["-f", "mp4"]).arg(probe_file.path());
    let output = command
        .output()
        .with_context(|| format!("could not launch {} initialization probe", encoder.name()))?;
    if output.status.success() {
        Ok(())
    } else {
        let reason = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{} initialization probe failed: {}",
            encoder.name(),
            reason.trim()
        )
    }
}

fn quality_quantizer(quality: crate::render::Quality, override_quality: Option<u8>) -> String {
    override_quality
        .unwrap_or(match quality {
            crate::render::Quality::Classic => 23,
            crate::render::Quality::Balanced => 20,
            crate::render::Quality::Detail => 17,
        })
        .to_string()
}

fn videotoolbox_quality(quality: crate::render::Quality, override_quality: Option<u8>) -> String {
    override_quality.map_or_else(
        || match quality {
            crate::render::Quality::Classic => "60".to_owned(),
            crate::render::Quality::Balanced => "70".to_owned(),
            crate::render::Quality::Detail => "80".to_owned(),
        },
        |value| (100_u8.saturating_sub(value.saturating_mul(2))).to_string(),
    )
}

fn mpeg4_quantizer(
    quality: crate::render::Quality,
    preset: crate::export_options::EncoderPreset,
    override_quality: Option<u8>,
) -> String {
    override_quality.map_or_else(
        || match (quality, preset) {
            (crate::render::Quality::Classic, crate::export_options::EncoderPreset::High) => {
                "3".to_owned()
            }
            (crate::render::Quality::Classic, _) => "4".to_owned(),
            (crate::render::Quality::Balanced, crate::export_options::EncoderPreset::Fast) => {
                "4".to_owned()
            }
            (crate::render::Quality::Balanced, crate::export_options::EncoderPreset::High) => {
                "2".to_owned()
            }
            (crate::render::Quality::Balanced, _) => "3".to_owned(),
            (crate::render::Quality::Detail, crate::export_options::EncoderPreset::Fast) => {
                "3".to_owned()
            }
            (crate::render::Quality::Detail, _) => "2".to_owned(),
        },
        |value| (1 + u16::from(value) * 30 / 51).to_string(),
    )
}

fn audio_codec_is_mp4_compatible(codec: &str) -> bool {
    matches!(codec, "aac" | "mp3" | "alac" | "ac3" | "eac3")
}

fn check_encoder_status(status: ExitStatus) -> Result<()> {
    if status.success() {
        Ok(())
    } else {
        bail!("ffmpeg media encoder failed with {status}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        async_rgb_buffer_count, auto_pipeline_enabled, open_h264_bitrate, resolve_canvas,
        AsyncRgbWriter, OutputFormat,
    };
    use crate::export_options::Resolution;
    use crate::render::Quality;
    use anyhow::{anyhow, bail};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn openh264_bitrate_tracks_hd_pixel_rate_and_frame_rate_with_a_cap() {
        assert_eq!(
            open_h264_bitrate(1280, 720, 30.0, Quality::Balanced, None),
            "3600k"
        );
        assert_eq!(
            open_h264_bitrate(1820, 1024, 30.0, Quality::Balanced, None),
            "7280k"
        );
        assert_eq!(
            open_h264_bitrate(640, 360, 30.0, Quality::Balanced, None),
            "1800k"
        );
        assert_eq!(
            open_h264_bitrate(16_384, 16_384, 240.0, Quality::Detail, None),
            "20000k"
        );
    }

    #[test]
    fn default_and_explicit_canvas_sizing_preserves_format_specific_behavior() {
        assert_eq!(
            resolve_canvas(None, OutputFormat::Mp4, (96, 64), 1.5).unwrap(),
            (1620, 1080)
        );
        assert_eq!(
            resolve_canvas(None, OutputFormat::Mp4, (3840, 2160), 16.0 / 9.0).unwrap(),
            (3840, 2160)
        );
        assert_eq!(
            resolve_canvas(None, OutputFormat::Gif, (96, 64), 1.5).unwrap(),
            (96, 64)
        );
        assert_eq!(
            resolve_canvas(Some(Resolution::Source), OutputFormat::Mp4, (96, 64), 1.5).unwrap(),
            (96, 64)
        );
    }

    #[test]
    fn async_rgb_writer_returns_same_owned_allocation_and_drains_all_frames() {
        let written = Arc::new(AtomicUsize::new(0));
        let worker_written = Arc::clone(&written);
        let seen_pointers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker_pointers = Arc::clone(&seen_pointers);
        let mut writer = AsyncRgbWriter::spawn_with_writer(64, 2, move |receiver, recycled| {
            while let Ok(frame) = receiver.recv() {
                worker_written.fetch_add(1, Ordering::SeqCst);
                worker_pointers
                    .lock()
                    .unwrap()
                    .push(frame.as_ptr() as usize);
                recycled
                    .send(frame)
                    .map_err(|error| anyhow!("recycle failed: {error}"))?;
            }
            Ok(())
        })
        .unwrap();
        let spare = writer.recycled.recv().unwrap();
        let mut frame = vec![0; 64];
        let known_pointers = HashSet::from([frame.as_ptr() as usize, spare.as_ptr() as usize]);
        for value in 0..5 {
            frame[0] = value;
            frame = writer.write_frame(frame).unwrap();
            assert!(known_pointers.contains(&(frame.as_ptr() as usize)));
        }
        writer.finish().unwrap();
        assert_eq!(
            written.load(Ordering::SeqCst),
            5,
            "finish must drain the final queued frame"
        );
        assert!(seen_pointers
            .lock()
            .unwrap()
            .iter()
            .all(|pointer| known_pointers.contains(pointer)));
    }

    #[test]
    fn async_rgb_writer_surfaces_worker_failure_and_closes_cleanly() {
        let mut writer = AsyncRgbWriter::spawn_with_writer(64, 2, |_receiver, _recycled| {
            bail!("injected RGB writer failure")
        })
        .unwrap();
        let first = writer.recycled.recv().unwrap();
        let error = writer.write_frame(first).unwrap_err();
        assert!(format!("{error:#}").contains("injected RGB writer failure"));
        writer.finish().unwrap();
    }

    #[test]
    fn rgb_buffer_pool_respects_checked_memory_budget() {
        assert_eq!(async_rgb_buffer_count(0), 0);
        assert!(async_rgb_buffer_count(32 * 1024 * 1024) <= 2);
        assert!(async_rgb_buffer_count(24_883_200) * 24_883_200 <= 64 * 1024 * 1024);
    }

    #[test]
    fn auto_pipeline_preserves_small_canvas_async_only_when_resources_allow() {
        assert!(auto_pipeline_enabled(999_999, 2, 2));
        assert!(!auto_pipeline_enabled(1_000_000, 3, 8));
        assert!(!auto_pipeline_enabled(4_000_000, 2, 8));
        assert!(!auto_pipeline_enabled(500_000, 1, 8));
        assert!(!auto_pipeline_enabled(500_000, 2, 1));
    }
}
