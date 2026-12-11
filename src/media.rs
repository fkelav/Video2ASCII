use std::io::Write;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tempfile::{Builder as TempFileBuilder, NamedTempFile};

use anyhow::{anyhow, bail, Context, Result};

use crate::decoder::FfmpegDecoder;
use crate::export_options::{ExportOptions, GifPalette, Resolution};
use crate::geometry::Geometry;
use crate::output_file::{create_sibling_temp, publish_without_overwrite};
use crate::playback::dimensions_for_width;
use crate::probe::VideoInfo;
use crate::progress::ProgressReporter;
use crate::raster::FontRasterizer;
use crate::render::FrameRenderer;

#[derive(Clone, Copy)]
enum OutputFormat {
    Gif,
    Mp4,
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
        None if matches!(format, OutputFormat::Mp4)
            && source_canvas.0.min(source_canvas.1) < 1080 =>
        {
            Geometry::short_edge_canvas(display_aspect, 1080)
        }
        None => Ok(source_canvas),
    }
}

const MAX_GIF_SPOOL_BYTES: u64 = 512 * 1024 * 1024;
const MAX_OPENH264_BITRATE_KBPS: u64 = 20_000;

fn open_h264_bitrate(width: u32, height: u32, fps: f64, quality: crate::render::Quality) -> String {
    let base_kbps: u64 = match quality {
        crate::render::Quality::Classic => 1_200,
        crate::render::Quality::Balanced => 1_800,
        crate::render::Quality::Detail => 2_600,
    };
    let pixel_rate = f64::from(width) * f64::from(height) * fps;
    let scale = (pixel_rate / (1280.0 * 720.0 * 15.0)).max(1.0);
    let bitrate = (base_kbps as f64 * scale)
        .round()
        .clamp(base_kbps as f64, MAX_OPENH264_BITRATE_KBPS as f64) as u64;
    format!("{bitrate}k")
}

#[derive(Clone, Copy)]
enum VideoEncoder {
    Libx264,
    Libopenh264,
    Mpeg4,
}

impl VideoEncoder {
    fn name(self) -> &'static str {
        match self {
            Self::Libx264 => "libx264",
            Self::Libopenh264 => "libopenh264",
            Self::Mpeg4 => "mpeg4",
        }
    }
}

pub fn export(
    input: &Path,
    output: &Path,
    info: &VideoInfo,
    options: ExportOptions<'_>,
) -> Result<()> {
    let ExportOptions {
        width: requested_width,
        fps,
        charset,
        invert,
        gray,
        contrast,
        color_fit,
        resolution,
        quality,
        crop,
        dither,
        gif_palette,
        glyph_mode,
        ..
    } = options;
    let format = output_format(output)?;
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
    } else {
        let fitted = Geometry::from_source(display_aspect, 1, canvas)?;
        let auto_width = (fitted.content_width / 8).clamp(1, u32::from(u16::MAX)) as u16;
        fitted.with_columns(auto_width)?
    };
    let cell_width = geometry.columns;
    let cell_height = geometry.rows;
    eprintln!(
        "Resolved geometry: {}x{} cells, {}x{} raster canvas",
        geometry.columns, geometry.rows, geometry.canvas_width, geometry.canvas_height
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
    let (pixel_width, pixel_height) = rasterizer.pixel_dimensions();
    if pixel_width % 2 != 0 || pixel_height % 2 != 0 {
        bail!("raster dimensions must be even for yuv420p output");
    }
    let expected_frames = info
        .duration_seconds
        .map(|duration| (duration * fps).round().clamp(1.0, u64::MAX as f64) as u64)
        .or(info.frame_count);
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
    let mut decoder =
        FfmpegDecoder::new(input, info, sample_width, sample_height, Some(fps), crop)?;
    let mut renderer = FrameRenderer::default();
    let fixed_palette_gif = matches!(format, OutputFormat::Gif) && gif_palette == GifPalette::Fixed;
    let mut gif_spool = fixed_palette_gif.then(NamedTempFile::new).transpose()?;
    let mut encoder = if fixed_palette_gif {
        None
    } else {
        Some(FfmpegEncoder::new(
            &temp_path,
            input,
            info,
            format,
            pixel_width,
            pixel_height,
            fps,
            quality,
        )?)
    };
    let mut frames = 0u64;
    let mut decode_time = Duration::ZERO;
    let mut render_time = Duration::ZERO;
    let mut raster_time = Duration::ZERO;
    let mut encode_write_time = Duration::ZERO;
    let mut gif_spool_bytes = 0u64;
    let cell_count = usize::from(cell_width) * usize::from(cell_height);
    let mut cell_buffer = Vec::with_capacity(cell_count);
    let mut cell_pixel_buffer = Vec::with_capacity(cell_count * if info.has_alpha { 4 } else { 3 });

    loop {
        let stage = Instant::now();
        let Some(pixels) = decoder.next_frame()? else {
            break;
        };
        decode_time += stage.elapsed();
        let stage = Instant::now();
        let rgb = if glyph_mode == crate::render::GlyphMode::Braille {
            rasterizer.match_braille(
                pixels,
                sample_width,
                sample_height,
                info.has_alpha,
                gray,
                invert,
                contrast,
                dither,
            )?;
            render_time += stage.elapsed();
            let stage = Instant::now();
            let rgb = rasterizer.paint_prepared_tones()?;
            raster_time += stage.elapsed();
            rgb
        } else {
            cell_buffer.clear();
            cell_pixel_buffer.clear();
            let matched_subcells = !(quality == crate::render::Quality::Classic
                && dither == crate::render::Dither::None
                && contrast != crate::render::ContrastMode::Adaptive);
            if !matched_subcells {
                cell_buffer.extend_from_slice(renderer.render(
                    pixels,
                    info.has_alpha,
                    charset,
                    invert,
                    contrast == crate::render::ContrastMode::Legacy,
                ));
                cell_pixel_buffer.extend_from_slice(pixels);
            } else {
                let (cells, cell_pixels) = rasterizer.match_subcells(
                    pixels,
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
            let rgb = if matched_subcells {
                rasterizer.prepare_matched_tones(
                    &cell_buffer,
                    &cell_pixel_buffer,
                    info.has_alpha,
                    gray,
                )?;
                rasterizer.paint_prepared_tones()?
            } else {
                rasterizer.render(&cell_buffer, &cell_pixel_buffer, info.has_alpha, gray)?
            };
            raster_time += stage.elapsed();
            rgb
        };
        let stage = Instant::now();
        if let Some(spool) = gif_spool.as_mut() {
            gif_spool_bytes = gif_spool_bytes
                .checked_add(rgb.len() as u64)
                .filter(|bytes| *bytes <= MAX_GIF_SPOOL_BYTES)
                .ok_or_else(|| anyhow!("fixed-palette GIF export exceeds the 512 MiB frame-spool limit; use --gif-palette streaming or a smaller --resolution"))?;
            spool
                .write_all(rgb)
                .context("could not spool GIF raster frame")?;
        } else if let Some(encoder) = encoder.as_mut() {
            encoder.write_frame(rgb)?;
        }
        encode_write_time += stage.elapsed();
        frames += 1;
        progress.inc();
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
    } else if let Some(encoder) = encoder {
        encoder.finish()?;
    }
    let encode_finish_time = encode_finish_start.elapsed();
    temp.as_file()
        .sync_all()
        .context("could not sync temporary media output")?;
    publish_without_overwrite(temp, output)?;
    progress.finish(format!("Wrote {frames} frames"));
    eprintln!(
        "export_timing frames={frames} decode_ms={:.3} render_ms={:.3} raster_ms={:.3} encode_write_ms={:.3} encode_finish_ms={:.3}",
        decode_time.as_secs_f64() * 1000.0,
        render_time.as_secs_f64() * 1000.0,
        raster_time.as_secs_f64() * 1000.0,
        encode_write_time.as_secs_f64() * 1000.0,
        encode_finish_time.as_secs_f64() * 1000.0,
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
        _ => bail!("media export needs a .gif or .mp4 output extension"),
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
    ) -> Result<Self> {
        let fps_text = format!("{fps:.6}");
        let size = format!("{width}x{height}");
        let mut command = Command::new("ffmpeg");
        command.args(["-hide_banner", "-loglevel", "error", "-xerror", "-y"]);
        if matches!(format, OutputFormat::Mp4) {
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
                let video_encoder = choose_video_encoder()?;
                command.args(["-c:v", video_encoder.name()]);
                match video_encoder {
                    VideoEncoder::Libx264 => command.args([
                        "-preset",
                        "veryfast",
                        "-crf",
                        match quality {
                            crate::render::Quality::Classic => "23",
                            crate::render::Quality::Balanced => "20",
                            crate::render::Quality::Detail => "17",
                        },
                    ]),
                    VideoEncoder::Libopenh264 => {
                        command.args(["-b:v", &open_h264_bitrate(width, height, fps, quality)])
                    }
                    VideoEncoder::Mpeg4 => command.args([
                        "-q:v",
                        match quality {
                            crate::render::Quality::Classic => "4",
                            crate::render::Quality::Balanced => "3",
                            crate::render::Quality::Detail => "2",
                        },
                    ]),
                };
                command.args(["-vf", "setsar=1", "-pix_fmt", "yuv420p"]);
                if let Some(codec) = info.audio_codec.as_deref() {
                    if audio_codec_is_mp4_compatible(codec) {
                        command.args(["-c:a", "copy"]);
                    } else {
                        command.args(["-c:a", "aac", "-b:a", "192k"]);
                    }
                }
                command.args(["-movflags", "+faststart", "-f", "mp4"]);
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

    fn finish(mut self) -> Result<()> {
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

fn choose_video_encoder() -> Result<VideoEncoder> {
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
    if available("libx264") {
        Ok(VideoEncoder::Libx264)
    } else if available("libopenh264") {
        Ok(VideoEncoder::Libopenh264)
    } else if available("mpeg4") {
        Ok(VideoEncoder::Mpeg4)
    } else {
        bail!("FFmpeg needs libx264, libopenh264, or the mpeg4 video encoder for MP4 output")
    }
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
    use super::{open_h264_bitrate, resolve_canvas, OutputFormat};
    use crate::export_options::Resolution;
    use crate::render::Quality;

    #[test]
    fn openh264_bitrate_tracks_hd_pixel_rate_and_frame_rate_with_a_cap() {
        assert_eq!(
            open_h264_bitrate(1280, 720, 30.0, Quality::Balanced),
            "3600k"
        );
        assert_eq!(
            open_h264_bitrate(1820, 1024, 30.0, Quality::Balanced),
            "7280k"
        );
        assert_eq!(
            open_h264_bitrate(640, 360, 30.0, Quality::Balanced),
            "1800k"
        );
        assert_eq!(
            open_h264_bitrate(16_384, 16_384, 240.0, Quality::Detail),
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
}
